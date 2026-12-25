//! Paperclip Coordination by Voice for BurnOS 2.0.
//!
//! Coordinates persistent named agents, roles and capabilities, per-agent and
//! global token/USD budgets, dependency DAG scheduling, and exclusive fenced
//! task leases — persisted cleanly to JSON and controlled by concise spoken
//! commands without a heavy dashboard UI.
#![forbid(unsafe_code)]

pub mod budget;
pub mod dag;
#[cfg(test)]
mod tests;

pub use budget::{
    BudgetAccount, BudgetAlert, BudgetError, BudgetLedger, BudgetLimit, BudgetMetric, BudgetScope,
    BudgetStatus, BudgetSummary, BudgetUsage, DEFAULT_SOFT_WARN_PERCENT, SpendReceipt,
    format_tokens, format_usd_cents, spoken_usd_cents,
};
pub use dag::{
    DEFAULT_LEASE_TTL_SECS, DEFAULT_MAX_ATTEMPTS, DagError, Lease, NewWorkItem, Priority,
    ReclaimedLease, WorkDag, WorkItem, WorkItemId, WorkStatus,
};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Current on-disk JSON schema version.
pub const SCHEMA_VERSION: u32 = 1;

const STATE_FILE_NAME: &str = "paperclip_state.json";

/// Current Unix timestamp in seconds for live callers.
///
/// Core coordinator operations take an explicit `now: u64` parameter so tests
/// and replays remain deterministic.
pub fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Canonicalizes a spoken or display agent name into a stable lowercase identifier.
pub fn normalize_agent_id(raw: &str) -> Result<String, CoordinatorError> {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty()
        || slug.len() > 48
        || matches!(
            slug.as_str(),
            "all" | "global" | "total" | "team" | "coordinator" | "none" | "agent" | "task"
        )
    {
        return Err(CoordinatorError::InvalidAgentName(raw.trim().to_owned()));
    }
    Ok(slug)
}

/// Functional role assigned to a persistent agent.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Architect,
    Engineer,
    Researcher,
    Reviewer,
    Operator,
    Writer,
    Custom(String),
}

impl AgentRole {
    /// Parses a natural spoken or written role name into a typed [`AgentRole`].
    pub fn parse(raw: &str) -> Self {
        let cleaned = raw
            .trim()
            .to_ascii_lowercase()
            .trim_start_matches("a ")
            .trim_start_matches("an ")
            .trim()
            .to_owned();
        match cleaned.as_str() {
            "architect" | "planner" | "lead" | "tech lead" | "designer" => Self::Architect,
            "engineer" | "developer" | "dev" | "coder" | "programmer" | "builder" => Self::Engineer,
            "researcher" | "research" | "analyst" | "investigator" | "scout" => Self::Researcher,
            "reviewer" | "auditor" | "qa" | "tester" | "verifier" => Self::Reviewer,
            "operator" | "ops" | "devops" | "sre" | "runner" => Self::Operator,
            "writer" | "editor" | "docs" | "documenter" | "scribe" => Self::Writer,
            _ => Self::Custom(cleaned),
        }
    }

    /// Returns `Some(role)` only for recognized built-in role aliases.
    pub fn parse_known(raw: &str) -> Option<Self> {
        match Self::parse(raw) {
            Self::Custom(_) => None,
            known => Some(known),
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Architect => "architect",
            Self::Engineer => "engineer",
            Self::Researcher => "researcher",
            Self::Reviewer => "reviewer",
            Self::Operator => "operator",
            Self::Writer => "writer",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Baseline capabilities granted automatically when an agent is registered in this role.
    pub fn default_capabilities(&self) -> Vec<String> {
        let defaults: &[&str] = match self {
            Self::Architect => &["design", "plan", "review"],
            Self::Engineer => &["code", "debug", "test"],
            Self::Researcher => &["read", "search", "summarize"],
            Self::Reviewer => &["audit", "review", "test"],
            Self::Operator => &["deploy", "monitor", "terminal"],
            Self::Writer => &["docs", "edit", "write"],
            Self::Custom(_) => &[],
        };
        defaults.iter().map(|s| (*s).to_owned()).collect()
    }
}

impl fmt::Display for AgentRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Availability state of a persistent agent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    #[default]
    Active,
    Paused,
    Retired,
}

impl AgentState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Retired => "retired",
        }
    }
}

impl fmt::Display for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A durable named worker with a role, capabilities, and execution counters.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersistentAgent {
    pub id: String,
    pub name: String,
    pub role: AgentRole,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub state: AgentState,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub completed_tasks: u64,
    #[serde(default)]
    pub failed_tasks: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

impl PersistentAgent {
    pub fn is_active(&self) -> bool {
        self.state == AgentState::Active
    }

    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities
            .iter()
            .any(|have| have.eq_ignore_ascii_case(cap.trim()))
    }

    pub fn has_all_capabilities(&self, required: &[String]) -> bool {
        required.iter().all(|req| self.has_capability(req))
    }
}

/// Successful task checkout pairing the acquired lease with any active budget warnings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutOutcome {
    pub lease: Lease,
    pub task_title: String,
    pub budget_alerts: Vec<BudgetAlert>,
}

/// Errors produced by coordinator persistence, agent lifecycle, budgets, or DAG rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoordinatorError {
    AgentAlreadyExists(String),
    AgentNotFound(String),
    InvalidAgentName(String),
    AgentNotActive { agent_id: String, state: AgentState },
    Budget(BudgetError),
    Dag(DagError),
    Storage(String),
    UnsupportedSchemaVersion { found: u32, expected: u32 },
}

impl From<BudgetError> for CoordinatorError {
    fn from(value: BudgetError) -> Self {
        Self::Budget(value)
    }
}

impl From<DagError> for CoordinatorError {
    fn from(value: DagError) -> Self {
        Self::Dag(value)
    }
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AgentAlreadyExists(id) => write!(f, "agent {id} already exists"),
            Self::AgentNotFound(name) => write!(f, "agent {name} was not found"),
            Self::InvalidAgentName(name) => write!(f, "invalid agent name '{name}'"),
            Self::AgentNotActive { agent_id, state } => {
                write!(f, "agent {agent_id} is {state} and cannot take work")
            }
            Self::Budget(err) => write!(f, "{err}"),
            Self::Dag(err) => write!(f, "{err}"),
            Self::Storage(reason) => write!(f, "storage error: {reason}"),
            Self::UnsupportedSchemaVersion { found, expected } => write!(
                f,
                "unsupported paperclip state version {found} (expected {expected})"
            ),
        }
    }
}

impl std::error::Error for CoordinatorError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CoordinatorState {
    schema_version: u32,
    #[serde(default)]
    agents: BTreeMap<String, PersistentAgent>,
    #[serde(default)]
    budgets: BudgetLedger,
    #[serde(default)]
    dag: WorkDag,
}

impl CoordinatorState {
    fn new(global_budget: BudgetLimit, default_lease_ttl_secs: u64) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            agents: BTreeMap::new(),
            budgets: BudgetLedger::new(global_budget),
            dag: WorkDag::new(default_lease_ttl_secs),
        }
    }
}

/// Central Paperclip coordinator owning persistent agents, budgets, and the work DAG.
#[derive(Clone, Debug)]
pub struct Coordinator {
    storage_dir: Option<PathBuf>,
    state: CoordinatorState,
}

