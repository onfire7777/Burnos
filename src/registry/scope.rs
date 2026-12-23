//! Bounded scope, capability, risk, consent, and enforcement context types.
//!
//! Aligns with `docs/v2/HERMES.md` and Reformed Agent delegation invariants:
//! - A catalog match grants no access.
//! - Only the application host may issue a fresh, expiring `ConsentGrant`.
//! - A delegated child scope can only attenuate (narrow) its parent scope and
//!   never inherits active consent grants or enlarges capabilities/risk.

use super::descriptor::Descriptor;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Operating system target for platform-filtered skills and tools (Hermes `platforms:`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformTarget {
    MacOs,
    Windows,
    Linux,
}

impl PlatformTarget {
    /// Returns the compile-time host platform when supported.
    pub const fn current() -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            Some(Self::MacOs)
        }
        #[cfg(target_os = "windows")]
        {
            Some(Self::Windows)
        }
        #[cfg(target_os = "linux")]
        {
            Some(Self::Linux)
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        {
            None
        }
    }

    /// Parses Hermes / Agent Skills platform labels (`macos`, `darwin`, `windows`, `win32`, `linux`).
    pub fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "macos" | "darwin" | "osx" => Some(Self::MacOs),
            "windows" | "win32" | "win" => Some(Self::Windows),
            "linux" => Some(Self::Linux),
            _ => None,
        }
    }
}

/// Fine-grained capability required to invoke a tool or skill.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    ReadWorkspace,
    WriteWorkspace,
    ExecuteProcess,
    NetworkRead,
    NetworkWrite,
    MemoryRead,
    MemoryWrite,
    DesktopObserve,
    DesktopControl,
    BrowserControl,
    SkillRead,
    SkillManage,
    Delegate,
    SecretsAccess,
    /// Extensible domain capability identifier (`a-z0-9_.:-`, max 64 chars).
    Custom(String),
}

impl Capability {
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Custom(name) => {
                !name.is_empty()
                    && name.len() <= 64
                    && name.as_bytes()[0].is_ascii_lowercase()
                    && name.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || matches!(b, b'_' | b'-' | b'.' | b':')
                    })
            }
            _ => true,
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadWorkspace => f.write_str("read_workspace"),
            Self::WriteWorkspace => f.write_str("write_workspace"),
            Self::ExecuteProcess => f.write_str("execute_process"),
            Self::NetworkRead => f.write_str("network_read"),
            Self::NetworkWrite => f.write_str("network_write"),
            Self::MemoryRead => f.write_str("memory_read"),
            Self::MemoryWrite => f.write_str("memory_write"),
            Self::DesktopObserve => f.write_str("desktop_observe"),
            Self::DesktopControl => f.write_str("desktop_control"),
            Self::BrowserControl => f.write_str("browser_control"),
            Self::SkillRead => f.write_str("skill_read"),
            Self::SkillManage => f.write_str("skill_manage"),
            Self::Delegate => f.write_str("delegate"),
            Self::SecretsAccess => f.write_str("secrets_access"),
            Self::Custom(name) => write!(f, "custom:{name}"),
        }
    }
}

/// Ordered risk tier used for policy ceilings and voice confirmation escalation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    ReadOnly = 0,
    LocalMutation = 1,
    Elevated = 2,
    ExternalEffect = 3,
    Privileged = 4,
}

impl RiskLevel {
    pub const fn spoken_label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::LocalMutation => "local change",
            Self::Elevated => "elevated local action",
            Self::ExternalEffect => "external action",
            Self::Privileged => "privileged action",
        }
    }
}

/// Host consent rule required before invoking an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Allowed without a fresh per-call consent grant once scope & capabilities pass.
    NotRequired,
    /// Requires a fresh, non-expired host `ConsentGrant` bound to this entry.
    PerInvocation,
    /// Requires an elevated host `ConsentGrant` (`elevated_confirmed == true`).
    ElevatedConfirmation,
    /// Permanently blocked from discovery and execution.
    Denied,
}

