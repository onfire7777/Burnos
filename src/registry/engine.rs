//! Bounded Rust tool and skill routing/dispatch engine (`t_8f195e57`).
//!
//! Implements [`ToolSkillRouter`] on top of the authoritative [`Registry`] and
//! single-invocation lifecycle contracts (`src/registry/{descriptor,lifecycle,router,schema,scope,store}.rs`).
//!
//! Guarantees:
//! - Deterministic canonical-ID and alias resolution with version/content-hash pinning.
//! - Closed-object input schema validation prior to handler dispatch.
//! - Bounded scope, consent, single-use replay protection, and live revocation
//!   verification both before and during execution, returning explicit
//!   [`TerminalOutcome::ScopeDenied`] on violation.
//! - Structured, monotonically sequenced, bounded progress emission.
//! - Cooperative cancellation (pre-dispatch, mid-flight via token or targeted
//!   invocation ID, and parent-reason preservation) transitioning cleanly into
//!   [`TerminalOutcome::Cancelled`].
//! - Bounded execution limits (concurrency, steps, timeout, progress events,
//!   UTF-8-safe output byte budget, and panic isolation) with normalized
//!   canonical terminal outcomes across every path.
//!
//! Strictly excludes durable job continuity (disk persistence/resumption) and
//! OS/messaging/MCP platform adapters.

use super::descriptor::{Descriptor, EntryId};
use super::lifecycle::{
    CancellationReason, CancellationToken, ExecutionErrorCode, InvocationResult, ProgressPhase,
    ProgressSink, ProgressUpdate, SideEffectState, TerminalOutcome, VerificationStatus,
};
use super::router::{
    ExecutionContext, HandlerOutcome, InvocationRequest, PreflightOutcome, ResolveOutcome,
    RouterLimits, ToolHandler, ToolSkillRouter,
};
use super::scope::{
    ApprovalPolicy, ConsentGrant, RiskLevel, ScopeContext, ScopeDecision, ScopeDenial,
    ScopeDenialReason,
};
use super::store::{Registry, RegistryError, ToolsetDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Hard upper ceiling on simultaneous active invocations.
pub const HARD_MAX_CONCURRENT_INVOCATIONS: usize = 64;
/// Hard upper ceiling on invocation timeout budgets (10 minutes).
pub const HARD_MAX_TIMEOUT_MS: u64 = 600_000;
/// Hard upper ceiling on serialized output byte budgets (1 MiB).
pub const HARD_MAX_OUTPUT_BYTES: usize = 1_048_576;
/// Minimum serialized output byte budget.
pub const MIN_OUTPUT_BYTES: usize = 64;
/// Hard upper ceiling on invocation step counts.
pub const HARD_MAX_STEPS: u32 = 1_024;
/// Hard upper ceiling on progress events emitted per invocation.
pub const HARD_MAX_PROGRESS_EVENTS: usize = 2_048;
/// Hard upper ceiling on tracked consumed single-use consent grant IDs.
pub const HARD_MAX_CONSUMED_GRANTS: usize = 4_096;
/// Hard upper ceiling per live revocation category (grants, entries, toolsets, actors).
pub const HARD_MAX_REVOCATIONS: usize = 4_096;
/// Maximum byte length for normalized terminal summaries.
pub const MAX_RESULT_SUMMARY_LEN: usize = 512;
/// Maximum byte length for normalized error or outcome-unknown messages.
pub const MAX_ERROR_MESSAGE_LEN: usize = 1_024;
/// Maximum number of evidence entries retained on `VerificationStatus::Verified` or `OutcomeUnknown`.
pub const MAX_EVIDENCE_ITEMS: usize = 32;
/// Maximum byte length for a single evidence string.
pub const MAX_EVIDENCE_ITEM_LEN: usize = 256;

/// Clamps caller-supplied [`RouterLimits`] within non-zero minimums and hard upper ceilings.
pub const fn clamp_router_limits(limits: RouterLimits) -> RouterLimits {
    let max_concurrent_invocations = if limits.max_concurrent_invocations == 0 {
        1
    } else if limits.max_concurrent_invocations > HARD_MAX_CONCURRENT_INVOCATIONS {
        HARD_MAX_CONCURRENT_INVOCATIONS
    } else {
        limits.max_concurrent_invocations
    };
    let default_timeout_ms = if limits.default_timeout_ms == 0 {
        1
    } else if limits.default_timeout_ms > HARD_MAX_TIMEOUT_MS {
        HARD_MAX_TIMEOUT_MS
    } else {
        limits.default_timeout_ms
    };
    let default_max_output_bytes = if limits.default_max_output_bytes < MIN_OUTPUT_BYTES {
        MIN_OUTPUT_BYTES
    } else if limits.default_max_output_bytes > HARD_MAX_OUTPUT_BYTES {
        HARD_MAX_OUTPUT_BYTES
    } else {
        limits.default_max_output_bytes
    };
    let default_max_steps = if limits.default_max_steps == 0 {
        1
    } else if limits.default_max_steps > HARD_MAX_STEPS {
        HARD_MAX_STEPS
    } else {
        limits.default_max_steps
    };
    let max_progress_events = if limits.max_progress_events == 0 {
        1
    } else if limits.max_progress_events > HARD_MAX_PROGRESS_EVENTS {
        HARD_MAX_PROGRESS_EVENTS
    } else {
        limits.max_progress_events
    };
    RouterLimits {
        max_concurrent_invocations,
        default_timeout_ms,
        default_max_output_bytes,
        default_max_steps,
        max_progress_events,
    }
}

/// Clock abstraction for deterministic offline testing and wall/monotonic timing.
pub trait RouterClock: Send + Sync {
    /// Current wall-clock time in milliseconds since the Unix epoch.
    fn now_epoch_ms(&self) -> u64;
    /// Monotonic elapsed milliseconds from an arbitrary fixed origin.
    fn monotonic_ms(&self) -> u64;
}

/// Production clock backed by `std::time::SystemTime` and `std::time::Instant`.
#[derive(Debug)]
pub struct SystemRouterClock {
    origin: Instant,
}

impl Default for SystemRouterClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemRouterClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl RouterClock for SystemRouterClock {
    fn now_epoch_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0)
    }

    fn monotonic_ms(&self) -> u64 {
        self.origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }
}

/// Deterministic manual clock for offline unit tests (consent expiry, timeouts, elapsed timing).
#[derive(Debug)]
pub struct ManualRouterClock {
    epoch_ms: AtomicU64,
    monotonic_ms: AtomicU64,
}

impl ManualRouterClock {
    pub fn new(initial_epoch_ms: u64) -> Self {
        Self {
            epoch_ms: AtomicU64::new(initial_epoch_ms),
            monotonic_ms: AtomicU64::new(0),
        }
    }

    /// Advances both wall-clock epoch and monotonic time by `delta_ms`.
    pub fn advance_ms(&self, delta_ms: u64) {
        self.epoch_ms.fetch_add(delta_ms, Ordering::AcqRel);
        self.monotonic_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }

    /// Advances only monotonic time by `delta_ms`.
    pub fn advance_monotonic_ms(&self, delta_ms: u64) {
        self.monotonic_ms.fetch_add(delta_ms, Ordering::AcqRel);
    }

    /// Sets the wall-clock epoch time explicitly.
    pub fn set_epoch_ms(&self, epoch_ms: u64) {
        self.epoch_ms.store(epoch_ms, Ordering::Release);
    }
}

impl RouterClock for ManualRouterClock {
    fn now_epoch_ms(&self) -> u64 {
        self.epoch_ms.load(Ordering::Acquire)
    }

    fn monotonic_ms(&self) -> u64 {
        self.monotonic_ms.load(Ordering::Acquire)
    }
}

/// Closure-backed [`ToolHandler`] for concise Rust tool/skill bindings and tests.
pub struct FnToolHandler<F>(pub F);

impl<F> FnToolHandler<F>
where
    F: for<'a, 'b> Fn(Value, &'a ExecutionContext<'b>) -> HandlerOutcome + Send + Sync + 'static,
{
    /// Constructs a [`FnToolHandler`] with higher-ranked lifetime inference for closures.
    pub fn new(f: F) -> Self {
        Self(f)
    }

    /// Wraps a closure directly into an `Arc<dyn ToolHandler>`.
    pub fn arc(f: F) -> Arc<dyn ToolHandler> {
        Arc::new(Self(f))
    }
}

