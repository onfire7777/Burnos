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
            let pid = if !call.hProcess.is_invalid() {
                let id = windows_sys::Win32::System::Threading::GetProcessId(call.hProcess.0);
                windows_sys::Win32::Foundation::CloseHandle(call.hProcess.0);
                i32::try_from(id).ok().filter(|n| *n > 0)
            } else {
                None
            };
            if !result {
                return Err("Windows couldn't open that app.".into());
            }
            Ok(pid)
        }
    })
}
