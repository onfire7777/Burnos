//! A developer check against our own native process. Never selects a
//! different application or asks macOS to grant Accessibility access.
use super::*;
use crate::desktop::Desktop;
use objc2::{
    class, msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::AnyObject as Obj,
};
use objc2_foundation::{NSDate, NSPoint, NSRect, NSSize};

use objc2_foundation::NSRange;
use std::rc::Rc;

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

struct Sample {
    app: Retained<Obj>,
    window: Retained<Obj>,
    choices: Vec<Retained<Obj>>,
    text: Retained<Obj>,
    search: Retained<Obj>,
    password: Retained<Obj>,
}

impl Sample {
    fn new() -> Self {
        // SAFETY: the entry point checks the AppKit main thread. Every
        // subview has an owning reference for the duration of the test.
        unsafe {
            let app: Retained<Obj> = msg_send![class!(NSApplication), sharedApplication];
            let _: bool = msg_send![&*app,setActivationPolicy:1isize];
            let _: () = msg_send![&*app, finishLaunching];
            let window: Allocated<Obj> = msg_send![class!(NSWindow), alloc];
            let window: Retained<Obj> = msg_send![window,initWithContentRect:rect(30.,70.,340.,250.),styleMask:1usize,backing:2usize,defer:false];
            let _: () = msg_send![&*window,setReleasedWhenClosed:false];
            let _: () = msg_send![&*window,setTitle:&*key("BurnOS controls test")];
            let view: Retained<Obj> = msg_send![&*window, contentView];
            let mut choices = vec![];
            for (i, label) in ["Apply", "Apply", "Options", "Next", "Done", "Disabled"]
                .into_iter()
                .enumerate()
            {
                let button: Allocated<Obj> = msg_send![class!(NSButton), alloc];
                let button: Retained<Obj> =
                    msg_send![button,initWithFrame:rect(15.,218.-i as f64*25.,260.,22.)];
                let _: () = msg_send![&*button,setButtonType:3usize];
                let _: () = msg_send![&*button,setTitle:&*key(label)];
                let _: () = msg_send![&*button,setEnabled:label!="Disabled"];
                let _: () = msg_send![&*view,addSubview:&*button];
                choices.push(button);
            }
            let text: Allocated<Obj> = msg_send![class!(NSTextField), alloc];
            let text: Retained<Obj> = msg_send![text,initWithFrame:rect(15.,49.,145.,26.)];
            let _: () = msg_send![&*text,setPlaceholderString:&*key("Subject")];
            let search: Allocated<Obj> = msg_send![class!(NSTextField), alloc];
            let search: Retained<Obj> = msg_send![search,initWithFrame:rect(170.,49.,155.,26.)];
            let _: () = msg_send![&*search,setPlaceholderString:&*key("Search")];
            let _: () = msg_send![&*search,setStringValue:&*key("Unlisted value")];
            let _: () = msg_send![&*view,addSubview:&*search];
            let _: () = msg_send![&*view,addSubview:&*text];
            let password: Allocated<Obj> = msg_send![class!(NSSecureTextField), alloc];
            let password: Retained<Obj> = msg_send![password,initWithFrame:rect(15.,14.,310.,26.)];
            let _: () = msg_send![&*view,addSubview:&*password];
            let _: () = msg_send![&*window,makeKeyAndOrderFront:std::ptr::null::<Obj>()];
            let _: bool = msg_send![&*window,makeFirstResponder:&*text];
            Self {
                app,
                window,
                choices,
                text,
                search,
                password,
            }
        }
    }
    fn pump(&self) {
        // SAFETY: consume events from this NSApplication only.
        unsafe {
            let before: Retained<NSDate> =
                msg_send![class!(NSDate),dateWithTimeIntervalSinceNow:0.025f64];
            let mode = key("kCFRunLoopDefaultMode");
            loop {
                let e: *mut Obj = msg_send![&*self.app,nextEventMatchingMask:usize::MAX,untilDate:&*before,inMode:&*mode,dequeue:true];
                if e.is_null() {
                    break;
                }
                let _: () = msg_send![&*self.app,sendEvent:e];
            }
            let _: () = msg_send![&*self.app, updateWindows];
        }
    }
    fn state(&self, n: usize) -> isize {
        // SAFETY: these are retained NSButton instances.
        unsafe { msg_send![&*self.choices[n], state] }
    }
}
impl Drop for Sample {
    fn drop(&mut self) {
        // SAFETY: sample is retained and released by Rust.
        unsafe {
            let _: () = msg_send![&*self.window, close];
        }
    }
}

