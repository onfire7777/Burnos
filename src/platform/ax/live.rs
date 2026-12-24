//! Public macOS APIs only. All Create/Copy/Retain results cross a single +1
//! ownership boundary; borrowed array entries cannot outlive their owner.
use super::{
    AxAttr as A, AxAttrValue as V, AxProvider, AxStatus as S, AxWriteValue, selection::Selection,
};
use crate::desktop::Button;
use objc2_foundation::{NSPoint, NSString};
use std::{
    ffi::c_void,
    hash::{Hash, Hasher},
    ptr::null,
    time::Duration,
};
type Ref = *const c_void;
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCreateApplication(pid: i32) -> Ref;
    fn AXUIElementCopyActionNames(node: Ref, names: *mut Ref) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(
        node: Ref,
        keys: Ref,
        options: u32,
        out: *mut Ref,
    ) -> i32;
    fn AXUIElementCopyElementAtPosition(app: Ref, x: f32, y: f32, out: *mut Ref) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetType(value: Ref) -> u32;
    fn AXValueGetValue(value: Ref, kind: u32, result: *mut c_void) -> u8;
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: Ref) -> u8;
    static kAXTrustedCheckOptionPrompt: Ref;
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
    fn CFHash(obj: Ref) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberIsFloatType(obj: Ref) -> u8;
    fn CFNumberGetValue(obj: Ref, kind: isize, out: *mut c_void) -> u8;
    fn CFArrayCreate(allocator: Ref, values: *const Ref, count: isize, callbacks: Ref) -> Ref;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDictionaryCreate(
        allocator: Ref,
        keys: *const Ref,
        values: *const Ref,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> Ref;
    static kCFNull: Ref;
    static kCFBooleanFalse: Ref;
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
    fn CGEventCreateMouseEvent(source: Ref, kind: u32, point: NSPoint, button: u32) -> Ref;
    fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
    fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventCreateScrollWheelEvent(source: Ref, units: u32, axes: u32, delta: i32, ...) -> Ref;
    fn CGEventPostToPid(pid: i32, event: Ref);
}
pub(super) fn key(s: &str) -> objc2::rc::Retained<NSString> {
    NSString::from_str(s)
}
fn ptr(s: &NSString) -> Ref {
    std::ptr::from_ref(s).cast()
}