impl<F> ToolHandler for FnToolHandler<F>
where
    F: for<'a, 'b> Fn(Value, &'a ExecutionContext<'b>) -> HandlerOutcome + Send + Sync,
{
    fn execute(&self, input: Value, ctx: &ExecutionContext<'_>) -> HandlerOutcome {
        (self.0)(input, ctx)
    }
}

/// Errors returned during [`BoundedRouter`] construction, binding, or live revocation management.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RouterError {
    Registry(RegistryError),
    UnknownEntry { target: String },
    HandlerAlreadyBound { id: String },
    RevocationCapacityExceeded { category: String, max: usize },
}

impl From<RegistryError> for RouterError {
    fn from(value: RegistryError) -> Self {
        Self::Registry(value)
    }
}

impl fmt::Display for RouterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registry(err) => err.fmt(f),
            Self::UnknownEntry { target } => {
                write!(f, "cannot bind or revoke unknown registry entry `{target}`")
            }
            Self::HandlerAlreadyBound { id } => {
                write!(f, "handler is already bound for registry entry `{id}`")
            }
            Self::RevocationCapacityExceeded { category, max } => {
                write!(
                    f,
                    "live revocation capacity exceeded for `{category}` (max {max})"
                )
            }
        }
    }
}

impl std::error::Error for RouterError {}

#[derive(Default)]
struct LiveRevocations {
    grants: BTreeSet<String>,
    entries: BTreeSet<EntryId>,
    toolsets: BTreeSet<String>,
    actors: BTreeSet<String>,
}

#[derive(Default)]
struct ConsumedGrants {
    /// `grant_id -> expires_at_epoch_ms`
    entries: BTreeMap<String, u64>,
    order: VecDeque<String>,
}

impl ConsumedGrants {
    fn prune_expired(&mut self, now_epoch_ms: u64) {
        self.entries.retain(|_, exp| *exp > now_epoch_ms);
        self.order.retain(|id| self.entries.contains_key(id));
    }

    fn is_consumed(&self, grant_id: &str) -> bool {
        self.entries.contains_key(grant_id)
    }

    /// Marks `grant_id` as consumed. Returns `false` if already consumed.
    fn consume(&mut self, grant_id: String, expires_at_epoch_ms: u64, now_epoch_ms: u64) -> bool {
        self.prune_expired(now_epoch_ms);
        if self.entries.contains_key(&grant_id) {
            return false;
        }
        while self.entries.len() >= HARD_MAX_CONSUMED_GRANTS {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.order.push_back(grant_id.clone());
        self.entries.insert(grant_id, expires_at_epoch_ms);
        true
    }
}

#[derive(Clone, Debug)]
enum LimitBreach {
    MaxStepsExceeded { reported: u32, max_steps: u32 },
    TimedOut { elapsed_ms: u64, timeout_ms: u64 },
}

struct ActiveInvocationState {
    entry_id: EntryId,
    actor_id: String,
    matched_grant_id: Option<String>,
    effective_toolsets: BTreeSet<String>,
    exec_cancel: CancellationToken,
    mid_flight_denial: Mutex<Option<ScopeDenial>>,
    limit_breach: Mutex<Option<LimitBreach>>,
}

impl ActiveInvocationState {
    fn record_scope_denial(&self, denial: ScopeDenial) {
        let mut guard = self
            .mid_flight_denial
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(denial);
        }
        drop(guard);
        self.exec_cancel.cancel(CancellationReason::ScopeRevoked);
    }

    fn take_scope_denial(&self) -> Option<ScopeDenial> {
        self.mid_flight_denial
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_limit_breach(&self, breach: LimitBreach) {
        let cancel_reason = match &breach {
            LimitBreach::MaxStepsExceeded { .. } => {
                CancellationReason::Custom("execution step limit exceeded".to_owned())
            }
            LimitBreach::TimedOut { .. } => CancellationReason::Timeout,
        };
        let mut guard = self.limit_breach.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(breach);
        }
        drop(guard);
        self.exec_cancel.cancel(cancel_reason);
    }

    fn take_limit_breach(&self) -> Option<LimitBreach> {
        self.limit_breach
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Default)]
struct ActiveInvocations {
    slots: BTreeMap<String, Arc<ActiveInvocationState>>,
}

struct ActiveSlotGuard<'a> {
    router: &'a BoundedRouter,
    invocation_id: String,
    state: Arc<ActiveInvocationState>,
}

impl Drop for ActiveSlotGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.router.active.lock().unwrap_or_else(|e| e.into_inner());
        active.slots.remove(&self.invocation_id);
    }
}

enum ScopeCheckOutcome {
    Allowed {
        matched_grant: Option<ConsentGrant>,
    },
    Denied(ScopeDenial),
}

struct ManagedProgressState {
    next_sequence: u64,
    emitted: u64,
    cancelling_emitted: bool,
}

struct ManagedProgressSink<'a> {
    router: &'a BoundedRouter,
    downstream: &'a dyn ProgressSink,
    invocation_id: &'a str,
    descriptor: &'a Descriptor,
    scope: &'a ScopeContext,
    effective_toolsets: &'a BTreeSet<String>,
    matched_grant: Option<&'a ConsentGrant>,
    active_state: &'a ActiveInvocationState,
    start_mono_ms: u64,
    effective_timeout_ms: u64,
    effective_max_steps: u32,
    max_events: usize,
    state: Mutex<ManagedProgressState>,
}

impl<'a> ManagedProgressSink<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        router: &'a BoundedRouter,
        downstream: &'a dyn ProgressSink,
        invocation_id: &'a str,
        descriptor: &'a Descriptor,
        scope: &'a ScopeContext,
        effective_toolsets: &'a BTreeSet<String>,
        matched_grant: Option<&'a ConsentGrant>,
        active_state: &'a ActiveInvocationState,
        start_mono_ms: u64,
        effective_timeout_ms: u64,
        effective_max_steps: u32,
        max_events: usize,
    ) -> Self {
        Self {
            router,
            downstream,
            invocation_id,
            descriptor,
            scope,
            effective_toolsets,
            matched_grant,
            active_state,
            start_mono_ms,
            effective_timeout_ms,
            effective_max_steps,
            max_events,
            state: Mutex::new(ManagedProgressState {
                next_sequence: 1,
                emitted: 0,
                cancelling_emitted: false,
            }),
        }
    }

    fn emit_router_phase(&self, phase: ProgressPhase, message: impl Into<String>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if phase == ProgressPhase::Cancelling {
            if state.cancelling_emitted {
                return;
            }
            state.cancelling_emitted = true;
        }
        if state.emitted as usize >= self.max_events {
            return;
        }
        let seq = state.next_sequence;
        state.next_sequence += 1;
        state.emitted += 1;
        let update = ProgressUpdate::new(
            self.invocation_id,
            self.descriptor.id.clone(),
            seq,
            phase,
            message,
            self.router.clock.now_epoch_ms(),
        );
        self.downstream.emit(update);
    }

    fn emitted_count(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).emitted
    }

    fn elapsed_ms(&self) -> u64 {
        self.router
            .clock
            .monotonic_ms()
            .saturating_sub(self.start_mono_ms)
    }

    fn enforce_mid_execution_guards(&self, completed_steps: Option<u32>) -> bool {
        let elapsed = self.elapsed_ms();
        if let Some(denial) = self.router.reverify_scope_during_execution(
            self.descriptor,
            self.scope,
            self.effective_toolsets,
            self.matched_grant,
            elapsed,
        ) {
            self.active_state.record_scope_denial(denial);
            self.emit_router_phase(
                ProgressPhase::Cancelling,
                "Scope or consent violated during execution; stopping.",
            );
            return false;
        }
        if let Some(steps) = completed_steps
            && steps > self.effective_max_steps
        {
            self.active_state
                .record_limit_breach(LimitBreach::MaxStepsExceeded {
                    reported: steps,
                    max_steps: self.effective_max_steps,
                });
            self.emit_router_phase(
                ProgressPhase::Cancelling,
                format!(
                    "Step limit exceeded ({steps} > {}); stopping.",
                    self.effective_max_steps
                ),
            );
            return false;
        }
        if elapsed >= self.effective_timeout_ms {
            self.active_state.record_limit_breach(LimitBreach::TimedOut {
                elapsed_ms: elapsed,
                timeout_ms: self.effective_timeout_ms,
            });
            self.emit_router_phase(
                ProgressPhase::Cancelling,
                format!("Execution timed out after {elapsed}ms; stopping."),
            );
            return false;
        }
        true
    }
}

