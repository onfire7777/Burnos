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
            let front = foreground()?;
            if !front.is_request_for(&wanted, reference.as_ref()) {
                return Err(format!(
                    "{} is in front. Bring the app you want to close to the front first.",
                    front.label
                )
                .into());
            }
            front.can_close()?;
            return Ok(Outcome::ReviewClose(front));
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

// Only the foreground top-level HWND is eligible. Don't ask a slow UIA
// provider to enumerate the tree to get an executable's name.
fn foreground() -> Result<Running> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        },
        UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    };
    let missing = "I couldn't verify the frontmost application.";
    let mut pid = 0;
    let [mut created, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    let mut path = vec![0u16; 32768];
    let mut size = path.len() as u32;
    // SAFETY: The two lookups must agree. Open a query-only handle, keep
    // the UTF-16 buffer alive and release the handle on every path.
    let window = unsafe {
        let window = GetForegroundWindow();
        if window.is_null() || GetWindowThreadProcessId(window, &mut pid) == 0 || pid == 0 {
            return Err(missing.into());
        }
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return Err(missing.into());
        }
        let ok = QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size) != 0
            && GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) != 0;
        CloseHandle(handle);
        let mut owner = 0;
        if !ok
            || window != GetForegroundWindow()
            || GetWindowThreadProcessId(window, &mut owner) == 0
            || owner != pid
        {
            return Err(missing.into());
        }
        window
    };
    let image = String::from_utf16(path.get(..size as usize).ok_or(missing)?)?;
    let stem = std::path::Path::new(&image)
        .file_stem()
        .and_then(|n| n.to_str())
        .ok_or(missing)?;
    let label = match stem.to_ascii_lowercase().as_str() {
        "chrome" => "Google Chrome",
        "msedge" => "Microsoft Edge",
        "code" => "Visual Studio Code",
        "taskmgr" => "Task Manager",
        "calculatorapp" => "Calculator",
        "explorer" => "File Explorer",
        _ => stem,
    };
    if label.len() > 110 || label.chars().any(char::is_control) || crate::harness::sensitive(label)
    {
        return Err(missing.into());
    }
    let born = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
    Ok(Running {
        label: label.to_owned(),
        pid: i32::try_from(pid)?,
        image,
        born,
        window: window as usize,
    })
}

fn close(expected: &Running, stop: &AtomicBool) -> Result<Outcome> {
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsWindow, PostMessageW, WM_CLOSE},
    };
    let actual = foreground()?;
    let hwnd = actual.window as HWND;
    // SAFETY: Only post the ordinary close request to the reviewed HWND,
    // with no pointers. Check disappearance independently of delivery.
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
        || unsafe {
            let mut pid = 0;
            IsWindow(hwnd) == 0
                || (GetWindowThreadProcessId(hwnd, &mut pid) != 0 && pid != actual.pid as u32)
        },
    )
}
