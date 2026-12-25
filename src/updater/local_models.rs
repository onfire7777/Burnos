//! Hermes-style custom local model configurations with separate Chat and Agent
//! active selectors, TOML and JSON import/export, and a bounded undo stack for
//! instant voice undo.

use crate::{
    Result,
    privacy,
    store::atomic_write,
    tools::{normal, number},
    updater::manifest::{is_valid_sha256_hex, sha256_file},
};
use iri_string::types::UriAbsoluteStr;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

/// Current registry document schema version.
pub const REGISTRY_SCHEMA_VERSION: u32 = 1;

/// Default bounded undo history depth for instant voice undo.
pub const DEFAULT_UNDO_CAPACITY: usize = 32;

/// Maximum number of custom local model entries stored in a registry.
pub const MAX_REGISTERED_MODELS: usize = 128;

/// Maximum allowed system prompt size (32 KiB).
pub const MAX_SYSTEM_PROMPT_BYTES: usize = 32 * 1024;

/// Maximum allowed context length (2M tokens).
pub const MAX_CONTEXT_LENGTH: u32 = 2_097_152;

/// Minimum allowed context length (256 tokens).
pub const MIN_CONTEXT_LENGTH: u32 = 256;

/// Reserved identifier representing the bundled Qwen3 0.6B model.
pub const BUILTIN_ID: &str = "built_in";

/// Supported OpenAI-compatible local inference server types.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalServerKind {
    Ollama,
    LlamaCpp,
    LmStudio,
    Vllm,
    CustomOpenAi,
}

impl LocalServerKind {
    /// Default loopback OpenAI-compatible `/v1` base URL for well-known local servers.
    pub const fn default_base_url(self) -> Option<&'static str> {
        match self {
            Self::Ollama => Some("http://127.0.0.1:11434/v1"),
            Self::LlamaCpp => Some("http://127.0.0.1:8080/v1"),
            Self::LmStudio => Some("http://127.0.0.1:1234/v1"),
            Self::Vllm => Some("http://127.0.0.1:8000/v1"),
            Self::CustomOpenAi => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::LlamaCpp => "llama_cpp",
            Self::LmStudio => "lm_studio",
            Self::Vllm => "vllm",
            Self::CustomOpenAi => "custom_open_ai",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::LlamaCpp => "llama.cpp",
            Self::LmStudio => "LM Studio",
            Self::Vllm => "vLLM",
            Self::CustomOpenAi => "OpenAI-compatible server",
        }
    }

    /// Parse a spoken or written server kind name.
    pub fn parse_name(raw: &str) -> Option<Self> {
        match normal(raw).as_str() {
            "ollama" => Some(Self::Ollama),
            "llama.cpp" | "llamacpp" | "llama cpp" | "llama_cpp" | "llama-cpp" | "llama server" => {
                Some(Self::LlamaCpp)
            }
            "lm studio" | "lmstudio" | "lm_studio" | "lm-studio" | "l m studio" => {
                Some(Self::LmStudio)
            }
            "vllm" | "v l l m" | "v-llm" => Some(Self::Vllm),
            "custom" | "custom openai" | "custom_open_ai" | "openai compatible"
            | "openai-compatible" | "local server" => Some(Self::CustomOpenAi),
            _ => None,
        }
    }
}

impl fmt::Display for LocalServerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display_name())
    }
}

/// Where a custom local model runs: a local GGUF file or an OpenAI-compatible local server.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelSource {
    GgufFile {
        path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sha256: Option<String>,
    },
    OpenAiServer {
        server: LocalServerKind,
        base_url: String,
        model_id: String,
        /// Optional environment variable name storing a bearer token (never a literal secret).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key_env: Option<String>,
    },
}

impl ModelSource {
    /// True if this source is either an on-disk GGUF file or a loopback server (`127.0.0.1` / `localhost` / `::1`).
    pub fn is_strictly_local(&self) -> bool {
        match self {
            Self::GgufFile { .. } => true,
            Self::OpenAiServer { base_url, .. } => is_loopback_base_url(base_url),
        }
    }

    /// Build the `/chat/completions` endpoint URL for OpenAI-compatible server sources.
    pub fn chat_completions_url(&self) -> Option<String> {
        match self {
            Self::OpenAiServer { base_url, .. } => {
                Some(format!("{}/chat/completions", base_url.trim_end_matches('/')))
            }
            Self::GgufFile { .. } => None,
        }
    }

    /// Build the `/models` discovery endpoint URL for OpenAI-compatible server sources.
    pub fn models_url(&self) -> Option<String> {
        match self {
            Self::OpenAiServer { base_url, .. } => {
                Some(format!("{}/models", base_url.trim_end_matches('/')))
            }
            Self::GgufFile { .. } => None,
        }
    }
}

/// Generation and prompt parameters for a custom local model configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationParams {
    #[serde(default = "default_context_length")]
    pub context_length: u32,
    #[serde(default = "default_temperature")]
    pub temperature: f32,
    #[serde(default = "default_top_p")]
    pub top_p: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
}

const fn default_context_length() -> u32 {
    8192
}
const fn default_temperature() -> f32 {
    0.7
}
const fn default_top_p() -> f32 {
    0.9
}