impl ProgressSink for ManagedProgressSink<'_> {
    fn emit(&self, mut update: ProgressUpdate) {
        if !self.enforce_mid_execution_guards(update.completed_steps) {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.active_state.exec_cancel.is_cancelled() && update.phase != ProgressPhase::Cancelling
        {
            return;
        }
        if update.phase == ProgressPhase::Cancelling {
            if state.cancelling_emitted {
                return;
            }
            state.cancelling_emitted = true;
        }
        if state.emitted as usize >= self.max_events {
            return;
        }
        let seq = state.next_sequence;
        state.next_sequence += 1;
        state.emitted += 1;
        update.sequence = seq;
        update.invocation_id = self.invocation_id.to_owned();
        update.entry_id = self.descriptor.id.clone();
        if update.timestamp_ms == 0 {
            update.timestamp_ms = self.router.clock.now_epoch_ms();
        }
        self.downstream.emit(update);
    }
}

/// Concrete bounded tool and skill routing/dispatch engine implementing [`ToolSkillRouter`].
pub struct BoundedRouter {
    registry: Registry,
    limits: RouterLimits,
    handlers: BTreeMap<EntryId, Arc<dyn ToolHandler>>,
    clock: Arc<dyn RouterClock>,
    revocations: Mutex<LiveRevocations>,
    consumed_grants: Mutex<ConsumedGrants>,
    active: Mutex<ActiveInvocations>,
}

impl BoundedRouter {
    /// Creates a new router with default clamped [`RouterLimits`] and [`SystemRouterClock`].
    pub fn new(registry: Registry) -> Self {
        Self::with_limits(registry, RouterLimits::default())
    }

    /// Creates a new router with caller-supplied limits clamped to hard ceilings.
    pub fn with_limits(registry: Registry, limits: RouterLimits) -> Self {
        Self {
            registry,
            limits: clamp_router_limits(limits),
            handlers: BTreeMap::new(),
            clock: Arc::new(SystemRouterClock::new()),
            revocations: Mutex::new(LiveRevocations::default()),
            consumed_grants: Mutex::new(ConsumedGrants::default()),
            active: Mutex::new(ActiveInvocations::default()),
        }
    }

    /// Installs a custom [`RouterClock`] (e.g. [`ManualRouterClock`] for deterministic tests).
    pub fn with_clock(mut self, clock: Arc<dyn RouterClock>) -> Self {
        self.clock = clock;
        self
    }

    /// Returns a reference to the router's clock.
    pub fn clock(&self) -> &dyn RouterClock {
        self.clock.as_ref()
    }

    /// Binds a [`ToolHandler`] to an already-registered entry (by canonical ID or alias).
    pub fn bind_handler(
        &mut self,
        id_or_alias: &str,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<&mut Self, RouterError> {
        let desc = self
            .registry
            .resolve(id_or_alias)
            .ok_or_else(|| RouterError::UnknownEntry {
                target: id_or_alias.to_owned(),
            })?;
        let id = desc.id.clone();
        if self.handlers.contains_key(&id) {
            return Err(RouterError::HandlerAlreadyBound { id: id.to_string() });
        }
        self.handlers.insert(id, handler);
        Ok(self)
    }

    /// Replaces or binds a [`ToolHandler`] for an already-registered entry.
    pub fn replace_handler(
        &mut self,
        id_or_alias: &str,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<Option<Arc<dyn ToolHandler>>, RouterError> {
        let desc = self
            .registry
            .resolve(id_or_alias)
            .ok_or_else(|| RouterError::UnknownEntry {
                target: id_or_alias.to_owned(),
            })?;
        Ok(self.handlers.insert(desc.id.clone(), handler))
    }

    /// Registers a descriptor in the underlying [`Registry`] and binds its handler atomically.
    pub fn register_with_handler(
        &mut self,
        descriptor: Descriptor,
        handler: Arc<dyn ToolHandler>,
    ) -> Result<&mut Self, RouterError> {
        let id = descriptor.id.clone();
        self.registry.register(descriptor)?;
        self.handlers.insert(id, handler);
        Ok(self)
    }

    /// Registers a named Hermes toolset in the underlying [`Registry`].
    pub fn register_toolset(
        &mut self,
        toolset: ToolsetDefinition,
    ) -> Result<&mut Self, RouterError> {
        self.registry.register_toolset(toolset)?;
        Ok(self)
    }

    /// Returns whether a handler is bound for `id_or_alias`.
    pub fn has_handler(&self, id_or_alias: &str) -> bool {
        self.registry
            .resolve(id_or_alias)
            .is_some_and(|d| self.handlers.contains_key(&d.id))
    }

    /// Returns the number of currently executing invocations.
    pub fn active_invocation_count(&self) -> usize {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .len()
    }

    /// Returns currently active invocation IDs in deterministic sorted order.
    pub fn active_invocation_ids(&self) -> Vec<String> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .keys()
            .cloned()
            .collect()
    }

    /// Cooperatively cancels a single active invocation by ID.
    pub fn cancel_invocation(&self, invocation_id: &str, reason: CancellationReason) -> bool {
        let target = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .get(invocation_id)
            .cloned();
        match target {
            Some(state) => state.exec_cancel.cancel(reason),
            None => false,
        }
    }

    /// Cooperatively cancels every currently active invocation.
    pub fn cancel_all(&self, reason: CancellationReason) -> usize {
        let targets: Vec<Arc<ActiveInvocationState>> = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .values()
            .cloned()
            .collect();
        let mut count = 0;
        for state in targets {
            if state.exec_cancel.cancel(reason.clone()) {
                count += 1;
            }
        }
        count
    }

    /// Dynamically revokes a consent grant ID and immediately interrupts any active
    /// invocations relying on it with an explicit `ScopeDenied` outcome.
    pub fn revoke_grant(&self, grant_id: impl Into<String>) -> Result<usize, RouterError> {
        let grant_id = grant_id.into();
        {
            let mut rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            if !rev.grants.contains(&grant_id) && rev.grants.len() >= HARD_MAX_REVOCATIONS {
                return Err(RouterError::RevocationCapacityExceeded {
                    category: "grants".to_owned(),
                    max: HARD_MAX_REVOCATIONS,
                });
            }
            rev.grants.insert(grant_id.clone());
        }
        let targets = self.snapshot_active();
        let mut interrupted = 0;
        for state in targets {
            if state.matched_grant_id.as_deref() == Some(grant_id.as_str()) {
                state.record_scope_denial(ScopeDenial::new(
                    state.entry_id.as_str(),
                    ScopeDenialReason::ExplicitlyDenied,
                    format!("Consent grant `{grant_id}` was revoked during execution."),
                ));
                interrupted += 1;
            }
        }
        Ok(interrupted)
    }

    /// Dynamically revokes a registered tool/skill entry and immediately interrupts
    /// any active invocations of that entry with an explicit `ScopeDenied` outcome.
    pub fn revoke_entry(&self, id_or_alias: &str) -> Result<usize, RouterError> {
        let desc = self
            .registry
            .resolve(id_or_alias)
            .ok_or_else(|| RouterError::UnknownEntry {
                target: id_or_alias.to_owned(),
            })?;
        let entry_id = desc.id.clone();
        {
            let mut rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            if !rev.entries.contains(&entry_id) && rev.entries.len() >= HARD_MAX_REVOCATIONS {
                return Err(RouterError::RevocationCapacityExceeded {
                    category: "entries".to_owned(),
                    max: HARD_MAX_REVOCATIONS,
                });
            }
            rev.entries.insert(entry_id.clone());
        }
        let targets = self.snapshot_active();
        let mut interrupted = 0;
        for state in targets {
            if state.entry_id == entry_id {
                state.record_scope_denial(ScopeDenial::new(
                    entry_id.as_str(),
                    ScopeDenialReason::ExplicitlyDenied,
                    "This entry was revoked during execution.",
                ));
                interrupted += 1;
            }
        }
        Ok(interrupted)
    }

    /// Dynamically disables a toolset and immediately interrupts active invocations
    /// belonging to that toolset with an explicit `ScopeDenied` outcome.
    pub fn revoke_toolset(&self, toolset: impl Into<String>) -> Result<usize, RouterError> {
        let toolset = toolset.into();
        {
            let mut rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            if !rev.toolsets.contains(&toolset) && rev.toolsets.len() >= HARD_MAX_REVOCATIONS {
                return Err(RouterError::RevocationCapacityExceeded {
                    category: "toolsets".to_owned(),
                    max: HARD_MAX_REVOCATIONS,
                });
            }
            rev.toolsets.insert(toolset.clone());
        }
        let targets = self.snapshot_active();
        let mut interrupted = 0;
        for state in targets {
            if state.effective_toolsets.contains(&toolset) {
                state.record_scope_denial(ScopeDenial::new(
                    state.entry_id.as_str(),
                    ScopeDenialReason::ToolsetDisabled {
                        toolset: toolset.clone(),
                    },
                    format!("Toolset `{toolset}` was revoked during execution."),
                ));
                interrupted += 1;
            }
        }
        Ok(interrupted)
    }

    /// Dynamically revokes an actor ID and immediately interrupts active invocations
    /// running for that actor with an explicit `ScopeDenied` outcome.
    pub fn revoke_actor(&self, actor_id: impl Into<String>) -> Result<usize, RouterError> {
        let actor_id = actor_id.into();
        {
            let mut rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            if !rev.actors.contains(&actor_id) && rev.actors.len() >= HARD_MAX_REVOCATIONS {
                return Err(RouterError::RevocationCapacityExceeded {
                    category: "actors".to_owned(),
                    max: HARD_MAX_REVOCATIONS,
                });
            }
            rev.actors.insert(actor_id.clone());
        }
        let targets = self.snapshot_active();
        let mut interrupted = 0;
        for state in targets {
            if state.actor_id == actor_id {
                state.record_scope_denial(ScopeDenial::new(
                    state.entry_id.as_str(),
                    ScopeDenialReason::ExplicitlyDenied,
                    format!("Actor `{actor_id}` scope was revoked during execution."),
                ));
                interrupted += 1;
            }
        }
        Ok(interrupted)
    }

    /// Clears all dynamic revocations registered on this router.
    pub fn clear_revocations(&self) {
        let mut rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
        rev.grants.clear();
        rev.entries.clear();
        rev.toolsets.clear();
        rev.actors.clear();
    }

    fn snapshot_active(&self) -> Vec<Arc<ActiveInvocationState>> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .values()
            .cloned()
            .collect()
    }

