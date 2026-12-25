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
fn catalog_in_roots(roots: &[PathBuf], stop: &AtomicBool) -> Vec<(App, PathBuf)> {
    let mut apps = vec![];
    for root in roots {
        if !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        let mut scanned = 0usize;
        for item in entries.flatten() {
            if stop.load(Ordering::Acquire) {
                return vec![];
            }
            if scanned >= 4096 {
                break;
            }
            scanned += 1;
            let path = item.path();
            if let Some(app) = entry(&path) {
                apps.push((app, path));
                continue;
            }
            // Scan one nested vendor/category directory (e.g. Utilities, Adobe,
            // JetBrains, Chrome Apps) without following symlinks.
            let is_real_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
            let hidden = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_none_or(|n| n.starts_with('.'));
            if !is_real_dir || hidden {
                continue;
            }
            let Ok(children) = fs::read_dir(&path) else {
                continue;
            };
            for child in children.flatten() {
                if stop.load(Ordering::Acquire) {
                    return vec![];
                }
                if scanned >= 4096 {
                    break;
                }
                scanned += 1;
                let child_path = child.path();
                if let Some(app) = entry(&child_path) {
                    apps.push((app, child_path));
                }
            }
        }
    }
    apps
}

fn catalog(stop: &AtomicBool) -> Vec<(App, PathBuf)> {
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
    let mut apps = catalog_in_roots(&roots, stop);
    let finder = PathBuf::from("/System/Library/CoreServices/Finder.app");
    if let Some(app) = entry(&finder) {
        apps.push((app, finder));
    }
    apps
}

