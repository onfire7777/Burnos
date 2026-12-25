//! Non-activating AppKit overlay. The underlying application keeps keyboard focus.
use super::Gesture;
mod overlay;
use crate::{Result, ui::Surface};
use objc2::{
    class, msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::AnyObject as Obj,
};
use objc2_foundation::{NSDate, NSPoint, NSRect, NSSize, NSString};
use std::{ffi::c_void, ptr::null, time::Duration};
type Handle = *const c_void;
#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(alloc: Handle, bytes: *const u8, length: isize) -> Handle;
    fn CFRelease(item: Handle);
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGColorSpaceSRGB: Handle;
    fn CGColorSpaceCreateWithName(name: Handle) -> Handle;
    fn CGDataProviderCreateWithCFData(data: Handle) -> Handle;
    fn CGImageCreate(
        w: usize,
        h: usize,
        bits: usize,
        bpp: usize,
        stride: usize,
        space: Handle,
        format: u32,
        provider: Handle,
        decode: *const f64,
        smooth: bool,
        intent: i32,
    ) -> Handle;
}
struct Owned(Handle);
impl Owned {
    fn new(raw: Handle) -> Result<Self> {
        if raw.is_null() {
            Err("Could not allocate the overlay surface".into())
        } else {
            Ok(Self(raw))
        }
    }
}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: each Owned comes from a non-null Create result with +1.
        unsafe { CFRelease(self.0) }
    }
}
pub struct Window {
    app: Retained<Obj>,
    panel: Retained<Obj>,
    orb_layer: Retained<Obj>,
    panel_layer: Retained<Obj>,
    panel_revision: Option<u64>,
    guides: Vec<overlay::Guide>,
    scratch: Vec<crate::ui::Pixel>,
    mode: Retained<NSString>,
    space: Owned,
    center: NSPoint,
    drawn_center: NSPoint,
    area: NSRect,
    displayed: bool,
    drag: Option<(NSPoint, NSPoint, bool)>,
    last_size: NSSize,
    top: bool,
    orb: f64,
}
impl Window {
    pub fn open(location: Option<[i32; 2]>) -> Result<Self> {
        if objc2::MainThreadMarker::new().is_none() {
            return Err("The orb needs the main thread".into());
        }
        // SAFETY: all AppKit calls below run on the process main thread. The nonactivating
        // NSPanel, content view and application are retained until the event loop exits.
        autoreleasepool(|_| unsafe {
            let app: Retained<Obj> = msg_send![class!(NSApplication), sharedApplication];
            let _: bool = msg_send![&*app,setActivationPolicy:1isize];
            let _: () = msg_send![&*app, finishLaunching];
            let screen: Option<Retained<Obj>> = msg_send![class!(NSScreen), mainScreen];
            let screen = screen.ok_or("No display is connected")?;
            let area: NSRect = msg_send![&*screen, visibleFrame];
            let center = match location {
                Some([x, y]) => NSPoint::new(x as f64, y as f64),
                None => NSPoint::new(area.origin.x + area.size.width - 235., area.origin.y + 36.),
            };
            let rect = NSRect::new(center, NSSize::new(210., 210.));
            let panel: Allocated<Obj> = msg_send![class!(NSPanel), alloc];
            let panel: Retained<Obj> = msg_send![panel,initWithContentRect:rect, styleMask:128usize, backing:2usize, defer:false];
            let _: () = msg_send![&*panel,setTitle:&*NSString::from_str("BurnOS")];
            let _: () = msg_send![&*panel,setReleasedWhenClosed:false];
            // The renderer produces sRGB bytes. Tag both the backing store
            // and each image consistently. Core Animation can then upload
            // our moving layer without converting its colors every frame.
            let srgb: Retained<Obj> = msg_send![class!(NSColorSpace), sRGBColorSpace];
            let _: () = msg_send![&*panel,setColorSpace:&*srgb];
            let _: () = msg_send![&*panel,setOpaque:false];
            let _: () = msg_send![&*panel,setHasShadow:false];
            let _: () = msg_send![&*panel,setHidesOnDeactivate:false];
            let _: () = msg_send![&*panel,setCollectionBehavior:(1usize|256)];
            let clear: *mut Obj = msg_send![class!(NSColor), clearColor];
            let _: () = msg_send![&*panel,setBackgroundColor:clear];
            let view: Retained<Obj> = msg_send![class!(NSView), new];
            let layer: Retained<Obj> = msg_send![class!(CALayer), layer];
            // The host layer owns both pieces. Only the lower square
            // changes during an animation. The card can stay composited.
            let orb_layer: Retained<Obj> = msg_send![class!(CALayer), layer];
            let panel_layer: Retained<Obj> = msg_send![class!(CALayer), layer];
            let _: () = msg_send![&*layer,addSublayer:&*panel_layer];
            let _: () = msg_send![&*layer,addSublayer:&*orb_layer];
            let _: () = msg_send![&*view,setLayer:&*layer];
            let _: () = msg_send![&*view,setWantsLayer:true];
            let _: () = msg_send![&*panel,setContentView:&*view];
            let mode = NSString::from_str("kCFRunLoopDefaultMode");
            let mut win = Self {
                app,
                panel,
                orb_layer,
                panel_layer,
                panel_revision: None,
                guides: vec![],
                scratch: vec![],
                mode,
                area,
                space: Owned::new(CGColorSpaceCreateWithName(kCGColorSpaceSRGB))?,
                center,
                drawn_center: center,
                displayed: false,
                drag: None,
                last_size: NSSize::new(0., 0.),
                top: false,
                orb: 210.,
            };
            if location.is_some() {
                win.refresh_area(center);
            }
            Ok(win)
        })
    }
    pub fn scale(&self) -> f32 {
        // SAFETY: the panel is owned on this thread.
        let n: f64 = unsafe { msg_send![&*self.panel, backingScaleFactor] };
        n as f32
    }
    fn refresh_area(&mut self, point: NSPoint) {
        // SAFETY: NSScreen.screens is read on the main AppKit thread.
        unsafe {
            let screens: Option<Retained<Obj>> = msg_send![class!(NSScreen), screens];
            if let Some(screens) = screens {
                let count: usize = msg_send![&*screens, count];
                for i in 0..count {
                    let screen: *mut Obj = msg_send![&*screens, objectAtIndex:i];
                    if screen.is_null() {
                        continue;
                    }
                    let frame: NSRect = msg_send![screen, frame];
                    if point.x >= frame.origin.x
                        && point.x <= frame.origin.x + frame.size.width
                        && point.y >= frame.origin.y
                        && point.y <= frame.origin.y + frame.size.height
                    {
                        self.area = msg_send![screen, visibleFrame];
                        return;
                    }
                }
            }
            if let Some(screen) = msg_send![class!(NSScreen), mainScreen] {
                let screen: Retained<Obj> = screen;
                self.area = msg_send![&*screen, visibleFrame];
            }
        }
    }
    fn place(&mut self) {
        let size = self.last_size;
        // Clamp only the rendered frame so transient panels never permanently
        // displace the user's resting orb position away from screen edges.
        self.drawn_center = clamp_center(self.center, size, self.area);
        let rect = NSRect::new(
            NSPoint::new(self.drawn_center.x - size.width / 2., self.drawn_center.y),
            size,
        );
        // SAFETY: the panel is owned on this thread and the size is finite.
        unsafe {
            let _: () = msg_send![&*self.panel,setFrame:rect, display:false];
        }
    }
    fn image(space: &Owned, width: usize, pixels: &[crate::ui::Pixel]) -> Result<Owned> {
        debug_assert!(width > 0 && !pixels.is_empty() && pixels.len().is_multiple_of(width));
        // SAFETY: CFDataCreate copies our contiguous four-byte BGRA rows.
        // Both provider and color space are retained for the image's lifetime.
        unsafe {
            let data = Owned::new(CFDataCreate(
                null(),
                pixels.as_ptr().cast(),
                std::mem::size_of_val(pixels) as isize,
            ))?;
            let provider = Owned::new(CGDataProviderCreateWithCFData(data.0))?;
            Owned::new(CGImageCreate(
                width,
                pixels.len() / width,
                8,
                32,
                width * 4,
                space.0,
                0x2002,
                provider.0,
                null(),
                false,
                0,
            ))
        }
    }
    pub fn render(&mut self, frame: &Surface, top: bool, orb: u32) -> Result<()> {
        self.orb = orb as f64;
        let size = NSSize::new(
            frame.w as f64 / frame.scale as f64,
            frame.h as f64 / frame.scale as f64,
        );
        let static_changed = self.panel_revision != Some(frame.revision);
        let n = frame.h - frame.stationary;
        let moving = Self::image(&self.space, n, frame.orb_square(&mut self.scratch))?;
        let panel = if static_changed && frame.stationary > 0 {
            Some(Self::image(
                &self.space,
                frame.w,
                &frame.pixels[..frame.w * frame.stationary],
            )?)
        } else {
            None
        };
        // SAFETY: The AppKit host view is unflipped. Its child frames use
        // points from the bottom edge. CALayer retains each CGImage after
        // setting contents. No fallible calls occur inside the transaction.
        autoreleasepool(|_| unsafe {
            if !self.displayed || self.top != top {
                let _: () = msg_send![&*self.panel,setLevel:if top {3isize}else{0isize}];
                self.top = top;
            }
            if self.last_size != size {
                self.last_size = size;
                self.place();
            }
            let _: () = msg_send![class!(CATransaction), begin];
            let _: () = msg_send![class!(CATransaction),setDisableActions:true];
            if static_changed {
                let scale = frame.scale as f64;
                let side = n as f64 / scale;
                let orb_frame = NSRect::new(
                    NSPoint::new(((frame.w - n) / 2) as f64 / scale, 0.),
                    NSSize::new(side, side),
                );
                let panel_frame = NSRect::new(
                    NSPoint::new(0., side),
                    NSSize::new(size.width, frame.stationary as f64 / scale),
                );
                let _: () = msg_send![&*self.orb_layer,setContentsScale:scale];
                let _: () = msg_send![&*self.orb_layer,setFrame:orb_frame];
                let _: () = msg_send![&*self.panel_layer,setContentsScale:scale];
                let _: () = msg_send![&*self.panel_layer,setFrame:panel_frame];
                let contents = panel.as_ref().map_or(null(), |image| image.0.cast::<Obj>());
                let _: () = msg_send![&*self.panel_layer,setContents:contents];
                self.panel_revision = Some(frame.revision);
            }
            let _: () = msg_send![&*self.orb_layer,setContents:moving.0.cast::<Obj>()];
            let _: () = msg_send![class!(CATransaction), commit];
            if !self.displayed {
                let _: () = msg_send![&*self.panel, orderFrontRegardless];
                self.displayed = true;
            }
            let _: () = msg_send![&*self.app, updateWindows];
            Ok(())
        })
    }
    pub fn poll(&mut self, timeout: Duration) -> Option<Gesture> {
        // SAFETY: drain each event and its autoreleased objects on the AppKit thread.
        autoreleasepool(|_| unsafe {
            let until: Retained<NSDate> =
                msg_send![class!(NSDate),dateWithTimeIntervalSinceNow:timeout.as_secs_f64()];
            let e: *mut Obj = msg_send![&*self.app,nextEventMatchingMask:usize::MAX, untilDate:&*until, inMode:&*self.mode, dequeue:true];
            if e.is_null() {
                return None;
            }
            let kind: usize = msg_send![e, type];
            let window: *mut Obj = msg_send![e, window];
            if std::ptr::eq(window, &*self.panel) {
                let mouse: NSPoint = msg_send![class!(NSEvent), mouseLocation];
                match kind {
                    1 => {
                        let count: isize = msg_send![e, clickCount];
                        let on_orb = point_on_orb(mouse, self.drawn_center, self.orb);
                        if count == 2 && on_orb {
                            self.drag = None;
                            return Some(Gesture::Double);
                        }
                        self.drag = Some((mouse, self.center, on_orb));
                        return None;
                    }
                    6 => {
                        if let Some((from, anchor, _)) = self.drag {
                            let target = NSPoint::new(
                                anchor.x + mouse.x - from.x,
                                anchor.y + mouse.y - from.y,
                            );
                            self.refresh_area(mouse);
                            self.center = clamp_center(
                                target,
                                NSSize::new(self.orb, self.orb),
                                self.area,
                            );
                            self.place()
                        }
                        return None;
                    }
                    2 => {
                        let (from, _, on_orb) = self.drag.take()?;
                        if (mouse.x - from.x).abs() + (mouse.y - from.y).abs() > 3. {
                            return Some(Gesture::Move([
                                self.center.x as i32,
                                self.center.y as i32,
                            ]));
                        }
                        let modifiers: usize = msg_send![e, modifierFlags];
                        return Some(if on_orb && modifiers & (1 << 17) != 0 {
                            // NSEventModifierFlagShift
                            Gesture::OpenConversation
                        } else if on_orb {
                            Gesture::Click
                        } else {
                            Gesture::Dismiss
                        });
                    }
                    3 => return Some(Gesture::Menu),
                    4 => return None,
                    _ => {}
                }
            }
            let _: () = msg_send![&*self.app,sendEvent:e];
            None
        })
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: closing a retained panel with releasedWhenClosed disabled.
        autoreleasepool(|_| unsafe {
            let _: () = msg_send![&*self.panel, close];
        })
    }
}