    fn check_live_revocations_common(
        &self,
        descriptor: &Descriptor,
        scope: &ScopeContext,
        effective_toolsets: &BTreeSet<String>,
    ) -> Option<ScopeDenial> {
        let rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
        if rev.actors.contains(&scope.actor_id) {
            return Some(ScopeDenial::new(
                descriptor.id.as_str(),
                ScopeDenialReason::ExplicitlyDenied,
                format!("Actor `{}` is revoked in the active router.", scope.actor_id),
            ));
        }
        if rev.entries.contains(&descriptor.id) {
            return Some(ScopeDenial::new(
                descriptor.id.as_str(),
                ScopeDenialReason::ExplicitlyDenied,
                "This entry is revoked in the active router.",
            ));
        }
        if let Some(disabled) = effective_toolsets
            .iter()
            .find(|ts| rev.toolsets.contains(*ts))
        {
            return Some(ScopeDenial::new(
                descriptor.id.as_str(),
                ScopeDenialReason::ToolsetDisabled {
                    toolset: disabled.clone(),
                },
                format!("Toolset `{disabled}` is revoked in the active router."),
            ));
        }
        None
    }

    fn evaluate_scope_for_invocation(
        &self,
        descriptor: &Descriptor,
        scope: &ScopeContext,
        effective_toolsets: &BTreeSet<String>,
        now_epoch_ms: u64,
    ) -> ScopeCheckOutcome {
        if let Some(denial) =
            self.check_live_revocations_common(descriptor, scope, effective_toolsets)
        {
            return ScopeCheckOutcome::Denied(denial);
        }

        // Never allow per-request `scope.now_epoch_ms` to rewind time behind
        // the router's authoritative clock (which could revive pruned/expired grants).
        let effective_now = scope
            .now_epoch_ms
            .map_or(now_epoch_ms, |pinned| pinned.max(now_epoch_ms));
        let id = descriptor.id.as_str();

        // Filter out revoked or already-consumed single-use grants without mutating
        // `consumed_grants` (keeps `preflight` strictly read-only and prevents
        // caller-supplied timestamps from evicting consumed single-use grants).
        let (filtered_scope, revoked_grant_id, consumed_grant_id) = {
            let rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            let consumed = self
                .consumed_grants
                .lock()
                .unwrap_or_else(|e| e.into_inner());

            let mut revoked_hit: Option<String> = None;
            let mut consumed_hit: Option<String> = None;
            let mut cloned = scope.clone();
            cloned.now_epoch_ms = Some(effective_now);
            cloned.consent_grants.retain(|grant| {
                if grant.target_id != id {
                    return true;
                }
                if rev.grants.contains(&grant.grant_id) {
                    if revoked_hit.is_none() {
                        revoked_hit = Some(grant.grant_id.clone());
                    }
                    return false;
                }
                if grant.single_use && consumed.is_consumed(&grant.grant_id) {
                    if consumed_hit.is_none() {
                        consumed_hit = Some(grant.grant_id.clone());
                    }
                    return false;
                }
                true
            });
            (cloned, revoked_hit, consumed_hit)
        };

        match filtered_scope.evaluate_invocation(descriptor, effective_toolsets, effective_now) {
            ScopeDecision::Allowed {
                matched_grant_id, ..
            } => {
                let matched_grant = matched_grant_id.and_then(|gid| {
                    filtered_scope
                        .consent_grants
                        .iter()
                        .find(|g| g.target_id == id && g.grant_id == gid)
                        .cloned()
                });
                ScopeCheckOutcome::Allowed { matched_grant }
            }
            ScopeDecision::Denied(denial) => {
                if matches!(denial.reason, ScopeDenialReason::ApprovalRequired { .. }) {
                    if let Some(gid) = revoked_grant_id {
                        return ScopeCheckOutcome::Denied(ScopeDenial::new(
                            id,
                            ScopeDenialReason::ExplicitlyDenied,
                            format!("Consent grant `{gid}` has been revoked."),
                        ));
                    }
                    if let Some(gid) = consumed_grant_id {
                        return ScopeCheckOutcome::Denied(ScopeDenial::new(
                            id,
                            ScopeDenialReason::ConsentExpired {
                                grant_id: gid.clone(),
                            },
                            format!(
                                "Single-use consent grant `{gid}` has already been consumed; fresh approval is required."
                            ),
                        ));
                    }
                }
                ScopeCheckOutcome::Denied(denial)
            }
        }
    }

    fn reverify_scope_during_execution(
        &self,
        descriptor: &Descriptor,
        scope: &ScopeContext,
        effective_toolsets: &BTreeSet<String>,
        matched_grant: Option<&ConsentGrant>,
        elapsed_ms: u64,
    ) -> Option<ScopeDenial> {
        if let Some(denial) =
            self.check_live_revocations_common(descriptor, scope, effective_toolsets)
        {
            return Some(denial);
        }
        let grant = matched_grant?;
        {
            let rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            if rev.grants.contains(&grant.grant_id) {
                return Some(ScopeDenial::new(
                    descriptor.id.as_str(),
                    ScopeDenialReason::ExplicitlyDenied,
                    format!("Consent grant `{}` was revoked during execution.", grant.grant_id),
                ));
            }
        }
        let router_now = self.clock.now_epoch_ms();
        let current_now = scope
            .now_epoch_ms
            .map(|pinned| pinned.saturating_add(elapsed_ms).max(router_now))
            .unwrap_or(router_now);
        if grant.is_expired(current_now) {
            return Some(ScopeDenial::new(
                descriptor.id.as_str(),
                ScopeDenialReason::ConsentExpired {
                    grant_id: grant.grant_id.clone(),
                },
                format!(
                    "Consent grant `{}` expired during execution.",
                    grant.grant_id
                ),
            ));
        }
        None
    }

