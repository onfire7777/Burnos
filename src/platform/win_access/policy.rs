//! Pure guards for the Windows worker. Also runnable with rustc --test on a Mac.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

const WAITING: u8 = 0;
const STARTED: u8 = 1;
const CANCELLED: u8 = 2;

/// A single action may cross this boundary once. Abandoning a slow read
/// prevents the worker from eventually delivering the action after timeout.
#[derive(Clone)]
pub(crate) struct Ticket {
    expires: Instant,
    state: Arc<AtomicU8>,
}

impl Ticket {
    pub(crate) fn new(budget: Duration) -> Self {
        Self {
            expires: Instant::now() + budget,
            state: Arc::new(AtomicU8::new(WAITING)),
        }
    }

    /// A fresh worker budget must never extend a local review or detach its stop handle.
    pub(crate) fn limited(&self, budget: Duration) -> Self {
        Self {
            expires: self.expires.min(Instant::now() + budget),
            state: self.state.clone(),
        }
    }

    pub(crate) fn same_gate(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    pub(crate) fn pending(&self) -> bool {
        Instant::now() < self.expires && self.state.load(Ordering::Acquire) == WAITING
    }

    pub(crate) fn start(&self) -> bool {
        self.pending()
            && self
                .state
                .compare_exchange(WAITING, STARTED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    /// Distinguish a refused request from an uncertain, non-repeatable effect.
    pub(crate) fn started(&self) -> bool {
        self.state.load(Ordering::Acquire) == STARTED
    }

    pub(crate) fn cancel(&self) -> bool {
        self.state
            .compare_exchange(WAITING, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

pub(crate) fn unique<T>(mut candidates: impl Iterator<Item = T>) -> Option<T> {
    let item = candidates.next()?;
    candidates.next().is_none().then_some(item)
}

pub(crate) fn adjacent(states: &[bool], forward: bool) -> Option<usize> {
    if states.len() < 2 {
        return None;
    }
    let selected = unique(
        states
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| v.then_some(i)),
    )?;
    Some(if forward {
        (selected + 1) % states.len()
    } else if selected == 0 {
        states.len() - 1
    } else {
        selected - 1
    })
}

pub(crate) fn text_units(text: &str) -> Option<Vec<u16>> {
    if text.is_empty() || text.len() > 16_384 || text.chars().any(char::is_control) {
        return None;
    }
    Some(text.encode_utf16().collect())
}

pub(crate) fn expected_caret((start, end): (u32, u32), units: usize) -> Option<u32> {
    if start > end {
        return None;
    }
    start.checked_add(u32::try_from(units).ok()?)
}

pub(crate) fn fits(selection: (u32, u32), units: usize, length: usize, limit: usize) -> bool {
    let (start, end) = selection;
    start <= end
        && end as usize <= length
        && (length - (end - start) as usize)
            .checked_add(units)
            .is_some_and(|new_length| new_length <= limit)
}

/// Windows keeps suspended apps and other desktops "visible" but cloaked. An
/// unreadable state is no evidence that a person can see the window.
pub(crate) fn uncloaked(status: i32, cloaked: u32) -> bool {
    status == 0 && cloaked == 0
}

/// Longest caption, in UTF-16 units, that the foreground check reads whole. The
/// window list must not accept more, or that window could never be inspected.
pub(crate) const CAPTION: usize = 512;

/// A caption for the window list. Read one unit past CAPTION to tell a caption
/// that fits from one that Windows cut short.
pub(crate) fn caption(units: &[u16]) -> Option<String> {
    let text = String::from_utf16(units).ok()?;
    (units.len() <= CAPTION).then(|| text.trim().into())
}

pub(crate) fn native_edit(class: &str) -> bool {
    matches!(
        class,
        "edit" | "richedit20w" | "richedit50w" | "richeditd2d" | "richeditd2dpt"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_prevents_late_action_and_double_dispatch() {
        let expired = Ticket::new(Duration::ZERO);
        assert!(!expired.start());
        let cancelled = Ticket::new(Duration::from_secs(5));
        assert!(cancelled.cancel());
        assert!(!cancelled.start());
        let sent = Ticket::new(Duration::from_secs(5));
        assert!(sent.start());
        assert!(!sent.start());
        assert!(!sent.cancel()); // Must report unknown outcome, not "nothing was sent".
    }

    #[test]
    fn worker_deadline_can_only_shorten_review_and_shares_its_stop_gate() {
        let review = Ticket::new(Duration::from_secs(30));
        let expired = review.limited(Duration::ZERO);
        assert!(!expired.start());
        assert!(!expired.limited(Duration::from_secs(5)).start());
        let worker = review.limited(Duration::from_secs(2));
        assert!(worker.same_gate(&review));
        assert!(review.cancel());
        assert!(!worker.start());
        let other = Ticket::new(Duration::from_secs(30));
        assert!(!worker.same_gate(&other));
        assert!(other.limited(Duration::from_secs(2)).start());
        assert!(other.started());
        assert!(!other.cancel());
    }

    #[test]
    fn agent_can_distinguish_cancellation_from_an_uncertain_effect() {
        let stopped = Ticket::new(Duration::from_secs(5));
        assert!(stopped.cancel());
        assert!(!stopped.started());
        let dispatched = Ticket::new(Duration::from_secs(5));
        assert!(!dispatched.started());
        assert!(dispatched.start());
        assert!(dispatched.started());
    }

    #[test]
    fn racing_cancellation_and_dispatch_are_mutually_exclusive() {
        for _ in 0..32 {
            let ticket = Ticket::new(Duration::from_secs(30));
            std::thread::scope(|s| {
                let sending = s.spawn(|| ticket.start());
                let cancelled = ticket.cancel();
                assert_ne!(sending.join().unwrap(), cancelled);
            });
        }
    }

    #[test]
    fn ambiguous_label_or_tab_set_has_no_target() {
        assert_eq!(unique([7, 8].into_iter()), None);
        assert_eq!(unique([7].into_iter()), Some(7));
        assert_eq!(unique(std::iter::empty::<u32>()), None);
        assert_eq!(adjacent(&[false, true, true], true), None);
        assert_eq!(adjacent(&[true], true), None);
        assert_eq!(adjacent(&[false, false], false), None);
        assert_eq!(adjacent(&[true, false, false], false), Some(2));
        assert_eq!(adjacent(&[false, false, true], true), Some(0));
    }

    #[test]
    fn selection_replacement_uses_utf16_and_checks_bounds() {
        let units = text_units("🎙é").unwrap();
        assert_eq!(expected_caret((9, 14), units.len()), Some(12));
        assert_eq!(expected_caret((8, 7), 1), None);
        assert_eq!(expected_caret((u32::MAX, u32::MAX), 1), None);
        for value in ["", "a\0b", "a\nb", "\t", "\u{7f}", "a\rb"] {
            assert!(text_units(value).is_none());
        }
        assert!(text_units(&"x".repeat(16_385)).is_none());
    }

    #[test]
    fn a_full_edit_is_never_partially_overwritten() {
        assert!(fits((2, 5), 3, 6, 6));
        assert!(!fits((2, 5), 4, 6, 6));
        assert!(!fits((5, 5), 1, 6, 6));
        assert!(!fits((2, 9), 1, 6, 6));
        assert!(!fits((5, 2), 2, 6, 8));
        assert!(!fits((0, 0), 1, usize::MAX, usize::MAX));
    }

    #[test]
    fn a_cloaked_or_unreadable_window_is_not_on_screen() {
        assert!(uncloaked(0, 0));
        assert!(!uncloaked(0, 1)); // Hidden by its app.
        assert!(!uncloaked(0, 2)); // Suspended, or on another desktop.
        assert!(!uncloaked(0x8007_0006_u32 as i32, 0));
    }

    #[test]
    fn a_listed_caption_is_one_the_foreground_check_reads_whole() {
        // GetWindowTextW copies at most one unit less than the buffer holds.
        let copied = |text: &str, buffer: usize| -> Vec<u16> {
            text.encode_utf16().take(buffer - 1).collect()
        };
        for length in [1, CAPTION - 1, CAPTION] {
            let text = "x".repeat(length);
            let checked = String::from_utf16_lossy(&copied(&text, CAPTION + 1));
            assert_eq!(caption(&copied(&text, CAPTION + 2)), Some(checked));
        }
        for length in [CAPTION + 1, CAPTION + 90] {
            assert_eq!(caption(&copied(&"x".repeat(length), CAPTION + 2)), None);
        }
        // Trailing spaces must not turn a cut caption into one that fits.
        let padded = format!("Orbit{}more", " ".repeat(CAPTION));
        assert_eq!(caption(&copied(&padded, CAPTION + 2)), None);
        assert_eq!(caption(&[0xd83c]), None); // Half of an emoji.
    }

    #[test]
    fn no_partial_class_names_or_generic_message_targets() {
        assert!(native_edit("edit"));
        assert!(native_edit("richeditd2dpt"));
        assert!(!native_edit("editpassword"));
        assert!(!native_edit("webview"));
        assert!(!native_edit("richedit20a"));
    }
}
