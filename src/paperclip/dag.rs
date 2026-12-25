//! Dependency DAG with cycle rejection, topological ready-queue unlocking, and
//! deterministic atomic task checkout/leasing.
//!
//! All state transitions take an explicit Unix epoch timestamp (`now: u64`) so
//! lease expiry, heartbeats, and reclamation are completely deterministic.

use super::AgentRole;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Stable numeric identifier for a coordinated work item.
pub type WorkItemId = u64;

/// Default lease time-to-live (5 minutes) when none is specified.
pub const DEFAULT_LEASE_TTL_SECS: u64 = 300;

/// Default retry ceiling before a repeatedly failing or expiring item is marked failed.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 3;

/// Scheduling priority for ready work items (smaller variant = higher priority).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Critical,
    High,
    #[default]
    Normal,
    Low,
}

impl Priority {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Critical => "critical",
            Self::High => "high",
            Self::Normal => "normal",
            Self::Low => "low",
        }
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Lifecycle status of a work item in the DAG.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStatus {
    /// Waiting on one or more unfinished dependencies.
    Blocked,
    /// All dependencies are complete; eligible for atomic checkout.
    Ready,
    /// Exclusively held by an agent under an active lease.
    Leased,
    /// Finished successfully; downstream dependents may unlock.
    Completed,
    /// Terminally failed (non-retryable or attempt ceiling reached).
    Failed,
    /// Cancelled by the user or coordinator.
    Cancelled,
}

impl WorkStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Ready => "ready",
            Self::Leased => "leased",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for WorkStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Exclusive time-bounded lease held by an agent on one work item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    /// Monotonic fencing token identifying this exact checkout attempt.
    pub lease_id: u64,
    pub work_item_id: WorkItemId,
    pub agent_id: String,
    pub acquired_at: u64,
    pub last_heartbeat_at: u64,
    pub expires_at: u64,
    pub ttl_secs: u64,
}

impl Lease {
    /// Returns `true` when `now` has reached or passed the lease deadline.
    pub const fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }

    /// Seconds remaining before expiry at `now` (zero if already expired).
    pub const fn remaining_secs(&self, now: u64) -> u64 {
        self.expires_at.saturating_sub(now)
    }
}

/// Input specification for creating a new work item in the DAG.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewWorkItem {
    pub title: String,
    pub description: String,
    pub priority: Priority,
    pub required_role: Option<AgentRole>,
    pub required_capabilities: Vec<String>,
    pub assigned_agent: Option<String>,
    pub depends_on: Vec<WorkItemId>,
    pub max_attempts: u32,
}

impl NewWorkItem {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            description: String::new(),
            priority: Priority::Normal,
            required_role: None,
            required_capabilities: Vec::new(),
            assigned_agent: None,
            depends_on: Vec::new(),
            max_attempts: DEFAULT_MAX_ATTEMPTS,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_priority(mut self, priority: Priority) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_required_role(mut self, role: AgentRole) -> Self {
        self.required_role = Some(role);
        self
    }

    pub fn with_required_capabilities<I, S>(mut self, caps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required_capabilities = caps.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_assigned_agent(mut self, agent_id: impl Into<String>) -> Self {
        self.assigned_agent = Some(agent_id.into());
        self
    }

    pub fn with_depends_on<I: IntoIterator<Item = WorkItemId>>(mut self, deps: I) -> Self {
        self.depends_on = deps.into_iter().collect();
        self
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }
}

/// A persisted node in the coordinated work DAG.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItem {
    pub id: WorkItemId,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_role: Option<AgentRole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_agent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<WorkItemId>,
    pub status: WorkStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    pub attempts: u32,
    pub max_attempts: u32,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Record produced when an expired lease is reclaimed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReclaimedLease {
    pub work_item_id: WorkItemId,
    pub lease_id: u64,
    pub previous_agent_id: String,
    pub expired_at: u64,
    pub requeued: bool,
}

/// Errors produced by DAG mutations, cycle checks, or lease operations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagError {
    EmptyTitle,
    ItemNotFound(WorkItemId),
    DependencyNotFound {
        item: Option<WorkItemId>,
        dependency: WorkItemId,
    },
    SelfDependency(WorkItemId),
    CycleDetected {
        from: WorkItemId,
        to: WorkItemId,
        cycle: Vec<WorkItemId>,
    },
    CannotModifyStatus {
        id: WorkItemId,
        status: WorkStatus,
    },
    NotReady {
        id: WorkItemId,
        status: WorkStatus,
    },
    AlreadyLeased {
        id: WorkItemId,
        holder: String,
        expires_at: u64,
    },
    NotLeased(WorkItemId),
    LeaseMismatch {
        id: WorkItemId,
        expected_agent: String,
        actual_agent: String,
    },
    StaleLeaseToken {
        id: WorkItemId,
        expected_lease_id: u64,
        actual_lease_id: u64,
    },
    LeaseExpired {
        id: WorkItemId,
        expired_at: u64,
        now: u64,
    },
    InvalidTtl,
    PinnedToOtherAgent {
        id: WorkItemId,
        pinned_agent: String,
        requester: String,
    },
    RoleMismatch {
        id: WorkItemId,
        required: String,
        actual: String,
    },
    MissingCapabilities {
        id: WorkItemId,
        missing: Vec<String>,
    },
    CorruptState(String),
}

