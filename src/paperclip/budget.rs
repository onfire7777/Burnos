//! Per-agent and global token and USD-cent budgets with 80% soft warnings
//! and hard-cap enforcement.
//!
//! All arithmetic uses exact integers (`u64` / `u128`) so rounding drift never
//! bypasses a cap. Crossing a hard cap blocks further checkouts and spends
//! until the affected cap is explicitly raised.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Default soft-warning threshold as a percentage of the hard cap.
pub const DEFAULT_SOFT_WARN_PERCENT: u8 = 80;

/// Configured token and USD-cent caps for one scope (global or a single agent).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLimit {
    /// Maximum allowed tokens. `None` means unlimited. `Some(0)` freezes spend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// Maximum allowed spend in integer USD cents. `None` means unlimited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_usd_cents: Option<u64>,
    /// Percentage threshold (1..=99) that triggers a soft warning. Defaults to 80.
    #[serde(default = "default_soft_warn_pct")]
    pub soft_warn_pct: u8,
}

fn default_soft_warn_pct() -> u8 {
    DEFAULT_SOFT_WARN_PERCENT
}

impl Default for BudgetLimit {
    fn default() -> Self {
        Self::unlimited()
    }
}

impl BudgetLimit {
    /// Creates a limit with optional token and USD-cent caps at the 80% soft warning threshold.
    pub const fn new(max_tokens: Option<u64>, max_usd_cents: Option<u64>) -> Self {
        Self {
            max_tokens,
            max_usd_cents,
            soft_warn_pct: DEFAULT_SOFT_WARN_PERCENT,
        }
    }

    /// Creates an uncapped budget.
    pub const fn unlimited() -> Self {
        Self::new(None, None)
    }

    /// Creates a token-only budget limit.
    pub const fn tokens(max_tokens: u64) -> Self {
        Self::new(Some(max_tokens), None)
    }

    /// Creates a USD-cent-only budget limit.
    pub const fn usd_cents(max_usd_cents: u64) -> Self {
        Self::new(None, Some(max_usd_cents))
    }

    /// Overrides the soft-warning percentage (clamped into `1..=99`).
    pub const fn with_soft_warn_pct(mut self, pct: u8) -> Self {
        self.soft_warn_pct = if pct < 1 {
            1
        } else if pct > 99 {
            99
        } else {
            pct
        };
        self
    }

    /// Effective soft-warning threshold clamped into `1..=99`.
    pub const fn effective_soft_warn_pct(&self) -> u8 {
        if self.soft_warn_pct < 1 {
            1
        } else if self.soft_warn_pct > 99 {
            99
        } else {
            self.soft_warn_pct
        }
    }

    /// Returns `true` if neither token nor USD-cent caps are configured.
    pub const fn is_unlimited(&self) -> bool {
        self.max_tokens.is_none() && self.max_usd_cents.is_none()
    }
}

/// Cumulative usage recorded against a budget account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetUsage {
    pub tokens: u64,
    pub usd_cents: u64,
    pub calls: u64,
}

/// Dimension tracked by a budget cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetMetric {
    Tokens,
    UsdCents,
}

impl fmt::Display for BudgetMetric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tokens => f.write_str("tokens"),
            Self::UsdCents => f.write_str("USD budget"),
        }
    }
}

/// Identifies whether a budget event applies globally or to a specific agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetScope {
    Global,
    Agent(String),
}

impl fmt::Display for BudgetScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Global => f.write_str("global"),
            Self::Agent(id) => write!(f, "agent {id}"),
        }
    }
}

/// Current enforcement state of a budget account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStatus {
    Ok,
    SoftWarning,
    HardCapped,
}

/// A soft-warning or hard-cap notification surfaced to the voice layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetAlert {
    pub scope: BudgetScope,
    pub metric: BudgetMetric,
    pub used: u64,
    pub limit: u64,
    pub percent: u8,
    pub hard_capped: bool,
}

