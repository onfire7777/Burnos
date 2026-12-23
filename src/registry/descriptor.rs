//! Tool and skill descriptor types with compatibility helpers for Hermes,
//! Universal AI Skills Library, and Vercel Skills conventions.
//!
//! Pure Rust (`std`, `serde`, `serde_json`, `sha2` only). Descriptors remain
//! immutable metadata: a skill's `declared_allowed_tools` or frontmatter never
//! grants authority on its own.

use super::schema::{Schema, SchemaIssue, ValidationError};
use super::scope::{PlatformTarget, ScopeRequirement};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

pub const MAX_ID_LEN: usize = 128;
pub const MAX_TITLE_LEN: usize = 128;
pub const MAX_DESCRIPTION_LEN: usize = 2048;
pub const MAX_SPOKEN_NAME_LEN: usize = 80;
pub const MAX_SPOKEN_SUMMARY_LEN: usize = 240;
pub const MAX_TAGS: usize = 32;
pub const MAX_TRIGGERS: usize = 32;
pub const MAX_ALIASES: usize = 16;
pub const MAX_TOOLSETS_PER_ENTRY: usize = 16;
pub const MAX_SUPPORTING_FILES: usize = 128;
pub const MAX_EXTRA_METADATA: usize = 32;
pub const MAX_METADATA_VALUE_LEN: usize = 256;

/// Bridge tool names reserved for built-in progressive discovery (`HERMES.md` & `tool_search_catalog.py`).
pub const RESERVED_BRIDGE_IDS: [&str; 3] = ["tool_search", "tool_describe", "tool_call"];

const EXCLUDED_FILES: [&str; 1] = ["metadata.json"];
const EXCLUDED_DIRS: [&str; 3] = [".git", "__pycache__", "__pypackages__"];

/// Validated canonical identifier for a tool or skill (`a-z`, `0-9`, `-`, `_`, `.`, `:`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EntryId(String);

impl EntryId {
    pub fn new(raw: impl Into<String>) -> Result<Self, DescriptorValidationError> {
        let value = raw.into();
        validate_entry_id(&value)?;
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_reserved_bridge(&self) -> bool {
        RESERVED_BRIDGE_IDS.contains(&self.0.as_str())
    }
}

impl AsRef<str> for EntryId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for EntryId {
    type Error = DescriptorValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<EntryId> for String {
    fn from(value: EntryId) -> Self {
        value.0
    }
}

impl FromStr for EntryId {
    type Err = DescriptorValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

fn validate_entry_id(value: &str) -> Result<(), DescriptorValidationError> {
    if value.is_empty() || value.len() > MAX_ID_LEN {
        return Err(DescriptorValidationError::InvalidId {
            id: value.to_owned(),
            reason: format!("id length must be between 1 and {MAX_ID_LEN} bytes"),
        });
    }
    let bytes = value.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return Err(DescriptorValidationError::InvalidId {
            id: value.to_owned(),
            reason: "id must start with an ASCII lowercase letter".to_owned(),
        });
    }
    let last = *bytes.last().unwrap();
    if !(last.is_ascii_lowercase() || last.is_ascii_digit()) {
        return Err(DescriptorValidationError::InvalidId {
            id: value.to_owned(),
            reason: "id must end with an ASCII lowercase letter or digit".to_owned(),
        });
    }
    if value.contains("..") {
        return Err(DescriptorValidationError::InvalidId {
            id: value.to_owned(),
            reason: "id must not contain `..`".to_owned(),
        });
    }
    if !bytes.iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.' | b':')
    }) {
        return Err(DescriptorValidationError::InvalidId {
            id: value.to_owned(),
            reason: "id may contain only lowercase ASCII letters, digits, `-`, `_`, `.`, or `:`"
                .to_owned(),
        });
    }
    Ok(())
}

/// Semantic version (`major.minor.patch` with optional `-pre_release`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub pre_release: Option<String>,
}

impl Version {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
            pre_release: None,
        }
    }

    pub fn parse(raw: &str) -> Result<Self, DescriptorValidationError> {
        let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (trimmed, None),
        };
        let mut parts = core.split('.');
        let major_s = parts
            .next()
            .ok_or_else(|| invalid_version(raw, "missing major"))?;
        let minor_s = parts
            .next()
            .ok_or_else(|| invalid_version(raw, "missing minor"))?;
        let patch_s = parts
            .next()
            .ok_or_else(|| invalid_version(raw, "missing patch"))?;
        if parts.next().is_some() {
            return Err(invalid_version(raw, "too many numeric segments"));
        }
        let major = parse_u32_digits(major_s)
            .ok_or_else(|| invalid_version(raw, "invalid major version"))?;
        let minor = parse_u32_digits(minor_s)
            .ok_or_else(|| invalid_version(raw, "invalid minor version"))?;
        let patch = parse_u32_digits(patch_s)
            .ok_or_else(|| invalid_version(raw, "invalid patch version"))?;
        let pre_release = match pre {
            Some(p) => {
                if !is_valid_pre_release(p) {
                    return Err(invalid_version(raw, "invalid pre-release suffix"));
                }
                Some(p.to_owned())
            }
            None => None,
        };
        Ok(Self {
            major,
            minor,
            patch,
            pre_release,
        })
    }

    pub fn validate(&self) -> Result<(), DescriptorValidationError> {
        if let Some(pre) = &self.pre_release
            && !is_valid_pre_release(pre)
        {
            return Err(invalid_version(&self.to_string(), "invalid pre-release suffix"));
        }
        Ok(())
    }
}

