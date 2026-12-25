//! Enumerate the real AppsFolder, including Store apps. Pass the selected
//! item's PIDL to the shell instead of constructing a command or app URL.
use super::*;
use ::windows::Win32::{
    System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    },
    UI::Shell::*,
};

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: created only after successful COM initialization on this thread.
        unsafe { CoUninitialize() }
    }
}

fn label(item: &IShellItem, kind: SIGDN) -> Option<String> {
    // SAFETY: COM owns the item for this call. GetDisplayName returns a
    // terminated task-allocator string. Release even on invalid UTF-16.
    unsafe {
        let p = item.GetDisplayName(kind).ok()?;
        if p.is_null() {
            return None;
        }
        let value = p.to_string().ok();
        CoTaskMemFree(Some(p.0.cast()));
        value.filter(|s| !s.is_empty())
    }
}

pub(super) fn run(request: Request, stop: &AtomicBool) -> Result<Outcome> {
    match request {
        Request::Foreground => return Ok(Outcome::Front(foreground()?)),
        Request::PrepareClose { wanted, reference } => {
            return prepare_close(wanted, reference, stop, false);
        }
        Request::CloseNamed { wanted, reference } => {
            return prepare_close(wanted, reference, stop, true);
        }
        Request::Close(ref target) => return close(target, stop),
        _ => {}
    }
    // SAFETY: dedicated worker. All acquired objects are released on this
    // apartment before the guard drops. The iterator writes one owned item.
    let _guard = unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .map_err(|_| "Windows couldn't start app discovery.")?;
        Apartment
    };
    if let Request::Visit(site) = request {
        let url: Vec<u16> = site.url().encode_utf16().chain([0]).collect();
        let mut call = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            lpVerb: ::windows::core::w!("open"),
            lpFile: ::windows::core::PCWSTR(url.as_ptr()),
            nShow: 1,
            ..Default::default()
        };
        if stop.load(Ordering::Acquire) {
            return Err("Cancelled.".into());
        }
        // SAFETY: Validated HTTPS is the sole file target. Both terminated
        // strings remain live for the call. No program or arguments supplied.
        unsafe { ShellExecuteExW(&mut call) }.map_err(|_| "Check your default browser.")?;
        return Ok(Outcome::Opened(site.label().into(), None));
    }
    let unavailable = "Windows couldn't read the installed app list.";
    let mut apps = Vec::new();
    unsafe {
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)
            .map_err(|_| unavailable)?;
        let items: IEnumShellItems = folder
            .BindToHandler(None, &BHID_EnumItems)
            .map_err(|_| unavailable)?;
        loop {
            if stop.load(Ordering::Acquire) {
                return Err("Cancelled.".into());
            }
            let mut next = [None];
            items.Next(&mut next, None).map_err(|_| unavailable)?;
            let [Some(item)] = next else {
                break;
            };
            let (Some(label), Some(key)) = (
                label(&item, SIGDN_NORMALDISPLAY),
                label(&item, SIGDN_PARENTRELATIVEPARSING),
            ) else {
                continue;
            };
            apps.push((App { label, key }, item));
            if apps.len() > 4096 {
                return Err("Too many apps to select reliably.".into());
            }
        }
    }
    resolve(request, apps, stop, |item| {
        // SAFETY: item came from AppsFolder, no transcript data enters the
        // shell. Keep the shell-allocated list live for synchronous dispatch.
        unsafe {
            let pidl = SHGetIDListFromObject(&item).map_err(|_| unavailable)?;
            if pidl.is_null() {
                return Err(unavailable.into());
            }
            let mut call = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_IDLIST
                    | SEE_MASK_NOCLOSEPROCESS
                    | SEE_MASK_NOASYNC
                    | SEE_MASK_FLAG_NO_UI,
                lpIDList: pidl.cast(),
                nShow: 1,
                ..Default::default()
            };
            let result = if !stop.load(Ordering::Acquire) {
                ShellExecuteExW(&mut call).is_ok()
            } else {
                false
            };
            CoTaskMemFree(Some(pidl.cast()));
            let started = if !call.hProcess.is_invalid() {
                use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
                use windows_sys::Win32::System::Threading::{GetProcessId, GetProcessTimes};
                let handle = call.hProcess.0;
                let id = GetProcessId(handle);
                let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
                let known =
                    GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) != 0;
                CloseHandle(handle);
                i32::try_from(id).ok().filter(|n| *n > 0).map(|pid| {
                    // Only this handle identifies the launched process. A
                    // subsequent foreground lookup could see a reused PID.
                    let mut target = Running::inspection_only(pid);
                    if known {
                        target.born = (u64::from(created.dwHighDateTime) << 32)
                            | u64::from(created.dwLowDateTime);
                    }
                    target
                })
            } else {
                None
            };
            if !result {
                return Err("Windows couldn't open that app.".into());
            }
            Ok(started)
        }
    })
}