impl BudgetAlert {
    /// Concise spoken alert for voice playback.
    pub fn spoken(&self) -> String {
        let who = match &self.scope {
            BudgetScope::Global => "Global".to_owned(),
            BudgetScope::Agent(id) => format!("Agent {id}"),
        };
        let amount = match self.metric {
            BudgetMetric::Tokens => {
                format!(
                    "{} of {} tokens",
                    format_tokens(self.used),
                    format_tokens(self.limit)
                )
            }
            BudgetMetric::UsdCents => {
                format!(
                    "{} of {}",
                    spoken_usd_cents(self.used),
                    spoken_usd_cents(self.limit)
                )
            }
        };
        if self.hard_capped {
            format!("{who} hit its hard budget cap ({amount}). Raise the budget to continue.")
        } else {
            format!("{who} reached {}% of budget ({amount}).", self.percent)
        }
    }
}

/// Failure returned when a checkout, spend, or limit update violates budget rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetError {
    AlreadyCapped {
        scope: BudgetScope,
        metric: BudgetMetric,
        used: u64,
        limit: u64,
    },
    HardCapExceeded {
        scope: BudgetScope,
        metric: BudgetMetric,
        used: u64,
        attempted: u64,
        limit: u64,
    },
    Overflow {
        scope: BudgetScope,
        metric: BudgetMetric,
    },
    InvalidLimit {
        reason: String,
    },
}

impl fmt::Display for BudgetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyCapped {
                scope,
                metric,
                used,
                limit,
            } => write!(
                f,
                "{scope} {metric} is at its hard cap ({used}/{limit}); raise the budget to continue"
            ),
            Self::HardCapExceeded {
                scope,
                metric,
                used,
                attempted,
                limit,
            } => write!(
                f,
                "{scope} {metric} hard cap exceeded: used {used} plus {attempted} exceeds limit {limit}"
            ),
            Self::Overflow { scope, metric } => {
                write!(f, "{scope} {metric} counter overflow")
            }
            Self::InvalidLimit { reason } => write!(f, "invalid budget limit: {reason}"),
        }
    }
}

impl std::error::Error for BudgetError {}

/// Outcome of a recorded spend across both agent and global accounts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendReceipt {
    pub agent_id: String,
    pub tokens: u64,
    pub usd_cents: u64,
    pub agent_status: BudgetStatus,
    pub global_status: BudgetStatus,
    pub alerts: Vec<BudgetAlert>,
}

/// Account tracking configured caps, cumulative usage, and alert flags for one scope.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetAccount {
    pub limit: BudgetLimit,
    pub usage: BudgetUsage,
    #[serde(default)]
    pub soft_warned_tokens: bool,
    #[serde(default)]
    pub soft_warned_usd: bool,
    #[serde(default)]
    pub hard_blocked: bool,
}

impl BudgetAccount {
    pub fn new(limit: BudgetLimit) -> Self {
        let mut acct = Self {
            limit,
            usage: BudgetUsage::default(),
            soft_warned_tokens: false,
            soft_warned_usd: false,
            hard_blocked: false,
        };
        acct.recompute_flags();
        acct
    }

    /// Returns the capped metric if the account has reached or exceeded a hard cap.
    pub fn blocked_metric(&self) -> Option<(BudgetMetric, u64, u64)> {
        if let Some(cap) = self.limit.max_usd_cents
            && self.usage.usd_cents >= cap
        {
            return Some((BudgetMetric::UsdCents, self.usage.usd_cents, cap));
        }
        if let Some(cap) = self.limit.max_tokens
            && self.usage.tokens >= cap
        {
            return Some((BudgetMetric::Tokens, self.usage.tokens, cap));
        }
        None
    }

    /// Returns `true` when further checkout or positive spend is blocked.
    pub fn is_blocked(&self) -> bool {
        self.hard_blocked || self.blocked_metric().is_some()
    }

    /// Returns `true` when the account is permitted to check out new work.
    pub fn can_checkout(&self) -> bool {
        !self.is_blocked()
    }

    /// Remaining tokens before hitting the hard cap, or `None` if unlimited.
    pub fn remaining_tokens(&self) -> Option<u64> {
        self.limit
            .max_tokens
            .map(|cap| cap.saturating_sub(self.usage.tokens))
    }

