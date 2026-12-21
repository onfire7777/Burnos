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