/// Operational boundary where an entry acts (narrowest to broadest).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScopeLevel {
    Turn = 0,
    Workspace = 1,
    Profile = 2,
    Session = 3,
    Machine = 4,
    External = 5,
}

impl ScopeLevel {
    pub const fn spoken_label(self) -> &'static str {
        match self {
            Self::Turn => "this turn",
            Self::Workspace => "the active workspace",
            Self::Profile => "your profile",
            Self::Session => "this session",
            Self::Machine => "this computer",
            Self::External => "an external service",
        }
    }
}

/// Scope and permission requirements declared on a tool or skill descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRequirement {
    pub scope_level: ScopeLevel,
    #[serde(default)]
    pub required_capabilities: BTreeSet<Capability>,
    pub risk: RiskLevel,
    pub approval: ApprovalPolicy,
    /// Optional allowlist of origins/hosts/workspaces. Empty means no extra origin pin.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub allowed_origins: BTreeSet<String>,
    /// Whether delegated child workers may discover or run this entry.
    #[serde(default = "default_true")]
    pub allow_in_delegated_child: bool,
    /// Whether untrusted inputs (e.g. webhook/external text) may access this entry.
    #[serde(default)]
    pub allow_in_untrusted_context: bool,
}

const fn default_true() -> bool {
    true
}

impl ScopeRequirement {
    pub fn read_only(scope_level: ScopeLevel) -> Self {
        Self {
            scope_level,
            required_capabilities: BTreeSet::new(),
            risk: RiskLevel::ReadOnly,
            approval: ApprovalPolicy::NotRequired,
            allowed_origins: BTreeSet::new(),
            allow_in_delegated_child: true,
            allow_in_untrusted_context: false,
        }
    }

    pub fn workspace_read() -> Self {
        Self::read_only(ScopeLevel::Workspace).with_capability(Capability::ReadWorkspace)
    }

    pub fn workspace_write() -> Self {
        Self {
            scope_level: ScopeLevel::Workspace,
            required_capabilities: BTreeSet::from([
                Capability::ReadWorkspace,
                Capability::WriteWorkspace,
            ]),
            risk: RiskLevel::LocalMutation,
            approval: ApprovalPolicy::PerInvocation,
            allowed_origins: BTreeSet::new(),
            allow_in_delegated_child: true,
            allow_in_untrusted_context: false,
        }
    }

    pub fn elevated(scope_level: ScopeLevel, capability: Capability) -> Self {
        Self {
            scope_level,
            required_capabilities: BTreeSet::from([capability]),
            risk: RiskLevel::Elevated,
            approval: ApprovalPolicy::ElevatedConfirmation,
            allowed_origins: BTreeSet::new(),
            allow_in_delegated_child: false,
            allow_in_untrusted_context: false,
        }
    }

    pub fn with_capability(mut self, capability: Capability) -> Self {
        self.required_capabilities.insert(capability);
        self
    }

    pub fn with_capabilities<I: IntoIterator<Item = Capability>>(mut self, caps: I) -> Self {
        self.required_capabilities.extend(caps);
        self
    }

    pub fn with_risk(mut self, risk: RiskLevel) -> Self {
        self.risk = risk;
        self
    }

    pub fn with_approval(mut self, approval: ApprovalPolicy) -> Self {
        self.approval = approval;
        self
    }

    pub fn with_allowed_origin(mut self, origin: impl Into<String>) -> Self {
        self.allowed_origins.insert(origin.into());
        self
    }

    pub fn with_allow_in_delegated_child(mut self, allow: bool) -> Self {
        self.allow_in_delegated_child = allow;
        self
    }

    pub fn with_allow_in_untrusted_context(mut self, allow: bool) -> Self {
        self.allow_in_untrusted_context = allow;
        self
    }
}

/// Host-issued, bounded, expiring consent record for a specific invocation target.
///
/// Only the BurnOS application host may construct and attach consent grants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentGrant {
    pub grant_id: String,
    pub target_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_content_hash: Option<String>,
    #[serde(default)]
    pub granted_capabilities: BTreeSet<Capability>,
    pub issued_at_epoch_ms: u64,
    pub expires_at_epoch_ms: u64,
    #[serde(default = "default_true")]
    pub single_use: bool,
    #[serde(default)]
    pub elevated_confirmed: bool,
}