struct Local {
    sample: Rc<Sample>,
    bound: Vec<(String, Retained<Obj>)>,
}
impl Local {
    fn editors(&self) -> Vec<(String, Retained<Obj>)> {
        let mut results = vec![];
        for field in [
            &self.sample.text,
            &self.sample.search,
            &self.sample.password,
        ] {
            // SAFETY: local NSTextField instances owned by this test.
            unsafe {
                let cell: Retained<Obj> = msg_send![&**field, cell];
                let role: Retained<NSString> = msg_send![&*cell, accessibilityRole];
                let sub: Option<Retained<NSString>> = msg_send![&*cell, accessibilitySubrole];
                if !protected(
                    &role.to_string(),
                    &sub.map(|s| s.to_string()).unwrap_or_default(),
                ) {
                    let name: Option<Retained<NSString>> = msg_send![&**field, placeholderString];
                    results.push((
                        name.map(|s| s.to_string())
                            .unwrap_or_else(|| "Text field".into()),
                        field.clone(),
                    ));
                }
            }
        }
        results
    }
    fn discover(&self) -> Result<Vec<(String, Retained<Obj>)>> {
        let mut results = vec![];
        for button in &self.sample.choices {
            // SAFETY: the fixture owns every NSButton in this collection.
            let (enabled, title) = unsafe {
                let enabled: bool = msg_send![&**button, isAccessibilityEnabled];
                let title: Option<Retained<NSString>> = msg_send![&**button, accessibilityTitle];
                (enabled, title)
            };
            if enabled && let Some(title) = title {
                results.push((title.to_string(), button.clone()))
            }
        }
        Ok(results)
    }
}
impl Backend for Local {
    fn focus(&mut self) -> Result<Target> {
        // SAFETY: currentEditor returns the active text editor only while
        // that specific sample field owns the editor. NSCells publish the
        // actual accessibility roles for these AppKit controls.
        let field = unsafe {
            let regular: *mut Obj = msg_send![&*self.sample.text, currentEditor];
            let secure: *mut Obj = msg_send![&*self.sample.password, currentEditor];
            let search: *mut Obj = msg_send![&*self.sample.search, currentEditor];
            match (regular.is_null(), secure.is_null(), search.is_null()) {
                (false, true, true) => &self.sample.text,
                (true, false, true) => &self.sample.password,
                (true, true, false) => &self.sample.search,
                _ => return Err("Expected one active editor.".into()),
            }
        };
        let search = std::ptr::eq(field, &self.sample.search);
        let cell: Retained<Obj> = unsafe { msg_send![&**field, cell] };
        let field = &cell;
        let (role, sub, title) = unsafe {
            let role: Retained<NSString> = msg_send![&**field, accessibilityRole];
            let sub: Option<Retained<NSString>> = msg_send![&**field, accessibilitySubrole];
            let title: Retained<NSString> = msg_send![&*self.sample.window, title];
            (
                role.to_string(),
                sub.map(|s| s.to_string()).unwrap_or_default(),
                title.to_string(),
            )
        };
        let secure = protected(&role, &sub);
        let focus = if secure {
            role
        } else {
            // SAFETY: only read the ordinary field's selected range.
            let range: NSRange = unsafe { msg_send![&*cell, accessibilitySelectedTextRange] };
            format!("{role} {search} {}+{}", range.location, range.length)
        };
        Ok(Target {
            pid: std::process::id() as i32,
            window: title,
            focus,
            secure,
            editable: !secure,
        })
    }
    fn selected_text(&mut self, target: &Target) -> Result<String> {
        if target.secure || &self.focus()? != target {
            return Err("Check fixture focus.".into());
        }
        // SAFETY: only this sample's focused non-password cell, on the main thread.
        let value: Option<Retained<NSString>> = unsafe {
            let cell: Retained<Obj> = msg_send![&*self.sample.text, cell];
            msg_send![&*cell, accessibilitySelectedText]
        };
        Ok(value.ok_or("Missing selected text.")?.to_string())
    }
    fn fields(&mut self, _: &Target) -> Result<Vec<String>> {
        self.bound = self.editors();
        Ok(self.bound.iter().map(|(s, _)| s.clone()).collect())
    }
    fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
        self.bound = self.discover()?;
        Ok(self.bound.iter().map(|(s, _)| s.clone()).collect())
    }
    fn focus_for_entry(&mut self, p: &Proposal) -> Result<Target> {
        self.dispatch(p)?;
        self.focus()
    }
    fn dispatch(&mut self, p: &Proposal) -> Result<String> {
        if self.focus()? != p.target || p.target.secure {
            return Err("Check fixture focus.".into());
        }
        match &p.command {
            Command::FocusField(label) => {
                let fresh = self.editors();
                let index =
                    checked_control(&self.bound, &fresh, label, p.selected_index(), |x, y| {
                        std::ptr::eq(&**x, &**y)
                    })?;
                let target = &fresh[index].1;
                // SAFETY: the fixture retains this specific public text field.
                unsafe {
                    let ok: bool = msg_send![&*self.sample.window,makeFirstResponder:&**target];
                    self.sample.pump();
                    let editor: *mut Obj = msg_send![&**target, currentEditor];
                    if !ok || editor.is_null() {
                        return Err("Failed to focus the fixture.".into());
                    }
                }
                Ok("Field focused.".into())
            }
            Command::Click(label) => {
                let new = self.discover()?;
                let index =
                    checked_control(&self.bound, &new, label, p.selected_index(), |x, y| {
                        std::ptr::eq(&**x, &**y)
                    })?;
                // SAFETY: retained local button selected by identity.
                let button = &*new[index].1;
                let state = || -> isize { unsafe { msg_send![button, state] } };
                let before = state();
                let pressed: bool = unsafe { msg_send![button, accessibilityPerformPress] };
                // A false acknowledgment doesn't rule out an actual press.
                // Inspect only this sample's state. Never issue a second press.
                if state() == before || !matches!(before, 0 | 1) {
                    return Err("Press not accepted.".into());
                }
                Ok(format!("Pressed. Native acknowledgment {pressed}."))
            }
            Command::Type(text) => {
                // SAFETY: only our own regular sample text field.
                unsafe {
                    let cell: Retained<Obj> = msg_send![&*self.sample.text, cell];
                    let _: () = msg_send![&*cell,setAccessibilitySelectedText:&*key(text)];
                }
                Ok("Sent text.".into())
            }
            _ => Err("This fixture only accepts an explicit control or text.".into()),
        }
    }
}

