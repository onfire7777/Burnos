//! Opt-in smoke test. Uses generated speech and a fresh profile. On macOS
//! pass "foreground" for read-only queries, "calculator" for the full cycle,
//! or "safari" to launch Safari and leave it open. Never use the microphone.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
#[path = "../tests/common/mod.rs"]
mod common;

#[cfg(target_os = "macos")]
fn main() -> burnos::Result<()> {
    use burnos::{
        harness::{Card, Harness, Reply, View},
        platform,
        tools::normal,
    };
    use objc2::{
        class, msg_send,
        rc::{Retained, autoreleasepool},
        runtime::AnyObject,
    };
    use objc2_foundation::NSString;
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };
    fn running(identifier: &str) -> bool {
        // SAFETY: read only the count for the requested bundle ID.
        autoreleasepool(|_| unsafe {
            let apps: Retained<AnyObject> = msg_send![class!(NSRunningApplication),runningApplicationsWithBundleIdentifier:&*NSString::from_str(identifier)];
            let n: usize = msg_send![&*apps, count];
            n != 0
        })
    }
    // SAFETY: called before worker threads are started.
    unsafe { burnos::brain::initialize_cpu() };
    let mode = std::env::args().nth(1).unwrap_or_default();
    let kind = match mode.as_str() {
        "foreground" => None,
        "calculator" => Some(("Calculator", "com.apple.calculator")),
        "safari" => Some(("Safari", "com.apple.Safari")),
        "activity" => Some(("Activity Monitor", "com.apple.ActivityMonitor")),
        _ => return Err("Choose foreground, calculator, activity or safari.".into()),
    };
    let mut app = platform::Window::open(None)?;
    let dir = common::ProfileDir::fresh("native-app-voice")?;
    let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let mut h = Harness::open(
        &dir.0,
        root.join("qwen3.gguf"),
        None,
        platform::desktop(false),
    )?;
    let mut turn = |h: &mut Harness, line: &str| -> Reply {
        let start = Instant::now();
        let mut r = h.hear(line);
        while h.busy() {
            let _ = app.poll(Duration::from_millis(2));
            if let Some(reply) = h.poll() {
                r = reply;
            }
            assert!(start.elapsed() < Duration::from_secs(20));
        }
        eprintln!("{line} → {} ({:.2?})", r.text, start.elapsed());
        assert!(h.profile().jobs.is_empty() && !h.has_pending());
        r
    };
    let mut voice = common::spoken(|_, line| Reply::silent(Card::Voice, line))?;
    let mut hear = |h: &mut Harness, phrase: &str| -> burnos::Result<String> {
        let line = voice(h, phrase)?.text;
        assert_eq!(
            normal(phrase),
            normal(&line),
            "Withheld uncertain transcript"
        );
        Ok(line)
    };
    let prompt = hear(&mut h, "Show apps.")?;
    let apps = turn(&mut h, &prompt);
    assert!(!matches!(apps.view, View::Apps(_)) && apps.card == Card::Desktop);
    if let Some((name, id)) = kind {
        let open = hear(&mut h, &format!("Open {name} for me."))?;
        let front = hear(&mut h, "What app is frontmost?")?;
        let close = match mode.as_str() {
            "activity" => Some(hear(&mut h, "Close Activity Monitor.")?),
            "calculator" => Some(hear(&mut h, "Close it.")?),
            _ => None,
        };
        if running(id) {
            return Err("Test target is already running. Leaving it alone.".into());
        }
        let r = turn(&mut h, &open);
        assert!(r.card == Card::Desktop && r.text.contains(name), "{r:?}");
        let r = turn(&mut h, &front);
        assert!(
            r.card == Card::Desktop && r.text.contains(name) && running(id),
            "{r:?}"
        );
        if let Some(close) = close {
            let r = turn(&mut h, &close);
            assert!(
                r.card == Card::Desktop && r.text.contains(name) && !running(id),
                "{r:?}"
            );
        }
    } else {
        for query in ["What app is open?", "What app is frontmost?"] {
            let query = hear(&mut h, query)?;
            let r = turn(&mut h, &query);
            assert_eq!(r.card, Card::Desktop, "{r:?}");
        }
    }
    Ok(())
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The AppKit smoke test requires macOS.");
}