impl ConsentGrant {
    pub fn new(
        grant_id: impl Into<String>,
        target_id: impl Into<String>,
        issued_at_epoch_ms: u64,
        expires_at_epoch_ms: u64,
    ) -> Self {
        Self {
            grant_id: grant_id.into(),
            target_id: target_id.into(),
            target_version: None,
            target_content_hash: None,
            granted_capabilities: BTreeSet::new(),
            issued_at_epoch_ms,
            expires_at_epoch_ms,
            single_use: true,
            elevated_confirmed: false,
        }
    }

    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.target_version = Some(version.into());
        self
    }

    pub fn with_content_hash(mut self, hash: impl Into<String>) -> Self {
        self.target_content_hash = Some(hash.into());
        self
    }

    pub fn with_capabilities<I: IntoIterator<Item = Capability>>(mut self, caps: I) -> Self {
        self.granted_capabilities.extend(caps);
        self
    }

    pub fn with_elevated_confirmed(mut self, confirmed: bool) -> Self {
        self.elevated_confirmed = confirmed;
        self
    }

    pub fn is_expired(&self, now_epoch_ms: u64) -> bool {
        self.expires_at_epoch_ms <= self.issued_at_epoch_ms
            || now_epoch_ms >= self.expires_at_epoch_ms
    }

    pub fn is_not_yet_valid(&self, now_epoch_ms: u64) -> bool {
        now_epoch_ms < self.issued_at_epoch_ms
    }
}

/// Active enforcement context passed to registry listing, preflight, and routing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeContext {
    pub actor_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_origin: Option<String>,
    #[serde(default)]
    pub allowed_scopes: BTreeSet<ScopeLevel>,
    #[serde(default)]
    pub granted_capabilities: BTreeSet<Capability>,
    pub max_risk: RiskLevel,
    /// When `Some`, only entries belonging to at least one listed toolset are eligible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_toolsets: Option<BTreeSet<String>>,
    /// Strict end-of-pipeline subtraction (matches Hermes `disabled_toolsets`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub disabled_toolsets: BTreeSet<String>,
    /// Explicit entry ID denylist; overrides toolsets and capability grants.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub denied_ids: BTreeSet<String>,
    #[serde(default)]
    pub is_delegated_child: bool,
    #[serde(default)]
    pub is_untrusted_input: bool,
    /// Mirrors Vercel `metadata.internal`: hidden unless explicitly opted in.
    #[serde(default)]
    pub allow_internal_skills: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_platform: Option<PlatformTarget>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consent_grants: Vec<ConsentGrant>,
    /// Deterministic clock for consent expiry checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_epoch_ms: Option<u64>,
}

impl ScopeContext {
    /// Minimal read-only workspace context suitable as a safe default.
    pub fn read_only_workspace(
        actor_id: impl Into<String>,
        workspace_id: impl Into<String>,
    ) -> Self {
        Self {
            actor_id: actor_id.into(),
            profile_id: None,
            workspace_id: Some(workspace_id.into()),
            active_origin: None,
            allowed_scopes: BTreeSet::from([ScopeLevel::Turn, ScopeLevel::Workspace]),
            granted_capabilities: BTreeSet::from([Capability::ReadWorkspace, Capability::SkillRead]),
            max_risk: RiskLevel::ReadOnly,
            enabled_toolsets: None,
            disabled_toolsets: BTreeSet::new(),
            denied_ids: BTreeSet::new(),
            is_delegated_child: false,
            is_untrusted_input: false,
            allow_internal_skills: false,
            active_platform: PlatformTarget::current(),
            consent_grants: Vec::new(),
            now_epoch_ms: None,
        }
    }

