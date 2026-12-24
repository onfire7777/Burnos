//! Desktop approval bridge. All operating-system access goes through the injected provider.
#![forbid(unsafe_code)]
use super::{AxError as E, adapter::Active, *};
use crate::desktop::{Backend, Bounds, Command, Point, Proposal, Target};
use std::time::Duration;

#[derive(Clone)]
struct Choice<H> {
    handle: H,
    identity: ElementIdentity,
    id: ElementId,
}
type Choices<H> = Vec<(String, Choice<H>)>;

pub struct Native<P: AxProvider = LiveAxProvider, C: AxClock = SystemClock> {
    pub(super) ax: MacAxAdapter<P, C>,
    pub(super) active: Option<Active<P::Element>>,
    epoch: u64,
    choices: Choices<P::Element>,
    fields: bool,
    pinned: Option<grid::Hit<P::Element>>,
}
impl Default for Native {
    fn default() -> Self {
        Self::with_provider_and_clock(LiveAxProvider, SystemClock::default())
    }
}
impl<P: AxProvider, C: AxClock> Native<P, C> {
    pub fn with_provider_and_clock(provider: P, clock: C) -> Self {
        Self {
            ax: MacAxAdapter::with_provider_and_clock(provider, clock, AxLimits::default()),
            active: None,
            epoch: 0,
            choices: vec![],
            fields: false,
            pinned: None,
        }
    }
    pub fn provider(&self) -> &P {
        self.ax.provider()
    }
    pub fn provider_mut(&mut self) -> &mut P {
        self.ax.provider_mut()
    }
    fn invalidate(&mut self) {
        self.active = None;
        self.pinned = None;
        self.choices.clear();
        self.ax.elements.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }
    fn checked(&mut self, t: &Target) -> Result<&Active<P::Element>> {
        if t.secure || self.focus()? != *t {
            return Err(E::stale().into());
        }
        self.active.as_ref().ok_or_else(|| E::stale().into())
    }
    fn tree(&mut self, t: &Target, fields: bool) -> Result<Choices<P::Element>> {
        let w = self.checked(t)?.window.clone();
        let id = self.ax.bind_window(w);
        let v = self.ax.walk(id, ReadPolicy::PublicMetadataOnly, true)?;
        self.checked(t)?;
        let mut choices = vec![];
        for n in v.items {
            let s = n.state;
            let wanted = if fields {
                s.editable && matches!(s.role.as_str(), "AXTextField" | "AXTextArea" | "AXComboBox")
            } else {
                s.enabled != Some(false)
                    && matches!(
                        s.role.as_str(),
                        "AXButton"
                            | "AXLink"
                            | "AXMenuButton"
                            | "AXPopUpButton"
                            | "AXCheckBox"
                            | "AXRadioButton"
                            | "AXTab"
                            | "AXDisclosureTriangle"
                    )
            };
            if wanted && let Some(label) = s.label.as_ref() {
                let b = self.ax.elements.get(&s.id).ok_or_else(E::stale)?;
                choices.push((
                    label.clone(),
                    Choice {
                        handle: b.node.clone(),
                        identity: b.identity.clone(),
                        id: s.id,
                    },
                ));
            }
        }
        Ok(choices)
    }
    fn snapshot(&mut self, t: &Target, fields: bool) -> Result<Vec<String>> {
        self.choices.clear();
        self.fields = fields;
        self.choices = self.tree(t, fields)?;
        Ok(self.choices.iter().map(|v| v.0.clone()).collect())
    }
    fn chosen(&mut self, p: &Proposal, label: &str, fields: bool) -> Result<ElementId> {
        if self.fields != fields {
            return Err(E::invalid().into());
        }
        let old = std::mem::take(&mut self.choices);
        let new = self.tree(&p.target, fields)?;
        let index = checked_control(&old, &new, label, p.selected_index(), |a, b| {
            a.handle == b.handle && a.identity == b.identity
        })
        .map_err(|_| E::stale())?;
        Ok(new[index].1.id)
    }
}
impl<P: AxProvider, C: AxClock> Backend for Native<P, C> {
    fn calculator(
        &mut self,
        step: &crate::desktop::calculator::Step,
    ) -> Result<crate::desktop::calculator::Progress> {
        self.invalidate();
        self.ax.calculate(step)
    }
    fn browser(&self, pid: i32) -> bool {
        self.provider().is_known_browser(pid)
    }
    fn focus(&mut self) -> Result<Target> {
        let active = match self.ax.active() {
            Ok(a) => a,
            Err(e) => {
                self.invalidate();
                return Err(e.into());
            }
        };
        if self.active.as_ref().is_none_or(|b| {
            b.window.node != active.window.node
                || b.window.pid != active.window.pid
                || b.window.info.title != active.window.info.title
                || b.field != active.field
                || b.role != active.role
                || b.subrole != active.subrole
                || b.secure != active.secure
                || b.range != active.range
        }) {
            self.invalidate();
        }
        let t = Target {
            pid: active.window.pid,
            window: active.window.info.title.clone(),
            secure: active.secure,
            editable: active.range.is_some(),
            focus: format!("{} {}", active.role.trim_start_matches("AX"), self.epoch),
        };
        self.active = Some(active);
        Ok(t)
    }
    fn selected_text(&mut self, t: &Target) -> Result<String> {
        let a = self.checked(t)?.clone();
        Ok(self.ax.selection_text(&a.window, &a.field, a.range)?)
    }
    fn labels(&mut self, t: &Target) -> Result<Vec<String>> {
        self.snapshot(t, false)
    }
    fn fields(&mut self, t: &Target) -> Result<Vec<String>> {
        self.snapshot(t, true)
    }
    fn window_bounds(&mut self, t: &Target) -> Result<Bounds> {
        self.checked(t)?
            .window
            .info
            .bounds
            .ok_or_else(|| E::invalid().into())
    }
    fn pin_point(&mut self, t: &Target, p: Point) -> Result<()> {
        self.pinned = None;
        self.pinned = Some(self.hit(t, p)?);
        Ok(())
    }
    fn locations(&mut self, t: &Target, indexes: &[usize]) -> Result<Vec<Option<Bounds>>> {
        if t.secure || indexes.len() > 4 || self.focus()? != *t {
            return Ok(vec![]);
        }
        let start = self.ax.clock.now();
        let mut result = vec![];
        for i in indexes {
            result.push(
                if let Some((_, c)) = self.choices.get(*i)
                    && self.ax.clock.now().saturating_sub(start) < Duration::from_millis(90)
                {
                    self.ax.bounds(&c.handle)?
                } else {
                    None
                },
            );
        }
        if self.focus()? != *t {
            result.clear()
        }
        Ok(result)
    }
    fn focus_for_entry(&mut self, p: &Proposal) -> Result<Target> {
        let Command::FocusField(label) = &p.command else {
            return Err(E::invalid().into());
        };
        let id = self.chosen(p, label, true)?;
        let prior = self.active.as_ref().ok_or_else(E::stale)?.window.clone();
        let (_, editor) = self.ax.focus_with_handle(id)?;
        let target = self
            .focus()
            .map_err(|_| super::adapter::focus_failure(true))?;
        if target.secure
            || !target.editable
            || self.active.as_ref().is_none_or(|active| {
                active.field != editor
                    || active.window.node != prior.node
                    || active.window.app != prior.app
                    || active.window.pid != prior.pid
                    || active.window.info.title != prior.info.title
            })
        {
            self.invalidate();
            return Err(super::adapter::focus_failure(true).into());
        }
        Ok(target)
    }