impl Default for GenerationParams {
    fn default() -> Self {
        Self {
            context_length: default_context_length(),
            temperature: default_temperature(),
            top_p: default_top_p(),
            system_prompt: None,
        }
    }
}

impl GenerationParams {
    pub fn validate(&self) -> Result<()> {
        if !(MIN_CONTEXT_LENGTH..=MAX_CONTEXT_LENGTH).contains(&self.context_length) {
            return Err(format!(
                "Context length must be between {MIN_CONTEXT_LENGTH} and {MAX_CONTEXT_LENGTH} tokens."
            )
            .into());
        }
        if !self.temperature.is_finite() || !(0.0..=2.0).contains(&self.temperature) {
            return Err("Temperature must be a finite number between 0.0 and 2.0.".into());
        }
        if !self.top_p.is_finite() || self.top_p <= 0.0 || self.top_p > 1.0 {
            return Err("top_p must be a finite number greater than 0.0 and at most 1.0.".into());
        }
        if let Some(prompt) = &self.system_prompt {
            if prompt.len() > MAX_SYSTEM_PROMPT_BYTES {
                return Err("System prompt exceeds the 32 KiB limit.".into());
            }
            if prompt
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                return Err("System prompt contains unsupported control characters.".into());
            }
            if privacy::sensitive(prompt) {
                return Err("System prompt must not contain credentials or API keys.".into());
            }
        }
        Ok(())
    }
}

/// Partial parameter update applied to an existing [`LocalModelConfig`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelParamPatch {
    pub context_length: Option<u32>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    /// `Some(Some(prompt))` sets prompt, `Some(None)` clears prompt, `None` leaves unchanged.
    pub system_prompt: Option<Option<String>>,
}

/// Complete Hermes-style custom local model configuration entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalModelConfig {
    pub id: String,
    pub label: String,
    pub source: ModelSource,
    #[serde(default)]
    pub params: GenerationParams,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl LocalModelConfig {
    /// Create a custom GGUF file model configuration.
    pub fn gguf(
        id: impl Into<String>,
        label: impl Into<String>,
        gguf_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            source: ModelSource::GgufFile {
                path: gguf_path.into(),
                sha256: None,
            },
            params: GenerationParams::default(),
            tags: Vec::new(),
        }
    }

    /// Create an OpenAI-compatible local server configuration.
    pub fn openai_server(
        id: impl Into<String>,
        label: impl Into<String>,
        server: LocalServerKind,
        base_url: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            source: ModelSource::OpenAiServer {
                server,
                base_url: base_url.into(),
                model_id: model_id.into(),
                api_key_env: None,
            },
            params: GenerationParams::default(),
            tags: Vec::new(),
        }
    }

    pub fn ollama(
        id: impl Into<String>,
        label: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self::openai_server(
            id,
            label,
            LocalServerKind::Ollama,
            LocalServerKind::Ollama.default_base_url().unwrap(),
            model_id,
        )
    }

    pub fn llama_cpp(
        id: impl Into<String>,
        label: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self::openai_server(
            id,
            label,
            LocalServerKind::LlamaCpp,
            LocalServerKind::LlamaCpp.default_base_url().unwrap(),
            model_id,
        )
    }

    pub fn lm_studio(
        id: impl Into<String>,
        label: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self::openai_server(
            id,
            label,
            LocalServerKind::LmStudio,
            LocalServerKind::LmStudio.default_base_url().unwrap(),
            model_id,
        )
    }

    pub fn vllm(
        id: impl Into<String>,
        label: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Self::openai_server(
            id,
            label,
            LocalServerKind::Vllm,
            LocalServerKind::Vllm.default_base_url().unwrap(),
            model_id,
        )
    }

    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        if let ModelSource::OpenAiServer { base_url, .. } = &mut self.source {
            *base_url = url.into();
        }
        self
    }

    pub fn with_sha256(mut self, digest: impl Into<String>) -> Self {
        if let ModelSource::GgufFile { sha256, .. } = &mut self.source {
            *sha256 = Some(digest.into());
        }
        self
    }

    pub fn with_api_key_env(mut self, env_var: impl Into<String>) -> Self {
        if let ModelSource::OpenAiServer { api_key_env, .. } = &mut self.source {
            *api_key_env = Some(env_var.into());
        }
        self
    }

    pub fn with_context_length(mut self, context_length: u32) -> Self {
        self.params.context_length = context_length;
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.params.temperature = temperature;
        self
    }

    pub fn with_top_p(mut self, top_p: f32) -> Self {
        self.params.top_p = top_p;
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.params.system_prompt = Some(prompt.into());
        self
    }

    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Validate identifier, label, source, generation params, and tags.
    pub fn validate(&self) -> Result<()> {
        validate_model_id_slug(&self.id)?;
        validate_label(&self.label)?;
        self.params.validate()?;
        if self.tags.len() > 16 {
            return Err("A local model may declare at most 16 tags.".into());
        }
        for tag in &self.tags {
            if tag.is_empty()
                || tag.len() > 32
                || !tag
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            {
                return Err(format!("Invalid model tag '{tag}'.").into());
            }
        }
        match &self.source {
            ModelSource::GgufFile { path: gguf_path, sha256 } => {
                validate_gguf_path(gguf_path)?;
                if let Some(digest) = sha256
                    && !is_valid_sha256_hex(digest)
                {
                    return Err("Pinned GGUF sha256 must be 64 lowercase hex characters.".into());
                }
            }
            ModelSource::OpenAiServer {
                base_url,
                model_id,
                api_key_env,
                ..
            } => {
                validate_server_base_url(base_url)?;
                validate_remote_model_id(model_id)?;
                if let Some(env_name) = api_key_env {
                    validate_env_var_name(env_name)?;
                }
            }
        }
        Ok(())
    }

    /// For GGUF sources, check that the file exists on disk (non-symlink), has a GGUF v2/v3 header,
    /// and matches any pinned SHA-256 digest. Returns verified byte length.
    pub fn verify_gguf_on_disk(&self) -> Result<u64> {
        let ModelSource::GgufFile {
            path: gguf_path,
            sha256,
        } = &self.source
        else {
            return Err("Disk GGUF check applies only to GGUF file model sources.".into());
        };
        validate_gguf_path(gguf_path)?;
        let meta = fs::symlink_metadata(gguf_path)?;
        if meta.is_symlink() || !meta.is_file() {
            return Err("GGUF model target must be a regular non-symlink file.".into());
        }
        let mut f = File::open(gguf_path)?;
        let mut header = [0u8; 8];
        f.read_exact(&mut header)?;
        if !matches!(&header, b"GGUF\x02\0\0\0" | b"GGUF\x03\0\0\0") {
            return Err("Expected GGUF version 2 or 3 file header.".into());
        }
        if let Some(expected) = sha256 {
            let actual = sha256_file(gguf_path)?;
            if actual != *expected {
                return Err("GGUF file SHA-256 does not match the pinned digest.".into());
            }
        }
        Ok(meta.len())
    }
}