pub(super) fn run(request: Request, stop: &AtomicBool) -> Result<Outcome> {
    match request {
        Request::Foreground => {
            return autoreleasepool(|_| {
                let app = foreground()?;
                Ok(Outcome::Front(snapshot(&app)?))
            });
        }
        Request::PrepareClose { wanted, reference } => {
            return autoreleasepool(|_| prepare_close(wanted, reference, stop, false));
        }
        Request::CloseNamed { wanted, reference } => {
            return autoreleasepool(|_| prepare_close(wanted, reference, stop, true));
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

fn running_apps(stop: &AtomicBool) -> (Vec<Running>, Vec<Running>) {
    let mut regular = Vec::new();
    let mut accessory = Vec::new();
    // SAFETY: Public AppKit read-only query of running GUI applications.
    // No Accessibility, Automation, or Screen Recording permission required.
    unsafe {
        let workspace: Retained<AnyObject> = msg_send![class!(NSWorkspace), sharedWorkspace];
        let list: Retained<AnyObject> = msg_send![&*workspace, runningApplications];
        let count: usize = msg_send![&*list, count];
        for i in 0..count.min(4096) {
            if stop.load(Ordering::Acquire) {
                return (Vec::new(), Vec::new());
            }
            let app: Retained<AnyObject> = msg_send![&*list, objectAtIndex: i];
            let terminated: Bool = msg_send![&*app, isTerminated];
            if terminated.as_bool() {
                continue;
            }
            // 0 = NSApplicationActivationPolicyRegular
            // 1 = NSApplicationActivationPolicyAccessory
            // 2 = NSApplicationActivationPolicyProhibited (skip helpers/daemons)
            let policy: isize = msg_send![&*app, activationPolicy];
            if !matches!(policy, 0 | 1) {
                continue;
            }
            if let Ok(item) = snapshot(&app) {
                if policy == 0 {
                    regular.push(item);
                } else {
                    accessory.push(item);
                }
            }
        }
    }
    (regular, accessory)
}

fn lookup_running(pid: i32) -> Option<Retained<AnyObject>> {
    if pid <= 1 {
        return None;
    }
    // SAFETY: Public AppKit lookup for one PID; caller immediately takes a
    // fresh snapshot and compares full identity (pid, born, image, label).
    unsafe {
        let app: Option<Retained<AnyObject>> = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        app.filter(|a| {
            let ended: Bool = msg_send![&**a, isTerminated];
            !ended.as_bool()
        })
    }
}

fn process_exited(pid: i32) -> bool {
    if pid <= 1 {
        return true;
    }
    // SAFETY: Signal 0 performs a kernel existence/permission probe without
    // delivering any signal to the target process.
    let rc = unsafe { libc::kill(pid, 0) };
    rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn app_gone(expected: &Running, retained: &AnyObject) -> bool {
    if process_exited(expected.pid) {
        return true;
    }
    // SAFETY: Read-only check on the retained NSRunningApplication followed by
    // a fresh PID lookup inside an autoreleasepool so polling on a worker thread
    // without a CFRunLoop observes live termination and PID reuse immediately.
    let ended: Bool = unsafe { msg_send![retained, isTerminated] };
    if ended.as_bool() {
        return true;
    }
    autoreleasepool(|_| {
        lookup_running(expected.pid)
            .and_then(|fresh| snapshot(&fresh).ok())
            .as_ref()
            != Some(expected)
    })
}

fn close(expected: &Running, stop: &AtomicBool) -> Result<Outcome> {
    let Some(app) = lookup_running(expected.pid) else {
        return Err(format!("{} is already closed.", expected.label).into());
    };
    let actual = snapshot(&app)?;
    // SAFETY: this is one retained NSRunningApplication whose full identity
    // (pid, launch timestamp, bundle path, label) is revalidated inside
    // guarded_close before terminate is dispatched. Works from foreground
    // or background without requiring frontmost focus.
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
        || app_gone(expected, &app),
    )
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
    let front = foreground().ok().and_then(|a| snapshot(&a).ok());
    let (regular, accessory) = running_apps(stop);
    let selection = if reference.is_some() {
        let mut all = regular;
        all.extend(accessory);
        running::select_close_target(&wanted, reference.as_ref(), front.as_ref(), &all)
    } else {
        match running::select_close_target(&wanted, None, front.as_ref(), &regular) {
            running::CloseSelection::NotRunning => {
                running::select_close_target(&wanted, None, front.as_ref(), &accessory)
            }
            other => other,
        }
    };
    match selection {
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

#[test]
fn catalog_discovers_depth_two_vendor_apps_and_rejects_symlinks() -> Result<()> {
    let root = crate::store::fixture();
    let vendor = root.join("Vendor Suite");
    let nested = vendor.join("Studio App.app");
    let top = root.join("Top App.app");
    let hidden = root.join(".Hidden").join("Secret.app");
    let deep = vendor.join("Sub").join("TooDeep.app");
    fs::create_dir_all(&nested)?;
    fs::create_dir_all(&top)?;
    fs::create_dir_all(&hidden)?;
    fs::create_dir_all(&deep)?;
    std::os::unix::fs::symlink(&top, root.join("Linked.app"))?;
    let found = catalog_in_roots(std::slice::from_ref(&root), &AtomicBool::new(false));
    let labels: Vec<&str> = found.iter().map(|(a, _)| a.label.as_str()).collect();
    assert!(labels.contains(&"Top App"), "{labels:?}");
    assert!(labels.contains(&"Studio App"), "{labels:?}");
    assert!(!labels.contains(&"Secret"), "{labels:?}");
    assert!(!labels.contains(&"TooDeep"), "{labels:?}");
    assert!(!labels.contains(&"Linked"), "{labels:?}");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn process_exited_detects_terminated_child_without_runloop() -> Result<()> {
    assert!(process_exited(0));
    assert!(process_exited(-1));
    assert!(!process_exited(std::process::id() as i32));
    let mut child = std::process::Command::new("/usr/bin/true").spawn()?;
    let pid = child.id() as i32;
    let status = child.wait()?;
    assert!(status.success());
    assert!(process_exited(pid));
    Ok(())
}