    /// Remaining USD cents before hitting the hard cap, or `None` if unlimited.
    pub fn remaining_usd_cents(&self) -> Option<u64> {
        self.limit
            .max_usd_cents
            .map(|cap| cap.saturating_sub(self.usage.usd_cents))
    }

    /// Percentage of the token cap consumed (clamped to `0..=100`), or `None` if unlimited.
    pub fn token_percent(&self) -> Option<u8> {
        self.limit
            .max_tokens
            .map(|cap| percent_used(self.usage.tokens, cap))
    }

    /// Percentage of the USD cap consumed (clamped to `0..=100`), or `None` if unlimited.
    pub fn usd_percent(&self) -> Option<u8> {
        self.limit
            .max_usd_cents
            .map(|cap| percent_used(self.usage.usd_cents, cap))
    }

    /// Overall enforcement status (`Ok`, `SoftWarning`, or `HardCapped`).
    pub fn status(&self) -> BudgetStatus {
        if self.is_blocked() {
            return BudgetStatus::HardCapped;
        }
        let warn_pct = self.limit.effective_soft_warn_pct();
        let token_warn = self
            .limit
            .max_tokens
            .is_some_and(|cap| at_or_above_pct(self.usage.tokens, cap, warn_pct));
        let usd_warn = self
            .limit
            .max_usd_cents
            .is_some_and(|cap| at_or_above_pct(self.usage.usd_cents, cap, warn_pct));
        if token_warn || usd_warn {
            BudgetStatus::SoftWarning
        } else {
            BudgetStatus::Ok
        }
    }

    /// Replaces the budget limit and recomputes warning and hard-block state.
    pub fn set_limit(&mut self, limit: BudgetLimit) {
        self.limit = limit;
        self.recompute_flags();
    }

    /// Updates only the dimensions that are `Some(...)` and recomputes flags.
    pub fn update_caps(&mut self, max_tokens: Option<u64>, max_usd_cents: Option<u64>) {
        if let Some(t) = max_tokens {
            self.limit.max_tokens = Some(t);
        }
        if let Some(c) = max_usd_cents {
            self.limit.max_usd_cents = Some(c);
        }
        self.recompute_flags();
    }

