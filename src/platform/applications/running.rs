//! A voice reference never authorizes a different process. The platform
//! revalidates the identity at dispatch and distinguishes delivery from exit.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    pub label: String,
    pub pid: i32,
    pub image: String,
    pub born: u64,
    #[cfg(windows)]
    pub window: usize,
}

impl Running {
    // Some Windows shell activations return only a process handle.
    // It suffices to constrain the existing read-only control probe, never
    // to identify a close target (can_close requires a creation time).
    #[cfg(any(windows, test))]
    pub(crate) fn inspection_only(pid: i32) -> Self {
        Self {
            pid,
            label: String::new(),
            image: String::new(),
            born: 0,
            #[cfg(windows)]
            window: 0,
        }
    }
    pub(super) fn is_request_for(&self, wanted: &str, prior: Option<&Self>) -> bool {
        self.matches(wanted) && prior.is_none_or(|p| p == self)
    }

    pub fn matches(&self, wanted: &str) -> bool {
        let key = name(wanted);
        let label = name(&self.label);
        key == label || alias(&key) == Some(label.as_str())
    }

    pub fn review(&self) -> String {
        if cfg!(windows) {
            format!(
                "Close the active {} window? Check for unsaved work.",
                self.label
            )
        } else {
            format!(
                "Quit {} and close its windows? Check for unsaved work.",
                self.label
            )
        }
    }

    pub(super) fn can_close(&self) -> Result<()> {
        if self.pid <= 1
            || self.pid as u32 == std::process::id()
            || self.image.is_empty()
            || self.born == 0
            || !safe(&self.label)
            || matches!(
                name(&self.label).as_str(),
                "finder"
                    | "dock"
                    | "loginwindow"
                    | "systemuiserver"
                    | "explorer"
                    | "fileexplorer"
                    | "windowserver"
                    | "shellexperiencehost"
            )
        {
            return Err("I can't safely close that application.".into());
        }
        Ok(())
    }
}

/// A launch callback may arrive before the foreground changes. Never
/// reactivate the app or follow whatever happens to be in front. Only a
/// fresh observation of the returned identity can settle a launch task.
pub(super) fn verify_launch(
    label: String,
    started: Option<Running>,
    stop: &AtomicBool,
    mut foreground: impl FnMut() -> Option<Running>,
    mut wait: impl FnMut(std::time::Duration),
) -> Result<Outcome> {
    let Some(expected) = started else {
        return Ok(Outcome::Unconfirmed(label, None));
    };
    let start = std::time::Instant::now();
    for delay in [0, 60, 200, 600, 1500] {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if delay > 0 {
            wait(std::time::Duration::from_millis(delay));
        }
        if stop.load(Ordering::Acquire)
            || start.elapsed() >= std::time::Duration::from_millis(2600)
        {
            break;
        }
        if let Some(front) = foreground()
            && front.pid == expected.pid
            && front.pid > 1
            && expected.born != 0
            && expected.born == front.born
            && (expected.image.is_empty() || expected.image == front.image)
            && front.matches(&label)
            && !stop.load(Ordering::Acquire)
        {
            return Ok(Outcome::Opened(label, Some(front)));
        }
    }
    Ok(Outcome::Unconfirmed(label, Some(expected.pid)))
}

pub(super) const CHANGED: &str = "The app changed. I didn't send a close request.";
pub(super) const UNCERTAIN: &str =
    "I asked the app to close, but couldn't confirm it. Check for a save prompt.";

pub(super) fn guarded_close(
    expected: &Running,
    actual: &Running,
    stop: &AtomicBool,
    send: impl FnOnce() -> Result<()>,
    mut gone: impl FnMut() -> bool,
) -> Result<Outcome> {
    expected.can_close()?;
    if expected != actual || stop.load(Ordering::Acquire) {
        return Err(CHANGED.into());
    }
    send()?;
    let started = std::time::Instant::now();
    loop {
        if gone() {
            return Ok(Outcome::Closed(expected.label.clone()));
        }
        if stop.load(Ordering::Acquire) || started.elapsed() >= std::time::Duration::from_secs(5) {
            return Err(UNCERTAIN.into());
        }
        std::thread::sleep(std::time::Duration::from_millis(35));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launch_acceptance_does_not_imply_the_intended_app_has_focus() -> Result<()> {
        let app = Running {
            label: "Calculator".into(),
            image: "calc".into(),
            pid: 321,
            born: 2,
            #[cfg(windows)]
            window: 55,
        };
        let other = Running {
            pid: 58,
            label: "Chat".into(),
            ..app.clone()
        };
        let replaced = Running {
            born: 3,
            ..app.clone()
        };
        let stop = AtomicBool::new(false);
        let mut reads = 0;
        let late = verify_launch(
            "Calculator".into(),
            Some(app.clone()),
            &stop,
            || {
                reads += 1;
                Some(if reads < 3 {
                    other.clone()
                } else {
                    app.clone()
                })
            },
            |_| {},
        )?;
        assert!(matches!(late,Outcome::Opened(_,Some(r)) if r==app) && reads == 3);
        let mut reads = 0;
        let wrong = verify_launch(
            "Calculator".into(),
            Some(app.clone()),
            &stop,
            || {
                reads += 1;
                Some(replaced.clone())
            },
            |_| {},
        )?;
        assert!(matches!(wrong, Outcome::Unconfirmed(_, Some(321))) && reads == 5);
        let pid_only = verify_launch(
            "Calculator".into(),
            Some(Running::inspection_only(app.pid)),
            &stop,
            || Some(app.clone()),
            |_| {},
        )?;
        assert!(matches!(pid_only, Outcome::Unconfirmed(_, _)));
        let unbound = verify_launch(
            "Calculator".into(),
            None,
            &stop,
            || panic!("no process"),
            |_| {},
        )?;
        assert!(matches!(unbound, Outcome::Unconfirmed(_, None)));
        let stale = verify_launch(
            "Calculator".into(),
            Some(app.clone()),
            &stop,
            || {
                stop.store(true, Ordering::Release);
                Some(app.clone())
            },
            |_| panic!("stop takes priority"),
        )?;
        assert!(matches!(stale, Outcome::Unconfirmed(_, Some(321))));
        Ok(())
    }

    #[test]
    fn a_reused_pid_or_a_cancelled_turn_cannot_close_another_app() {
        let original = Running {
            label: "Editor".into(),
            pid: 42424,
            image: "Editor".into(),
            born: 18,
            #[cfg(windows)]
            window: 8,
        };
        let changed = Running {
            born: 19,
            ..original.clone()
        };
        assert!(original.is_request_for("Editor", Some(&original)));
        assert!(!changed.is_request_for("Editor", Some(&original)));
        assert!(Running::inspection_only(original.pid).can_close().is_err());
        let stop = AtomicBool::new(false);
        assert!(
            guarded_close(
                &original,
                &changed,
                &stop,
                || panic!("stale delivery"),
                || true
            )
            .is_err()
        );
        stop.store(true, Ordering::Release);
        assert!(
            guarded_close(
                &original,
                &original,
                &stop,
                || panic!("cancelled delivery"),
                || true
            )
            .is_err()
        );
        stop.store(false, Ordering::Release);
        let r = guarded_close(
            &original,
            &original,
            &stop,
            || {
                stop.store(true, Ordering::Release);
                Ok(())
            },
            || false,
        );
        assert!(matches!(r,Err(e) if e.to_string()==UNCERTAIN));
    }
}
