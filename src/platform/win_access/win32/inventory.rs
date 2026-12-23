//! Bounded list of visible top-level windows, not an application launcher.
use super::{Foreground, HWND, Ticket, process_start};
use crate::platform::win_access::policy::{CAPTION, caption, uncloaked};
use crate::platform::win_agent::{Failure, Inventory, Scope, Window};
use windows_sys::Win32::{
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    UI::{
        HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::*,
    },
};

const MAX_HANDLES: usize = 512;

// EnumWindows is synchronous. Do no allocation, COM work or string processing
// inside the callback. An extra slot distinguishes early stop from API failure.
unsafe extern "system" fn collect(hwnd: HWND, data: isize) -> i32 {
    // SAFETY: the caller lends its preallocated vector exclusively to this callback.
    let rows = unsafe { &mut *(data as *mut Vec<HWND>) };
    rows.push(hwnd);
    i32::from(rows.len() <= MAX_HANDLES)
}

fn on_screen(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: a query on a borrowed handle. The output is a live DWORD, the
    // documented type and size of this attribute.
    let status = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            std::ptr::from_mut(&mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    uncloaked(status, cloaked)
}

fn row(hwnd: HWND, scope: Scope, expected: Option<u64>) -> Option<Window> {
    let mut pid = 0;
    let mut title = [0u16; CAPTION + 2];
    // SAFETY: borrowed top-level handle, stack-owned output buffers. Recheck
    // ownership across the caption read. Never request a child Edit's text.
    unsafe {
        let thread = GetWindowThreadProcessId(hwnd, &mut pid);
        if thread == 0
            || !scope.allows(pid)
            || IsWindowVisible(hwnd) == 0
            || !on_screen(hwnd)
            || GetAncestor(hwnd, GA_ROOT) != hwnd
        {
            return None;
        }
        let created = process_start(pid).ok()?;
        if expected.is_some_and(|at| at != created) {
            return None;
        }
        let n =
            usize::try_from(GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32)).ok()?;
        if n == 0 {
            return None;
        }
        // Too long or malformed: keep it nameless, so the list counts it as withheld.
        let title = caption(&title[..n]).unwrap_or_default();
        let dpi = GetDpiForWindow(hwnd);
        let mut current = 0;
        if dpi == 0
            || GetWindowThreadProcessId(hwnd, &mut current) != thread
            || current != pid
            || process_start(pid).ok()? != created
        {
            return None;
        }
        Some(Window {
            pid,
            created,
            handle: hwnd as usize,
            title,
            dpi,
            foreground: GetForegroundWindow() == hwnd,
            minimized: IsIconic(hwnd) != 0,
            enabled: IsWindowEnabled(hwnd) != 0,
        })
    }
}

pub(in crate::platform::win_access) fn list(
    scope: Scope,
    pinned: Option<u64>,
    ticket: &Ticket,
) -> Result<Inventory, Failure> {
    if let Scope::Process(pid) = scope {
        if !scope.allows(pid) {
            return Err(Failure::Protected);
        }
        if let Some(at) = pinned
            && process_start(pid).ok() != Some(at)
        {
            return Err(Failure::Stale);
        }
    }
    let mut handles = Vec::<HWND>::with_capacity(MAX_HANDLES + 1);
    // SAFETY: collect borrows this vector only for the synchronous enumeration.
    let ok = unsafe { EnumWindows(Some(collect), std::ptr::from_mut(&mut handles) as isize) };
    let truncated = handles.len() > MAX_HANDLES;
    if ok == 0 && !truncated {
        return Err(Failure::Unavailable);
    }
    let mut result = Inventory {
        truncated,
        ..Inventory::default()
    };
    let rows = handles.into_iter().take(MAX_HANDLES).map(|hwnd| {
        if ticket.pending() {
            Ok(row(hwnd, scope, pinned))
        } else {
            Err(Failure::Cancelled)
        }
    });
    result.fill(scope, rows)?;
    Ok(result)
}

pub(in crate::platform::win_access) fn check(window: &Window) -> Result<(), Failure> {
    // SAFETY: ask Windows for the foreground handle, never accept a caller's HWND.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() || hwnd as usize != window.handle {
        return Err(Failure::NotForeground);
    }
    if row(hwnd, Scope::Process(window.pid), Some(window.created)).as_ref() != Some(window) {
        return Err(Failure::Stale);
    }
    Ok(())
}

impl Foreground {
    pub(in crate::platform::win_access) fn matches(&self, window: &Window) -> bool {
        self.window as usize == window.handle
            && self.pid as u32 == window.pid
            && self.created == window.created
    }
}