    /// Raises token and/or USD caps by the given increments.
    ///
    /// If a raised dimension was previously unlimited (`None`), the increment becomes
    /// `current_usage + delta` so raising always grants positive headroom.
    pub fn raise(
        &mut self,
        scope: &BudgetScope,
        add_tokens: Option<u64>,
        add_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, BudgetError> {
        if add_tokens.is_none() && add_usd_cents.is_none() {
            return Err(BudgetError::InvalidLimit {
                reason: "specify a token or dollar amount to raise".to_owned(),
            });
        }
        if add_tokens == Some(0) && add_usd_cents.is_none()
            || add_usd_cents == Some(0) && add_tokens.is_none()
            || (add_tokens == Some(0) && add_usd_cents == Some(0))
        {
            return Err(BudgetError::InvalidLimit {
                reason: "raise amount must be greater than zero".to_owned(),
            });
        }
        let next_tokens = match add_tokens {
            Some(delta) => {
                let base = self.limit.max_tokens.unwrap_or(self.usage.tokens);
                let raised = base.checked_add(delta).ok_or_else(|| BudgetError::Overflow {
                    scope: scope.clone(),
                    metric: BudgetMetric::Tokens,
                })?;
                Some(raised)
            }
            None => self.limit.max_tokens,
        };
        let next_usd = match add_usd_cents {
            Some(delta) => {
                let base = self.limit.max_usd_cents.unwrap_or(self.usage.usd_cents);
                let raised = base.checked_add(delta).ok_or_else(|| BudgetError::Overflow {
                    scope: scope.clone(),
                    metric: BudgetMetric::UsdCents,
                })?;
                Some(raised)
            }
            None => self.limit.max_usd_cents,
        };
        self.limit.max_tokens = next_tokens;
        self.limit.max_usd_cents = next_usd;
        self.recompute_flags();
        Ok(self.limit)
    }

    /// Current active soft-warning or hard-cap alerts for this account.
    pub fn active_alerts(&self, scope: &BudgetScope) -> Vec<BudgetAlert> {
        let mut alerts = Vec::new();
        let warn_pct = self.limit.effective_soft_warn_pct();
        if let Some(cap) = self.limit.max_tokens {
            if self.usage.tokens >= cap {
                alerts.push(BudgetAlert {
                    scope: scope.clone(),
                    metric: BudgetMetric::Tokens,
                    used: self.usage.tokens,
                    limit: cap,
                    percent: 100,
                    hard_capped: true,
                });
            } else if at_or_above_pct(self.usage.tokens, cap, warn_pct) {
                alerts.push(BudgetAlert {
                    scope: scope.clone(),
                    metric: BudgetMetric::Tokens,
                    used: self.usage.tokens,
                    limit: cap,
                    percent: percent_used(self.usage.tokens, cap),
                    hard_capped: false,
                });
            }
        }
        if let Some(cap) = self.limit.max_usd_cents {
            if self.usage.usd_cents >= cap {
                alerts.push(BudgetAlert {
                    scope: scope.clone(),
                    metric: BudgetMetric::UsdCents,
                    used: self.usage.usd_cents,
                    limit: cap,
                    percent: 100,
                    hard_capped: true,
                });
            } else if at_or_above_pct(self.usage.usd_cents, cap, warn_pct) {
                alerts.push(BudgetAlert {
                    scope: scope.clone(),
                    metric: BudgetMetric::UsdCents,
                    used: self.usage.usd_cents,
                    limit: cap,
                    percent: percent_used(self.usage.usd_cents, cap),
                    hard_capped: false,
                });
            }
        }
        alerts
    }

    fn check_spend_strict(
        &self,
        scope: &BudgetScope,
        tokens: u64,
        usd_cents: u64,
    ) -> Result<(u64, u64, u64), BudgetError> {
        if let Some((metric, used, limit)) = self.blocked_metric() {
            return Err(BudgetError::AlreadyCapped {
                scope: scope.clone(),
                metric,
                used,
                limit,
            });
        }
        let next_tokens = self
            .usage
            .tokens
            .checked_add(tokens)
            .ok_or_else(|| BudgetError::Overflow {
                scope: scope.clone(),
                metric: BudgetMetric::Tokens,
            })?;
        let next_usd = self
            .usage
            .usd_cents
            .checked_add(usd_cents)
            .ok_or_else(|| BudgetError::Overflow {
                scope: scope.clone(),
                metric: BudgetMetric::UsdCents,
            })?;
        let next_calls = self
            .usage
            .calls
            .checked_add(1)
            .ok_or_else(|| BudgetError::Overflow {
                scope: scope.clone(),
                metric: BudgetMetric::Tokens,
            })?;
        if let Some(cap) = self.limit.max_tokens
            && next_tokens > cap
        {
            return Err(BudgetError::HardCapExceeded {
                scope: scope.clone(),
                metric: BudgetMetric::Tokens,
                used: self.usage.tokens,
                attempted: tokens,
                limit: cap,
            });
        }
        if let Some(cap) = self.limit.max_usd_cents
            && next_usd > cap
        {
            return Err(BudgetError::HardCapExceeded {
                scope: scope.clone(),
                metric: BudgetMetric::UsdCents,
                used: self.usage.usd_cents,
                attempted: usd_cents,
                limit: cap,
            });
        }
        Ok((next_tokens, next_usd, next_calls))
    }

    fn check_spend_metered(
        &self,
        scope: &BudgetScope,
        tokens: u64,
        usd_cents: u64,
    ) -> Result<(u64, u64, u64), BudgetError> {
        let next_tokens = self
            .usage
            .tokens
            .checked_add(tokens)
            .ok_or_else(|| BudgetError::Overflow {
                scope: scope.clone(),
                metric: BudgetMetric::Tokens,
            })?;
        let next_usd = self
            .usage
            .usd_cents
            .checked_add(usd_cents)
            .ok_or_else(|| BudgetError::Overflow {
                scope: scope.clone(),
                metric: BudgetMetric::UsdCents,
            })?;
        let next_calls = self
            .usage
            .calls
            .checked_add(1)
            .ok_or_else(|| BudgetError::Overflow {
                scope: scope.clone(),
                metric: BudgetMetric::Tokens,
            })?;
        Ok((next_tokens, next_usd, next_calls))
    }

    fn apply_spend(
        &mut self,
        scope: &BudgetScope,
        next_tokens: u64,
        next_usd: u64,
        next_calls: u64,
    ) -> Vec<BudgetAlert> {
        let was_tokens_capped = self
            .limit
            .max_tokens
            .is_some_and(|cap| self.usage.tokens >= cap);
        let was_usd_capped = self
            .limit
            .max_usd_cents
            .is_some_and(|cap| self.usage.usd_cents >= cap);
        self.usage.tokens = next_tokens;
        self.usage.usd_cents = next_usd;
        self.usage.calls = next_calls;

        let warn_pct = self.limit.effective_soft_warn_pct();
        let mut alerts = Vec::new();

        if let Some(cap) = self.limit.max_tokens {
            if self.usage.tokens >= cap {
                self.hard_blocked = true;
                self.soft_warned_tokens = true;
                if !was_tokens_capped {
                    alerts.push(BudgetAlert {
                        scope: scope.clone(),
                        metric: BudgetMetric::Tokens,
                        used: self.usage.tokens,
                        limit: cap,
                        percent: 100,
                        hard_capped: true,
                    });
                }
            } else if !self.soft_warned_tokens && at_or_above_pct(self.usage.tokens, cap, warn_pct)
            {
                self.soft_warned_tokens = true;
                alerts.push(BudgetAlert {
                    scope: scope.clone(),
                    metric: BudgetMetric::Tokens,
                    used: self.usage.tokens,
                    limit: cap,
                    percent: percent_used(self.usage.tokens, cap),
                    hard_capped: false,
                });
            }
        }

        if let Some(cap) = self.limit.max_usd_cents {
            if self.usage.usd_cents >= cap {
                self.hard_blocked = true;
                self.soft_warned_usd = true;
                if !was_usd_capped {
                    alerts.push(BudgetAlert {
                        scope: scope.clone(),
                        metric: BudgetMetric::UsdCents,
                        used: self.usage.usd_cents,
                        limit: cap,
                        percent: 100,
                        hard_capped: true,
                    });
                }
            } else if !self.soft_warned_usd && at_or_above_pct(self.usage.usd_cents, cap, warn_pct)
            {
                self.soft_warned_usd = true;
                alerts.push(BudgetAlert {
                    scope: scope.clone(),
                    metric: BudgetMetric::UsdCents,
                    used: self.usage.usd_cents,
                    limit: cap,
                    percent: percent_used(self.usage.usd_cents, cap),
                    hard_capped: false,
                });
            }
        }

        alerts
    }

    fn recompute_flags(&mut self) {
        let warn_pct = self.limit.effective_soft_warn_pct();
        self.hard_blocked = self.blocked_metric().is_some();
        self.soft_warned_tokens = self
            .limit
            .max_tokens
            .is_some_and(|cap| at_or_above_pct(self.usage.tokens, cap, warn_pct));
        self.soft_warned_usd = self
            .limit
            .max_usd_cents
            .is_some_and(|cap| at_or_above_pct(self.usage.usd_cents, cap, warn_pct));
    }
}

/// Snapshot summary of global and per-agent budget health.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetSummary {
    pub global_status: BudgetStatus,
    pub global_usage: BudgetUsage,
    pub global_limit: BudgetLimit,
    pub warned_agents: Vec<String>,
    pub blocked_agents: Vec<String>,
}