    fn compute_effective_limits(
        &self,
        descriptor: &Descriptor,
        request: &InvocationRequest,
    ) -> (u64, usize, u32) {
        let base_timeout = descriptor
            .execution_hints
            .default_timeout_ms
            .unwrap_or(self.limits.default_timeout_ms)
            .min(self.limits.default_timeout_ms)
            .max(1);
        let timeout_ms = request
            .timeout_ms
            .map(|t| t.min(base_timeout).max(1))
            .unwrap_or(base_timeout);

        let base_output = descriptor
            .execution_hints
            .max_output_bytes
            .unwrap_or(self.limits.default_max_output_bytes)
            .min(self.limits.default_max_output_bytes)
            .max(MIN_OUTPUT_BYTES);
        let max_output_bytes = request
            .max_output_bytes
            .map(|b| b.min(base_output).max(MIN_OUTPUT_BYTES))
            .unwrap_or(base_output);

        let max_steps = descriptor
            .execution_hints
            .max_steps
            .unwrap_or(self.limits.default_max_steps)
            .min(self.limits.default_max_steps)
            .max(1);

        (timeout_ms, max_output_bytes, max_steps)
    }

    #[allow(clippy::too_many_arguments)]
    fn make_result(
        &self,
        invocation_id: String,
        descriptor: Option<&Descriptor>,
        requested_target: String,
        outcome: TerminalOutcome,
        progress_emitted: u64,
        start_mono_ms: u64,
        output_truncated: bool,
    ) -> InvocationResult {
        InvocationResult {
            invocation_id,
            entry_id: descriptor.map(|d| d.id.clone()),
            requested_target,
            entry_version: descriptor.map(|d| d.version.clone()),
            entry_kind: descriptor.map(|d| d.kind),
            outcome,
            progress_emitted,
            elapsed_ms: self.clock.monotonic_ms().saturating_sub(start_mono_ms),
            output_truncated,
        }
    }
}

impl ToolSkillRouter for BoundedRouter {
    fn registry(&self) -> &Registry {
        &self.registry
    }

    fn limits(&self) -> &RouterLimits {
        &self.limits
    }

    fn discover(&self, scope: &ScopeContext, query: &super::store::ListQuery) -> super::router::ScopedCatalog {
        let mut effective_scope = scope.clone();
        {
            let rev = self.revocations.lock().unwrap_or_else(|e| e.into_inner());
            if rev.actors.contains(&scope.actor_id) {
                return super::router::ScopedCatalog {
                    entries: Vec::new(),
                    total_matched: 0,
                    truncated: false,
                };
            }
            for id in &rev.entries {
                effective_scope.denied_ids.insert(id.to_string());
            }
            for ts in &rev.toolsets {
                effective_scope.disabled_toolsets.insert(ts.clone());
            }
        }
        let listing = self.registry.list_for_scope(&effective_scope, query);
        super::router::ScopedCatalog {
            entries: listing
                .entries
                .into_iter()
                .map(|item| super::router::ScopedCatalogMatch {
                    descriptor: item.descriptor.clone(),
                    approval_required: item.approval_required,
                    match_score: item.match_score,
                })
                .collect(),
            total_matched: listing.total_matched,
            truncated: listing.truncated,
        }
    }

    fn resolve(&self, target: &str, scope: &ScopeContext) -> ResolveOutcome {
        let Some(desc) = self.registry.resolve(target) else {
            return ResolveOutcome::NotFound {
                requested: target.to_owned(),
            };
        };
        let effective_toolsets = self.registry.effective_toolsets_for(desc);
        if let Some(denial) =
            self.check_live_revocations_common(desc, scope, &effective_toolsets)
        {
            return ResolveOutcome::ScopeDenied {
                descriptor: desc.clone(),
                denial,
            };
        }
        match scope.evaluate_discovery(desc, &effective_toolsets) {
            ScopeDecision::Allowed {
                approval_required_for_execution,
                ..
            } => ResolveOutcome::Resolved {
                descriptor: desc.clone(),
                approval_required: approval_required_for_execution,
            },
            ScopeDecision::Denied(denial) => ResolveOutcome::ScopeDenied {
                descriptor: desc.clone(),
                denial,
            },
        }
    }

    fn preflight(&self, request: &InvocationRequest) -> PreflightOutcome {
        let Some(desc) = self.registry.resolve(&request.target) else {
            return PreflightOutcome::NotFound {
                requested: request.target.clone(),
            };
        };

        if let Some(expected) = &request.expected_version
            && expected != &desc.version
        {
            return PreflightOutcome::VersionMismatch {
                descriptor: desc.clone(),
                expected: expected.clone(),
                actual: desc.version.clone(),
            };
        }

        if let Some(expected_hash) = &request.expected_content_hash {
            let actual_hash = desc.skill.as_ref().and_then(|s| s.content_hash.clone());
            if actual_hash.as_deref() != Some(expected_hash.as_str()) {
                return PreflightOutcome::ContentDrift {
                    descriptor: desc.clone(),
                    expected_hash: expected_hash.clone(),
                    actual_hash,
                };
            }
        }

        let effective_toolsets = self.registry.effective_toolsets_for(desc);
        // Check hard scope / live-revocation boundaries before exposing schema details.
        if let Some(denial) =
            self.check_live_revocations_common(desc, &request.scope, &effective_toolsets)
        {
            return PreflightOutcome::ScopeDenied {
                descriptor: desc.clone(),
                denial,
            };
        }
        if let ScopeDecision::Denied(denial) =
            request.scope.evaluate_discovery(desc, &effective_toolsets)
        {
            return PreflightOutcome::ScopeDenied {
                descriptor: desc.clone(),
                denial,
            };
        }

        // Validate input schema before requesting host consent so callers
        // (such as voice-first flows) collect missing/invalid parameters
        // before asking for approval on the concrete payload.
        if let Err(errors) = desc.validate_input(&request.input) {
            return PreflightOutcome::NeedsInput {
                descriptor: desc.clone(),
                missing_required: desc.input_schema.missing_required_fields(&request.input),
                validation_errors: errors,
            };
        }

        let now = self.clock.now_epoch_ms();
        let matched_grant_id = match self.evaluate_scope_for_invocation(
            desc,
            &request.scope,
            &effective_toolsets,
            now,
        ) {
            ScopeCheckOutcome::Allowed { matched_grant } => matched_grant.map(|g| g.grant_id),
            ScopeCheckOutcome::Denied(denial) => {
                return if matches!(
                    denial.reason,
                    ScopeDenialReason::ApprovalRequired { .. }
                        | ScopeDenialReason::ElevatedConfirmationRequired
                ) {
                    PreflightOutcome::NeedsApproval {
                        descriptor: desc.clone(),
                        denial,
                    }
                } else {
                    PreflightOutcome::ScopeDenied {
                        descriptor: desc.clone(),
                        denial,
                    }
                };
            }
        };

        PreflightOutcome::Ready {
            descriptor: desc.clone(),
            matched_grant_id,
        }
    }

    fn invoke(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
        progress: &dyn ProgressSink,
    ) -> InvocationResult {
        let start_mono = self.clock.monotonic_ms();

        if request.invocation_id.trim().is_empty() {
            return self.make_result(
                request.invocation_id,
                None,
                request.target,
                TerminalOutcome::Error {
                    code: ExecutionErrorCode::Internal,
                    message: "invocation_id must not be empty".to_owned(),
                    retryable: false,
                    details: None,
                },
                0,
                start_mono,
                false,
            );
        }

        let resolved = self.registry.resolve(&request.target);

        // Pre-dispatch cancellation check: stop immediately before performing work.
        if let Err(reason) = cancel.check() {
            return self.make_result(
                request.invocation_id,
                resolved,
                request.target,
                TerminalOutcome::Cancelled {
                    reason,
                    partial_output: None,
                    side_effect_state: SideEffectState::None,
                },
                0,
                start_mono,
                false,
            );
        }

        let Some(desc) = resolved else {
            return self.make_result(
                request.invocation_id,
                None,
                request.target.clone(),
                TerminalOutcome::NotFound {
                    requested_id: request.target,
                },
                0,
                start_mono,
                false,
            );
        };

        // Version and content-hash pin verification.
        if let Some(expected) = &request.expected_version
            && expected != &desc.version
        {
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::Error {
                    code: ExecutionErrorCode::VersionMismatch,
                    message: format!(
                        "Entry `{}` version mismatch: expected {expected}, found {}.",
                        desc.id, desc.version
                    ),
                    retryable: false,
                    details: Some(json!({
                        "expected": expected.to_string(),
                        "actual": desc.version.to_string(),
                    })),
                },
                0,
                start_mono,
                false,
            );
        }

