//! Windows Calculator. Retain the actual UIA elements seen at review,
//! including both readouts. No caption matching, focus changes or SendInput.
//! IDs come from Microsoft's CalculatorUITestFramework and Calculator.xaml.
use super::*;
use crate::desktop::calculator::{CHANGED as MOVED, Progress, Step, UNVERIFIED};
use std::collections::HashMap;

const VALUE: &str = "CalculatorResults";
const FORMULA: &str = "CalculatorExpression";

pub(super) struct Pad {
    id: u64,
    os: Foreground,
    window: Node,
    display: Node,
    formula: Node,
    buttons: HashMap<char, Node>,
}

fn id_for(key: char) -> Result<String> {
    Ok(match key {
        '0'..='9' => format!("num{key}Button"),
        '+' => "plusButton".into(),
        '-' => "minusButton".into(),
        '*' => "multiplyButton".into(),
        '/' => "divideButton".into(),
        '=' => "equalButton".into(),
        _ => return Err(UNVERIFIED.into()),
    })
}

impl Session {
    fn bind_pad(&self, ticket: &Ticket, s: &Step) -> Result<Pad> {
        let os = Foreground::current()?;
        os.check()?;
        if !ticket.pending() || os.pid != s.pid {
            return Err(MOVED.into());
        }
        let mut wanted = HashMap::new();
        for k in s.keys.chars() {
            wanted.insert(id_for(k)?, k);
        }
        let (mut display, mut formula, mut buttons) = (None, None, HashMap::new());
        // SAFETY: all UIA calls are on the owning COM apartment. Only the
        // reviewed Calculator instance is eligible. This local clone of the
        // structural cache adds identifiers, never names or document text.
        unsafe {
            let window = self.ui.ElementFromHandle(HWND(os.window))?;
            if window.CurrentProcessId()? != s.pid || window.CurrentIsPassword()?.as_bool() {
                return Err(MOVED.into());
            }
            let cache = self.cache.Clone()?;
            cache.AddProperty(UIA_AutomationIdPropertyId)?;
            let mut queue = VecDeque::from([window.clone()]);
            let mut remaining = MAX_NODES;
            while let Some(parent) = queue.pop_front() {
                if !ticket.pending() {
                    return Err(EXPIRED.into());
                }
                let list = match parent.FindAllBuildCache(TreeScope_Children, &self.all, &cache) {
                    Ok(list) => list,
                    Err(e) if e.code().is_ok() => continue,
                    Err(e) => return Err(e.into()),
                };
                let count = list.Length()?;
                remaining = remaining
                    .checked_sub(usize::try_from(count)?)
                    .ok_or(LIMIT)?;
                for i in 0..count {
                    if !ticket.pending() {
                        return Err(EXPIRED.into());
                    }
                    let n = list.GetElement(i)?;
                    if n.CachedProcessId()? != s.pid || n.CachedIsPassword()?.as_bool() {
                        continue;
                    }
                    let role = n.CachedControlType()?;
                    if matches!(role, UIA_DocumentControlTypeId | UIA_EditControlTypeId) {
                        continue;
                    }
                    let id = n.CachedAutomationId()?;
                    if id.len() > 128 {
                        return Err(UNVERIFIED.into());
                    }
                    let id = String::from_utf16(&id)?;
                    if id == VALUE || id == FORMULA {
                        let slot = if id == VALUE {
                            &mut display
                        } else {
                            &mut formula
                        };
                        if slot.replace(n).is_some() {
                            return Err(UNVERIFIED.into());
                        }
                    } else if let Some(&k) = wanted.get(&id) {
                        if role != UIA_ButtonControlTypeId
                            || n.CachedIsOffscreen()?.as_bool()
                            || !n.CachedIsEnabled()?.as_bool()
                            || buttons.insert(k, n).is_some()
                        {
                            return Err(MOVED.into());
                        }
                    } else if role != UIA_ButtonControlTypeId && role != UIA_TextControlTypeId {
                        queue.push_back(n);
                    }
                }
            }
            if buttons.len() != wanted.len() {
                return Err("I couldn’t verify the Calculator keypad. No input sent.".into());
            }
            Ok(Pad {
                id: s.id,
                os,
                window,
                display: display.ok_or(UNVERIFIED)?,
                formula: formula.ok_or(UNVERIFIED)?,
                buttons,
            })
        }
    }

    fn pad_check(&self, t: &Ticket, pad: &Pad, n: &Node, id: &str) -> Result<()> {
        let (_, secure) = self.path(n, &pad.window, pad.os.pid, t)?;
        if secure || !t.pending() {
            return Err(MOVED.into());
        }
        // SAFETY: retained UIA node on the owning worker. Recheck both role
        // and privacy before reading a name or acquiring the Invoke pattern.
        unsafe {
            let role = n.CurrentControlType()?;
            if matches!(role, UIA_DocumentControlTypeId | UIA_EditControlTypeId)
                || n.CurrentIsPassword()?.as_bool()
                || n.CurrentIsOffscreen()?.as_bool()
                || !n.CurrentIsEnabled()?.as_bool()
                || !n
                    .CurrentAutomationId()?
                    .iter()
                    .copied()
                    .eq(id.encode_utf16())
            {
                return Err(MOVED.into());
            }
        }
        Ok(())
    }

    fn pad_display(&self, t: &Ticket, p: &Pad, s: &Step) -> Result<Progress> {
        p.os.check()?;
        // SAFETY: window is borrowed from a revalidated foreground instance.
        let live = unsafe { self.ui.ElementFromHandle(HWND(p.os.window))? };
        if !self.same(&live, &p.window)? || p.os.pid != s.pid {
            return Err(MOVED.into());
        }
        let read = |node: &Node, id| -> Result<String> {
            self.pad_check(t, p, node, id)?;
            // SAFETY: the exact public display was just checked on this worker.
            let name = unsafe { node.CurrentName()? };
            if name.len() > 128 {
                return Err(UNVERIFIED.into());
            }
            Ok(String::from_utf16(&name)?)
        };
        let display = read(&p.display, VALUE)?;
        let formula = read(&p.formula, FORMULA)?;
        p.os.check()?;
        if !t.pending() {
            return Err(EXPIRED.into());
        }
        s.windows(&display, &formula)
    }

    pub(in crate::platform::win_access) fn calculator(
        &mut self,
        ticket: &Ticket,
        s: &Step,
    ) -> Result<Progress> {
        let prior = self.pad.take();
        let p = if s.bind {
            self.clear();
            self.bind_pad(ticket, s)?
        } else {
            prior.filter(|p| p.id == s.id).ok_or(MOVED)?
        };
        let progress = self.pad_display(ticket, &p, s)?;
        if progress == Progress::Sent {
            let key = s.key.ok_or(MOVED)?;
            let button = p.buttons.get(&key).ok_or(MOVED)?;
            self.pad_check(ticket, &p, button, &id_for(key)?)?;
            // SAFETY: the same process, exact retained control and display
            // must all still agree. Each COM ticket may invoke at most once.
            unsafe {
                if button.CurrentControlType()? != UIA_ButtonControlTypeId {
                    return Err(MOVED.into());
                }
                let invoke = button
                    .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?;
                if self.pad_display(ticket, &p, s)? != Progress::Sent {
                    return Err(MOVED.into());
                }
                p.os.check()?;
                if !ticket.start() {
                    return Err(EXPIRED.into());
                }
                invoke.Invoke().map_err(|_| UNKNOWN)?;
            }
        }
        if s.bind || progress != Progress::Verified {
            self.pad = Some(p);
        }
        Ok(progress)
    }
}