    fn dispatch(&mut self, p: &Proposal) -> Result<String> {
        let active = self.checked(&p.target)?.clone();
        let pid = p.target.pid;
        match &p.command {
            Command::Point(point) => {
                let pinned = self.pinned.take().ok_or_else(E::stale)?;
                self.click_at(&p.target, *point, pinned)
            }
            Command::FocusField(label) => {
                let before = active.window.clone();
                let id = self.chosen(p, label, true)?;
                let handle = self
                    .ax
                    .elements
                    .get(&id)
                    .ok_or_else(E::stale)?
                    .node
                    .clone();
                self.ax.focus_element(id)?;
                let target = self
                    .focus()
                    .map_err(|_| super::adapter::focus_failure(true))?;
                let confirmed = self.active.as_ref().is_some_and(|cur| {
                    !target.secure
                        && target.editable
                        && target.pid == p.target.pid
                        && target.window == p.target.window
                        && cur.window.node == before.node
                        && self.ax.is_focus_within(&cur.field, &handle, &cur.window)
                });
                if !confirmed {
                    self.invalidate();
                    return Err(super::adapter::focus_failure(true).into());
                }
                Ok("Field focused. Say type, then the text.".into())
            }
            Command::Click(label) => {
                let id = self.chosen(p, label, false)?;
                self.ax
                    .invoke_action(id, AxAction::Named("AXPress".into()))?;
                Ok(format!("Pressed {label}."))
            }
            Command::Type(text) => {
                if !p.target.editable {
                    return Err(E::invalid().into());
                }
                match self.ax.write_text(
                    &active.window,
                    &active.field,
                    active.range,
                    None,
                    text,
                    TextEntryMode::ReplaceSelection,
                ) {
                    Ok(range) => {
                        if let Some(a) = &mut self.active {
                            a.range = range
                        }
                        Ok("Inserted text.".into())
                    }
                    Err(e) => {
                        self.invalidate();
                        Err(e.into())
                    }
                }
            }
            Command::Scroll(delta) => {
                self.provider()
                    .post_scroll(pid, *delta)
                    .map_err(|s| E::read("scroll", s))?;
                Ok("Sent scroll.".into())
            }
            action => {
                let (code, flags) = match action {
                    Command::Press(k) => (
                        match k.as_str() {
                            "tab" => 48,
                            "enter" | "return" => 36,
                            "escape" => 53,
                            "space" => 49,
                            "left" => 123,
                            "right" => 124,
                            "down" => 125,
                            "up" => 126,
                            "backspace" => 51,
                            _ => return Err("Unknown key".into()),
                        },
                        0,
                    ),
                    Command::Shortcut(shortcut) => {
                        use crate::desktop::Shortcut;
                        let code = match shortcut {
                            Shortcut::NewTab => 17,
                            Shortcut::Find => 3,
                            Shortcut::Back => 33,
                            Shortcut::Forward => 30,
                            Shortcut::Reload => 15,
                            Shortcut::Undo => 6,
                        };
                        (code, 1 << 20)
                    }
                    Command::SwitchTab(forward) => {
                        (48, 1 << 18 | if *forward { 0 } else { 1 << 17 })
                    }
                    Command::Zoom(inside) => (if *inside { 24 } else { 27 }, 1 << 20),
                    _ => return Err("Unsupported desktop request".into()),
                };

                self.provider()
                    .post_key(pid, code, flags)
                    .map_err(|s| E::read("keyboard", s))?;
                Ok("Sent keyboard shortcut.".into())
            }
        }
    }
}