        if let Some(expected_hash) = &request.expected_content_hash {
            let actual_hash = desc.skill.as_ref().and_then(|s| s.content_hash.as_deref());
            if actual_hash != Some(expected_hash.as_str()) {
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code: ExecutionErrorCode::ContentDrift,
                        message: format!(
                            "Entry `{}` content hash drifted from expected digest.",
                            desc.id
                        ),
                        retryable: false,
                        details: Some(json!({
                            "expected_hash": expected_hash,
                            "actual_hash": actual_hash,
                        })),
                    },
                    0,
                    start_mono,
                    false,
                );
            }
        }

        let effective_toolsets = self.registry.effective_toolsets_for(desc);
        let (effective_timeout_ms, effective_max_output_bytes, effective_max_steps) =
            self.compute_effective_limits(desc, &request);

        let exec_cancel = cancel.child();

        // Pre-execution authorization check (before exposing input schema issues).
        let now = self.clock.now_epoch_ms();
        let matched_grant = match self.evaluate_scope_for_invocation(
            desc,
            &request.scope,
            &effective_toolsets,
            now,
        ) {
            ScopeCheckOutcome::Allowed { matched_grant } => matched_grant,
            ScopeCheckOutcome::Denied(denial) => {
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::ScopeDenied { denial },
                    0,
                    start_mono,
                    false,
                );
            }
        };

        // Re-check cancellation before input validation.
        if let Err(reason) = cancel.check() {
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::Cancelled {
                    reason,
                    partial_output: None,
                    side_effect_state: SideEffectState::None,
                },
                0,
                start_mono,
                false,
            );
        }

        // Input schema validation prior to handler dispatch or single-use grant consumption.
        if let Err(errors) = desc.validate_input(&request.input) {
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::InvalidInput {
                    missing_required: desc.input_schema.missing_required_fields(&request.input),
                    errors,
                },
                0,
                start_mono,
                false,
            );
        }

        // Resolve bound handler.
        let Some(handler) = self.handlers.get(&desc.id).cloned() else {
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::Error {
                    code: ExecutionErrorCode::Unavailable,
                    message: format!("No handler bound for `{}`.", desc.id),
                    retryable: false,
                    details: None,
                },
                0,
                start_mono,
                false,
            );
        };

        // Acquire bounded concurrency slot and register active invocation for targeted cancellation/revocation.
        let active_state = Arc::new(ActiveInvocationState {
            entry_id: desc.id.clone(),
            actor_id: request.scope.actor_id.clone(),
            matched_grant_id: matched_grant.as_ref().map(|g| g.grant_id.clone()),
            effective_toolsets: effective_toolsets.clone(),
            exec_cancel: exec_cancel.clone(),
            mid_flight_denial: Mutex::new(None),
            limit_breach: Mutex::new(None),
        });

        let slot_guard = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if active.slots.contains_key(&request.invocation_id) {
                return self.make_result(
                    request.invocation_id.clone(),
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code: ExecutionErrorCode::LimitExceeded,
                        message: format!(
                            "Invocation ID `{}` is already active.",
                            request.invocation_id
                        ),
                        retryable: false,
                        details: None,
                    },
                    0,
                    start_mono,
                    false,
                );
            }
            if active.slots.len() >= self.limits.max_concurrent_invocations {
                let current_active = active.slots.len();
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code: ExecutionErrorCode::LimitExceeded,
                        message: format!(
                            "Maximum concurrent invocations ({}) reached.",
                            self.limits.max_concurrent_invocations
                        ),
                        retryable: true,
                        details: Some(json!({
                            "active": current_active,
                            "max_concurrent_invocations": self.limits.max_concurrent_invocations,
                        })),
                    },
                    0,
                    start_mono,
                    false,
                );
            }
            active
                .slots
                .insert(request.invocation_id.clone(), Arc::clone(&active_state));
            ActiveSlotGuard {
                router: self,
                invocation_id: request.invocation_id.clone(),
                state: Arc::clone(&active_state),
            }
        };

        // Final live-scope and cancellation re-check immediately before committing single-use consent & dispatch.
        // Scope/revocation checks run before cancellation so live revocations surface as ScopeDenied.
        let elapsed_before_dispatch = self.clock.monotonic_ms().saturating_sub(start_mono);
        if let Some(denial) = active_state.take_scope_denial().or_else(|| {
            self.reverify_scope_during_execution(
                desc,
                &request.scope,
                &effective_toolsets,
                matched_grant.as_ref(),
                elapsed_before_dispatch,
            )
        }) {
            drop(slot_guard);
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::ScopeDenied { denial },
                0,
                start_mono,
                false,
            );
        }

        if let Some(reason) = cancel.reason().or_else(|| exec_cancel.reason()) {
            drop(slot_guard);
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::Cancelled {
                    reason,
                    partial_output: None,
                    side_effect_state: SideEffectState::None,
                },
                0,
                start_mono,
                false,
            );
        }

        // Atomically consume single-use consent grant right at dispatch admission.
        // Prune strictly against the router's authoritative clock, never per-request `scope.now_epoch_ms`.
        if let Some(grant) = &matched_grant
            && grant.single_use
        {
            let router_now = self.clock.now_epoch_ms();
            let mut consumed = self
                .consumed_grants
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !consumed.consume(
                grant.grant_id.clone(),
                grant.expires_at_epoch_ms,
                router_now,
            ) {
                drop(consumed);
                drop(slot_guard);
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::ScopeDenied {
                        denial: ScopeDenial::new(
                            desc.id.as_str(),
                            ScopeDenialReason::ConsentExpired {
                                grant_id: grant.grant_id.clone(),
                            },
                            format!(
                                "Single-use consent grant `{}` has already been consumed; fresh approval is required.",
                                grant.grant_id
                            ),
                        ),
                    },
                    0,
                    start_mono,
                    false,
                );
            }
        }

        let progress_invocation_id = request.invocation_id.clone();
        let managed_progress = ManagedProgressSink::new(
            self,
            progress,
            &progress_invocation_id,
            desc,
            &request.scope,
            &effective_toolsets,
            matched_grant.as_ref(),
            &active_state,
            start_mono,
            effective_timeout_ms,
            effective_max_steps,
            self.limits.max_progress_events,
        );

        let pre_dispatch_phases = [
            (
                ProgressPhase::Authorizing,
                format!("Authorized `{}` within active scope.", desc.id),
            ),
            (
                ProgressPhase::Validating,
                format!("Validated input for `{}`.", desc.id),
            ),
            (
                ProgressPhase::Starting,
                format!("Starting `{}`.", desc.voice.spoken_name),
            ),
        ];

        for (phase, message) in pre_dispatch_phases {
            managed_progress.emit_router_phase(phase, message);

            let elapsed_now = self.clock.monotonic_ms().saturating_sub(start_mono);
            if let Some(denial) = active_state.take_scope_denial().or_else(|| {
                self.reverify_scope_during_execution(
                    desc,
                    &request.scope,
                    &effective_toolsets,
                    matched_grant.as_ref(),
                    elapsed_now,
                )
            }) {
                managed_progress.emit_router_phase(
                    ProgressPhase::Cancelling,
                    "Execution halted due to scope violation before handler dispatch.",
                );
                drop(slot_guard);
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::ScopeDenied { denial },
                    managed_progress.emitted_count(),
                    start_mono,
                    false,
                );
            }

            if let Some(reason) = cancel.reason().or_else(|| exec_cancel.reason()) {
                managed_progress.emit_router_phase(
                    ProgressPhase::Cancelling,
                    format!("Cancelled `{}` before handler dispatch.", desc.voice.spoken_name),
                );
                drop(slot_guard);
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Cancelled {
                        reason,
                        partial_output: None,
                        side_effect_state: SideEffectState::None,
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    false,
                );
            }
        }

        let ctx = ExecutionContext::new(
            &request.invocation_id,
            desc,
            &request.scope,
            &exec_cancel,
            &managed_progress,
            effective_max_output_bytes,
            effective_max_steps,
        );

        let raw_result = catch_unwind(AssertUnwindSafe(|| handler.execute(request.input, &ctx)));

        // Release active slot as soon as handler execution finishes.
        let mid_flight_denial = slot_guard.state.take_scope_denial();
        let limit_breach = slot_guard.state.take_limit_breach();
        drop(slot_guard);

        let elapsed_after = self.clock.monotonic_ms().saturating_sub(start_mono);

        // 1. Mid-execution scope denial takes strict precedence.
        if let Some(denial) = mid_flight_denial {
            managed_progress.emit_router_phase(
                ProgressPhase::Cancelling,
                "Execution halted due to scope violation.",
            );
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::ScopeDenied { denial },
                managed_progress.emitted_count(),
                start_mono,
                false,
            );
        }

        // 2. Handler panic isolation.
        let handler_outcome = match raw_result {
            Ok(outcome) => outcome,
            Err(payload) => {
                let panic_msg = extract_panic_message(payload.as_ref());
                return self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code: ExecutionErrorCode::Internal,
                        message: clip_utf8(
                            &format!("Handler for `{}` panicked: {panic_msg}", desc.id),
                            MAX_ERROR_MESSAGE_LEN,
                        ),
                        retryable: false,
                        details: None,
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    false,
                );
            }
        };

        // 3. Router-enforced step or timeout limit breach.
        if let Some(breach) = limit_breach {
            return match breach {
                LimitBreach::MaxStepsExceeded {
                    reported,
                    max_steps,
                } => self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code: ExecutionErrorCode::LimitExceeded,
                        message: format!(
                            "Entry `{}` exceeded maximum step limit ({reported} > {max_steps}).",
                            desc.id
                        ),
                        retryable: false,
                        details: Some(json!({
                            "reported_steps": reported,
                            "max_steps": max_steps,
                        })),
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    false,
                ),
                LimitBreach::TimedOut {
                    elapsed_ms,
                    timeout_ms,
                } => self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code: ExecutionErrorCode::TimedOut,
                        message: format!(
                            "Entry `{}` timed out after {elapsed_ms}ms (limit {timeout_ms}ms).",
                            desc.id
                        ),
                        retryable: desc.execution_hints.idempotent,
                        details: Some(json!({
                            "elapsed_ms": elapsed_ms,
                            "timeout_ms": timeout_ms,
                        })),
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    false,
                ),
            };
        }

        // 4. Final post-execution scope re-verification before committing success.
        if matches!(handler_outcome, HandlerOutcome::Success { .. })
            && let Some(denial) = self.reverify_scope_during_execution(
                desc,
                &request.scope,
                &effective_toolsets,
                matched_grant.as_ref(),
                elapsed_after,
            )
        {
            managed_progress.emit_router_phase(
                ProgressPhase::Cancelling,
                "Scope or consent expired before result commit.",
            );
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::ScopeDenied { denial },
                managed_progress.emitted_count(),
                start_mono,
                false,
            );
        }

        // 5. Post-execution timeout check (for handlers that did not emit progress while exceeding timeout).
        if matches!(handler_outcome, HandlerOutcome::Success { .. })
            && elapsed_after >= effective_timeout_ms
            && !cancel.is_cancelled()
            && !exec_cancel.is_cancelled()
        {
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::Error {
                    code: ExecutionErrorCode::TimedOut,
                    message: format!(
                        "Entry `{}` exceeded timeout budget ({elapsed_after}ms >= {effective_timeout_ms}ms).",
                        desc.id
                    ),
                    retryable: desc.execution_hints.idempotent,
                    details: Some(json!({
                        "elapsed_ms": elapsed_after,
                        "timeout_ms": effective_timeout_ms,
                    })),
                },
                managed_progress.emitted_count(),
                start_mono,
                false,
            );
        }

        // 6. Normalize OutcomeUnknown immediately (never hide uncertain side effects).
        if let HandlerOutcome::OutcomeUnknown {
            message,
            possible_side_effect,
            evidence,
        } = handler_outcome
        {
            return self.make_result(
                request.invocation_id,
                Some(desc),
                request.target,
                TerminalOutcome::OutcomeUnknown {
                    message: clip_utf8(&message, MAX_ERROR_MESSAGE_LEN),
                    possible_side_effect,
                    evidence: bound_evidence(evidence),
                },
                managed_progress.emitted_count(),
                start_mono,
                false,
            );
        }

        // 7. Cooperative cancellation normalization (including handlers that returned late after cancel).
        let caller_cancel_reason = cancel.reason();
        let effective_cancel_reason = caller_cancel_reason.or_else(|| exec_cancel.reason());

        match handler_outcome {
            HandlerOutcome::Cancelled {
                reason,
                partial_output,
                side_effect_state,
            } => {
                managed_progress.emit_router_phase(
                    ProgressPhase::Cancelling,
                    format!("Cancelled `{}`.", desc.voice.spoken_name),
                );
                let normalized_reason = match (&reason, &effective_cancel_reason) {
                    (CancellationReason::ParentCancelled, Some(actual)) => actual.clone(),
                    _ => reason,
                };
                let (bounded_partial, truncated) = match partial_output {
                    Some(val) => match budget_json_value(val, effective_max_output_bytes) {
                        Ok((v, trunc)) => (Some(v), trunc),
                        Err(_) => (None, true),
                    },
                    None => (None, false),
                };
                self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Cancelled {
                        reason: normalized_reason,
                        partial_output: bounded_partial,
                        side_effect_state,
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    truncated,
                )
            }
            HandlerOutcome::Success {
                output,
                verification,
                summary,
            } => {
                if let Some(cancel_reason) = effective_cancel_reason {
                    managed_progress.emit_router_phase(
                        ProgressPhase::Cancelling,
                        format!("Cancelled `{}` after completion.", desc.voice.spoken_name),
                    );
                    let side_effect_state = if desc.scope.risk == RiskLevel::ReadOnly {
                        SideEffectState::None
                    } else {
                        SideEffectState::Applied
                    };
                    let (bounded_partial, truncated) =
                        match budget_json_value(output, effective_max_output_bytes) {
                            Ok((v, trunc)) => (Some(v), trunc),
                            Err(_) => (None, true),
                        };
                    return self.make_result(
                        request.invocation_id,
                        Some(desc),
                        request.target,
                        TerminalOutcome::Cancelled {
                            reason: cancel_reason,
                            partial_output: bounded_partial,
                            side_effect_state,
                        },
                        managed_progress.emitted_count(),
                        start_mono,
                        truncated,
                    );
                }

                managed_progress.emit_router_phase(
                    ProgressPhase::Verifying,
                    format!("Verifying output for `{}`.", desc.id),
                );

                // Validate output schema prior to truncation.
                if let Err(errors) = desc.validate_output(&output) {
                    return self.make_result(
                        request.invocation_id,
                        Some(desc),
                        request.target,
                        TerminalOutcome::Error {
                            code: ExecutionErrorCode::InvalidOutput,
                            message: format!(
                                "Handler output for `{}` failed schema validation ({} error(s)).",
                                desc.id,
                                errors.len()
                            ),
                            retryable: false,
                            details: serde_json::to_value(&errors).ok(),
                        },
                        managed_progress.emitted_count(),
                        start_mono,
                        false,
                    );
                }

                let (bounded_output, output_truncated) =
                    match budget_json_value(output, effective_max_output_bytes) {
                        Ok(pair) => pair,
                        Err(actual_bytes) => {
                            return self.make_result(
                                request.invocation_id,
                                Some(desc),
                                request.target,
                                TerminalOutcome::Error {
                                    code: ExecutionErrorCode::LimitExceeded,
                                    message: format!(
                                        "Output for `{}` ({actual_bytes} bytes) exceeded budget ({effective_max_output_bytes} bytes) and could not be safely truncated.",
                                        desc.id
                                    ),
                                    retryable: false,
                                    details: Some(json!({
                                        "actual_bytes": actual_bytes,
                                        "max_output_bytes": effective_max_output_bytes,
                                    })),
                                },
                                managed_progress.emitted_count(),
                                start_mono,
                                true,
                            );
                        }
                    };

                let normalized_verification = match verification {
                    VerificationStatus::Verified { evidence } => VerificationStatus::Verified {
                        evidence: bound_evidence(evidence),
                    },
                    VerificationStatus::Unverified { note } => VerificationStatus::Unverified {
                        note: clip_utf8(&note, MAX_RESULT_SUMMARY_LEN),
                    },
                    VerificationStatus::NotApplicable => VerificationStatus::NotApplicable,
                };

                managed_progress.emit_router_phase(
                    ProgressPhase::Finalizing,
                    format!("Completed `{}`.", desc.voice.spoken_name),
                );

                let normalized_summary = if summary.trim().is_empty() {
                    clip_utf8(
                        &format!("Completed {}.", desc.voice.spoken_name),
                        MAX_RESULT_SUMMARY_LEN,
                    )
                } else {
                    clip_utf8(&summary, MAX_RESULT_SUMMARY_LEN)
                };

                self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Success {
                        output: bounded_output,
                        verification: normalized_verification,
                        summary: normalized_summary,
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    output_truncated,
                )
            }
            HandlerOutcome::Error {
                code,
                message,
                retryable,
                details,
            } => {
                if let Some(cancel_reason) = effective_cancel_reason {
                    managed_progress.emit_router_phase(
                        ProgressPhase::Cancelling,
                        format!("Cancelled `{}`.", desc.voice.spoken_name),
                    );
                    let side_effect_state = if desc.scope.risk == RiskLevel::ReadOnly {
                        SideEffectState::None
                    } else {
                        SideEffectState::Unknown
                    };
                    return self.make_result(
                        request.invocation_id,
                        Some(desc),
                        request.target,
                        TerminalOutcome::Cancelled {
                            reason: cancel_reason,
                            partial_output: None,
                            side_effect_state,
                        },
                        managed_progress.emitted_count(),
                        start_mono,
                        false,
                    );
                }

                let bounded_details = details.and_then(|d| {
                    budget_json_value(d, effective_max_output_bytes)
                        .ok()
                        .map(|(v, _)| v)
                });
                let safe_retryable = retryable && desc.scope.approval != ApprovalPolicy::Denied;

                self.make_result(
                    request.invocation_id,
                    Some(desc),
                    request.target,
                    TerminalOutcome::Error {
                        code,
                        message: clip_utf8(&message, MAX_ERROR_MESSAGE_LEN),
                        retryable: safe_retryable,
                        details: bounded_details,
                    },
                    managed_progress.emitted_count(),
                    start_mono,
                    false,
                )
            }
            HandlerOutcome::OutcomeUnknown { .. } => unreachable!("handled above"),
        }
    }
}