fn parse_u32_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn is_valid_pre_release(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 48
        && !p.starts_with('.')
        && !p.ends_with('.')
        && !p.contains("..")
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
}

fn invalid_version(version: &str, reason: &str) -> DescriptorValidationError {
    DescriptorValidationError::InvalidVersion {
        version: version.to_owned(),
        reason: reason.to_owned(),
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre_release, &other.pre_release) {
                (None, None) => Ordering::Equal,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.pre_release {
            Some(pre) => write!(f, "{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => write!(f, "{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl TryFrom<String> for Version {
    type Error = DescriptorValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Version> for String {
    fn from(value: Version) -> Self {
        value.to_string()
    }
}

impl FromStr for Version {
    type Err = DescriptorValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Distinguishes executable tools from procedural skill bundles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Tool,
    Skill,
}

/// Provenance record describing where a tool or skill descriptor originated.
///
/// Pure metadata; does not couple BurnOS to any external transport or runtime.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OriginSource {
    /// Core BurnOS built-in Rust tool or skill.
    BuiltIn,
    /// Workspace-local reviewed bundle or tool descriptor.
    LocalWorkspace { relative_path: String },
    /// Universal AI Skills Library entry (`manifest.json` / `.openskills.json`).
    UniversalLibrary {
        library_name: String,
        canonical_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream_repo: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        imported_tree: Option<String>,
    },
    /// Vercel `skills` convention metadata (does not claim external lockfile wire compatibility without fixtures).
    VercelSkills {
        source: String,
        source_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill_path: Option<String>,
        #[serde(default)]
        hash_scope: ContentHashScope,
    },
    /// Hermes catalog toolset or skill category entry.
    HermesCatalog {
        toolset: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
    },
    /// Metadata reference to an external MCP tool (no platform/MCP transport in this module).
    McpExternal {
        server_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_label: Option<String>,
    },
}

/// Scope of a skill content hash (mirrors `vercel-labs/skills` `computedHashScope`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContentHashScope {
    #[default]
    Folder,
    SkillFile,
}

/// Hash framing algorithm used to detect drift in skill bundles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentHashAlgorithm {
    /// SHA-256 over UTF-8 path-sorted files framed as `path NUL decimal_len NUL content` (CRLF -> LF in text).
    #[default]
    VercelV2FramedSha256,
}

/// Lifecycle provenance stage for a skill (`SOURCES.md`: distinguish matched, loaded, executed, verified).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillLifecycleStage {
    #[default]
    Indexed,
    Matched,
    Loaded,
    Executed,
    Verified,
}

/// Category of a supporting asset inside a skill directory (`references/`, `templates/`, `scripts/`, `assets/`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportFileKind {
    Reference,
    Template,
    Script,
    Asset,
    Other,
}

impl SupportFileKind {
    pub fn classify_relative_path(relative_path: &str) -> Self {
        let normalized = relative_path.replace('\\', "/");
        if normalized.starts_with("references/") {
            Self::Reference
        } else if normalized.starts_with("templates/") {
            Self::Template
        } else if normalized.starts_with("scripts/") {
            Self::Script
        } else if normalized.starts_with("assets/") {
            Self::Asset
        } else {
            Self::Other
        }
    }
}

/// Metadata for one supporting file in a skill bundle (lazy-loaded on demand).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupportingFileRef {
    pub relative_path: String,
    pub kind: SupportFileKind,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default)]
    pub executable: bool,
}

/// Skill-specific bundle, hashing, and advisory metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillBundleMetadata {
    pub entrypoint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supporting_files: Vec<SupportingFileRef>,
    #[serde(default)]
    pub has_scripts: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub hash_algorithm: ContentHashAlgorithm,
    /// Advisory `allowed-tools` declared in frontmatter. Never grants permissions by itself.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub declared_allowed_tools: BTreeSet<String>,
    #[serde(default)]
    pub lifecycle_stage: SkillLifecycleStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tokens: Option<u32>,
}

impl Default for SkillBundleMetadata {
    fn default() -> Self {
        Self {
            entrypoint: "SKILL.md".to_owned(),
            supporting_files: Vec::new(),
            has_scripts: false,
            content_hash: None,
            hash_algorithm: ContentHashAlgorithm::VercelV2FramedSha256,
            declared_allowed_tools: BTreeSet::new(),
            lifecycle_stage: SkillLifecycleStage::Indexed,
            estimated_tokens: None,
        }
    }
}

/// Voice-first naming, aliases, and concise spoken metadata for downstream voice access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceMetadata {
    pub spoken_name: String,
    pub spoken_summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spoken_aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_phrase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disambiguation_hint: Option<String>,
}