const MAX_WINDOWS: usize = 512;

fn process_info(pid: u32) -> Result<(String, u64)> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
    };
    let missing = "I couldn't verify the application process.";
    let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    // SAFETY: Query-only handle, live UTF-16 output buffer, closed on every path.
    let ok = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return Err(missing.into());
        }
        let ok = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size) != 0
            && GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        ok
    };
    if !ok {
        return Err(missing.into());
    }
    let image = String::from_utf16(path.get(..size as usize).ok_or(missing)?)?;
    let born = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Ok((image, born))
}

struct UwpChildSearch {
    frame_pid: u32,
    child_pid: u32,
}

unsafe extern "system" fn find_uwp_child(
    hwnd: windows_sys::Win32::Foundation::HWND,
    data: isize,
) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    // SAFETY: Caller lends exclusive mutable access to UwpChildSearch during EnumChildWindows.
    let state = unsafe { &mut *(data as *mut UwpChildSearch) };
    let mut pid = 0u32;
    if unsafe { GetWindowThreadProcessId(hwnd, &mut pid) } != 0
        && pid != 0
        && pid != state.frame_pid
    {
        state.child_pid = pid;
        return 0;
    }
    1
}

fn resolve_uwp_child_pid(
    frame: windows_sys::Win32::Foundation::HWND,
    frame_pid: u32,
) -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::EnumChildWindows;
    let mut state = UwpChildSearch {
        frame_pid,
        child_pid: 0,
    };
    // SAFETY: Synchronous enumeration; state stays live for the duration of the call.
    unsafe {
        EnumChildWindows(
            frame,
            Some(find_uwp_child),
            std::ptr::from_mut(&mut state) as isize,
        );
    }
    (state.child_pid != 0).then_some(state.child_pid)
}

fn snapshot_window(hwnd: windows_sys::Win32::Foundation::HWND) -> Result<Running> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow};
    let missing = "I couldn't verify the application window.";
    let mut frame_pid = 0u32;
    // SAFETY: Read-only checks on a borrowed HWND.
    unsafe {
        if hwnd.is_null()
            || IsWindow(hwnd) == 0
            || GetWindowThreadProcessId(hwnd, &mut frame_pid) == 0
            || frame_pid == 0
        {
            return Err(missing.into());
        }
    }
    let (mut image, mut born) = process_info(frame_pid)?;
    let mut target_pid = frame_pid;
    if image
        .to_ascii_lowercase()
        .ends_with(r"\applicationframehost.exe")
        && let Some(child_pid) = resolve_uwp_child_pid(hwnd, frame_pid)
        && let Ok((child_image, child_born)) = process_info(child_pid)
    {
        image = child_image;
        born = child_born;
        target_pid = child_pid;
    }
    let mut owner = 0u32;
    // SAFETY: Recheck window ownership after querying process metadata.
    let stable = unsafe {
        IsWindow(hwnd) != 0 && GetWindowThreadProcessId(hwnd, &mut owner) != 0 && owner == frame_pid
    };
    if !stable {
        return Err(missing.into());
    }
    let stem = std::path::Path::new(&image)
        .file_stem()
        .and_then(|n| n.to_str())
        .ok_or(missing)?;
    let label = running::windows_exe_label(stem);
    if label.len() > 110 || label.chars().any(char::is_control) || crate::harness::sensitive(label)
    {
        return Err(missing.into());
    }
    Ok(Running {
        label: label.to_owned(),
        pid: i32::try_from(target_pid)?,
        image,
        born,
        window: hwnd as usize,
    })
}