/// Coordinated ledger holding the global budget and every persistent agent's budget.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetLedger {
    pub global: BudgetAccount,
    #[serde(default)]
    pub agents: BTreeMap<String, BudgetAccount>,
}

impl BudgetLedger {
    pub fn new(global_limit: BudgetLimit) -> Self {
        Self {
            global: BudgetAccount::new(global_limit),
            agents: BTreeMap::new(),
        }
    }

    /// Ensures an agent has a budget entry, creating one with `default_limit` if absent.
    pub fn ensure_agent(&mut self, agent_id: &str, default_limit: BudgetLimit) -> &mut BudgetAccount {
        self.agents
            .entry(agent_id.to_owned())
            .or_insert_with(|| BudgetAccount::new(default_limit))
    }

    pub fn agent(&self, agent_id: &str) -> Option<&BudgetAccount> {
        self.agents.get(agent_id)
    }

    pub fn set_global_limit(&mut self, limit: BudgetLimit) {
        self.global.set_limit(limit);
    }

    pub fn update_global_caps(&mut self, max_tokens: Option<u64>, max_usd_cents: Option<u64>) {
        self.global.update_caps(max_tokens, max_usd_cents);
    }

    pub fn set_agent_limit(&mut self, agent_id: &str, limit: BudgetLimit) {
        self.agents
            .entry(agent_id.to_owned())
            .or_default()
            .set_limit(limit);
    }