fn provider_key_edit_items() -> [(&'static str, objc2::runtime::Sel, &'static str); 5] {
    use objc2::sel;
    [
        ("Undo", sel!(undo:), "z"),
        ("Cut", sel!(cut:), "x"),
        ("Copy", sel!(copy:), "c"),
        ("Paste", sel!(paste:), "v"),
        ("Select All", sel!(selectAll:), "a"),
    ]
}

impl Window {
    /// Session-only BYOK. No speech or clipboard reads, defaults or field
    /// editor contents are passed to the profile or to the model.
    pub(crate) fn provider_key(
        &self,
        provider: crate::cloud::Provider,
        practice: bool,
    ) -> Result<Option<crate::cloud::Secret>> {
        if objc2::MainThreadMarker::new().is_none() {
            return Err("Open the private field on the desktop.".into());
        }
        let title = if practice {
            "BurnOS · Test private entry".into()
        } else {
            format!("Connect {}", provider.name())
        };
        let note = if practice {
            "Enter fictional text only. This test sends nothing and saves nothing.".to_owned()
        } else {
            format!(
                "Enter your {} API key to load models from {}. The microphone is paused. BurnOS keeps the key until you disconnect or quit.",
                provider.name(),
                provider.host()
            )
        };
        let accept = if practice {
            "Test field"
        } else {
            "Load models"
        };
        // SAFETY: main-thread AppKit. The alert owns its accessory view for
        // the modal run. References used during the run are retained here.
        autoreleasepool(|_| unsafe {
            let alert: Retained<Obj> = msg_send![class!(NSAlert), new];
            let _: () = msg_send![&*alert,setMessageText:&*NSString::from_str(&title)];
            let _: () = msg_send![&*alert,setInformativeText:&*NSString::from_str(&note)];
            let _: Retained<Obj> =
                msg_send![&*alert,addButtonWithTitle:&*NSString::from_str(accept)];
            let _: Retained<Obj> =
                msg_send![&*alert,addButtonWithTitle:&*NSString::from_str("Cancel")];
            let field: Allocated<Obj> = msg_send![class!(NSSecureTextField), alloc];
            let field: Retained<Obj> = msg_send![field,initWithFrame:NSRect::new(NSPoint::new(0.,0.),NSSize::new(320.,28.))];
            let _: () = msg_send![&*field,setPlaceholderString:&*NSString::from_str(if practice{"Fictional test text"}else{"Provider API key"})];
            let _: () = msg_send![&*alert,setAccessoryView:&*field];
            let dialog: Retained<Obj> = msg_send![&*alert, window];
            let _: () = msg_send![&*dialog,setInitialFirstResponder:&*field];
            // A menu-less accessory application needs responder-chain Edit
            // actions for standard shortcuts. BurnOS never inspects the pasteboard.
            let prior: Option<Retained<Obj>> = msg_send![&*self.app, mainMenu];
            let menu: Retained<Obj> = msg_send![class!(NSMenu), new];
            let edit: Retained<Obj> = msg_send![class!(NSMenu), new];
            let _: () = msg_send![&*edit,setTitle:&*NSString::from_str("Edit")];
            let item: Retained<Obj> = msg_send![class!(NSMenuItem), new];
            let _: () = msg_send![&*item,setSubmenu:&*edit];
            for (label, action, key) in provider_key_edit_items() {
                let _: Retained<Obj> = msg_send![
                    &*edit,
                    addItemWithTitle:&*NSString::from_str(label),
                    action:action,
                    keyEquivalent:&*NSString::from_str(key)
                ];
            }
            let _: () = msg_send![&*menu,addItem:&*item];
            let _: () = msg_send![&*self.app,setMainMenu:&*menu];
            if self.displayed {
                let _: () = msg_send![&*self.panel,orderOut:None::<&Obj>];
            }
            let _: () = msg_send![&*self.app,activateIgnoringOtherApps:true];
            let result: isize = msg_send![&*alert, runModal];
            let value: Option<Retained<NSString>> = if result == 1000 {
                msg_send![&*field, stringValue]
            } else {
                None
            };
            let _: () = msg_send![&*field,setStringValue:&*NSString::from_str("")];
            let _: () = msg_send![&*self.app,setMainMenu:prior.as_deref()];
            if self.displayed {
                let _: () = msg_send![&*self.panel, orderFrontRegardless];
            }
            value
                .map(|s| crate::cloud::Secret::parse(s.to_string().into_bytes()))
                .transpose()
        })
    }
}

