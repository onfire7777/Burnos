//! Native Launch Services resolution. The async completion runs on a
//! concurrent queue. Only this short-lived worker waits for the result.
use super::*;
use block2::RcBlock;
use objc2::{
    class, msg_send,
    rc::{Retained, autoreleasepool},
    runtime::{AnyObject, Bool},
};
use objc2_foundation::{NSString, NSURL};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

fn entry(path: &Path) -> Option<App> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() || !path.extension()?.eq_ignore_ascii_case("app") {
        return None;
    }
    let label = path.file_stem()?.to_str()?;
    if label.starts_with('.') {
        return None;
    }
    Some(App {
        label: label.into(),
        key: format!("{}:{}:{}", meta.dev(), meta.ino(), path.to_str()?),
    })
}
fn catalog(stop: &AtomicBool) -> Vec<(App, PathBuf)> {
    let mut apps = vec![];
    let mut roots = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
    ];
    if let Some(home) = std::env::home_dir() {
        roots.push(home.join("Applications"));
    }
    for root in roots {
        for dir in [&root, &root.join("Utilities")] {
            if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for item in entries.take(4096).flatten() {
                if stop.load(Ordering::Acquire) {
                    return vec![];
                }
                let path = item.path();
                if let Some(app) = entry(&path) {
                    apps.push((app, path));
                }
            }
        }
    }
    let finder = PathBuf::from("/System/Library/CoreServices/Finder.app");
    if let Some(app) = entry(&finder) {
        apps.push((app, finder));
    }
    apps
}

pub(super) fn run(request: Request, stop: &AtomicBool) -> Result<Outcome> {
    if let Request::Visit(site) = request {
        return autoreleasepool(|_| {
            let url = NSURL::URLWithString(&NSString::from_str(site.url()))
                .ok_or("Invalid website address.")?;
            // SAFETY: The validated absolute HTTPS URL and the workspace
            // remain retained for the duration of synchronous dispatch.
            let accepted: Bool = unsafe {
                let workspace: Retained<AnyObject> =
                    msg_send![class!(NSWorkspace), sharedWorkspace];
                if stop.load(Ordering::Acquire) {
                    return Err("Cancelled.".into());
                }
                msg_send![&*workspace, openURL:&*url]
            };
            if !accepted.as_bool() {
                return Err("Check your default browser.".into());
            }
            Ok(Outcome::Opened(site.label().into(), None))
        });
    }
    let all = catalog(stop)
        .into_iter()
        .map(|(app, path)| (app.clone(), (app, path)))
        .collect();
    resolve(request, all, stop, |(chosen, path)| {
        if entry(&path).as_ref() != Some(&chosen) {
            return Err("That app changed. Ask again.".into());
        }
        let (tx, rx) = mpsc::sync_channel(1);
        autoreleasepool(|_| {
            let url = NSURL::fileURLWithPath_isDirectory(
                &NSString::from_str(path.to_str().unwrap()),
                true,
            );
            let completed = RcBlock::new(move |app: *mut AnyObject, error: *mut AnyObject| {
                let pid = if !app.is_null() && error.is_null() {
                    // SAFETY: NSWorkspace supplies an NSRunningApplication for
                    // the duration of the completion. Only its PID escapes.
                    let pid: i32 = unsafe { msg_send![app, processIdentifier] };
                    (pid > 0).then_some(pid)
                } else {
                    None
                };
                let _ = tx.try_send(pid);
            });
            // SAFETY: AppKit retains the URL and copies the completion block.
            // Both factory methods return native Objective-C objects. No
            // pointers escape the callback and it never touches the UI.
            unsafe {
                let workspace: Retained<AnyObject> =
                    msg_send![class!(NSWorkspace), sharedWorkspace];
                let config: Retained<AnyObject> =
                    msg_send![class!(NSWorkspaceOpenConfiguration), configuration];
                let _: () = msg_send![&*config,setActivates:Bool::YES];
                let _: () = msg_send![&*config,setAddsToRecentItems:Bool::NO];
                if !stop.load(Ordering::Acquire) {
                    let _: () = msg_send![&*workspace,openApplicationAtURL:&*url,configuration:&*config,completionHandler:&*completed];
                }
            }
        });
        match rx.recv_timeout(Duration::from_secs(12)) {
            Ok(Some(pid)) => Ok(Some(pid)),
            Ok(None) => Err("macOS couldn't open that app.".into()),
            Err(_) => Err("macOS hasn't confirmed opening the app. Check its window.".into()),
        }
    })
}
