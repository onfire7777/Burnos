//! Bounded macOS Accessibility queries. No UI or screen data is read on launch.
use crate::{
    Result,
    desktop::{Backend, Command, Proposal, Target},
    tools::{clip, normal},
};
use objc2_foundation::NSString;
use std::{
    collections::VecDeque,
    ffi::c_void,
    ptr::null,
    time::{Duration, Instant},
};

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
    fn CFRelease(obj: Ref);
    fn CFRetain(obj: Ref) -> Ref;
    fn CFEqual(a: Ref, b: Ref) -> u8;
    fn CFGetTypeID(obj: Ref) -> usize;
    fn CFStringGetTypeID() -> usize;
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
            (!text.is_empty()).then(|| clip(text, 190))
        }
    }
    fn settable(&self, name: &str) -> bool {
        let mut result = 0u8;
        // SAFETY: this method is called only with an AX node.
        unsafe {
            AXUIElementIsAttributeSettable(self.0, ptr(&key(name)), &mut result) == 0 && result != 0
        }
    }
    fn children(&self, limit: usize) -> Vec<Self> {
        let Some(items) = self.value("AXChildren") else {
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
    targets: Vec<(String, Owned)>,
}
impl Native {
    fn tree(&self) -> Result<Vec<(String, Owned)>> {
        let deadline = Instant::now() + Duration::from_millis(280);
        let mut queue = VecDeque::from(
            self.window
                .as_ref()
                .ok_or("No focused window")?
                .children(257),
        );
        let mut count = queue.len();
        if count > 256 {
            return Err("Too many controls. Narrow the view first.".into());
        }
        let mut hits = vec![];
        while let Some(node) = queue.pop_front() {
            if Instant::now() > deadline {
                return Err("This app took too long to answer. Try a smaller window.".into());
            }
            let role = node.text("AXRole").unwrap_or_default();
            if matches!(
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
                if let Some(label) = node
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
                count += more.len();
                if count > 256 {
                    return Err("Too many controls. Narrow the view first.".into());
                }
                queue.extend(more);
            }
        }
        Ok(hits)
    }
    fn click(&mut self, t: &Target, label: &str) -> Result<String> {
        let old = self
            .targets
            .iter()
            .find(|(s, _)| normal(s) == label)
            .ok_or("No saved control")?;
        let found = self.tree()?;
        let mut matches = found.into_iter().filter(|(s, _)| normal(s) == label);
        let (_, button) = matches.next().ok_or("The control disappeared.")?;
        if matches.next().is_some() || !button.same(&old.1) || &self.focus()? != t {
            return Err("The control changed. No click sent.".into());
        }
        // SAFETY: button was rediscovered in the same window and checked by CF identity.
        if unsafe { AXUIElementPerformAction(button.0, ptr(&key("AXPress"))) } != 0 {
            return Err("This app declined the press. Check its state before retrying.".into());
        }
        Ok(format!("Pressed {label}."))
    }
}
impl Backend for Native {
    fn focus(&mut self) -> Result<Target> {
        if !trusted() {
            return Err("Allow BurnOS in System Settings, Privacy & Security, Accessibility. Then ask again.".into());
        }
        // SAFETY: system is a newly created AX root.
        let system = Owned::new(unsafe { AXUIElementCreateSystemWide() })?;
        let app = system
            .element("AXFocusedApplication")
            .ok_or("Focus an application first.")?;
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
        let focus = app.element("AXFocusedUIElement");
        let role = focus
            .as_ref()
            .and_then(|e| e.text("AXRole"))
            .unwrap_or_default();
        let sub = focus
            .as_ref()
            .and_then(|e| e.text("AXSubrole"))
            .unwrap_or_default();
        let secure = role.contains("Secure") || sub.contains("Secure") || sub.contains("Password");
        let editable = !secure
            && matches!(
                role.as_str(),
                "AXTextField" | "AXTextArea" | "AXComboBox" | "AXWebArea"
            )
            && focus.as_ref().is_some_and(|f| f.settable("AXSelectedText"));
        let title = window
            .text("AXTitle")
            .or_else(|| app.text("AXTitle"))
            .unwrap_or_else(|| format!("App {pid}"));
        if !self
            .window
            .as_ref()
            .is_some_and(|previous| previous.same(&window))
            || match (&self.focus, &focus) {
                (None, None) => false,
                (Some(a), Some(b)) => !a.same(b),
                _ => true,
            }
        {
            self.epoch = self.epoch.wrapping_add(1);
        }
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
    fn labels(&mut self, t: &Target) -> Result<Vec<String>> {
        if &self.focus()? != t || t.secure {
            return Err("Window changed or protected.".into());
        }
        self.targets = self.tree()?;
        Ok(self
            .targets
            .iter()
            .map(|(label, _)| label.clone())
            .collect())
    }
    fn dispatch(&mut self, p: &Proposal) -> Result<String> {
        if p.target.secure || self.focus()? != p.target {
            return Err("Focus changed or protected.".into());
        }
        let pid = p.target.pid;
        match &p.command {
            Command::Click(label) => self.click(&p.target, label),
            Command::Type(text) => {
                if !p.target.editable {
                    return Err("Select an editable field first.".into());
                }
                let field = self.focus.as_ref().ok_or("Focus lost.")?;
                // SAFETY: both strings live for the call. AXSelectedText replaces
                // just the selection. Never fall back to clipboard or synthetic Enter.
                let code = unsafe {
                    AXUIElementSetAttributeValue(
                        field.0,
                        ptr(&key("AXSelectedText")),
                        ptr(&key(text)),
                    )
                };
                if code != 0 {
                    return Err(
                        "The app did not confirm insertion. Check the text before retrying.".into(),
                    );
                }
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