fn clip_utf8(text: &str, max_bytes: usize) -> String {
    let cleaned = text.trim();
    if cleaned.len() <= max_bytes {
        return cleaned.to_owned();
    }
    let ellipsis_len = '…'.len_utf8();
    if max_bytes <= ellipsis_len {
        let end = cleaned.floor_char_boundary(max_bytes);
        return cleaned[..end].to_owned();
    }
    let end = cleaned.floor_char_boundary(max_bytes.saturating_sub(ellipsis_len));
    format!("{}…", cleaned[..end].trim_end())
}

fn bound_evidence(evidence: Vec<String>) -> Vec<String> {
    evidence
        .into_iter()
        .take(MAX_EVIDENCE_ITEMS)
        .map(|item| clip_utf8(&item, MAX_EVIDENCE_ITEM_LEN))
        .filter(|item| !item.is_empty())
        .collect()
}

fn extract_panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unexpected non-string panic".to_owned()
    }
}

fn serialized_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|buf| buf.len())
        .unwrap_or(usize::MAX)
}

/// Deterministically bounds a JSON value to `<= max_bytes` by truncating strings
/// at UTF-8 character boundaries and trimming trailing array elements.
///
/// Returns `Ok((value, truncated))` on success, or `Err(original_bytes)` if the
/// value cannot fit within `max_bytes` even after shrinking all strings and arrays.
fn budget_json_value(mut value: Value, max_bytes: usize) -> Result<(Value, bool), usize> {
    let original_len = serialized_len(&value);
    if original_len <= max_bytes {
        return Ok((value, false));
    }

    for _ in 0..64 {
        let current_len = serialized_len(&value);
        if current_len <= max_bytes {
            return Ok((value, true));
        }
        let excess = current_len - max_bytes;
        if !shrink_largest_leaf(&mut value, excess) {
            break;
        }
    }

    if serialized_len(&value) <= max_bytes {
        Ok((value, true))
    } else {
        Err(original_len)
    }
}