/// Separate role selector for Chat vs Agent models (or Both together).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Chat,
    Agent,
    Both,
}

impl ModelRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Agent => "agents",
            Self::Both => "chat and agents",
        }
    }
}

impl fmt::Display for ModelRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Active selection for either the Chat role or the Agent role.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ActiveModelChoice {
    #[default]
    BuiltIn,
    Custom(String),
}

impl ActiveModelChoice {
    pub fn as_id(&self) -> &str {
        match self {
            Self::BuiltIn => BUILTIN_ID,
            Self::Custom(id) => id.as_str(),
        }
    }

    pub fn from_id(id: &str) -> Self {
        if id.is_empty() || id.eq_ignore_ascii_case(BUILTIN_ID) || id.eq_ignore_ascii_case("builtin")
        {
            Self::BuiltIn
        } else {
            Self::Custom(id.to_owned())
        }
    }
}

impl Serialize for ActiveModelChoice {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_id())
    }
}

impl<'de> Deserialize<'de> for ActiveModelChoice {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Self::from_id(&s))
    }
}

/// Export/import serialization format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigFormat {
    Toml,
    Json,
}

/// Result of resolving a spoken model query against the registry.
#[derive(Clone, Debug, PartialEq)]
pub enum SpokenModelMatch<'a> {
    BuiltIn,
    Exact(&'a LocalModelConfig),
    Ambiguous(Vec<&'a LocalModelConfig>),
    NotFound,
}

/// Receipt returned after switching Chat/Agent active selectors.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectionChange {
    pub role: ModelRole,
    pub previous_chat: ActiveModelChoice,
    pub previous_agent: ActiveModelChoice,
    pub current_chat: ActiveModelChoice,
    pub current_agent: ActiveModelChoice,
    pub changed: bool,
}

/// Receipt returned when an undo or redo operation restores a previous state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UndoReceipt {
    pub description: String,
    pub active_chat: ActiveModelChoice,
    pub active_agent: ActiveModelChoice,
    pub remaining_undo: usize,
    pub remaining_redo: usize,
}

/// Summary returned when merging an imported TOML/JSON document.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImportReport {
    pub added: usize,
    pub updated: usize,
    pub chat_changed: bool,
    pub agent_changed: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct RegistrySnapshot {
    models: BTreeMap<String, LocalModelConfig>,
    chat: ActiveModelChoice,
    agent: ActiveModelChoice,
}

#[derive(Clone, Debug, PartialEq)]
struct UndoEntry {
    description: String,
    snapshot: RegistrySnapshot,
}

/// Wire document for TOML and JSON persistence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryDocument {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    active: ActiveDocument,
    #[serde(default)]
    models: Vec<LocalModelConfig>,
}

