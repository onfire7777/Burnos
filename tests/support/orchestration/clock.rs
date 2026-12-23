#![forbid(unsafe_code)]

use crate::support::orchestration::world::{SimCore, TraceEntry};
use burnos::orchestration::{Clock, EventSource, InterruptionSignal};
use std::{cell::RefCell, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClockError {
    Overflow,
    Regression,
}

/// Deterministic, host-controlled monotonic clock coupled to the fixture scheduler.
#[derive(Clone)]
pub struct DeterministicClock {
    pub(crate) core: Rc<RefCell<SimCore>>,
}

impl DeterministicClock {
    pub fn standalone(start_ms: u64) -> Self {
        Self {
            core: Rc::new(RefCell::new(SimCore::new(start_ms))),
        }
    }

    pub fn advance_by(&self, delta_ms: u64) -> Result<u64, ClockError> {
        let target = {
            let core = self.core.borrow();
            core.now_ms
                .checked_add(delta_ms)
                .ok_or(ClockError::Overflow)?
        };
        self.advance_to(target)
    }

    pub fn advance_to(&self, target_ms: u64) -> Result<u64, ClockError> {
        let mut core = self.core.borrow_mut();
        if target_ms < core.now_ms {
            return Err(ClockError::Regression);
        }
        core.process_due_scheduled(target_ms);
        Ok(core.now_ms)
    }

    /// Jump directly to the timestamp of the next scheduled effect and apply
    /// all effects due at that timestamp.
    pub fn step_next_scheduled(&self) -> Option<u64> {
        let next_ms = self
            .core
            .borrow()
            .scheduled
            .keys()
            .next()
            .map(|(t, _)| *t)?;
        let mut core = self.core.borrow_mut();
        let target = core.now_ms.max(next_ms);
        core.process_due_scheduled(target);
        Some(core.now_ms)
    }

    pub fn pending_scheduled_count(&self) -> usize {
        self.core.borrow().scheduled.len()
    }
}

impl Clock for DeterministicClock {
    fn now_ms(&self) -> u64 {
        self.core.borrow().now_ms
    }
}

/// Priority-first deterministic signal source (`Stop` < `Cancel` < others, then `at_ms`, then `sequence`).
#[derive(Clone)]
pub struct DeterministicEventSource {
    pub(crate) core: Rc<RefCell<SimCore>>,
}

impl DeterministicEventSource {
    pub fn standalone() -> Self {
        Self {
            core: Rc::new(RefCell::new(SimCore::new(0))),
        }
    }

    /// Schedule an interruption signal. If `signal.sequence == 0`, a monotonic
    /// sequence number is assigned automatically.
    pub fn schedule_signal(&self, signal: InterruptionSignal) -> InterruptionSignal {
        self.core.borrow_mut().push_signal(signal)
    }

    pub fn pending_count(&self) -> usize {
        self.core.borrow().signals.len()
    }
}

impl EventSource for DeterministicEventSource {
    fn poll_signal(&mut self, now_ms: u64) -> Option<InterruptionSignal> {
        let mut core = self.core.borrow_mut();
        let mut best_idx: Option<usize> = None;
        let mut best_key: Option<(u8, u64, u64)> = None;
        for (idx, sig) in core.signals.iter().enumerate() {
            if sig.at_ms > now_ms {
                continue;
            }
            let key = sig.priority_key();
            if best_key.is_none_or(|cur| key < cur) {
                best_key = Some(key);
                best_idx = Some(idx);
            }
        }
        let idx = best_idx?;
        let signal = core.signals.remove(idx);
        core.trace.push(TraceEntry::SignalPolled {
            signal,
            at_ms: now_ms,
        });
        Some(signal)
    }
}