#[derive(Clone, Copy)]
enum LeafKind {
    String,
    Array,
}

fn find_largest_shrinkable_leaf(value: &Value) -> Option<(usize, LeafKind)> {
    match value {
        Value::String(s) if s.len() > '…'.len_utf8() => Some((s.len(), LeafKind::String)),
        Value::Array(items) if !items.is_empty() => {
            let mut best_child: Option<(usize, LeafKind)> = None;
            for item in items {
                if let Some(child) = find_largest_shrinkable_leaf(item)
                    && best_child.is_none_or(|(b_sz, _)| child.0 > b_sz)
                {
                    best_child = Some(child);
                }
            }
            if items.len() == 1
                && let Some(child) = best_child
            {
                return Some(child);
            }
            let array_candidate = (serialized_len(value), LeafKind::Array);
            match best_child {
                Some(child) if child.0 > array_candidate.0 => Some(child),
                _ => Some(array_candidate),
            }
        }
        Value::Object(map) => {
            let mut best: Option<(usize, LeafKind)> = None;
            for v in map.values() {
                if let Some(child) = find_largest_shrinkable_leaf(v)
                    && best.is_none_or(|(b_sz, _)| child.0 > b_sz)
                {
                    best = Some(child);
                }
            }
            best
        }
        _ => None,
    }
}

fn shrink_largest_leaf(value: &mut Value, excess: usize) -> bool {
    let Some((target_size, target_kind)) = find_largest_shrinkable_leaf(value) else {
        return false;
    };
    shrink_matching_leaf(value, target_size, target_kind, excess)
}

fn shrink_matching_leaf(
    value: &mut Value,
    target_size: usize,
    target_kind: LeafKind,
    excess: usize,
) -> bool {
    match (value, target_kind) {
        (Value::String(s), LeafKind::String) if s.len() == target_size && s.len() > '…'.len_utf8() => {
            let ellipsis_len = '…'.len_utf8();
            let desired = if s.len() > excess + ellipsis_len {
                s.len() - excess
            } else {
                // Halve string down toward minimum ellipsis size.
                (s.len() / 2).max(ellipsis_len)
            };
            let cut = s.floor_char_boundary(desired.saturating_sub(ellipsis_len));
            let mut next = s[..cut].to_owned();
            next.push('…');
            if next.len() >= s.len() {
                // Fallback: force progress by dropping at least one char.
                let prev = s.floor_char_boundary(s.len().saturating_sub(ellipsis_len + 1));
                next = format!("{}…", &s[..prev]);
                if next.len() >= s.len() {
                    next.clear();
                }
            }
            *s = next;
            true
        }
        (Value::Array(items), LeafKind::Array) if !items.is_empty() => {
            // Check children first if one of them is the exact target.
            for item in items.iter_mut() {
                if shrink_matching_leaf(item, target_size, target_kind, excess) {
                    return true;
                }
            }
            if serialized_len(&Value::Array(items.clone())) == target_size {
                let new_len = items.len() / 2;
                items.truncate(new_len);
                return true;
            }
            false
        }
        (Value::Array(items), _) => {
            for item in items.iter_mut() {
                if shrink_matching_leaf(item, target_size, target_kind, excess) {
                    return true;
                }
            }
            false
        }
        (Value::Object(map), _) => {
            for v in map.values_mut() {
                if shrink_matching_leaf(v, target_size, target_kind, excess) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}