const fn default_schema_version() -> u32 {
    REGISTRY_SCHEMA_VERSION
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveDocument {
    #[serde(default)]
    chat: ActiveModelChoice,
    #[serde(default)]
    agent: ActiveModelChoice,
}

/// Hermes-style local model registry with separate Chat/Agent active selectors,
/// TOML/JSON import/export, and a bounded undo/redo stack for instant voice undo.
#[derive(Clone, Debug)]
pub struct LocalModelRegistry {
    models: BTreeMap<String, LocalModelConfig>,
    chat: ActiveModelChoice,
    agent: ActiveModelChoice,
    undo_stack: VecDeque<UndoEntry>,
    redo_stack: VecDeque<UndoEntry>,
    max_undo: usize,
}

impl Default for LocalModelRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalModelRegistry {
    /// Create an empty registry with both Chat and Agent set to `BuiltIn`.
    pub fn new() -> Self {
        Self::with_undo_capacity(DEFAULT_UNDO_CAPACITY)
    }

    /// Create an empty registry with an explicit bounded undo capacity (minimum 1).
    pub fn with_undo_capacity(max_undo: usize) -> Self {
        Self {
            models: BTreeMap::new(),
            chat: ActiveModelChoice::BuiltIn,
            agent: ActiveModelChoice::BuiltIn,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            max_undo: max_undo.max(1),
        }
    }

    /// Maximum snapshots retained on the undo stack.
    pub fn undo_capacity(&self) -> usize {
        self.max_undo
    }

    /// Current number of available undo steps.
    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    /// Current number of available redo steps.
    pub fn redo_depth(&self) -> usize {
        self.redo_stack.len()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Peek at the human-readable description of the most recent undoable action.
    pub fn peek_undo(&self) -> Option<&str> {
        self.undo_stack.back().map(|e| e.description.as_str())
    }

    pub fn len(&self) -> usize {
        self.models.len()
    }

    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&LocalModelConfig> {
        self.models.get(id)
    }

    /// List all registered custom local models in deterministic ID order.
    pub fn list(&self) -> Vec<&LocalModelConfig> {
        self.models.values().collect()
    }

    pub fn active_chat_choice(&self) -> &ActiveModelChoice {
        &self.chat
    }

    pub fn active_agent_choice(&self) -> &ActiveModelChoice {
        &self.agent
    }

    pub fn active_chat(&self) -> Option<&LocalModelConfig> {
        match &self.chat {
            ActiveModelChoice::BuiltIn => None,
            ActiveModelChoice::Custom(id) => self.models.get(id),
        }
    }

    pub fn active_agent(&self) -> Option<&LocalModelConfig> {
        match &self.agent {
            ActiveModelChoice::BuiltIn => None,
            ActiveModelChoice::Custom(id) => self.models.get(id),
        }
    }

    fn snapshot(&self) -> RegistrySnapshot {
        RegistrySnapshot {
            models: self.models.clone(),
            chat: self.chat.clone(),
            agent: self.agent.clone(),
        }
    }

    fn push_undo(&mut self, description: impl Into<String>, snapshot: RegistrySnapshot) {
        if self.undo_stack.len() >= self.max_undo {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(UndoEntry {
            description: description.into(),
            snapshot,
        });
        self.redo_stack.clear();
    }

    /// Register a new custom local model or replace an existing one by ID.
    /// Returns `Ok(true)` if inserted as new, `Ok(false)` if an existing entry was updated.
    pub fn register(&mut self, config: LocalModelConfig) -> Result<bool> {
        config.validate()?;
        let is_new = !self.models.contains_key(&config.id);
        if is_new && self.models.len() >= MAX_REGISTERED_MODELS {
            return Err(format!(
                "Local model registry is full (limit {MAX_REGISTERED_MODELS})."
            )
            .into());
        }
        if self.models.get(&config.id) == Some(&config) {
            return Ok(false);
        }
        let before = self.snapshot();
        let action = if is_new {
            format!("Added model {}", config.label)
        } else {
            format!("Updated model {}", config.label)
        };
        self.models.insert(config.id.clone(), config);
        self.push_undo(action, before);
        Ok(is_new)
    }

    /// Register a model and immediately assign it to `role` in a single atomic undo step.
    pub fn register_and_select(
        &mut self,
        config: LocalModelConfig,
        role: ModelRole,
    ) -> Result<SelectionChange> {
        config.validate()?;
        let is_new = !self.models.contains_key(&config.id);
        if is_new && self.models.len() >= MAX_REGISTERED_MODELS {
            return Err(format!(
                "Local model registry is full (limit {MAX_REGISTERED_MODELS})."
            )
            .into());
        }
        let before = self.snapshot();
        let previous_chat = self.chat.clone();
        let previous_agent = self.agent.clone();
        let id = config.id.clone();
        let label = config.label.clone();
        self.models.insert(id.clone(), config);
        let choice = ActiveModelChoice::Custom(id);
        if matches!(role, ModelRole::Chat | ModelRole::Both) {
            self.chat = choice.clone();
        }
        if matches!(role, ModelRole::Agent | ModelRole::Both) {
            self.agent = choice;
        }
        let changed = self.models != before.models
            || self.chat != before.chat
            || self.agent != before.agent;
        if changed {
            self.push_undo(
                format!("Added {label} and selected it for {}", role.label()),
                before,
            );
        }
        Ok(SelectionChange {
            role,
            previous_chat,
            previous_agent,
            current_chat: self.chat.clone(),
            current_agent: self.agent.clone(),
            changed,
        })
    }

    /// Remove a custom model by ID. Any active role using it reverts to `BuiltIn`.
    pub fn remove(&mut self, id: &str) -> Result<LocalModelConfig> {
        if !self.models.contains_key(id) {
            return Err(format!("No custom local model named '{id}'.").into());
        }
        let before = self.snapshot();
        let removed = self.models.remove(id).expect("checked contains_key");
        if self.chat == ActiveModelChoice::Custom(id.to_owned()) {
            self.chat = ActiveModelChoice::BuiltIn;
        }
        if self.agent == ActiveModelChoice::Custom(id.to_owned()) {
            self.agent = ActiveModelChoice::BuiltIn;
        }
        self.push_undo(format!("Removed model {}", removed.label), before);
        Ok(removed)
    }

    /// Update generation parameters (context length, temperature, top-p, system prompt) on a model.
    pub fn update_params(
        &mut self,
        id: &str,
        patch: ModelParamPatch,
    ) -> Result<&LocalModelConfig> {
        let current = self
            .models
            .get(id)
            .ok_or_else(|| format!("No custom local model named '{id}'."))?;
        let mut updated = current.clone();
        if let Some(ctx) = patch.context_length {
            updated.params.context_length = ctx;
        }
        if let Some(temp) = patch.temperature {
            updated.params.temperature = temp;
        }
        if let Some(top_p) = patch.top_p {
            updated.params.top_p = top_p;
        }
        if let Some(prompt_update) = patch.system_prompt {
            updated.params.system_prompt = prompt_update;
        }
        updated.validate()?;
        if updated != *current {
            let before = self.snapshot();
            let desc = format!("Updated parameters for {}", updated.label);
            self.models.insert(id.to_owned(), updated);
            self.push_undo(desc, before);
        }
        Ok(self.models.get(id).expect("model exists"))
    }

    /// Set the active model for `Chat`, `Agent`, or `Both` roles independently.
    pub fn select(
        &mut self,
        role: ModelRole,
        choice: ActiveModelChoice,
    ) -> Result<SelectionChange> {
        if let ActiveModelChoice::Custom(ref id) = choice
            && !self.models.contains_key(id)
        {
            return Err(format!("Cannot select unknown custom model '{id}'.").into());
        }
        let previous_chat = self.chat.clone();
        let previous_agent = self.agent.clone();
        let target_label = match &choice {
            ActiveModelChoice::BuiltIn => "built-in Qwen3 0.6B".to_owned(),
            ActiveModelChoice::Custom(id) => self.models[id].label.clone(),
        };
        let next_chat = match role {
            ModelRole::Chat | ModelRole::Both => choice.clone(),
            ModelRole::Agent => self.chat.clone(),
        };
        let next_agent = match role {
            ModelRole::Agent | ModelRole::Both => choice,
            ModelRole::Chat => self.agent.clone(),
        };
        let changed = next_chat != self.chat || next_agent != self.agent;
        if changed {
            let before = self.snapshot();
            self.chat = next_chat;
            self.agent = next_agent;
            self.push_undo(
                format!("Switched {} model to {target_label}", role.label()),
                before,
            );
        }
        Ok(SelectionChange {
            role,
            previous_chat,
            previous_agent,
            current_chat: self.chat.clone(),
            current_agent: self.agent.clone(),
            changed,
        })
    }

    /// Instantly undo the most recent registry or model-selection mutation.
    pub fn undo(&mut self) -> Option<UndoReceipt> {
        let entry = self.undo_stack.pop_back()?;
        let current = self.snapshot();
        if self.redo_stack.len() >= self.max_undo {
            self.redo_stack.pop_front();
        }
        self.redo_stack.push_back(UndoEntry {
            description: entry.description.clone(),
            snapshot: current,
        });
        self.models = entry.snapshot.models;
        self.chat = entry.snapshot.chat;
        self.agent = entry.snapshot.agent;
        Some(UndoReceipt {
            description: entry.description,
            active_chat: self.chat.clone(),
            active_agent: self.agent.clone(),
            remaining_undo: self.undo_stack.len(),
            remaining_redo: self.redo_stack.len(),
        })
    }

    /// Re-apply the most recently undone mutation.
    pub fn redo(&mut self) -> Option<UndoReceipt> {
        let entry = self.redo_stack.pop_back()?;
        let current = self.snapshot();
        if self.undo_stack.len() >= self.max_undo {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(UndoEntry {
            description: entry.description.clone(),
            snapshot: current,
        });
        self.models = entry.snapshot.models;
        self.chat = entry.snapshot.chat;
        self.agent = entry.snapshot.agent;
        Some(UndoReceipt {
            description: entry.description,
            active_chat: self.chat.clone(),
            active_agent: self.agent.clone(),
            remaining_undo: self.undo_stack.len(),
            remaining_redo: self.redo_stack.len(),
        })
    }

    /// Resolve a spoken name, ID, 1-based ordinal index, or unique partial match.
    pub fn resolve_spoken(&self, raw: &str) -> SpokenModelMatch<'_> {
        let query = normal(raw);
        if query.is_empty() {
            return SpokenModelMatch::NotFound;
        }
        if matches!(
            query.as_str(),
            "built in"
                | "builtin"
                | "built-in"
                | "built_in"
                | "default"
                | "built in model"
                | "default model"
                | "qwen3 0.6b"
        ) {
            return SpokenModelMatch::BuiltIn;
        }
        // 1. Exact ID match (case-insensitive)
        if let Some(found) = self
            .models
            .values()
            .find(|m| m.id.eq_ignore_ascii_case(raw.trim()) || m.id.eq_ignore_ascii_case(&query))
        {
            return SpokenModelMatch::Exact(found);
        }
        // 2. Exact label match (normalized)
        let exact_labels: Vec<_> = self
            .models
            .values()
            .filter(|m| normal(&m.label) == query)
            .collect();
        if exact_labels.len() == 1 {
            return SpokenModelMatch::Exact(exact_labels[0]);
        }
        if exact_labels.len() > 1 {
            return SpokenModelMatch::Ambiguous(exact_labels);
        }
        // 3. 1-based spoken number index into deterministic list order
        let ordinal_word = query.strip_prefix("number ").unwrap_or(&query);
        if let Some(n) = number(ordinal_word).and_then(|v| usize::try_from(v).ok())
            && n >= 1
            && let Some(found) = self.models.values().nth(n - 1)
        {
            return SpokenModelMatch::Exact(found);
        }
        // 4. Compact alphanumeric substring match across ID, label, model_id, server name, tags
        let compact_query = compact_spoken(&query);
        if compact_query.is_empty() {
            return SpokenModelMatch::NotFound;
        }
        let matches: Vec<_> = self
            .models
            .values()
            .filter(|m| {
                compact_spoken(&m.id).contains(&compact_query)
                    || compact_spoken(&m.label).contains(&compact_query)
                    || m.tags
                        .iter()
                        .any(|t| compact_spoken(t).contains(&compact_query))
                    || match &m.source {
                        ModelSource::OpenAiServer {
                            server, model_id, ..
                        } => {
                            compact_spoken(model_id).contains(&compact_query)
                                || compact_spoken(server.display_name()).contains(&compact_query)
                        }
                        ModelSource::GgufFile { path: gguf_path, .. } => gguf_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .is_some_and(|stem| compact_spoken(stem).contains(&compact_query)),
                    }
            })
            .collect();
        match matches.len() {
            0 => SpokenModelMatch::NotFound,
            1 => SpokenModelMatch::Exact(matches[0]),
            _ => SpokenModelMatch::Ambiguous(matches),
        }
    }

    /// Human- and voice-friendly summary of Chat and Agent active selections.
    pub fn status_summary(&self) -> String {
        let format_choice = |c: &ActiveModelChoice| match c {
            ActiveModelChoice::BuiltIn => "Built-in Qwen3 0.6B".to_owned(),
            ActiveModelChoice::Custom(id) => self
                .models
                .get(id)
                .map(|m| format!("{} ({})", m.label, describe_source(&m.source)))
                .unwrap_or_else(|| format!("Custom ({id})")),
        };
        format!(
            "Chat: {}. Agents: {}. {} custom local models configured.",
            format_choice(&self.chat),
            format_choice(&self.agent),
            self.models.len()
        )
    }

    fn to_document(&self) -> RegistryDocument {
        RegistryDocument {
            schema_version: REGISTRY_SCHEMA_VERSION,
            active: ActiveDocument {
                chat: self.chat.clone(),
                agent: self.agent.clone(),
            },
            models: self.models.values().cloned().collect(),
        }
    }

    fn from_document(doc: RegistryDocument) -> Result<Self> {
        if doc.schema_version != REGISTRY_SCHEMA_VERSION {
            return Err(format!(
                "Unsupported local model config schema version {} (expected {}).",
                doc.schema_version, REGISTRY_SCHEMA_VERSION
            )
            .into());
        }
        if doc.models.len() > MAX_REGISTERED_MODELS {
            return Err(format!(
                "Too many models in config (limit {MAX_REGISTERED_MODELS})."
            )
            .into());
        }
        let mut models = BTreeMap::new();
        for model in doc.models {
            model.validate()?;
            if models.insert(model.id.clone(), model).is_some() {
                return Err("Duplicate model ID in imported configuration.".into());
            }
        }
        for (role_name, choice) in [("chat", &doc.active.chat), ("agent", &doc.active.agent)] {
            if let ActiveModelChoice::Custom(id) = choice
                && !models.contains_key(id)
            {
                return Err(format!(
                    "Active {role_name} model '{id}' is not defined in the imported configuration."
                )
                .into());
            }
        }
        Ok(Self {
            models,
            chat: doc.active.chat,
            agent: doc.active.agent,
            undo_stack: VecDeque::new(),
            redo_stack: VecDeque::new(),
            max_undo: DEFAULT_UNDO_CAPACITY,
        })
    }

    /// Export this registry as pretty-printed JSON.
    pub fn export_json(&self) -> Result<String> {
        serde_json::to_string_pretty(&self.to_document())
            .map_err(|err| format!("Failed to serialize local models JSON: {err}").into())
    }

    /// Parse and validate a fresh registry from JSON text.
    pub fn import_json(raw: &str) -> Result<Self> {
        let doc: RegistryDocument = serde_json::from_str(raw)
            .map_err(|err| format!("Invalid local models JSON: {err}"))?;
        Self::from_document(doc)
    }

    /// Export this registry as standards-compliant Hermes-style TOML.
    pub fn export_toml(&self) -> Result<String> {
        let doc = self.to_document();
        let mut out = String::new();
        out.push_str(&format!("schema_version = {}\n\n", doc.schema_version));
        out.push_str("[active]\n");
        out.push_str(&format!("chat = {}\n", toml_quote(doc.active.chat.as_id())));
        out.push_str(&format!("agent = {}\n", toml_quote(doc.active.agent.as_id())));
        for model in &doc.models {
            out.push_str("\n[[models]]\n");
            out.push_str(&format!("id = {}\n", toml_quote(&model.id)));
            out.push_str(&format!("label = {}\n", toml_quote(&model.label)));
            if !model.tags.is_empty() {
                let items: Vec<String> = model.tags.iter().map(|t| toml_quote(t)).collect();
                out.push_str(&format!("tags = [{}]\n", items.join(", ")));
            }
            out.push_str("\n[models.source]\n");
            match &model.source {
                ModelSource::GgufFile { path: gguf_path, sha256 } => {
                    out.push_str("kind = \"gguf_file\"\n");
                    let path_str = gguf_path
                        .to_str()
                        .ok_or("GGUF path must be valid UTF-8 to export as TOML.")?;
                    out.push_str(&format!("path = {}\n", toml_quote(path_str)));
                    if let Some(hash) = sha256 {
                        out.push_str(&format!("sha256 = {}\n", toml_quote(hash)));
                    }
                }
                ModelSource::OpenAiServer {
                    server,
                    base_url,
                    model_id,
                    api_key_env,
                } => {
                    out.push_str("kind = \"open_ai_server\"\n");
                    out.push_str(&format!("server = {}\n", toml_quote(server.as_str())));
                    out.push_str(&format!("base_url = {}\n", toml_quote(base_url)));
                    out.push_str(&format!("model_id = {}\n", toml_quote(model_id)));
                    if let Some(env_var) = api_key_env {
                        out.push_str(&format!("api_key_env = {}\n", toml_quote(env_var)));
                    }
                }
            }
            out.push_str("\n[models.params]\n");
            out.push_str(&format!("context_length = {}\n", model.params.context_length));
            out.push_str(&format!(
                "temperature = {}\n",
                toml_float(model.params.temperature)
            ));
            out.push_str(&format!("top_p = {}\n", toml_float(model.params.top_p)));
            if let Some(prompt) = &model.params.system_prompt {
                out.push_str(&format!("system_prompt = {}\n", toml_quote(prompt)));
            }
        }
        Ok(out)
    }

    /// Parse and validate a fresh registry from TOML text using the `toml` crate.
    pub fn import_toml(raw: &str) -> Result<Self> {
        let doc: RegistryDocument =
            toml::from_str(raw).map_err(|err| format!("Invalid local models TOML: {err}"))?;
        Self::from_document(doc)
    }

    /// Merge models and active selections from JSON into `self` as a single undoable transaction.
    pub fn merge_from_json(&mut self, raw: &str) -> Result<ImportReport> {
        let incoming = Self::import_json(raw)?;
        self.merge_from_registry(incoming, "Imported local models from JSON")
    }

    /// Merge models and active selections from TOML into `self` as a single undoable transaction.
    pub fn merge_from_toml(&mut self, raw: &str) -> Result<ImportReport> {
        let incoming = Self::import_toml(raw)?;
        self.merge_from_registry(incoming, "Imported local models from TOML")
    }

    fn merge_from_registry(
        &mut self,
        incoming: Self,
        description: &str,
    ) -> Result<ImportReport> {
        let new_count = incoming
            .models
            .keys()
            .filter(|id| !self.models.contains_key(*id))
            .count();
        if self.models.len() + new_count > MAX_REGISTERED_MODELS {
            return Err(format!(
                "Import exceeds maximum of {MAX_REGISTERED_MODELS} local models."
            )
            .into());
        }
        let before = self.snapshot();
        let mut added = 0;
        let mut updated = 0;
        for (id, model) in incoming.models {
            match self.models.get(&id) {
                None => {
                    self.models.insert(id, model);
                    added += 1;
                }
                Some(existing) if existing != &model => {
                    self.models.insert(id, model);
                    updated += 1;
                }
                Some(_) => {}
            }
        }
        let mut chat_changed = false;
        let mut agent_changed = false;
        if incoming.chat != ActiveModelChoice::BuiltIn && self.chat != incoming.chat {
            self.chat = incoming.chat;
            chat_changed = true;
        }
        if incoming.agent != ActiveModelChoice::BuiltIn && self.agent != incoming.agent {
            self.agent = incoming.agent;
            agent_changed = true;
        }
        if added > 0 || updated > 0 || chat_changed || agent_changed {
            self.push_undo(description, before);
        }
        Ok(ImportReport {
            added,
            updated,
            chat_changed,
            agent_changed,
        })
    }

    /// Atomically persist this registry to a `.toml` or `.json` file on disk.
    pub fn save_to_file(&self, file_path: &Path) -> Result<()> {
        let format = format_from_extension(file_path)?;
        let content = match format {
            ConfigFormat::Toml => self.export_toml()?,
            ConfigFormat::Json => self.export_json()?,
        };
        if let Some(parent) = file_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        atomic_write(file_path, content.as_bytes())
    }

    /// Load and validate a registry from a `.toml` or `.json` file on disk (refusing symlinks).
    pub fn load_from_file(file_path: &Path) -> Result<Self> {
        let meta = fs::symlink_metadata(file_path)?;
        if meta.is_symlink() || !meta.is_file() {
            return Err("Model config file must be a regular non-symlink file.".into());
        }
        if meta.len() > 2 * 1024 * 1024 {
            return Err("Model config file exceeds the 2 MiB limit.".into());
        }
        let format = format_from_extension(file_path)?;
        let raw = fs::read_to_string(file_path)?;
        match format {
            ConfigFormat::Toml => Self::import_toml(&raw),
            ConfigFormat::Json => Self::import_json(&raw),
        }
    }
}

/// Convert a free-form model name into a valid deterministic registry slug.
pub fn slugify_model_id(raw: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(ch, '-' | '_' | '.' | ':' | '/' | ' ') && !slug.is_empty() && !prev_dash
        {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 60 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty()
        || slug.eq_ignore_ascii_case(BUILTIN_ID)
        || slug.eq_ignore_ascii_case("builtin")
    {
        "custom-model".to_owned()
    } else {
        slug
    }
}

fn format_from_extension(file_path: &Path) -> Result<ConfigFormat> {
    match file_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("toml") => Ok(ConfigFormat::Toml),
        Some("json") => Ok(ConfigFormat::Json),
        _ => Err("Local model configuration files must end in .toml or .json.".into()),
    }
}

fn describe_source(source: &ModelSource) -> String {
    match source {
        ModelSource::GgufFile { path: gguf_path, .. } => gguf_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("GGUF file")
            .to_owned(),
        ModelSource::OpenAiServer {
            server, model_id, ..
        } => format!("{} · {model_id}", server.display_name()),
    }
}

fn compact_spoken(s: &str) -> String {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|w| {
            number(w)
                .map(|n| n.to_string())
                .unwrap_or_else(|| w.to_ascii_lowercase())
        })
        .collect()
}

fn validate_model_id_slug(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 {
        return Err("Model ID must be between 1 and 64 characters.".into());
    }
    if id.eq_ignore_ascii_case(BUILTIN_ID) || id.eq_ignore_ascii_case("builtin") {
        return Err("Model ID 'built_in' is reserved for the bundled model.".into());
    }
    if !id.starts_with(|c: char| c.is_ascii_alphanumeric())
        || id.ends_with(['.', '-'])
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return Err(format!("Invalid model ID '{id}'.").into());
    }
    Ok(())
}

fn validate_label(label: &str) -> Result<()> {
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err("Model label must be between 1 and 80 characters.".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Model label must not contain control characters.".into());
    }
    if privacy::sensitive(trimmed) {
        return Err("Model label must not contain credentials.".into());
    }
    Ok(())
}

fn validate_gguf_path(gguf_path: &Path) -> Result<()> {
    let raw = gguf_path
        .to_str()
        .ok_or("GGUF file path must be valid UTF-8.")?;
    if raw.trim().is_empty() || raw.len() > 1024 || raw.chars().any(char::is_control) {
        return Err("GGUF file path is empty, too long, or contains control characters.".into());
    }
    if gguf_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("GGUF file path must not contain '..' parent traversal.".into());
    }
    if !raw.to_ascii_lowercase().ends_with(".gguf") {
        return Err("Custom local weight path must point to a .gguf file.".into());
    }
    Ok(())
}