impl VoiceMetadata {
    /// Derives concise speakable defaults from a canonical `EntryId` and description.
    pub fn from_id_and_description(id: &EntryId, description: &str) -> Self {
        let spoken_name = id
            .as_str()
            .replace(['_', '-', ':', '.'], " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let first_sentence = description
            .split(['\n', '.'])
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or(&spoken_name);
        let spoken_summary = clip_text(first_sentence, MAX_SPOKEN_SUMMARY_LEN);
        Self {
            spoken_name: clip_text(&spoken_name, MAX_SPOKEN_NAME_LEN),
            spoken_summary,
            spoken_aliases: Vec::new(),
            confirmation_phrase: None,
            disambiguation_hint: None,
        }
    }
}

/// Discovery, tagging, toolset membership, and cross-spec compatibility metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryMetadata {
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub tags: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub triggers: Vec<String>,
    /// Formal programmatic aliases (must be unique across the registry).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub aliases: BTreeSet<String>,
    /// Hermes toolset memberships (e.g. `"file"`, `"web"`, `"skills"`, `"coding"`).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub toolsets: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_hint: Option<String>,
    /// Empty means compatible with all platforms.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub platforms: BTreeSet<PlatformTarget>,
    /// Mirrors Vercel `metadata.internal`: hidden from default discovery.
    #[serde(default)]
    pub internal: bool,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compatibility: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_metadata: BTreeMap<String, String>,
}

/// Bounded runtime execution hints attached to a descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionHints {
    #[serde(default)]
    pub idempotent: bool,
    #[serde(default)]
    pub supports_progress: bool,
    #[serde(default = "default_true")]
    pub supports_cancellation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
}

const fn default_true() -> bool {
    true
}

impl Default for ExecutionHints {
    fn default() -> Self {
        Self {
            idempotent: false,
            supports_progress: false,
            supports_cancellation: true,
            default_timeout_ms: Some(30_000),
            max_output_bytes: Some(12 * 1024),
            max_steps: Some(8),
        }
    }
}

/// Canonical, validated descriptor for a registered tool or skill.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Descriptor {
    pub id: EntryId,
    pub version: Version,
    pub kind: EntryKind,
    pub origin: OriginSource,
    pub discovery: DiscoveryMetadata,
    pub voice: VoiceMetadata,
    pub input_schema: Schema,
    pub output_schema: Schema,
    pub scope: ScopeRequirement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<SkillBundleMetadata>,
    #[serde(default)]
    pub execution_hints: ExecutionHints,
}

impl Descriptor {
    /// Constructs a baseline tool descriptor with sensible closed-object defaults.
    pub fn tool(
        id: EntryId,
        version: Version,
        description: impl Into<String>,
        scope: ScopeRequirement,
    ) -> Self {
        let description = description.into();
        let voice = VoiceMetadata::from_id_and_description(&id, &description);
        let title = voice.spoken_name.clone();
        Self {
            id,
            version,
            kind: EntryKind::Tool,
            origin: OriginSource::BuiltIn,
            discovery: DiscoveryMetadata {
                title,
                description,
                tags: BTreeSet::new(),
                triggers: Vec::new(),
                aliases: BTreeSet::new(),
                toolsets: BTreeSet::new(),
                category: None,
                search_hint: None,
                platforms: BTreeSet::new(),
                internal: false,
                deprecated: false,
                license: None,
                compatibility: vec!["hermes".to_owned()],
                extra_metadata: BTreeMap::new(),
            },
            voice,
            input_schema: Schema::object(),
            output_schema: Schema::object(),
            scope,
            skill: None,
            execution_hints: ExecutionHints::default(),
        }
    }

    /// Constructs a baseline skill descriptor with `SkillBundleMetadata`.
    pub fn skill(
        id: EntryId,
        version: Version,
        description: impl Into<String>,
        scope: ScopeRequirement,
    ) -> Self {
        let mut desc = Self::tool(id, version, description, scope);
        desc.kind = EntryKind::Skill;
        desc.discovery.compatibility = vec![
            "hermes".to_owned(),
            "universal-ai-skills".to_owned(),
            "vercel-skills".to_owned(),
        ];
        desc.skill = Some(SkillBundleMetadata::default());
        desc
    }

    /// Builds a validated skill `Descriptor` from `SKILL.md` markdown frontmatter
    /// and an optional list of bundle files for deterministic Vercel-v2 content hashing.
    pub fn from_skill_markdown<P, B>(
        markdown: &str,
        bundle_files: Option<&[(P, B)]>,
        origin: OriginSource,
        scope: ScopeRequirement,
    ) -> Result<Self, DescriptorValidationError>
    where
        P: AsRef<str>,
        B: AsRef<[u8]>,
    {
        let parsed = parse_skill_frontmatter(markdown)?;
        let id = EntryId::new(parsed.name.clone())?;
        let version = match &parsed.version {
            Some(v) => Version::parse(v)?,
            None => Version::new(1, 0, 0),
        };
        let mut desc = Self::skill(id, version, parsed.description.clone(), scope);
        desc.origin = origin;
        desc.discovery.tags = parsed.tags;
        desc.discovery.triggers = parsed.triggers;
        desc.discovery.aliases = parsed.aliases;
        desc.discovery.category = parsed.category;
        desc.discovery.platforms = parsed.platforms;
        desc.discovery.internal = parsed.internal;
        desc.discovery.license = parsed.license;
        if !parsed.compatibility.is_empty() {
            desc.discovery.compatibility = parsed.compatibility;
        }
        desc.discovery.extra_metadata = parsed.metadata;

        let mut bundle = SkillBundleMetadata {
            declared_allowed_tools: parsed.allowed_tools,
            estimated_tokens: Some(((markdown.len() as u64).div_ceil(4)).min(u32::MAX as u64) as u32),
            ..SkillBundleMetadata::default()
        };

        if let Some(files) = bundle_files {
            bundle.content_hash = Some(compute_bundle_content_hash(files)?);
            let mut supporting = Vec::new();
            for (path, bytes) in files {
                let norm = normalize_relative_bundle_path(path.as_ref())?;
                if is_excluded_skill_path(&norm) || norm == "SKILL.md" {
                    continue;
                }
                let kind = SupportFileKind::classify_relative_path(&norm);
                let executable = kind == SupportFileKind::Script;
                if executable {
                    bundle.has_scripts = true;
                }
                let digest = sha256_hex(bytes.as_ref());
                supporting.push(SupportingFileRef {
                    relative_path: norm,
                    kind,
                    byte_len: bytes.as_ref().len() as u64,
                    sha256: Some(digest),
                    executable,
                });
            }
            supporting.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
            bundle.supporting_files = supporting;
        } else {
            bundle.content_hash = Some(compute_bundle_content_hash(&[("SKILL.md", markdown.as_bytes())])?);
        }

        desc.skill = Some(bundle);
        Ok(desc)
    }

