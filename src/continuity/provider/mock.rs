//! Pure-Rust deterministic synthetic [`ModelProvider`] test doubles (`t_d34bffe9`).
//!
//! Simulates latency spikes (via [`VirtualClock`]), HTTP status failures, macOS
//! (`NSURLSession`) and Windows (`WinHTTP`) transport faults, partial outages,
//! cascading failures, recovery, and credential-leaking responses/errors with zero
//! network I/O and zero live credentials.

use crate::continuity::privacy::BaselinePrivacyGuard;
use crate::continuity::provider::classify::{
    PlatformTransportError, classify_http_status, classify_platform_transport_error,
};
use crate::continuity::traits::{ModelProvider, ProviderRequest, ProviderResponse};
use crate::continuity::types::{
    Clock, DegradedState, MemoryCid, ModelRole, PlatformProfile, ProviderError, ProviderErrorKind,
    ProviderId, SessionGrantId, TurnId, VirtualClock,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

/// Scriptable response or fault emitted by [`ScriptedMockProvider`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MockBehavior {
    /// Succeed with `text` after optional synthetic `latency_ms`.
    Reply {
        /// Synthetic assistant text.
        text: String,
        /// Optional latency to advance on the attached [`VirtualClock`].
        latency_ms: u64,
        /// Optional reported input tokens.
        input_tokens: Option<usize>,
        /// Optional reported output tokens.
        output_tokens: Option<usize>,
    },
    /// Fail directly with a classified [`ProviderErrorKind`] and raw summary text.
    Fail {
        /// Failure class to emit.
        kind: ProviderErrorKind,
        /// Raw summary text (intentionally unsanitized so router scrubbing can be tested).
        raw_summary: String,
        /// Optional latency before failure.
        latency_ms: u64,
    },
    /// Fail via HTTP status classification (e.g., 429 + `Retry-After`, 503, 302, 401).
    HttpStatus {
        /// Simulated HTTP status code.
        status_code: u16,
        /// Optional `Retry-After` header value.
        retry_after: Option<String>,
        /// Optional raw upstream body/header detail.
        raw_detail: Option<String>,
        /// Optional latency before HTTP status returned.
        latency_ms: u64,
    },
    /// Fail via an OS-native macOS (`NSURLSession`) or Windows (`WinHTTP`) transport fault.
    TransportFault {
        /// Native transport fault to classify.
        fault: PlatformTransportError,
        /// Optional latency before fault surfaced.
        latency_ms: u64,
    },
}

impl MockBehavior {
    /// Convenience constructor for an immediate healthy reply.
    pub fn reply(text: impl Into<String>) -> Self {
        Self::Reply {
            text: text.into(),
            latency_ms: 0,
            input_tokens: Some(24),
            output_tokens: Some(12),
        }
    }

    /// Convenience constructor for a reply with simulated virtual latency.
    pub fn reply_with_latency(text: impl Into<String>, latency_ms: u64) -> Self {
        Self::Reply {
            text: text.into(),
            latency_ms,
            input_tokens: Some(24),
            output_tokens: Some(12),
        }
    }

    /// Convenience constructor for a direct classified failure.
    pub fn fail(kind: ProviderErrorKind, raw_summary: impl Into<String>) -> Self {
        Self::Fail {
            kind,
            raw_summary: raw_summary.into(),
            latency_ms: 0,
        }
    }

    /// Convenience constructor for a direct failure after simulated latency (e.g., timeout spike).
    pub fn fail_with_latency(
        kind: ProviderErrorKind,
        raw_summary: impl Into<String>,
        latency_ms: u64,
    ) -> Self {
        Self::Fail {
            kind,
            raw_summary: raw_summary.into(),
            latency_ms,
        }
    }
}

/// Immutable audit record captured for every invocation of [`ScriptedMockProvider::complete`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedCall {
    /// Virtual timestamp (ms) when the call began.
    pub timestamp_ms: u64,
    /// Target model identifier.
    pub model_id: String,
    /// Target role.
    pub role: ModelRole,
    /// Target platform profile.
    pub platform: PlatformProfile,
    /// Session grant carried on the request route, if any.
    pub grant: Option<SessionGrantId>,
    /// Turn identifiers included in the request context.
    pub turn_ids: Vec<TurnId>,
    /// User/assistant text pairs included in the request context.
    pub turn_texts: Vec<(String, String)>,
    /// Mnemosyne CIDs attached to the request (must be empty for hosted routes).
    pub memory_cids: Vec<MemoryCid>,
    /// Count of recap excerpts attached to the request (must be 0 for hosted routes).
    pub recap_count: usize,
    /// Prompt text delivered to the provider.
    pub user_prompt: String,
    /// Configured reply token cap.
    pub max_output_tokens: usize,
}

#[derive(Debug)]
struct MockState {
    script: VecDeque<MockBehavior>,
    default_behavior: MockBehavior,
    calls: Vec<RecordedCall>,
}

/// Shared control and inspection handle for a registered [`ScriptedMockProvider`].
#[derive(Clone, Debug)]
pub struct MockProviderHandle {
    state: Arc<Mutex<MockState>>,
}

impl MockProviderHandle {
    /// Enqueue the next scripted behavior at the back of the FIFO queue.
    pub fn enqueue(&self, behavior: MockBehavior) {
        self.state.lock().unwrap().script.push_back(behavior);
    }

    /// Enqueue a sequence of scripted behaviors in FIFO order.
    pub fn enqueue_all(&self, behaviors: impl IntoIterator<Item = MockBehavior>) {
        let mut guard = self.state.lock().unwrap();
        guard.script.extend(behaviors);
    }

