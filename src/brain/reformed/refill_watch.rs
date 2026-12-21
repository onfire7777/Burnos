//! Rapid-refill guard: stop electing compactions that buy only a few tool turns of headroom.
//!
//! A compaction that lands barely under the threshold passes as effective,
//! yet ordinary tool output pushes the context back over within a turn or
//! two, and the session compacts again every few turns. This watch scores
//! each completed automatic compaction by the context size seen on the first
//! check after it and by how many checks it lasted. 3 consecutive marginal,
//! rapid refills trip it; automatic (elective) compaction then pauses with a
//! one-time warning. Whilst paused, a context past the midpoint between the
//! threshold and the hard limit still compacts, so a pause gives up at most
//! half the room between them. Manual compaction is not gated, and a refill
//! driven by one large new input (an attachment) is neutral: it neither
//! strikes nor resets the streak.
//!
//! The pause lifts when a compaction leaves real headroom, when a marginal
//! one lasts more than a few tool turns, and on [`RefillWatch::reset`] (the
//! CLI's `/reset` and `/compress`). The state is in memory on the agent, so
//! a rebuilt agent (the CLI rebuilds it on a model switch and on `/new`)
//! starts unarmed. The watch counts checks; it reads no clock.

use super::thousands;

/// Post-compaction headroom under this share of the threshold is marginal.
const MARGINAL_HEADROOM_FRACTION: f64 = 0.10;
/// Crossing the threshold again within this many tool turns, counting the
/// first check after the compaction, is a rapid refill.
const RAPID_REFILL_TURNS: u32 = 4;
/// Consecutive marginal rapid refills that pause elective compaction.
const RAPID_REFILL_STRIKES: u32 = 3;
/// One step this large (share of the threshold) is new input, not refill pressure.
const LARGE_INPUT_FRACTION: f64 = 0.25;

/// What the caller should do with a context that is over the threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefillGate {
    /// Compact now.
    Compact,
    /// Skip this elective compaction; carries the warning the first time per pause.
    Paused(Option<String>),
}

/// Per-session rapid-refill bookkeeping, measured in context characters.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RefillWatch {
    strikes: u32,
    tripped: bool,
    warned: bool,
    verify: bool,
    armed: bool,
    marginal: bool,
    large_step: bool,
    calls: u32,
    last_reading: usize,
    floor: usize,
    calls_at_trip: u32,
}

impl RefillWatch {
    /// Forget every strike and any pause.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether elective compaction is paused.
    #[cfg(test)]
    pub(crate) fn tripped(&self) -> bool {
        self.tripped
    }

    /// Consecutive marginal rapid refills counted so far.
    #[cfg(test)]
    pub(crate) fn strikes(&self) -> u32 {
        self.strikes
    }

    /// An automatic compaction completed; the next check is its verdict.
    pub fn note_compacted(&mut self) {
        self.verify = true;
    }

    /// A check found `chars` in use, at or under the threshold.
    pub fn note_reading(&mut self, chars: usize, threshold: usize) {
        if self.verify {
            self.verify = false;
            self.note_cleared(chars, threshold);
        } else if self.armed {
            if is_large_step(self.last_reading, chars, threshold) {
                self.large_step = true;
            }
            self.calls += 1;
            self.last_reading = chars;
        }
    }

    /// First check after a completed compaction, at or under the threshold.
    fn note_cleared(&mut self, chars: usize, threshold: usize) {
        self.armed = true;
        self.calls = 1;
        self.last_reading = chars;
        self.large_step = false;
        // A zero threshold is never marginal: 0 headroom is not under 0.
        self.marginal = (threshold.saturating_sub(chars) as f64)
            < threshold as f64 * MARGINAL_HEADROOM_FRACTION;
        if self.marginal {
            self.floor = chars;
        } else {
            // A compaction with real headroom proves summaries help again.
            self.lift();
        }
    }

    /// A compaction that failed to clear the threshold ends the streak (unless already tripped).
    fn note_not_cleared(&mut self) {
        self.armed = false;
        if !self.tripped {
            self.strikes = 0;
        }
    }

    /// A threshold crossing at `chars`; scores the compaction it would replace (once).
    fn note_over_threshold(&mut self, chars: usize, threshold: usize) {
        if !self.armed {
            return;
        }
        self.armed = false;
        if self.large_step || is_large_step(self.last_reading, chars, threshold) {
            return;
        }
        if !(self.marginal && self.calls <= RAPID_REFILL_TURNS) {
            // A roomy or slow refill: that compaction was worth it.
            self.lift();
            return;
        }
        self.strikes += 1;
        if self.strikes >= RAPID_REFILL_STRIKES && !self.tripped {
            self.tripped = true;
            self.calls_at_trip = self.calls;
        }
    }

    /// End the streak and any pause; the next pause warns again.
    fn lift(&mut self) {
        self.strikes = 0;
        self.tripped = false;
        self.warned = false;
    }

    /// Decide a context of `chars` over `threshold`. Whilst paused, a
    /// context past the midpoint between `threshold` and the hard `limit`
    /// still compacts, so one over `limit` always does.
    pub fn gate(&mut self, chars: usize, threshold: usize, limit: usize) -> RefillGate {
        if self.verify {
            self.verify = false;
            self.note_not_cleared();
        }
        self.note_over_threshold(chars, threshold);
        if !self.tripped || chars > threshold + limit.saturating_sub(threshold) / 2 {
            return RefillGate::Compact;
        }
        RefillGate::Paused(self.take_warning(threshold))
    }

    /// The warning, once per pause.
    fn take_warning(&mut self, threshold: usize) -> Option<String> {
        if self.warned {
            return None;
        }
        self.warned = true;
        Some(self.warning(threshold))
    }

    /// The warning: the action first, under the 200 characters a status line
    /// shows, with counts only, never conversation content.
    fn warning(&self, threshold: usize) -> String {
        format!(
            "Pausing automatic summaries: the last {} each left ~{} of {} chars in use and \
             refilled within {} tool turn(s). Run /compress <topic> or /new.",
            RAPID_REFILL_STRIKES,
            thousands(self.floor),
            thousands(threshold),
            self.calls_at_trip,
        )
    }
}

fn is_large_step(from: usize, to: usize, threshold: usize) -> bool {
    threshold > 0 && to.saturating_sub(from) as f64 >= threshold as f64 * LARGE_INPUT_FRACTION
}

#[cfg(test)]
mod tests;