impl fmt::Display for DagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTitle => f.write_str("task title cannot be empty"),
            Self::ItemNotFound(id) => write!(f, "task {id} was not found"),
            Self::DependencyNotFound {
                item: Some(id),
                dependency,
            } => write!(f, "task {id} depends on unknown task {dependency}"),
            Self::DependencyNotFound {
                item: None,
                dependency,
            } => write!(f, "dependency task {dependency} was not found"),
            Self::SelfDependency(id) => write!(f, "task {id} cannot depend on itself"),
            Self::CycleDetected { from, to, cycle } => {
                let chain = cycle
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(" -> ");
                write!(
                    f,
                    "adding dependency task {from} on task {to} creates a cycle ({chain})"
                )
            }
            Self::CannotModifyStatus { id, status } => {
                write!(f, "cannot modify task {id} while it is {status}")
            }
            Self::NotReady { id, status } => {
                write!(f, "task {id} is {status} and not ready for checkout")
            }
            Self::AlreadyLeased {
                id,
                holder,
                expires_at,
            } => write!(
                f,
                "task {id} is already leased by {holder} until {expires_at}"
            ),
            Self::NotLeased(id) => write!(f, "task {id} is not currently leased"),
            Self::LeaseMismatch {
                id,
                expected_agent,
                actual_agent,
            } => write!(
                f,
                "task {id} is leased by {expected_agent}, not {actual_agent}"
            ),
            Self::StaleLeaseToken {
                id,
                expected_lease_id,
                actual_lease_id,
            } => write!(
                f,
                "stale lease token {actual_lease_id} for task {id} (active lease is {expected_lease_id})"
            ),
            Self::LeaseExpired {
                id,
                expired_at,
                now,
            } => write!(
                f,
                "lease for task {id} expired at {expired_at} (current time {now})"
            ),
            Self::InvalidTtl => f.write_str("lease TTL must be at least 1 second"),
            Self::PinnedToOtherAgent {
                id,
                pinned_agent,
                requester,
            } => write!(
                f,
                "task {id} is assigned to {pinned_agent}, not {requester}"
            ),
            Self::RoleMismatch {
                id,
                required,
                actual,
            } => write!(
                f,
                "task {id} requires role {required}, but agent has role {actual}"
            ),
            Self::MissingCapabilities { id, missing } => write!(
                f,
                "task {id} requires missing capabilities: {}",
                missing.join(", ")
            ),
            Self::CorruptState(reason) => write!(f, "corrupt DAG state: {reason}"),
        }
    }
}

impl std::error::Error for DagError {}

/// Acyclic task graph with deterministic ready-queue scheduling and exclusive leases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkDag {
    next_item_id: WorkItemId,
    next_lease_id: u64,
    default_lease_ttl_secs: u64,
    #[serde(default)]
    items: BTreeMap<WorkItemId, WorkItem>,
}

impl Default for WorkDag {
    fn default() -> Self {
        Self::new(DEFAULT_LEASE_TTL_SECS)
    }
}