    /// Replace the fallback behavior used once the scripted queue is empty.
    pub fn set_default(&self, behavior: MockBehavior) {
        self.state.lock().unwrap().default_behavior = behavior;
    }

    /// Clear any unconsumed scripted behaviors.
    pub fn clear_script(&self) {
        self.state.lock().unwrap().script.clear();
    }

    /// Snapshot all recorded provider invocations so far.
    pub fn calls(&self) -> Vec<RecordedCall> {
        self.state.lock().unwrap().calls.clone()
    }

    /// Total number of times `complete()` was invoked on this mock provider.
    pub fn call_count(&self) -> usize {
        self.state.lock().unwrap().calls.len()
    }

    /// Clear the recorded invocation log.
    pub fn clear_calls(&self) {
        self.state.lock().unwrap().calls.clear();
    }
}

/// Pure-Rust deterministic mock implementing [`ModelProvider`] for offline testing.
#[derive(Debug)]
pub struct ScriptedMockProvider {
    id: ProviderId,
    supported_roles: Vec<ModelRole>,
    supported_platforms: Vec<PlatformProfile>,
    virtual_clock: Option<Arc<VirtualClock>>,
    state: Arc<Mutex<MockState>>,
}

impl ScriptedMockProvider {
    /// Create a mock provider paired with a [`MockProviderHandle`] for dynamic scripting
    /// and call inspection after registration inside a router.
    pub fn with_handle(id: ProviderId) -> (Self, MockProviderHandle) {
        let state = Arc::new(Mutex::new(MockState {
            script: VecDeque::new(),
            default_behavior: MockBehavior::reply(format!(
                "Synthetic reply from {}",
                id.display_name()
            )),
            calls: Vec::new(),
        }));
        let handle = MockProviderHandle {
            state: Arc::clone(&state),
        };
        let provider = Self {
            id,
            supported_roles: vec![ModelRole::Chat, ModelRole::Agent],
            supported_platforms: vec![PlatformProfile::MacOs, PlatformProfile::Windows],
            virtual_clock: None,
            state,
        };
        (provider, handle)
    }

    /// Restrict supported [`ModelRole`]s for capability-mismatch testing.
    pub fn with_roles(mut self, roles: &[ModelRole]) -> Self {
        self.supported_roles = roles.to_vec();
        self
    }

    /// Restrict supported [`PlatformProfile`]s for cross-platform parity testing.
    pub fn with_platforms(mut self, platforms: &[PlatformProfile]) -> Self {
        self.supported_platforms = platforms.to_vec();
        self
    }

    /// Attach a [`VirtualClock`] so scripted `latency_ms` advances deterministic virtual time.
    pub fn with_virtual_clock(mut self, clock: Arc<VirtualClock>) -> Self {
        self.virtual_clock = Some(clock);
        self
    }
}

impl ModelProvider for ScriptedMockProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn supports_role(&self, role: ModelRole) -> bool {
        self.supported_roles.contains(&role)
    }

    fn supports_platform(&self, platform: PlatformProfile) -> bool {
        self.supported_platforms.contains(&platform)
    }

    fn complete(
        &mut self,
        request: &ProviderRequest,
        clock: &dyn Clock,
    ) -> Result<ProviderResponse, ProviderError> {
        let timestamp_ms = clock.now_millis();
        let record = RecordedCall {
            timestamp_ms,
            model_id: request.route.model_id.clone(),
            role: request.role,
            platform: request.route.platform,
            grant: request.route.grant,
            turn_ids: request.turns.iter().map(|t| t.id).collect(),
            turn_texts: request
                .turns
                .iter()
                .map(|t| (t.user_text.clone(), t.assistant_text.clone()))
                .collect(),
            memory_cids: request
                .memory_bindings
                .iter()
                .map(|m| m.cid.clone())
                .collect(),
            recap_count: request.recap_excerpts.len(),
            user_prompt: request.user_prompt.clone(),
            max_output_tokens: request.max_output_tokens,
        };

        let behavior = {
            let mut guard = self.state.lock().unwrap();
            guard.calls.push(record);
            guard
                .script
                .pop_front()
                .unwrap_or_else(|| guard.default_behavior.clone())
        };

        let latency_ms = match &behavior {
            MockBehavior::Reply { latency_ms, .. }
            | MockBehavior::Fail { latency_ms, .. }
            | MockBehavior::HttpStatus { latency_ms, .. }
            | MockBehavior::TransportFault { latency_ms, .. } => *latency_ms,
        };
        if latency_ms > 0
            && let Some(vc) = &self.virtual_clock
        {
            vc.advance_millis(latency_ms);
        }

        let privacy_guard = BaselinePrivacyGuard;
        match behavior {
            MockBehavior::Reply {
                text,
                input_tokens,
                output_tokens,
                ..
            } => Ok(ProviderResponse {
                provider: self.id.clone(),
                model_id: request.route.model_id.clone(),
                text,
                input_tokens,
                output_tokens,
                degraded: DegradedState::Healthy,
            }),
            MockBehavior::Fail {
                kind, raw_summary, ..
            } => Err(ProviderError::new(kind, self.id.clone(), raw_summary)),
            MockBehavior::HttpStatus {
                status_code,
                retry_after,
                raw_detail,
                ..
            } => Err(classify_http_status(
                self.id.clone(),
                request.route.platform,
                status_code,
                retry_after.as_deref(),
                raw_detail.as_deref(),
                &privacy_guard,
            )),
            MockBehavior::TransportFault { fault, .. } => Err(classify_platform_transport_error(
                self.id.clone(),
                fault,
                &privacy_guard,
            )),
        }
    }
}