fn clamp_center(center: NSPoint, size: NSSize, area: NSRect) -> NSPoint {
    let min_x = area.origin.x + size.width / 2.;
    let min_y = area.origin.y;
    NSPoint::new(
        center
            .x
            .clamp(min_x, (area.origin.x + area.size.width - size.width / 2.).max(min_x)),
        center
            .y
            .clamp(min_y, (area.origin.y + area.size.height - size.height).max(min_y)),
    )
}

fn point_on_orb(mouse: NSPoint, drawn_center: NSPoint, orb: f64) -> bool {
    let half = orb / 2.;
    (mouse.x - drawn_center.x).abs() <= half
        && mouse.y >= drawn_center.y
        && mouse.y <= drawn_center.y + orb
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h8_clamp_center_preserves_resting_position_and_point_on_orb_checks_both_axes() {
        let area = NSRect::new(NSPoint::new(0., 0.), NSSize::new(1440., 900.));
        let resting = NSPoint::new(1320., 690.);
        let expanded = clamp_center(resting, NSSize::new(400., 500.), area);
        assert_eq!(expanded.x, 1240.);
        assert_eq!(expanded.y, 400.);
        // Collapsing back to the 210x210 orb restores the exact resting edge position.
        let collapsed = clamp_center(resting, NSSize::new(210., 210.), area);
        assert_eq!(collapsed.x, 1320.);
        assert_eq!(collapsed.y, 690.);

        // Click inside the orb circle/square hits orb; clicks in transparent side flanks do not.
        let drawn = NSPoint::new(720., 100.);
        assert!(point_on_orb(NSPoint::new(720., 205.), drawn, 210.));
        assert!(!point_on_orb(NSPoint::new(560., 205.), drawn, 210.));
        assert!(!point_on_orb(NSPoint::new(880., 205.), drawn, 210.));
        assert!(!point_on_orb(NSPoint::new(720., 360.), drawn, 210.));
    }

    #[test]
    fn provider_key_edit_menu_binds_standard_shortcuts() {
        let items: Vec<(&str, String, &str)> = provider_key_edit_items()
            .into_iter()
            .map(|(label, action, key)| (label, action.name().to_string_lossy().into_owned(), key))
            .collect();
        assert_eq!(
            items,
            vec![
                ("Undo", "undo:".to_string(), "z"),
                ("Cut", "cut:".to_string(), "x"),
                ("Copy", "copy:".to_string(), "c"),
                ("Paste", "paste:".to_string(), "v"),
                ("Select All", "selectAll:".to_string(), "a"),
            ]
        );
    }
}