    pub fn update_agent_caps(
        &mut self,
        agent_id: &str,
        max_tokens: Option<u64>,
        max_usd_cents: Option<u64>,
    ) {
        self.agents
            .entry(agent_id.to_owned())
            .or_default()
            .update_caps(max_tokens, max_usd_cents);
    }

    pub fn raise_global_limit(
        &mut self,
        add_tokens: Option<u64>,
        add_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, BudgetError> {
        self.global
            .raise(&BudgetScope::Global, add_tokens, add_usd_cents)
    }

    pub fn raise_agent_limit(
        &mut self,
        agent_id: &str,
        add_tokens: Option<u64>,
        add_usd_cents: Option<u64>,
    ) -> Result<BudgetLimit, BudgetError> {
        let scope = BudgetScope::Agent(agent_id.to_owned());
        self.agents
            .entry(agent_id.to_owned())
            .or_default()
            .raise(&scope, add_tokens, add_usd_cents)
    }

    /// Checks whether `agent_id` is allowed to check out new work under both global
    /// and per-agent caps. Returns any active soft warnings when checkout is permitted.
    pub fn check_checkout(&self, agent_id: &str) -> Result<Vec<BudgetAlert>, BudgetError> {
        if let Some((metric, used, limit)) = self.global.blocked_metric() {
            return Err(BudgetError::AlreadyCapped {
                scope: BudgetScope::Global,
                metric,
                used,
                limit,
            });
        }
        if let Some(acct) = self.agents.get(agent_id)
            && let Some((metric, used, limit)) = acct.blocked_metric()
        {
            return Err(BudgetError::AlreadyCapped {
                scope: BudgetScope::Agent(agent_id.to_owned()),
                metric,
                used,
                limit,
            });
        }
        let mut alerts = self.global.active_alerts(&BudgetScope::Global);
        if let Some(acct) = self.agents.get(agent_id) {
            alerts.extend(acct.active_alerts(&BudgetScope::Agent(agent_id.to_owned())));
        }
        Ok(alerts)
    }

    /// Strictly records token and USD-cent spend against both the agent and global ledgers.
    ///
    /// Atomic: if either scope would exceed its hard cap or overflow, neither account is mutated.
    pub fn record_spend(
        &mut self,
        agent_id: &str,
        tokens: u64,
        usd_cents: u64,
    ) -> Result<SpendReceipt, BudgetError> {
        let agent_scope = BudgetScope::Agent(agent_id.to_owned());
        let global_next = self
            .global
            .check_spend_strict(&BudgetScope::Global, tokens, usd_cents)?;
        let agent_acct = self.agents.entry(agent_id.to_owned()).or_default();
        let agent_next = agent_acct.check_spend_strict(&agent_scope, tokens, usd_cents)?;

        let mut alerts = self
            .global
            .apply_spend(&BudgetScope::Global, global_next.0, global_next.1, global_next.2);
        let agent_acct = self.agents.entry(agent_id.to_owned()).or_default();
        alerts.extend(agent_acct.apply_spend(
            &agent_scope,
            agent_next.0,
            agent_next.1,
            agent_next.2,
        ));
        Ok(SpendReceipt {
            agent_id: agent_id.to_owned(),
            tokens,
            usd_cents,
            agent_status: agent_acct.status(),
            global_status: self.global.status(),
            alerts,
        })
    }

    /// Records post-hoc metered usage from an already-completed call.
    ///
    /// Unlike [`Self::record_spend`], this records the real cost even if the call slightly
    /// overshot the remaining headroom, then immediately marks the exceeded scope hard-capped
    /// so all subsequent checkouts and spends are blocked until raised.
    pub fn record_metered_spend(
        &mut self,
        agent_id: &str,
        tokens: u64,
        usd_cents: u64,
    ) -> Result<SpendReceipt, BudgetError> {
        let agent_scope = BudgetScope::Agent(agent_id.to_owned());
        let global_next = self
            .global
            .check_spend_metered(&BudgetScope::Global, tokens, usd_cents)?;
        let agent_acct = self.agents.entry(agent_id.to_owned()).or_default();
        let agent_next = agent_acct.check_spend_metered(&agent_scope, tokens, usd_cents)?;

        let mut alerts = self
            .global
            .apply_spend(&BudgetScope::Global, global_next.0, global_next.1, global_next.2);
        let agent_acct = self.agents.entry(agent_id.to_owned()).or_default();
        alerts.extend(agent_acct.apply_spend(
            &agent_scope,
            agent_next.0,
            agent_next.1,
            agent_next.2,
        ));
        Ok(SpendReceipt {
            agent_id: agent_id.to_owned(),
            tokens,
            usd_cents,
            agent_status: agent_acct.status(),
            global_status: self.global.status(),
            alerts,
        })
    }

    pub fn summary(&self) -> BudgetSummary {
        let mut warned_agents = Vec::new();
        let mut blocked_agents = Vec::new();
        for (id, acct) in &self.agents {
            match acct.status() {
                BudgetStatus::SoftWarning => warned_agents.push(id.clone()),
                BudgetStatus::HardCapped => blocked_agents.push(id.clone()),
                BudgetStatus::Ok => {}
            }
        }
        BudgetSummary {
            global_status: self.global.status(),
            global_usage: self.global.usage,
            global_limit: self.global.limit,
            warned_agents,
            blocked_agents,
        }
    }
}

fn at_or_above_pct(used: u64, cap: u64, pct: u8) -> bool {
    if cap == 0 {
        return true;
    }
    u128::from(used) * 100 >= u128::from(cap) * u128::from(pct)
}

fn percent_used(used: u64, cap: u64) -> u8 {
    if cap == 0 {
        return 100;
    }
    let pct = (u128::from(used) * 100) / u128::from(cap);
    pct.min(100) as u8
}

/// Formats integer USD cents as `$D.CC`.
pub fn format_usd_cents(cents: u64) -> String {
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// Formats integer USD cents as concise natural English for voice playback.
pub fn spoken_usd_cents(cents: u64) -> String {
    let dollars = cents / 100;
    let rem = cents % 100;
    match (dollars, rem) {
        (0, 0) => "0 cents".to_owned(),
        (0, 1) => "1 cent".to_owned(),
        (0, c) => format!("{c} cents"),
        (1, 0) => "1 dollar".to_owned(),
        (d, 0) => format!("{d} dollars"),
        (1, 1) => "1 dollar 1 cent".to_owned(),
        (1, c) => format!("1 dollar {c} cents"),
        (d, 1) => format!("{d} dollars 1 cent"),
        (d, c) => format!("{d} dollars {c} cents"),
    }
}

/// Formats a token count with comma grouping (e.g. `50,000`).
pub fn format_tokens(tokens: u64) -> String {
    let digits = tokens.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
