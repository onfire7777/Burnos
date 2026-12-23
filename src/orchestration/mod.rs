//! Typed, platform-independent contracts for voice-directed runs across browser and app contexts.
//!
//! Admit a [`WorkflowPlan`] once with [`WorkflowPlan::start`]. Charge the same
//! [`Budget`] before each transition and check its deadline on return. Capture
//! fresh evidence after input; a [`DispatchReceipt`] alone never verifies a step.
//! Use [`RecoveryPolicy::allows_retry`] before charging a retry. Recheck scope at
//! each safe point and immediately before an effect, including after a pause.
//!
//! These are local projections, not a second desktop backend, review authority,
//! task ledger or interpreter. Serialized handles are data, never capabilities.
//! Resolve them in the owner's registry and keep all contents outside the trace.
#![forbid(unsafe_code)]

mod bounds;
mod engine;
mod evidence;
mod plan;
mod ports;
mod verification;
pub use bounds::*;
pub use engine::*;
pub use evidence::*;
pub use plan::*;
pub use ports::*;
pub use verification::*;

#[cfg(test)]
mod tests;
