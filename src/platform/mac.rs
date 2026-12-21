//! Non-activating AppKit overlay. The underlying application keeps keyboard focus.
use super::Gesture;
use crate::{Result, ui::Surface};
use objc2::{
    class, msg_send,
    rc::{Allocated, Retained, autoreleasepool},
    runtime::AnyObject as Obj,
};
use objc2_foundation::{NSDate, NSPoint, NSRect, NSSize, NSString};
use std::{ffi::c_void, ptr::null, time::Duration};
type Handle = *const c_void;
#[repr(C)]
struct CGImage {
    private: [u8; 0],
}
// SAFETY: the OS exposes CGImageRef as a pointer to an opaque CGImage.
unsafe impl objc2::encode::RefEncode for CGImage {
    const ENCODING_REF: objc2::encode::Encoding =
        objc2::encode::Encoding::Pointer(&objc2::encode::Encoding::Struct("CGImage", &[]));
}
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(alloc: Handle, bytes: *const u8, length: isize) -> Handle;
    fn CFRelease(item: Handle);
}
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> Handle;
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
    view: Retained<Obj>,
    mode: Retained<NSString>,
    space: Owned,
    center: NSPoint,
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
            let _: () = msg_send![&*panel,setOpaque:false];
            let _: () = msg_send![&*panel,setHasShadow:false];
            let _: () = msg_send![&*panel,setHidesOnDeactivate:false];
            let _: () = msg_send![&*panel,setCollectionBehavior:(1usize|256)];
            let clear: *mut Obj = msg_send![class!(NSColor), clearColor];
            let _: () = msg_send![&*panel,setBackgroundColor:clear];
            let view: Retained<Obj> = msg_send![class!(NSImageView), new];
            let _: () = msg_send![&*view,setImageScaling:2usize];
            let _: () = msg_send![&*panel,setContentView:&*view];
            let mode = NSString::from_str("kCFRunLoopDefaultMode");
            Ok(Self {
                app,
                panel,
                view,
                mode,
                area,
                space: Owned::new(CGColorSpaceCreateDeviceRGB())?,
                center,
                displayed: false,
                drag: None,
                last_size: NSSize::new(0., 0.),
                top: false,
                orb: 210.,
            })
        })
    }
    pub fn scale(&self) -> f32 {
        // SAFETY: the panel is owned on this thread.
        let n: f64 = unsafe { msg_send![&*self.panel, backingScaleFactor] };
        n as f32
    }
    fn place(&mut self) {
        let size = self.last_size;
        let min_x = self.area.origin.x + size.width / 2.;
        let min_y = self.area.origin.y;
        self.center.x = self.center.x.clamp(
            min_x,
            (self.area.origin.x + self.area.size.width - size.width / 2.).max(min_x),
        );
        self.center.y = self.center.y.clamp(
            min_y,
            (self.area.origin.y + self.area.size.height - size.height).max(min_y),
        );
        let rect = NSRect::new(
            NSPoint::new(self.center.x - size.width / 2., self.center.y),
            size,
        );
        // SAFETY: the panel is owned on this thread and the size is finite.
        unsafe {
            let _: () = msg_send![&*self.panel,setFrame:rect, display:false];
        }
    }
    pub fn render(&mut self, frame: &Surface, top: bool, orb: u32) -> Result<()> {
        self.orb = orb as f64;
        let size = NSSize::new(
            frame.w as f64 / frame.scale as f64,
            frame.h as f64 / frame.scale as f64,
        );
        // SAFETY: CFDataCreate copies exactly four consecutive bytes per BGRA pixel.
        // The CGImage retains provider and color space, NSImage retains the CGImage.
        autoreleasepool(|_| unsafe {
            if !self.displayed || self.top != top {
                let _: () = msg_send![&*self.panel,setLevel:if top {3isize}else{0isize}];
                self.top = top;
            }
            if self.last_size != size {
                self.last_size = size;
                self.place();
            }
            let data = Owned::new(CFDataCreate(
                null(),
                frame.pixels.as_ptr().cast(),
                (frame.pixels.len() * 4) as isize,
            ))?;
            let provider = Owned::new(CGDataProviderCreateWithCFData(data.0))?;
            let image = Owned::new(CGImageCreate(
                frame.w,
                frame.h,
                8,
                32,
                frame.w * 4,
                self.space.0,
                0x2002,
                provider.0,
                null(),
                false,
                0,
            ))?;
            let native: Allocated<Obj> = msg_send![class!(NSImage), alloc];
            let native: Retained<Obj> =
                msg_send![native,initWithCGImage:image.0.cast::<CGImage>(), size:size];
            let _: () = msg_send![&*self.view,setImage:&*native];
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
                        let on_orb = mouse.y <= self.center.y + self.orb;
                        if count == 2 {
                            self.drag = None;
                            return Some(Gesture::Double);
                        }
                        self.drag = Some((mouse, self.center, on_orb));
                        return None;
                    }
                    6 => {
                        if let Some((from, anchor, _)) = self.drag {
                            self.center = NSPoint::new(
                                anchor.x + mouse.x - from.x,
                                anchor.y + mouse.y - from.y,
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
                        return Some(if on_orb {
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