type Os<T> = Result<T, S>;
fn status(code: i32) -> Os<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(S::from_raw(code))
    }
}
struct Owned(Ref);
impl Owned {
    // Only pass nullable +1 CF objects from this module.
    fn new(p: Ref) -> Os<Self> {
        if p.is_null() {
            Err(S::Failure)
        } else {
            Ok(Self(p))
        }
    }
    fn element(self) -> Os<LiveElement> {
        // SAFETY: self owns a valid CF object until the type is established.
        if unsafe { CFGetTypeID(self.0) == AXUIElementGetTypeID() } {
            Ok(LiveElement(self))
        } else {
            Err(S::InvalidUiElement)
        }
    }
    fn count(&self) -> Os<usize> {
        // SAFETY: cf type checked before array access.
        unsafe {
            if CFGetTypeID(self.0) != CFArrayGetTypeID() {
                return Err(S::Failure);
            }
            usize::try_from(CFArrayGetCount(self.0)).map_err(|_| S::Failure)
        }
    }
    fn item(&self, i: usize) -> Os<Self> {
        if i >= self.count()? {
            return Err(S::Failure);
        }
        // SAFETY: the copied AX array retains its elements throughout the
        // bounds-checked lookup; retain once for independent ownership.
        unsafe {
            let p = CFArrayGetValueAtIndex(self.0, i as isize);
            if p.is_null() {
                return Err(S::Failure);
            }
            Self::new(CFRetain(p))
        }
    }
    fn string(&self, cap: usize) -> Option<String> {
        // SAFETY: toll-free bridging after CFString type check. Bound both
        // original code units and UTF-8 bytes before allocating a Rust string.
        unsafe {
            if CFGetTypeID(self.0) != CFStringGetTypeID() {
                return None;
            }
            let s = &*self.0.cast::<NSString>();
            (s.len_utf16() <= cap && s.len() <= cap).then(|| s.to_string())
        }
    }
    fn decode(self, a: A) -> Os<V<LiveElement>> {
        // SAFETY: the +1 handle stays alive across each typed read. Each
        // output matches the exact AXValue / CFNumber discriminator and ABI.
        unsafe {
            let p = self.0;
            let ty = CFGetTypeID(p);
            if p == kCFNull {
                return Err(S::NoValue);
            }
            if ty == CFArrayGetTypeID() {
                // One sentinel beyond the maximum supported traversal budget.
                let mut nodes = vec![];
                for i in 0..self.count()?.min(4097) {
                    nodes.push(self.item(i)?.element()?)
                }
                return Ok(V::Elements(nodes));
            }
            if ty == CFStringGetTypeID() {
                let cap = if matches!(a, A::SelectedText | A::Value) {
                    16384
                } else {
                    1024
                };
                return Ok(self
                    .string(cap)
                    .map(V::String)
                    .unwrap_or(V::UnsupportedType));
            }
            if ty == CFBooleanGetTypeID() {
                return Ok(V::Bool(CFBooleanGetValue(p) != 0));
            }
            if ty == CFNumberGetTypeID() {
                if CFNumberIsFloatType(p) != 0 {
                    let mut f = 0f64;
                    if CFNumberGetValue(p, 6, std::ptr::from_mut(&mut f).cast()) != 0 {
                        return Ok(V::Float(f));
                    }
                } else {
                    let mut i = 0i64;
                    if CFNumberGetValue(p, 4, std::ptr::from_mut(&mut i).cast()) != 0 {
                        return Ok(V::Int(i));
                    }
                }
            }
            if ty == AXValueGetTypeID() {
                let kind = AXValueGetType(p);
                match kind {
                    1 | 2 => {
                        let mut v = [0f64; 2];
                        if AXValueGetValue(p, kind, v.as_mut_ptr().cast()) != 0 {
                            let [x, y] = v;
                            return Ok(if kind == 1 {
                                V::Point { x, y }
                            } else {
                                V::Size { w: x, h: y }
                            });
                        }
                    }
                    4 => {
                        let mut r = Selection::default();
                        if AXValueGetValue(p, kind, std::ptr::from_mut(&mut r).cast()) != 0 {
                            return Ok(V::RawRange {
                                location: r.location,
                                length: r.length,
                            });
                        }
                    }
                    5 => {
                        let mut code = 0i32;
                        if AXValueGetValue(p, kind, std::ptr::from_mut(&mut code).cast()) != 0 {
                            return Err(S::from_raw(code));
                        }
                    }
                    _ => (),
                }
            }
            if ty == AXUIElementGetTypeID() {
                return Ok(V::Element(LiveElement(self)));
            }
            Ok(V::UnsupportedType)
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

/// Prompt macOS once to register or request Accessibility permission for this
/// running copy. Only invoke on an explicit user command.
pub fn request_access() -> bool {
    // SAFETY: framework constants and +1 CFDictionary released on drop.
    unsafe {
        let keys = [kAXTrustedCheckOptionPrompt];
        let values = [kCFBooleanTrue];
        let Ok(opts) = Owned::new(CFDictionaryCreate(
            null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        )) else {
            return trusted();
        };
        AXIsProcessTrustedWithOptions(opts.0) != 0
    }
}

/// Open macOS System Settings directly to Privacy & Security → Accessibility.
pub fn open_accessibility_settings() -> crate::Result<()> {
    use objc2::{
        class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::{AnyObject, Bool},
    };
    use objc2_foundation::NSURL;
    const PANE: &str =
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
    autoreleasepool(|_| {
        let url = NSURL::URLWithString(&NSString::from_str(PANE))
            .ok_or("Invalid Accessibility settings URL.")?;
        // SAFETY: Public AppKit URL open for Apple's System Settings pane.
        let accepted: Bool = unsafe {
            let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
            msg_send![&*workspace, openURL:&*url]
        };
        if accepted.as_bool() {
            Ok(())
        } else {
            Err("Could not open System Settings Accessibility.".into())
        }
    })
}

/// A retained, type-checked AXUIElement. Deliberately thread-local.
pub struct LiveElement(Owned);
impl LiveElement {
    fn raw(&self) -> Ref {
        self.0.0
    }
}
impl std::fmt::Debug for LiveElement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveElement")
    }
}
impl Clone for LiveElement {
    fn clone(&self) -> Self {
        // SAFETY: raw is a retained non-null CF object. Clone takes its own +1.
        Self(Owned(unsafe { CFRetain(self.raw()) }))
    }
}
impl PartialEq for LiveElement {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: both objects are retained for the comparison.
        unsafe { CFEqual(self.raw(), other.raw()) != 0 }
    }
}
impl Eq for LiveElement {}
impl Hash for LiveElement {
    fn hash<H: Hasher>(&self, h: &mut H) {
        // SAFETY: CFHash follows CFEqual for the retained object.
        unsafe { CFHash(self.raw()) }.hash(h)
    }
}
#[derive(Default)]
pub struct LiveAxProvider;
impl AxProvider for LiveAxProvider {
    type Element = LiveElement;
    fn is_trusted(&self) -> bool {
        trusted()
    }
    fn own_pid(&self) -> i32 {
        std::process::id() as i32
    }
    fn system_wide(&self) -> Os<LiveElement> {
        // SAFETY: public no-argument Create returns +1.
        Owned::new(unsafe { AXUIElementCreateSystemWide() })?.element()
    }
    fn application(&self, pid: i32) -> Os<LiveElement> {
        // SAFETY: OS validates pid; Create returns +1.
        Owned::new(unsafe { AXUIElementCreateApplication(pid) })?.element()
    }
    fn pid(&self, n: &LiveElement) -> Os<i32> {
        let mut pid = 0;
        // SAFETY: n is an AX element and pid is a writable pid_t.
        status(unsafe { AXUIElementGetPid(n.raw(), &mut pid) })?;
        Ok(pid)
    }
    fn set_messaging_timeout(&self, n: &LiveElement, d: Duration) -> Os<()> {
        // SAFETY: retained AX handle and finite timeout in seconds.
        status(unsafe { AXUIElementSetMessagingTimeout(n.raw(), d.as_secs_f32()) })
    }
    fn copy_attribute(&self, n: &LiveElement, a: A) -> Os<V<LiveElement>> {
        let mut out = null();
        // SAFETY: the CFString and retained handle live through Copy.
        status(unsafe { AXUIElementCopyAttributeValue(n.raw(), ptr(&key(a.as_str())), &mut out) })?;
        Owned::new(out)?.decode(a)
    }
    fn copy_multiple_attributes(
        &self,
        n: &LiveElement,
        attrs: &[A],
    ) -> Os<Vec<(A, Os<V<LiveElement>>)>> {
        let names: Vec<_> = attrs.iter().map(|a| key(a.as_str())).collect();
        let refs: Vec<_> = names.iter().map(|s| ptr(s)).collect();
        let mut out = null();
        // SAFETY: null callbacks borrow pointers; names outlive this CFArray
        // and the synchronous AX call. Option zero preserves per-key errors.
        unsafe {
            let keys = Owned::new(CFArrayCreate(
                null(),
                refs.as_ptr(),
                refs.len() as isize,
                null(),
            ))?;
            status(AXUIElementCopyMultipleAttributeValues(
                n.raw(),
                keys.0,
                0,
                &mut out,
            ))?;
        }
        let array = Owned::new(out)?;
        if array.count()? != attrs.len() {
            return Err(S::Failure);
        }
        Ok(attrs
            .iter()
            .copied()
            .enumerate()
            .map(|(i, a)| (a, array.item(i).and_then(|v| v.decode(a))))
            .collect())
    }
    fn is_attribute_settable(&self, n: &LiveElement, a: A) -> Os<bool> {
        let mut yes = 0;
        // SAFETY: AX handle, retained name, writable Boolean.
        status(unsafe {
            AXUIElementIsAttributeSettable(n.raw(), ptr(&key(a.as_str())), &mut yes)
        })?;
        Ok(yes != 0)
    }
    fn set_attribute(&self, n: &LiveElement, a: A, v: AxWriteValue) -> Os<()> {
        let text;
        // SAFETY: the system owns its Boolean constants; both CFStrings are
        // retained until the synchronous Set call returns.
        unsafe {
            let value = match v {
                AxWriteValue::Bool(true) => kCFBooleanTrue,
                AxWriteValue::Bool(false) => kCFBooleanFalse,
                AxWriteValue::String(s) => {
                    text = key(&s);
                    ptr(&text)
                }
            };
            status(AXUIElementSetAttributeValue(
                n.raw(),
                ptr(&key(a.as_str())),
                value,
            ))
        }
    }
    fn copy_action_names(&self, n: &LiveElement) -> Os<Vec<String>> {
        let mut out = null();
        // SAFETY: writable out pointer receives a +1 array on success.
        status(unsafe { AXUIElementCopyActionNames(n.raw(), &mut out) })?;
        let names = Owned::new(out)?;
        let count = names.count()?;
        if count > 256 {
            return Err(S::Failure);
        }
        (0..count)
            .map(|i| names.item(i)?.string(1024).ok_or(S::Failure))
            .collect()
    }
    fn perform_action(&self, n: &LiveElement, action: &str) -> Os<()> {
        // SAFETY: live AX element and retained CFString for this call.
        status(unsafe { AXUIElementPerformAction(n.raw(), ptr(&key(action))) })
    }
    fn element_at_position(&self, n: &LiveElement, x: f32, y: f32) -> Os<LiveElement> {
        let mut out = null();
        // SAFETY: AX root and initialized out pointer; Copy returns +1.
        status(unsafe { AXUIElementCopyElementAtPosition(n.raw(), x, y, &mut out) })?;
        Owned::new(out)?.element()
    }
    fn is_known_browser(&self, pid: i32) -> bool {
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

    fn post_scroll(&self, pid: i32, delta: i32) -> Os<()> {
        // SAFETY: one vertical axis, no variadic arguments; event retained during delivery.
        unsafe {
            let event = Owned::new(CGEventCreateScrollWheelEvent(null(), 1, 1, delta))?;
            CGEventPostToPid(pid, event.0)
        }
        Ok(())
    }
    fn post_key(&self, pid: i32, code: u16, flags: u64) -> Os<()> {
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
        Ok(())
    }
    fn post_mouse_click(&self, pid: i32, x: i32, y: i32, button: Button) -> Os<()> {
        let (down, up, which) = if button == Button::Right {
            (3, 4, 1)
        } else {
            (1, 2, 0)
        };
        let clicks = if button == Button::Double { 2 } else { 1 };
        let position = NSPoint::new(x as f64, y as f64);
        let mut events = Vec::with_capacity(4);
        // SAFETY: preallocate complete pairs before dispatch. The only event
        // fields used are the documented mouse types and click state (1).
        // Use the just-checked PID for every event, including mouse up.
        unsafe {
            for count in 1..=clicks {
                for kind in [down, up] {
                    let event = Owned::new(CGEventCreateMouseEvent(null(), kind, position, which))?;
                    CGEventSetFlags(event.0, 0);
                    CGEventSetIntegerValueField(event.0, 1, count);
                    events.push(event);
                }
            }
            for event in &events {
                CGEventPostToPid(pid, event.0);
            }
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::super::TextRange;
    use super::*;
    const CF_RANGE: u32 = 4;
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXValueCreate(kind: u32, range: Ref) -> Ref;
    }
    #[test]
    fn native_ranges_are_checked_and_count_utf16_units() {
        for (location, length, ok) in [
            (1, 2, true),
            (0, 0, true),
            (-1, 0, false),
            (5, -1, false),
            (isize::MAX, 1, false),
        ] {
            let range = Selection { location, length };
            // SAFETY: the wrapper copies the contents of this CFRange.
            let handle =
                Owned::new(unsafe { AXValueCreate(CF_RANGE, std::ptr::from_ref(&range).cast()) })
                    .unwrap();
            let V::RawRange {
                location: l,
                length: n,
            } = handle.decode(A::SelectedTextRange).unwrap()
            else {
                panic!("expected CFRange")
            };
            assert_eq!((l, n), (location, length));
            assert_eq!(TextRange::checked(l, n).is_some(), ok);
        }
        assert_eq!(
            Selection {
                location: 1,
                length: 2
            }
            .end_after("🎙é"),
            Some(Selection {
                location: 4,
                length: 0
            })
        );
        assert_eq!(
            Selection {
                location: isize::MAX,
                length: 0
            }
            .end_after("x"),
            None
        );
    }
}