    pub fn with_origin(mut self, origin: OriginSource) -> Self {
        self.origin = origin;
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.discovery.title = title.into();
        self
    }

    pub fn with_input_schema(mut self, schema: Schema) -> Self {
        self.input_schema = schema;
        self
    }

    pub fn with_output_schema(mut self, schema: Schema) -> Self {
        self.output_schema = schema;
        self
    }

    pub fn with_toolset(mut self, toolset: impl Into<String>) -> Self {
        self.discovery.toolsets.insert(toolset.into());
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.discovery.tags.insert(tag.into().to_ascii_lowercase());
        self
    }

    pub fn with_trigger(mut self, trigger: impl Into<String>) -> Self {
        self.discovery.triggers.push(trigger.into());
        self
    }

    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.discovery.aliases.insert(alias.into());
        self
    }

    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.discovery.category = Some(category.into());
        self
    }

    pub fn with_search_hint(mut self, hint: impl Into<String>) -> Self {
        self.discovery.search_hint = Some(hint.into());
        self
    }

    pub fn with_platform(mut self, platform: PlatformTarget) -> Self {
        self.discovery.platforms.insert(platform);
        self
    }

    pub fn with_internal(mut self, internal: bool) -> Self {
        self.discovery.internal = internal;
        self
    }

    pub fn with_deprecated(mut self, deprecated: bool) -> Self {
        self.discovery.deprecated = deprecated;
        self
    }

    pub fn with_voice(mut self, voice: VoiceMetadata) -> Self {
        self.voice = voice;
        self
    }

    pub fn with_execution_hints(mut self, hints: ExecutionHints) -> Self {
        self.execution_hints = hints;
        self
    }

    pub fn with_skill_metadata(mut self, skill: SkillBundleMetadata) -> Self {
        self.skill = Some(skill);
        self
    }

    /// Validates descriptor metadata, schemas, scope capabilities, and skill bundle integrity.
    pub fn validate(&self) -> Result<(), Vec<DescriptorValidationError>> {
        let mut errors = Vec::new();
        if let Err(err) = validate_entry_id(self.id.as_str()) {
            errors.push(err);
        }
        if let Err(err) = self.version.validate() {
            errors.push(err);
        }
        if self.discovery.title.trim().is_empty()
            || self.discovery.title.len() > MAX_TITLE_LEN
            || has_disallowed_control(&self.discovery.title)
        {
            errors.push(DescriptorValidationError::InvalidMetadata {
                field: "discovery.title".to_owned(),
                reason: format!("title must be 1..={MAX_TITLE_LEN} printable bytes"),
            });
        }
        if self.discovery.description.trim().is_empty()
            || self.discovery.description.len() > MAX_DESCRIPTION_LEN
            || has_disallowed_control(&self.discovery.description)
        {
            errors.push(DescriptorValidationError::InvalidMetadata {
                field: "discovery.description".to_owned(),
                reason: format!("description must be 1..={MAX_DESCRIPTION_LEN} printable bytes"),
            });
        }
        if self.voice.spoken_name.trim().is_empty()
            || self.voice.spoken_name.len() > MAX_SPOKEN_NAME_LEN
            || has_disallowed_control(&self.voice.spoken_name)
        {
            errors.push(DescriptorValidationError::InvalidMetadata {
                field: "voice.spoken_name".to_owned(),
                reason: format!("spoken_name must be 1..={MAX_SPOKEN_NAME_LEN} printable bytes"),
            });
        }
        if self.voice.spoken_summary.trim().is_empty()
            || self.voice.spoken_summary.len() > MAX_SPOKEN_SUMMARY_LEN
            || has_disallowed_control(&self.voice.spoken_summary)
        {
            errors.push(DescriptorValidationError::InvalidMetadata {
                field: "voice.spoken_summary".to_owned(),
                reason: format!(
                    "spoken_summary must be 1..={MAX_SPOKEN_SUMMARY_LEN} printable bytes"
                ),
            });
        }
        if self.voice.spoken_aliases.len() > MAX_ALIASES {
            errors.push(DescriptorValidationError::BoundExceeded {
                field: "voice.spoken_aliases".to_owned(),
                actual: self.voice.spoken_aliases.len(),
                max: MAX_ALIASES,
            });
        }
        for alias in &self.voice.spoken_aliases {
            if alias.trim().is_empty()
                || alias.len() > MAX_SPOKEN_NAME_LEN
                || has_disallowed_control(alias)
            {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "voice.spoken_aliases".to_owned(),
                    reason: format!("invalid spoken alias `{alias}`"),
                });
            }
        }
        if let Some(phrase) = &self.voice.confirmation_phrase
            && (phrase.trim().is_empty()
                || phrase.len() > MAX_SPOKEN_SUMMARY_LEN
                || has_disallowed_control(phrase))
        {
            errors.push(DescriptorValidationError::InvalidMetadata {
                field: "voice.confirmation_phrase".to_owned(),
                reason: format!(
                    "confirmation_phrase must be 1..={MAX_SPOKEN_SUMMARY_LEN} printable bytes"
                ),
            });
        }
        if let Some(hint) = &self.voice.disambiguation_hint
            && (hint.trim().is_empty()
                || hint.len() > MAX_SPOKEN_SUMMARY_LEN
                || has_disallowed_control(hint))
        {
            errors.push(DescriptorValidationError::InvalidMetadata {
                field: "voice.disambiguation_hint".to_owned(),
                reason: format!(
                    "disambiguation_hint must be 1..={MAX_SPOKEN_SUMMARY_LEN} printable bytes"
                ),
            });
        }
        if self.discovery.tags.len() > MAX_TAGS {
            errors.push(DescriptorValidationError::BoundExceeded {
                field: "discovery.tags".to_owned(),
                actual: self.discovery.tags.len(),
                max: MAX_TAGS,
            });
        }
        for tag in &self.discovery.tags {
            if tag.trim().is_empty() || tag.len() > 64 || has_disallowed_control(tag) {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "discovery.tags".to_owned(),
                    reason: format!("invalid tag `{tag}`"),
                });
            }
        }
        if self.discovery.triggers.len() > MAX_TRIGGERS {
            errors.push(DescriptorValidationError::BoundExceeded {
                field: "discovery.triggers".to_owned(),
                actual: self.discovery.triggers.len(),
                max: MAX_TRIGGERS,
            });
        }
        for trigger in &self.discovery.triggers {
            if trigger.trim().is_empty() || trigger.len() > 200 || has_disallowed_control(trigger) {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "discovery.triggers".to_owned(),
                    reason: "trigger must be non-empty and <= 200 printable bytes".to_owned(),
                });
            }
        }
        if self.discovery.aliases.len() > MAX_ALIASES {
            errors.push(DescriptorValidationError::BoundExceeded {
                field: "discovery.aliases".to_owned(),
                actual: self.discovery.aliases.len(),
                max: MAX_ALIASES,
            });
        }
        for alias in &self.discovery.aliases {
            if alias.trim().is_empty() || alias.len() > MAX_ID_LEN || has_disallowed_control(alias)
            {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "discovery.aliases".to_owned(),
                    reason: format!("invalid alias `{alias}`"),
                });
            }
        }
        if self.discovery.toolsets.len() > MAX_TOOLSETS_PER_ENTRY {
            errors.push(DescriptorValidationError::BoundExceeded {
                field: "discovery.toolsets".to_owned(),
                actual: self.discovery.toolsets.len(),
                max: MAX_TOOLSETS_PER_ENTRY,
            });
        }
        for ts in &self.discovery.toolsets {
            if !is_valid_toolset_name(ts) {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "discovery.toolsets".to_owned(),
                    reason: format!("invalid toolset name `{ts}`"),
                });
            }
        }
        if self.discovery.extra_metadata.len() > MAX_EXTRA_METADATA {
            errors.push(DescriptorValidationError::BoundExceeded {
                field: "discovery.extra_metadata".to_owned(),
                actual: self.discovery.extra_metadata.len(),
                max: MAX_EXTRA_METADATA,
            });
        }
        for (k, v) in &self.discovery.extra_metadata {
            if k.trim().is_empty()
                || k.len() > 64
                || v.len() > MAX_METADATA_VALUE_LEN
                || has_disallowed_control(k)
                || has_disallowed_control(v)
            {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "discovery.extra_metadata".to_owned(),
                    reason: format!("invalid metadata entry `{k}`"),
                });
            }
        }
        for cap in &self.scope.required_capabilities {
            if !cap.is_valid() {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "scope.required_capabilities".to_owned(),
                    reason: format!("invalid capability `{cap}`"),
                });
            }
        }
        for origin in &self.scope.allowed_origins {
            if origin.trim().is_empty() || origin.len() > 256 || has_disallowed_control(origin) {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "scope.allowed_origins".to_owned(),
                    reason: format!("invalid allowed origin `{origin}`"),
                });
            }
        }

        if let Err(issues) = self.input_schema.validate_definition() {
            errors.push(DescriptorValidationError::InvalidSchema {
                which: "input_schema".to_owned(),
                issues,
            });
        }
        if let Err(issues) = self.output_schema.validate_definition() {
            errors.push(DescriptorValidationError::InvalidSchema {
                which: "output_schema".to_owned(),
                issues,
            });
        }

        match (self.kind, &self.skill) {
            (EntryKind::Tool, Some(_)) => {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "skill".to_owned(),
                    reason: "tool descriptors must not attach skill bundle metadata".to_owned(),
                });
            }
            (EntryKind::Skill, None) => {
                errors.push(DescriptorValidationError::InvalidMetadata {
                    field: "skill".to_owned(),
                    reason: "skill descriptors must include skill bundle metadata".to_owned(),
                });
            }
            (EntryKind::Skill, Some(bundle)) => {
                if normalize_relative_bundle_path(&bundle.entrypoint).is_err() {
                    errors.push(DescriptorValidationError::InvalidMetadata {
                        field: "skill.entrypoint".to_owned(),
                        reason: format!("unsafe entrypoint path `{}`", bundle.entrypoint),
                    });
                }
                if bundle.supporting_files.len() > MAX_SUPPORTING_FILES {
                    errors.push(DescriptorValidationError::BoundExceeded {
                        field: "skill.supporting_files".to_owned(),
                        actual: bundle.supporting_files.len(),
                        max: MAX_SUPPORTING_FILES,
                    });
                }
                let mut seen_paths = BTreeSet::new();
                for file in &bundle.supporting_files {
                    match normalize_relative_bundle_path(&file.relative_path) {
                        Ok(normalized_path) => {
                            if !seen_paths.insert(normalized_path) {
                                errors.push(DescriptorValidationError::InvalidMetadata {
                                    field: "skill.supporting_files".to_owned(),
                                    reason: format!(
                                        "duplicate supporting file `{}`",
                                        file.relative_path
                                    ),
                                });
                            }
                        }
                        Err(_) => {
                            errors.push(DescriptorValidationError::InvalidMetadata {
                                field: "skill.supporting_files".to_owned(),
                                reason: format!("unsafe relative path `{}`", file.relative_path),
                            });
                        }
                    }
                    if let Some(hash) = &file.sha256
                        && !is_valid_sha256_hex(hash)
                    {
                        errors.push(DescriptorValidationError::InvalidMetadata {
                            field: "skill.supporting_files.sha256".to_owned(),
                            reason: format!("invalid sha256 digest for `{}`", file.relative_path),
                        });
                    }
                    if (file.executable || file.kind == SupportFileKind::Script)
                        && !bundle.has_scripts
                    {
                        errors.push(DescriptorValidationError::InvalidMetadata {
                            field: "skill.has_scripts".to_owned(),
                            reason: "bundle contains script/executable file but `has_scripts` is false"
                                .to_owned(),
                        });
                    }
                }
                if let Some(hash) = &bundle.content_hash
                    && !is_valid_sha256_hex(hash)
                {
                    errors.push(DescriptorValidationError::InvalidMetadata {
                        field: "skill.content_hash".to_owned(),
                        reason: "content_hash must be 64 lowercase hexadecimal characters".to_owned(),
                    });
                }
            }
            (EntryKind::Tool, None) => {}
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    pub fn validate_input(&self, input: &Value) -> Result<(), Vec<ValidationError>> {
        self.input_schema.validate_value(input)
    }

    pub fn validate_output(&self, output: &Value) -> Result<(), Vec<ValidationError>> {
        self.output_schema.validate_value(output)
    }

    /// Exports this entry in Hermes / OpenAI function-tool definition JSON shape.
    pub fn to_hermes_function_schema(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.id.as_str(),
                "description": self.discovery.description,
                "parameters": self.input_schema.to_json_schema(),
            }
        })
    }
}

