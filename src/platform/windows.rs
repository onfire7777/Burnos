//! Layered, non-activating Win32 orb. The DIB is reused until the size changes.
use super::Gesture;
mod overlay;
use crate::{
    Result,
    ui::{Pixel, Surface},
};
use std::{
    io,
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::*,
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};
unsafe extern "system" fn proc(hwnd: HWND, message: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: Win32 owns these message parameters. Posting quit lets Rust
    // drop the window and audio streams together outside the callback.
    unsafe {
        match message {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
            WM_CLOSE => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, message, w, l),
        }
    }
}
struct Dib {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: *mut Pixel,
    w: usize,
    h: usize,
}
impl Dib {
    fn new(w: usize, h: usize) -> Result<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the format is top-down 32-bit BGRA, exactly w*h pixels.
        // No bitmap is deleted while it remains selected in the memory DC.
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            let mut bits = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() || bits.is_null() {
                let error = io::Error::last_os_error();
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                DeleteDC(dc);
                return Err(error.into());
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_null() {
                DeleteObject(bitmap);
                DeleteDC(dc);
                return Err("Cannot select window bitmap".into());
            }
            Ok(Self {
                dc,
                bitmap,
                previous,
                bits: bits.cast(),
                w,
                h,
            })
        }
    }
}
impl Drop for Dib {
    fn drop(&mut self) {
        // SAFETY: all handles are owned by this thread and released exactly once.
        unsafe {
            SelectObject(self.dc, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}
pub struct Window {
    hwnd: HWND,
    dib: Option<Dib>,
    guides: Vec<overlay::Guide>,
    anchor: POINT,
    drawn_anchor: POINT,
    drag: Option<(POINT, POINT, bool)>,
    top: Option<bool>,
    orb: i32,
}
impl Window {
    pub fn open(location: Option<[i32; 2]>) -> Result<Self> {
        // SAFETY: the window class and callback have process lifetime, and all
        // window operations occur on the owning thread.
        unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(null());
            let wc = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: w!("BurnOS.Voice.Panel"),
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            let dpi = GetDpiForSystem() as i32;
            let [x, y] = location.unwrap_or([
                GetSystemMetrics(SM_CXSCREEN) - 235 * dpi / 96,
                GetSystemMetrics(SM_CYSCREEN) - 80 * dpi / 96,
            ]);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                wc.lpszClassName,
                w!("BurnOS"),
                WS_POPUP,
                x,
                y,
                1,
                1,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                return Err(io::Error::last_os_error().into());
            }
            Ok(Self {
                hwnd,
                dib: None,
                guides: vec![],
                anchor: POINT { x, y },
                drawn_anchor: POINT { x, y },
                drag: None,
                top: None,
                orb: 210,
            })
        }
    }
    pub fn scale(&self) -> f32 {
        // SAFETY: handle owned by this window.
        (unsafe { GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.).min(3.)
    }
    fn clamp_to_monitor(point: POINT, w: i32, h: i32) -> POINT {
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut x = point.x;
        let mut y = point.y;
        // SAFETY: the matching monitor is queried each frame to allow DPI changes.
        if unsafe {
            GetMonitorInfoW(MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST), &mut mi)
        } != 0
        {
            let bounds = mi.rcWork;
            let min_x = bounds.left + w / 2;
            x = x.clamp(min_x, (bounds.right - w + w / 2).max(min_x));
            y = y.clamp((bounds.top + h).min(bounds.bottom), bounds.bottom);
        }
        POINT { x, y }
    }
    fn position(&mut self, w: i32, h: i32) -> POINT {
        self.drawn_anchor = Self::clamp_to_monitor(self.anchor, w, h);
        POINT {
            x: self.drawn_anchor.x - w / 2,
            y: self.drawn_anchor.y - h,
        }
    }
    pub fn render(&mut self, frame: &Surface, top: bool, orb: u32) -> Result<()> {
        let size = SIZE {
            cx: frame.w as i32,
            cy: frame.h as i32,
        };
        self.orb = (orb as f32 * frame.scale).round() as i32;
        let point = self.position(size.cx, size.cy);
        let src = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        if self
            .dib
            .as_ref()
            .is_none_or(|b| b.w != frame.w || b.h != frame.h)
        {
            self.dib = Some(Dib::new(frame.w, frame.h)?)
        }
        let b = self.dib.as_ref().ok_or("No window buffer")?;
        if frame.pixels.len() != b.w * b.h {
            return Err("Incorrect window bounds".into());
        }
        // SAFETY: the destination DIB is independently allocated with the exact
        // dimensions above. UpdateLayeredWindow consumes our BGRA bytes synchronously.
        unsafe {
            GdiFlush();
            std::ptr::copy_nonoverlapping(frame.pixels.as_ptr(), b.bits, frame.pixels.len());
            if UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &point,
                &size,
                b.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            ) == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            if self.top != Some(top) {
                if SetWindowPos(
                    self.hwnd,
                    if top { HWND_TOPMOST } else { HWND_NOTOPMOST },
                    0,
                    0,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                ) == 0
                {
                    return Err(io::Error::last_os_error().into());
                }
                self.top = Some(top);
            }
        }
        Ok(())
    }
    pub fn poll(&mut self, timeout: Duration) -> Option<Gesture> {
        let mut msg = MSG::default();
        // SAFETY: PeekMessage initializes msg, which stays on the UI thread.
        unsafe {
            MsgWaitForMultipleObjectsEx(
                0,
                null(),
                timeout.as_millis().min(1000) as u32,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            if PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) == 0 {
                return None;
            }
            if msg.message == WM_QUIT {
                return Some(Gesture::Quit);
            }
            if msg.hwnd == self.hwnd {
                let cursor = msg.pt;
                match msg.message {
                    WM_LBUTTONDOWN => {
                        SetCapture(self.hwnd);
                        let on_orb = (cursor.x - self.drawn_anchor.x).abs() <= self.orb / 2
                            && cursor.y >= self.drawn_anchor.y - self.orb
                            && cursor.y <= self.drawn_anchor.y;
                        self.drag = Some((cursor, self.anchor, on_orb));
                        return None;
                    }
                    WM_LBUTTONDBLCLK => {
                        let on_orb = (cursor.x - self.drawn_anchor.x).abs() <= self.orb / 2
                            && cursor.y >= self.drawn_anchor.y - self.orb
                            && cursor.y <= self.drawn_anchor.y;
                        self.drag = None;
                        ReleaseCapture();
                        if on_orb {
                            return Some(Gesture::Double);
                        }
                        return None;
                    }
                    WM_RBUTTONUP => return Some(Gesture::Menu),
                    WM_MOUSEMOVE => {
                        if let Some((start, origin, _)) = self.drag {
                            let target = POINT {
                                x: origin.x + cursor.x - start.x,
                                y: origin.y + cursor.y - start.y,
                            };
                            self.anchor = Self::clamp_to_monitor(target, self.orb, self.orb);
                            return None;
                        }
                    }
                    WM_LBUTTONUP => {
                        ReleaseCapture();
                        let (start, _, on_orb) = self.drag.take()?;
                        if (cursor.x - start.x).abs() + (cursor.y - start.y).abs() > 3 {
                            return Some(Gesture::Move([self.anchor.x, self.anchor.y]));
                        }
                        return Some(if on_orb && msg.wParam & 0x0004 != 0 {
                            // MK_SHIFT
                            Gesture::OpenConversation
                        } else if on_orb {
                            Gesture::Click
                        } else {
                            Gesture::Dismiss
                        });
                    }
                    _ => {}
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            None
        }
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: drop executes on the thread that created this HWND.
        unsafe {
            DestroyWindow(self.hwnd);
        }
    }
}

impl Window {
    pub(crate) fn provider_key(
        &self,
        provider: crate::cloud::Provider,
        practice: bool,
    ) -> Result<Option<crate::cloud::Secret>> {
        use crate::cloud::{Secret, wipe};
        use windows_sys::Win32::{
            Foundation::{ERROR_CANCELLED, ERROR_SUCCESS},
            Security::Credentials::*,
        };
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<_>>();
        let target = wide(&format!("BurnOS/{}", provider.host()));
        let title = wide(if practice {
            "BurnOS · Test private entry"
        } else {
            "BurnOS · Connect a model provider"
        });
        let note = if practice {
            wide("Use fictional text only. This test sends nothing and saves nothing.")
        } else {
            wide(&format!(
                "Paste your {} API key into Password to load models from {}. The microphone is paused. The key stays in memory until disconnect or quit.",
                provider.name(),
                provider.host()
            ))
        };
        let ui = CREDUI_INFOW {
            cbSize: size_of::<CREDUI_INFOW>() as u32,
            hwndParent: self.hwnd,
            pszCaptionText: title.as_ptr(),
            pszMessageText: note.as_ptr(),
            ..Default::default()
        };
        let mut name = [0u16; 514];
        let label = wide(&format!("{} API key", provider.name()));
        name[..label.len()].copy_from_slice(&label);
        let mut key = [0u16; 513];
        let mut save = 0;
        let flags = CREDUI_FLAGS_GENERIC_CREDENTIALS
            | CREDUI_FLAGS_DO_NOT_PERSIST
            | CREDUI_FLAGS_ALWAYS_SHOW_UI
            | CREDUI_FLAGS_KEEP_USERNAME;
        // SAFETY: synchronous CredUI with an owning desktop window and
        // bounded, live UTF-16 buffers. It does not store the credential.
        let result = unsafe {
            CredUIPromptForCredentialsW(
                &ui,
                target.as_ptr(),
                std::ptr::null(),
                0,
                name.as_mut_ptr(),
                name.len() as u32,
                key.as_mut_ptr(),
                key.len() as u32,
                &mut save,
                flags,
            )
        };
        let outcome = match result {
            ERROR_CANCELLED => Ok(None),
            ERROR_SUCCESS => {
                let size = key.iter().position(|c| *c == 0).unwrap_or(key.len());
                if size == key.len() || !key[..size].iter().all(|c| *c <= 127) {
                    Err("That key doesn't look valid.".into())
                } else {
                    Secret::parse(key[..size].iter().map(|c| *c as u8).collect()).map(Some)
                }
            }
            _ => Err("The private entry field is unavailable.".into()),
        };
        wipe(&mut key);
        wipe(&mut name);
        outcome
    }
}