/// Validate an OpenAI-compatible server base URL (`https://`, or loopback-only `http://`,
/// with no userinfo or credentials).
pub fn validate_server_base_url(raw: &str) -> Result<()> {
    if raw.is_empty() || raw.len() > 1024 || raw.chars().any(char::is_control) {
        return Err("Server base URL is empty, too long, or contains control characters.".into());
    }
    if privacy::sensitive(raw) {
        return Err("Server base URL must not contain credentials or tokens.".into());
    }
    let uri = UriAbsoluteStr::new(raw).map_err(|_| "Malformed server base URL.")?;
    let scheme = uri.scheme_str();
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err("Server base URL must use http:// or https://.".into());
    }
    let authority = uri
        .authority_str()
        .ok_or("Server base URL must specify a host.")?;
    if authority.is_empty() || authority.contains('@') {
        return Err("Server base URL must not contain embedded user credentials.".into());
    }
    if scheme.eq_ignore_ascii_case("http") && !is_loopback_base_url(raw) {
        return Err(
            "Plaintext http:// server URLs are only permitted on loopback (localhost, 127.0.0.1, or [::1]). Use https:// for remote hosts."
                .into(),
        );
    }
    Ok(())
}

/// True when `raw` points to loopback (`localhost`, `127.0.0.1`, or `[::1]`).
pub fn is_loopback_base_url(raw: &str) -> bool {
    let Ok(uri) = UriAbsoluteStr::new(raw) else {
        return false;
    };
    let Some(authority) = uri.authority_str() else {
        return false;
    };
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn validate_remote_model_id(model_id: &str) -> Result<()> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() || trimmed.len() > 160 {
        return Err("Server model_id must be between 1 and 160 characters.".into());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Server model_id must not contain whitespace or control characters.".into());
    }
    if privacy::sensitive(trimmed) {
        return Err("Server model_id must not contain credentials.".into());
    }
    Ok(())
}

fn validate_env_var_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(
            "api_key_env must be an environment variable name (letters, digits, underscores), never a raw key."
                .into(),
        );
    }
    Ok(())
}

fn toml_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn toml_float(value: f32) -> String {
    let formatted = format!("{value}");
    if formatted.contains('.') || formatted.contains('e') || formatted.contains('E') {
        formatted
    } else {
        format!("{formatted}.0")
    }
}