/// Representation of a `universal-ai-skills-library` `manifest.json` skill entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniversalManifestEntry {
    pub name: String,
    pub directory: String,
    pub description: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub has_scripts: bool,
    #[serde(default)]
    pub scripts: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl UniversalManifestEntry {
    /// Converts a Universal AI Skills Library manifest entry into a canonical BurnOS `Descriptor`.
    pub fn into_descriptor(
        self,
        library_name: impl Into<String>,
        version: Version,
        scope: ScopeRequirement,
    ) -> Result<Descriptor, DescriptorValidationError> {
        let id = EntryId::new(self.name)?;
        let mut desc = Descriptor::skill(id, version, self.description, scope);
        desc.origin = OriginSource::UniversalLibrary {
            library_name: library_name.into(),
            canonical_path: self.directory,
            upstream_repo: None,
            imported_tree: None,
        };
        for alias in self.aliases {
            if !alias.trim().is_empty() {
                desc.discovery.aliases.insert(alias);
            }
        }
        for tag in self.tags {
            if !tag.trim().is_empty() {
                desc.discovery.tags.insert(tag.to_ascii_lowercase());
            }
        }
        let mut supporting_files = Vec::new();
        for script_path in self.scripts {
            let norm = normalize_relative_bundle_path(&script_path)?;
            supporting_files.push(SupportingFileRef {
                relative_path: norm,
                kind: SupportFileKind::Script,
                byte_len: 0,
                sha256: None,
                executable: true,
            });
        }
        supporting_files.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
        let has_scripts = self.has_scripts || !supporting_files.is_empty();
        desc.skill = Some(SkillBundleMetadata {
            has_scripts,
            supporting_files,
            ..SkillBundleMetadata::default()
        });
        Ok(desc)
    }
}

