//! Bounded macOS Accessibility queries. No UI or screen data is read on launch.
use crate::{
    Result,
    desktop::{Backend, Command, Proposal, Target},
    tools::normal,
};
use objc2_foundation::NSString;
use std::{
    collections::VecDeque,
    ffi::c_void,
    ptr::null,
    time::{Duration, Instant},
};

#[cfg(debug_assertions)]
mod fixture;
#[cfg(debug_assertions)]
pub use fixture::test_local_controls;

mod grid;
mod selection;
use selection::Selection;

type Ref = *const c_void;
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXUIElementCreateSystemWide() -> Ref;
    fn AXUIElementSetMessagingTimeout(node: Ref, timeout: f32) -> i32;
    fn AXUIElementCopyAttributeValue(node: Ref, key: Ref, value: *mut Ref) -> i32;
    fn AXUIElementIsAttributeSettable(node: Ref, key: Ref, settable: *mut u8) -> i32;
    fn AXUIElementSetAttributeValue(node: Ref, key: Ref, value: Ref) -> i32;
    fn AXUIElementPerformAction(node: Ref, action: Ref) -> i32;
    fn AXUIElementGetPid(node: Ref, pid: *mut i32) -> i32;
    fn AXUIElementGetTypeID() -> usize;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: Ref;
    fn CFRelease(obj: Ref);
    fn CFRetain(obj: Ref) -> Ref;
    fn CFEqual(a: Ref, b: Ref) -> u8;
    fn CFGetTypeID(obj: Ref) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: Ref) -> u8;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(items: Ref) -> isize;
    fn CFArrayGetValueAtIndex(items: Ref, index: isize) -> Ref;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventCreateScrollWheelEvent(source: Ref, units: u32, axes: u32, delta: i32, ...) -> Ref;
    fn CGEventPostToPid(pid: i32, event: Ref);
}
fn key(s: &str) -> objc2::rc::Retained<NSString> {
    NSString::from_str(s)
}
fn ptr(s: &NSString) -> Ref {
    std::ptr::from_ref(s).cast()
}
struct Owned(Ref);
impl Owned {
    fn new(p: Ref) -> Result<Self> {
        if p.is_null() {
            Err("A desktop element is no longer available.".into())
        } else {
            Ok(Self(p))
        }
    }
    fn same(&self, rhs: &Self) -> bool {
        // SAFETY: both handles are retained CF objects.
        unsafe { CFEqual(self.0, rhs.0) != 0 }
    }
    fn value(&self, s: &str) -> Option<Self> {
        let name = key(s);
        let mut out = null();
        // SAFETY: self is an AX node. The CFString and out pointer live throughout.
        unsafe {
            AXUIElementSetMessagingTimeout(self.0, 0.075);
            if AXUIElementCopyAttributeValue(self.0, ptr(&name), &mut out) == 0 {
                Self::new(out).ok()
            } else {
                None
            }
        }
    }
    fn element(&self, attribute: &str) -> Option<Self> {
        let value = self.value(attribute)?;
        // SAFETY: value was returned at +1 by the AX service.
        (unsafe { CFGetTypeID(value.0) == AXUIElementGetTypeID() }).then_some(value)
    }
    fn text(&self, attribute: &str) -> Option<String> {
        let value = self.value(attribute)?;
        // SAFETY: NSString and CFString are toll-free bridged. Type checked
        // first. Conversion copies the string before the CF object is released.
        unsafe {
            if CFGetTypeID(value.0) != CFStringGetTypeID() {
                return None;
            }
            let s = &*value.0.cast::<NSString>();
            if s.len() > 1024 {
                return None;
            }
            let text = s.to_string();
            let text = text.trim();
            (!text.is_empty() && text.len() <= 768 && !text.chars().any(char::is_control))
                .then(|| text.to_owned())
        }
    }
    fn boolean(&self, key: &str) -> Option<bool> {
        let v = self.value(key)?;
        // SAFETY: verify the CF object before reading a boolean.
        unsafe { (CFGetTypeID(v.0) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(v.0) != 0) }
    }
    fn pid(&self) -> Option<i32> {
        let mut pid = 0;
        // SAFETY: AX node and initialized output parameter.
        (unsafe { AXUIElementGetPid(self.0, &mut pid) } == 0 && pid > 0).then_some(pid)
    }
    fn settable(&self, name: &str) -> bool {
        let mut result = 0u8;
        // SAFETY: this method is called only with an AX node.
        unsafe {
            AXUIElementIsAttributeSettable(self.0, ptr(&key(name)), &mut result) == 0 && result != 0
        }
    }
    fn children(&self, limit: usize) -> Vec<Self> {
        let Some(items) = self
            .value("AXVisibleChildren")
            .or_else(|| self.value("AXChildren"))
        else {
            return vec![];
        };
        // SAFETY: the copied array retains its children until we have taken
        // ownership of each AX node kept beyond this function.
        unsafe {
            if CFGetTypeID(items.0) != CFArrayGetTypeID() {
                return vec![];
            }
            (0..CFArrayGetCount(items.0).min(limit as isize))
                .filter_map(|i| {
                    let child = CFArrayGetValueAtIndex(items.0, i);
                    if child.is_null() || CFGetTypeID(child) != AXUIElementGetTypeID() {
                        None
                    } else {
                        Some(Self(CFRetain(child)))
                    }
                })
                .collect()
        }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a non-null +1 returned by Create, Copy, or CFRetain.
        unsafe { CFRelease(self.0) }
    }
}
pub fn trusted() -> bool {
    // SAFETY: no arguments and no permission prompt.
    unsafe { AXIsProcessTrusted() != 0 }
}
#[derive(Default)]
pub struct Native {
    focus: Option<Owned>,
    window: Option<Owned>,
    epoch: u64,
    selection: Option<Selection>,
    targets: Vec<(String, Owned)>,
    pinned: Option<grid::Hit>,
}
impl Native {
    fn tree(&self, fields: bool) -> Result<Vec<(String, Owned)>> {
        let deadline = Instant::now() + Duration::from_millis(280);
        let mut queue = VecDeque::from(
            self.window
                .as_ref()
                .ok_or("No focused window")?
                .children(257),
        );
        let window = self.window.as_ref().ok_or("Window changed.")?;
        let pid = window.pid().ok_or("Window lost.")?;
        let mut count = queue.len();
        if count > 256 {
            return Err("Too many controls. Narrow the view first.".into());
        }
        let mut hits = vec![];
        while let Some(node) = queue.pop_front() {
            if Instant::now() > deadline {
                return Err("This app took too long to answer. Try a smaller window.".into());
            }
            if node.same(window) {
                return Err("This app returned a circular list of controls.".into());
            }
            if node.pid() != Some(pid)
                || node.boolean("AXHidden") == Some(true)
                || node.boolean("AXContainsProtectedContent") == Some(true)
            {
                continue;
            }
            let role = node.text("AXRole").unwrap_or_default();
            if matches!(role.as_str(), "AXTextField" | "AXTextArea" | "AXComboBox") {
                if fields && let Some(label) = field_label(&node, &role) {
                    hits.push((label, node));
                }
            } else if matches!(
                role.as_str(),
                "AXButton"
                    | "AXLink"
                    | "AXMenuButton"
                    | "AXPopUpButton"
                    | "AXCheckBox"
                    | "AXRadioButton"
                    | "AXTab"
                    | "AXDisclosureTriangle"
            ) {
                if !fields
                    && node.boolean("AXEnabled") == Some(true)
                    && let Some(label) = node
                        .text("AXTitle")
                        .or_else(|| node.text("AXDescription"))
                        .or_else(|| node.text("AXHelp"))
                {
                    hits.push((label, node));
                }
            } else if !matches!(
                role.as_str(),
                "AXTextField" | "AXTextArea" | "AXStaticText" | "AXSecureTextField" | "AXImage"
            ) {
                let more = node.children(257 - count);
                if more.iter().any(|child| node.same(child)) {
                    return Err("This app returned a circular list of controls.".into());
                }
                count += more.len();
                if count > 256 {
                    return Err("Too many controls. Narrow the view first.".into());
                }
                queue.extend(more);
            }
        }
        if Instant::now() > deadline {
            return Err("This app took too long to answer. Try a smaller window.".into());
        }
        Ok(hits)
    }
    fn snapshot(&mut self, t: &Target, fields: bool) -> Result<Vec<String>> {
        if &self.focus()? != t || t.secure {
            return Err("Window changed or protected.".into());
        }
        self.targets.clear();
        let targets = self.tree(fields)?;
        if &self.focus()? != t {
            return Err("The window changed while I was reading it.".into());
        }
        let labels = targets.iter().map(|(label, _)| label.clone()).collect();
        self.targets = targets;
        Ok(labels)
    }
    fn focus_field(&mut self, t: &Target, label: &str, selected: Option<usize>) -> Result<Target> {
        let found = self.tree(true)?;
        let chosen = checked_control(&self.targets, &found, label, selected, Owned::same)?;
        let (name, field) = &found[chosen];
        let changed = "The field changed. I left it alone.";
        let role = field.text("AXRole").ok_or(changed)?;
        if field_label(field, &role).as_ref() != Some(name) || &self.focus()? != t {
            return Err(changed.into());
        }
        // SAFETY: retained AX node, checked public editor in this window. No
        // click, value read or typing. The system owns the CFBoolean constant.
        let confirmed = unsafe {
            AXUIElementSetAttributeValue(field.0, ptr(&key("AXFocused")), kCFBooleanTrue) == 0
        };
        let unconfirmed = "I couldn't verify focus. Check the field before typing.";
        if !confirmed {
            return Err(unconfirmed.into());
        }
        let active = self.focus().map_err(|_| unconfirmed)?;
        if active.secure
            || !active.editable
            || active.pid != t.pid
            || !self.focus.as_ref().is_some_and(|node| node.same(field))
        {
            return Err(unconfirmed.into());
        }
        Ok(active)
    }
    fn click(&mut self, t: &Target, label: &str, selected: Option<usize>) -> Result<String> {
        let found = self.tree(false)?;
        let changed = "The control changed. No click sent.";
        let chosen = checked_control(&self.targets, &found, label, selected, Owned::same)?;
        let button = &found[chosen].1;
        if &self.focus()? != t {
            return Err(changed.into());
        }
        // SAFETY: button was rediscovered in the same window and checked by CF identity.
        if unsafe { AXUIElementPerformAction(button.0, ptr(&key("AXPress"))) } != 0 {
            return Err(
                "The app did not confirm the press. Check its state before retrying.".into(),
            );
        }
        Ok(format!("Pressed {label}."))
    }
}
fn field_label(node: &Owned, role: &str) -> Option<String> {
    if !matches!(role, "AXTextField" | "AXTextArea" | "AXComboBox")
        || protected(role, &node.text("AXSubrole").unwrap_or_default())
        || node.boolean("AXContainsProtectedContent") == Some(true)
        || node.boolean("AXHidden") == Some(true)
        || node.boolean("AXEnabled") != Some(true)
        || !node.settable("AXSelectedText")
        || !node.settable("AXFocused")
    {
        return None;
    }
    // Never use AXValue or AXSelectedText as a fallback for a missing name.
    Some(
        node.text("AXTitle")
            .or_else(|| node.text("AXPlaceholderValue"))
            .or_else(|| node.text("AXDescription"))
            .unwrap_or_else(|| "Text field".to_owned()),
    )
}

