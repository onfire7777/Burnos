//! Win32 checks independent of an app's UIA provider. All messages have an
//! explicit recipient. Never change the foreground, keyboard state or clipboard.
pub(super) mod inventory;
use super::policy::{CAPTION, Ticket, expected_caret, fits, native_edit};
use crate::{Result, desktop::Shortcut};
use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HWND},
    System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    UI::{
        Controls::{EM_CANUNDO, EM_GETLIMITTEXT, EM_GETPASSWORDCHAR, EM_GETSEL, EM_REPLACESEL},
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};

const CHANGED: &str = "The active window or field changed. No input sent.";
const UNKNOWN: &str = "Windows could not confirm the action. Check the app before retrying.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Edit {
    Other,
    Protected,
    ReadOnly,
    Writable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Foreground {
    pub window: HWND,
    pub focus: HWND,
    pub pid: i32,
    thread: u32,
    created: u64,
}

pub(super) fn browser(pid: i32) -> bool {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    let mut buffer = [0u16; 1024];
    let mut n = buffer.len() as u32;
    // SAFETY: Query-only access, a live writable UTF-16 buffer and a
    // length in code units. Always release the handle after the query.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let ok = QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut n);
        CloseHandle(handle);
        ok != 0
            && (n as usize) <= buffer.len()
            && String::from_utf16(&buffer[..n as usize])
                .is_ok_and(|s| crate::desktop::shortcut::known_exe(&s))
    }
}

fn process_start(pid: u32) -> Result<u64> {
    let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the process handle is query-only, closed even if the query fails.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return Err("Windows denied access to this app.".into());
        }
        let ok = GetProcessTimes(process, &mut created, &mut exit, &mut kernel, &mut user);
        CloseHandle(process);
        if ok == 0 {
            return Err(CHANGED.into());
        }
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

impl Foreground {
    pub fn current() -> Result<Self> {
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let (mut pid, mut owner) = (0, 0);
        // SAFETY: the OS validates borrowed HWNDs. The only output pointers are
        // initialized, live structs of the SDK's exact expected sizes.
        unsafe {
            let window = GetForegroundWindow();
            let thread = GetWindowThreadProcessId(window, &mut pid);
            if window.is_null() || thread == 0 || pid == 0 || pid == std::process::id() {
                return Err("Focus another app first.".into());
            }
            if GetGUIThreadInfo(thread, &mut gui) == 0
                || gui.hwndActive != window
                || gui.hwndFocus.is_null()
                || !gui.hwndCapture.is_null()
                || gui.flags
                    & (GUI_INMOVESIZE | GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE)
                    != 0
                || GetAncestor(gui.hwndFocus, GA_ROOT) != window
                || GetWindowThreadProcessId(gui.hwndFocus, &mut owner) != thread
                || owner != pid
                || IsWindowEnabled(gui.hwndFocus) == 0
                || IsWindowVisible(gui.hwndFocus) == 0
                || IsWindowEnabled(window) == 0
            {
                return Err("Focus an enabled control in a single app window first.".into());
            }
            let created = process_start(pid)?;
            if GetForegroundWindow() != window {
                return Err(CHANGED.into());
            }
            Ok(Self {
                window,
                focus: gui.hwndFocus,
                pid: pid.try_into()?,
                thread,
                created,
            })
        }
    }

    pub fn title(&self) -> String {
        let mut title = [0u16; CAPTION + 1];
        // SAFETY: read only the top-level caption into a bounded buffer.
        let n = unsafe { GetWindowTextW(self.window, title.as_mut_ptr(), title.len() as i32) };
        let text = String::from_utf16_lossy(&title[..n as usize]);
        if text.trim().is_empty() || text.chars().any(char::is_control) {
            format!("App {}", self.pid)
        } else {
            text.trim().into()
        }
    }

    /// Only documented system messages below WM_USER. No private pointers
    /// cross the process boundary. Win32 marshals EM_REPLACESEL's UTF-16 buffer.
    fn message(&self, id: u32, w: usize, l: isize) -> Option<usize> {
        let mut result = 0;
        // SAFETY: all callers below supply the required arguments for their
        // specific message. The output and any source buffer live for this call.
        let ok = unsafe {
            SendMessageTimeoutW(
                self.focus,
                id,
                w,
                l,
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT | SMTO_BLOCK,
                180,
                &mut result,
            )
        };
        (ok != 0).then_some(result)
    }

