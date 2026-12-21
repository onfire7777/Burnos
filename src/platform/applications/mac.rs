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
        // Newer macOS releases expose Safari here through a symlink in
        // /Applications. Scan Apple's sealed directory directly. Do not
        // start trusting arbitrary .app symlinks in writable directories.
        PathBuf::from("/System/Cryptexes/App/System/Applications"),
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
    match request {
        Request::Foreground | Request::PrepareClose { .. } => {
            return autoreleasepool(|_| inspect(request, stop));
        }
        Request::Close(ref target) => return autoreleasepool(|_| close(target, stop)),
        _ => {}
    }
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
                let observed = if !app.is_null() && error.is_null() {
                    // SAFETY: the returned NSRunningApplication is borrowed only
                    // for this callback. Only copied identifiers leave the block.
                    Some(unsafe { snapshot(&*app) }.ok())
                } else {
                    None
                };
                let _ = tx.try_send(observed);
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
            Ok(Some(observed)) => Ok(observed),
            Ok(None) => Err("macOS couldn't open that app.".into()),
            Err(_) => Err("macOS hasn't confirmed opening the app. Check its window.".into()),
        }
    })
}

fn snapshot(app: &AnyObject) -> Result<Running> {
    // SAFETY: the caller holds a live NSRunningApplication. The optional
    // strings, URL and date are retained while their values are copied.
    unsafe {
        let pid: i32 = msg_send![app, processIdentifier];
        let label: Option<Retained<NSString>> = msg_send![app, localizedName];
        let url: Option<Retained<NSURL>> = msg_send![app, bundleURL];
        let date: Option<Retained<AnyObject>> = msg_send![app, launchDate];
        let image = url
            .and_then(|url| url.path())
            .map_or_else(String::new, |s| s.to_string());
        let label = label
            .map(|s| s.to_string())
            .or_else(|| Path::new(&image).file_stem()?.to_str().map(String::from))
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 110
                    && !name.chars().any(char::is_control)
                    && !crate::harness::sensitive(name)
            })
            .ok_or("I couldn't read the application name.")?;
        let born = date.map_or(0, |d| {
            let stamp: f64 = msg_send![&*d, timeIntervalSince1970];
            (stamp * 1_000_000.) as u64
        });
        Ok(Running {
            label,
            pid,
            image,
            born,
        })
    }
}

fn foreground() -> Result<Retained<AnyObject>> {
    // SAFETY: No AX traversal, screen contents or permission prompts.
    let front: Option<Retained<AnyObject>> = unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        msg_send![&*workspace, frontmostApplication]
    };
    front.ok_or("macOS couldn't identify the frontmost application.".into())
}

fn close(expected: &Running, stop: &AtomicBool) -> Result<Outcome> {
    let app = foreground()?;
    let actual = snapshot(&app)?;
    // SAFETY: this is one retained NSRunningApplication, not a PID lookup.
    // An accepted quit can be refused or delayed (for instance by Save As).
    // AppKit's main run loop stays live while this worker checks for exit.
    running::guarded_close(
        expected,
        &actual,
        stop,
        || {
            let sent: Bool = unsafe { msg_send![&*app, terminate] };
            if !sent.as_bool() {
                return Err("macOS didn't accept the quit request.".into());
            }
            Ok(())
        },
        || {
            let ended: Bool = unsafe { msg_send![&*app, isTerminated] };
            ended.as_bool()
        },
    )
}

fn inspect(request: Request, stop: &AtomicBool) -> Result<Outcome> {
    let app = foreground()?;
    let front = snapshot(&app)?;
    if let Request::PrepareClose { wanted, reference } = request {
        if !front.is_request_for(&wanted, reference.as_ref()) {
            return Err(format!(
                "{} is in front. Bring the app you want to close to the front first.",
                front.label
            )
            .into());
        }
        front.can_close()?;
        // These two system utilities have no user documents. Never exempt
        // an app by its spoken name or by what a process calls itself.
        if matches!(
            front.image.as_str(),
            "/System/Applications/Utilities/Activity Monitor.app"
                | "/System/Applications/Calculator.app"
        ) {
            return close(&front, stop);
        }
        return Ok(Outcome::ReviewClose(front));
    }
    Ok(Outcome::Front(front))
}

#[test]
fn safari_is_discoverable_when_shipped_in_an_apple_cryptex() {
    let system = Path::new("/System/Cryptexes/App/System/Applications/Safari.app");
    if !system.is_dir() {
        return;
    }
    let list = catalog(&AtomicBool::new(false));
    assert!(
        list.iter()
            .any(|(app, path)| app.label == "Safari" && path == system)
    );
}
