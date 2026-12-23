//! Bounded in-memory tool and skill registry with deterministic lookup,
//! atomic registration, Hermes-style toolset resolution, and scope-filtered listing.

use super::descriptor::{
    Descriptor, DescriptorValidationError, EntryId, EntryKind, OriginSource, Version,
    is_valid_sha256_hex, is_valid_toolset_name,
};
use super::scope::{ApprovalPolicy, RiskLevel, ScopeContext, ScopeDecision, ScopeLevel};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Capacity and output bounds for an in-memory [`Registry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryLimits {
    pub max_entries: usize,
    pub max_aliases_per_entry: usize,
    pub max_toolsets: usize,
    pub max_list_results: usize,
}

impl RegistryLimits {
    /// Hard upper ceilings so callers cannot disable registry boundedness.
    pub const HARD_MAX_ENTRIES: usize = 4096;
    pub const HARD_MAX_ALIASES_PER_ENTRY: usize = 64;
    pub const HARD_MAX_TOOLSETS: usize = 512;
    pub const HARD_MAX_LIST_RESULTS: usize = 1024;

    pub const fn clamped(self) -> Self {
        Self {
            max_entries: if self.max_entries > Self::HARD_MAX_ENTRIES {
                Self::HARD_MAX_ENTRIES
            } else {
                self.max_entries
            },
            max_aliases_per_entry: if self.max_aliases_per_entry > Self::HARD_MAX_ALIASES_PER_ENTRY
            {
                Self::HARD_MAX_ALIASES_PER_ENTRY
            } else {
                self.max_aliases_per_entry
            },
            max_toolsets: if self.max_toolsets > Self::HARD_MAX_TOOLSETS {
                Self::HARD_MAX_TOOLSETS
            } else {
                self.max_toolsets
            },
            max_list_results: if self.max_list_results > Self::HARD_MAX_LIST_RESULTS {
                Self::HARD_MAX_LIST_RESULTS
            } else {
                self.max_list_results
            },
        }
    }
}

impl Default for RegistryLimits {
    fn default() -> Self {
        Self {
            max_entries: 256,
            max_aliases_per_entry: 16,
            max_toolsets: 64,
            max_list_results: 128,
        }
    }
}

/// Named group of tools/skills supporting cycle-checked recursive `includes`
/// (aligned with Hermes `tools/toolsets.py`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolsetDefinition {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub entry_ids: BTreeSet<EntryId>,
    #[serde(default)]
    pub includes: BTreeSet<String>,
}

impl ToolsetDefinition {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            entry_ids: BTreeSet::new(),
            includes: BTreeSet::new(),
        }
    }

    pub fn with_entry(mut self, id: EntryId) -> Self {
        self.entry_ids.insert(id);
        self
    }

    pub fn with_include(mut self, toolset_name: impl Into<String>) -> Self {
        self.includes.insert(toolset_name.into());
        self
    }
}

/// Errors returned by bounded registry mutations and integrity queries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RegistryError {
    CapacityExceeded {
        max_entries: usize,
    },
    DuplicateId {
        id: String,
    },
    AliasConflict {
        alias: String,
        existing_id: String,
        new_id: String,
    },
    TooManyAliases {
        id: String,
        actual: usize,
        max: usize,
    },
    ReservedId {
        id: String,
    },
    InvalidDescriptor(Vec<DescriptorValidationError>),
    NotFound {
        id: String,
    },
    NotASkill {
        id: String,
    },
    InvalidHash {
        hash: String,
    },
    ToolsetCapacityExceeded {
        max_toolsets: usize,
    },
    DuplicateToolset {
        name: String,
    },
    InvalidToolset {
        name: String,
        reason: String,
    },
    ToolsetCycle {
        cycle: Vec<String>,
    },
    ToolsetNotFound {
        name: String,
    },
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapacityExceeded { max_entries } => {
                write!(f, "registry capacity exceeded (max {max_entries} entries)")
            }
            Self::DuplicateId { id } => write!(f, "duplicate registry entry id `{id}`"),
            Self::AliasConflict {
                alias,
                existing_id,
                new_id,
            } => write!(
                f,
                "alias `{alias}` for `{new_id}` conflicts with existing entry `{existing_id}`"
            ),
            Self::TooManyAliases { id, actual, max } => {
                write!(f, "entry `{id}` defines {actual} aliases (max {max})")
            }
            Self::ReservedId { id } => {
                write!(f, "id `{id}` is reserved for built-in progressive discovery")
            }
            Self::InvalidDescriptor(errs) => {
                write!(f, "invalid descriptor ({} validation error(s))", errs.len())
            }
            Self::NotFound { id } => write!(f, "registry entry `{id}` not found"),
            Self::NotASkill { id } => write!(f, "registry entry `{id}` is not a skill"),
            Self::InvalidHash { hash } => write!(f, "invalid SHA-256 hex digest `{hash}`"),
            Self::ToolsetCapacityExceeded { max_toolsets } => {
                write!(f, "toolset capacity exceeded (max {max_toolsets})")
            }
            Self::DuplicateToolset { name } => write!(f, "duplicate toolset `{name}`"),
            Self::InvalidToolset { name, reason } => {
                write!(f, "invalid toolset `{name}`: {reason}")
            }
            Self::ToolsetCycle { cycle } => {
                write!(f, "toolset include cycle detected: {}", cycle.join(" -> "))
            }
            Self::ToolsetNotFound { name } => write!(f, "toolset `{name}` not found"),
        }
    }
}

impl std::error::Error for RegistryError {}

/// Filter and ranking options for [`Registry::list_for_scope`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EntryKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_query: Option<String>,
    #[serde(default)]
    pub include_deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl ListQuery {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn tools() -> Self {
        Self {
            kind: Some(EntryKind::Tool),
            ..Self::default()
        }
    }

    pub fn skills() -> Self {
        Self {
            kind: Some(EntryKind::Skill),
            ..Self::default()
        }
    }

    pub fn with_toolset(mut self, toolset: impl Into<String>) -> Self {
        self.toolset = Some(toolset.into());
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into().to_ascii_lowercase());
        self
    }

    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    pub fn with_text_query(mut self, query: impl Into<String>) -> Self {
        self.text_query = Some(query.into());
        self
    }

    pub fn with_include_deprecated(mut self, include: bool) -> Self {
        self.include_deprecated = include;
        self
    }

    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }
}

/// One scope-approved entry returned by [`Registry::list_for_scope`].
#[derive(Clone, Debug)]
pub struct ScopedEntry<'a> {
    pub descriptor: &'a Descriptor,
    pub approval_required: bool,
    pub match_score: u32,
}

/// Bounded, deterministic listing result from [`Registry::list_for_scope`].
#[derive(Clone, Debug)]
pub struct ScopedListing<'a> {
    pub entries: Vec<ScopedEntry<'a>>,
    pub total_matched: usize,
    pub truncated: bool,
}

/// Context-light summary for progressive discovery without loading full skill bodies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSummary {
    pub id: EntryId,
    pub version: Version,
    pub kind: EntryKind,
    pub title: String,
    pub spoken_name: String,
    pub spoken_summary: String,
    pub scope_level: ScopeLevel,
    pub risk: RiskLevel,
    pub approval: ApprovalPolicy,
    pub approval_required: bool,
    pub has_scripts: bool,
    pub toolsets: BTreeSet<String>,
    pub match_score: u32,
}

/// Bounded, deterministic in-memory registry of tools, skills, and toolsets.
#[derive(Clone, Debug)]
pub struct Registry {
    limits: RegistryLimits,
    entries: BTreeMap<EntryId, Descriptor>,
    aliases: BTreeMap<String, EntryId>,
    toolsets: BTreeMap<String, ToolsetDefinition>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self::with_limits(RegistryLimits::default())
    }

    pub fn with_limits(limits: RegistryLimits) -> Self {
        Self {
            limits: limits.clamped(),
            entries: BTreeMap::new(),
            aliases: BTreeMap::new(),
            toolsets: BTreeMap::new(),
        }
    }

    pub const fn limits(&self) -> &RegistryLimits {
        &self.limits
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, id: &str) -> bool {
        EntryId::new(id).is_ok_and(|key| self.entries.contains_key(&key))
    }

    /// Validates and registers a single descriptor atomically.
    pub fn register(&mut self, descriptor: Descriptor) -> Result<(), RegistryError> {
        descriptor
            .validate()
            .map_err(RegistryError::InvalidDescriptor)?;

        if descriptor.id.is_reserved_bridge()
            && !matches!(descriptor.origin, OriginSource::BuiltIn)
        {
            return Err(RegistryError::ReservedId {
                id: descriptor.id.to_string(),
            });
        }
        if self.entries.contains_key(&descriptor.id) {
            return Err(RegistryError::DuplicateId {
                id: descriptor.id.to_string(),
            });
        }
        if self.entries.len() >= self.limits.max_entries {
            return Err(RegistryError::CapacityExceeded {
                max_entries: self.limits.max_entries,
            });
        }

        let canonical_key = normalize_lookup_key(descriptor.id.as_str());
        if let Some(existing) = self.aliases.get(&canonical_key) {
            return Err(RegistryError::AliasConflict {
                alias: descriptor.id.to_string(),
                existing_id: existing.to_string(),
                new_id: descriptor.id.to_string(),
            });
        }

        if descriptor.discovery.aliases.len() > self.limits.max_aliases_per_entry {
            return Err(RegistryError::TooManyAliases {
                id: descriptor.id.to_string(),
                actual: descriptor.discovery.aliases.len(),
                max: self.limits.max_aliases_per_entry,
            });
        }

        let mut normalized_aliases = Vec::new();
        for raw_alias in &descriptor.discovery.aliases {
            let norm = normalize_lookup_key(raw_alias);
            if norm.is_empty() || norm == canonical_key {
                continue;
            }
            if super::descriptor::RESERVED_BRIDGE_IDS.contains(&norm.as_str())
                && !matches!(descriptor.origin, OriginSource::BuiltIn)
            {
                return Err(RegistryError::ReservedId { id: norm });
            }
            if let Ok(as_id) = EntryId::new(&norm)
                && self.entries.contains_key(&as_id)
            {
                return Err(RegistryError::AliasConflict {
                    alias: raw_alias.clone(),
                    existing_id: as_id.to_string(),
                    new_id: descriptor.id.to_string(),
                });
            }
            if let Some(existing) = self.aliases.get(&norm) {
                return Err(RegistryError::AliasConflict {
                    alias: raw_alias.clone(),
                    existing_id: existing.to_string(),
                    new_id: descriptor.id.to_string(),
                });
            }
            if normalized_aliases.contains(&norm) {
                continue;
            }
            normalized_aliases.push(norm);
        }

        let id = descriptor.id.clone();
        self.entries.insert(id.clone(), descriptor);
        for alias in normalized_aliases {
            self.aliases.insert(alias, id.clone());
        }
        Ok(())
    }

    /// Atomically registers a batch of descriptors; on any failure, leaves the registry unchanged.
    pub fn register_batch(&mut self, descriptors: Vec<Descriptor>) -> Result<(), RegistryError> {
        let mut staged = self.clone();
        for desc in descriptors {
            staged.register(desc)?;
        }
        *self = staged;
        Ok(())
    }

    /// Removes an entry and all of its formal aliases from the registry.
    pub fn unregister(&mut self, id: &str) -> Result<Descriptor, RegistryError> {
        let key = EntryId::new(id).map_err(|_| RegistryError::NotFound { id: id.to_owned() })?;
        let removed = self
            .entries
            .remove(&key)
            .ok_or_else(|| RegistryError::NotFound { id: id.to_owned() })?;
        self.aliases.retain(|_, target| target != &key);
        Ok(removed)
    }

    /// Registers a Hermes-style named toolset, rejecting invalid names, duplicates,
    /// capacity overflows, and recursive include cycles.
    pub fn register_toolset(&mut self, toolset: ToolsetDefinition) -> Result<(), RegistryError> {
        if !is_valid_toolset_name(&toolset.name) {
            return Err(RegistryError::InvalidToolset {
                name: toolset.name,
                reason: "toolset name must start with lowercase ASCII and contain only a-z, 0-9, `-`, `_`".to_owned(),
            });
        }
        if toolset.description.trim().is_empty() || toolset.description.len() > 512 {
            return Err(RegistryError::InvalidToolset {
                name: toolset.name,
                reason: "description must be 1..=512 bytes".to_owned(),
            });
        }
        for included in &toolset.includes {
            if !is_valid_toolset_name(included) {
                return Err(RegistryError::InvalidToolset {
                    name: toolset.name,
                    reason: format!("invalid included toolset name `{included}`"),
                });
            }
        }
        if self.toolsets.contains_key(&toolset.name) {
            return Err(RegistryError::DuplicateToolset { name: toolset.name });
        }
        if self.toolsets.len() >= self.limits.max_toolsets {
            return Err(RegistryError::ToolsetCapacityExceeded {
                max_toolsets: self.limits.max_toolsets,
            });
        }

        let mut staged = self.toolsets.clone();
        let name = toolset.name.clone();
        staged.insert(name.clone(), toolset);
        detect_toolset_cycle(&staged, &name)?;
        self.toolsets = staged;
        Ok(())
    }

    pub fn get_toolset(&self, name: &str) -> Option<&ToolsetDefinition> {
        self.toolsets.get(name)
    }

    /// Deterministically resolves all entry IDs belonging to `toolset_name`,
    /// expanding nested `includes` and descriptor `discovery.toolsets` tags.
    pub fn resolve_toolset_members(
        &self,
        toolset_name: &str,
    ) -> Result<BTreeSet<EntryId>, RegistryError> {
        let mut expanded_names = BTreeSet::new();
        let mut stack = vec![toolset_name.to_owned()];
        let mut found_any = self.toolsets.contains_key(toolset_name);

        while let Some(name) = stack.pop() {
            if !expanded_names.insert(name.clone()) {
                continue;
            }
            if let Some(def) = self.toolsets.get(&name) {
                for inc in &def.includes {
                    stack.push(inc.clone());
                }
            }
        }

        let mut members = BTreeSet::new();
        for name in &expanded_names {
            if let Some(def) = self.toolsets.get(name) {
                for id in &def.entry_ids {
                    if self.entries.contains_key(id) {
                        members.insert(id.clone());
                    }
                }
            }
        }
        for (id, desc) in &self.entries {
            if !desc.discovery.toolsets.is_disjoint(&expanded_names) {
                found_any = true;
                members.insert(id.clone());
            }
        }
        if !found_any {
            return Err(RegistryError::ToolsetNotFound {
                name: toolset_name.to_owned(),
            });
        }
        Ok(members)
    }

    /// Computes every effective toolset name that applies to `descriptor`,
    /// combining its declared `discovery.toolsets` with enclosing composite toolsets.
    pub fn effective_toolsets_for(&self, descriptor: &Descriptor) -> BTreeSet<String> {
        let mut effective = descriptor.discovery.toolsets.clone();
        for (name, def) in &self.toolsets {
            if def.entry_ids.contains(&descriptor.id) {
                effective.insert(name.clone());
            }
        }
        // Fixed-point upward expansion: if toolset A includes B and descriptor is in B, A applies too.
        loop {
            let before = effective.len();
            for (name, def) in &self.toolsets {
                if !effective.contains(name) && !def.includes.is_disjoint(&effective) {
                    effective.insert(name.clone());
                }
            }
            if effective.len() == before {
                break;
            }
        }
        effective
    }

    /// Deterministic exact lookup by canonical `EntryId`.
    pub fn get(&self, id: &str) -> Option<&Descriptor> {
        let key = EntryId::new(id).ok()?;
        self.entries.get(&key)
    }

    /// Deterministic lookup by canonical ID first, then formal alias.
    pub fn resolve(&self, id_or_alias: &str) -> Option<&Descriptor> {
        let norm = normalize_lookup_key(id_or_alias);
        if norm.is_empty() {
            return None;
        }
        if let Ok(key) = EntryId::new(&norm)
            && let Some(desc) = self.entries.get(&key)
        {
            return Some(desc);
        }
        let target = self.aliases.get(&norm)?;
        self.entries.get(target)
    }

    /// Iterates over all registered descriptors in deterministic canonical `EntryId` order.
    pub fn iter(&self) -> impl Iterator<Item = &Descriptor> {
        self.entries.values()
    }

    /// Evaluates discovery visibility for a single entry under `scope`.
    pub fn explain_scope(&self, id_or_alias: &str, scope: &ScopeContext) -> Option<ScopeDecision> {
        let desc = self.resolve(id_or_alias)?;
        let effective = self.effective_toolsets_for(desc);
        Some(scope.evaluate_discovery(desc, &effective))
    }

    /// Evaluates execution authorization (including consent grants & pins) under `scope`.
    pub fn evaluate_invocation_scope(
        &self,
        id_or_alias: &str,
        scope: &ScopeContext,
        now_epoch_ms: u64,
    ) -> Option<ScopeDecision> {
        let desc = self.resolve(id_or_alias)?;
        let effective = self.effective_toolsets_for(desc);
        Some(scope.evaluate_invocation(desc, &effective, now_epoch_ms))
    }

    /// Verifies that an observed bundle hash matches the registered skill's pinned content hash.
    pub fn verify_skill_hash(&self, id_or_alias: &str, actual_hash: &str) -> Result<bool, RegistryError> {
        if !is_valid_sha256_hex(actual_hash) {
            return Err(RegistryError::InvalidHash {
                hash: actual_hash.to_owned(),
            });
        }
        let desc = self.resolve(id_or_alias).ok_or_else(|| RegistryError::NotFound {
            id: id_or_alias.to_owned(),
        })?;
        let Some(bundle) = &desc.skill else {
            return Err(RegistryError::NotASkill {
                id: desc.id.to_string(),
            });
        };
        Ok(bundle.content_hash.as_deref() == Some(actual_hash))
    }

    /// Returns a bounded, deterministic, scope-filtered list of accessible entries.
    pub fn list_for_scope(&self, scope: &ScopeContext, query: &ListQuery) -> ScopedListing<'_> {
        let text_tokens = query
            .text_query
            .as_deref()
            .map(tokenize_query)
            .filter(|tokens| !tokens.is_empty());

        let mut matches: Vec<ScopedEntry<'_>> = Vec::new();
        for desc in self.entries.values() {
            if let Some(kind) = query.kind
                && desc.kind != kind
            {
                continue;
            }
            if desc.discovery.deprecated && !query.include_deprecated {
                continue;
            }
            if let Some(tag) = &query.tag
                && !desc
                    .discovery
                    .tags
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(tag))
            {
                continue;
            }
            if let Some(category) = &query.category
                && desc.discovery.category.as_deref() != Some(category.as_str())
            {
                continue;
            }
            let effective_toolsets = self.effective_toolsets_for(desc);
            if let Some(ts) = &query.toolset
                && !effective_toolsets.contains(ts)
            {
                continue;
            }
            let ScopeDecision::Allowed {
                approval_required_for_execution,
                ..
            } = scope.evaluate_discovery(desc, &effective_toolsets)
            else {
                continue;
            };

            let score = match &text_tokens {
                Some(tokens) => {
                    let s = score_descriptor(desc, tokens);
                    if s == 0 {
                        continue;
                    }
                    s
                }
                None => 0,
            };

            matches.push(ScopedEntry {
                descriptor: desc,
                approval_required: approval_required_for_execution,
                match_score: score,
            });
        }

        // Strictly deterministic sort: match_score DESC, canonical EntryId ASC.
        matches.sort_by(|a, b| {
            b.match_score
                .cmp(&a.match_score)
                .then_with(|| a.descriptor.id.cmp(&b.descriptor.id))
        });

        let total_matched = matches.len();
        let cap = query
            .limit
            .unwrap_or(self.limits.max_list_results)
            .min(self.limits.max_list_results);
        let truncated = total_matched > cap;
        matches.truncate(cap);

        ScopedListing {
            entries: matches,
            total_matched,
            truncated,
        }
    }

    /// Produces context-light progressive-discovery summaries for all scope-accessible entries.
    pub fn catalog_summaries(
        &self,
        scope: &ScopeContext,
        query: &ListQuery,
    ) -> Vec<CatalogSummary> {
        let listing = self.list_for_scope(scope, query);
        listing
            .entries
            .into_iter()
            .map(|item| {
                let d = item.descriptor;
                CatalogSummary {
                    id: d.id.clone(),
                    version: d.version.clone(),
                    kind: d.kind,
                    title: d.discovery.title.clone(),
                    spoken_name: d.voice.spoken_name.clone(),
                    spoken_summary: d.voice.spoken_summary.clone(),
                    scope_level: d.scope.scope_level,
                    risk: d.scope.risk,
                    approval: d.scope.approval,
                    approval_required: item.approval_required,
                    has_scripts: d.skill.as_ref().is_some_and(|s| s.has_scripts),
                    toolsets: self.effective_toolsets_for(d),
                    match_score: item.match_score,
                }
            })
            .collect()
    }
}

fn detect_toolset_cycle(
    toolsets: &BTreeMap<String, ToolsetDefinition>,
    start: &str,
) -> Result<(), RegistryError> {
    fn dfs(
        toolsets: &BTreeMap<String, ToolsetDefinition>,
        node: &str,
        path: &mut Vec<String>,
        visited: &mut BTreeSet<String>,
    ) -> Result<(), RegistryError> {
        if let Some(pos) = path.iter().position(|n| n == node) {
            let mut cycle = path[pos..].to_vec();
            cycle.push(node.to_owned());
            return Err(RegistryError::ToolsetCycle { cycle });
        }
        if !visited.insert(node.to_owned()) {
            return Ok(());
        }
        path.push(node.to_owned());
        if let Some(def) = toolsets.get(node) {
            for next in &def.includes {
                dfs(toolsets, next, path, visited)?;
            }
        }
        path.pop();
        Ok(())
    }

    let mut path = Vec::new();
    let mut visited = BTreeSet::new();
    dfs(toolsets, start, &mut path, &mut visited)
}

pub(crate) fn normalize_lookup_key(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn tokenize_query(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for part in query
        .split(|c: char| !c.is_alphanumeric())
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
    {
        if !tokens.contains(&part) {
            tokens.push(part);
        }
    }
    tokens
}

fn score_descriptor(desc: &Descriptor, tokens: &[String]) -> u32 {
    let id_text = desc.id.as_str().replace(['_', '-', ':', '.'], " ");
    let spoken_name = desc.voice.spoken_name.to_ascii_lowercase();
    let title = desc.discovery.title.to_ascii_lowercase();
    let description = desc.discovery.description.to_ascii_lowercase();
    let hint = desc
        .discovery
        .search_hint
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let mut score: u32 = 0;
    for token in tokens {
        if desc.id.as_str() == token.as_str() {
            score = score.saturating_add(120);
        } else if id_text.split_whitespace().any(|w| w == token) {
            score = score.saturating_add(60);
        } else if id_text.contains(token.as_str()) {
            score = score.saturating_add(30);
        }

        if desc
            .discovery
            .aliases
            .iter()
            .any(|a| normalize_lookup_key(a) == *token)
        {
            score = score.saturating_add(100);
        }
        if spoken_name == *token || spoken_name.split_whitespace().any(|w| w == token) {
            score = score.saturating_add(50);
        }
        if desc
            .voice
            .spoken_aliases
            .iter()
            .any(|a| a.to_ascii_lowercase().contains(token.as_str()))
        {
            score = score.saturating_add(40);
        }
        if desc
            .discovery
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case(token))
        {
            score = score.saturating_add(35);
        }
        if desc
            .discovery
            .triggers
            .iter()
            .any(|t| t.to_ascii_lowercase().contains(token.as_str()))
        {
            score = score.saturating_add(30);
        }
        if !hint.is_empty() && hint.contains(token.as_str()) {
            score = score.saturating_add(25);
        }
        if title.contains(token.as_str()) {
            score = score.saturating_add(20);
        }
        if description.contains(token.as_str()) {
            score = score.saturating_add(10);
        }
    }
    score
}