impl Coordinator {
    /// Opens or initializes a persisted coordinator inside `dir`.
    ///
    /// Existing JSON state is loaded and validated (including schema version and
    /// DAG acyclicity). Mutations are persisted atomically on each write.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, CoordinatorError> {
        Self::open_with_defaults(dir, BudgetLimit::unlimited(), DEFAULT_LEASE_TTL_SECS)
    }

    /// Opens or initializes a persisted coordinator with explicit defaults for a new store.
    pub fn open_with_defaults(
        dir: impl AsRef<Path>,
        global_budget: BudgetLimit,
        default_lease_ttl_secs: u64,
    ) -> Result<Self, CoordinatorError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir).map_err(|e| {
            CoordinatorError::Storage(format!("failed to create {}: {e}", dir.display()))
        })?;
        let state_path = dir.join(STATE_FILE_NAME);
        if state_path.is_symlink() {
            return Err(CoordinatorError::Storage(format!(
                "refusing to open symlinked state file {}",
                state_path.display()
            )));
        }
        let state = if state_path.exists() {
            let raw = fs::read_to_string(&state_path).map_err(|e| {
                CoordinatorError::Storage(format!("failed to read {}: {e}", state_path.display()))
            })?;
            if raw.trim().is_empty() {
                CoordinatorState::new(global_budget, default_lease_ttl_secs)
            } else {
                let mut loaded: CoordinatorState = serde_json::from_str(&raw).map_err(|e| {
                    CoordinatorError::Storage(format!(
                        "failed to parse {}: {e}",
                        state_path.display()
                    ))
                })?;
                if loaded.schema_version != SCHEMA_VERSION {
                    return Err(CoordinatorError::UnsupportedSchemaVersion {
                        found: loaded.schema_version,
                        expected: SCHEMA_VERSION,
                    });
                }
                loaded.dag.validate()?;
                for id in loaded.agents.keys() {
                    loaded.budgets.ensure_agent(id, BudgetLimit::unlimited());
                }
                loaded
            }
        } else {
            CoordinatorState::new(global_budget, default_lease_ttl_secs)
        };
        Ok(Self {
            storage_dir: Some(dir),
            state,
        })
    }

    /// Creates an ephemeral in-memory coordinator without disk persistence.
    pub fn in_memory() -> Self {
        Self::in_memory_with_defaults(BudgetLimit::unlimited(), DEFAULT_LEASE_TTL_SECS)
    }

    /// Creates an ephemeral in-memory coordinator with explicit defaults.
    pub fn in_memory_with_defaults(
        global_budget: BudgetLimit,
        default_lease_ttl_secs: u64,
    ) -> Self {
        Self {
            storage_dir: None,
            state: CoordinatorState::new(global_budget, default_lease_ttl_secs),
        }
    }

    pub fn storage_dir(&self) -> Option<&Path> {
        self.storage_dir.as_deref()
    }

    pub fn state_path(&self) -> Option<PathBuf> {
        self.storage_dir
            .as_ref()
            .map(|dir| dir.join(STATE_FILE_NAME))
    }

    /// Atomically writes the coordinator state JSON to disk if backed by a directory.
    pub fn save(&self) -> Result<(), CoordinatorError> {
        let Some(path) = self.state_path() else {
            return Ok(());
        };
        if path.is_symlink() {
            return Err(CoordinatorError::Storage(format!(
                "refusing to write symlinked state file {}",
                path.display()
            )));
        }
        let bytes = serde_json::to_vec_pretty(&self.state)
            .map_err(|e| CoordinatorError::Storage(format!("failed to serialize state: {e}")))?;
        atomic_write_json(&path, &bytes)
    }

    /// Registers a new persistent agent with role defaults merged with explicit capabilities.
    pub fn register_agent(
        &mut self,
        name: &str,
        role: AgentRole,
        capabilities: Vec<String>,
        budget: BudgetLimit,
        now: u64,
    ) -> Result<PersistentAgent, CoordinatorError> {
        if crate::privacy::sensitive(name)
            || matches!(&role, AgentRole::Custom(r) if crate::privacy::sensitive(r))
            || capabilities.iter().any(|c| crate::privacy::sensitive(c))
        {
            return Err(CoordinatorError::Storage(
                "refusing to store credentials or secrets in agent registration".to_owned(),
            ));
        }
        let id = normalize_agent_id(name)?;
        if self.state.agents.contains_key(&id) {
            return Err(CoordinatorError::AgentAlreadyExists(id));
        }
        let display_name = format_display_name(name.trim());
        let mut combined_caps = role.default_capabilities();
        combined_caps.extend(capabilities);
        let capabilities = dag::normalize_capabilities(combined_caps);

        let agent = PersistentAgent {
            id: id.clone(),
            name: display_name,
            role,
            capabilities,
            state: AgentState::Active,
            created_at: now,
            updated_at: now,
            completed_tasks: 0,
            failed_tasks: 0,
            notes: String::new(),
        };
        self.state.agents.insert(id.clone(), agent.clone());
        self.state.budgets.set_agent_limit(&id, budget);
        self.save()?;
        Ok(agent)
    }

    /// Resolves an agent by display name or canonical ID (case-insensitive).
    pub fn agent(&self, name_or_id: &str) -> Option<&PersistentAgent> {
        if let Ok(id) = normalize_agent_id(name_or_id)
            && let Some(agent) = self.state.agents.get(&id)
        {
            return Some(agent);
        }
        self.state
            .agents
            .values()
            .find(|a| a.name.eq_ignore_ascii_case(name_or_id.trim()))
    }

    pub fn agents(&self) -> Vec<&PersistentAgent> {
        self.state.agents.values().collect()
    }

    /// Pauses an agent and returns any active leases it held back to the ready queue.
    pub fn pause_agent(
        &mut self,
        name_or_id: &str,
        now: u64,
    ) -> Result<Vec<WorkItemId>, CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let agent = self
            .state
            .agents
            .get_mut(&id)
            .ok_or_else(|| CoordinatorError::AgentNotFound(name_or_id.to_owned()))?;
        if agent.state == AgentState::Retired {
            return Err(CoordinatorError::AgentNotActive {
                agent_id: id,
                state: AgentState::Retired,
            });
        }
        agent.state = AgentState::Paused;
        agent.updated_at = now;
        let released = self.state.dag.release_agent_leases(&id, now);
        self.save()?;
        Ok(released)
    }

    /// Resumes a paused agent so it may check out work again.
    pub fn resume_agent(&mut self, name_or_id: &str, now: u64) -> Result<(), CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let agent = self
            .state
            .agents
            .get_mut(&id)
            .ok_or_else(|| CoordinatorError::AgentNotFound(name_or_id.to_owned()))?;
        if agent.state == AgentState::Retired {
            return Err(CoordinatorError::AgentNotActive {
                agent_id: id,
                state: AgentState::Retired,
            });
        }
        agent.state = AgentState::Active;
        agent.updated_at = now;
        self.save()
    }

    /// Permanently retires an agent and returns any active leases back to the ready queue.
    pub fn retire_agent(
        &mut self,
        name_or_id: &str,
        now: u64,
    ) -> Result<Vec<WorkItemId>, CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let agent = self
            .state
            .agents
            .get_mut(&id)
            .ok_or_else(|| CoordinatorError::AgentNotFound(name_or_id.to_owned()))?;
        agent.state = AgentState::Retired;
        agent.updated_at = now;
        let released = self.state.dag.release_agent_leases(&id, now);
        self.save()?;
        Ok(released)
    }

    /// Grants an additional capability tag to an existing persistent agent.
    pub fn add_capability(
        &mut self,
        name_or_id: &str,
        capability: &str,
        now: u64,
    ) -> Result<(), CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let agent = self
            .state
            .agents
            .get_mut(&id)
            .ok_or_else(|| CoordinatorError::AgentNotFound(name_or_id.to_owned()))?;
        agent.capabilities.push(capability.to_owned());
        agent.capabilities = dag::normalize_capabilities(agent.capabilities.iter());
        agent.updated_at = now;
        self.save()
    }

    pub fn budgets(&self) -> &BudgetLedger {
        &self.state.budgets
    }

    pub fn set_global_budget(&mut self, limit: BudgetLimit) -> Result<(), CoordinatorError> {
        self.state.budgets.set_global_limit(limit);
        self.save()
    }

    pub fn update_global_caps(
        &mut self,
        max_tokens: Option<u64>,
        max_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, CoordinatorError> {
        if max_tokens.is_none() && max_usd_cents.is_none() {
            return Err(BudgetError::InvalidLimit {
                reason: "specify a token or dollar cap".to_owned(),
            }
            .into());
        }
        self.state
            .budgets
            .update_global_caps(max_tokens, max_usd_cents);
        let updated = self.state.budgets.global.limit;
        self.save()?;
        Ok(updated)
    }

    pub fn set_agent_budget(
        &mut self,
        name_or_id: &str,
        limit: BudgetLimit,
    ) -> Result<(), CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        self.state.budgets.set_agent_limit(&id, limit);
        self.save()
    }

    pub fn update_agent_caps(
        &mut self,
        name_or_id: &str,
        max_tokens: Option<u64>,
        max_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, CoordinatorError> {
        if max_tokens.is_none() && max_usd_cents.is_none() {
            return Err(BudgetError::InvalidLimit {
                reason: "specify a token or dollar cap".to_owned(),
            }
            .into());
        }
        let id = self.resolve_agent_id(name_or_id)?;
        self.state
            .budgets
            .update_agent_caps(&id, max_tokens, max_usd_cents);
        let updated = self.state.budgets.agent(&id).expect("agent budget").limit;
        self.save()?;
        Ok(updated)
    }

    pub fn raise_global_budget(
        &mut self,
        add_tokens: Option<u64>,
        add_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, CoordinatorError> {
        let updated = self
            .state
            .budgets
            .raise_global_limit(add_tokens, add_usd_cents)?;
        self.save()?;
        Ok(updated)
    }

    pub fn raise_agent_budget(
        &mut self,
        name_or_id: &str,
        add_tokens: Option<u64>,
        add_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let updated = self
            .state
            .budgets
            .raise_agent_limit(&id, add_tokens, add_usd_cents)?;
        self.save()?;
        Ok(updated)
    }

    /// Records strict spend against an agent and the global ledger.
    ///
    /// Fails atomically if either cap would be exceeded or is already hard-capped.
    pub fn record_spend(
        &mut self,
        name_or_id: &str,
        tokens: u64,
        usd_cents: u64,
    ) -> Result<SpendReceipt, CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let receipt = self.state.budgets.record_spend(&id, tokens, usd_cents)?;
        self.save()?;
        Ok(receipt)
    }

    /// Records post-hoc metered spend, locking the affected scope if it reached/exceeded cap.
    pub fn record_metered_spend(
        &mut self,
        name_or_id: &str,
        tokens: u64,
        usd_cents: u64,
    ) -> Result<SpendReceipt, CoordinatorError> {
        let id = self.resolve_agent_id(name_or_id)?;
        let receipt = self
            .state
            .budgets
            .record_metered_spend(&id, tokens, usd_cents)?;
        self.save()?;
        Ok(receipt)
    }

    pub fn dag(&self) -> &WorkDag {
        &self.state.dag
    }

    /// Adds a work item to the DAG, resolving any `assigned_agent` against registered agents.
    pub fn add_task(
        &mut self,
        mut spec: NewWorkItem,
        now: u64,
    ) -> Result<WorkItem, CoordinatorError> {
        if crate::privacy::sensitive(&spec.title)
            || crate::privacy::sensitive(&spec.description)
            || spec
                .required_capabilities
                .iter()
                .any(|c| crate::privacy::sensitive(c))
            || spec
                .assigned_agent
                .as_deref()
                .is_some_and(crate::privacy::sensitive)
        {
            return Err(CoordinatorError::Storage(
                "refusing to store credentials or secrets in task".to_owned(),
            ));
        }
        if let Some(ref assigned) = spec.assigned_agent {
            let id = self.resolve_agent_id(assigned)?;
            spec.assigned_agent = Some(id);
        }
        let item = self.state.dag.add_item(spec, now)?;
        self.save()?;
        Ok(item)
    }

    pub fn add_dependency(
        &mut self,
        item_id: WorkItemId,
        depends_on: WorkItemId,
        now: u64,
    ) -> Result<(), CoordinatorError> {
        self.state.dag.add_dependency(item_id, depends_on, now)?;
        self.save()
    }

    pub fn remove_dependency(
        &mut self,
        item_id: WorkItemId,
        depends_on: WorkItemId,
        now: u64,
    ) -> Result<bool, CoordinatorError> {
        let unlocked = self
            .state
            .dag
            .remove_dependency(item_id, depends_on, now)?;
        self.save()?;
        Ok(unlocked)
    }

    pub fn assign_task(
        &mut self,
        item_id: WorkItemId,
        agent: Option<&str>,
        now: u64,
    ) -> Result<(), CoordinatorError> {
        let resolved = match agent {
            Some(name) => Some(self.resolve_agent_id(name)?),
            None => None,
        };
        self.state.dag.assign(item_id, resolved, now)?;
        self.save()
    }

    /// Atomically checks out a specific ready task for an active agent after verifying
    /// both global and per-agent budgets, role, and capabilities.
    pub fn checkout(
        &mut self,
        agent_name_or_id: &str,
        item_id: WorkItemId,
        ttl_secs: Option<u64>,
        now: u64,
    ) -> Result<CheckoutOutcome, CoordinatorError> {
        let agent = self.require_active_agent(agent_name_or_id)?;
        let budget_alerts = self.state.budgets.check_checkout(&agent.id)?;
        let lease = self.state.dag.checkout(
            item_id,
            &agent.id,
            Some(&agent.role),
            &agent.capabilities,
            ttl_secs,
            now,
        )?;
        let task_title = self
            .state
            .dag
            .item(item_id)
            .map(|i| i.title.clone())
            .unwrap_or_default();
        self.save()?;
        Ok(CheckoutOutcome {
            lease,
            task_title,
            budget_alerts,
        })
    }

    /// Atomically checks out the highest-priority eligible ready task for an active agent.
    pub fn checkout_next(
        &mut self,
        agent_name_or_id: &str,
        ttl_secs: Option<u64>,
        now: u64,
    ) -> Result<Option<CheckoutOutcome>, CoordinatorError> {
        let agent = self.require_active_agent(agent_name_or_id)?;
        let budget_alerts = self.state.budgets.check_checkout(&agent.id)?;
        let Some(lease) = self.state.dag.checkout_next(
            &agent.id,
            Some(&agent.role),
            &agent.capabilities,
            ttl_secs,
            now,
        )?
        else {
            return Ok(None);
        };
        let task_title = self
            .state
            .dag
            .item(lease.work_item_id)
            .map(|i| i.title.clone())
            .unwrap_or_default();
        self.save()?;
        Ok(Some(CheckoutOutcome {
            lease,
            task_title,
            budget_alerts,
        }))
    }

    /// Renews an active lease with strict fencing-token and clock verification.
    pub fn heartbeat(
        &mut self,
        agent_name_or_id: &str,
        item_id: WorkItemId,
        lease_id: u64,
        extend_ttl_secs: Option<u64>,
        now: u64,
    ) -> Result<Lease, CoordinatorError> {
        let id = self.resolve_agent_id(agent_name_or_id)?;
        let lease = self
            .state
            .dag
            .heartbeat(item_id, &id, lease_id, extend_ttl_secs, now)?;
        self.save()?;
        Ok(lease)
    }

    /// Completes a leased task, increments the agent's completion count, and unlocks
    /// any newly satisfied downstream dependents.
    pub fn complete(
        &mut self,
        agent_name_or_id: &str,
        item_id: WorkItemId,
        lease_id: u64,
        output: impl Into<String>,
        now: u64,
    ) -> Result<Vec<WorkItemId>, CoordinatorError> {
        let id = self.resolve_agent_id(agent_name_or_id)?;
        let raw_output = output.into();
        let safe_output = if crate::privacy::sensitive(&raw_output) {
            "[redacted sensitive detail]".to_owned()
        } else {
            raw_output
        };
        let unlocked = self
            .state
            .dag
            .complete(item_id, &id, lease_id, safe_output, now)?;
        if let Some(agent) = self.state.agents.get_mut(&id) {
            agent.completed_tasks = agent.completed_tasks.saturating_add(1);
            agent.updated_at = now;
        }
        self.save()?;
        Ok(unlocked)
    }

    /// Fails a leased task attempt (requeuing if retryable and attempts remain).
    pub fn fail(
        &mut self,
        agent_name_or_id: &str,
        item_id: WorkItemId,
        lease_id: u64,
        error: impl Into<String>,
        retryable: bool,
        now: u64,
    ) -> Result<WorkStatus, CoordinatorError> {
        let id = self.resolve_agent_id(agent_name_or_id)?;
        let raw_error = error.into();
        let safe_error = if crate::privacy::sensitive(&raw_error) {
            "[redacted sensitive detail]".to_owned()
        } else {
            raw_error
        };
        let status = self
            .state
            .dag
            .fail(item_id, &id, lease_id, safe_error, retryable, now)?;
        if let Some(agent) = self.state.agents.get_mut(&id) {
            agent.failed_tasks = agent.failed_tasks.saturating_add(1);
            agent.updated_at = now;
        }
        self.save()?;
        Ok(status)
    }

    /// Reclaims all leases expired at or before `now`.
    pub fn reclaim_expired_leases(
        &mut self,
        now: u64,
    ) -> Result<Vec<ReclaimedLease>, CoordinatorError> {
        let reclaimed = self.state.dag.reclaim_expired_leases(now);
        if !reclaimed.is_empty() {
            self.save()?;
        }
        Ok(reclaimed)
    }

    pub fn cancel_task(&mut self, item_id: WorkItemId, now: u64) -> Result<(), CoordinatorError> {
        self.state.dag.cancel(item_id, now)?;
        self.save()
    }

    pub fn reopen_task(
        &mut self,
        item_id: WorkItemId,
        now: u64,
    ) -> Result<WorkStatus, CoordinatorError> {
        let status = self.state.dag.reopen(item_id, now)?;
        self.save()?;
        Ok(status)
    }

    pub fn ready_tasks(&self) -> Vec<&WorkItem> {
        self.state.dag.ready_queue()
    }

    pub fn topological_order(&self) -> Result<Vec<WorkItemId>, CoordinatorError> {
        Ok(self.state.dag.topological_order()?)
    }

    /// Parses and executes a spoken coordination command in one call.
    ///
    /// Returns `None` when the utterance is not a Paperclip coordination command
    /// so the foreground voice router can handle it normally.
    pub fn handle_voice(&mut self, utterance: &str, now: u64) -> Option<PaperclipReply> {
        let known: Vec<&str> = self
            .state
            .agents
            .values()
            .flat_map(|a| [a.id.as_str(), a.name.as_str()])
            .collect();
        let cmd = parse_voice_command_with_agents(utterance, &known)?;
        Some(self.execute(cmd, now))
    }

    /// Executes a structured [`PaperclipCommand`] and formats a concise spoken reply
    /// plus an optional compact card summary.
    pub fn execute(&mut self, cmd: PaperclipCommand, now: u64) -> PaperclipReply {
        match cmd {
            PaperclipCommand::Overview => self.reply_overview(now),
            PaperclipCommand::CreateAgent {
                name,
                role,
                capabilities,
                max_tokens,
                max_usd_cents,
            } => {
                let limit = BudgetLimit::new(max_tokens, max_usd_cents);
                match self.register_agent(&name, role, capabilities, limit, now) {
                    Ok(agent) => {
                        let budget_phrase = describe_limit_spoken(&limit);
                        let spoken = if limit.is_unlimited() {
                            format!("Created {} as {}.", agent.name, agent.role)
                        } else {
                            format!(
                                "Created {} as {} with budget {}.",
                                agent.name, agent.role, budget_phrase
                            )
                        };
                        let mut lines = vec![
                            format!("Role: {}", agent.role),
                            format!("Capabilities: {}", agent.capabilities.join(", ")),
                        ];
                        if !limit.is_unlimited() {
                            lines.push(format!("Budget: {}", describe_limit_compact(&limit)));
                        }
                        PaperclipReply::ok_with_card(
                            spoken,
                            CompactCard {
                                title: format!("Agent {}", agent.name),
                                subtitle: Some("Active".to_owned()),
                                lines,
                            },
                        )
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::ListAgents { active_only } => self.reply_list_agents(active_only),
            PaperclipCommand::AgentStatus { agent } => self.reply_agent_status(&agent, now),
            PaperclipCommand::PauseAgent { agent } => match self.pause_agent(&agent, now) {
                Ok(released) => {
                    let display = self.display_name_for(&agent);
                    let spoken = if released.is_empty() {
                        format!("Paused {display}.")
                    } else {
                        format!(
                            "Paused {display} and returned {} to ready.",
                            format_task_list(&released)
                        )
                    };
                    PaperclipReply::ok(spoken)
                }
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::ResumeAgent { agent } => match self.resume_agent(&agent, now) {
                Ok(()) => {
                    let display = self.display_name_for(&agent);
                    PaperclipReply::ok(format!("Resumed {display}."))
                }
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::RetireAgent { agent } => match self.retire_agent(&agent, now) {
                Ok(released) => {
                    let display = self.display_name_for(&agent);
                    let spoken = if released.is_empty() {
                        format!("Retired {display}.")
                    } else {
                        format!(
                            "Retired {display} and released {}.",
                            format_task_list(&released)
                        )
                    };
                    PaperclipReply::ok(spoken)
                }
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::BudgetStatus { agent } => self.reply_budget_status(agent.as_deref()),
            PaperclipCommand::SetBudget {
                agent,
                max_tokens,
                max_usd_cents,
            } => match agent {
                None => match self.update_global_caps(max_tokens, max_usd_cents) {
                    Ok(limit) => PaperclipReply::ok(format!(
                        "Global budget set to {}.",
                        describe_limit_spoken(&limit)
                    )),
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                },
                Some(name) => match self.update_agent_caps(&name, max_tokens, max_usd_cents) {
                    Ok(limit) => {
                        let display = self.display_name_for(&name);
                        PaperclipReply::ok(format!(
                            "{display} budget set to {}.",
                            describe_limit_spoken(&limit)
                        ))
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                },
            },
            PaperclipCommand::RaiseBudget {
                agent,
                add_tokens,
                add_usd_cents,
            } => match agent {
                None => match self.raise_global_budget(add_tokens, add_usd_cents) {
                    Ok(limit) => PaperclipReply::ok(format!(
                        "Raised global budget to {}.",
                        describe_limit_spoken(&limit)
                    )),
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                },
                Some(name) => match self.raise_agent_budget(&name, add_tokens, add_usd_cents) {
                    Ok(limit) => {
                        let display = self.display_name_for(&name);
                        PaperclipReply::ok(format!(
                            "Raised {display} budget to {}.",
                            describe_limit_spoken(&limit)
                        ))
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                },
            },
            PaperclipCommand::AddTask {
                title,
                depends_on,
                assigned_agent,
                required_role,
                priority,
            } => {
                let mut spec = NewWorkItem::new(title)
                    .with_priority(priority)
                    .with_depends_on(depends_on);
                if let Some(role) = required_role {
                    spec = spec.with_required_role(role);
                }
                if let Some(agent) = assigned_agent {
                    spec = spec.with_assigned_agent(agent);
                }
                match self.add_task(spec, now) {
                    Ok(item) => {
                        let spoken = if item.depends_on.is_empty() {
                            format!(
                                "Added task {}: {}. It is ready.",
                                item.id, item.title
                            )
                        } else {
                            format!(
                                "Added task {}: {}, waiting on {}.",
                                item.id,
                                item.title,
                                format_task_list(&item.depends_on)
                            )
                        };
                        let mut lines = vec![format!("Status: {}", item.status)];
                        if !item.depends_on.is_empty() {
                            lines.push(format!("Depends on: {}", format_task_list(&item.depends_on)));
                        }
                        if let Some(role) = &item.required_role {
                            lines.push(format!("Role: {role}"));
                        }
                        if let Some(agent_id) = &item.assigned_agent {
                            lines.push(format!("Assigned: {agent_id}"));
                        }
                        PaperclipReply::ok_with_card(
                            spoken,
                            CompactCard {
                                title: format!("Task {}: {}", item.id, item.title),
                                subtitle: Some(format!("{} priority", item.priority)),
                                lines,
                            },
                        )
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::AddDependency {
                task_id,
                depends_on,
            } => match self.add_dependency(task_id, depends_on, now) {
                Ok(()) => PaperclipReply::ok(format!(
                    "Task {task_id} now depends on task {depends_on}."
                )),
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::RemoveDependency {
                task_id,
                depends_on,
            } => match self.remove_dependency(task_id, depends_on, now) {
                Ok(true) => PaperclipReply::ok(format!(
                    "Removed dependency on task {depends_on}. Task {task_id} is now ready."
                )),
                Ok(false) => PaperclipReply::ok(format!(
                    "Updated dependencies for task {task_id}."
                )),
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::AssignTask { task_id, agent } => {
                match self.assign_task(task_id, agent.as_deref(), now) {
                    Ok(()) => match agent {
                        Some(name) => {
                            let display = self.display_name_for(&name);
                            PaperclipReply::ok(format!("Assigned task {task_id} to {display}."))
                        }
                        None => PaperclipReply::ok(format!("Cleared assignment for task {task_id}.")),
                    },
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::TaskStatus { task_id } => self.reply_task_status(task_id, now),
            PaperclipCommand::ListTasks { filter } => self.reply_list_tasks(filter, now),
            PaperclipCommand::CheckoutTask { agent, task_id } => {
                let resolved_agent = if agent.trim().is_empty() {
                    let active: Vec<&PersistentAgent> = self
                        .state
                        .agents
                        .values()
                        .filter(|a| a.is_active())
                        .collect();
                    if active.len() == 1 {
                        active[0].id.clone()
                    } else {
                        let what = match task_id {
                            Some(id) => format!("task {id}"),
                            None => "the next task".to_owned(),
                        };
                        return PaperclipReply::err(format!("Which agent should check out {what}?"));
                    }
                } else {
                    agent
                };
                let outcome = match task_id {
                    Some(id) => self.checkout(&resolved_agent, id, None, now).map(Some),
                    None => self.checkout_next(&resolved_agent, None, now),
                };
                match outcome {
                    Ok(Some(out)) => {
                        let display = self.display_name_for(&resolved_agent);
                        let mut spoken = format!(
                            "{display} checked out task {}: {}.",
                            out.lease.work_item_id, out.task_title
                        );
                        if let Some(first_warn) = out.budget_alerts.first() {
                            spoken.push(' ');
                            spoken.push_str(&first_warn.spoken());
                        }
                        let mut reply = PaperclipReply::ok_with_card(
                            spoken,
                            CompactCard {
                                title: format!("Lease #{}", out.lease.lease_id),
                                subtitle: Some(format!("{display} • task {}", out.lease.work_item_id)),
                                lines: vec![
                                    out.task_title,
                                    format!("Expires in {} seconds", out.lease.remaining_secs(now)),
                                ],
                            },
                        );
                        reply.warnings = out.budget_alerts;
                        reply
                    }
                    Ok(None) => {
                        let display = self.display_name_for(&resolved_agent);
                        PaperclipReply::ok(format!("No ready tasks are available for {display}."))
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::HeartbeatLease {
                agent,
                task_id,
                extend_ttl_secs,
            } => {
                let Some(item) = self.state.dag.item(task_id) else {
                    return PaperclipReply::err(format!("Task {task_id} was not found."));
                };
                let Some(lease) = item.lease.clone() else {
                    return PaperclipReply::err(format!(
                        "Task {task_id} is {} and has no active lease.",
                        item.status
                    ));
                };
                match self.heartbeat(&agent, task_id, lease.lease_id, extend_ttl_secs, now) {
                    Ok(updated) => {
                        let display = self.display_name_for(&agent);
                        PaperclipReply::ok(format!(
                            "Renewed {display}'s lease on task {task_id} for {} seconds.",
                            updated.remaining_secs(now)
                        ))
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::CompleteTask {
                task_id,
                agent,
                output,
            } => {
                let Some(item) = self.state.dag.item(task_id) else {
                    return PaperclipReply::err(format!("Task {task_id} was not found."));
                };
                let Some(lease) = item.lease.clone() else {
                    return PaperclipReply::err(format!(
                        "Task {task_id} is {} and has not been checked out.",
                        item.status
                    ));
                };
                let holder = match agent {
                    Some(name) => name,
                    None => lease.agent_id.clone(),
                };
                let summary = output.unwrap_or_else(|| "Completed by voice".to_owned());
                match self.complete(&holder, task_id, lease.lease_id, summary, now) {
                    Ok(unlocked) => {
                        let display = self.display_name_for(&holder);
                        let spoken = if unlocked.is_empty() {
                            format!("Completed task {task_id} for {display}.")
                        } else {
                            format!(
                                "Completed task {task_id} for {display}. Unlocked {}.",
                                format_task_list(&unlocked)
                            )
                        };
                        PaperclipReply::ok(spoken)
                    }
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::FailTask {
                task_id,
                agent,
                reason,
                retryable,
            } => {
                let Some(item) = self.state.dag.item(task_id) else {
                    return PaperclipReply::err(format!("Task {task_id} was not found."));
                };
                let Some(lease) = item.lease.clone() else {
                    return PaperclipReply::err(format!(
                        "Task {task_id} is {} and has no active lease.",
                        item.status
                    ));
                };
                let holder = match agent {
                    Some(name) => name,
                    None => lease.agent_id.clone(),
                };
                match self.fail(&holder, task_id, lease.lease_id, reason, retryable, now) {
                    Ok(WorkStatus::Ready) => PaperclipReply::ok(format!(
                        "Marked task {task_id} failed and returned it to the ready queue."
                    )),
                    Ok(_) => PaperclipReply::ok(format!("Marked task {task_id} failed.")),
                    Err(err) => PaperclipReply::err(spoken_error(&err)),
                }
            }
            PaperclipCommand::ReclaimLeases => match self.reclaim_expired_leases(now) {
                Ok(reclaimed) if reclaimed.is_empty() => {
                    PaperclipReply::ok("No expired leases to reclaim.")
                }
                Ok(reclaimed) => {
                    let ids: Vec<WorkItemId> =
                        reclaimed.iter().map(|r| r.work_item_id).collect();
                    let lines: Vec<String> = reclaimed
                        .iter()
                        .take(6)
                        .map(|r| {
                            let dest = if r.requeued { "ready" } else { "failed" };
                            format!(
                                "Task {} (from {}) -> {}",
                                r.work_item_id, r.previous_agent_id, dest
                            )
                        })
                        .collect();
                    PaperclipReply::ok_with_card(
                        format!(
                            "Reclaimed {} expired lease(s): {}.",
                            reclaimed.len(),
                            format_task_list(&ids)
                        ),
                        CompactCard {
                            title: "Reclaimed leases".to_owned(),
                            subtitle: Some(format!("{} updated", reclaimed.len())),
                            lines,
                        },
                    )
                }
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::CancelTask { task_id } => match self.cancel_task(task_id, now) {
                Ok(()) => PaperclipReply::ok(format!("Cancelled task {task_id}.")),
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
            PaperclipCommand::ReopenTask { task_id } => match self.reopen_task(task_id, now) {
                Ok(status) => {
                    PaperclipReply::ok(format!("Reopened task {task_id}. It is now {status}."))
                }
                Err(err) => PaperclipReply::err(spoken_error(&err)),
            },
        }
    }

    fn resolve_agent_id(&self, name_or_id: &str) -> Result<String, CoordinatorError> {
        if let Some(agent) = self.agent(name_or_id) {
            return Ok(agent.id.clone());
        }
        Err(CoordinatorError::AgentNotFound(
            name_or_id.trim().to_owned(),
        ))
    }

    fn require_active_agent(&self, name_or_id: &str) -> Result<PersistentAgent, CoordinatorError> {
        let agent = self
            .agent(name_or_id)
            .ok_or_else(|| CoordinatorError::AgentNotFound(name_or_id.trim().to_owned()))?
            .clone();
        if !agent.is_active() {
            return Err(CoordinatorError::AgentNotActive {
                agent_id: agent.id,
                state: agent.state,
            });
        }
        Ok(agent)
    }

    fn display_name_for(&self, name_or_id: &str) -> String {
        self.agent(name_or_id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| format_display_name(name_or_id))
    }

    fn reply_overview(&self, now: u64) -> PaperclipReply {
        let active_agents = self
            .state
            .agents
            .values()
            .filter(|a| a.is_active())
            .count();
        let total_agents = self.state.agents.len();
        let ready = self.state.dag.ready_queue().len();
        let leased = self.state.dag.active_leases().len();
        let blocked = self
            .state
            .dag
            .items()
            .filter(|i| i.status == WorkStatus::Blocked)
            .count();
        let done = self
            .state
            .dag
            .items()
            .filter(|i| i.status == WorkStatus::Completed)
            .count();
        let expired = self
            .state
            .dag
            .active_leases()
            .into_iter()
            .filter(|l| l.is_expired(now))
            .count();
        let budget = self.state.budgets.summary();
        let mut spoken = format!(
            "{active_agents} of {total_agents} agents active. {ready} ready, {leased} leased, {blocked} blocked, {done} completed."
        );
        if expired > 0 {
            spoken.push_str(&format!(" {expired} lease(s) expired."));
        }
        if !budget.blocked_agents.is_empty() || budget.global_status == BudgetStatus::HardCapped {
            spoken.push_str(" Budget cap reached.");
        }
        let mut lines = vec![
            format!("Agents: {active_agents} active / {total_agents} total"),
            format!("Tasks: {ready} ready, {leased} leased, {blocked} blocked, {done} done"),
            format!(
                "Global spend: {} • {} tokens",
                format_usd_cents(budget.global_usage.usd_cents),
                format_tokens(budget.global_usage.tokens)
            ),
        ];
        if expired > 0 {
            lines.push(format!("Expired leases: {expired}"));
        }
        let warnings = self
            .state
            .budgets
            .global
            .active_alerts(&BudgetScope::Global);
        let mut reply = PaperclipReply::ok_with_card(
            spoken,
            CompactCard {
                title: "Paperclip status".to_owned(),
                subtitle: None,
                lines,
            },
        );
        reply.warnings = warnings;
        reply
    }

    fn reply_list_agents(&self, active_only: bool) -> PaperclipReply {
        let agents: Vec<&PersistentAgent> = self
            .state
            .agents
            .values()
            .filter(|a| !active_only || a.is_active())
            .collect();
        if agents.is_empty() {
            let msg = if active_only {
                "No active persistent agents."
            } else {
                "No persistent agents yet. Say hire agent Atlas as engineer to add one."
            };
            return PaperclipReply::ok(msg);
        }
        let names: Vec<String> = agents
            .iter()
            .take(5)
            .map(|a| format!("{} ({})", a.name, a.role))
            .collect();
        let suffix = if agents.len() > 5 {
            format!(" and {} more", agents.len() - 5)
        } else {
            String::new()
        };
        let spoken = format!(
            "{} agent{}: {}{}.",
            agents.len(),
            if agents.len() == 1 { "" } else { "s" },
            names.join(", "),
            suffix
        );
        let lines = agents
            .iter()
            .take(6)
            .map(|a| {
                let status = self
                    .state
                    .budgets
                    .agent(&a.id)
                    .map(|b| match b.status() {
                        BudgetStatus::Ok => "ok",
                        BudgetStatus::SoftWarning => "80%+ budget",
                        BudgetStatus::HardCapped => "capped",
                    })
                    .unwrap_or("ok");
                format!("{} • {} • {} • budget {}", a.name, a.role, a.state, status)
            })
            .collect();
        PaperclipReply::ok_with_card(
            spoken,
            CompactCard {
                title: if active_only {
                    "Active agents".to_owned()
                } else {
                    "Persistent agents".to_owned()
                },
                subtitle: Some(format!("{} total", agents.len())),
                lines,
            },
        )
    }

    fn reply_agent_status(&self, name_or_id: &str, now: u64) -> PaperclipReply {
        let Some(agent) = self.agent(name_or_id) else {
            return PaperclipReply::err(format!("Agent {} was not found.", name_or_id.trim()));
        };
        let leases: Vec<&Lease> = self
            .state
            .dag
            .active_leases()
            .into_iter()
            .filter(|l| l.agent_id == agent.id)
            .collect();
        let acct = self.state.budgets.agent(&agent.id);
        let budget_note = acct
            .map(|a| match a.status() {
                BudgetStatus::HardCapped => "Budget hard-capped.".to_owned(),
                BudgetStatus::SoftWarning => "Budget above warning threshold.".to_owned(),
                BudgetStatus::Ok => format!(
                    "Spent {} and {} tokens.",
                    spoken_usd_cents(a.usage.usd_cents),
                    format_tokens(a.usage.tokens)
                ),
            })
            .unwrap_or_default();
        let lease_note = if leases.is_empty() {
            "No active tasks.".to_owned()
        } else {
            let ids: Vec<WorkItemId> = leases.iter().map(|l| l.work_item_id).collect();
            format!("Holding {}.", format_task_list(&ids))
        };
        let spoken = format!(
            "{} is {} as {}. {} {}",
            agent.name, agent.state, agent.role, lease_note, budget_note
        );
        let mut lines = vec![
            format!("Role: {} • State: {}", agent.role, agent.state),
            format!(
                "Completed: {} • Failed: {}",
                agent.completed_tasks, agent.failed_tasks
            ),
            format!("Capabilities: {}", agent.capabilities.join(", ")),
        ];
        if let Some(a) = acct {
            lines.push(format!(
                "Spend: {} / {} • {} / {} tokens",
                format_usd_cents(a.usage.usd_cents),
                a.limit
                    .max_usd_cents
                    .map(format_usd_cents)
                    .unwrap_or_else(|| "unlimited".to_owned()),
                format_tokens(a.usage.tokens),
                a.limit
                    .max_tokens
                    .map(format_tokens)
                    .unwrap_or_else(|| "unlimited".to_owned()),
            ));
        }
        for lease in leases.iter().take(2) {
            lines.push(format!(
                "Task {} lease #{} ({}s left)",
                lease.work_item_id,
                lease.lease_id,
                lease.remaining_secs(now)
            ));
        }
        let warnings = acct
            .map(|a| a.active_alerts(&BudgetScope::Agent(agent.id.clone())))
            .unwrap_or_default();
        let mut reply = PaperclipReply::ok_with_card(
            spoken,
            CompactCard {
                title: format!("Agent {}", agent.name),
                subtitle: Some(agent.state.to_string()),
                lines,
            },
        );
        reply.warnings = warnings;
        reply
    }

    fn reply_budget_status(&self, agent: Option<&str>) -> PaperclipReply {
        if let Some(name) = agent {
            let Some(found) = self.agent(name) else {
                return PaperclipReply::err(format!("Agent {} was not found.", name.trim()));
            };
            let acct = self
                .state
                .budgets
                .agent(&found.id)
                .cloned()
                .unwrap_or_default();
            let spoken = describe_account_spoken(&found.name, &acct);
            let warnings = acct.active_alerts(&BudgetScope::Agent(found.id.clone()));
            let mut reply = PaperclipReply::ok_with_card(
                spoken,
                CompactCard {
                    title: format!("{} budget", found.name),
                    subtitle: Some(format!("{:?}", acct.status())),
                    lines: account_card_lines(&acct),
                },
            );
            reply.warnings = warnings;
            return reply;
        }

        let summary = self.state.budgets.summary();
        let mut spoken = describe_account_spoken("Global", &self.state.budgets.global);
        if !self.state.budgets.agents.is_empty() {
            let mut agent_spoken = Vec::new();
            for (id, acct) in self.state.budgets.agents.iter().take(4) {
                let name = self
                    .state
                    .agents
                    .get(id)
                    .map(|a| a.name.as_str())
                    .unwrap_or(id.as_str());
                let detail = match (acct.limit.max_usd_cents, acct.limit.max_tokens) {
                    (Some(usd_cap), Some(tok_cap)) => format!(
                        "{name}: {} of {} and {} of {} tokens",
                        spoken_usd_cents(acct.usage.usd_cents),
                        spoken_usd_cents(usd_cap),
                        format_tokens(acct.usage.tokens),
                        format_tokens(tok_cap)
                    ),
                    (Some(usd_cap), None) => format!(
                        "{name}: {} of {}",
                        spoken_usd_cents(acct.usage.usd_cents),
                        spoken_usd_cents(usd_cap)
                    ),
                    (None, Some(tok_cap)) => format!(
                        "{name}: {} of {} tokens",
                        format_tokens(acct.usage.tokens),
                        format_tokens(tok_cap)
                    ),
                    (None, None) => format!(
                        "{name}: {} and {} tokens",
                        spoken_usd_cents(acct.usage.usd_cents),
                        format_tokens(acct.usage.tokens)
                    ),
                };
                agent_spoken.push(detail);
            }
            spoken.push_str(&format!(" Agents: {}.", agent_spoken.join("; ")));
        }
        if !summary.blocked_agents.is_empty() {
            spoken.push_str(&format!(
                " Blocked agents: {}.",
                summary.blocked_agents.join(", ")
            ));
        } else if !summary.warned_agents.is_empty() {
            spoken.push_str(&format!(
                " Near cap: {}.",
                summary.warned_agents.join(", ")
            ));
        }
        let mut lines = account_card_lines(&self.state.budgets.global);
        for (id, acct) in self.state.budgets.agents.iter().take(4) {
            let name = self
                .state
                .agents
                .get(id)
                .map(|a| a.name.as_str())
                .unwrap_or(id.as_str());
            lines.push(format!(
                "{name}: {} • {} tok",
                format_usd_cents(acct.usage.usd_cents),
                format_tokens(acct.usage.tokens)
            ));
        }
        let warnings = self
            .state
            .budgets
            .global
            .active_alerts(&BudgetScope::Global);
        let mut reply = PaperclipReply::ok_with_card(
            spoken,
            CompactCard {
                title: "Budgets".to_owned(),
                subtitle: None,
                lines,
            },
        );
        reply.warnings = warnings;
        reply
    }

    fn reply_list_tasks(&self, filter: TaskFilter, now: u64) -> PaperclipReply {
        let mut items: Vec<&WorkItem> = match filter {
            TaskFilter::All => self.state.dag.items().collect(),
            TaskFilter::Ready => self.state.dag.ready_queue(),
            TaskFilter::Active => self
                .state
                .dag
                .items()
                .filter(|i| i.status == WorkStatus::Leased)
                .collect(),
            TaskFilter::Blocked => self
                .state
                .dag
                .items()
                .filter(|i| i.status == WorkStatus::Blocked)
                .collect(),
            TaskFilter::Completed => self
                .state
                .dag
                .items()
                .filter(|i| i.status == WorkStatus::Completed)
                .collect(),
            TaskFilter::Failed => self
                .state
                .dag
                .items()
                .filter(|i| i.status == WorkStatus::Failed)
                .collect(),
        };
        if filter != TaskFilter::Ready {
            items.sort_by_key(|i| i.id);
        }
        let label = filter.label();
        if items.is_empty() {
            return PaperclipReply::ok(format!("No {label} tasks."));
        }
        let brief: Vec<String> = items
            .iter()
            .take(4)
            .map(|i| format!("task {} {}", i.id, i.title))
            .collect();
        let extra = if items.len() > 4 {
            format!(" and {} more", items.len() - 4)
        } else {
            String::new()
        };
        let spoken = format!(
            "{} {label} task{}: {}{}.",
            items.len(),
            if items.len() == 1 { "" } else { "s" },
            brief.join("; "),
            extra
        );
        let lines = items
            .iter()
            .take(6)
            .map(|i| match &i.lease {
                Some(lease) => format!(
                    "#{} {} • {} by {} ({}s)",
                    i.id,
                    i.title,
                    i.status,
                    lease.agent_id,
                    lease.remaining_secs(now)
                ),
                None if !i.depends_on.is_empty() => format!(
                    "#{} {} • {} (after {})",
                    i.id,
                    i.title,
                    i.status,
                    format_task_list(&i.depends_on)
                ),
                None => format!("#{} {} • {}", i.id, i.title, i.status),
            })
            .collect();
        PaperclipReply::ok_with_card(
            spoken,
            CompactCard {
                title: format!("{} tasks", capitalize_first(label)),
                subtitle: Some(format!("{} shown", items.len().min(6))),
                lines,
            },
        )
    }

    fn reply_task_status(&self, task_id: WorkItemId, now: u64) -> PaperclipReply {
        let Some(item) = self.state.dag.item(task_id) else {
            return PaperclipReply::err(format!("Task {task_id} was not found."));
        };
        let mut spoken = format!("Task {} ({}) is {}.", item.id, item.title, item.status);
        if let Some(lease) = &item.lease {
            let holder = self.display_name_for(&lease.agent_id);
            if lease.is_expired(now) {
                spoken.push_str(&format!(" Lease held by {holder} is expired."));
            } else {
                spoken.push_str(&format!(
                    " Checked out by {holder}, {} seconds left.",
                    lease.remaining_secs(now)
                ));
            }
        } else if !item.depends_on.is_empty() && item.status == WorkStatus::Blocked {
            spoken.push_str(&format!(" Waiting on {}.", format_task_list(&item.depends_on)));
        }
        let mut lines = vec![
            format!("Status: {} • Priority: {}", item.status, item.priority),
            format!("Attempts: {}/{}", item.attempts, item.max_attempts),
        ];
        if !item.depends_on.is_empty() {
            lines.push(format!("Depends on: {}", format_task_list(&item.depends_on)));
        }
        if let Some(agent_id) = &item.assigned_agent {
            lines.push(format!("Assigned: {agent_id}"));
        }
        if let Some(out) = &item.output {
            lines.push(format!("Output: {out}"));
        }
        if let Some(err) = &item.last_error {
            lines.push(format!("Last error: {err}"));
        }
        PaperclipReply::ok_with_card(
            spoken,
            CompactCard {
                title: format!("Task {}: {}", item.id, item.title),
                subtitle: Some(item.status.to_string()),
                lines,
            },
        )
    }
}

/// Filter used when querying work items by voice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskFilter {
    All,
    Ready,
    Active,
    Blocked,
    Completed,
    Failed,
}

impl TaskFilter {
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "coordinated",
            Self::Ready => "ready",
            Self::Active => "leased",
            Self::Blocked => "blocked",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

/// Structured command parsed from a natural spoken utterance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaperclipCommand {
    Overview,
    CreateAgent {
        name: String,
        role: AgentRole,
        capabilities: Vec<String>,
        max_tokens: Option<u64>,
        max_usd_cents: Option<u64>,
    },
    ListAgents {
        active_only: bool,
    },
    AgentStatus {
        agent: String,
    },
    PauseAgent {
        agent: String,
    },
    ResumeAgent {
        agent: String,
    },
    RetireAgent {
        agent: String,
    },
    BudgetStatus {
        agent: Option<String>,
    },
    SetBudget {
        agent: Option<String>,
        max_tokens: Option<u64>,
        max_usd_cents: Option<u64>,
    },
    RaiseBudget {
        agent: Option<String>,
        add_tokens: Option<u64>,
        add_usd_cents: Option<u64>,
    },
    AddTask {
        title: String,
        depends_on: Vec<WorkItemId>,
        assigned_agent: Option<String>,
        required_role: Option<AgentRole>,
        priority: Priority,
    },
    AddDependency {
        task_id: WorkItemId,
        depends_on: WorkItemId,
    },
    RemoveDependency {
        task_id: WorkItemId,
        depends_on: WorkItemId,
    },
    AssignTask {
        task_id: WorkItemId,
        agent: Option<String>,
    },
    TaskStatus {
        task_id: WorkItemId,
    },
    ListTasks {
        filter: TaskFilter,
    },
    CheckoutTask {
        agent: String,
        task_id: Option<WorkItemId>,
    },
    HeartbeatLease {
        agent: String,
        task_id: WorkItemId,
        extend_ttl_secs: Option<u64>,
    },
    CompleteTask {
        task_id: WorkItemId,
        agent: Option<String>,
        output: Option<String>,
    },
    FailTask {
        task_id: WorkItemId,
        agent: Option<String>,
        reason: String,
        retryable: bool,
    },
    ReclaimLeases,
    CancelTask {
        task_id: WorkItemId,
    },
    ReopenTask {
        task_id: WorkItemId,
    },
}

/// Compact transient card displayed next to the orb when helpful (never a heavy dashboard).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactCard {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub lines: Vec<String>,
}

/// Voice-first response returned after executing a [`PaperclipCommand`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperclipReply {
    pub ok: bool,
    pub spoken: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<CompactCard>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<BudgetAlert>,
}

impl PaperclipReply {
    pub fn ok(spoken: impl Into<String>) -> Self {
        Self {
            ok: true,
            spoken: spoken.into(),
            card: None,
            warnings: Vec::new(),
        }
    }

    pub fn ok_with_card(spoken: impl Into<String>, card: CompactCard) -> Self {
        Self {
            ok: true,
            spoken: spoken.into(),
            card: Some(card),
            warnings: Vec::new(),
        }
    }

    pub fn err(spoken: impl Into<String>) -> Self {
        Self {
            ok: false,
            spoken: spoken.into(),
            card: None,
            warnings: Vec::new(),
        }
    }
}

/// Parses a natural spoken utterance into a [`PaperclipCommand`].
///
/// Deterministic, zero-allocation-light local routing with negation guards so
/// ordinary chat, dictation, and non-coordination requests return `None`.
pub fn parse_voice_command(utterance: &str) -> Option<PaperclipCommand> {
    parse_voice_command_with_agents(utterance, &[])
}

/// Parses a natural spoken utterance into a [`PaperclipCommand`], optionally
/// using currently registered agent IDs/names to disambiguate short budget phrases.
pub fn parse_voice_command_with_agents(
    utterance: &str,
    known_agents: &[&str],
) -> Option<PaperclipCommand> {
    let trimmed = utterance.trim();
    if trimmed.is_empty() || trimmed.len() > 512 {
        return None;
    }
    let clean = clean_utterance(trimmed);
    if clean.is_empty() || is_negated(&clean) {
        return None;
    }

    parse_overview(&clean)
        .or_else(|| parse_reclaim(&clean))
        .or_else(|| parse_create_agent(&clean))
        .or_else(|| parse_list_agents(&clean))
        .or_else(|| parse_agent_lifecycle(&clean))
        .or_else(|| parse_raise_budget(&clean, known_agents))
        .or_else(|| parse_set_budget(&clean, known_agents))
        .or_else(|| parse_budget_status(&clean, known_agents))
        .or_else(|| parse_remove_dependency(&clean))
        .or_else(|| parse_add_dependency(&clean))
        .or_else(|| parse_assign_task(&clean))
        .or_else(|| parse_task_status(&clean))
        .or_else(|| parse_add_task(&clean))
        .or_else(|| parse_list_tasks(&clean))
        .or_else(|| parse_checkout_task(&clean))
        .or_else(|| parse_heartbeat(&clean))
        .or_else(|| parse_complete_task(&clean))
        .or_else(|| parse_fail_task(&clean))
        .or_else(|| parse_cancel_or_reopen(&clean))
}

fn clean_utterance(raw: &str) -> String {
    let mut s = raw
        .trim()
        .replace(['’', '‘'], "'")
        .replace(['—', '–', ';'], " ")
        .to_ascii_lowercase();

    // Remove thousands commas inside digits (e.g. 50,000 -> 50000) while preserving
    // list commas (e.g. "tasks 1, 2, and 3") for downstream list parsing.
    let bytes = s.as_bytes();
    let mut normalized = String::with_capacity(s.len());
    for (i, ch) in s.char_indices() {
        if ch == ',' {
            let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_digit = i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit();
            if prev_digit && next_digit {
                continue;
            }
            normalized.push_str(", ");
        } else {
            normalized.push(ch);
        }
    }
    s = normalized
        .trim_end_matches(['.', '!', '?', ':', ','])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(" ,", ",");

    // Strip optional wake address.
    for wake in [
        "hey burnos, ",
        "hey burnos ",
        "hey burn os, ",
        "hey burn os ",
        "burnos, ",
        "burnos ",
        "burn os, ",
        "burn os ",
    ] {
        if let Some(rest) = s.strip_prefix(wake) {
            s = rest.trim().to_owned();
            break;
        }
    }

    // Strip commas/punctuation after conversational fillers ("okay,", "hey,", "um,",
    // "uh,", "please,") BEFORE `commands::polite` so polite lead-ins strip cleanly.
    for _ in 0..6 {
        let before = s.clone();
        for filler in ["okay", "ok", "hey", "um", "uh", "uhm", "please", "well"] {
            if let Some(rest) = s.strip_prefix(filler)
                && let Some(first) = rest.chars().next()
                && matches!(first, ',' | ':' | ';')
            {
                s = rest
                    .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | ';'))
                    .to_owned();
                break;
            }
        }
        if s == before {
            break;
        }
    }

    // Strip polite lead-ins and trailing "please" / "now".
    let polite = crate::commands::polite(&s);
    polite
        .trim()
        .trim_end_matches(['.', '!', '?', ':', ','])
        .to_owned()
}

fn is_negated(clean: &str) -> bool {
    [
        "don't ",
        "dont ",
        "do not ",
        "never ",
        "didn't ",
        "didnt ",
        "no don't ",
        "no dont ",
        "actually don't ",
        "actually dont ",
        "never mind",
        "nevermind",
    ]
    .iter()
    .any(|prefix| clean.starts_with(prefix))
}

fn strip_possessive(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_suffix("'s")
        .or_else(|| trimmed.strip_suffix("s'"))
        .unwrap_or(trimmed)
        .trim()
}

fn strip_agent_prefix(raw: &str) -> &str {
    let s = strip_possessive(raw.trim());
    let s = s.strip_prefix("the ").unwrap_or(s);
    let s = s.strip_prefix("persistent ").unwrap_or(s);
    let s = s.strip_prefix("agent ").unwrap_or(s);
    let s = s.strip_suffix(" agent").unwrap_or(s);
    let s = s.strip_suffix(" persistent").unwrap_or(s);
    strip_possessive(s.trim())
}

fn matches_known_agent(raw: &str, known_agents: &[&str]) -> bool {
    if known_agents.is_empty() {
        return false;
    }
    let clean = strip_possessive(strip_agent_prefix(raw));
    let Ok(norm) = normalize_agent_id(clean) else {
        return false;
    };
    known_agents.iter().any(|known| {
        known.eq_ignore_ascii_case(clean)
            || normalize_agent_id(known).is_ok_and(|k| k == norm)
    })
}

fn is_global_scope_word(raw: &str) -> bool {
    matches!(
        strip_possessive(raw.trim().strip_prefix("the ").unwrap_or(raw.trim())),
        "global" | "total" | "overall" | "team" | "workspace" | "my" | "our"
    )
}

fn parse_overview(s: &str) -> Option<PaperclipCommand> {
    let s = s
        .strip_prefix("check ")
        .or_else(|| s.strip_prefix("tell me "))
        .or_else(|| s.strip_prefix("see "))
        .unwrap_or(s);
    matches!(
        s,
        "paperclip status"
            | "coordination status"
            | "coordination summary"
            | "paperclip summary"
            | "show paperclip"
            | "show coordination"
    )
    .then_some(PaperclipCommand::Overview)
}

fn parse_reclaim(s: &str) -> Option<PaperclipCommand> {
    let verb = ["reclaim ", "recover ", "release ", "sweep ", "clean up "]
        .iter()
        .find_map(|p| s.strip_prefix(p))?;
    let target = verb.strip_prefix("all ").unwrap_or(verb);
    let target = target.strip_prefix("the ").unwrap_or(target);
    matches!(
        target,
        "expired leases"
            | "expired lease"
            | "stale leases"
            | "stale lease"
            | "expired tasks"
            | "stale tasks"
            | "timed out leases"
            | "timed out tasks"
    )
    .then_some(PaperclipCommand::ReclaimLeases)
}

fn parse_create_agent(s: &str) -> Option<PaperclipCommand> {
    let (rest, requires_agent_suffix) = if let Some(r) =
        ["hire ", "create ", "register ", "add ", "spawn "]
            .iter()
            .find_map(|p| s.strip_prefix(p))
    {
        (r, false)
    } else {
        let r = ["assign ", "spin up ", "set up "]
            .iter()
            .find_map(|p| s.strip_prefix(p))?;
        (r, true)
    };

    let rest = rest
        .strip_prefix("a ")
        .or_else(|| rest.strip_prefix("an "))
        .unwrap_or(rest);
    let rest = rest.strip_prefix("new ").unwrap_or(rest);
    let rest = rest.strip_prefix("persistent ").unwrap_or(rest);

    // Split optional trailing " with ..." clause.
    let (head, with_clause) = match rest.split_once(" with ") {
        Some((h, w)) => (h.trim(), Some(w.trim())),
        None => (rest.trim(), None),
    };

    if requires_agent_suffix && (head.contains(" to ") || !head.ends_with(" agent")) {
        return None;
    }

    let (name_raw, role) = if let Some(after_agent) = head.strip_prefix("agent ") {
        // Pattern A: "agent <name> [as [a|an] <role>]"
        if let Some((name_part, role_part)) = after_agent.split_once(" as ") {
            (name_part.trim(), AgentRole::parse(role_part))
        } else {
            (
                after_agent.trim(),
                AgentRole::Custom("general".to_owned()),
            )
        }
    } else if let Some((role_part, name_part)) = head
        .split_once(" agent named ")
        .or_else(|| head.split_once(" agent called "))
        .or_else(|| head.split_once(" named "))
        .or_else(|| head.split_once(" called "))
    {
        // Pattern B: "<role> [agent] named <name>"
        let role_clean = role_part.trim().strip_suffix(" agent").unwrap_or(role_part);
        let role = AgentRole::parse_known(role_clean)?;
        (name_part.trim(), role)
    } else if s.starts_with("hire ")
        && let Some((name_part, role_part)) = head.split_once(" as ")
    {
        // Pattern C: "hire <name> as <role>"
        (name_part.trim(), AgentRole::parse(role_part))
    } else if let Some(role_part) = head.strip_suffix(" agent")
        && let Some(role) = AgentRole::parse_known(role_part.trim())
    {
        // Pattern D: "create a [persistent] <known-role> agent [with ...]"
        (role_part.trim(), role)
    } else {
        return None;
    };

    if name_raw.is_empty() || name_raw.split_whitespace().count() > 3 {
        return None;
    }
    // Validate agent name format early so stray sentences don't match.
    normalize_agent_id(name_raw).ok()?;

    let mut capabilities = Vec::new();
    let mut max_tokens = None;
    let mut max_usd_cents = None;

    if let Some(clause) = with_clause {
        parse_agent_with_clause(clause, &mut capabilities, &mut max_tokens, &mut max_usd_cents);
    }

    Some(PaperclipCommand::CreateAgent {
        name: name_raw.to_owned(),
        role,
        capabilities,
        max_tokens,
        max_usd_cents,
    })
}

fn parse_agent_with_clause(
    clause: &str,
    capabilities: &mut Vec<String>,
    max_tokens: &mut Option<u64>,
    max_usd_cents: &mut Option<u64>,
) {
    // Extract capabilities section if present.
    let budget_part = if let Some(cap_start) = clause
        .find("capabilities ")
        .or_else(|| clause.find("capability "))
    {
        let before = clause[..cap_start].trim();
        let after_kw = if clause[cap_start..].starts_with("capabilities ") {
            &clause[cap_start + "capabilities ".len()..]
        } else {
            &clause[cap_start + "capability ".len()..]
        };
        let (cap_slice, trailing_budget) = if let Some(b_pos) = after_kw.find(" and budget ") {
            (&after_kw[..b_pos], Some(&after_kw[b_pos + " and budget ".len()..]))
        } else if let Some(b_pos) = after_kw.find(" budget ") {
            (&after_kw[..b_pos], Some(&after_kw[b_pos + " budget ".len()..]))
        } else {
            (after_kw, None)
        };
        for raw in split_list_items(cap_slice) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                capabilities.push(trimmed.to_owned());
            }
        }
        trailing_budget
            .map(str::to_owned)
            .unwrap_or_else(|| before.to_owned())
    } else {
        clause.to_owned()
    };

    if !budget_part.is_empty() {
        let cleaned = budget_part
            .trim()
            .trim_end_matches(',')
            .trim();
        let cleaned = cleaned.strip_suffix(" and").unwrap_or(cleaned).trim();
        let cleaned = cleaned.strip_prefix("a ").unwrap_or(cleaned);
        let cleaned = cleaned
            .strip_prefix("budget of ")
            .or_else(|| cleaned.strip_prefix("budget "))
            .unwrap_or(cleaned);
        let cleaned = cleaned
            .strip_suffix(" budget")
            .or_else(|| cleaned.strip_suffix(" cap"))
            .or_else(|| cleaned.strip_suffix(" limit"))
            .unwrap_or(cleaned)
            .trim();
        let (tok, usd) = parse_budget_amounts(cleaned, false);
        *max_tokens = tok;
        *max_usd_cents = usd;
    }
}

fn parse_list_agents(s: &str) -> Option<PaperclipCommand> {
    match s {
        "list persistent agents"
        | "show persistent agents"
        | "list team agents"
        | "show team agents"
        | "list paperclip agents"
        | "show paperclip agents"
        | "list agents"
        | "show my team"
        | "show team"
        | "show crew"
        | "show roster"
        | "list roster"
        | "who is on my team"
        | "whos on my team"
        | "who are my agents" => Some(PaperclipCommand::ListAgents { active_only: false }),
        "list active agents"
        | "show active persistent agents"
        | "show active team agents"
        | "show active team"
        | "list available agents"
        | "show available agents" => Some(PaperclipCommand::ListAgents { active_only: true }),
        _ => None,
    }
}

fn parse_agent_lifecycle(s: &str) -> Option<PaperclipCommand> {
    let extract_suffixed_agent = |rest: &str| -> Option<String> {
        let trimmed = rest.trim().strip_prefix("the ").unwrap_or(rest.trim());
        let inner = trimmed.strip_suffix(" agent")?;
        let inner = inner.strip_prefix("persistent ").unwrap_or(inner);
        extract_single_agent_name(inner)
    };

    // Pause
    if let Some(rest) = s
        .strip_prefix("pause agent ")
        .or_else(|| s.strip_prefix("pause persistent agent "))
        .or_else(|| s.strip_prefix("freeze agent "))
    {
        let name = extract_single_agent_name(strip_agent_prefix(rest))?;
        return Some(PaperclipCommand::PauseAgent { agent: name });
    }
    if let Some(rest) = s
        .strip_prefix("pause ")
        .or_else(|| s.strip_prefix("freeze "))
        && let Some(name) = extract_suffixed_agent(rest)
    {
        return Some(PaperclipCommand::PauseAgent { agent: name });
    }
    if let Some(rest) = s.strip_prefix("put agent ")
        && let Some(name_part) = rest.strip_suffix(" on hold")
    {
        let name = extract_single_agent_name(strip_agent_prefix(name_part))?;
        return Some(PaperclipCommand::PauseAgent { agent: name });
    }

    // Resume
    if let Some(rest) = s
        .strip_prefix("resume agent ")
        .or_else(|| s.strip_prefix("unpause agent "))
        .or_else(|| s.strip_prefix("reactivate agent "))
        .or_else(|| s.strip_prefix("wake agent "))
    {
        let name = extract_single_agent_name(strip_agent_prefix(rest))?;
        return Some(PaperclipCommand::ResumeAgent { agent: name });
    }
    if let Some(rest) = s
        .strip_prefix("resume ")
        .or_else(|| s.strip_prefix("unpause "))
        .or_else(|| s.strip_prefix("reactivate "))
        .or_else(|| s.strip_prefix("wake "))
        && let Some(name) = extract_suffixed_agent(rest)
    {
        return Some(PaperclipCommand::ResumeAgent { agent: name });
    }

    // Retire
    if let Some(rest) = s
        .strip_prefix("retire agent ")
        .or_else(|| s.strip_prefix("dismiss agent "))
        .or_else(|| s.strip_prefix("fire agent "))
        .or_else(|| s.strip_prefix("remove persistent agent "))
        .or_else(|| s.strip_prefix("remove agent "))
        .or_else(|| s.strip_prefix("decommission agent "))
    {
        let name = extract_single_agent_name(strip_agent_prefix(rest))?;
        return Some(PaperclipCommand::RetireAgent { agent: name });
    }
    if let Some(rest) = s
        .strip_prefix("retire ")
        .or_else(|| s.strip_prefix("dismiss "))
        .or_else(|| s.strip_prefix("fire "))
        .or_else(|| s.strip_prefix("remove "))
        .or_else(|| s.strip_prefix("decommission "))
        && let Some(name) = extract_suffixed_agent(rest)
    {
        return Some(PaperclipCommand::RetireAgent { agent: name });
    }

    // Status
    if let Some(rest) = s
        .strip_prefix("status of agent ")
        .or_else(|| s.strip_prefix("check agent "))
        .or_else(|| s.strip_prefix("inspect agent "))
        .or_else(|| s.strip_prefix("how is agent "))
    {
        let trimmed = rest.strip_suffix(" doing").unwrap_or(rest);
        let name = extract_single_agent_name(strip_agent_prefix(trimmed))?;
        return Some(PaperclipCommand::AgentStatus { agent: name });
    }
    if let Some(rest) = s
        .strip_prefix("status of ")
        .or_else(|| s.strip_prefix("check "))
        .or_else(|| s.strip_prefix("inspect "))
        .or_else(|| s.strip_prefix("how is "))
    {
        let trimmed = rest.strip_suffix(" doing").unwrap_or(rest);
        if let Some(name) = extract_suffixed_agent(trimmed) {
            return Some(PaperclipCommand::AgentStatus { agent: name });
        }
    }
    if let Some(rest) = s.strip_prefix("agent ")
        && let Some(name_part) = rest.strip_suffix(" status")
    {
        let name = extract_single_agent_name(strip_agent_prefix(name_part))?;
        return Some(PaperclipCommand::AgentStatus { agent: name });
    }

    None
}

fn parse_raise_budget(s: &str, known_agents: &[&str]) -> Option<PaperclipCommand> {
    // Pattern 1: "raise/increase/bump <target> budget by <amount>" or "raise budget for <target> by <amount>"
    if let Some(rest) = ["raise ", "increase ", "bump ", "boost ", "expand "]
        .iter()
        .find_map(|p| s.strip_prefix(p))
    {
        let rest = rest.strip_prefix("the ").unwrap_or(rest);
        let (target_part, amount_part) = rest
            .split_once(" by ")
            .or_else(|| rest.split_once(" with "))?;
        let has_context = target_part.contains("budget")
            || target_part.contains("cap")
            || target_part.contains("limit")
            || target_part.contains("token")
            || target_part.starts_with("agent ")
            || target_part.ends_with(" agent")
            || amount_part.contains("token")
            || matches_known_agent(target_part, known_agents);
        if !has_context {
            return None;
        }
        let token_hint = target_part.contains("token");
        let (add_tokens, add_usd_cents) = parse_budget_amounts(amount_part, token_hint);
        if add_tokens.is_none() && add_usd_cents.is_none() {
            return None;
        }
        let agent = parse_budget_target(target_part)?;
        return Some(PaperclipCommand::RaiseBudget {
            agent,
            add_tokens,
            add_usd_cents,
        });
    }

    // Pattern 2: "add <amount> to <target> [budget]"
    if let Some(rest) = s.strip_prefix("add ")
        && let Some((amount_part, target_part)) = rest.split_once(" to ")
    {
        let target_clean = target_part.trim();
        let has_context = target_clean.contains("budget")
            || target_clean.contains("cap")
            || target_clean.contains("limit")
            || target_clean.starts_with("agent ")
            || target_clean.ends_with(" agent")
            || amount_part.contains("token")
            || matches_known_agent(target_clean, known_agents);
        let (add_tokens, add_usd_cents) = parse_budget_amounts(amount_part, false);
        if has_context && (add_tokens.is_some() || add_usd_cents.is_some()) {
            let agent = parse_budget_target(target_clean)?;
            return Some(PaperclipCommand::RaiseBudget {
                agent,
                add_tokens,
                add_usd_cents,
            });
        }
    }

    // Pattern 3: "give <target> <amount> [more] [budget]"
    if let Some(rest) = s.strip_prefix("give ") {
        let rest = rest.strip_prefix("the ").unwrap_or(rest);
        // Find where the amount starts (after target).
        let tokens: Vec<&str> = rest.split_whitespace().collect();
        if tokens.len() >= 2 {
            // Try 1-word target, or "agent <name>" / "<name> agent" / "<scope> budget" 2-word target.
            let split_idx = if tokens.len() >= 3
                && (tokens[0] == "agent" || tokens[1] == "budget" || tokens[1] == "agent")
            {
                2
            } else {
                1
            };
            let target_str = tokens[..split_idx].join(" ");
            let amount_str = tokens[split_idx..].join(" ");
            let has_context = s.contains("budget")
                || s.contains("cap")
                || s.contains("limit")
                || target_str.starts_with("agent ")
                || target_str.ends_with(" agent")
                || amount_str.contains("token")
                || matches_known_agent(&target_str, known_agents);
            if !has_context {
                return None;
            }
            let amount_str = amount_str.replace(" more ", " ");
            let amount_clean = amount_str
                .strip_suffix(" budget")
                .unwrap_or(&amount_str);
            let amount_clean = amount_clean
                .strip_suffix(" more")
                .unwrap_or(amount_clean);
            let amount_clean = amount_clean
                .strip_prefix("an extra ")
                .or_else(|| amount_clean.strip_prefix("another "))
                .or_else(|| amount_clean.strip_prefix("extra "))
                .unwrap_or(amount_clean);
            let (add_tokens, add_usd_cents) = parse_budget_amounts(amount_clean, false);
            if add_tokens.is_some() || add_usd_cents.is_some() {
                let agent = parse_budget_target(&target_str)?;
                return Some(PaperclipCommand::RaiseBudget {
                    agent,
                    add_tokens,
                    add_usd_cents,
                });
            }
        }
    }

    None
}

fn parse_set_budget(s: &str, known_agents: &[&str]) -> Option<PaperclipCommand> {
    let (target_part, amount_part) = if let Some(rest) = s.strip_prefix("set ") {
        let rest = rest.strip_prefix("the ").unwrap_or(rest);
        let (left, right) = rest.split_once(" to ")?;
        if !left.contains("budget") && !left.contains("cap") && !left.contains("limit") {
            return None;
        }
        (left, right)
    } else {
        let rest = s.strip_prefix("cap ")?;
        let rest = rest.strip_prefix("the ").unwrap_or(rest);
        let (left, right) = rest.split_once(" at ")?;
        let has_context = left.contains("budget")
            || left.contains("limit")
            || left.contains("token")
            || left.starts_with("agent ")
            || left.ends_with(" agent")
            || is_global_scope_word(left)
            || right.contains("token")
            || matches_known_agent(left, known_agents);
        if !has_context {
            return None;
        }
        (left, right)
    };

    let token_hint = target_part.contains("token");
    let (max_tokens, max_usd_cents) = parse_budget_amounts(amount_part, token_hint);
    if max_tokens.is_none() && max_usd_cents.is_none() {
        return None;
    }
    let agent = parse_budget_target(target_part)?;
    Some(PaperclipCommand::SetBudget {
        agent,
        max_tokens,
        max_usd_cents,
    })
}

fn parse_budget_status(s: &str, known_agents: &[&str]) -> Option<PaperclipCommand> {
    let s = s
        .strip_prefix("tell me ")
        .or_else(|| s.strip_prefix("see "))
        .unwrap_or(s);
    if matches!(
        s,
        "show budget"
            | "show the budget"
            | "show budgets"
            | "show agent budgets"
            | "show my agent budgets"
            | "list agent budgets"
            | "check budget"
            | "check the budget"
            | "check budgets"
            | "check agent budgets"
            | "agent budgets"
            | "budget status"
            | "budgets"
            | "global budget"
            | "check global budget"
            | "show global budget"
            | "what is the budget"
            | "whats the budget"
            | "what is my budget"
            | "whats my budget"
            | "what are the budgets"
            | "how much budget is left"
            | "how much budget do we have"
    ) {
        return Some(PaperclipCommand::BudgetStatus { agent: None });
    }

    if let Some(rest) = s
        .strip_prefix("show budget for ")
        .or_else(|| s.strip_prefix("check budget for "))
        .or_else(|| s.strip_prefix("budget for "))
        .or_else(|| s.strip_prefix("budget status for "))
    {
        let agent = parse_budget_target(rest)?;
        return Some(PaperclipCommand::BudgetStatus { agent });
    }

    if let Some(rest) = s
        .strip_prefix("how much budget does ")
        .and_then(|r| r.strip_suffix(" have").or_else(|| r.strip_suffix(" have left")))
    {
        let agent = parse_budget_target(rest)?;
        return Some(PaperclipCommand::BudgetStatus { agent });
    }

    if let Some(prefix) = s
        .strip_prefix("check ")
        .or_else(|| s.strip_prefix("show "))
        .or_else(|| s.strip_prefix("what is "))
        .or_else(|| s.strip_prefix("whats "))
        && let Some(who) = prefix
            .strip_suffix(" budget")
            .or_else(|| prefix.strip_suffix(" budget status"))
    {
        let agent = parse_budget_target(who)?;
        return Some(PaperclipCommand::BudgetStatus { agent });
    }

    if let Some(who) = s.strip_suffix(" budget")
        && who.split_whitespace().count() <= 2
        && (is_global_scope_word(who)
            || who.starts_with("agent ")
            || who.ends_with(" agent")
            || who.ends_with("'s")
            || who.ends_with("s'")
            || matches_known_agent(who, known_agents))
    {
        let agent = parse_budget_target(who)?;
        return Some(PaperclipCommand::BudgetStatus { agent });
    }

    None
}

/// Resolves a budget target clause to `Some(None)` for global or `Some(Some(agent))` for a named agent.
fn parse_budget_target(raw: &str) -> Option<Option<String>> {
    let mut t = raw.trim();
    if matches!(t, "the" | "a" | "an") {
        return Some(None);
    }
    t = t.strip_prefix("the ").unwrap_or(t);
    if let Some(after_for) = t
        .strip_prefix("budget for ")
        .or_else(|| t.strip_prefix("token budget for "))
        .or_else(|| t.strip_prefix("cap for "))
        .or_else(|| t.strip_prefix("limit for "))
    {
        t = after_for.trim();
    } else {
        for suffix in [" token budget", " budget", " token cap", " cap", " limit"] {
            if let Some(stripped) = t.strip_suffix(suffix) {
                t = stripped.trim();
                break;
            }
        }
    }
    if t.is_empty()
        || matches!(t, "the" | "a" | "an" | "budget" | "token budget" | "agent" | "agents")
        || is_global_scope_word(t)
    {
        return Some(None);
    }
    let name = strip_possessive(strip_agent_prefix(t));
    if name.is_empty() || is_global_scope_word(name) {
        return Some(None);
    }
    let valid = extract_single_agent_name(name)?;
    Some(Some(valid))
}

fn parse_remove_dependency(s: &str) -> Option<PaperclipCommand> {
    if let Some(rest) = s
        .strip_prefix("remove dependency ")
        .or_else(|| s.strip_prefix("unblock "))
    {
        let (left, right) = rest
            .split_once(" from ")
            .or_else(|| rest.split_once(" on "))?;
        return Some(PaperclipCommand::RemoveDependency {
            task_id: parse_task_id(left)?,
            depends_on: parse_task_id(right)?,
        });
    }
    None
}

fn parse_assign_task(s: &str) -> Option<PaperclipCommand> {
    if let Some(rest) = s.strip_prefix("unassign ") {
        let task_id = parse_explicit_task_ref(rest)?;
        return Some(PaperclipCommand::AssignTask {
            task_id,
            agent: None,
        });
    }
    if let Some(rest) = s
        .strip_prefix("assign ")
        .or_else(|| s.strip_prefix("reassign "))
        && let Some((left, right)) = rest.split_once(" to ")
    {
        let task_id = parse_explicit_task_ref(left)?;
        let agent = extract_single_agent_name(strip_agent_prefix(right))?;
        return Some(PaperclipCommand::AssignTask {
            task_id,
            agent: Some(agent),
        });
    }
    None
}

fn parse_task_status(s: &str) -> Option<PaperclipCommand> {
    if let Some(rest) = s
        .strip_prefix("inspect ")
        .or_else(|| s.strip_prefix("status of "))
        .or_else(|| s.strip_prefix("check "))
    {
        let task_id = parse_explicit_task_ref(rest)?;
        return Some(PaperclipCommand::TaskStatus { task_id });
    }
    if let Some(head) = s.strip_suffix(" status") {
        let task_id = parse_explicit_task_ref(head)?;
        return Some(PaperclipCommand::TaskStatus { task_id });
    }
    None
}

fn parse_add_dependency(s: &str) -> Option<PaperclipCommand> {
    if let Some(rest) = s.strip_prefix("add dependency ") {
        let (left, right) = rest
            .split_once(" on ")
            .or_else(|| rest.split_once(" after "))?;
        return Some(PaperclipCommand::AddDependency {
            task_id: parse_task_id(left)?,
            depends_on: parse_task_id(right)?,
        });
    }
    if let Some(rest) = s.strip_prefix("block ")
        && let Some((left, right)) = rest.split_once(" on ")
    {
        return Some(PaperclipCommand::AddDependency {
            task_id: parse_task_id(left)?,
            depends_on: parse_task_id(right)?,
        });
    }
    if let Some(rest) = s.strip_prefix("set ")
        && let Some((left, right)) = rest.split_once(" after ")
    {
        return Some(PaperclipCommand::AddDependency {
            task_id: parse_task_id(left)?,
            depends_on: parse_task_id(right)?,
        });
    }
    let body = s.strip_prefix("make ").unwrap_or(s);
    for sep in [
        " depends on ",
        " depend on ",
        " waits on ",
        " wait on ",
        " is blocked by ",
        " blocked by ",
    ] {
        if let Some((left, right)) = body.split_once(sep) {
            return Some(PaperclipCommand::AddDependency {
                task_id: parse_task_id(left)?,
                depends_on: parse_task_id(right)?,
            });
        }
    }
    None
}

fn parse_add_task(s: &str) -> Option<PaperclipCommand> {
    let mut rest = ["add ", "create ", "queue ", "enqueue "]
        .iter()
        .find_map(|p| s.strip_prefix(p))?;
    rest = rest
        .strip_prefix("a ")
        .or_else(|| rest.strip_prefix("an "))
        .or_else(|| rest.strip_prefix("new "))
        .unwrap_or(rest);

    let (priority, after_prio) = if let Some(r) = rest
        .strip_prefix("critical priority ")
        .or_else(|| rest.strip_prefix("critical "))
    {
        (Priority::Critical, r)
    } else if let Some(r) = rest
        .strip_prefix("high priority ")
        .or_else(|| rest.strip_prefix("high "))
    {
        (Priority::High, r)
    } else if let Some(r) = rest
        .strip_prefix("low priority ")
        .or_else(|| rest.strip_prefix("low "))
    {
        (Priority::Low, r)
    } else if let Some(r) = rest
        .strip_prefix("normal priority ")
        .or_else(|| rest.strip_prefix("normal "))
    {
        (Priority::Normal, r)
    } else {
        (Priority::Normal, rest)
    };

    let body = after_prio
        .strip_prefix("work item ")
        .or_else(|| after_prio.strip_prefix("dag task "))
        .or_else(|| after_prio.strip_prefix("task "))?;

    // Extract optional trailing dependency and assignment/role clauses in either order.
    let mut working = body.trim().to_owned();
    let mut depends_on = Vec::new();
    let mut assigned_agent = None;
    let mut required_role = None;

    for _ in 0..2 {
        // Check dependency marker.
        let mut matched = false;
        for marker in [
            " depending on ",
            " depends on ",
            " blocked by ",
            " after ",
        ] {
            if let Some(pos) = working.rfind(marker) {
                let tail = working[pos + marker.len()..].trim();
                let ids = parse_task_id_list(tail);
                if !ids.is_empty() {
                    depends_on.extend(ids);
                    working.truncate(pos);
                    working = working.trim().to_owned();
                    matched = true;
                    break;
                }
            }
        }
        // Check assignment / role marker.
        for marker in [" assigned to ", " for agent ", " for role ", " for "] {
            if let Some(pos) = working.rfind(marker) {
                let tail = working[pos + marker.len()..].trim();
                if marker == " for role " {
                    required_role = Some(AgentRole::parse(tail));
                    working.truncate(pos);
                    working = working.trim().to_owned();
                    matched = true;
                    break;
                }
                if marker == " for " {
                    if tail.ends_with(" agent")
                        && let Some(name) = extract_single_agent_name(strip_agent_prefix(tail))
                    {
                        assigned_agent = Some(name);
                        working.truncate(pos);
                        working = working.trim().to_owned();
                        matched = true;
                        break;
                    }
                    if let Some(role) = AgentRole::parse_known(tail) {
                        required_role = Some(role);
                        working.truncate(pos);
                        working = working.trim().to_owned();
                        matched = true;
                        break;
                    }
                    // Only treat bare "for <single-word>" as agent assignment if it's a valid name
                    // and not a common English preposition object like "testing" / "me" / "now".
                    if tail.split_whitespace().count() == 1
                        && !matches!(
                            tail,
                            "me" | "us" | "now" | "later" | "today" | "tomorrow" | "release"
                                | "production" | "staging" | "testing" | "review" | "docs"
                        )
                        && let Some(name) = extract_single_agent_name(tail)
                    {
                        assigned_agent = Some(name);
                        working.truncate(pos);
                        working = working.trim().to_owned();
                        matched = true;
                        break;
                    }
                } else if let Some(name) = extract_single_agent_name(strip_agent_prefix(tail)) {
                    assigned_agent = Some(name);
                    working.truncate(pos);
                    working = working.trim().to_owned();
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }

    let title = working.trim();
    if title.is_empty() {
        return None;
    }
    depends_on.sort_unstable();
    depends_on.dedup();
    Some(PaperclipCommand::AddTask {
        title: title.to_owned(),
        depends_on,
        assigned_agent,
        required_role,
        priority,
    })
}

fn parse_list_tasks(s: &str) -> Option<PaperclipCommand> {
    let s = s
        .strip_prefix("check ")
        .or_else(|| s.strip_prefix("tell me "))
        .or_else(|| s.strip_prefix("see "))
        .unwrap_or(s);
    let filter = match s {
        "show ready tasks"
        | "list ready tasks"
        | "show ready work items"
        | "show task queue"
        | "show ready queue"
        | "what tasks are ready"
        | "which tasks are ready"
        | "what is ready"
        | "whats ready"
        | "what is ready to work on" => TaskFilter::Ready,
        "show active leases"
        | "list active leases"
        | "show leases"
        | "list leases"
        | "show leased tasks"
        | "what tasks are leased"
        | "which tasks are leased"
        | "who has what task" => TaskFilter::Active,
        "show blocked tasks"
        | "list blocked tasks"
        | "show blocked work items"
        | "what tasks are blocked"
        | "which tasks are blocked" => TaskFilter::Blocked,
        "show completed work items"
        | "list completed work items"
        | "show completed dag tasks" => TaskFilter::Completed,
        "show failed work items" | "list failed work items" | "show failed dag tasks" => {
            TaskFilter::Failed
        }
        "show dag"
        | "show task dag"
        | "show task graph"
        | "show work items"
        | "list work items"
        | "show work board"
        | "show paperclip tasks"
        | "show paperclip board" => TaskFilter::All,
        _ => return None,
    };
    Some(PaperclipCommand::ListTasks { filter })
}

fn parse_checkout_task(s: &str) -> Option<PaperclipCommand> {
    // Pattern 1: "check out / checkout / claim <task or next> for/by/as <agent>"
    if let Some(rest) = ["check out ", "checkout ", "claim "]
        .iter()
        .find_map(|p| s.strip_prefix(p))
    {
        if let Some((task_part, agent_part)) = rest
            .rsplit_once(" for ")
            .or_else(|| rest.rsplit_once(" by "))
            .or_else(|| rest.rsplit_once(" as "))
        {
            let agent = extract_single_agent_name(strip_agent_prefix(agent_part))?;
            let task_id = parse_explicit_task_or_next(task_part)?;
            return Some(PaperclipCommand::CheckoutTask { agent, task_id });
        }
        // Pattern 1b: "check out [the] next [ready] task" without an explicit agent name.
        if let Some(task_id) = parse_explicit_task_or_next(rest) {
            return Some(PaperclipCommand::CheckoutTask {
                agent: String::new(),
                task_id,
            });
        }
    }

    // Pattern 2: "[have|let] [agent] <name> (check out|checkout|claim|take) <explicit task or next>"
    let body = s
        .strip_prefix("have ")
        .or_else(|| s.strip_prefix("let "))
        .unwrap_or(s);
    for verb in [" check out ", " checkout ", " claim ", " take "] {
        if let Some((agent_part, task_part)) = body.split_once(verb) {
            let agent = extract_single_agent_name(strip_agent_prefix(agent_part))?;
            let task_id = parse_explicit_task_or_next(task_part)?;
            return Some(PaperclipCommand::CheckoutTask { agent, task_id });
        }
    }

    None
}

/// Requires an explicit task/work-item/next-task reference (never a bare number).
fn parse_explicit_task_or_next(raw: &str) -> Option<Option<WorkItemId>> {
    let t = raw.trim().strip_prefix("the ").unwrap_or(raw.trim());
    if matches!(
        t,
        "next task" | "next ready task" | "next work item" | "next ready work item" | "next item"
    ) {
        return Some(None);
    }
    if let Some(id) = parse_explicit_task_ref(t) {
        return Some(Some(id));
    }
    match t {
        "first task" | "first work item" => Some(Some(1)),
        "second task" | "second work item" => Some(Some(2)),
        "third task" | "third work item" => Some(Some(3)),
        _ => None,
    }
}

fn parse_heartbeat(s: &str) -> Option<PaperclipCommand> {
    // Pattern 1: "heartbeat <task> for/by <agent> [by/for <duration>]"
    if let Some(rest) = s.strip_prefix("heartbeat ") {
        let (task_part, right) = rest
            .split_once(" for ")
            .or_else(|| rest.split_once(" by "))?;
        let task_id = parse_task_id(task_part)?;
        let (agent, extend_ttl_secs) = split_agent_and_duration(right)?;
        return Some(PaperclipCommand::HeartbeatLease {
            agent,
            task_id,
            extend_ttl_secs,
        });
    }

    // Pattern 2: "renew/extend [the] lease on/for <task> for/by <agent> [by/for <duration>]"
    if let Some(rest) = s
        .strip_prefix("renew ")
        .or_else(|| s.strip_prefix("extend "))
    {
        let rest = rest.strip_prefix("the ").unwrap_or(rest);
        if let Some(after_lease) = rest
            .strip_prefix("lease on ")
            .or_else(|| rest.strip_prefix("lease for "))
        {
            let (task_part, right) = after_lease
                .split_once(" for ")
                .or_else(|| after_lease.split_once(" by "))?;
            let task_id = parse_task_id(task_part)?;
            let (agent, extend_ttl_secs) = split_agent_and_duration(right)?;
            return Some(PaperclipCommand::HeartbeatLease {
                agent,
                task_id,
                extend_ttl_secs,
            });
        }
        // Pattern 3: "renew/extend <agent>'s lease on <task> [by/for <duration>]"
        if let Some((who, after_lease)) = rest
            .split_once(" lease on ")
            .or_else(|| rest.split_once(" lease for "))
        {
            let agent = extract_single_agent_name(strip_possessive(strip_agent_prefix(who)))?;
            let (task_part, extend_ttl_secs) = split_task_and_duration(after_lease);
            let task_id = parse_task_id(task_part)?;
            return Some(PaperclipCommand::HeartbeatLease {
                agent,
                task_id,
                extend_ttl_secs,
            });
        }
    }

    // Pattern 4: "keep <task> alive for <agent> [for <duration>]"
    if let Some(rest) = s.strip_prefix("keep ")
        && let Some((task_part, right)) = rest
            .split_once(" alive for ")
            .or_else(|| rest.split_once(" alive by "))
    {
        let task_id = parse_task_id(task_part)?;
        let (agent, extend_ttl_secs) = split_agent_and_duration(right)?;
        return Some(PaperclipCommand::HeartbeatLease {
            agent,
            task_id,
            extend_ttl_secs,
        });
    }

    None
}

fn split_agent_and_duration(raw: &str) -> Option<(String, Option<u64>)> {
    for sep in [" by ", " for ", " extend "] {
        if let Some((agent_part, dur_part)) = raw.split_once(sep)
            && let Some(secs) = parse_duration_secs(dur_part)
        {
            let agent = extract_single_agent_name(strip_agent_prefix(agent_part))?;
            return Some((agent, Some(secs)));
        }
    }
    let agent = extract_single_agent_name(strip_agent_prefix(raw))?;
    Some((agent, None))
}

fn split_task_and_duration(raw: &str) -> (&str, Option<u64>) {
    for sep in [" by ", " for "] {
        if let Some((left, right)) = raw.rsplit_once(sep)
            && let Some(secs) = parse_duration_secs(right)
        {
            return (left.trim(), Some(secs));
        }
    }
    (raw.trim(), None)
}

fn parse_complete_task(s: &str) -> Option<PaperclipCommand> {
    // Pattern 1: "complete/finish <task> [with/summary/result/output <text>]"
    if let Some(rest) = s
        .strip_prefix("complete ")
        .or_else(|| s.strip_prefix("finish "))
    {
        let (task_part, output) = split_task_and_note(rest);
        let task_id = parse_task_id(task_part)?;
        return Some(PaperclipCommand::CompleteTask {
            task_id,
            agent: None,
            output,
        });
    }

    // Pattern 2: "mark <task> done/complete/completed/finished [with ...]"
    if let Some(rest) = s.strip_prefix("mark ") {
        for status_kw in [" done", " completed", " complete", " finished"] {
            if let Some(pos) = rest.find(status_kw) {
                let task_part = rest[..pos].trim();
                let tail = rest[pos + status_kw.len()..].trim();
                let task_id = parse_task_id(task_part)?;
                let output = extract_note(tail);
                return Some(PaperclipCommand::CompleteTask {
                    task_id,
                    agent: None,
                    output,
                });
            }
        }
    }

    // Pattern 3: "[agent] <name> completed/finished <task> [with ...]"
    for verb in [" completed ", " finished "] {
        if let Some((who, right)) = s.split_once(verb) {
            let agent = extract_single_agent_name(strip_agent_prefix(who))?;
            let (task_part, output) = split_task_and_note(right);
            let task_id = parse_task_id(task_part)?;
            return Some(PaperclipCommand::CompleteTask {
                task_id,
                agent: Some(agent),
                output,
            });
        }
    }

    None
}

fn parse_fail_task(s: &str) -> Option<PaperclipCommand> {
    let (agent, rest) = if let Some(r) = s.strip_prefix("fail ") {
        (None, r)
    } else if let Some(r) = s.strip_prefix("mark ") {
        if !r.contains(" failed") {
            return None;
        }
        (None, r)
    } else if let Some((who, r)) = s.split_once(" failed ") {
        let agent = extract_single_agent_name(strip_agent_prefix(who))?;
        (Some(agent), r)
    } else {
        return None;
    };

    let (head_part, reason_opt) = split_task_and_reason(rest);
    let retryable = !(head_part.contains(" permanently")
        || head_part.contains(" no retry")
        || head_part.contains(" do not retry")
        || rest.contains(" permanently"));
    let stripped = head_part
        .replace(" permanently", "")
        .replace(" no retry", "")
        .replace(" do not retry", "")
        .replace(" as failed", "")
        .replace(" failed", "");
    let task_id = parse_task_id(&stripped)?;
    let reason = reason_opt.unwrap_or_else(|| "Marked failed by voice".to_owned());
    Some(PaperclipCommand::FailTask {
        task_id,
        agent,
        reason,
        retryable,
    })
}

fn parse_cancel_or_reopen(s: &str) -> Option<PaperclipCommand> {
    if let Some(rest) = s.strip_prefix("cancel ") {
        let task_id = parse_explicit_task_ref(rest)?;
        return Some(PaperclipCommand::CancelTask { task_id });
    }
    if let Some(rest) = s
        .strip_prefix("reopen ")
        .or_else(|| s.strip_prefix("retry "))
    {
        let task_id = parse_explicit_task_ref(rest)?;
        return Some(PaperclipCommand::ReopenTask { task_id });
    }
    None
}

fn split_task_and_note(raw: &str) -> (&str, Option<String>) {
    for marker in [
        " with output ",
        " with result ",
        " with summary ",
        " with ",
        " summary ",
        " result ",
        " output ",
    ] {
        if let Some((left, right)) = raw.split_once(marker) {
            let note = right.trim();
            return (
                left.trim(),
                (!note.is_empty()).then(|| note.to_owned()),
            );
        }
    }
    (raw.trim(), None)
}

fn extract_note(tail: &str) -> Option<String> {
    let t = tail.trim();
    if t.is_empty() {
        return None;
    }
    for prefix in [
        "with output ",
        "with result ",
        "with summary ",
        "with ",
        "summary ",
        "result ",
        "output ",
    ] {
        if let Some(rest) = t.strip_prefix(prefix) {
            let note = rest.trim();
            return (!note.is_empty()).then(|| note.to_owned());
        }
    }
    None
}

fn split_task_and_reason(raw: &str) -> (&str, Option<String>) {
    for marker in [
        " because of ",
        " because ",
        " reason ",
        " with error ",
        " error ",
        " with ",
    ] {
        if let Some((left, right)) = raw.split_once(marker) {
            let note = right.trim();
            return (
                left.trim(),
                (!note.is_empty()).then(|| note.to_owned()),
            );
        }
    }
    (raw.trim(), None)
}

fn extract_single_agent_name(raw: &str) -> Option<String> {
    let cleaned = strip_possessive(raw.trim());
    if cleaned.is_empty() || cleaned.split_whitespace().count() > 2 {
        return None;
    }
    let id = normalize_agent_id(cleaned).ok()?;
    Some(id)
}

/// Parses an explicit task reference requiring `"task"`, `"work item"`, `"dag task"`, or `"item"`.
fn parse_explicit_task_ref(raw: &str) -> Option<WorkItemId> {
    let t = raw.trim().strip_prefix("the ").unwrap_or(raw.trim());
    let num_part = t
        .strip_prefix("work item ")
        .or_else(|| t.strip_prefix("dag task "))
        .or_else(|| t.strip_prefix("task "))
        .or_else(|| t.strip_prefix("item "))?;
    parse_positive_id(num_part)
}

/// Parses a task reference such as `"task 3"`, `"work item two"`, `"#4"`, or `"3"`.
pub(crate) fn parse_task_id(raw: &str) -> Option<WorkItemId> {
    let t = raw.trim().strip_prefix("the ").unwrap_or(raw.trim());
    if let Some(id) = parse_explicit_task_ref(t) {
        return Some(id);
    }
    match t {
        "first task" | "first work item" => return Some(1),
        "second task" | "second work item" => return Some(2),
        "third task" | "third work item" => return Some(3),
        _ => {}
    }
    parse_positive_id(t)
}

fn parse_positive_id(raw: &str) -> Option<WorkItemId> {
    let n = crate::tools::number(raw.trim())?;
    (n > 0).then_some(n)
}

fn parse_task_id_list(raw: &str) -> Vec<WorkItemId> {
    let mut cleaned = raw.trim().to_owned();
    for prefix in ["tasks ", "work items ", "items "] {
        if let Some(rest) = cleaned.strip_prefix(prefix) {
            cleaned = rest.to_owned();
            break;
        }
    }
    let mut ids = Vec::new();
    for part in split_list_items(&cleaned) {
        if let Some(id) = parse_task_id(part) {
            ids.push(id);
        } else {
            return Vec::new();
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn split_list_items(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for comma_part in raw.split(',') {
        for segment in comma_part.split(" and ") {
            let trimmed = segment
                .trim()
                .strip_prefix("and ")
                .unwrap_or(segment.trim())
                .trim();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
    }
    out
}

/// Parses token and/or USD-cent budget amounts from natural English phrases.
///
/// Examples:
/// - `"$5"` -> `(None, Some(500))`
/// - `"2 dollars and 50 cents"` -> `(None, Some(250))`
/// - `"50k tokens"` -> `(Some(50_000), None)`
/// - `"$10 and 100k tokens"` -> `(Some(100_000), Some(1000))`
pub(crate) fn parse_budget_amounts(raw: &str, token_hint: bool) -> (Option<u64>, Option<u64>) {
    let s = raw.trim();
    if s.is_empty() {
        return (None, None);
    }

    // If the whole phrase is a single combined dollar+cent expression like "2 dollars and 50 cents",
    // handle it before splitting on " and ".
    if !s.contains("token")
        && let Some(cents) = parse_usd_cents(s)
    {
        return (None, Some(cents));
    }

    let mut tokens: Option<u64> = None;
    let mut usd_cents: Option<u64> = None;

    // Split into token clause vs money clause around " and " or "," when tokens are mentioned.
    let parts: Vec<&str> = if s.contains("token") && (s.contains(" and ") || s.contains(',')) {
        split_list_items(s)
    } else {
        vec![s]
    };

    // Recombine adjacent dollar + cent halves if "dollars and cents" appeared alongside tokens.
    let mut i = 0;
    while i < parts.len() {
        let part = parts[i];
        if i + 1 < parts.len()
            && (part.contains("dollar") || part.contains("buck"))
            && parts[i + 1].contains("cent")
        {
            let joined = format!("{} and {}", part, parts[i + 1]);
            if let Some(c) = parse_usd_cents(&joined) {
                usd_cents = Some(usd_cents.unwrap_or(0).saturating_add(c));
                i += 2;
                continue;
            }
        }
        if let Some(t) = parse_token_count(part, token_hint) {
            tokens = Some(tokens.unwrap_or(0).saturating_add(t));
        } else if let Some(c) = parse_usd_cents(part) {
            usd_cents = Some(usd_cents.unwrap_or(0).saturating_add(c));
        }
        i += 1;
    }

    (tokens, usd_cents)
}

pub(crate) fn parse_usd_cents(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }

    // "$5" or "$2.50" or "$0.25"
    if let Some(after_dollar) = s.strip_prefix('$') {
        let num = after_dollar
            .trim()
            .strip_suffix(" usd")
            .or_else(|| after_dollar.trim().strip_suffix(" dollars"))
            .unwrap_or(after_dollar.trim());
        return parse_decimal_dollars_to_cents(num);
    }

    // Combined "<dollars> dollars [and] <cents> [cents]"
    if let Some((d_part, c_part)) = s
        .split_once(" dollars and ")
        .or_else(|| s.split_once(" dollar and "))
        .or_else(|| s.split_once(" dollars "))
        .or_else(|| s.split_once(" dollar "))
    {
        let dollars = parse_whole_number(d_part)?;
        let c_clean = c_part
            .trim()
            .strip_suffix(" cents")
            .or_else(|| c_part.trim().strip_suffix(" cent"))
            .unwrap_or(c_part.trim());
        let cents = parse_whole_number(c_clean)?;
        if cents >= 100 {
            return None;
        }
        return dollars.checked_mul(100)?.checked_add(cents);
    }

    // Pure dollars: "5 dollars", "1 dollar", "2.50 dollars", "five bucks"
    for suffix in [" dollars", " dollar", " bucks", " buck", " usd"] {
        if let Some(num) = s.strip_suffix(suffix) {
            if let Some(cents) = parse_decimal_dollars_to_cents(num.trim()) {
                return Some(cents);
            }
            let dollars = parse_whole_number(num.trim())?;
            return dollars.checked_mul(100);
        }
    }

    // Pure cents: "50 cents", "fifty cents", "1 cent"
    for suffix in [" cents", " cent"] {
        if let Some(num) = s.strip_suffix(suffix) {
            return parse_whole_number(num.trim());
        }
    }

    None
}

fn parse_decimal_dollars_to_cents(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    if let Some((whole, frac)) = s.split_once('.') {
        if frac.is_empty() || frac.len() > 2 || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let d: u64 = if whole.is_empty() {
            0
        } else {
            if !whole.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            whole.parse().ok()?
        };
        let c: u64 = if frac.len() == 1 {
            frac.parse::<u64>().ok()? * 10
        } else {
            frac.parse().ok()?
        };
        d.checked_mul(100)?.checked_add(c)
    } else if s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<u64>().ok()?.checked_mul(100)
    } else {
        None
    }
}

pub(crate) fn parse_token_count(raw: &str, allow_bare: bool) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    let has_unit = s.ends_with(" tokens") || s.ends_with(" token");
    if !has_unit && !allow_bare {
        return None;
    }
    let num = s
        .strip_suffix(" tokens")
        .or_else(|| s.strip_suffix(" token"))
        .unwrap_or(s)
        .trim();

    parse_scaled_count(num)
}

fn parse_scaled_count(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    // Suffixed shorthand: "50k", "1.5k", "50 thousand", "2m", "1.25m", "2 million"
    if let Some(base) = s
        .strip_suffix(" million")
        .or_else(|| s.strip_suffix(" m"))
        .or_else(|| s.strip_suffix('m'))
    {
        return scale_decimal_or_word(base.trim(), 1_000_000);
    }
    if let Some(base) = s
        .strip_suffix(" thousand")
        .or_else(|| s.strip_suffix(" k"))
        .or_else(|| s.strip_suffix('k'))
    {
        return scale_decimal_or_word(base.trim(), 1_000);
    }
    parse_whole_number(s)
}

fn scale_decimal_or_word(raw: &str, factor: u64) -> Option<u64> {
    if let Some((whole, frac)) = raw.split_once('.') {
        if whole.is_empty()
            || frac.is_empty()
            || frac.len() > 3
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !frac.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let w = whole.parse::<u64>().ok()?;
        let denom = 10u64.pow(frac.len() as u32);
        let f = frac.parse::<u64>().ok()?;
        let scaled_whole = w.checked_mul(factor)?;
        let scaled_frac = f.checked_mul(factor / denom)?;
        scaled_whole.checked_add(scaled_frac)
    } else {
        parse_whole_number(raw)?.checked_mul(factor)
    }
}

fn parse_whole_number(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return None;
    }
    // Handle "<n> thousand" larger than crate::tools::number if needed, falling back cleanly.
    if let Some(n) = crate::tools::number(s) {
        return Some(n);
    }
    None
}

pub(crate) fn parse_duration_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    for (suffix, mult) in [
        (" hours", 3600u64),
        (" hour", 3600),
        (" hr", 3600),
        (" hrs", 3600),
        (" minutes", 60),
        (" minute", 60),
        (" mins", 60),
        (" min", 60),
        (" seconds", 1),
        (" second", 1),
        (" secs", 1),
        (" sec", 1),
    ] {
        if let Some(num) = s.strip_suffix(suffix) {
            let n = parse_whole_number(num.trim())?;
            if n > 0 {
                return n.checked_mul(mult);
            }
        }
    }
    None
}

fn format_display_name(raw: &str) -> String {
    raw.split_whitespace()
        .map(capitalize_first)
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize_first(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

fn format_task_list(ids: &[WorkItemId]) -> String {
    match ids {
        [] => "no tasks".to_owned(),
        [a] => format!("task {a}"),
        [a, b] => format!("tasks {a} and {b}"),
        many => {
            let head: Vec<String> = many[..many.len() - 1]
                .iter()
                .map(ToString::to_string)
                .collect();
            format!("tasks {}, and {}", head.join(", "), many[many.len() - 1])
        }
    }
}

fn describe_limit_spoken(limit: &BudgetLimit) -> String {
    match (limit.max_usd_cents, limit.max_tokens) {
        (Some(cents), Some(tok)) => {
            format!(
                "{} and {} tokens",
                spoken_usd_cents(cents),
                format_tokens(tok)
            )
        }
        (Some(cents), None) => spoken_usd_cents(cents),
        (None, Some(tok)) => format!("{} tokens", format_tokens(tok)),
        (None, None) => "unlimited".to_owned(),
    }
}

fn describe_limit_compact(limit: &BudgetLimit) -> String {
    match (limit.max_usd_cents, limit.max_tokens) {
        (Some(cents), Some(tok)) => {
            format!("{} • {} tok", format_usd_cents(cents), format_tokens(tok))
        }
        (Some(cents), None) => format_usd_cents(cents),
        (None, Some(tok)) => format!("{} tok", format_tokens(tok)),
        (None, None) => "unlimited".to_owned(),
    }
}

fn describe_account_spoken(label: &str, acct: &BudgetAccount) -> String {
    let usd_part = match acct.limit.max_usd_cents {
        Some(cap) => format!(
            "{} of {}",
            spoken_usd_cents(acct.usage.usd_cents),
            spoken_usd_cents(cap)
        ),
        None => spoken_usd_cents(acct.usage.usd_cents),
    };
    let tok_part = match acct.limit.max_tokens {
        Some(cap) => format!(
            "{} of {} tokens",
            format_tokens(acct.usage.tokens),
            format_tokens(cap)
        ),
        None => format!("{} tokens", format_tokens(acct.usage.tokens)),
    };
    let tail = match acct.status() {
        BudgetStatus::HardCapped => " Hard cap reached.",
        BudgetStatus::SoftWarning => " Warning: above 80%.",
        BudgetStatus::Ok => "",
    };
    format!("{label} spend is {usd_part} and {tok_part}.{tail}")
}

fn account_card_lines(acct: &BudgetAccount) -> Vec<String> {
    let usd = match acct.limit.max_usd_cents {
        Some(cap) => format!(
            "USD: {} / {} ({}%)",
            format_usd_cents(acct.usage.usd_cents),
            format_usd_cents(cap),
            acct.usd_percent().unwrap_or(0)
        ),
        None => format!("USD: {} (unlimited)", format_usd_cents(acct.usage.usd_cents)),
    };
    let tok = match acct.limit.max_tokens {
        Some(cap) => format!(
            "Tokens: {} / {} ({}%)",
            format_tokens(acct.usage.tokens),
            format_tokens(cap),
            acct.token_percent().unwrap_or(0)
        ),
        None => format!("Tokens: {} (unlimited)", format_tokens(acct.usage.tokens)),
    };
    vec![usd, tok]
}

fn spoken_error(err: &CoordinatorError) -> String {
    match err {
        CoordinatorError::Budget(BudgetError::AlreadyCapped { scope, metric, .. }) => {
            format!(
                "Blocked: {scope} {metric} hit its hard cap. Say raise {scope} budget to continue."
            )
        }
        CoordinatorError::Budget(BudgetError::HardCapExceeded { scope, metric, .. }) => {
            format!("Blocked: that spend would exceed the {scope} {metric} cap.")
        }
        CoordinatorError::Dag(DagError::CycleDetected { from, to, .. }) => {
            format!("Rejected: making task {from} depend on task {to} would create a cycle.")
        }
        CoordinatorError::Dag(DagError::AlreadyLeased { id, holder, .. }) => {
            format!("Task {id} is already checked out by {holder}.")
        }
        CoordinatorError::Dag(DagError::LeaseExpired { id, .. }) => {
            format!("The lease on task {id} has expired. Say reclaim expired leases first.")
        }
        other => format!("{other}."),
    }
}

fn atomic_write_json(path: &Path, content: &[u8]) -> Result<(), CoordinatorError> {
    crate::store::atomic_write(path, content)
        .map_err(|e| CoordinatorError::Storage(format!("failed to write {}: {e}", path.display())))
}