fn foreground() -> Result<Running> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let missing = "I couldn't verify the frontmost application.";
    // SAFETY: Non-mutating read of the current foreground HWND.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return Err(missing.into());
    }
    let app = snapshot_window(hwnd)?;
    if unsafe { GetForegroundWindow() } != hwnd {
        return Err(missing.into());
    }
    Ok(app)
}

unsafe extern "system" fn collect_windows(
    hwnd: windows_sys::Win32::Foundation::HWND,
    data: isize,
) -> i32 {
    // SAFETY: Caller lends exclusive access to a preallocated Vec during synchronous EnumWindows.
    let rows = unsafe { &mut *(data as *mut Vec<windows_sys::Win32::Foundation::HWND>) };
    rows.push(hwnd);
    i32::from(rows.len() < MAX_WINDOWS)
}

fn is_cloaked(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    let mut cloaked = 0u32;
    // SAFETY: Query-only DWM attribute read into a live DWORD.
    let status = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            std::ptr::from_mut(&mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    status == 0 && cloaked != 0
}

fn running_windows(stop: &AtomicBool) -> Vec<Running> {
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            EnumWindows, GA_ROOT, GW_OWNER, GetAncestor, GetWindow, IsWindowVisible,
        },
    };
    let mut handles = Vec::<HWND>::with_capacity(MAX_WINDOWS);
    // SAFETY: Synchronous Z-order enumeration of top-level windows.
    unsafe {
        EnumWindows(
            Some(collect_windows),
            std::ptr::from_mut(&mut handles) as isize,
        );
    }
    let mut apps = Vec::new();
    for hwnd in handles {
        if stop.load(Ordering::Acquire) {
            return Vec::new();
        }
        // SAFETY: Read-only visibility and hierarchy queries on enumerated HWNDs.
        let eligible = unsafe {
            !hwnd.is_null()
                && IsWindowVisible(hwnd) != 0
                && GetAncestor(hwnd, GA_ROOT) == hwnd
                && GetWindow(hwnd, GW_OWNER).is_null()
        };
        if !eligible || is_cloaked(hwnd) {
            continue;
        }
        if let Ok(app) = snapshot_window(hwnd) {
            apps.push(app);
        }
    }
    apps
}

fn prepare_close(
    wanted: String,
    reference: Option<Running>,
    stop: &AtomicBool,
    execute_now: bool,
) -> Result<Outcome> {
    if stop.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    let front = foreground().ok();
    let running = running_windows(stop);
    match running::select_close_target(&wanted, reference.as_ref(), front.as_ref(), &running) {
        running::CloseSelection::NotRunning => Ok(Outcome::NotRunning(wanted)),
        running::CloseSelection::StaleReference => {
            Err("That app changed or is already closed. Name the app you want to close.".into())
        }
        running::CloseSelection::Ambiguous(items) => Ok(Outcome::CloseChoices(items)),
        running::CloseSelection::Matched(target) => {
            target.can_close()?;
            if execute_now {
                return close(&target, stop);
            }
            Ok(Outcome::ReviewClose(target))
        }
    }
}

fn close(expected: &Running, stop: &AtomicBool) -> Result<Outcome> {
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{IsWindow, PostMessageW, WM_CLOSE},
    };
    let hwnd = expected.window as HWND;
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return Err(format!("{} is already closed.", expected.label).into());
    }
    let actual = snapshot_window(hwnd)?;
    // SAFETY: Only post the ordinary close request to the reviewed HWND
    // (foreground, background, or minimized), with full identity revalidation
    // inside guarded_close. Check disappearance independently of delivery.
    running::guarded_close(
        expected,
        &actual,
        stop,
        || {
            if unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) } == 0 {
                return Err("Windows didn't accept the close request.".into());
            }
            Ok(())
        },
        || {
            if unsafe { IsWindow(hwnd) == 0 } {
                true
            } else {
                snapshot_window(hwnd).ok().as_ref() != Some(expected)
            }
        },
    )
}
