//! Pixel fallback with an AX identity and native window recheck. A point
//! must hit the same element twice. Never warp the global cursor.
use super::*;
use crate::desktop::{Bounds, Button, Point};
use objc2_foundation::NSPoint;
use std::ptr::null_mut;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCopyElementAtPosition(app: Ref, x: f32, y: f32, out: *mut Ref) -> i32;
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventCreateMouseEvent(source: Ref, kind: u32, point: NSPoint, button: u32) -> Ref;
    fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
}
const CHANGED: &str = "The target moved, is covered or is protected. Say show grid again.";
pub(super) struct Hit {
    at: Point,
    element: Owned,
    bounds: Bounds,
    role: String,
    name: Option<String>,
}

impl Native {
    pub(super) fn hit(&mut self, t: &Target, p: Point) -> Result<Hit> {
        if !p.window.contains(p.x, p.y) || self.window_bounds(t)? != p.window {
            return Err(CHANGED.into());
        }
        // SAFETY: the system-wide hit test returns a retained AX element
        // through the initialized output pointer. It uses upper-left points.
        let element = unsafe {
            let system = Owned::new(AXUIElementCreateSystemWide())?;
            AXUIElementSetMessagingTimeout(system.0, 0.12);
            let mut out: Ref = null_mut();
            if AXUIElementCopyElementAtPosition(system.0, p.x as f32, p.y as f32, &mut out) != 0 {
                return Err(CHANGED.into());
            }
            Owned::new(out)?
        };
        if element.pid() != Some(t.pid) {
            return Err(CHANGED.into());
        }
        let window = self.window.as_ref().ok_or(CHANGED)?;
        let mut current = &element;
        let mut ancestors = Vec::new();
        let mut in_window = false;
        for _ in 0..32 {
            let role = current.text("AXRole").ok_or(CHANGED)?;
            let sub = current.text("AXSubrole").unwrap_or_default();
            if current.pid() != Some(t.pid)
                || protected(&role, &sub)
                || current.boolean("AXContainsProtectedContent") == Some(true)
            {
                return Err(CHANGED.into());
            }
            if current.same(window) {
                in_window = true;
                break;
            }
            let parent = current.element("AXParent").ok_or(CHANGED)?;
            ancestors.push(parent);
            current = ancestors.last().ok_or(CHANGED)?;
        }
        if !in_window || element.same(window) || element.boolean("AXEnabled") == Some(false) {
            return Err(CHANGED.into());
        }
        let bounds = element
            .bounds()
            .filter(|b| b.contains(p.x, p.y))
            .ok_or(CHANGED)?;
        let role = element.text("AXRole").ok_or(CHANGED)?;
        let name = element
            .text("AXTitle")
            .or_else(|| element.text("AXDescription"));
        Ok(Hit {
            at: p,
            element,
            bounds,
            role,
            name,
        })
    }

    pub(super) fn click_at(&mut self, t: &Target, p: Point) -> Result<String> {
        let previous = self.pinned.take().ok_or(CHANGED)?;
        let next = self.hit(t, p)?;
        if previous.at != p
            || !previous.element.same(&next.element)
            || previous.bounds != next.bounds
            || previous.role != next.role
            || previous.name != next.name
            || self.focus()? != *t
        {
            return Err(CHANGED.into());
        }
        let (down, up, button) = if p.button == Button::Right {
            (3, 4, 1)
        } else {
            (1, 2, 0)
        };
        let clicks = if p.button == Button::Double { 2 } else { 1 };
        let position = NSPoint::new(p.x as f64, p.y as f64);
        let mut events = Vec::with_capacity(4);
        // SAFETY: preallocate complete pairs before dispatch. The only event
        // fields used are the documented mouse types and click state (1).
        // Use the just-checked PID for every event, including mouse up.
        unsafe {
            for count in 1..=clicks {
                for kind in [down, up] {
                    let event =
                        Owned::new(CGEventCreateMouseEvent(null(), kind, position, button))?;
                    CGEventSetFlags(event.0, 0);
                    CGEventSetIntegerValueField(event.0, 1, count);
                    events.push(event);
                }
            }
            for event in &events {
                CGEventPostToPid(t.pid, event.0);
            }
        }
        Ok("Sent the click to the selected window.".into())
    }
}