/// Parsed `SKILL.md` frontmatter fields compatible with Hermes, Agent Skills, and Vercel Skills.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFrontmatter {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub license: Option<String>,
    pub category: Option<String>,
    pub platforms: BTreeSet<PlatformTarget>,
    pub tags: BTreeSet<String>,
    pub triggers: Vec<String>,
    pub aliases: BTreeSet<String>,
    pub allowed_tools: BTreeSet<String>,
    pub compatibility: Vec<String>,
    pub internal: bool,
    pub metadata: BTreeMap<String, String>,
    pub body: String,
}

/// Pure-Rust parser for `SKILL.md` YAML-subset frontmatter (strips optional UTF-8 BOM).
pub fn parse_skill_frontmatter(markdown: &str) -> Result<ParsedFrontmatter, DescriptorValidationError> {
    let text = markdown.strip_prefix('\u{feff}').unwrap_or(markdown);
    let normalized = text.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return Err(DescriptorValidationError::InvalidFrontmatter {
            reason: "SKILL.md must begin with `---` frontmatter fence".to_owned(),
        });
    };
    let Some((yaml_block, body)) = split_frontmatter_end(rest) else {
        return Err(DescriptorValidationError::InvalidFrontmatter {
            reason: "unterminated `---` frontmatter fence".to_owned(),
        });
    };

    let mut scalars: BTreeMap<String, String> = BTreeMap::new();
    let mut lists: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut nested_metadata: BTreeMap<String, String> = BTreeMap::new();

    #[derive(Clone, Copy)]
    enum BlockState<'a> {
        Top,
        List(&'a str),
        Metadata,
    }
    let mut state = BlockState::Top;

    for raw_line in yaml_block.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        if indent > 0 || (matches!(state, BlockState::List(_)) && trimmed.starts_with("- ")) {
            match state {
                BlockState::List(key) => {
                    if let Some(item) = trimmed.strip_prefix("- ") {
                        let cleaned = unquote_yaml(item.trim());
                        if !cleaned.is_empty() {
                            lists.entry(key.to_owned()).or_default().push(cleaned);
                        }
                        continue;
                    }
                }
                BlockState::Metadata if indent > 0 => {
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let k = k.trim().to_owned();
                        let v = unquote_yaml(v.trim());
                        if !k.is_empty() {
                            nested_metadata.insert(k, v);
                        }
                        continue;
                    }
                }
                BlockState::Metadata | BlockState::Top => {}
            }
        }
        state = BlockState::Top;
        let Some((key, val)) = raw_line.split_once(':') else {
            return Err(DescriptorValidationError::InvalidFrontmatter {
                reason: format!("malformed frontmatter line: `{trimmed}`"),
            });
        };
        let key = key.trim();
        let val = val.trim();
        if key == "metadata" && val.is_empty() {
            state = BlockState::Metadata;
            continue;
        }
        if val.is_empty() {
            state = BlockState::List(key);
            lists.entry(key.to_owned()).or_default();
            continue;
        }
        if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let items = inner
                .split(',')
                .map(|part| unquote_yaml(part.trim()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>();
            lists.insert(key.to_owned(), items);
        } else {
            scalars.insert(key.to_owned(), unquote_yaml(val));
        }
    }

    let name = scalars
        .remove("name")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DescriptorValidationError::InvalidFrontmatter {
            reason: "frontmatter missing required `name` field".to_owned(),
        })?;
    let description = scalars
        .remove("description")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DescriptorValidationError::InvalidFrontmatter {
            reason: "frontmatter missing required `description` field".to_owned(),
        })?;

    let mut platforms = BTreeSet::new();
    for label in take_list_or_scalar(&mut lists, &mut scalars, "platforms") {
        if let Some(platform) = PlatformTarget::from_label(&label) {
            platforms.insert(platform);
        } else {
            return Err(DescriptorValidationError::InvalidFrontmatter {
                reason: format!("unsupported platform `{label}`"),
            });
        }
    }

    let tags = take_list_or_scalar(&mut lists, &mut scalars, "tags")
        .into_iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    let triggers = take_list_or_scalar(&mut lists, &mut scalars, "triggers");
    let aliases = take_list_or_scalar(&mut lists, &mut scalars, "aliases")
        .into_iter()
        .collect();
    let mut allowed_tools = BTreeSet::new();
    for key in ["allowed-tools", "allowed_tools"] {
        for raw_entry in take_list_or_scalar(&mut lists, &mut scalars, key) {
            for token in raw_entry.split(|c: char| c == ',' || c.is_whitespace()) {
                let t = token.trim();
                if !t.is_empty() {
                    allowed_tools.insert(t.to_owned());
                }
            }
        }
    }
    let compatibility = take_list_or_scalar(&mut lists, &mut scalars, "compatibility");
    let internal = nested_metadata
        .get("internal")
        .or_else(|| scalars.get("internal"))
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"));

    Ok(ParsedFrontmatter {
        name,
        description,
        version: scalars.remove("version"),
        license: scalars.remove("license"),
        category: scalars.remove("category"),
        platforms,
        tags,
        triggers,
        aliases,
        allowed_tools,
        compatibility,
        internal,
        metadata: nested_metadata,
        body: body.to_owned(),
    })
}