pub fn test_local_controls() -> Result<()> {
    if objc2::MainThreadMarker::new().is_none() {
        return Err("Run the fixture on the main thread".into());
    }
    autoreleasepool(|_| {
        let window = Rc::new(Sample::new());
        window.pump();
        let mut desktop = Desktop::new(
            Local {
                sample: window.clone(),
                bound: Vec::new(),
            },
            false,
        );
        let page = desktop.controls("")?;
        eprintln!("Fixture {page:?}");
        assert_eq!(page.total, 5);
        let page = desktop.controls("Apply")?;
        assert_eq!(page.labels, ["Apply", "Apply"]);
        let proposal = desktop.choose("two")?;
        assert_eq!(window.state(0) + window.state(1), 0);
        eprintln!("{}", desktop.perform(&proposal)?);
        window.pump();
        assert_eq!(window.state(0), 0);
        assert_eq!(window.state(1), 1);
        assert!(desktop.perform(&proposal).is_err());
        desktop.controls("Apply")?;
        let stale = desktop.choose("one")?;
        // SAFETY: simulate a control disappearing during the review.
        unsafe {
            let _: () = msg_send![&*window.choices[1],setEnabled:false];
        }
        assert!(desktop.perform(&stale).is_err());
        assert_eq!(window.state(0), 0);
        let focus = desktop.propose(Command::Type("Reject".into()))?;
        // SAFETY: set the first responder to this sample's own fields.
        unsafe {
            let _: bool = msg_send![&*window.window,makeFirstResponder:&*window.password];
            window.pump();
            assert!(desktop.describe().is_err());
            assert!(desktop.fields("").is_err());
            assert!(desktop.selected_text().is_err());
            assert!(desktop.perform(&focus).is_err());
            let _: bool = msg_send![&*window.window,makeFirstResponder:&*window.text];
        }
        window.pump();
        let page = desktop.fields("")?;
        assert_eq!(page.labels, ["Subject", "Search"]);
        let search = desktop.propose(Command::FocusField("two".into()))?;
        desktop.perform(&search)?;
        assert!(desktop.perform(&search).is_err());
        // SAFETY: only verifying that focusing left the fixture's value alone.
        let existing: Retained<NSString> = unsafe { msg_send![&*window.search, stringValue] };
        assert_eq!(existing.to_string(), "Unlisted value");
        let back = desktop.propose(Command::FocusField("subject".into()))?;
        eprintln!("{}", desktop.fill(&back, "Orbit café".into())?);
        assert!(desktop.fill(&back, "repeat".into()).is_err());
        window.pump();
        // SAFETY: only the regular test input is read back.
        let value: Retained<NSString> = unsafe { msg_send![&*window.text, stringValue] };
        assert_eq!(value.to_string(), "Orbit café");
        let moved = desktop.propose(Command::Type("Wrong".into()))?;
        // SAFETY: move this test field's selection without changing focus.
        unsafe {
            let cell: Retained<Obj> = msg_send![&*window.text, cell];
            let _: () = msg_send![&*cell,setAccessibilitySelectedTextRange:NSRange::new(0,5)];
        }
        window.pump();
        assert!(desktop.perform(&moved).is_err());
        assert_eq!(desktop.selected_text()?, "Orbit");
        let replace = desktop.propose(Command::Type("🎙".into()))?;
        eprintln!("{}", desktop.perform(&replace)?);
        window.pump();
        // SAFETY: only the regular sample field is read back.
        let value: Retained<NSString> = unsafe { msg_send![&*window.text, stringValue] };
        assert_eq!(value.to_string(), "🎙 café");
        // SAFETY: the emoji occupies two UTF-16 units in this sample.
        unsafe {
            let cell: Retained<Obj> = msg_send![&*window.text, cell];
            let _: () = msg_send![&*cell,setAccessibilitySelectedTextRange:NSRange::new(0,2)];
        }
        window.pump();
        assert_eq!(desktop.selected_text()?, "🎙");
        if !trusted() {
            assert!(
                Native::default()
                    .focus()
                    .unwrap_err()
                    .to_string()
                    .contains("Accessibility")
            );
        }
        eprintln!(
            "AppKit click, single use, changed target, field focus, secure field, selected text, caret and insertion checked."
        );
        Ok(())
    })
}