    /// Restricted context for untrusted external input (webhook/untrusted content).
    pub fn untrusted(actor_id: impl Into<String>) -> Self {
        Self {
            actor_id: actor_id.into(),
            profile_id: None,
            workspace_id: None,
            active_origin: None,
            allowed_scopes: BTreeSet::from([ScopeLevel::Turn]),
            granted_capabilities: BTreeSet::from([Capability::NetworkRead]),
            max_risk: RiskLevel::ReadOnly,
            enabled_toolsets: None,
            disabled_toolsets: BTreeSet::new(),
            denied_ids: BTreeSet::new(),
            is_delegated_child: false,
            is_untrusted_input: true,
            allow_internal_skills: false,
            active_platform: PlatformTarget::current(),
            consent_grants: Vec::new(),
            now_epoch_ms: None,
        }
    }

    pub fn with_profile(mut self, profile_id: impl Into<String>) -> Self {
        self.profile_id = Some(profile_id.into());
        self
    }

    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.active_origin = Some(origin.into());
        self
    }

    pub fn with_scope(mut self, scope: ScopeLevel) -> Self {
        self.allowed_scopes.insert(scope);
        self
    }

    pub fn with_capability(mut self, capability: Capability) -> Self {
        self.granted_capabilities.insert(capability);
        self
    }

    pub fn with_max_risk(mut self, risk: RiskLevel) -> Self {
        self.max_risk = risk;
        self
    }

    pub fn with_enabled_toolset(mut self, toolset: impl Into<String>) -> Self {
        self.enabled_toolsets
            .get_or_insert_with(BTreeSet::new)
            .insert(toolset.into());
        self
    }

    pub fn with_disabled_toolset(mut self, toolset: impl Into<String>) -> Self {
        self.disabled_toolsets.insert(toolset.into());
        self
    }

    pub fn with_denied_id(mut self, id: impl Into<String>) -> Self {
        self.denied_ids.insert(id.into());
        self
    }

    pub fn with_platform(mut self, platform: Option<PlatformTarget>) -> Self {
        self.active_platform = platform;
        self
    }

    pub fn with_allow_internal_skills(mut self, allow: bool) -> Self {
        self.allow_internal_skills = allow;
        self
    }

    pub fn with_consent(mut self, grant: ConsentGrant) -> Self {
        self.consent_grants.push(grant);
        self
    }

    pub fn with_now_epoch_ms(mut self, now_epoch_ms: u64) -> Self {
        self.now_epoch_ms = Some(now_epoch_ms);
        self
    }

    /// Produces a delegated child context strictly attenuated against `self`.
    ///
    /// A child cannot enlarge scopes, capabilities, risk ceiling, or bypass
    /// parent denials, and never inherits host consent grants.
    pub fn attenuate(&self, child_actor_id: impl Into<String>, requested: &ScopeContext) -> Self {
        let allowed_scopes = self
            .allowed_scopes
            .intersection(&requested.allowed_scopes)
            .copied()
            .collect();
        let granted_capabilities = self
            .granted_capabilities
            .intersection(&requested.granted_capabilities)
            .cloned()
            .collect();
        let enabled_toolsets = match (&self.enabled_toolsets, &requested.enabled_toolsets) {
            (Some(a), Some(b)) => Some(a.intersection(b).cloned().collect()),
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (None, None) => None,
        };
        let disabled_toolsets = self
            .disabled_toolsets
            .union(&requested.disabled_toolsets)
            .cloned()
            .collect();
        let denied_ids = self
            .denied_ids
            .union(&requested.denied_ids)
            .cloned()
            .collect();

        Self {
            actor_id: child_actor_id.into(),
            profile_id: self.profile_id.clone(),
            workspace_id: self.workspace_id.clone(),
            active_origin: self.active_origin.clone(),
            allowed_scopes,
            granted_capabilities,
            max_risk: self.max_risk.min(requested.max_risk),
            enabled_toolsets,
            disabled_toolsets,
            denied_ids,
            is_delegated_child: true,
            is_untrusted_input: self.is_untrusted_input || requested.is_untrusted_input,
            allow_internal_skills: self.allow_internal_skills && requested.allow_internal_skills,
            active_platform: self.active_platform,
            consent_grants: Vec::new(),
            now_epoch_ms: requested.now_epoch_ms.or(self.now_epoch_ms),
        }
    }

    /// Checks whether `descriptor` is visible/discoverable in this context.
    ///
    /// Discovery verifies all static scope, platform, toolset, risk, and
    /// capability gates, while flagging whether execution will also require a
    /// fresh host `ConsentGrant`.
    pub fn evaluate_discovery(
        &self,
        descriptor: &Descriptor,
        effective_toolsets: &BTreeSet<String>,
    ) -> ScopeDecision {
        if let Some(denial) = self.check_common_gates(descriptor, effective_toolsets) {
            return ScopeDecision::Denied(denial);
        }
        let approval_required = matches!(
            descriptor.scope.approval,
            ApprovalPolicy::PerInvocation | ApprovalPolicy::ElevatedConfirmation
        );
        ScopeDecision::Allowed {
            matched_grant_id: None,
            approval_required_for_execution: approval_required,
        }
    }

    /// Checks whether `descriptor` may be invoked right now, enforcing all
    /// discovery gates plus `ApprovalPolicy` and fresh `ConsentGrant` matching.
    pub fn evaluate_invocation(
        &self,
        descriptor: &Descriptor,
        effective_toolsets: &BTreeSet<String>,
        now_epoch_ms: u64,
    ) -> ScopeDecision {
        if let Some(denial) = self.check_common_gates(descriptor, effective_toolsets) {
            return ScopeDecision::Denied(denial);
        }
        let now = self.now_epoch_ms.unwrap_or(now_epoch_ms);
        match descriptor.scope.approval {
            ApprovalPolicy::NotRequired => ScopeDecision::Allowed {
                matched_grant_id: None,
                approval_required_for_execution: false,
            },
            ApprovalPolicy::Denied => ScopeDecision::Denied(ScopeDenial::new(
                descriptor.id.as_str(),
                ScopeDenialReason::PolicyDenied,
                "This entry is disabled by policy.",
            )),
            ApprovalPolicy::PerInvocation | ApprovalPolicy::ElevatedConfirmation => {
                self.match_consent_grant(descriptor, now)
            }
        }
    }

    fn check_common_gates(
        &self,
        descriptor: &Descriptor,
        effective_toolsets: &BTreeSet<String>,
    ) -> Option<ScopeDenial> {
        let id = descriptor.id.as_str();
        if descriptor.scope.approval == ApprovalPolicy::Denied {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::PolicyDenied,
                "This entry is disabled by policy.",
            ));
        }
        if self.denied_ids.contains(id) {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::ExplicitlyDenied,
                "This entry is explicitly denied in the active scope.",
            ));
        }
        if descriptor.discovery.internal && !self.allow_internal_skills {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::InternalSkillHidden,
                "Internal skills are hidden in the active scope.",
            ));
        }
        if let Some(active_platform) = self.active_platform
            && !descriptor.discovery.platforms.is_empty()
            && !descriptor.discovery.platforms.contains(&active_platform)
        {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::PlatformIncompatible {
                    active: active_platform,
                    supported: descriptor.discovery.platforms.clone(),
                },
                "This entry is not supported on the active platform.",
            ));
        }
        if self.is_delegated_child && !descriptor.scope.allow_in_delegated_child {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::DelegationDisallowed,
                "Delegated child agents cannot access this entry.",
            ));
        }
        if self.is_untrusted_input && !descriptor.scope.allow_in_untrusted_context {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::UntrustedContextDisallowed,
                "Untrusted inputs cannot invoke this entry.",
            ));
        }
        // Strict end-of-pipeline subtraction for disabled toolsets.
        if let Some(disabled) = effective_toolsets
            .iter()
            .find(|ts| self.disabled_toolsets.contains(*ts))
        {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::ToolsetDisabled {
                    toolset: disabled.clone(),
                },
                format!("Toolset `{disabled}` is disabled in the active scope."),
            ));
        }
        if let Some(enabled) = &self.enabled_toolsets
            && effective_toolsets.is_disjoint(enabled)
        {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::ToolsetNotEnabled {
                    entry_toolsets: effective_toolsets.clone(),
                },
                "None of this entry's toolsets are enabled in the active scope.",
            ));
        }
        if !self.allowed_scopes.contains(&descriptor.scope.scope_level) {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::ScopeLevelNotAllowed {
                    required: descriptor.scope.scope_level,
                },
                format!(
                    "Active scope does not allow access to {}.",
                    descriptor.scope.scope_level.spoken_label()
                ),
            ));
        }
        if !descriptor.scope.allowed_origins.is_empty() {
            let ok = self
                .active_origin
                .as_ref()
                .is_some_and(|origin| descriptor.scope.allowed_origins.contains(origin));
            if !ok {
                return Some(ScopeDenial::new(
                    id,
                    ScopeDenialReason::OriginNotAllowed {
                        active: self.active_origin.clone(),
                        allowed: descriptor.scope.allowed_origins.clone(),
                    },
                    "The active origin is not permitted for this entry.",
                ));
            }
        }
        if descriptor.scope.risk > self.max_risk {
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::RiskLevelExceeded {
                    required: descriptor.scope.risk,
                    max_allowed: self.max_risk,
                },
                format!(
                    "Requires {} permission, above the current limit.",
                    descriptor.scope.risk.spoken_label()
                ),
            ));
        }
        let missing: BTreeSet<Capability> = descriptor
            .scope
            .required_capabilities
            .difference(&self.granted_capabilities)
            .cloned()
            .collect();
        if !missing.is_empty() {
            let names = missing
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            return Some(ScopeDenial::new(
                id,
                ScopeDenialReason::MissingCapabilities { missing },
                format!("Missing required capability: {names}."),
            ));
        }
        None
    }

    fn match_consent_grant(&self, descriptor: &Descriptor, now_epoch_ms: u64) -> ScopeDecision {
        let id = descriptor.id.as_str();
        let matching_grants: Vec<&ConsentGrant> = self
            .consent_grants
            .iter()
            .filter(|g| g.target_id == id)
            .collect();
        if matching_grants.is_empty() {
            return ScopeDecision::Denied(ScopeDenial::new(
                id,
                ScopeDenialReason::ApprovalRequired {
                    policy: descriptor.scope.approval,
                },
                "Fresh user approval is required before running this action.",
            ));
        }

        let mut last_failure: Option<ScopeDenial> = None;
        let actual_version = descriptor.version.to_string();
        let actual_hash = descriptor
            .skill
            .as_ref()
            .and_then(|s| s.content_hash.as_deref());

        for grant in matching_grants {
            if grant.grant_id.trim().is_empty() {
                continue;
            }
            if grant.is_expired(now_epoch_ms) {
                last_failure = Some(ScopeDenial::new(
                    id,
                    ScopeDenialReason::ConsentExpired {
                        grant_id: grant.grant_id.clone(),
                    },
                    "Approval expired. Please review and approve again.",
                ));
                continue;
            }
            if grant.is_not_yet_valid(now_epoch_ms) {
                last_failure = Some(ScopeDenial::new(
                    id,
                    ScopeDenialReason::ConsentNotYetValid {
                        grant_id: grant.grant_id.clone(),
                    },
                    "Approval is not active yet. Please review and approve again.",
                ));
                continue;
            }
            if descriptor.scope.approval == ApprovalPolicy::ElevatedConfirmation
                && !grant.elevated_confirmed
            {
                last_failure = Some(ScopeDenial::new(
                    id,
                    ScopeDenialReason::ElevatedConfirmationRequired,
                    "Elevated confirmation is required for this action.",
                ));
                continue;
            }
            if let Some(expected_ver) = &grant.target_version
                && expected_ver != &actual_version
            {
                last_failure = Some(ScopeDenial::new(
                    id,
                    ScopeDenialReason::ConsentVersionMismatch {
                        expected: expected_ver.clone(),
                        actual: actual_version.clone(),
                    },
                    "The approved version changed. Please review it again.",
                ));
                continue;
            }
            if let Some(expected_hash) = &grant.target_content_hash
                && actual_hash != Some(expected_hash.as_str())
            {
                last_failure = Some(ScopeDenial::new(
                    id,
                    ScopeDenialReason::ConsentHashMismatch {
                        expected: expected_hash.clone(),
                        actual: actual_hash.map(str::to_owned),
                    },
                    "The skill content changed after approval. Please review it again.",
                ));
                continue;
            }
            if !descriptor.scope.required_capabilities.is_empty() {
                let missing: BTreeSet<Capability> = descriptor
                    .scope
                    .required_capabilities
                    .difference(&grant.granted_capabilities)
                    .cloned()
                    .collect();
                if !missing.is_empty() {
                    last_failure = Some(ScopeDenial::new(
                        id,
                        ScopeDenialReason::ConsentCapabilitiesInsufficient { missing },
                        "Approval did not cover all required capabilities.",
                    ));
                    continue;
                }
            }
            return ScopeDecision::Allowed {
                matched_grant_id: Some(grant.grant_id.clone()),
                approval_required_for_execution: false,
            };
        }

        ScopeDecision::Denied(last_failure.unwrap_or_else(|| {
            ScopeDenial::new(
                id,
                ScopeDenialReason::ApprovalRequired {
                    policy: descriptor.scope.approval,
                },
                "Fresh user approval is required before running this action.",
            )
        }))
    }
}