    pub fn shortcut(&self, shortcut: Shortcut, ticket: &Ticket) -> Result<String> {
        use windows_sys::Win32::System::SystemServices::{
            APPCOMMAND_BROWSER_BACKWARD, APPCOMMAND_BROWSER_FORWARD, APPCOMMAND_BROWSER_REFRESH,
            APPCOMMAND_FIND,
        };
        let app_command = match shortcut {
            Shortcut::NewTab => return Err("Use the browser's new-tab control.".into()),
            Shortcut::Undo => {
                if self.edit()? != Edit::Writable
                    || self.message(EM_CANUNDO, 0, 0).is_none_or(|n| n == 0)
                {
                    return Err("The focused native field has no available undo.".into());
                }
                self.check()?;
                if !ticket.start() {
                    return Err(CHANGED.into());
                }
                if self.message(WM_UNDO, 0, 0).is_none_or(|n| n == 0) {
                    return Err(UNKNOWN.into());
                }
                return Ok("The field confirmed undo.".into());
            }
            Shortcut::Find => APPCOMMAND_FIND,
            Shortcut::Back => APPCOMMAND_BROWSER_BACKWARD,
            Shortcut::Forward => APPCOMMAND_BROWSER_FORWARD,
            Shortcut::Reload => APPCOMMAND_BROWSER_REFRESH,
        };
        if !browser(self.pid) {
            return Err(CHANGED.into());
        }
        self.check()?;
        if !ticket.start() {
            return Err(CHANGED.into());
        }
        let mut handled = 0;
        // SAFETY: One documented app command to the verified window. The
        // low word contains no modifier keys. No global keyboard events.
        let sent = unsafe {
            SendMessageTimeoutW(
                self.window,
                WM_APPCOMMAND,
                self.focus as usize,
                (app_command as isize) << 16,
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT | SMTO_BLOCK,
                180,
                &mut handled,
            )
        };
        if sent == 0 || handled == 0 {
            return Err(UNKNOWN.into());
        }
        Ok("Sent the browser shortcut.".into())
    }

    pub fn edit(&self) -> Result<Edit> {
        let mut class = [0u16; 256];
        // SAFETY: borrowed HWND and a live buffer sized in UTF-16 units.
        let n = unsafe { GetClassNameW(self.focus, class.as_mut_ptr(), class.len() as i32) };
        if n == 0 {
            return Err(CHANGED.into());
        }
        if !native_edit(&String::from_utf16_lossy(&class[..n as usize]).to_ascii_lowercase()) {
            return Ok(Edit::Other);
        }
        // SAFETY: the window is a member of the edit class allowlist above.
        let style = unsafe { GetWindowLongW(self.focus, GWL_STYLE) };
        if style == 0
            || style & ES_PASSWORD != 0
            || self.message(EM_GETPASSWORDCHAR, 0, 0) != Some(0)
        {
            return Ok(Edit::Protected);
        }
        // SAFETY: read-only test of a borrowed handle.
        if style & ES_READONLY != 0 || unsafe { IsWindowUnicode(self.focus) } == 0 {
            return Ok(Edit::ReadOnly);
        }
        Ok(Edit::Writable)
    }

