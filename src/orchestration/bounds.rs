//! One run-wide budget. Tightening a deadline never extends a containing deadline.
use serde::{Deserialize, Serialize};

pub const MAX_STEPS: u16 = 64;
pub const MAX_POLLS: u16 = 5;
pub const INPUT_MS: u64 = 1_800;
pub const LAUNCH_MS: u64 = 4_500;

/// A proposal, not authority to run. Validate at admission, even after decoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionBounds {
    pub max_steps: u16,
    pub max_transitions: u16,
    pub max_retries_per_step: u16,
    pub max_total_retries: u16,
    pub max_recoveries: u16,
    pub max_polls: u16,
    pub workflow_ms: u64,
    pub step_ms: u64,
    pub input_ms: u64,
    pub launch_ms: u64,
}

impl Default for ExecutionBounds {
    fn default() -> Self {
        Self {
            max_steps: 16,
            max_transitions: 128,
            max_retries_per_step: 2,
            max_total_retries: 6,
            max_recoveries: 3,
            max_polls: MAX_POLLS,
            workflow_ms: 120_000,
            step_ms: 45_000,
            input_ms: INPUT_MS,
            launch_ms: LAUNCH_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundViolation {
    InvalidLimits,
    ClockOverflow,
    ClockRegression,
    WorkflowTimeout,
    StepTimeout,
    VerificationTimeout,
    Polls,
    Order,
    Steps,
    StepRetries,
    TotalRetries,
    Recoveries,
    Transitions,
}

/// The longer window is only for observing an independently requested app launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Window {
    Input,
    Launch,
}

/// Each charge costs one transition, including retries and recovery. A plain
/// `Transition` covers all other state changes, including pause and resume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Charge {
    /// Advance directly to a new logical step, never retry the current one.
    StartStep,
    /// Close a settled step before waiting between steps. The run clock continues.
    FinishStep,
    Transition,
    Retry,
    Recovery,
    Verify(Window),
    Poll,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub transitions: u16,
    pub steps: u16,
    pub step_retries: u16,
    pub total_retries: u16,
    pub recoveries: u16,
    pub polls: u16,
}

/// Serialize for diagnostics only. Never resume an execution by decoding counters.
#[derive(Debug, Serialize)]
pub struct Budget {
    limits: ExecutionBounds,
    last_ms: u64,
    workflow_deadline: u64,
    step_deadline: Option<u64>,
    verification_deadline: Option<u64>,
    usage: Usage,
    halted: Option<BoundViolation>,
}

impl Budget {
    pub fn new(limits: ExecutionBounds, now_ms: u64) -> Result<Self, BoundViolation> {
        if !(1..=MAX_STEPS).contains(&limits.max_steps)
            || !(1..=256).contains(&limits.max_transitions)
            || limits.max_retries_per_step > 5
            || limits.max_total_retries > 20
            || limits.max_recoveries > 10
            || !(1..=MAX_POLLS).contains(&limits.max_polls)
            || !(1..=300_000).contains(&limits.workflow_ms)
            || !(1..=60_000).contains(&limits.step_ms)
            || !(1..=INPUT_MS).contains(&limits.input_ms)
            || !(1..=LAUNCH_MS).contains(&limits.launch_ms)
        {
            return Err(BoundViolation::InvalidLimits);
        }
        Ok(Self {
            limits,
            last_ms: now_ms,
            step_deadline: None,
            verification_deadline: None,
            usage: Usage::default(),
            halted: None,
            workflow_deadline: now_ms
                .checked_add(limits.workflow_ms)
                .ok_or(BoundViolation::ClockOverflow)?,
        })
    }

    pub fn usage(&self) -> Usage {
        self.usage
    }

    /// Check before dispatch and again before accepting a reply. The deadline
    /// is exclusive. A failed check permanently closes this run.
    pub fn deadline(&mut self, now_ms: u64) -> Result<u64, BoundViolation> {
        if let Some(error) = self.halted {
            return Err(error);
        }
        if now_ms < self.last_ms {
            return self.stop(BoundViolation::ClockRegression);
        }
        self.last_ms = now_ms;
        if now_ms >= self.workflow_deadline {
            return self.stop(BoundViolation::WorkflowTimeout);
        }
        let mut end = self.workflow_deadline;
        if let Some(step) = self.step_deadline {
            if now_ms >= step {
                return self.stop(BoundViolation::StepTimeout);
            }
            end = end.min(step);
        }
        if let Some(verify) = self.verification_deadline {
            if now_ms >= verify {
                return self.stop(BoundViolation::VerificationTimeout);
            }
            end = end.min(verify);
        }
        Ok(end)
    }

    fn stop<T>(&mut self, error: BoundViolation) -> Result<T, BoundViolation> {
        self.halted = Some(error);
        Err(error)
    }

    /// Reserve capacity *before* the corresponding work. No partial increments.
    pub fn charge(&mut self, charge: Charge, now_ms: u64) -> Result<(), BoundViolation> {
        use BoundViolation as V;
        self.deadline(now_ms)?;
        let mut next = self.usage;
        let limits = self.limits;
        if next.transitions >= limits.max_transitions {
            return self.stop(V::Transitions);
        }
        next.transitions += 1;
        match charge {
            Charge::Transition => {}
            Charge::StartStep => {
                if next.steps >= limits.max_steps {
                    return self.stop(V::Steps);
                }
                next.steps += 1;
                next.step_retries = 0;
                next.polls = 0;
                // The checked outer deadline still applies near the end of the clock range.
                self.step_deadline = Some(now_ms.saturating_add(limits.step_ms));
                self.verification_deadline = None;
            }
            _ if self.step_deadline.is_none() => return self.stop(V::Order),
            Charge::FinishStep => {
                self.verification_deadline = None;
                self.step_deadline = None;
            }
            Charge::Verify(window) => {
                if self.verification_deadline.is_some() {
                    return self.stop(V::Order);
                }
                let duration = match window {
                    Window::Input => limits.input_ms,
                    Window::Launch => limits.launch_ms,
                };
                self.verification_deadline = Some(now_ms.saturating_add(duration));
            }
            Charge::Poll => {
                if self.verification_deadline.is_none() {
                    return self.stop(V::Order);
                }
                if next.polls >= limits.max_polls {
                    return self.stop(V::Polls);
                }
                next.polls += 1;
            }
            Charge::Retry => {
                if self.verification_deadline.is_some() {
                    return self.stop(V::Order);
                }
                if next.step_retries >= limits.max_retries_per_step {
                    return self.stop(V::StepRetries);
                }
                if next.total_retries >= limits.max_total_retries {
                    return self.stop(V::TotalRetries);
                }
                next.step_retries += 1;
                next.total_retries += 1;
            }
            Charge::Recovery => {
                if next.recoveries >= limits.max_recoveries {
                    return self.stop(V::Recoveries);
                }
                next.recoveries += 1;
            }
        }
        self.usage = next;
        Ok(())
    }
}