/// Result of evaluating a descriptor against a `ScopeContext`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScopeDecision {
    Allowed {
        matched_grant_id: Option<String>,
        approval_required_for_execution: bool,
    },
    Denied(ScopeDenial),
}

impl ScopeDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }

    pub fn denial(&self) -> Option<&ScopeDenial> {
        match self {
            Self::Denied(d) => Some(d),
            Self::Allowed { .. } => None,
        }
    }

    pub fn requires_approval(&self) -> bool {
        match self {
            Self::Allowed {
                approval_required_for_execution,
                ..
            } => *approval_required_for_execution,
            Self::Denied(d) => matches!(
                d.reason,
                ScopeDenialReason::ApprovalRequired { .. }
                    | ScopeDenialReason::ElevatedConfirmationRequired
                    | ScopeDenialReason::ConsentExpired { .. }
            ),
        }
    }
}

/// Structured denial record returned when scope or consent checks fail.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeDenial {
    pub target_id: String,
    pub reason: ScopeDenialReason,
    pub message: String,
}

impl ScopeDenial {
    pub fn new(
        target_id: impl Into<String>,
        reason: ScopeDenialReason,
        message: impl Into<String>,
    ) -> Self {
        Self {
            target_id: target_id.into(),
            reason,
            message: message.into(),
        }
    }
}