fn split_frontmatter_end(rest: &str) -> Option<(&str, &str)> {
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim() == "---" {
            let yaml = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return Some((yaml, body));
        }
        offset += line.len();
    }
    if rest.trim() == "---" {
        return Some(("", ""));
    }
    None
}

fn take_list_or_scalar(
    lists: &mut BTreeMap<String, Vec<String>>,
    scalars: &mut BTreeMap<String, String>,
    key: &str,
) -> Vec<String> {
    if let Some(items) = lists.remove(key) {
        return items;
    }
    if let Some(val) = scalars.remove(key) {
        return vec![val];
    }
    Vec::new()
}

fn unquote_yaml(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].to_owned()
    } else {
        raw.to_owned()
    }
}

/// Returns `true` when `relative_path` matches Vercel/Hermes excluded skill artifacts
/// (`metadata.json`, `.git`, `__pycache__`, `__pypackages__`).
pub fn is_excluded_skill_path(relative_path: &str) -> bool {
    let normalized = relative_path.replace('\\', "/");
    normalized
        .split('/')
        .filter(|p| !p.is_empty())
        .any(|part| EXCLUDED_FILES.contains(&part) || EXCLUDED_DIRS.contains(&part))
}

/// Computes the deterministic SHA-256 content hash over a skill bundle following
/// the Vercel `skills` v2 specification:
/// - Skips `metadata.json`, `.git`, `__pycache__`, and `__pypackages__`.
/// - Normalizes relative paths to `/` separators and rejects escaping/absolute paths.
/// - Normalizes CRLF -> LF for text files (files without a NUL byte); preserves binary files.
/// - Sorts entries by raw UTF-8 path bytes.
/// - Feeds `path NUL decimal_len NUL content` for each file into SHA-256.
pub fn compute_bundle_content_hash<P, B>(files: &[(P, B)]) -> Result<String, DescriptorValidationError>
where
    P: AsRef<str>,
    B: AsRef<[u8]>,
{
    let mut sorted: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (raw_path, raw_bytes) in files {
        let path = normalize_relative_bundle_path(raw_path.as_ref())?;
        if is_excluded_skill_path(&path) {
            continue;
        }
        let normalized_bytes = normalize_text_crlf(raw_bytes.as_ref());
        if sorted.insert(path.clone(), normalized_bytes).is_some() {
            return Err(DescriptorValidationError::InvalidMetadata {
                field: "skill.bundle_files".to_owned(),
                reason: format!("duplicate normalized file path `{path}`"),
            });
        }
    }
    let mut hasher = Sha256::new();
    for (path, content) in &sorted {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(content.len().to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(content);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn normalize_text_crlf(bytes: &[u8]) -> Vec<u8> {
    if bytes.contains(&0) || !bytes.windows(2).any(|w| w == b"\r\n") {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'\r' && bytes[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

pub(crate) fn normalize_relative_bundle_path(raw: &str) -> Result<String, DescriptorValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.chars().any(char::is_control)
    {
        return Err(DescriptorValidationError::InvalidMetadata {
            field: "skill.path".to_owned(),
            reason: format!("invalid relative bundle path `{raw}`"),
        });
    }
    let replaced = trimmed.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(DescriptorValidationError::InvalidMetadata {
                field: "skill.path".to_owned(),
                reason: format!("disallowed path segment in `{raw}`"),
            });
        }
        parts.push(seg);
    }
    if parts.is_empty() || parts.len() > 10 {
        return Err(DescriptorValidationError::InvalidMetadata {
            field: "skill.path".to_owned(),
            reason: format!("bundle path depth out of bounds for `{raw}`"),
        });
    }
    Ok(parts.join("/"))
}

pub(crate) fn is_valid_toolset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

pub(crate) fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn clip_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let ellipsis_len = '…'.len_utf8();
    if max_bytes < ellipsis_len {
        let end = text.floor_char_boundary(max_bytes);
        return text[..end].to_owned();
    }
    let end = text.floor_char_boundary(max_bytes - ellipsis_len);
    format!("{}…", text[..end].trim_end())
}

fn has_disallowed_control(s: &str) -> bool {
    s.chars()
        .any(|c| c == '\0' || matches!(c, '\u{202d}' | '\u{202e}') || (c.is_control() && !matches!(c, '\n' | '\t')))
}

/// Validation failure for a `Descriptor`, `EntryId`, `Version`, or `SKILL.md` frontmatter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DescriptorValidationError {
    InvalidId {
        id: String,
        reason: String,
    },
    InvalidVersion {
        version: String,
        reason: String,
    },
    InvalidFrontmatter {
        reason: String,
    },
    InvalidMetadata {
        field: String,
        reason: String,
    },
    BoundExceeded {
        field: String,
        actual: usize,
        max: usize,
    },
    InvalidSchema {
        which: String,
        issues: Vec<SchemaIssue>,
    },
}

impl fmt::Display for DescriptorValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId { id, reason } => write!(f, "invalid entry id `{id}`: {reason}"),
            Self::InvalidVersion { version, reason } => {
                write!(f, "invalid version `{version}`: {reason}")
            }
            Self::InvalidFrontmatter { reason } => write!(f, "invalid SKILL.md frontmatter: {reason}"),
            Self::InvalidMetadata { field, reason } => write!(f, "{field}: {reason}"),
            Self::BoundExceeded { field, actual, max } => {
                write!(f, "{field} count {actual} exceeds maximum {max}")
            }
            Self::InvalidSchema { which, issues } => {
                write!(f, "{which} has {} schema issue(s)", issues.len())
            }
        }
    }
}

impl std::error::Error for DescriptorValidationError {}