impl WorkDag {
    pub fn new(default_lease_ttl_secs: u64) -> Self {
        Self {
            next_item_id: 1,
            next_lease_id: 1,
            default_lease_ttl_secs: default_lease_ttl_secs.max(1),
            items: BTreeMap::new(),
        }
    }

    pub const fn default_lease_ttl_secs(&self) -> u64 {
        self.default_lease_ttl_secs
    }

    pub fn set_default_lease_ttl_secs(&mut self, ttl_secs: u64) -> Result<(), DagError> {
        if ttl_secs == 0 {
            return Err(DagError::InvalidTtl);
        }
        self.default_lease_ttl_secs = ttl_secs;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn item(&self, id: WorkItemId) -> Option<&WorkItem> {
        self.items.get(&id)
    }

    pub fn items(&self) -> impl Iterator<Item = &WorkItem> {
        self.items.values()
    }

    /// Adds a new work item to the DAG. Starts `Ready` if all dependencies are already
    /// `Completed` (or there are none), otherwise `Blocked`.
    pub fn add_item(&mut self, spec: NewWorkItem, now: u64) -> Result<WorkItem, DagError> {
        let title = spec.title.trim().to_owned();
        if title.is_empty() {
            return Err(DagError::EmptyTitle);
        }
        let mut deps = BTreeSet::new();
        for dep in spec.depends_on {
            if !self.items.contains_key(&dep) {
                return Err(DagError::DependencyNotFound {
                    item: None,
                    dependency: dep,
                });
            }
            deps.insert(dep);
        }
        let depends_on: Vec<WorkItemId> = deps.into_iter().collect();
        let all_done = depends_on
            .iter()
            .all(|dep| self.items[dep].status == WorkStatus::Completed);
        let status = if all_done {
            WorkStatus::Ready
        } else {
            WorkStatus::Blocked
        };

        let id = self.next_item_id;
        self.next_item_id = self
            .next_item_id
            .checked_add(1)
            .ok_or_else(|| DagError::CorruptState("work item ID overflow".to_owned()))?;

        let required_capabilities = normalize_capabilities(spec.required_capabilities);
        let item = WorkItem {
            id,
            title,
            description: spec.description.trim().to_owned(),
            priority: spec.priority,
            required_role: spec.required_role,
            required_capabilities,
            assigned_agent: spec.assigned_agent,
            depends_on,
            status,
            lease: None,
            attempts: 0,
            max_attempts: spec.max_attempts.max(1),
            created_at: now,
            updated_at: now,
            completed_at: None,
            output: None,
            last_error: None,
        };
        self.items.insert(id, item.clone());
        Ok(item)
    }

    /// Declares that `item_id` depends on `depends_on` (`depends_on` must complete first).
    ///
    /// Rejects self-dependencies, unknown IDs, modifications to leased/completed/cancelled items,
    /// and any edge that would introduce a cycle.
    pub fn add_dependency(
        &mut self,
        item_id: WorkItemId,
        depends_on: WorkItemId,
        now: u64,
    ) -> Result<(), DagError> {
        if item_id == depends_on {
            return Err(DagError::SelfDependency(item_id));
        }
        let item_status = self
            .items
            .get(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?
            .status;
        if matches!(
            item_status,
            WorkStatus::Leased | WorkStatus::Completed | WorkStatus::Cancelled
        ) {
            return Err(DagError::CannotModifyStatus {
                id: item_id,
                status: item_status,
            });
        }
        let dep_status = self
            .items
            .get(&depends_on)
            .ok_or(DagError::DependencyNotFound {
                item: Some(item_id),
                dependency: depends_on,
            })?
            .status;

        if self.items[&item_id].depends_on.contains(&depends_on) {
            return Ok(());
        }

        // Adding `item_id -> depends_on` creates a cycle iff `depends_on` already reaches `item_id`.
        if let Some(mut chain) = self.dependency_chain(depends_on, item_id) {
            chain.insert(0, item_id);
            return Err(DagError::CycleDetected {
                from: item_id,
                to: depends_on,
                cycle: chain,
            });
        }

        let item = self.items.get_mut(&item_id).expect("verified above");
        item.depends_on.push(depends_on);
        item.depends_on.sort_unstable();
        item.depends_on.dedup();
        if item.status == WorkStatus::Ready && dep_status != WorkStatus::Completed {
            item.status = WorkStatus::Blocked;
        }
        item.updated_at = now;
        Ok(())
    }

    /// Removes a dependency edge and unlocks `item_id` to `Ready` if all remaining dependencies
    /// are completed.
    pub fn remove_dependency(
        &mut self,
        item_id: WorkItemId,
        depends_on: WorkItemId,
        now: u64,
    ) -> Result<bool, DagError> {
        let item_status = self
            .items
            .get(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?
            .status;
        if matches!(
            item_status,
            WorkStatus::Leased | WorkStatus::Completed | WorkStatus::Cancelled
        ) {
            return Err(DagError::CannotModifyStatus {
                id: item_id,
                status: item_status,
            });
        }
        let removed = {
            let item = self.items.get_mut(&item_id).expect("verified above");
            let before = item.depends_on.len();
            item.depends_on.retain(|&dep| dep != depends_on);
            item.depends_on.len() < before
        };
        if !removed {
            return Ok(false);
        }
        let unlocked = self.refresh_blocked_item(item_id, now);
        Ok(unlocked)
    }

    /// Pins or unpins an existing task to a specific agent.
    pub fn assign(
        &mut self,
        item_id: WorkItemId,
        agent_id: Option<String>,
        now: u64,
    ) -> Result<(), DagError> {
        let item = self
            .items
            .get_mut(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?;
        if matches!(item.status, WorkStatus::Completed | WorkStatus::Cancelled) {
            return Err(DagError::CannotModifyStatus {
                id: item_id,
                status: item.status,
            });
        }
        item.assigned_agent = agent_id;
        item.updated_at = now;
        Ok(())
    }

    /// Returns all work items that directly depend on `id`.
    pub fn dependents_of(&self, id: WorkItemId) -> Vec<WorkItemId> {
        self.items
            .values()
            .filter(|item| item.depends_on.contains(&id))
            .map(|item| item.id)
            .collect()
    }

    /// Computes a deterministic topological order (dependencies before dependents),
    /// prioritizing higher-priority and older items whenever multiple nodes are unlocked.
    pub fn topological_order(&self) -> Result<Vec<WorkItemId>, DagError> {
        let mut indegree: BTreeMap<WorkItemId, usize> = BTreeMap::new();
        let mut children: BTreeMap<WorkItemId, Vec<WorkItemId>> = BTreeMap::new();
        for (&id, item) in &self.items {
            indegree.insert(id, item.depends_on.len());
            for &dep in &item.depends_on {
                if !self.items.contains_key(&dep) {
                    return Err(DagError::DependencyNotFound {
                        item: Some(id),
                        dependency: dep,
                    });
                }
                children.entry(dep).or_default().push(id);
            }
        }

        let mut ready: BTreeSet<(Priority, u64, WorkItemId)> = BTreeSet::new();
        for (&id, &deg) in &indegree {
            if deg == 0 {
                let item = &self.items[&id];
                ready.insert((item.priority, item.created_at, id));
            }
        }

        let mut order = Vec::with_capacity(self.items.len());
        while let Some((_, _, id)) = ready.pop_first() {
            order.push(id);
            if let Some(deps) = children.get(&id) {
                for &child_id in deps {
                    let deg = indegree.get_mut(&child_id).expect("child exists");
                    *deg -= 1;
                    if *deg == 0 {
                        let child = &self.items[&child_id];
                        ready.insert((child.priority, child.created_at, child_id));
                    }
                }
            }
        }

        if order.len() != self.items.len() {
            let stuck = indegree
                .into_iter()
                .find(|&(_, deg)| deg > 0)
                .map(|(id, _)| id)
                .unwrap_or(0);
            let cycle = self.find_any_cycle(stuck);
            let to = cycle.get(1).copied().unwrap_or(stuck);
            return Err(DagError::CycleDetected {
                from: stuck,
                to,
                cycle,
            });
        }

        Ok(order)
    }

    /// Returns all currently `Ready` items ordered by `(priority, created_at, id)`.
    pub fn ready_queue(&self) -> Vec<&WorkItem> {
        let mut ready: Vec<&WorkItem> = self
            .items
            .values()
            .filter(|item| item.status == WorkStatus::Ready)
            .collect();
        ready.sort_by_key(|item| (item.priority, item.created_at, item.id));
        ready
    }

    /// Returns all currently active lease records ordered by work item ID.
    pub fn active_leases(&self) -> Vec<&Lease> {
        self.items
            .values()
            .filter_map(|item| {
                if item.status == WorkStatus::Leased {
                    item.lease.as_ref()
                } else {
                    None
                }
            })
            .collect()
    }

    /// Atomically checks out a specific work item for `agent_id`, returning an exclusive fenced lease.
    pub fn checkout(
        &mut self,
        item_id: WorkItemId,
        agent_id: &str,
        agent_role: Option<&AgentRole>,
        agent_capabilities: &[String],
        ttl_secs: Option<u64>,
        now: u64,
    ) -> Result<Lease, DagError> {
        let ttl = ttl_secs.unwrap_or(self.default_lease_ttl_secs);
        if ttl == 0 {
            return Err(DagError::InvalidTtl);
        }
        let item = self
            .items
            .get(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?;

        match item.status {
            WorkStatus::Ready => {}
            WorkStatus::Leased => {
                if let Some(lease) = &item.lease {
                    return Err(DagError::AlreadyLeased {
                        id: item_id,
                        holder: lease.agent_id.clone(),
                        expires_at: lease.expires_at,
                    });
                }
                return Err(DagError::NotReady {
                    id: item_id,
                    status: item.status,
                });
            }
            other => {
                return Err(DagError::NotReady {
                    id: item_id,
                    status: other,
                });
            }
        }

        check_eligibility(item, agent_id, agent_role, agent_capabilities)?;

        let lease_id = self.next_lease_id;
        self.next_lease_id = self
            .next_lease_id
            .checked_add(1)
            .ok_or_else(|| DagError::CorruptState("lease ID overflow".to_owned()))?;

        let lease = Lease {
            lease_id,
            work_item_id: item_id,
            agent_id: agent_id.to_owned(),
            acquired_at: now,
            last_heartbeat_at: now,
            expires_at: now.saturating_add(ttl),
            ttl_secs: ttl,
        };
        let item = self.items.get_mut(&item_id).expect("verified above");
        item.status = WorkStatus::Leased;
        item.attempts = item.attempts.saturating_add(1);
        item.lease = Some(lease.clone());
        item.updated_at = now;
        Ok(lease)
    }

    /// Atomically checks out the highest-priority `Ready` item eligible for the given agent.
    pub fn checkout_next(
        &mut self,
        agent_id: &str,
        agent_role: Option<&AgentRole>,
        agent_capabilities: &[String],
        ttl_secs: Option<u64>,
        now: u64,
    ) -> Result<Option<Lease>, DagError> {
        let candidate = self
            .ready_queue()
            .into_iter()
            .find(|item| check_eligibility(item, agent_id, agent_role, agent_capabilities).is_ok())
            .map(|item| item.id);

        match candidate {
            Some(id) => self
                .checkout(id, agent_id, agent_role, agent_capabilities, ttl_secs, now)
                .map(Some),
            None => Ok(None),
        }
    }

    /// Renews an active lease at timestamp `now`, verifying both agent identity and fencing token.
    pub fn heartbeat(
        &mut self,
        item_id: WorkItemId,
        agent_id: &str,
        lease_id: u64,
        extend_ttl_secs: Option<u64>,
        now: u64,
    ) -> Result<Lease, DagError> {
        let item = self
            .items
            .get_mut(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?;
        let lease = verify_active_lease(item, agent_id, lease_id, now)?;
        let ttl = extend_ttl_secs.unwrap_or(lease.ttl_secs);
        if ttl == 0 {
            return Err(DagError::InvalidTtl);
        }
        lease.ttl_secs = ttl;
        lease.last_heartbeat_at = now;
        lease.expires_at = now.saturating_add(ttl);
        let updated = lease.clone();
        item.updated_at = now;
        Ok(updated)
    }

    /// Completes a leased work item and unlocks any downstream blocked dependents whose
    /// prerequisites are now all `Completed`. Returns the sorted list of newly unlocked IDs.
    pub fn complete(
        &mut self,
        item_id: WorkItemId,
        agent_id: &str,
        lease_id: u64,
        output: impl Into<String>,
        now: u64,
    ) -> Result<Vec<WorkItemId>, DagError> {
        {
            let item = self
                .items
                .get_mut(&item_id)
                .ok_or(DagError::ItemNotFound(item_id))?;
            verify_active_lease(item, agent_id, lease_id, now)?;
            item.status = WorkStatus::Completed;
            item.lease = None;
            item.output = Some(output.into());
            item.completed_at = Some(now);
            item.updated_at = now;
        }

        let dependents = self.dependents_of(item_id);
        let mut unlocked = Vec::new();
        for dep_id in dependents {
            if self.refresh_blocked_item(dep_id, now) {
                unlocked.push(dep_id);
            }
        }
        unlocked.sort_unstable();
        Ok(unlocked)
    }

    /// Fails an active leased attempt.
    ///
    /// If `retryable` is `true` and `attempts < max_attempts`, the item returns to `Ready`;
    /// otherwise it transitions to `Failed`.
    pub fn fail(
        &mut self,
        item_id: WorkItemId,
        agent_id: &str,
        lease_id: u64,
        error: impl Into<String>,
        retryable: bool,
        now: u64,
    ) -> Result<WorkStatus, DagError> {
        let item = self
            .items
            .get_mut(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?;
        verify_active_lease(item, agent_id, lease_id, now)?;
        item.lease = None;
        item.last_error = Some(error.into());
        item.updated_at = now;
        item.status = if retryable && item.attempts < item.max_attempts {
            WorkStatus::Ready
        } else {
            WorkStatus::Failed
        };
        Ok(item.status)
    }

    /// Scans all active leases against explicit timestamp `now` and reclaims any expired ones.
    ///
    /// Expired items with remaining attempts return to `Ready`; items that exhausted
    /// `max_attempts` transition to `Failed`.
    pub fn reclaim_expired_leases(&mut self, now: u64) -> Vec<ReclaimedLease> {
        let mut reclaimed = Vec::new();
        for item in self.items.values_mut() {
            if item.status != WorkStatus::Leased {
                continue;
            }
            let expired = item
                .lease
                .as_ref()
                .is_some_and(|lease| lease.is_expired(now));
            if !expired {
                continue;
            }
            let lease = item.lease.take().expect("checked above");
            let requeued = item.attempts < item.max_attempts;
            item.status = if requeued {
                WorkStatus::Ready
            } else {
                WorkStatus::Failed
            };
            item.last_error = Some(format!(
                "lease {} held by {} expired at {}",
                lease.lease_id, lease.agent_id, lease.expires_at
            ));
            item.updated_at = now;
            reclaimed.push(ReclaimedLease {
                work_item_id: item.id,
                lease_id: lease.lease_id,
                previous_agent_id: lease.agent_id,
                expired_at: lease.expires_at,
                requeued,
            });
        }
        reclaimed
    }

    /// Releases all leases currently held by `agent_id` (e.g. when pausing or retiring the agent),
    /// returning those items to `Ready`.
    pub fn release_agent_leases(&mut self, agent_id: &str, now: u64) -> Vec<WorkItemId> {
        let mut released = Vec::new();
        for item in self.items.values_mut() {
            if item.status == WorkStatus::Leased
                && item
                    .lease
                    .as_ref()
                    .is_some_and(|lease| lease.agent_id == agent_id)
            {
                item.lease = None;
                item.status = WorkStatus::Ready;
                item.updated_at = now;
                released.push(item.id);
            }
        }
        released
    }

    /// Cancels a non-completed work item and drops any active lease.
    pub fn cancel(&mut self, item_id: WorkItemId, now: u64) -> Result<(), DagError> {
        let item = self
            .items
            .get_mut(&item_id)
            .ok_or(DagError::ItemNotFound(item_id))?;
        if item.status == WorkStatus::Completed {
            return Err(DagError::CannotModifyStatus {
                id: item_id,
                status: item.status,
            });
        }
        item.lease = None;
        item.status = WorkStatus::Cancelled;
        item.updated_at = now;
        Ok(())
    }

    /// Reopens a `Failed` or `Cancelled` work item with fresh retry headroom, setting it
    /// to `Ready` if all dependencies are `Completed` or `Blocked` otherwise.
    pub fn reopen(&mut self, item_id: WorkItemId, now: u64) -> Result<WorkStatus, DagError> {
        let deps = {
            let item = self
                .items
                .get(&item_id)
                .ok_or(DagError::ItemNotFound(item_id))?;
            if !matches!(item.status, WorkStatus::Failed | WorkStatus::Cancelled) {
                return Err(DagError::CannotModifyStatus {
                    id: item_id,
                    status: item.status,
                });
            }
            item.depends_on.clone()
        };
        let all_done = deps.iter().all(|dep| {
            self.items
                .get(dep)
                .is_some_and(|parent| parent.status == WorkStatus::Completed)
        });
        let item = self.items.get_mut(&item_id).expect("verified above");
        if item.attempts >= item.max_attempts {
            item.max_attempts = item.attempts.saturating_add(DEFAULT_MAX_ATTEMPTS);
        }
        item.lease = None;
        item.status = if all_done {
            WorkStatus::Ready
        } else {
            WorkStatus::Blocked
        };
        item.updated_at = now;
        Ok(item.status)
    }

    /// Validates invariants across the entire graph (used when loading persisted state).
    pub fn validate(&self) -> Result<(), DagError> {
        if self.default_lease_ttl_secs == 0 {
            return Err(DagError::InvalidTtl);
        }
        if self.next_item_id == 0 {
            return Err(DagError::CorruptState(
                "next_item_id must be at least 1".to_owned(),
            ));
        }
        if self.next_lease_id == 0 {
            return Err(DagError::CorruptState(
                "next_lease_id must be at least 1".to_owned(),
            ));
        }
        if let Some(&max_id) = self.items.keys().next_back()
            && self.next_item_id <= max_id
        {
            return Err(DagError::CorruptState(format!(
                "next_item_id {} must exceed highest item id {}",
                self.next_item_id, max_id
            )));
        }
        for (&id, item) in &self.items {
            if item.id != id {
                return Err(DagError::CorruptState(format!(
                    "mismatched item key {id} vs id {}",
                    item.id
                )));
            }
            if item.depends_on.contains(&id) {
                return Err(DagError::SelfDependency(id));
            }
            match item.status {
                WorkStatus::Leased => {
                    let lease = item.lease.as_ref().ok_or_else(|| {
                        DagError::CorruptState(format!("leased task {id} missing lease record"))
                    })?;
                    if lease.work_item_id != id {
                        return Err(DagError::CorruptState(format!(
                            "lease work_item_id {} does not match task {id}",
                            lease.work_item_id
                        )));
                    }
                    if lease.lease_id >= self.next_lease_id {
                        return Err(DagError::CorruptState(format!(
                            "active lease_id {} must be below next_lease_id {}",
                            lease.lease_id, self.next_lease_id
                        )));
                    }
                }
                _ if item.lease.is_some() => {
                    return Err(DagError::CorruptState(format!(
                        "non-leased task {id} ({}) carries a lease record",
                        item.status
                    )));
                }
                _ => {}
            }
        }
        self.topological_order()?;
        Ok(())
    }

    fn refresh_blocked_item(&mut self, item_id: WorkItemId, now: u64) -> bool {
        let Some(item) = self.items.get(&item_id) else {
            return false;
        };
        if item.status != WorkStatus::Blocked {
            return false;
        }
        let all_done = item.depends_on.iter().all(|dep| {
            self.items
                .get(dep)
                .is_some_and(|parent| parent.status == WorkStatus::Completed)
        });
        if all_done {
            let item = self.items.get_mut(&item_id).expect("checked above");
            item.status = WorkStatus::Ready;
            item.updated_at = now;
            return true;
        }
        false
    }

    /// Finds a dependency chain from `start` to `target` following `depends_on` edges.
    fn dependency_chain(&self, start: WorkItemId, target: WorkItemId) -> Option<Vec<WorkItemId>> {
        let mut stack = vec![(start, vec![start])];
        let mut visited = BTreeSet::new();
        while let Some((node, trail)) = stack.pop() {
            if node == target {
                return Some(trail);
            }
            if !visited.insert(node) {
                continue;
            }
            if let Some(item) = self.items.get(&node) {
                for &dep in &item.depends_on {
                    let mut next = trail.clone();
                    next.push(dep);
                    stack.push((dep, next));
                }
            }
        }
        None
    }

    fn find_any_cycle(&self, start: WorkItemId) -> Vec<WorkItemId> {
        let mut state: BTreeMap<WorkItemId, u8> = BTreeMap::new(); // 0=unvisited, 1=visiting, 2=done
        let mut trail: Vec<WorkItemId> = Vec::new();
        let mut roots: Vec<WorkItemId> = vec![start];
        roots.extend(self.items.keys().copied().filter(|&id| id != start));

        for root in roots {
            if state.get(&root).copied().unwrap_or(0) != 0 {
                continue;
            }
            if let Some(cycle) = self.dfs_cycle(root, &mut state, &mut trail) {
                return cycle;
            }
        }
        vec![start]
    }

    fn dfs_cycle(
        &self,
        node: WorkItemId,
        state: &mut BTreeMap<WorkItemId, u8>,
        trail: &mut Vec<WorkItemId>,
    ) -> Option<Vec<WorkItemId>> {
        state.insert(node, 1);
        trail.push(node);
        if let Some(item) = self.items.get(&node) {
            for &dep in &item.depends_on {
                match state.get(&dep).copied().unwrap_or(0) {
                    1 => {
                        if let Some(pos) = trail.iter().position(|&n| n == dep) {
                            let mut cycle = trail[pos..].to_vec();
                            cycle.push(dep);
                            return Some(cycle);
                        }
                    }
                    0 => {
                        if let Some(cycle) = self.dfs_cycle(dep, state, trail) {
                            return Some(cycle);
                        }
                    }
                    _ => {}
                }
            }
        }
        trail.pop();
        state.insert(node, 2);
        None
    }
}

fn verify_active_lease<'a>(
    item: &'a mut WorkItem,
    agent_id: &str,
    lease_id: u64,
    now: u64,
) -> Result<&'a mut Lease, DagError> {
    if item.status != WorkStatus::Leased {
        return Err(DagError::NotLeased(item.id));
    }
    let Some(lease) = item.lease.as_mut() else {
        return Err(DagError::NotLeased(item.id));
    };
    if lease.agent_id != agent_id {
        return Err(DagError::LeaseMismatch {
            id: item.id,
            expected_agent: lease.agent_id.clone(),
            actual_agent: agent_id.to_owned(),
        });
    }
    if lease.lease_id != lease_id {
        return Err(DagError::StaleLeaseToken {
            id: item.id,
            expected_lease_id: lease.lease_id,
            actual_lease_id: lease_id,
        });
    }
    if lease.is_expired(now) {
        return Err(DagError::LeaseExpired {
            id: item.id,
            expired_at: lease.expires_at,
            now,
        });
    }
    Ok(lease)
}

fn check_eligibility(
    item: &WorkItem,
    agent_id: &str,
    agent_role: Option<&AgentRole>,
    agent_capabilities: &[String],
) -> Result<(), DagError> {
    if let Some(pinned) = &item.assigned_agent
        && pinned != agent_id
    {
        return Err(DagError::PinnedToOtherAgent {
            id: item.id,
            pinned_agent: pinned.clone(),
            requester: agent_id.to_owned(),
        });
    }
    if let Some(required) = &item.required_role
        && agent_role != Some(required)
    {
        return Err(DagError::RoleMismatch {
            id: item.id,
            required: required.to_string(),
            actual: agent_role
                .map(ToString::to_string)
                .unwrap_or_else(|| "none".to_owned()),
        });
    }
    if !item.required_capabilities.is_empty() {
        let missing: Vec<String> = item
            .required_capabilities
            .iter()
            .filter(|req| {
                !agent_capabilities
                    .iter()
                    .any(|have| have.eq_ignore_ascii_case(req))
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(DagError::MissingCapabilities {
                id: item.id,
                missing,
            });
        }
    }
    Ok(())
}

pub(crate) fn normalize_capabilities<I, S>(caps: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut set = BTreeSet::new();
    for cap in caps {
        let norm = cap.as_ref().trim().to_ascii_lowercase();
        if !norm.is_empty() {
            set.insert(norm);
        }
    }
    set.into_iter().collect()
}