impl fmt::Display for ScopeDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.target_id, self.message)
    }
}

/// Machine-readable reason why discovery or execution was denied.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScopeDenialReason {
    ExplicitlyDenied,
    PolicyDenied,
    PlatformIncompatible {
        active: PlatformTarget,
        supported: BTreeSet<PlatformTarget>,
    },
    InternalSkillHidden,
    DelegationDisallowed,
    UntrustedContextDisallowed,
    ToolsetDisabled {
        toolset: String,
    },
    ToolsetNotEnabled {
        entry_toolsets: BTreeSet<String>,
    },
    ScopeLevelNotAllowed {
        required: ScopeLevel,
    },
    OriginNotAllowed {
        active: Option<String>,
        allowed: BTreeSet<String>,
    },
    MissingCapabilities {
        missing: BTreeSet<Capability>,
    },
    RiskLevelExceeded {
        required: RiskLevel,
        max_allowed: RiskLevel,
    },
    ApprovalRequired {
        policy: ApprovalPolicy,
    },
    ElevatedConfirmationRequired,
    ConsentExpired {
        grant_id: String,
    },
    ConsentNotYetValid {
        grant_id: String,
    },
    ConsentVersionMismatch {
        expected: String,
        actual: String,
    },
    ConsentHashMismatch {
        expected: String,
        actual: Option<String>,
    },
    ConsentCapabilitiesInsufficient {
        missing: BTreeSet<Capability>,
    },
}