    pub fn check(&self) -> Result<()> {
        if *self != Self::current()? || self.edit()? == Edit::Protected {
            return Err(CHANGED.into());
        }
        // SAFETY: non-mutating, instantaneous keyboard and mouse state queries.
        if [
            VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN, VK_LBUTTON, VK_RBUTTON,
        ]
        .iter()
        .any(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
        {
            return Err("Release the mouse and modifier keys first.".into());
        }
        Ok(())
    }

    pub fn selection(&self) -> Option<(u32, u32)> {
        // Use documented 32-bit offsets, even past the packed return value's
        // 65,535-unit limit. Win32 marshals both DWORDs for this system message.
        let (mut start, mut end) = (u32::MAX, u32::MAX);
        self.message(
            EM_GETSEL,
            std::ptr::from_mut(&mut start) as usize,
            std::ptr::from_mut(&mut end) as isize,
        )?;
        (start <= end && end != u32::MAX).then_some((start, end))
    }

    pub fn replace(
        &self,
        mut text: Vec<u16>,
        selection: (u32, u32),
        ticket: &Ticket,
    ) -> Result<u32> {
        if self.edit()? != Edit::Writable {
            return Err(CHANGED.into());
        }
        let length = self.message(WM_GETTEXTLENGTH, 0, 0).ok_or(CHANGED)?;
        let limit = self.message(EM_GETLIMITTEXT, 0, 0).ok_or(CHANGED)?;
        if !fits(selection, text.len(), length, limit) {
            return Err("The selection changed or the text exceeds this field's limit.".into());
        }
        let caret = expected_caret(selection, text.len()).ok_or("Invalid text selection.")?;
        text.push(0);
        self.check()?;
        if self.selection() != Some(selection)
            || self.edit()? != Edit::Writable
            || Self::current()? != *self
            || !ticket.start()
        {
            return Err(CHANGED.into());
        }
        // Exactly one undoable replacement at the caret. No WM_SETTEXT, no
        // per-character input and no repeat if the app failed to acknowledge.
        self.message(EM_REPLACESEL, 1, text.as_ptr() as isize)
            .ok_or(UNKNOWN)?;
        if self.selection() != Some((caret, caret)) {
            return Err("Insertion could not be verified. Check the field before retrying.".into());
        }
        Ok(caret)
    }

    pub fn press(&self, key: &str, ticket: &Ticket) -> Result<String> {
        let vk = match key {
            "enter" | "return" => VK_RETURN,
            "tab" => VK_TAB,
            "escape" => VK_ESCAPE,
            "left" => VK_LEFT,
            "right" => VK_RIGHT,
            "up" => VK_UP,
            "down" => VK_DOWN,
            "space" => VK_SPACE,
            "backspace" => VK_BACK,
            "delete" => VK_DELETE,
            "home" => VK_HOME,
            "end" => VK_END,
            "page up" => VK_PRIOR,
            "page down" => VK_NEXT,
            _ => return Err("Unknown key.".into()),
        };
        // SAFETY: only a fixed virtual key, no arbitrary key sequences.
        let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
        if scan == 0 {
            return Err("The keyboard does not support that key.".into());
        }
        let down = 1 | ((scan & 0xff) << 16) | (u32::from(scan >> 8 == 0xe0) << 24);
        self.check()?;
        if !ticket.start() {
            return Err(CHANGED.into());
        }
        // SAFETY: both messages are scalar-only and bound to the exact same
        // native child. The target message loop handles TranslateMessage.
        unsafe {
            if PostMessageW(self.focus, WM_KEYDOWN, vk.into(), down as isize) == 0
                || PostMessageW(
                    self.focus,
                    WM_KEYUP,
                    vk.into(),
                    (down | 0xc000_0000) as isize,
                ) == 0
            {
                return Err(UNKNOWN.into());
            }
        }
        Ok("Sent the key to the focused control.".into())
    }

    pub fn press_key_chord(
        &self,
        chord: &crate::desktop::deep_use::KeyChord,
        ticket: &Ticket,
    ) -> Result<()> {
        let ev = chord
            .windows_vk()
            .ok_or_else(|| format!("Unsupported key chord: {}", chord.display_label()))?;
        let make_input = |vk: u16, key_up: bool| -> INPUT {
            // SAFETY: MapVirtualKeyW is a read-only layout lookup for a VK code.
            let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
            let mut flags = if key_up { KEYEVENTF_KEYUP } else { 0 };
            if scan >> 8 == 0xe0 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        wScan: (scan & 0xff) as u16,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        };
        let mut inputs = Vec::with_capacity(ev.modifier_vks.len() * 2 + 2);
        for &m_vk in &ev.modifier_vks {
            inputs.push(make_input(m_vk, false));
        }
        inputs.push(make_input(ev.vk, false));
        inputs.push(make_input(ev.vk, true));
        for &m_vk in ev.modifier_vks.iter().rev() {
            inputs.push(make_input(m_vk, true));
        }
        self.check()?;
        if !ticket.start() {
            return Err(CHANGED.into());
        }
        // SAFETY: `inputs` is a contiguous slice of initialized `INPUT` structs
        // pairing every modifier/key down with its matching key up in one atomic
        // `SendInput` batch after foreground, protected-field, and ticket checks.
        let sent = unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                size_of::<INPUT>() as i32,
            )
        };
        if sent as usize != inputs.len() {
            return Err(UNKNOWN.into());
        }
        Ok(())
    }

    pub fn wheel(
        &self,
        point: (i32, i32),
        ticks: i32,
        zoom: bool,
        ticket: &Ticket,
    ) -> Result<String> {
        // WM_MOUSEWHEEL takes signed 16-bit *screen* coordinates and a signed
        // delta. Reject overflow instead of wrapping to a different point.
        let (x, y) = (i16::try_from(point.0)?, i16::try_from(point.1)?);
        let delta = i16::try_from(
            ticks
                .checked_mul(WHEEL_DELTA as i32)
                .ok_or("Invalid scroll.")?,
        )?;
        let coords = ((y as u16 as u32) << 16) | x as u16 as u32;
        let flags = if zoom { 0x0008 } else { 0 }; // MK_CONTROL, scoped to this message.
        let param = ((delta as u16 as usize) << 16) | flags;
        self.check()?;
        if !ticket.start() {
            return Err(CHANGED.into());
        }
        self.message(WM_MOUSEWHEEL, param, coords as isize)
            .ok_or(UNKNOWN)?;
        Ok(if zoom { "Sent zoom." } else { "Sent scroll." }.into())
    }
}