fn protected(role: &str, subrole: &str) -> bool {
    [role, subrole]
        .iter()
        .any(|value| value.contains("Secure") || value.contains("Password"))
}

fn checked_control<T>(
    old: &[(String, T)],
    new: &[(String, T)],
    label: &str,
    selected: Option<usize>,
    same: impl Fn(&T, &T) -> bool,
) -> Result<usize> {
    let changed = "The control changed. No click sent.";
    if let Some(index) = selected {
        if new.get(index).is_none_or(|(s, _)| normal(s) != label)
            || old.len() != new.len()
            || !old
                .iter()
                .zip(new)
                .all(|((a, x), (b, y))| a == b && same(x, y))
        {
            return Err(changed.into());
        }
        return Ok(index);
    }
    let unique = |list: &[(String, T)]| {
        let mut results = list
            .iter()
            .enumerate()
            .filter(|(_, (s, _))| normal(s) == label);
        let (first, _) = results.next()?;
        results.next().is_none().then_some(first)
    };
    let a = unique(old).ok_or(changed)?;
    let b = unique(new).ok_or(changed)?;
    if old[a].0 != new[b].0 || !same(&old[a].1, &new[b].1) {
        return Err(changed.into());
    }
    Ok(b)
}
impl Backend for Native {
    fn browser(&self, pid: i32) -> bool {
        use objc2::{class, msg_send, rc::Retained, runtime::AnyObject};
        // SAFETY: Public AppKit methods, querying the just-observed PID only.
        // A web page, tab title or window title never identifies a browser.
        unsafe {
            let app: Option<Retained<AnyObject>> = msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier:pid];
            let Some(app) = app else {
                return false;
            };
            let bundle: Option<Retained<NSString>> = msg_send![&*app, bundleIdentifier];
            bundle.is_some_and(|b| crate::desktop::shortcut::known_bundle(&b.to_string()))
        }
    }
    fn focus(&mut self) -> Result<Target> {
        if !trusted() {
            return Err("Allow BurnOS in System Settings, Privacy & Security, Accessibility. Then ask again.".into());
        }
        // SAFETY: system is a newly created AX root.
        let system = Owned::new(unsafe { AXUIElementCreateSystemWide() })?;
        let app = system
            .element("AXFocusedApplication")
            .ok_or("Focus an application first.")?;
        self.probe(app)
    }
    fn selected_text(&mut self, t: &Target) -> Result<String> {
        use crate::desktop::{SELECT_TEXT, SELECTION_MAX};
        if t.secure || self.focus()? != *t {
            return Err(SELECT_TEXT.into());
        }
        let selection = |field: &Owned| -> Result<Selection> {
            let role = field.text("AXRole").ok_or(SELECT_TEXT)?;
            if !matches!(
                role.as_str(),
                "AXTextField" | "AXTextArea" | "AXComboBox" | "AXWebArea" | "AXStaticText"
            ) || protected(&role, &field.text("AXSubrole").unwrap_or_default())
                || field.boolean("AXContainsProtectedContent") == Some(true)
            {
                return Err(SELECT_TEXT.into());
            }
            field
                .selection()
                .filter(|r| r.length > 0 && r.length <= SELECTION_MAX as isize)
                .ok_or_else(|| SELECT_TEXT.into())
        };
        let read = |field: &Owned, range: Selection| -> Result<String> {
            let value = field.value("AXSelectedText").ok_or(SELECT_TEXT)?;
            // SAFETY: the owned value lives throughout the copy. Only a
            // type-checked CFString is bridged, bounded in UTF-16 units.
            unsafe {
                if CFGetTypeID(value.0) != CFStringGetTypeID() {
                    return Err(SELECT_TEXT.into());
                }
                let text = &*value.0.cast::<NSString>();
                if text.len_utf16() != range.length as usize {
                    return Err(SELECT_TEXT.into());
                }
                Ok(text.to_string())
            }
        };
        let field = self.focus.as_ref().ok_or(SELECT_TEXT)?;
        let range = selection(field)?;
        let text = read(field, range)?;
        if self.focus()? != *t {
            return Err(SELECT_TEXT.into());
        }
        let field = self.focus.as_ref().ok_or(SELECT_TEXT)?;
        if selection(field)? != range || read(field, range)? != text {
            return Err(SELECT_TEXT.into());
        }
        Ok(text)
    }
    fn labels(&mut self, t: &Target) -> Result<Vec<String>> {
        self.snapshot(t, false)
    }
    fn fields(&mut self, t: &Target) -> Result<Vec<String>> {
        self.snapshot(t, true)
    }
    fn window_bounds(&mut self, t: &Target) -> Result<crate::desktop::Bounds> {
        if t.secure || self.focus()? != *t {
            return Err("Focus changed or protected.".into());
        }
        self.window
            .as_ref()
            .and_then(Owned::bounds)
            .ok_or_else(|| "Unable to locate that window.".into())
    }
    fn pin_point(&mut self, t: &Target, p: crate::desktop::Point) -> Result<()> {
        self.pinned = None;
        self.pinned = Some(self.hit(t, p)?);
        Ok(())
    }
    fn locations(
        &mut self,
        t: &Target,
        indexes: &[usize],
    ) -> Result<Vec<Option<crate::desktop::Bounds>>> {
        if t.secure || indexes.len() > 4 || self.focus()? != *t {
            return Ok(vec![]);
        }
        let start = Instant::now();
        let bounds = indexes
            .iter()
            .map(|i| {
                if start.elapsed() > Duration::from_millis(90) {
                    return None;
                }
                self.targets.get(*i)?.1.bounds()
            })
            .collect();
        if self.focus()? != *t {
            return Ok(vec![]);
        }
        Ok(bounds)
    }
    fn focus_for_entry(&mut self, p: &Proposal) -> Result<Target> {
        let Command::FocusField(label) = &p.command else {
            return Err("Select a field first.".into());
        };
        self.focus_field(&p.target, label, p.selected_index())
    }
    fn dispatch(&mut self, p: &Proposal) -> Result<String> {
        if p.target.secure || self.focus()? != p.target {
            return Err("Focus changed or protected.".into());
        }
        let pid = p.target.pid;
        match &p.command {
            Command::Point(pick) => self.click_at(&p.target, *pick),
            Command::FocusField(_) => self
                .focus_for_entry(p)
                .map(|_| "Field focused. Say type, then the text.".into()),
            Command::Click(label) => self.click(&p.target, label, p.selected_index()),
            Command::Type(text) => {
                if !p.target.editable {
                    return Err("Select an editable field first.".into());
                }
                let field = self.focus.as_ref().ok_or("Focus lost.")?;
                let expected = self
                    .selection
                    .and_then(|range| range.end_after(text))
                    .ok_or("Select a text insertion point.")?;
                // SAFETY: both strings live for the call. AXSelectedText replaces
                // just the selection. Never fall back to clipboard or synthetic Enter.
                let code = unsafe {
                    AXUIElementSetAttributeValue(
                        field.0,
                        ptr(&key("AXSelectedText")),
                        ptr(&key(text)),
                    )
                };
                if code != 0 || field.selection() != Some(expected) {
                    return Err(
                        "The app did not confirm insertion. Check the text before retrying.".into(),
                    );
                }
                self.selection = Some(expected);
                Ok("Inserted text.".into())
            }
            Command::Scroll(delta) => {
                // SAFETY: line units, one vertical axis and no variadic extras.
                let event =
                    Owned::new(unsafe { CGEventCreateScrollWheelEvent(null(), 1, 1, *delta) })?;
                // SAFETY: event is alive and PID was checked against the foreground.
                unsafe { CGEventPostToPid(pid, event.0) }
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
                // SAFETY: both events are allocated before delivery. Key/flags are
                // selected locally and sent to the just-validated process only.
                unsafe {
                    let down = Owned::new(CGEventCreateKeyboardEvent(null(), code, true))?;
                    let up = Owned::new(CGEventCreateKeyboardEvent(null(), code, false))?;
                    for event in [&down, &up] {
                        CGEventSetFlags(event.0, flags);
                        CGEventPostToPid(pid, event.0);
                    }
                }
                Ok("Sent keyboard shortcut.".into())
            }
        }
    }
}
impl Native {
    fn probe(&mut self, app: Owned) -> Result<Target> {
        let mut pid = 0;
        // SAFETY: app is a checked AX node. pid is an initialized out pointer.
        if unsafe { AXUIElementGetPid(app.0, &mut pid) } != 0
            || pid <= 0
            || pid == std::process::id() as i32
        {
            return Err("Focus another app first.".into());
        }
        let window = app
            .element("AXFocusedWindow")
            .ok_or("Select a window first.")?;
        if window.same(&app) || window.pid() != Some(pid) {
            return Err("This application has no distinct focused window.".into());
        }
        let field = app
            .element("AXFocusedUIElement")
            .filter(|e| e.pid() == Some(pid) && !e.same(&app))
            .ok_or("Select a control in the front window.")?;
        let role = field
            .text("AXRole")
            .ok_or("I couldn't verify the focused control.")?;
        let sub = field.text("AXSubrole").unwrap_or_default();
        let secure = protected(&role, &sub)
            || field.boolean("AXContainsProtectedContent") == Some(true)
            || window.boolean("AXContainsProtectedContent") == Some(true);
        let selection = if !secure
            && matches!(
                role.as_str(),
                "AXTextField" | "AXTextArea" | "AXComboBox" | "AXWebArea"
            )
            && field.boolean("AXEnabled") == Some(true)
            && field.settable("AXSelectedText")
        {
            field.selection()
        } else {
            None
        };
        let editable = selection.is_some();
        let focus = Some(field);
        let title = if secure {
            "Protected window".into()
        } else {
            window
                .text("AXTitle")
                .or_else(|| app.text("AXTitle"))
                .unwrap_or_else(|| format!("App {pid}"))
        };
        if self.selection != selection
            || !self
                .window
                .as_ref()
                .is_some_and(|previous| previous.same(&window))
            || match (&self.focus, &focus) {
                (None, None) => false,
                (Some(a), Some(b)) => !a.same(b),
                _ => true,
            }
        {
            self.pinned = None;
            self.epoch = self.epoch.wrapping_add(1);
            self.targets.clear();
        }
        self.selection = selection;
        self.focus = focus;
        self.window = Some(window);
        let focus = format!("{} {}", role.trim_start_matches("AX"), self.epoch);
        Ok(Target {
            pid,
            window: title,
            focus,
            secure,
            editable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_titles_cannot_retarget_an_approved_press() {
        let old = [
            ("A".to_string(), 1),
            ("B".to_string(), 2),
            ("A".to_string(), 3),
        ];
        let mut new = old.clone();
        assert_eq!(
            checked_control(&old, &new, "a", Some(2), PartialEq::eq).unwrap(),
            2
        );
        assert!(checked_control(&old, &new, "a", None, PartialEq::eq).is_err());
        new.swap(0, 2);
        assert!(checked_control(&old, &new, "a", Some(2), PartialEq::eq).is_err());
        assert_eq!(
            checked_control(&old, &new, "b", None, PartialEq::eq).unwrap(),
            1
        );
        new[1].1 = 4;
        assert!(checked_control(&old, &new, "b", None, PartialEq::eq).is_err());
        assert!(checked_control(&old, &old[..1], "a", Some(0), PartialEq::eq).is_err());
    }
}
