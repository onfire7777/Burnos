//! Project the existing apartment-local binding into bounded Rust values.
//! Never move a UIA reference across threads or retarget by name.
use super::super::{Native, win32::inventory};
use super::*;
use crate::platform::win_agent::{
    Action as Request, ControlState, Effect, Entry, Failure, Inventory, MAX_CONTROLS, Operation,
    Plan, Provider, Scope, View, Window,
};

type Reply<T> = std::result::Result<T, Failure>;

impl Provider for Native {
    fn inventory(&mut self, scope: Scope, pinned: Option<u64>) -> Reply<Inventory> {
        self.call(move |s, ticket| {
            s.clear();
            Ok(inventory::list(scope, pinned, ticket))
        })
        .map_err(|_| Failure::Unavailable)?
    }

    fn capture(&mut self, window: &Window, view: View) -> Reply<Vec<ControlState>> {
        let window = window.clone();
        self.call(move |s, ticket| {
            s.clear();
            let result = s.observe(&window, view, ticket);
            if result.is_err() {
                s.clear();
            }
            Ok(result)
        })
        .map_err(|_| Failure::Unavailable)?
    }

    fn commit(&mut self, plan: Plan, ticket: Ticket) -> Reply<Effect> {
        self.call_with_ticket(ticket, move |s, ticket| {
            let result = s.apply_plan(plan, ticket);
            s.clear();
            Ok(result)
        })
        .map_err(|_| Failure::Unavailable)?
    }
}

impl Session {
    fn agent_scan(&self, b: &Binding, view: View, ticket: &Ticket) -> Reply<Vec<Control>> {
        let scan = match view {
            View::Buttons => Scan::Buttons,
            View::Fields => Scan::Fields,
        };
        self.scan(b, ticket, scan).map_err(|e| {
            if !ticket.pending() {
                Failure::Cancelled
            } else if e.to_string() == LIMIT {
                Failure::Limit
            } else {
                Failure::Unavailable
            }
        })
    }

    fn state(&self, b: &Binding, c: &Control) -> Result<ControlState> {
        let focused = self.same(&c.node, &b.focus)?;
        // SAFETY: checked, retained elements on the owning worker. Ask only
        // for pattern state, never editor contents or the text selection.
        let operation = unsafe {
            match c.action {
                Action::Invoke => Operation::Invoke,
                Action::Toggle(state) => Operation::Toggle { state: state.0 },
                Action::Select => Operation::Select {
                    selected: selection(&c.node)?.CurrentIsSelected()?.as_bool(),
                },
                Action::Expand => Operation::Expand {
                    collapsed: c
                        .node
                        .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )?
                        .CurrentExpandCollapseState()?
                        == ExpandCollapseState_Collapsed,
                },
                Action::Focus => Operation::Focus {
                    entry: match (focused, b.editor, b.selection) {
                        (true, Editor::Native, Some((start, end))) => Some(if start == end {
                            Entry::Insert
                        } else {
                            Entry::ReplaceSelection
                        }),
                        (true, Editor::Value, _) => Some(Entry::Append),
                        _ => None,
                    },
                },
            }
        };
        Ok(ControlState {
            label: c.label.clone(),
            role: c.role.0,
            focused,
            operation,
        })
    }

    fn observe(
        &mut self,
        window: &Window,
        view: View,
        ticket: &Ticket,
    ) -> Reply<Vec<ControlState>> {
        inventory::check(window)?;
        let target = self.focus(ticket).map_err(|_| Failure::Unavailable)?;
        if target.secure {
            return Err(Failure::Protected);
        }
        let binding = self.bound(&target).map_err(|_| Failure::Stale)?;
        if !binding.os.matches(window) || target.window != window.title {
            return Err(Failure::Stale);
        }
        let controls = self.agent_scan(binding, view, ticket)?;
        // One look-ahead record signals output clipping; retain the complete
        // order locally, including the undisplayed tail, for revalidation.
        let mut rows = Vec::new();
        for control in controls.iter().take(MAX_CONTROLS + 1) {
            if !ticket.pending() {
                return Err(Failure::Cancelled);
            }
            rows.push(
                self.state(binding, control)
                    .map_err(|_| Failure::Unavailable)?,
            );
        }
        self.verify(&target, ticket).map_err(|_| Failure::Stale)?;
        inventory::check(window)?;
        self.controls = Some(controls);
        Ok(rows)
    }

    fn apply_plan(&mut self, plan: Plan, ticket: &Ticket) -> Reply<Effect> {
        inventory::check(&plan.window)?;
        let b = self.bound.as_ref().ok_or(Failure::Stale)?;
        if !b.os.matches(&plan.window) || b.target.window != plan.window.title {
            return Err(Failure::Stale);
        }
        self.verify(&b.target, ticket).map_err(|_| Failure::Stale)?;
        let view = match plan.action {
            Request::Invoke => View::Buttons,
            _ => View::Fields,
        };
        let fresh = self.agent_scan(b, view, ticket)?;
        let old = self
            .checked_control(&fresh, plan.index, ticket)
            .map_err(|_| Failure::Stale)?;
        if self.state(b, old).map_err(|_| Failure::Unavailable)? != plan.control {
            return Err(Failure::Stale);
        }
        inventory::check(&plan.window)?;
        let sent = match &plan.action {
            Request::Focus | Request::Invoke => self.act(b, old, ticket),
            Request::EnterText(text) => {
                if old.action != Action::Focus
                    || !self.same(&old.node, &b.focus).map_err(|_| Failure::Stale)?
                {
                    return Err(Failure::Stale);
                }
                self.enter(&b.target.clone(), text, ticket)
            }
        };
        // The owner upgrades any error after ticket.start() to Uncertain.
        sent.map(|_| plan.effect()).map_err(|_| {
            if ticket.pending() {
                Failure::Stale
            } else {
                Failure::Cancelled
            }
        })
    }
}
