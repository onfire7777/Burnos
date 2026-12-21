//! Nonactivating, hit-test transparent NSPanel surfaces for short-lived
//! drawing. Each layer is uploaded once, independent of the orb's frame rate.
use super::*;
use crate::{
    desktop::Bounds,
    ui::{Painter, overlay::Overlay},
};

pub(super) struct Guide(Retained<Obj>);
impl Drop for Guide {
    fn drop(&mut self) {
        // SAFETY: the guide is retained by the main thread, with
        // releasedWhenClosed disabled.
        unsafe {
            let _: () = msg_send![&*self.0, close];
        }
    }
}

impl Window {
    pub(crate) fn in_front(&self, pid: i32) -> bool {
        // SAFETY: Main thread only. No desktop tree traversal on a frame.
        autoreleasepool(|_| unsafe {
            let workspace: Retained<Obj> = msg_send![class!(NSWorkspace), sharedWorkspace];
            let front: Option<Retained<Obj>> = msg_send![&*workspace, frontmostApplication];
            front.is_some_and(|app| {
                let actual: i32 = msg_send![&*app, processIdentifier];
                actual == pid
            })
        })
    }
    pub(crate) fn present_overlay(&mut self, scene: &Overlay, painter: &Painter) -> Result<()> {
        self.guides.clear();
        if matches!(scene, Overlay::Hidden) {
            return Ok(());
        }
        // SAFETY: all AppKit objects are owned by the main thread. Use
        // NSScreen.screens[0] for the global AX/AppKit coordinate transform.
        autoreleasepool(|_| unsafe {
            let screens: Retained<Obj> = msg_send![class!(NSScreen), screens];
            let first: Option<Retained<Obj>> = msg_send![&*screens, firstObject];
            let main = first.ok_or("No primary display")?;
            let frame: NSRect = msg_send![&*main, frame];
            let bounds = Bounds::checked(0, 0, frame.size.width as i32, frame.size.height as i32)
                .ok_or("Display size unavailable")?;
            let scale = self.scale().clamp(1., 3.);
            for label in scene.paint(painter, bounds, scale) {
                let surface = label.image;
                let size = NSSize::new(
                    surface.w as f64 / scale as f64,
                    surface.h as f64 / scale as f64,
                );
                let rect = NSRect::new(
                    NSPoint::new(
                        label.x as f64,
                        frame.size.height - label.y as f64 - size.height,
                    ),
                    size,
                );
                let image = Self::image(&self.space, surface.w, &surface.pixels)?;
                let panel: Allocated<Obj> = msg_send![class!(NSPanel), alloc];
                let panel: Retained<Obj> = msg_send![panel,initWithContentRect:rect,styleMask:128usize,backing:2usize,defer:false];
                let _: () = msg_send![&*panel,setReleasedWhenClosed:false];
                let _: () = msg_send![&*panel,setOpaque:false];
                let _: () = msg_send![&*panel,setHasShadow:false];
                let _: () = msg_send![&*panel,setHidesOnDeactivate:false];
                let _: () = msg_send![&*panel,setIgnoresMouseEvents:true];
                let _: () = msg_send![&*panel,setCollectionBehavior:(1usize|64|256)];
                let _: () = msg_send![&*panel,setLevel:4isize];
                let clear: *mut Obj = msg_send![class!(NSColor), clearColor];
                let _: () = msg_send![&*panel,setBackgroundColor:clear];
                let view: Retained<Obj> = msg_send![class!(NSView), new];
                let layer: Retained<Obj> = msg_send![class!(CALayer), layer];
                let _: () = msg_send![&*layer,setContentsScale:scale as f64];
                let _: () = msg_send![&*layer,setContents:image.0.cast::<Obj>()];
                let _: () = msg_send![&*view,setLayer:&*layer];
                let _: () = msg_send![&*view,setWantsLayer:true];
                let _: () = msg_send![&*panel,setContentView:&*view];
                let _: () = msg_send![&*panel, orderFrontRegardless];
                self.guides.push(Guide(panel));
            }
            Ok(())
        })
    }
}