impl Foreground {
    pub fn hit(&self, p: crate::desktop::Point) -> Result<(HWND, isize)> {
        use windows_sys::Win32::{
            Foundation::{POINT, RECT},
            Graphics::Gdi::ScreenToClient,
        };
        self.check()?;
        let mut xy = POINT { x: p.x, y: p.y };
        let mut rc = RECT::default();
        let mut pid = 0;
        // SAFETY: borrowed HWNDs, stack-allocated outputs. Refuse chrome,
        // disabled controls, occlusion by another window, and any different PID.
        unsafe {
            let handle = WindowFromPoint(xy);
            if handle.is_null()
                || GetAncestor(handle, GA_ROOT) != self.window
                || GetWindowThreadProcessId(handle, &mut pid) == 0
                || pid != self.pid as u32
                || IsWindowEnabled(handle) == 0
                || IsWindowVisible(handle) == 0
                || ScreenToClient(handle, &mut xy) == 0
                || GetClientRect(handle, &mut rc) == 0
                || !(rc.left..rc.right).contains(&xy.x)
                || !(rc.top..rc.bottom).contains(&xy.y)
            {
                return Err(CHANGED.into());
            }
            let x = i16::try_from(xy.x)?;
            let y = i16::try_from(xy.y)?;
            let offset = ((y as u16 as u32) << 16) | (x as u16 as u32);
            Ok((handle, offset as isize))
        }
    }
    pub fn click_at(
        &self,
        p: crate::desktop::Point,
        handle: HWND,
        offset: isize,
        ticket: &Ticket,
    ) -> Result<String> {
        use crate::desktop::Button;
        if self.hit(p)? != (handle, offset) || !ticket.start() {
            return Err(CHANGED.into());
        }
        let (down, up, flag) = if p.button == Button::Right {
            (WM_RBUTTONDOWN, WM_RBUTTONUP, 2)
        } else {
            (WM_LBUTTONDOWN, WM_LBUTTONUP, 1)
        };
        // SAFETY: only scalar client coordinates and button masks, addressed
        // to the child we just rechecked. No global cursor or focus change.
        unsafe {
            if PostMessageW(handle, down, flag, offset) == 0
                || PostMessageW(handle, up, 0, offset) == 0
                || (p.button == Button::Double
                    && (PostMessageW(handle, WM_LBUTTONDBLCLK, 1, offset) == 0
                        || PostMessageW(handle, up, 0, offset) == 0))
            {
                return Err(UNKNOWN.into());
            }
        }
        Ok("Sent the click to the selected window.".into())
    }
}
