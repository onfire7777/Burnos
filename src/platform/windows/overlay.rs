//! A separate transparent layered window for each guide. No keyboard
//! activation, mouse capture or polling of inaccessible screen contents.
use super::*;
use crate::{
    desktop::Bounds,
    ui::{Painter, overlay::Overlay},
};

pub(super) struct Guide(HWND);
impl Drop for Guide {
    fn drop(&mut self) {
        // SAFETY: the creating event thread owns this HWND.
        unsafe {
            DestroyWindow(self.0);
        }
    }
}

impl Window {
    pub(crate) fn in_front(&self, pid: i32) -> bool {
        let mut actual = 0;
        // SAFETY: system-owned foreground handle and live PID output.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut actual);
        }
        pid > 0 && actual == pid as u32
    }
    pub(crate) fn present_overlay(&mut self, scene: &Overlay, painter: &Painter) -> Result<()> {
        self.guides.clear();
        if matches!(scene, Overlay::Hidden) {
            return Ok(());
        }
        // SAFETY: all calls on this event thread. The class is already
        // registered. The DIB holds premultiplied pixels until the layered
        // window has made its own copy. The returned HWND is owned by Guide.
        unsafe {
            let screen = Bounds::checked(
                0,
                0,
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
            )
            .ok_or("Display size unavailable")?;
            for label in scene.paint(painter, screen, self.scale()) {
                let f = label.image;
                let target = POINT {
                    x: label.x,
                    y: label.y,
                };
                let size = SIZE {
                    cx: f.w as i32,
                    cy: f.h as i32,
                };
                let handle = CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    w!("BurnOS.Voice.Panel"),
                    w!("BurnOS guide"),
                    WS_POPUP,
                    target.x,
                    target.y,
                    size.cx,
                    size.cy,
                    null_mut(),
                    null_mut(),
                    GetModuleHandleW(null()),
                    null(),
                );
                if handle.is_null() {
                    return Err(io::Error::last_os_error().into());
                }
                let guide = Guide(handle);
                let dib = Dib::new(f.w, f.h)?;
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                if f.pixels.len() != dib.w * dib.h {
                    return Err("Guide bounds changed".into());
                }
                std::ptr::copy_nonoverlapping(f.pixels.as_ptr(), dib.bits, f.pixels.len());
                if UpdateLayeredWindow(
                    handle,
                    null_mut(),
                    &target,
                    &size,
                    dib.dc,
                    &POINT::default(),
                    0,
                    &blend,
                    ULW_ALPHA,
                ) == 0
                    || SetWindowPos(
                        handle,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    ) == 0
                {
                    return Err(io::Error::last_os_error().into());
                }
                self.guides.push(guide);
            }
            Ok(())
        }
    }
}
