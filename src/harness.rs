//! One authority for speech, replay and the orb. Model messages never enter hear().
mod answers;
pub(crate) use answers::without_prediction;
mod applications;
mod approval;
mod browser;
mod calculator;
mod capabilities;
mod clarify;
mod computer;
#[cfg(any(windows, test))]
mod windows_agent;
mod controls;
mod conversation;
mod decision;
mod foreground;
mod interruption;
mod lifecycle;
mod model_picker;
mod named_input;
mod personal;
mod plan;
mod processes;
mod projects;
mod providers;
mod tasks;
mod usage;
pub(crate) use personal::declarative as is_statement;
mod reader;
mod reading;
mod recall;
use crate::{
    Result,
    brain::{self, Event, Request},
    commands,
    kokoro::VOICES,
    speaker::{self, NAMES},
    store::{Dialogue, FollowUp, Job, Profile, Role, Status, Store, Terminal, now},
    tools::{self, Bundle, Cancel, Edit, Program, clip, normal, number},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Card {
    Welcome,
    Caption,
    Settings,
    Models,
    Cloud,
    Voice,
    Volume,
    Privacy,
    Terminal,
    Project,
    Task,
    Approval,
    Memory,
    Conversation,
    Microphone,
    Skill,
    Note,
    Desktop,
    Browser,
    Error,
    Credential,
}
impl Card {
    pub fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome to BurnOS",
            Self::Caption => "BurnOS",
            Self::Settings => "Voice settings",
            Self::Models => "Local models",
            Self::Cloud => "Cloud models",
            Self::Voice => "Voice",
            Self::Volume => "Volume",
            Self::Privacy => "Local mode",
            Self::Terminal => "Terminal",
            Self::Project => "Projects",
            Self::Task => "Tasks",
            Self::Approval => "Review action",
            Self::Memory => "Memory",
            Self::Conversation => "Conversation",
            Self::Microphone => "Microphone",
            Self::Skill => "Skills",
            Self::Note => "Notes",
            Self::Desktop => "Computer",
            Self::Browser => "Web reader",
            Self::Error => "Needs attention",
            Self::Credential => "Connect an account",
        }
    }
}
mod views;
pub use views::{FolderPage, ModelRow, TaskPage, TaskRow, View};
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub card: Card,
    pub view: View,
    pub delivery: speaker::Delivery,
    pub text: String,
    pub spoken: String,
}
impl Reply {
    pub fn new(card: Card, text: impl Into<String>) -> Self {
        let text = text.into();
        let spoken = clip(&text, 330);
        Self {
            delivery: Default::default(),
            view: View::Standard,
            card,
            text,
            spoken,
        }
    }
    pub fn silent(card: Card, text: impl Into<String>) -> Self {
        Self {
            delivery: Default::default(),
            view: View::Standard,
            card,
            text: text.into(),
            spoken: String::new(),
        }
    }
    pub fn quiet() -> Self {
        Self::silent(Card::Caption, "")
    }
    pub fn error(e: impl std::fmt::Display) -> Self {
        Self::new(Card::Error, e.to_string())
    }
}
#[derive(Clone, Debug)]
enum Action {
    Clarify(clarify::Question),
    Directory(String),
    Edit(Edit),
    Project(projects::Change),
    Plan(Box<plan::Review>),
    Visit(crate::web::Site),
    ReadPage(reader::Visit),
    UsePage(reader::Interaction),
    PageSnapshot(u64),
    QuickSearch(crate::web::Engine),
    Delegate(String),
    Remember(String),
    VoiceMemory(String),
    Execute(Program, u64, PathBuf, Option<FollowUp>),
    Input(processes::Entry),
    EraseMemory(crate::memory::Erasure),
    EraseSelected(crate::memory::Hit),
    ReviseMemory(crate::memory::Revision),
    Clear,
    ClearTasks,
    OfficeEdit(Arc<crate::office::PreparedEdit>),
    VoiceSetting(String, Option<String>),
    ReadClipboard,
    Continuity(String),
    Skill(String, String, String),
    SavedSkill(crate::memory::skills::Request),
    LearnTask {
        id: u64,
        run: u64,
        lesson: crate::memory::skills::Lesson,
    },
    UseCloud(providers::Choice),
    MemoryBrief(crate::memory::Hit, String),
    CloseApp(crate::platform::applications::Running),
    CloseAppNamed(String),
    FocusApp(String, Option<controls::Inspect>),
    FillField(crate::desktop::Proposal, String),
    Team(Box<decision::Team>),
    Board(crate::board::BoardCommand),
    VoiceTeam(crate::teams::TeamCommand),
    Paperclip(crate::paperclip::PaperclipCommand),
    Gateway(crate::gateways::GatewayCommand),
    Schedule(crate::scheduler::VoiceCommand),
    Updater(crate::updater::VoiceCommand),
    XSearch(crate::adapters::x_search::XVoiceCommand),
    Video(crate::adapters::video::VideoVoiceCommand),
    #[cfg_attr(windows, allow(dead_code))]
    Capture(crate::desktop::Target),
    #[cfg(any(windows, test))]
    WindowsCapture,
    #[cfg(any(windows, test))]
    WindowsReviewed,
    Desktop(crate::desktop::Proposal, Option<controls::Inspect>),
    Calculate(Box<calculator::Calculation>),
    NamedEntry(
        crate::platform::applications::Running,
        crate::desktop::Proposal,
    ),
}
// A single launch can use exactly one of these sources. Hosted
// requests cannot be combined with local skills or private evidence.
enum JobInput {
    Local,
    Hosted(String, u64),
    Goal(Option<(String, u64)>),
    Read(crate::store::LocalRead),
    Skill(crate::memory::skills::Skill),
    Memory(String),
    Results(Vec<(u64, u64)>),
    Terminal(Option<FollowUp>),
}

#[derive(Debug)]
struct Pending {
    action: Action,
    owner: Option<(u64, u64)>,
    expires: Instant,
    issued: Instant,
    words: String,
    pages: reading::Pages,
}
pub struct Harness {
    terminal_workers: processes::Workers,
    memory: recall::Recall,
    early_speech: bool,
    question: Option<interruption::Question>,
    session: brain::window::Window,
    pub store: Store,
    pub muted: bool,
    pub dictating: bool,
    pub awake: bool,
    pub quit: bool,
    pub input_off: bool,
    pub desktop: crate::desktop::Desktop,
    pub epoch: u64,
    pub speech_epoch: u64,
    pub workspace: PathBuf,
    projects: projects::Picker,
    applications: applications::Menu,
    observation: Option<controls::Observation>,
    desktop_task: Option<computer::Flight>,
    calculation: Option<calculator::Calculation>,
    reader: reader::Reader,
    readback: Option<reading::Pages>,
    replaying: bool,
    pub last_dictation: String,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    model: brain::Dispatcher,
    // Audio turns already carry a prediction from the speech worker.
    // A text replay loads these same weights only on its first turn.
    replay_models: PathBuf,
    replay_name: commands::NameWindow,
    name_until: Option<Instant>,
    pub(crate) voice_health: crate::voice::health::Health,
    next_word: Option<answers::NextWord>,
    // Talk goals heard in this process, including a turn whose reply was
    // superseded before it could enter history. Topic recall reads these
    // when the finished conversation has not kept the user's statement.
    heard_statements: Vec<(u64, String)>,
    replay_router: std::cell::OnceCell<Option<crate::intent::Router>>,
    picker: model_picker::Picker,
    providers: providers::Providers,
    running: BTreeMap<u64, Cancel>,
    monitors: BTreeMap<u64, tools::Monitor>,
    waiting: foreground::Waiting,
    task_board: Option<tasks::Board>,
    pending: Option<Pending>,
    last_challenge: String,
    undo: Option<Edit>,
    last_request: Option<String>,
    continuing_request: bool,
    pub awaiting_setup: bool,
    pub preview_voice: Option<usize>,
    devices: Vec<capta::Device>,
    // Session-only clipboard history. Nothing here reads the system pasteboard.
    clipboard_history: crate::clipboard_history::History,
    clipboard_started: Instant,
    // One local OCR service. No production recognizer is installed yet.
    ocr: Option<crate::ocr::Ocr>,
    continuity: Option<crate::continuity::assistant::VoiceJobs<crate::continuity::backend::DurableContinuityBackend>>,
    continuity_context: Option<crate::continuity::assistant::VoiceContext>,
    pending_office_edit: Option<crate::office::PreparedEdit>,
    // Verification state for jobs already on the ledger. Not a second job list.
    job_workflows: BTreeMap<u64, crate::orchestration::WorkflowEngine>,
    // One tool and skill registry, reused by every spoken catalog request.
    tool_registry: crate::registry::Registry,
    board_room: Option<crate::board::BoardRoom>,
    team_manager: Option<crate::teams::TeamManager>,
    paperclip: Option<crate::paperclip::Coordinator>,
    gateway_hub: Option<crate::gateways::GatewayHub>,
    scheduler: Option<crate::scheduler::Scheduler>,
    updater: Option<crate::updater::Updater>,
    local_models: Option<crate::updater::LocalModelRegistry>,
    last_local_model_change_at: Option<Instant>,
    adapter_http: Option<Arc<dyn crate::adapters::core::HttpTransport>>,
    pending_due_runs: std::collections::VecDeque<crate::scheduler::DueRun>,
    last_video_analysis: Option<crate::adapters::video::VideoAnalysis>,
    last_spoken_answer: Option<String>,
    preferred_user_name: Option<String>,
    step_queue: decision::ai_dispatch::StepQueue,
    compound_prefix: Vec<String>,
    in_compound_step: bool,
    escalation_tracker: decision::ai_dispatch::EscalationTracker,
    talk_conv_scores: BTreeMap<u64, f32>,
    #[cfg(any(windows, test))]
    windows_agent: Option<crate::platform::win_agent::Adapter>,
    #[cfg(any(windows, test))]
    windows_review: Option<crate::platform::win_agent::Review>,
    #[cfg(any(windows, test))]
    windows_snapshot: Option<u64>,
    #[cfg(any(windows, test))]
    windows_list: Option<(u64, usize)>,
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.providers.cancel_prompt();
        for flag in self.running.values() {
            flag.store(true, Ordering::Release);
        }
    }
}


#[derive(Clone, Copy)]
enum OfficeKind<'a> {
    Read,
    Slide(usize),
    Cell(&'a str),
    Find(&'a str),
}

struct OfficeRequest<'a> {
    kind: OfficeKind<'a>,
    file: &'a str,
}

fn office_extension(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".md", ".markdown", ".docx", ".xlsx", ".pptx", ".pdf"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn registry_scope() -> crate::registry::ScopeContext {
    crate::registry::ScopeContext::read_only_workspace("local", "workspace")
}

fn registered_app_tools() -> crate::registry::Registry {
    let mut registry = crate::registry::Registry::new();
    for (id, description) in APP_TOOLS {
        if let Ok(entry) = crate::registry::EntryId::new(*id) {
            let descriptor = crate::registry::Descriptor::tool(
                entry,
                crate::registry::Version::new(1, 0, 0),
                *description,
                crate::registry::ScopeRequirement::workspace_read(),
            );
            let _ = registry.register(descriptor);
        }
    }
    registry
}

fn registry_layer(
    registry: &crate::registry::Registry,
) -> (
    crate::registry::BoundedRouter,
    crate::registry::ScopeContext,
) {
    let router = crate::registry::BoundedRouter::new(registry.clone());
    (router, registry_scope())
}

/// Tool names the agent prompt already offers. Descriptions are those example calls.
const APP_TOOLS: &[(&str, &str)] = &[
    ("list", r#"{"tool":"list","path":""}"#),
    ("read", r#"{"tool":"read","path":"notes.md"}"#),
    ("find", r#"{"tool":"find","text":"query"}"#),
    (
        "read_observation",
        r#"{"tool":"read_observation","number":1,"offset":1000}"#,
    ),
    ("terminal", r#"{"tool":"terminal","command":"cargo test --locked"}"#),
    ("write", r#"{"tool":"write","path":"notes.md","content":"the note"}"#),
    (
        "patch",
        r#"{"tool":"patch","path":"src/main.rs","old":"exact match","new":"replacement"}"#,
    ),
    ("desktop", r#"{"tool":"desktop","action":"click save"}"#),
    (
        "computer_use",
        r#"{"tool":"computer_use","action":"focus_app","app":"Calculator","capture_after":true}"#,
    ),
    ("browser_snapshot", "browser_snapshot"),
    ("browser_click", "browser_click"),
    (
        "browser_navigate",
        r#"{"tool":"browser_navigate","url":"https://example.org/"}"#,
    ),
    (
        "web_search",
        r#"{"tool":"web_search","query":"rust audio crates","engine":"google"}"#,
    ),
    (
        "web_extract",
        r#"{"tool":"web_extract","url":"https://example.org/","include_links":true}"#,
    ),
    ("open_app", r#"{"tool":"open_app","app":"Calculator"}"#),
    ("close_app", r#"{"tool":"close_app","app":"Calculator"}"#),
    ("x_search", r#"{"tool":"x_search","query":"rust lang"}"#),
    ("video", r#"{"tool":"video","action":"analyze","target":"demo.mp4"}"#),
    ("gateway", r#"{"tool":"gateway","action":"status"}"#),
    ("schedule", r#"{"tool":"schedule","action":"list"}"#),
    ("board", r#"{"tool":"board","action":"status"}"#),
    ("team", r#"{"tool":"team","action":"status"}"#),
    ("paperclip", r#"{"tool":"paperclip","action":"status"}"#),
    ("updater", r#"{"tool":"updater","action":"status"}"#),
    ("office_read", r#"{"tool":"office_read","path":"report.docx"}"#),
    ("office_search", r#"{"tool":"office_search","query":"budget"}"#),
    (
        "office_edit",
        r#"{"tool":"office_edit","path":"report.docx","old":"Q3","new":"Q4"}"#,
    ),
    ("pdf_sources", r#"{"tool":"pdf_sources","path":"handbook.pdf"}"#),
    ("ocr", r#"{"tool":"ocr","path":"diagram.png"}"#),
    ("tool_catalog", r#"{"tool":"tool_catalog","action":"tools"}"#),
    ("settings", r#"{"tool":"settings","action":"volume_down"}"#),
    ("tasks", r#"{"tool":"tasks","action":"clear"}"#),
    ("clipboard", r#"{"tool":"clipboard"}"#),
    ("continuity", r#"{"tool":"continuity","command":"show jobs"}"#),
    ("delegate", r#"{"tool":"delegate","goal":"count files"}"#),
    ("remember", r#"{"tool":"remember","text":"a preference"}"#),
    ("mkdir", r#"{"tool":"mkdir","name":"Drafts"}"#),
    (
        "todo",
        r#"{"tool":"todo","action":"create","title":"Read release notes","priority":"high"}"#,
    ),
    (
        "clarify",
        r#"{"tool":"clarify","question":"What would you like me to focus on?"}"#,
    ),
];

fn register_saved_skills(registry: &mut crate::registry::Registry, root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let path = entry.path().join("SKILL.md");
        let Ok(markdown) = std::fs::read_to_string(&path) else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().replace(' ', "-");
        let relative = format!("skills/{name}");
        if let Ok(descriptor) = crate::registry::Descriptor::from_skill_markdown(
            &markdown,
            None::<&[(&str, &[u8])]>,
            crate::registry::OriginSource::LocalWorkspace {
                relative_path: relative,
            },
            crate::registry::ScopeRequirement::read_only(crate::registry::ScopeLevel::Workspace)
                .with_capability(crate::registry::Capability::SkillRead),
        ) {
            let _ = registry.register(descriptor);
        }
    }
}

fn registry_catalog(registry: &crate::registry::Registry, query: crate::registry::ListQuery) -> String {
    let (router, scope) = registry_layer(registry);
    let layer = crate::registry::VoiceAccessLayer::new(&router);
    let mut names = Vec::new();
    let mut page = 1;
    loop {
        let spoken = layer.catalog_page(
            &scope,
            &query,
            page,
            crate::registry::voice::MAX_CATALOG_PAGE_SIZE,
        );
        if spoken.items.is_empty() {
            if names.is_empty() {
                return spoken.spoken_summary;
            }
            break;
        }
        names.extend(spoken.items.iter().map(|item| item.spoken_name.clone()));
        if !spoken.has_more || page > 16 {
            break;
        }
        page += 1;
    }
    names.join(", ")
}

fn registry_describe(registry: &crate::registry::Registry, target: &str) -> String {
    if target.is_empty() {
        return "Name the tool or skill to describe.".into();
    }
    let (router, scope) = registry_layer(registry);
    let layer = crate::registry::VoiceAccessLayer::new(&router);
    match layer.describe(target, &scope) {
        Some(card) => {
            let summary = card.spoken_summary.trim();
            if summary.is_empty() {
                card.spoken_name
            } else {
                format!("{}. {}", card.spoken_name, summary)
            }
        }
        None => format!("I couldn't find {target} in the tool catalog."),
    }
}

fn registry_discover(registry: &crate::registry::Registry, utterance: &str) -> String {
    if utterance.is_empty() {
        return "Name the tool to find.".into();
    }
    let (router, scope) = registry_layer(registry);
    let layer = crate::registry::VoiceAccessLayer::new(&router);
    match layer.discover_utterance(utterance, &scope) {
        crate::registry::DiscoveryOutcome::ClearMatch { candidate, .. } => {
            candidate.descriptor.voice.spoken_name.clone()
        }
        crate::registry::DiscoveryOutcome::Ambiguous { prompt, .. } => prompt.spoken_prompt,
        crate::registry::DiscoveryOutcome::Negated { spoken_message, .. }
        | crate::registry::DiscoveryOutcome::NoMatch { spoken_message, .. } => spoken_message,
    }
}

pub(crate) fn tool_catalog_query(action: &str, query: Option<&str>) -> String {
    let registry = registered_app_tools();
    match action.trim().to_ascii_lowercase().as_str() {
        "all" => registry_catalog(&registry, crate::registry::ListQuery::all()),
        "skills" => registry_catalog(&registry, crate::registry::ListQuery::skills()),
        "describe" => registry_describe(&registry, query.unwrap_or_default().trim()),
        "search" | "find" | "discover" => {
            registry_discover(&registry, query.unwrap_or_default().trim())
        }
        _ => registry_catalog(&registry, crate::registry::ListQuery::tools()),
    }
}

fn find_case_insensitive_span<'a>(haystack: &'a str, needle: &str) -> Option<&'a str> {
    if haystack.contains(needle) {
        let start = haystack.find(needle)?;
        return Some(&haystack[start..start + needle.len()]);
    }
    let needle_lower = needle.to_lowercase();
    if needle_lower.is_empty() {
        return None;
    }
    let mut folded = String::with_capacity(haystack.len());
    let mut map: Vec<(usize, usize)> = Vec::new();
    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lower_ch in ch.to_lowercase() {
            for _ in 0..lower_ch.len_utf8() {
                map.push((orig_start, orig_end));
            }
            folded.push(lower_ch);
        }
    }
    let start = folded.find(&needle_lower)?;
    let end = start + needle_lower.len();
    if end == 0 || end > map.len() {
        return None;
    }
    let orig_start = map[start].0;
    let orig_end = map[end - 1].1;
    haystack.get(orig_start..orig_end)
}

fn office_agent_request(asked: &str) -> Option<OfficeRequest<'_>> {
    for prefix in ["read document ", "show document ", "inspect document "] {
        if let Some(file) = asked.strip_prefix(prefix) {
            let file = file.trim();
            if office_extension(file) {
                return Some(OfficeRequest {
                    kind: OfficeKind::Read,
                    file,
                });
            }
        }
    }
    if let Some(file) = asked.strip_prefix("read file ") {
        let file = file.trim();
        let lower = file.to_ascii_lowercase();
        if [".docx", ".xlsx", ".pptx", ".pdf"]
            .iter()
            .any(|ext| lower.ends_with(ext))
        {
            return Some(OfficeRequest {
                kind: OfficeKind::Read,
                file,
            });
        }
    }
    for prefix in ["search document ", "search office document "] {
        if let Some(rest) = asked.strip_prefix(prefix)
            && let Some((file, query)) = rest.split_once(" for ")
        {
            let file = file.trim();
            let query = query.trim();
            if office_extension(file) && !query.is_empty() {
                return Some(OfficeRequest {
                    kind: OfficeKind::Find(query),
                    file,
                });
            }
        }
    }
    None
}

fn office_capabilities_text() -> String {
    let registry = crate::office::OfficeRegistry::with_builtins();
    let names = registry
        .all_capabilities()
        .into_iter()
        .map(|caps| {
            let name = caps.format.display_name();
            if caps.read_only {
                format!("{name} (read only)")
            } else {
                name.to_string()
            }
        })
        .collect::<Vec<_>>();
    if names.is_empty() {
        "No office formats are available.".into()
    } else {
        format!("Office formats: {}.", names.join(", "))
    }
}

fn split_office_preposition(rest: &str) -> Option<(&str, &str)> {
    rest.rsplit_once(" in ")
        .or_else(|| rest.rsplit_once(" of "))
        .or_else(|| rest.rsplit_once(" from "))
}

fn rfind_ascii_ci(haystack: &str, needle_lower: &str) -> Option<(usize, usize)> {
    let needle_len = needle_lower.len();
    if needle_len == 0 || haystack.len() < needle_len {
        return None;
    }
    let bytes = haystack.as_bytes();
    let needle = needle_lower.as_bytes();
    for start in (0..=bytes.len() - needle_len).rev() {
        if haystack.is_char_boundary(start)
            && haystack.is_char_boundary(start + needle_len)
            && bytes[start..start + needle_len]
                .iter()
                .zip(needle.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some((start, start + needle_len));
        }
    }
    None
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<(usize, usize)> {
    let needle_len = needle_lower.len();
    if needle_len == 0 || haystack.len() < needle_len {
        return None;
    }
    let bytes = haystack.as_bytes();
    let needle = needle_lower.as_bytes();
    for start in 0..=bytes.len() - needle_len {
        if haystack.is_char_boundary(start)
            && haystack.is_char_boundary(start + needle_len)
            && bytes[start..start + needle_len]
                .iter()
                .zip(needle.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some((start, start + needle_len));
        }
    }
    None
}

fn strip_wake_from_raw<'a>(raw: &'a str, control: &'a str) -> &'a str {
    let trimmed = raw.trim();
    if control.is_empty() {
        return "";
    }
    let mut prev_sep = true;
    for (i, ch) in trimmed.char_indices() {
        let is_sep = ch.is_whitespace() || matches!(ch, ',' | ':' | ';' | '—' | '–');
        if prev_sep && !is_sep && normal(&trimmed[i..]) == control {
            return trimmed[i..].trim();
        }
        prev_sep = is_sep;
    }
    control
}

fn strip_raw_trailing_polite(raw: &str) -> &str {
    let mut s = raw.trim();
    for _ in 0..4 {
        let before = s;
        s = s.trim_end_matches(['.', '!', '?', ',', ';']).trim();
        let lower = s.to_ascii_lowercase();
        for tail in [" please", " thank you", " thanks", " right now", " for me"] {
            if lower.ends_with(tail) {
                s = s[..s.len() - tail.len()].trim();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    s
}

fn raw_trailing_file(raw: &str, normalized_file: &str) -> String {
    let trimmed_raw = strip_raw_trailing_polite(raw);
    let tail = recall::spoken_tail(trimmed_raw, normalized_file);
    let cleaned = tail
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';'])
        .trim();
    if !cleaned.is_empty() && normal(cleaned) == normal(normalized_file) {
        cleaned.to_owned()
    } else if let Some(span) = find_case_insensitive_span(trimmed_raw, normalized_file) {
        span.to_owned()
    } else {
        normalized_file.to_owned()
    }
}

fn is_loopback_or_private_search_query(query: &str) -> bool {
    let lower = query.trim().to_ascii_lowercase();
    for token in lower.split_whitespace() {
        let stripped = token
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | '.'));
        let host_part = stripped
            .strip_prefix("http://")
            .or_else(|| stripped.strip_prefix("https://"))
            .or_else(|| {
                (stripped.contains(':') || stripped.contains('/'))
                    .then_some(stripped)
            })
            .unwrap_or("");
        if host_part.is_empty() {
            continue;
        }
        let authority = host_part.split(['/', '?', '#']).next().unwrap_or("");
        let host = if let Some(bracketed) = authority.strip_prefix('[') {
            bracketed.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        if matches!(host, "localhost" | "::1" | "0.0.0.0")
            || host.ends_with(".localhost")
            || host.starts_with("127.")
            || host.starts_with("10.")
            || host.starts_with("192.168.")
            || host.starts_with("169.254.")
            || host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
                std::net::IpAddr::V4(v4) => {
                    v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
                }
                std::net::IpAddr::V6(v6) => {
                    v6.is_loopback() || v6.is_unspecified() || (v6.segments()[0] & 0xfe00) == 0xfc00
                }
            })
        {
            return true;
        }
    }
    false
}

fn sanitize_pdf_source_id(file: &str) -> String {
    let out: String = file
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "document.pdf".into()
    } else {
        out
    }
}

fn office_request(asked: &str) -> Option<OfficeRequest<'_>> {
    for prefix in ["read the document ", "read the report "] {
        if let Some(file) = asked.strip_prefix(prefix) {
            let file = file.trim();
            if office_extension(file) {
                return Some(OfficeRequest {
                    kind: OfficeKind::Read,
                    file,
                });
            }
        }
    }
    if let Some(rest) = [
        "whats on slide ",
        "what is on slide ",
        "what's on slide ",
        "read slide ",
        "show slide ",
    ]
    .iter()
    .find_map(|p| asked.strip_prefix(p))
        && let Some((num_str, file)) = split_office_preposition(rest)
    {
        let slide_num = usize::try_from(number(num_str.trim())?).ok()?;
        let file = file.trim();
        if slide_num >= 1 && office_extension(file) {
            return Some(OfficeRequest {
                kind: OfficeKind::Slide(slide_num),
                file,
            });
        }
    }
    if let Some(rest) = [
        "whats in cell ",
        "what is in cell ",
        "what's in cell ",
        "read cell ",
        "show cell ",
        "check cell ",
    ]
    .iter()
    .find_map(|p| asked.strip_prefix(p))
        && let Some((cell, file)) = split_office_preposition(rest)
    {
        let cell = cell.trim();
        let file = file.trim();
        if !cell.is_empty() && office_extension(file) {
            return Some(OfficeRequest {
                kind: OfficeKind::Cell(cell),
                file,
            });
        }
    }
    if let Some(rest) = asked.strip_prefix("find ")
        && let Some((query, file)) = rest.split_once(" in the document ")
    {
        let file = file.trim();
        if office_extension(file) && !query.trim().is_empty() {
            return Some(OfficeRequest {
                kind: OfficeKind::Find(query.trim()),
                file,
            });
        }
    }
    None
}

fn clip_spoken(text: &str) -> String {
    let text = text.trim();
    if text.chars().count() <= 600 {
        text.to_string()
    } else {
        text.chars().take(600).collect::<String>() + "…"
    }
}

fn office_read_text(document: &crate::office::Document) -> String {
    if let crate::office::DocumentContent::Pages { pages } = &document.content
        && !pages.is_empty()
        && pages.iter().all(|page| !page.has_extractable_text)
    {
        return "This PDF may need OCR. Reading scanned pages isn't available yet.".into();
    }
    let text = document
        .text_units()
        .into_iter()
        .map(|unit| unit.text)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        "There's no readable text in that document.".into()
    } else {
        clip_spoken(&text)
    }
}

fn office_slide_text(document: &crate::office::Document, number: usize) -> String {
    let crate::office::DocumentContent::Presentation { slides } = &document.content else {
        return "That document isn't a slide deck.".into();
    };
    let Some(slide) = slides.iter().find(|slide| slide.number() == number) else {
        return format!("There is no slide {number}.");
    };
    let mut parts = Vec::new();
    if let Some(title) = &slide.title
        && !title.trim().is_empty()
    {
        parts.push(title.clone());
    }
    for shape in &slide.shapes {
        for paragraph in &shape.paragraphs {
            if !paragraph.trim().is_empty() {
                parts.push(paragraph.clone());
            }
        }
    }
    if parts.is_empty() {
        format!("Slide {number} has no text.")
    } else {
        format!("Slide {number}. {}", clip_spoken(&parts.join(". ")))
    }
}

fn office_cell_text(document: &crate::office::Document, cell: &str) -> String {
    let crate::office::DocumentContent::Workbook { sheets, .. } = &document.content else {
        return "That document isn't a spreadsheet.".into();
    };
    let Some(sheet) = sheets.first() else {
        return "That spreadsheet has no sheets.".into();
    };
    match sheet.cell_a1(&cell.to_ascii_uppercase()) {
        Ok(Some(found)) => {
            let text = found.value.display_text();
            if text.trim().is_empty() {
                format!("Cell {} is empty.", cell.to_ascii_uppercase())
            } else {
                format!("Cell {}. {}", cell.to_ascii_uppercase(), clip_spoken(&text))
            }
        }
        Ok(None) => format!("Cell {} is empty.", cell.to_ascii_uppercase()),
        Err(_) => "That cell reference isn't valid.".into(),
    }
}


fn office_edit_error(error: &crate::office::OfficeError) -> String {
    let code = error
        .limitation
        .as_ref()
        .map(|limitation| limitation.code.as_str())
        .unwrap_or("");
    let message = error.message.to_ascii_lowercase();
    if code.contains("macro") || message.contains("macro") {
        return "That document has macros, so it can be read but not edited.".into();
    }
    if code.contains("tracked") || message.contains("tracked change") {
        return "That part has tracked changes, so the text can be read but not edited directly.".into();
    }
    office_error(error)
}

fn office_error(error: &crate::office::OfficeError) -> String {
    let message = error.message.to_ascii_lowercase();
    if message.contains("password") || message.contains("encrypted") {
        return "That document is protected and can't be read.".into();
    }
    match error.code {
        crate::office::ErrorCode::FileNotFound => "The document couldn't be opened.".into(),
        crate::office::ErrorCode::OutsideWorkspace => "The document couldn't be opened.".into(),
        crate::office::ErrorCode::UnsupportedFormat => {
            "That kind of document can't be read.".into()
        }
        _ => "The document couldn't be read.".into(),
    }
}

struct NoLocalRecognizer;

impl crate::ocr::Engine for NoLocalRecognizer {
    fn recognize(
        &mut self,
        _image: &crate::ocr::GrayImage,
        _language: &crate::ocr::Language,
        _control: &crate::ocr::Control,
    ) -> std::result::Result<Vec<crate::ocr::Region>, crate::ocr::Error> {
        Err(crate::ocr::Error::EngineFailed)
    }
}

fn ocr_error(error: crate::ocr::Error) -> &'static str {
    match error {
        crate::ocr::Error::UnsupportedFormat => {
            "That kind of image can't be read. I can read PNG and BMP."
        }
        crate::ocr::Error::Busy => {
            "I'm busy reading another image. Ask again in a moment."
        }
        crate::ocr::Error::Denied => "That item is private.",
        crate::ocr::Error::EngineFailed => "Reading text from images isn't available yet.",
        _ => "The image couldn't be opened.",
    }
}

impl Harness {
    pub fn open(
        dir: &Path,
        model: PathBuf,
        workspace: Option<&Path>,
        desktop: crate::desktop::Desktop,
    ) -> Result<Self> {
        let mut store = Store::open(dir)?;
        let projects = projects::Picker::initialize(&mut store, workspace)?;
        let root = projects.root();
        let (tx, rx) = mpsc::channel();
        let replay_models = model.parent().unwrap_or(Path::new("")).to_path_buf();
        let live_adapter_http: Option<Arc<dyn crate::adapters::core::HttpTransport>> =
            (!cfg!(test) && model.is_file())
                .then(|| Arc::new(capabilities::NativeCoreHttpBridge::new()) as Arc<_>);
        let library = crate::models::Library::new(model, &store.dir);
        let mut harness = Self {
            terminal_workers: Default::default(),
            memory: recall::Recall::default(),
            early_speech: false,
            question: None,
            session: brain::window::Window::default(),
            awake: store.data.wake.is_none(),
            input_off: store.data.input_off,
            muted: store.data.input_off || store.data.muted,
            store,
            replay_models,
            replay_name: Default::default(),
            name_until: None,
            voice_health: Default::default(),
            next_word: None,
            heard_statements: Vec::new(),
            replay_router: Default::default(),
            model: brain::start(library.clone()),
            picker: model_picker::Picker::new(library),
            providers: Default::default(),
            tx,
            rx,
            running: BTreeMap::new(),
            monitors: BTreeMap::new(),
            waiting: foreground::Waiting::default(),
            task_board: None,
            workspace: root,
            projects,
            applications: Default::default(),
            observation: None,
            desktop_task: None,
            calculation: None,
            reader: Default::default(),
            pending: None,
            last_challenge: String::new(),
            undo: None,
            last_request: None,
            continuing_request: false,
            dictating: false,
            quit: false,
            epoch: 0,
            speech_epoch: 0,
            desktop,
            readback: None,
            replaying: false,
            last_dictation: String::new(),
            awaiting_setup: false,
            preview_voice: None,
            devices: Vec::new(),
            clipboard_history: crate::clipboard_history::History::new(
                crate::clipboard_history::Limits::default(),
            )
            .unwrap_or_default(),
            clipboard_started: Instant::now(),
            ocr: None,
            continuity: None,
            continuity_context: None,
            pending_office_edit: None,
            job_workflows: BTreeMap::new(),
            tool_registry: registered_app_tools(),
            board_room: None,
            team_manager: None,
            paperclip: None,
            gateway_hub: None,
            scheduler: None,
            updater: None,
            local_models: None,
            last_local_model_change_at: None,
            adapter_http: live_adapter_http,
            pending_due_runs: std::collections::VecDeque::new(),
            last_video_analysis: None,
            last_spoken_answer: None,
            preferred_user_name: None,
            step_queue: Default::default(),
            compound_prefix: Vec::new(),
            in_compound_step: false,
            escalation_tracker: Default::default(),
            talk_conv_scores: BTreeMap::new(),
            #[cfg(any(windows, test))]
            windows_agent: None,
            #[cfg(any(windows, test))]
            windows_review: None,
            #[cfg(any(windows, test))]
            windows_snapshot: None,
            #[cfg(any(windows, test))]
            windows_list: None,
        };
        harness.maybe_open_persisted_capabilities();
        Ok(harness)
    }
    /// Desktop and audio diagnostics can consume a two-part spoken reply.
    /// Text-only clients receive one final answer by default.
    pub fn enable_early_speech(&mut self) {
        self.early_speech = true;
    }
    pub fn warm_builtin_chat(&self) -> Result<Receiver<Result<()>>> {
        if self.muted
            || self.input_off
            || self.busy()
            || self.providers.chat.is_some()
            || self.profile().chat_model != crate::models::Selection::BuiltIn
        {
            return Err("Automatic voice warmup skipped".into());
        }
        self.model.prime()
    }
    pub fn profile(&self) -> &Profile {
        &self.store.data
    }
    fn has_active_work(&self) -> bool {
        self.question.is_some()
            || !self.running.is_empty()
            || self.memory.busy()
            || self.applications.busy()
            || self.calculation.is_some()
            || self.observation.is_some()
            || self.reader.busy()
            || self.projects.busy()
            || self.picker.busy()
            || self.providers.busy()
    }
    pub fn busy(&self) -> bool {
        if self.store.requires_reopen() {
            return false;
        }
        self.has_active_work()
            || (!self.step_queue.is_empty()
                && !self.has_pending()
                && !self.muted
                && !self.dictating
                && self.awake
                && !self.input_off)
    }
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
    fn data(&mut self) -> &mut Profile {
        &mut self.store.data
    }
    fn bump_speech(&mut self) {
        self.replay_name.clear();
        self.name_until = None;
        self.next_word = None;
        self.question.take();
        self.speech_epoch += 1;
    }
    fn stop_chat(&mut self) -> Result<()> {
        self.question.take();
        let ids: Vec<_> = self
            .profile()
            .jobs
            .iter()
            .filter(|j| j.role == Role::Talk && j.status == Status::Running)
            .map(|j| j.id)
            .collect();
        for id in ids {
            self.cancel(id, false)?;
        }
        Ok(())
    }
    pub fn hard_stop(&mut self) -> Reply {
        self.task_board = None;
        self.providers.cancel_prompt();
        self.picker.cancel();
        self.interrupt_computer();
        self.clear_desktop_readback();
        self.applications.clear();
        self.close_reader();
        self.projects.close();
        self.session.clear();
        self.memory.interrupt();
        self.preview_voice = None;
        self.epoch += 1;
        self.bump_speech();
        self.dictating = false;
        self.last_dictation.clear();
        self.stop_all_jobs();
        self.on_user_speech_interrupt_capabilities(true);
        self.step_queue.clear();
        self.compound_prefix.clear();
        self.escalation_tracker.clear();
        self.talk_conv_scores.clear();
        self.desktop.clear();
        #[cfg(any(windows, test))]
        self.clear_windows_agent();
        if let Err(e) = self.store.save() {
            return Reply::error(e);
        }
        Reply::silent(Card::Caption, "Stopped")
    }
    pub(crate) fn close_input(&mut self, persist: bool) -> Result<()> {
        self.providers.cancel_prompt();
        self.picker.cancel();
        self.interrupt_computer();
        self.clear_desktop_readback();
        self.applications.clear();
        self.close_reader();
        self.projects.close();
        self.session.clear();
        self.task_board = None;
        self.input_off = true;
        self.muted = true;
        self.dictating = false;
        self.step_queue.clear();
        self.compound_prefix.clear();
        self.desktop.clear();
        #[cfg(any(windows, test))]
        self.clear_windows_agent();
        let review = self.dismiss_review();
        self.bump_speech();
        let stopped = self.stop_chat();
        if persist {
            self.data().input_off = true;
            self.store.save()?;
        }
        stopped.and(review)
    }

    pub(crate) fn restore_input(&mut self, system_device: bool) -> Result<()> {
        let was_off = self.profile().input_off;
        let old_device = self.profile().device.clone();
        if was_off || system_device {
            self.data().input_off = false;
            if system_device {
                self.data().device = None;
            }
            if let Err(err) = self.store.save() {
                self.data().input_off = was_off;
                self.data().device = old_device;
                return Err(err);
            }
        }
        self.input_off = false;
        self.muted = self.profile().muted;
        Ok(())
    }

    pub fn toggle(&mut self) -> Reply {
        self.task_board = None;
        self.preview_voice = None;
        self.providers.cancel_prompt();
        self.picker.cancel();
        self.interrupt_computer();
        self.clear_desktop_readback();
        self.applications.clear();
        self.close_reader();
        self.projects.close();
        self.step_queue.clear();
        self.compound_prefix.clear();
        #[cfg(any(windows, test))]
        self.clear_windows_agent();
        self.bump_speech();
        let review = self.dismiss_review();
        self.muted = !self.muted;
        self.data().muted = self.muted;
        if self.muted {
            self.session.clear();
            self.memory.interrupt();
            if let Err(e) = self.stop_chat() {
                return Reply::error(e);
            }
        }
        if let Err(e) = self.store.save() {
            return Reply::error(e);
        }
        if let Err(err) = review {
            return Reply::error(err);
        }
        if self.muted {
            Reply::silent(Card::Caption, "Muted")
        } else {
            Reply::new(Card::Caption, "Listening.")
        }
    }

    pub(crate) fn dismiss_ui(&mut self) {
        self.task_board = None;
        self.preview_voice = None;
        self.applications.clear();
        self.desktop.hide_grid();
        self.desktop.dismiss_controls();
        #[cfg(any(windows, test))]
        self.clear_windows_agent();
    }

    // A saved attempt may predate today's validation. Keep its history,
    // but never invite or start a replay of an unsupported voice goal.
    fn needs_clear_goal(job: &Job) -> bool {
        job.role == Role::Agent
            && job.goal_driven
            && (crate::speech::script_mismatch(&job.goal)
                || commands::unspecified_goal(&normal(&job.goal)))
    }

    fn job_state(job: &Job) -> &str {
        match job.status {
            Status::Running | Status::Review | Status::Waiting | Status::Applying => &job.progress,
            Status::Paused if Self::needs_clear_goal(job) => "Needs a clear goal",
            Status::Paused => "Paused",
            Status::Cancelled => "Stopped",
            Status::Finished => "Finished",
            Status::Failed => "Failed",
            Status::Unconfirmed => "Outcome unconfirmed",
        }
    }
    fn describe_job(job: &Job) -> String {
        let state = Self::job_state(job);
        format!("Task {}. {state}. {}", job.id, clip(&job.goal, 95))
    }
    fn select(&self, id: Option<u64>, active: bool) -> Result<&Job> {
        if let Some(id) = id {
            return self
                .profile()
                .jobs
                .iter()
                .find(|j| j.id == id)
                .ok_or_else(|| "I don't have that task".into());
        }
        let mut jobs = self
            .profile()
            .jobs
            .iter()
            .rev()
            .filter(|j| j.role != Role::Talk && (!active || j.status == Status::Running));
        let first = jobs.next().ok_or(if active {
            "Nothing is running."
        } else {
            "There are no tasks yet."
        })?;
        if active && jobs.next().is_some() {
            return Err("Which task? Say list tasks, then use its number.".into());
        }
        Ok(first)
    }
    fn new_job(
        &mut self,
        goal: &str,
        role: Role,
        program: Option<Program>,
        context: String,
    ) -> Result<Reply> {
        self.create_job(goal, role, program, context, JobInput::Local)
    }

    fn voice_job(&mut self, goal: &str, role: Role) -> Result<Reply> {
        let direct = role == Role::Agent
            && (providers::local_read(&normal(goal))
                || reader::direct_agent(goal).is_some()
                || computer::direct_agent(goal).is_some()
                || plan::direct_agent(goal).is_some());
        let provider = self
            .providers
            .route(&role)
            .filter(|_| !direct)
            .map(|route| JobInput::Hosted(route.label(), route.grant));
        self.create_job(
            goal,
            role,
            None,
            String::new(),
            provider.unwrap_or(JobInput::Local),
        )
    }

    fn create_job(
        &mut self,
        goal: &str,
        role: Role,
        program: Option<Program>,
        context: String,
        input: JobInput,
    ) -> Result<Reply> {
        if goal.len() > 4096 || goal.trim().is_empty() {
            return Err("Give me a shorter, nonempty task".into());
        }

        if role != Role::Talk {
            self.projects.check()?;
        }
        let p = self.data();
        p.make_room()?;
        let id = p.next_id;
        p.next_id = id.checked_add(1).ok_or("Task numbers exhausted.")?;
        let terminal = if role == Role::Terminal {
            p.current
        } else {
            None
        };
        let cwd = terminal
            .and_then(|id| p.terminals.get(&id))
            .map(|t| t.cwd.clone())
            .unwrap_or_default();
        let mut job = Job::new(id, role, goal);
        job.terminal = terminal;
        job.cwd = program
            .as_ref()
            .and_then(|p| p.directory.clone())
            .unwrap_or(cwd);
        match input {
            JobInput::Local => {}
            JobInput::Read(plan) => {
                job.cwd = self.cwd();
                job.local_read = Some(plan);
            }
            JobInput::Goal(route) => {
                job.cwd = self.cwd();
                job.goal_driven = true;
                if let Some((label, grant)) = route {
                    job.provider = Some(label);
                    job.grant = Some(grant);
                }
            }
            JobInput::Terminal(follow) => job.follow_up = follow,
            JobInput::Skill(skill) => job.skill = Some(skill),
            JobInput::Memory(source) => job.memory_source = Some(source),
            JobInput::Results(sources) => job.result_inputs = sources,
            JobInput::Hosted(label, grant) => {
                job.provider = Some(label);
                job.grant = Some(grant);
            }
        }
        if job.role == Role::Talk {
            let conversation = self.profile().conversation;
            self.heard_statements.push((conversation, job.goal.clone()));
            if self.heard_statements.len() > 16 {
                self.heard_statements.remove(0);
            }
        }
        self.start(job, program, context)
    }
    fn start(&mut self, mut job: Job, program: Option<Program>, context: String) -> Result<Reply> {
        if Self::needs_clear_goal(&job) {
            return Err("I need a clear goal. Please say what you want me to do.".into());
        }
        if sensitive(&job.goal) || self.providers.contains_key(&job.goal) {
            return Err("That task may contain a credential. Please ask again without it.".into());
        }
        if job.role != Role::Talk {
            self.projects.check()?;
        }
        let talking = self.talking();
        if job.role == Role::Talk && talking {
            return Err("Another voice reply is still in progress.".into());
        }
        if job.role != Role::Talk && self.running.len() >= 4 + usize::from(talking) {
            return Err("Four jobs are active. Stop one before starting more.".into());
        }
        if job.role == Role::Terminal && program.is_none() {
            return Err("Terminal commands must be reviewed again".into());
        }
        if !job.result_inputs.is_empty()
            && (job.run > 0
                || job.role != Role::Agent
                || job.provider.is_some()
                || job.memory_source.is_some()
                || job.skill.is_some()
                || context.is_empty())
        {
            return Err("Ask about the original task again to use its current result.".into());
        }
        if job.memory_source.is_some()
            && (job.run > 0
                || job.role != Role::Agent
                || !self.profile().memory_on
                || job.provider.is_some()
                || context.is_empty())
        {
            return Err("Choose the memory again for a new task. Say show memories.".into());
        }
        let remote = if let Some(label) = &job.provider {
            Some(
                self.providers
                    .route(&job.role)
                    .filter(|r| r.label() == *label && job.grant == Some(r.grant))
                    .cloned()
                    .ok_or("That cloud approval ended. Please start a new task.")?,
            )
        } else {
            None
        };
        let (context, prepared) = if job.memory_source.is_some() {
            recall::brief::prepare(&job.goal, context)?
        } else {
            (context, None)
        };
        job.run += 1;
        job.skill_rated = false;
        job.status = Status::Running;
        job.progress = "Queued".into();
        job.result.clear();
        job.evidence.clear();
        job.usage = None;
        job.direct = false;
        let id = job.id;
        let p = self.data();
        if let Some(t) = job.terminal.and_then(|n| p.terminals.get_mut(&n)) {
            t.last = "Command started. No final output confirmed yet.".into();
        }
        if let Some(slot) = p.jobs.iter_mut().find(|j| j.id == id) {
            *slot = job.clone()
        } else {
            p.jobs.push(job.clone())
        }
        self.store.save()?;
        self.remember_job_workflow(id);
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.insert(id, cancel.clone());
        let req = Request {
            passage: None,
            early_speech: self.early_speech,
            model: if job.role == Role::Talk {
                self.active_custom_gguf_selection(true)
                    .unwrap_or_else(|| self.profile().chat_model.clone())
            } else {
                self.active_custom_gguf_selection(false)
                    .unwrap_or_else(|| self.profile().agent_model.clone())
            },
            session: (job.role == Role::Talk && remote.is_none())
                .then(|| self.session.for_chat(self.profile(), &job.goal)),
            recollection: if remote.is_none() {
                self.lookup(&job, &cancel)
            } else {
                None
            },
            job: job.clone(),
            context: if remote.is_some() {
                String::new()
            } else {
                context
            },
            history: if job.role == Role::Talk {
                let mut history = self.profile().recent_chat();
                if remote.is_some() {
                    history.retain(|d| d.hosted == job.grant);
                }
                history
            } else {
                Vec::new()
            },
            project: (job.role != Role::Talk).then(|| self.projects.handle()),
            events: self.tx.clone(),
            cancel,
        };
        let task = normal(&job.goal);
        let mut direct = remote.is_none() && job.role == Role::Agent;
        if let Some(program) = program {
            let monitor = tools::Monitor::default();
            self.monitors.insert(id, monitor.clone());
            self.terminal_workers.spawn(move || {
                req.step("Running");
                let res = req
                    .in_workspace(|root| {
                        processes::execute_bounded(
                            &program,
                            root,
                            &req.job.cwd,
                            &req.cancel,
                            &monitor,
                        )
                    })
                    .and_then(|(ok, text)| if ok { Ok(text) } else { Err(text.into()) });
                req.finish(res, vec![format!("Program: {}", program.display())])
            });
        } else if let Some(route) = remote {
            brain::remote(req, route);
        } else if let Some(tool) = prepared {
            let _ = self.tx.send(Event::Propose {
                id: job.id,
                run: job.run,
                tool,
                trace: vec!["Selected field from the approved statement".into()],
            });
        } else if job.role == Role::Agent
            && job.local_read.is_none()
            && job.answers.is_empty()
            && req.context.is_empty()
            && job.result_inputs.is_empty()
            && let Some(tool) = reader::direct_agent(&job.goal)
                .or_else(|| computer::direct_agent(&job.goal))
                .or_else(|| plan::direct_agent(&job.goal))
        {
            let label = if matches!(
                tool,
                brain::Tool::ComputerUse(_) | brain::Tool::Desktop { .. }
            ) {
                "Desktop request"
            } else if matches!(tool, brain::Tool::Todo(_)) {
                "Plan request"
            } else {
                "Website request"
            };
            let _ = self.tx.send(Event::Propose {
                id: job.id,
                run: job.run,
                tool,
                trace: vec![label.into()],
            });
        } else if job.role == Role::Agent
            && job.answers.is_empty()
            && req.context.is_empty()
            && job.result_inputs.is_empty()
            && job.local_read.is_none()
            && let Some(name) = clarify::folder_name(&job.goal)
        {
            let _ = self.tx.send(Event::Propose {
                id: job.id,
                run: job.run,
                tool: brain::Tool::Mkdir { name },
                trace: vec!["Project folder request".into()],
            });
        } else if job.role == Role::Agent
            && job.memory_source.is_none()
            && job.result_inputs.is_empty()
            && (job.skill.is_none() || req.context.is_empty())
            && job.answers.is_empty()
            && let Some(plan) = job.local_read.clone().or_else(|| {
                (!job.goal_driven)
                    .then(|| decision::literal_read(&task, &job.goal))
                    .flatten()
            })
        {
            std::thread::spawn(move || {
                req.step("Checking workspace");
                let result = req.in_workspace(|root| plan.run(root, &req.job.cwd, &req.cancel));
                let entry = format!("Workspace read: {}", req.job.goal);
                req.finish(result, vec![entry])
            });
        } else {
            direct = false;
            self.model.submit(req);
        }
        if direct
            && let Some(stored) = self
                .data()
                .jobs
                .iter_mut()
                .find(|j| j.id == id && j.run == job.run)
        {
            stored.direct = true;
        }
        if let Some(provider) = &job.provider {
            return Ok(match job.role {
                Role::Talk => Reply::silent(Card::Caption, format!("Thinking · {provider}")),
                _ => Self::started(&job, format!("Started cloud task {id} with {provider}.")),
            });
        }
        Ok(match job.role {
            Role::Talk => Reply::silent(Card::Caption, "Thinking"),
            Role::Terminal => self.watched(&job)?,
            Role::Agent => Self::started(&job, format!("Started task {id}.")),
        })
    }
    fn started(job: &Job, message: String) -> Reply {
        let mut r = Reply::new(Card::Task, message);
        r.text.push_str(&format!("\n{}", clip(&job.goal, 120)));
        r
    }
    fn record_evidence(job: &mut Job, mut trace: Vec<String>) {
        if let Some(skill) = &job.skill {
            trace.insert(0, skill.source())
        }
        if let Some(source) = &job.memory_source {
            trace.insert(
                0,
                format!(
                    "Local Mnemosyne source {}",
                    source.chars().take(12).collect::<String>()
                ),
            );
        }
        for (id, run) in job.result_inputs.iter().rev() {
            trace.insert(0, format!("Local result from task {id}, attempt {run}"));
        }
        job.evidence = trace;
    }
    fn apply_event(&mut self, event: Event) -> Result<Option<Reply>> {
        let (id, run) = match &event {
            Event::Opening(id, run, _)
            | Event::Input { id, run, .. }
            | Event::Usage(id, run, _)
            | Event::Step(id, run, _)
            | Event::Done { id, run, .. }
            | Event::Propose { id, run, .. } => (*id, *run),
        };
        let Some(job) = self
            .store
            .data
            .jobs
            .iter_mut()
            .find(|j| j.id == id && j.run == run && j.status == Status::Running)
        else {
            return Ok(None);
        };
        match event {
            Event::Input { closed, ok, .. } => {
                if job.role != Role::Terminal {
                    return Ok(None);
                }
                let message = if !ok {
                    "I couldn’t confirm the input. Check the terminal."
                } else if closed {
                    "Input closed."
                } else {
                    "Input sent."
                };
                job.progress = message.into();
                if self.muted || !self.awake || self.dictating || self.pending.is_some() {
                    return Ok(None);
                }
                let mut response = Reply::new(Card::Terminal, format!("Task {id}. {message}"));
                if let Some(j) = self
                    .profile()
                    .jobs
                    .iter()
                    .find(|j| j.id == id && j.run == run)
                    && let Ok(watch) = self.watched(j)
                {
                    response.view = watch.view;
                }
                Ok(Some(response))
            }
            Event::Usage(_, _, sample) => {
                if !job.direct
                    && job.role != Role::Terminal
                    && job.provider.is_none() == sample.window.is_some()
                {
                    crate::usage::Usage::record(&mut job.usage, sample);
                }
                Ok(None)
            }
            Event::Opening(_, _, phrase) => {
                if !self.early_speech
                    || job.role != Role::Talk
                    || self.muted
                    || self.dictating
                    || self.pending.is_some()
                    || self.input_off
                    || !self.awake
                {
                    return Ok(None);
                }
                let mut r = Reply::new(Card::Caption, phrase);
                r.delivery = speaker::Delivery::Opening(id, run);
                Ok(Some(r))
            }
            Event::Propose { tool, trace, .. } => {
                if job.role != Role::Agent {
                    return Err("Only agent tasks can propose tools".into());
                }
                self.running.remove(&id);
                if !job.result_inputs.is_empty() {
                    job.status = Status::Failed;
                    job.progress.clear();
                    job.result = "A result explanation cannot take actions.".into();
                    Self::record_evidence(job, trace);
                    self.store.save()?;
                    return Err("No action taken. This task can only explain results.".into());
                }
                job.status = Status::Review;
                Self::record_evidence(job, trace);
                let question = matches!(tool, brain::Tool::Clarify { .. })
                    || matches!(&tool,brain::Tool::Mkdir{name} if name.is_empty());
                job.progress = if question {
                    "Waiting for your answer"
                } else {
                    "Awaiting review"
                }
                .into();
                job.result = format!("{}. Resume the task if the request expired.", job.progress);
                let child = job.parent.is_some();
                if self.pending.is_some()
                    || self.muted
                    || self.dictating
                    || !self.awake
                    || self.input_off
                {
                    self.end_chain(
                        (id, run),
                        Status::Paused,
                        "Review unavailable. Resume the task to request a new review.".into(),
                    );
                    self.store.save()?;
                    return Ok(None);
                }
                self.store.save()?;
                let proposal = match tool {
                    brain::Tool::Clarify { question, choices } => clarify::Question::for_task(
                        self.select(Some(id), false)?,
                        &question,
                        choices,
                    )
                    .map(|q| (Action::Clarify(q), String::new())),
                    brain::Tool::BrowserSnapshot {} => self
                        .reader
                        .agent_snapshot(&self.select(Some(id), false)?.goal, None),
                    brain::Tool::BrowserClick { selector } => self
                        .reader
                        .agent_snapshot(&self.select(Some(id), false)?.goal, Some(&selector)),
                    brain::Tool::BrowserNavigate { url } => reader::agent_visit(
                        &self.select(Some(id), false)?.goal,
                        &url,
                        reader::Mode::Overview,
                    ),
                    brain::Tool::WebExtract { url, include_links } => reader::agent_visit(
                        &self.select(Some(id), false)?.goal,
                        &url,
                        if include_links {
                            reader::Mode::Links
                        } else {
                            reader::Mode::Text
                        },
                    ),
                    brain::Tool::ComputerUse(tool) => self.propose_computer(id, tool),
                    tool => self.propose_tool(tool, child),
                };
                match proposal {
                    Ok((action, summary)) => {
                        let reply = self.review_for(
                            action,
                            format!("Task {id}. {summary}"),
                            Some((id, run)),
                        );
                        Ok(Some(reply))
                    }
                    Err(e) => {
                        self.settle((id, run), false, e.to_string())?;
                        Err(e)
                    }
                }
            }
            Event::Step(_, _, label) => {
                job.progress = label;
                Ok(None)
            }
            Event::Done {
                success,
                style,
                cited,
                answer,
                trace,
                ..
            } => {
                self.running.remove(&id);
                self.monitors.remove(&id);
                job.status = if success {
                    Status::Finished
                } else {
                    Status::Failed
                };
                job.result = answer.clone();
                let talk_goal = (job.role == Role::Talk).then(|| job.goal.clone());
                let talk_direct = job.role == Role::Talk && job.direct;
                let follow = job.follow_up.take().filter(|_| job.role == Role::Terminal);
                let source_ids = cited.iter().map(|h| h.id.clone()).collect();
                if job.role == Role::Talk {
                    self.memory.clear_selection();
                    // Expose the decoder's evidence to the next voice turn.
                    // Keep presentation choices separate.
                    if success && !cited.is_empty() {
                        self.memory.select(cited);
                    }
                    // The name and delivery style affect presentation only.
                    // Changing either must preserve unrelated conversation turns.
                    self.memory.sources = trace.clone();
                    self.memory.sources.extend(style.sources);
                }
                Self::record_evidence(job, trace);
                job.progress.clear();
                if let Some(t) = job
                    .terminal
                    .and_then(|i| self.store.data.terminals.get_mut(&i))
                {
                    t.last = answer.clone()
                }
                let turn = (success && job.role == Role::Talk).then(|| Dialogue {
                    request: job.goal.clone(),
                    answer: answer.clone(),
                    hosted: job.grant,
                    usage: job.usage,
                    source_ids,
                    ..Default::default()
                });
                let reply = match job.role {
                    Role::Talk => {
                        if let Some(addr) = style.address.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                            self.preferred_user_name = Some(addr.to_owned());
                        }
                        let mut r = Reply::new(
                            if success { Card::Caption } else { Card::Error },
                            brain::address(&answer, style.address.as_deref()),
                        );
                        if success && self.early_speech {
                            r.delivery = speaker::Delivery::Finish(id, run);
                        }
                        r
                    }
                    _ => Self::result_notice(job),
                };
                if let Some(parent) = job.parent {
                    self.settle(parent, success, format!("Task {id} returned {answer}"))?;
                }
                let conv_score = self.talk_conv_scores.remove(&id);
                let escalating = if let Some(goal) = talk_goal.as_deref()
                    && !talk_direct
                    && !self.muted
                    && !self.dictating
                    && self.pending.is_none()
                    && self.awake
                    && !self.input_off
                {
                    let already = self.escalation_tracker.has_escalated(id, goal);
                    let esc = decision::ai_dispatch::EscalationInput {
                        goal,
                        reply: &answer,
                        reply_succeeded: success,
                        conversation_score: conv_score,
                        already_escalated: already,
                    };
                    decision::ai_dispatch::should_escalate_talk_to_agent(&esc).is_some()
                } else {
                    false
                };
                if escalating && let Some(goal) = talk_goal {
                    self.escalation_tracker.record(id, &goal);
                    self.store.save()?;
                    if let Ok(agent_reply) = self.pursue(&goal) {
                        return Ok(Some(agent_reply));
                    }
                }
                if let Some(turn) = turn
                    && !self.muted
                    && !self.dictating
                    && self.pending.is_none()
                    && self.awake
                    && !self.input_off
                {
                    self.remember_dialogue(turn, id, run);
                }
                self.store.save()?;
                self.deliver_dialogue();
                let reply = if let Some(intent) = follow {
                    self.follow_terminal(id, success, intent, reply)
                } else {
                    reply
                };
                if success && !reply.text.trim().is_empty() && !sensitive(&reply.text) {
                    self.last_spoken_answer = Some(reply.text.clone());
                }
                if self.muted || self.dictating || self.pending.is_some() || !self.awake {
                    return Ok(None);
                }
                Ok(Some(reply))
            }
        }
    }
    pub fn poll(&mut self) -> Option<Reply> {
        self.poll_voice(false)
    }
    pub(crate) fn poll_voice(&mut self, occupied: bool) -> Option<Reply> {
        if self.store.requires_reopen() {
            return None;
        }
        if let Some(reply) = self.poll_question() {
            return Some(reply);
        }
        self.poll_inner(occupied).map(|r| self.keep(r))
    }
    fn poll_inner(&mut self, occupied: bool) -> Option<Reply> {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.expires < Instant::now())
        {
            if let Err(err) = self.close_review(
                Status::Paused,
                "Review expired. Resume the task to review again.",
            ) {
                return Some(Reply::error(err));
            }
            return Some(Reply::silent(Card::Approval, "Request expired"));
        }
        if let Some(reply) = self.poll_provider() {
            return Some(reply);
        }
        if let Some(reply) = self.poll_reader() {
            return Some(match reply {
                Ok(r) => {
                    if r.card == Card::Error {
                        self.step_queue.clear();
                        self.compound_prefix.clear();
                    }
                    r
                }
                Err(e) => {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                    Reply::error(e)
                }
            });
        }
        if self.calculation.is_some() {
            return match self.poll_calculation(Instant::now(), occupied) {
                Ok(Some(r)) => {
                    if r.card == Card::Error {
                        self.step_queue.clear();
                        self.compound_prefix.clear();
                    }
                    Some(r)
                }
                Ok(None) => None,
                Err(e) => {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                    Some(Reply::error(e))
                }
            };
        }
        match self.poll_computer() {
            Ok(None) => {}
            Ok(Some(r)) => {
                if r.card == Card::Error {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                }
                return Some(r);
            }
            Err(e) => {
                self.step_queue.clear();
                self.compound_prefix.clear();
                return Some(Reply::error(e));
            }
        }
        match self.poll_projects() {
            Ok(None) => {}
            Ok(Some(r)) => {
                if r.card == Card::Error {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                }
                return Some(r);
            }
            Err(e) => {
                self.step_queue.clear();
                self.compound_prefix.clear();
                return Some(Reply::error(e));
            }
        }
        match self.poll_models() {
            Ok(None) => {}
            Ok(Some(r)) => {
                if r.card == Card::Error {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                }
                return Some(r);
            }
            Err(e) => {
                self.step_queue.clear();
                self.compound_prefix.clear();
                return Some(Reply::error(e));
            }
        }
        match self.poll_memory() {
            Ok(None) => {}
            Ok(Some(r)) => {
                if r.card == Card::Error {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                }
                return Some(r);
            }
            Err(e) => {
                self.step_queue.clear();
                self.compound_prefix.clear();
                return Some(Reply::error(e));
            }
        }
        let occupied = occupied
            || self.in_conversation()
            || self.memory.busy()
            || self.applications.busy()
            || self.observation.is_some()
            || self.reader.busy()
            || self.projects.busy()
            || self.providers.connecting()
            || self.picker.busy();
        match self.waiting_reply(occupied) {
            Ok(None) => {}
            Ok(Some(r)) => {
                if r.card == Card::Error {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                }
                return Some(r);
            }
            Err(e) => {
                self.step_queue.clear();
                self.compound_prefix.clear();
                return Some(Reply::error(e));
            }
        }
        while let Ok(event) = self.rx.try_recv() {
            match self.on_task_event(event, occupied) {
                Ok(None) => {}
                Ok(Some(r)) => {
                    if r.card == Card::Error {
                        self.step_queue.clear();
                        self.compound_prefix.clear();
                    }
                    return Some(r);
                }
                Err(e) => {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                    return Some(Reply::error(e));
                }
            }
        }
        if let Some(reply) = self.poll_capabilities(occupied) {
            return Some(reply);
        }
        if !occupied
            && !self.has_active_work()
            && !self.has_pending()
            && !self.muted
            && !self.dictating
            && self.awake
            && !self.input_off
            && let Some(next_clause) = self.step_queue.pop_next()
        {
            return match self.run_compound_clause(&next_clause) {
                Ok(reply) => Some(self.drain_step_queue(reply).unwrap_or_else(Reply::error)),
                Err(err) => {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                    Some(Reply::error(err))
                }
            };
        }
        None
    }
    fn propose_tool(&mut self, tool: brain::Tool, child: bool) -> Result<(Action, String)> {
        use brain::Tool;
        self.projects.check()?;
        match tool {
            Tool::Terminal {
                command,
                follow_up,
                workdir,
                timeout,
                pty,
                background: _,
            } => {
                if self.providers.contains_key(&command) {
                    return Err("Keep credentials out of terminal commands.".into());
                }
                let mut program = Program::parse(command.trim())?;
                if pty {
                    program.mode = tools::TerminalMode::Console;
                }
                program.settings(&self.workspace, workdir, timeout)?;
                let id = if let Some(id) = self.profile().current {
                    id
                } else {
                    self.open_terminal()?
                };
                let cwd = self.cwd();
                self.terminal_action(program, id, cwd, follow_up)
            }
            Tool::Mkdir { name } if name.trim().is_empty() => Ok((
                Action::Clarify(clarify::Question::directory()),
                String::new(),
            )),
            Tool::Mkdir { name } => {
                let name = self.prepare_directory(&name)?;
                let msg = format!("Create the folder “{name}”?");
                Ok((Action::Directory(name), msg))
            }
            Tool::Write { path, content } => {
                let edit = Edit::write(&self.workspace, path, content)?;
                if edit.before.is_some() {
                    return Err("For an existing file, request an exact patch.".into());
                }
                let msg = edit.preview();
                Ok((Action::Edit(edit), msg))
            }
            Tool::Patch { path, old, new } => {
                let edit = Edit::patch(&self.workspace, path, old, new)?;
                let msg = edit.preview();
                Ok((Action::Edit(edit), msg))
            }
            Tool::Todo(request) => self.propose_todo(request),
            Tool::WebSearch { query, engine } => {
                if is_loopback_or_private_search_query(&query) {
                    return Err(
                        "Use local model settings instead of searching a local network address."
                            .into(),
                    );
                }
                let target_engine = match engine.as_deref().map(normal) {
                    Some(name) if !name.is_empty() => crate::web::Engine::named(&name)
                        .ok_or("Choose a supported search engine such as Google or DuckDuckGo.")?,
                    _ => self.profile().web.engine,
                };
                let cleaned = browser::strip_search_fillers(&query);
                let site = crate::web::Site::search(target_engine, cleaned, None)?;
                let summary = site
                    .review()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Open {} in your browser?", site.url()));
                Ok((Action::Visit(site), summary))
            }
            Tool::OpenApp { app } => {
                if app.chars().any(char::is_control) {
                    return Err("Name one installed app to open.".into());
                }
                let display = app.split_whitespace().collect::<Vec<_>>().join(" ");
                let name = normal(&display);
                applications::valid_name(&name)?;
                let review = format!("Open {display}?");
                Ok((Action::FocusApp(name, None), review))
            }
            Tool::CloseApp { app } => {
                if app.chars().any(char::is_control) {
                    return Err("Name one running app to close.".into());
                }
                let display = app.split_whitespace().collect::<Vec<_>>().join(" ");
                let name = normal(&display);
                applications::valid_name(&name)?;
                if self.desktop.preview_only {
                    return Err("Preview only. Nothing closed.".into());
                }
                if self.desktop.launcher.is_none() {
                    return Err("No desktop launcher is attached.".into());
                }
                let review = format!("Close {display}?");
                Ok((Action::CloseAppNamed(name), review))
            }
            Tool::Board { action, topic } => self.propose_board_tool(&action, topic.as_deref()),
            Tool::Team { action, name, goal } => {
                self.propose_team_tool(&action, name.as_deref(), goal.as_deref())
            }
            Tool::Paperclip { action, goal } => {
                self.propose_paperclip_tool(&action, goal.as_deref())
            }
            Tool::Gateway {
                action,
                channel,
                message,
            } => self.propose_gateway_tool(&action, channel.as_deref(), message.as_deref()),
            Tool::Schedule { action, spec } => self.propose_schedule_tool(&action, spec.as_deref()),
            Tool::Updater { action } => self.propose_updater_tool(&action),
            Tool::XSearch { query, mode } => self.propose_x_search_tool(&query, mode.as_deref()),
            Tool::Video { action, target } => self.propose_video_tool(&action, target.as_deref()),
            Tool::OfficeEdit { path, old, new } => {
                if sensitive(&new) || self.providers.contains_key(&new) {
                    return Err("Keep credentials out of document edits.".into());
                }
                let cwd = self.cwd();
                let rel_base = capabilities::relative_cwd(&self.workspace, &cwd);
                let rel = rel_base.join(&path);
                if Path::new(&path).is_absolute()
                    || rel
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    || !office_extension(&path)
                    || old.trim().is_empty()
                {
                    return Err("Specify a workspace document and text to replace.".into());
                }
                let registry = crate::office::OfficeRegistry::with_builtins();
                let doc = registry
                    .read_file(&self.workspace, &rel, &crate::office::ReadOptions::default())
                    .map_err(|e| office_edit_error(&e))?;
                let needle = old.to_lowercase();
                let hits: Vec<_> = doc
                    .text_units()
                    .into_iter()
                    .filter(|u| u.text.to_lowercase().contains(&needle))
                    .collect();
                if hits.is_empty() {
                    return Err(format!("I couldn't find {old} in that document.").into());
                }
                if hits.len() > 1 {
                    return Err("That text appears more than once. Name a smaller passage.".into());
                }
                let unit = &hits[0];
                let actual = find_case_insensitive_span(&unit.text, &old)
                    .ok_or("I couldn't find that text in the document.")?
                    .to_string();
                let batch = crate::office::EditBatch::single(
                    crate::office::EditOperation::ReplaceSubstring {
                        anchor: unit.anchor.clone(),
                        old_text: actual,
                        new_text: new,
                    },
                );
                let prepared = registry
                    .propose_edit(&self.workspace, &rel, &batch)
                    .map_err(|e| office_edit_error(&e))?;
                let summary = if prepared.changes.is_empty() {
                    prepared.spoken_summary.clone()
                } else {
                    prepared
                        .changes
                        .iter()
                        .map(|c| {
                            format!(
                                "Update {path}: replace “{}” with “{}”?",
                                clip(c.before.trim(), 64),
                                clip(c.after.trim(), 64)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                Ok((Action::OfficeEdit(Arc::new(prepared)), summary))
            }
            Tool::Settings { action, value } => {
                let kind = action.trim().to_ascii_lowercase();
                let (validated_value, summary) = match (kind.as_str(), value.as_deref()) {
                    ("volume_up", _) => (None, "Turn BurnOS volume up?".into()),
                    ("volume_down", _) => (None, "Turn BurnOS volume down?".into()),
                    ("set_volume", Some(v)) => {
                        let clean = v
                            .trim()
                            .trim_end_matches(" percent")
                            .trim_end_matches('%')
                            .trim();
                        let n = number(clean).filter(|&n| n <= 100).ok_or(
                            "Choose a volume from zero to one hundred percent.",
                        )?;
                        (
                            Some(n.to_string()),
                            format!("Set BurnOS volume to {n} percent?"),
                        )
                    }
                    ("speed_up", _) => (None, "Increase BurnOS speech speed?".into()),
                    ("speed_down", _) => (None, "Decrease BurnOS speech speed?".into()),
                    ("set_speed", Some(v)) => {
                        let clean = v
                            .trim()
                            .trim_end_matches(" percent")
                            .trim_end_matches('%')
                            .trim();
                        let n = number(clean).filter(|&n| (70..=150).contains(&n)).ok_or(
                            "Choose a speech speed from seventy to one hundred fifty percent.",
                        )?;
                        (
                            Some(n.to_string()),
                            format!("Set BurnOS speech speed to {n} percent?"),
                        )
                    }
                    ("orb_smaller", _) => (None, "Make the BurnOS orb smaller?".into()),
                    ("orb_larger", _) => (None, "Make the BurnOS orb larger?".into()),
                    ("open", _) => (None, "Open BurnOS voice settings?".into()),
                    ("voices", _) => (None, "Show available BurnOS voices?".into()),
                    ("mute", _) => (None, "Mute BurnOS?".into()),
                    ("unmute", _) => (None, "Unmute BurnOS?".into()),
                    ("approval_status", _) => (None, "Show BurnOS approval settings?".into()),
                    ("set_approval", Some(v)) => {
                        let mode = crate::store::ApprovalMode::parse(v).ok_or(
                            "Choose confirm, smart, or auto for approval settings.",
                        )?;
                        let canonical = match mode {
                            crate::store::ApprovalMode::Confirm => "confirm",
                            crate::store::ApprovalMode::Smart => "smart",
                            crate::store::ApprovalMode::Auto => "auto",
                        };
                        (
                            Some(canonical.into()),
                            format!("Change BurnOS approval settings to {}?", mode.spoken_name()),
                        )
                    }
                    _ => return Err("Unsupported setting change.".into()),
                };
                Ok((Action::VoiceSetting(kind, validated_value), summary))
            }
            Tool::Tasks { action } => match action.trim().to_ascii_lowercase().as_str() {
                "clear" => Ok((
                    Action::ClearTasks,
                    "Stop active tasks and clear task history in this workspace? Chat history, project files, and Mnemosyne memories stay.".into(),
                )),
                "list" | "status" => Ok((
                    Action::VoiceSetting(format!("tasks_{}", action.trim().to_ascii_lowercase()), None),
                    "Show your BurnOS tasks?".into(),
                )),
                _ => Err("Unsupported task operation.".into()),
            },
            Tool::Clipboard {} => Ok((
                Action::ReadClipboard,
                "Read recent non-protected clipboard entries?".into(),
            )),
            Tool::Continuity { command } => {
                if crate::continuity::assistant::parse_command(&command, None).is_none() {
                    return Err("Unsupported durable job command.".into());
                }
                let summary = format!("Run durable job command “{}”?", clip(command.trim(), 96));
                Ok((Action::Continuity(command), summary))
            }
            Tool::Desktop { action } => self.propose_native_command(&action),
            Tool::Delegate { goal } if !child && !goal.trim().is_empty() && goal.len() <= 512 => {
                let msg = format!("Start a subagent to {goal}?");
                Ok((Action::Delegate(goal), msg))
            }
            Tool::Remember { text }
                if !text.trim().is_empty() && text.len() <= 220 && !sensitive(&text) =>
            {
                if !self.profile().memory_on {
                    return Err("Memory is paused. Say turn on memory first.".into());
                }
                if !self.memory.connected() {
                    return Err(recall::OFFLINE.into());
                }
                let msg = format!("Save “{text}” as an assistant suggestion in Mnemosyne?");
                Ok((Action::Remember(text), msg))
            }
            _ => Err("That request is outside the task's scope.".into()),
        }
    }
    fn review(&mut self, action: Action, summary: String) -> Reply {
        self.review_for(action, summary, None)
    }
    fn review_for(&mut self, action: Action, summary: String, owner: Option<(u64, u64)>) -> Reply {
        if !approval::requires_approval(self.profile().approval_mode, &action, owner.is_some()) {
            self.pending = None;
            return self
                .execute_action(action, owner)
                .unwrap_or_else(Reply::error);
        }
        let summary = if matches!(
            action,
            Action::Execute(..) | Action::Edit(_) | Action::Directory(_)
        ) {
            self.in_project(summary)
        } else {
            summary
        };
        let mut request = Pending::new(action, summary);
        request.owner = owner;
        let r = request.present(&mut self.last_challenge);
        self.pending = Some(request);
        r
    }
    fn confirm(&mut self, words: &str, clear_start: Option<Instant>) -> Result<Reply> {
        let Some(p) = self.pending.as_ref() else {
            return Err("Nothing is waiting for approval.".into());
        };
        // Only a complete, uninterrupted turn that began after the last
        // preview page can authorize this exact proposal. Decoder backlog
        // must never turn earlier speech into a new confirmation.
        if clear_start.is_none_or(|started| started < p.issued) {
            self.dismiss_review()?;
            return Err("Approval interrupted. Nothing was run. Please review again.".into());
        }
        if !p.matches_confirmation(words) || p.expires <= Instant::now() {
            self.close_review(
                Status::Paused,
                "Confirmation expired or did not match. Nothing was run.",
            )?;
            return Err("Confirmation expired or did not match. Nothing was run.".into());
        }
        let p = self.pending.take().ok_or("Review unavailable.")?;
        let reply = match self.execute_action(p.action, p.owner) {
            Ok(reply) => reply,
            Err(err) => {
                self.step_queue.clear();
                self.compound_prefix.clear();
                return Err(err);
            }
        };
        self.drain_step_queue(reply)
    }
    fn execute_action(&mut self, action: Action, owner: Option<(u64, u64)>) -> Result<Reply> {
        if let Some(owner) = owner {
            self.begin_action(owner)?
        }
        if let Action::Remember(text) = &action {
            let result = self.save_approved(text.clone(), owner);
            if let Err(e) = &result
                && let Some(owner) = owner
            {
                self.settle(owner, false, e.to_string())?;
            }
            return result;
        }
        let initial = self.profile().next_id;
        let outcome = self.perform(action, owner);
        if let Some(owner) = owner {
            match &outcome {
                Ok(_) if self.reader.owner() == Some(owner) => {}
                Ok(_) if self.observation.is_some() || self.applications.busy() => {
                    self.desktop_task = Some(computer::Flight {
                        key: owner,
                        receipt: None,
                    });
                }
                Ok(Reply {
                    view: View::WebControls { page, .. },
                    ..
                }) => self.settle(
                    owner,
                    true,
                    format!("Displayed {} page controls locally.", page.total),
                )?,
                Ok(Reply {
                    view: View::Plan { page, .. },
                    ..
                }) => self.settle(
                    owner,
                    true,
                    format!("Reviewed project plan. {} items in this view.", page.total),
                )?,
                Ok(Reply {
                    view: View::Controls(page),
                    ..
                }) => self.settle(
                    owner,
                    true,
                    format!("Found {} controls in the reviewed window.", page.total),
                )?,
                Ok(r) if self.profile().next_id > initial => {
                    if let Some(job) = self.data().jobs.iter_mut().find(|j| j.id == initial) {
                        job.parent = Some(owner)
                    }
                    if let Some(job) = self.data().jobs.iter_mut().find(|j| j.id == owner.0) {
                        job.status = Status::Waiting;
                        job.progress = format!("Waiting for task {initial}");
                        job.result = r.text.clone();
                        job.evidence.push(format!("Spawned task {initial}"))
                    }
                    self.store.save()?;
                }
                Ok(r) => self.settle(owner, r.card != Card::Error, r.text.clone())?,
                Err(e) if e.is::<crate::store::UnconfirmedWrite>() => {
                    self.end_chain(owner, Status::Unconfirmed, e.to_string());
                    self.store.save()?;
                }
                Err(e) => self.settle(owner, false, e.to_string())?,
            }
        }
        outcome
    }
    fn perform(&mut self, action: Action, owner: Option<(u64, u64)>) -> Result<Reply> {
        match action {
            Action::PageSnapshot(rev) => self.reader.approved_snapshot(rev),
            Action::ReadPage(page) => self.reader.start(page, owner),
            Action::UsePage(action) => self.reader.act(action, owner),
            Action::CloseApp(target) => {
                self.launch(crate::platform::applications::Request::Close(target))
            }
            Action::CloseAppNamed(app) => self.close_for_task(app),
            Action::Board(cmd) => self.perform_board(cmd),
            Action::VoiceTeam(cmd) => self.perform_voice_team(cmd),
            Action::Paperclip(cmd) => self.perform_paperclip(cmd),
            Action::Gateway(cmd) => self.perform_gateway(cmd),
            Action::Schedule(cmd) => self.perform_schedule(cmd),
            Action::Updater(cmd) => self.perform_updater(cmd),
            Action::XSearch(cmd) => self.perform_x_search(cmd),
            Action::Video(cmd) => self.perform_video(cmd),
            Action::Visit(site) => self.launch(crate::platform::applications::Request::Visit(site)),
            Action::Clarify(_) => Err("A question cannot approve an action.".into()),
            Action::Directory(name) => self.make_directory(&name),
            Action::QuickSearch(engine) => self.set_quick_search(Some(engine)),
            Action::Plan(review) => self.apply_plan(*review),
            Action::Project(action) => self.apply_project(action),
            // Only confirm() can submit this asynchronous request and settle its owner.
            Action::VoiceMemory(text) => {
                self.speech_memory(crate::memory::Operation::Remember(text))
            }
            Action::Remember(_) => Err("Memory review requires Mnemosyne.".into()),
            Action::Delegate(goal) => self.new_job(&goal, Role::Agent, None, String::new()),
            Action::Edit(edit) => {
                self.projects.check()?;
                edit.apply(&self.workspace)?;
                self.undo = edit.before.as_ref().map(|s| Edit {
                    name: edit.name.clone(),
                    before: Some(edit.after.clone()),
                    after: s.clone(),
                });
                Ok(Reply::new(
                    Card::Note,
                    format!("Saved and verified {}.", edit.name),
                ))
            }
            Action::Input(entry) => self.send_input(entry),
            Action::Execute(program, id, cwd, follow) => {
                if self.profile().current != Some(id) || self.cwd() != cwd {
                    return Err("Terminal changed. Please ask again.".into());
                }
                self.projects.check()?;
                program.reviewed_directory(
                    &self.workspace,
                    program.directory.as_deref().unwrap_or(&cwd),
                )?;
                self.create_job(
                    &program.display(),
                    Role::Terminal,
                    Some(program),
                    String::new(),
                    JobInput::Terminal(follow),
                )
            }
            Action::EraseMemory(preview) => self.erase_approved(preview),
            Action::EraseSelected(prior) => self.erase_selected(prior),
            Action::ReviseMemory(change) => self.revise_approved(change),
            Action::Clear => {
                self.hard_stop();
                self.abandon_delivery();
                let p = self.data();
                p.history.clear();
                p.new_conversation()?;
                p.jobs.clear();
                p.projects.clear_history();
                p.terminals.clear();
                p.current = None;
                self.job_workflows.clear();
                self.step_queue.clear();
                self.compound_prefix.clear();
                self.escalation_tracker.clear();
                self.talk_conv_scores.clear();
                self.readback = None;
                self.undo = None;
                self.store.save()?;
                Ok(Reply::new(
                    Card::Memory,
                    "Local chat and task history cleared. Mnemosyne memories are separate.",
                ))
            }
            Action::ClearTasks => {
                self.hard_stop();
                self.abandon_delivery();
                let p = self.data();
                p.jobs.retain(|j| j.role == Role::Talk);
                for item in &mut p.projects.plan.items {
                    item.job = None;
                }
                self.job_workflows.clear();
                self.task_board = None;
                self.clear_task_readback();
                self.store.save()?;
                Ok(Reply::new(
                    Card::Task,
                    "Task history cleared. Chat history and Mnemosyne memories stay.",
                ))
            }
            Action::OfficeEdit(prepared) => {
                self.projects.check()?;
                let registry = crate::office::OfficeRegistry::with_builtins();
                match registry.apply_edit(
                    &self.workspace,
                    &prepared,
                    &crate::office::ApplyOptions { output_path: None },
                ) {
                    Ok(receipt) => Ok(Reply::new(
                        Card::Note,
                        format!(
                            "Applied the edit to {}.",
                            receipt
                                .written_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("the document")
                        ),
                    )),
                    Err(error) if error.code == crate::office::ErrorCode::StaleDocument => {
                        Err("The document changed, and the original was not replaced.".into())
                    }
                    Err(error) => Err(office_edit_error(&error).into()),
                }
            }
            Action::VoiceSetting(kind, value) => match kind.as_str() {
                "volume_up" => self
                    .settings("turn up the volume")?
                    .ok_or("Could not update volume.".into()),
                "volume_down" => self
                    .settings("turn down the volume")?
                    .ok_or("Could not update volume.".into()),
                "set_volume" => {
                    let v = value.as_deref().unwrap_or_default();
                    self.settings(&format!("set volume to {v}"))?
                        .ok_or("Could not update volume.".into())
                }
                "speed_up" => self
                    .settings("speak faster")?
                    .ok_or("Could not update speed.".into()),
                "speed_down" => self
                    .settings("speak slower")?
                    .ok_or("Could not update speed.".into()),
                "set_speed" => {
                    let v = value.as_deref().unwrap_or_default();
                    self.settings(&format!("set speed to {v}"))?
                        .ok_or("Could not update speed.".into())
                }
                "orb_smaller" => self
                    .settings("make the orb smaller")?
                    .ok_or("Could not update orb size.".into()),
                "orb_larger" => self
                    .settings("make the orb larger")?
                    .ok_or("Could not update orb size.".into()),
                "open" => self
                    .settings("open settings")?
                    .ok_or("Could not open settings.".into()),
                "voices" => self
                    .settings("show voices")?
                    .ok_or("Could not show voices.".into()),
                "mute" => {
                    self.dictating = false;
                    self.muted = false;
                    Ok(self.toggle())
                }
                "unmute" => {
                    self.muted = true;
                    self.awake = true;
                    Ok(self.toggle())
                }
                "approval_status" => Ok(self.approval_status_reply()),
                "set_approval" => {
                    let mode = value
                        .as_deref()
                        .and_then(crate::store::ApprovalMode::parse)
                        .ok_or("Unsupported approval mode.")?;
                    self.apply_approval_mode(mode)
                }
                "tasks_list" => self.open_tasks(false, false, None),
                "tasks_status" => self.open_tasks(false, true, None),
                _ => Err("Unsupported setting action.".into()),
            },
            Action::ReadClipboard => Ok(self.read_clipboard_for_tool()),
            Action::Continuity(command) => {
                let reply = self
                    .continuity_command(&command)
                    .ok_or("Job continuity isn't available right now.")?;
                if reply.card == Card::Error
                    || reply.text == "Job continuity isn't available right now."
                {
                    Err(reply.text.into())
                } else {
                    Ok(reply)
                }
            }
            Action::SavedSkill(call) => self.approved_skill(call),
            Action::LearnTask { id, run, lesson } => self.save_task_lesson(id, run, lesson),
            Action::MemoryBrief(source, goal) => self.approved_brief(source, goal),
            Action::UseCloud(choice) => self.activate_route(choice),
            Action::Skill(name, digest, goal) => {
                let b = Bundle::load(&self.store.dir.join("skills"), &name)?;
                if b.hash != digest {
                    return Err("The skill changed. Please review it again.".into());
                }
                self.data().skill_pins.insert(name, digest);
                self.store.save()?;
                self.new_job(&goal, Role::Agent, None, b.content)
            }
            Action::Team(team) => self.begin_team(*team),
            Action::FillField(p, text) => {
                self.check_agent_text(&text)?;
                Ok(Reply::new(Card::Desktop, self.desktop.fill(&p, text)?))
            }
            Action::FocusApp(app, check) => self.focus_for_task(app, check),
            Action::Capture(target) => self.desktop.capture(&target, "").map(controls::display),
            #[cfg(any(windows, test))]
            Action::WindowsCapture => self.capture_windows_controls(),
            #[cfg(any(windows, test))]
            Action::WindowsReviewed => self.perform_windows_review(),
            Action::Desktop(proposal, inspect) => self.dispatch_desktop(proposal, inspect),
            Action::Calculate(calculation) => self.start_calculation(*calculation),
            Action::NamedEntry(front, proposal) => self.perform_named_entry(front, proposal),
        }
    }
    fn cwd(&self) -> PathBuf {
        self.profile()
            .current
            .and_then(|i| self.profile().terminals.get(&i))
            .map(|t| t.cwd.clone())
            .unwrap_or_default()
    }
    fn open_terminal(&mut self) -> Result<u64> {
        let p = self.data();
        if p.terminals.len() >= 12 {
            return Err("Close a terminal before opening more.".into());
        }
        let id = p.next_terminal;
        p.next_terminal += 1;
        p.terminals.insert(id, Terminal::default());
        p.current = Some(id);
        self.store.save()?;
        Ok(id)
    }
    fn terminal(&mut self, line: &str) -> Result<Reply> {
        self.projects.check()?;
        let card = |s: String| Reply::new(Card::Terminal, s);
        match line {
            "terminal"
            | "open a terminal"
            | "open terminal"
            | "open another terminal"
            | "new terminal"
            | "start terminal"
            | "start a terminal" => {
                let id = self.open_terminal()?;
                return Ok(card(format!(
                    "Terminal {id} is ready. What would you like to do here?"
                )));
            }
            "show terminals" | "list terminals" | "switch terminal" => {
                let list = self
                    .profile()
                    .terminals
                    .keys()
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>();
                return Ok(card(if list.is_empty() {
                    "No terminals open.".into()
                } else {
                    format!(
                        "Terminals {}. Current {}.",
                        list.join(", "),
                        self.profile().current.unwrap_or(0)
                    )
                }));
            }
            "close terminal" | "close the terminal" => {
                let i = self.profile().current.ok_or("No terminal is open")?;
                if self
                    .profile()
                    .jobs
                    .iter()
                    .any(|j| j.terminal == Some(i) && j.status == Status::Running)
                {
                    return Err("Stop the terminal task first".into());
                }
                let p = self.data();
                p.terminals.remove(&i);
                p.current = p.terminals.keys().next_back().copied();
                self.store.save()?;
                return Ok(card(format!("Closed terminal {i}.")));
            }
            _ => {}
        }
        if let Some(id) = suffix(
            line,
            &["switch to terminal ", "select terminal ", "use terminal "],
        ) {
            let id = number(id).ok_or("Say the terminal number")?;
            if !self.profile().terminals.contains_key(&id) {
                return Err("That terminal is not open".into());
            }
            self.data().current = Some(id);
            self.store.save()?;
            return Ok(card(format!("Switched to terminal {id}.")));
        }
        let id = match self.profile().current {
            Some(i) => i,
            None => self.open_terminal()?,
        };
        let cwd = self.cwd();
        let line = line.strip_prefix("terminal ").unwrap_or(line);
        let text = if matches!(
            line,
            "list files" | "list the files" | "ls" | "show files" | "list folder" | "dir"
        ) {
            tools::list(&self.workspace, &cwd)?
        } else if matches!(
            line,
            "where am i" | "current directory" | "working directory" | "pwd"
        ) {
            if cwd.as_os_str().is_empty() {
                "Workspace root".into()
            } else {
                cwd.display().to_string()
            }
        } else if matches!(
            line,
            "read the output" | "read output" | "show output" | "terminal output" | "output"
        ) {
            let last = &self.profile().terminals[&id].last;
            return Ok(card(if last.is_empty() {
                "No output yet.".into()
            } else {
                last.clone()
            }));
        } else if let Some(p) = suffix(
            line,
            &[
                "change folder to ",
                "change directory to ",
                "cd ",
                "open folder ",
            ],
        ) {
            let next = match p {
                "up" | "parent" | ".." => cwd.parent().unwrap_or(Path::new("")).to_owned(),
                "root" => PathBuf::new(),
                _ => cwd.join(tools::file_name(p)),
            };
            if !tools::resolve(&self.workspace, &next)?.is_dir() {
                return Err("Expected a folder".into());
            }
            let message = if next.as_os_str().is_empty() {
                "Workspace root".to_string()
            } else {
                next.display().to_string()
            };
            self.data().terminals.get_mut(&id).unwrap().cwd = next;
            message
        } else if let Some(p) = suffix(line, &["read file ", "show file ", "cat "]) {
            tools::read(&self.workspace, &cwd.join(tools::file_name(p)))?
        } else if let Some(q) = suffix(
            line,
            &[
                "search files for ",
                "find in files ",
                "search workspace for ",
            ],
        ) {
            return self.new_job(&format!("find {q}"), Role::Agent, None, String::new());
        } else {
            let program = Program::parse(line.strip_prefix("run program ").unwrap_or(line))?;
            let (action, summary) = self.terminal_action(program, id, cwd, None)?;
            return Ok(self.review(action, summary));
        };
        self.data().terminals.get_mut(&id).unwrap().last = text.clone();
        self.store.save()?;
        Ok(card(text))
    }
    fn save_voice(&mut self, index: usize) -> Result<Option<Reply>> {
        self.preview_voice = None;
        self.data().voice = VOICES[index].into();
        self.store.save()?;
        Ok(Some(Reply {
            delivery: Default::default(),
            view: View::Standard,
            card: Card::Voice,
            text: format!(
                "{} is now your voice. Say “show voices” to change it.",
                NAMES[index]
            ),
            spoken: speaker::CONFIRM.into(),
        }))
    }
    /// User gesture for recovery when the microphone or name is unreliable.
    /// Never unmute, grant a pending proposal or open a closed input stream.
    pub(crate) fn open_conversation(&mut self) -> Result<Reply> {
        if !self.profile().require_name {
            return Ok(Reply::silent(
                Card::Settings,
                "Open conversation is already on.",
            ));
        }
        if self.has_pending() || self.dictating || self.providers.connecting() {
            return Ok(Reply::silent(
                Card::Settings,
                "Finish or dismiss the current request first.",
            ));
        }
        self.data().require_name = false;
        if let Err(error) = self.store.save() {
            self.data().require_name = true;
            return Err(error);
        }
        self.replay_name.clear();
        self.name_until = None;
        if self.input_off || self.muted {
            return Ok(Reply::silent(
                Card::Settings,
                "Name-only mode is off. Your microphone is still muted.",
            ));
        }
        self.awake = true;
        let text = if let Some(name) = &self.profile().wake {
            format!("Back to conversation. Say “{name}” after a pause.")
        } else {
            "Open conversation is on.".into()
        };
        Ok(Reply::new(Card::Settings, text))
    }

    fn settings(&mut self, line: &str) -> Result<Option<Reply>> {
        if let Some(reply) = self.approval_setting_command(line)? {
            return Ok(Some(reply));
        }
        use crate::store::Presentation;
        let settings = |s: String| Some(Reply::new(Card::Settings, s));
        let mode = match commands::polite(line) {
            "show captions"
            | "turn on captions"
            | "turn on subtitles"
            | "show subtitles"
            | "enable captions"
            | "talk and show text"
            | "speak and show captions" => Some(Presentation::Captions),
            "written replies"
            | "switch to written replies"
            | "use written replies"
            | "text only"
            | "switch to text only"
            | "answer in writing"
            | "reply in writing"
            | "show replies on screen"
            | "dont speak out loud" => Some(Presentation::Written),
            "spoken replies"
            | "switch to spoken replies"
            | "start speaking again"
            | "talk out loud"
            | "turn off subtitles"
            | "hide subtitles"
            | "turn off captions"
            | "hide captions"
            | "read answers aloud"
            | "voice replies"
            | "speak again" => Some(Presentation::Orb),
            _ => None,
        };
        if let Some(mode) = mode {
            self.data().presentation = mode;
            self.store.save()?;
            return Ok(settings(match mode {
                Presentation::Orb => "Spoken replies with the orb.".into(),
                Presentation::Captions => "I'll speak and show captions on screen.".into(),
                Presentation::Written => {
                    "I'll answer on screen. Say “Speak again” to hear me.".into()
                }
            }));
        }
        let line = commands::polite(line);
        let mut volume_changed = false;
        match line {
            "open settings" | "open app settings" | "settings" | "show settings"
            | "show preferences" | "preferences" | "change settings" => {
                let p = self.profile();
                let name = NAMES[speaker::voice_id(&p.voice).unwrap_or(0)];
                return Ok(Some(Reply {
                    delivery: Default::default(),
                    view: View::settings(p),
                    card: Card::Settings,
                    text: format!(
                        "{name}  ·  Volume {}%  ·  Speed {}%\nPause {} ms  ·  Orb {}  ·  Approvals: {}\nVoice, microphone, approval and model options are available here.",
                        p.volume,
                        p.speed,
                        p.pause_ms,
                        p.size,
                        p.approval_mode.label()
                    ),
                    spoken: speaker::SETTINGS.into(),
                }));
            }
            "speech settings"
            | "voice settings"
            | "show speech settings"
            | "show voice settings"
            | "microphone settings"
            | "show microphone settings" => {
                let p = self.profile();
                return Ok(settings(format!(
                    "Sensitivity {} percent. I wait {} milliseconds after you pause. You can change either setting here.",
                    ((0.85 - p.threshold) * 200.).round(),
                    p.pause_ms
                )));
            }
            "list microphones" | "show microphones" | "change microphone"
            | "show input devices" => {
                self.devices =
                    capta::devices().map_err(|e| format!("Could not list microphones. {e}"))?;
                if self.devices.is_empty() {
                    return Err("Connect a microphone first.".into());
                }
                let options = self
                    .devices
                    .iter()
                    .take(20)
                    .enumerate()
                    .map(|(i, d)| {
                        format!(
                            "{}. {}{}",
                            i + 1,
                            clip(&d.name, 48),
                            if d.is_default { " (default)" } else { "" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(Some(Reply::new(
                    Card::Voice,
                    format!("Say “use microphone” and its number.\n{options}"),
                )));
            }
            "use default microphone" | "use the default microphone" | "use system microphone" => {
                self.data().device = None;
                self.store.save()?;
                return Ok(settings("Using your system microphone.".into()));
            }
            "change voice"
            | "change your voice"
            | "show voices"
            | "list voices"
            | "what voices are available" => {
                return Ok(Some(Reply {
                    delivery: Default::default(),
                    view: View::voices(self.profile(),self.preview_voice),
                    card: Card::Voice,
                    text: "Original · Bella · Nicole · Sarah · Sky · Adam · Michael · Emma · Isabella · George · Lewis\nSay “preview Bella” or “use voice two”.".into(),
                    spoken: "You can preview a voice by name. Try Bella, Nicole, Sarah, Sky, Adam, Michael, Emma, Isabella, George, or Lewis.".into()
                }));
            }
            "keep this voice"
            | "keep that voice"
            | "use this voice"
            | "use that voice"
            | "save this voice" => {
                let choice = self
                    .preview_voice
                    .ok_or("Say preview and a voice name first.")?;
                return self.save_voice(choice);
            }
            "cancel preview" | "go back to my voice" | "keep my voice" => {
                self.preview_voice = None;
                return Ok(Some(Reply::new(Card::Voice, "Your voice hasn't changed.")));
            }
            "speak faster" | "talk faster" => {
                self.data().speed = (self.profile().speed + 10).min(150)
            }
            "speak slower" | "slow down" | "talk slower" => {
                self.data().speed = self.profile().speed.saturating_sub(10).max(70)
            }
            "normal speed" | "use normal speed" => self.data().speed = 100,
            "turn the volume up"
            | "turn up the volume"
            | "turn volume up"
            | "turn up volume"
            | "turn your volume up"
            | "turn up your volume"
            | "raise the volume"
            | "raise volume"
            | "raise your volume"
            | "increase the volume"
            | "increase volume"
            | "increase your volume"
            | "volume up"
            | "louder"
            | "speak louder"
            | "talk louder"
            | "speak up"
            | "turn it up" => {
                self.data().volume = (self.profile().volume + 10).min(100);
                volume_changed = true;
            }
            "turn the volume down"
            | "turn down the volume"
            | "turn volume down"
            | "turn down volume"
            | "turn your volume down"
            | "turn down your volume"
            | "lower the volume"
            | "lower volume"
            | "lower your volume"
            | "decrease the volume"
            | "decrease volume"
            | "decrease your volume"
            | "volume down"
            | "quieter"
            | "speak quieter"
            | "talk quieter"
            | "softer"
            | "speak softer"
            | "turn it down" => {
                self.data().volume = self.profile().volume.saturating_sub(10);
                volume_changed = true;
            }
            "make the orb smaller" | "smaller orb" => {
                self.data().size = self.profile().size.saturating_sub(20).max(140)
            }
            "make the orb larger" | "make the orb bigger" | "bigger orb" => {
                self.data().size = (self.profile().size + 20).min(320)
            }
            "always on top" | "keep on top" => self.data().topmost = true,
            "disable always on top" => self.data().topmost = false,
            "switch to dark mode"
            | "switch to light mode"
            | "turn on dark mode"
            | "turn on light mode"
            | "enable dark mode"
            | "enable light mode"
            | "use dark mode"
            | "use light mode"
            | "dark mode"
            | "light mode" => {
                return Ok(settings(
                    "BurnOS follows your system appearance. Change it in System Settings.".into(),
                ));
            }
            request if commands::require_name(request) => {
                self.data().require_name = true;
                self.store.save()?;
                if self.profile().wake.is_none() {
                    return Ok(settings("I’ll wait for “BurnOS” or “Hey BurnOS”. To switch back, say “BurnOS, listen normally”.".into()));
                }
                let name = self.profile().wake.as_deref().unwrap_or("Hey BurnOS");
                return Ok(settings(format!(
                    "Start each request with “{name}”. To switch back, say “{name}, listen normally”."
                )));
            }
            "listen normally"
            | "resume open conversation"
            | "stop requiring my name"
            | "stop requiring your name"
            | "stop requiring the wake word"
            | "use open conversation"
            | "turn off name only mode"
            | "let me talk without saying your name"
                if self.profile().require_name =>
            {
                return self.open_conversation().map(Some);
            }
            "disable wake word" | "turn off wake word" => {
                self.data().wake = None;
                self.data().require_name = false;
                self.awake = true;
            }
            "turn off the microphone" | "turn off microphone" | "close microphone" => {
                self.hard_stop();
                self.close_input(true)?;
                return Ok(Some(Reply::silent(
                    Card::Microphone,
                    "Microphone off. Click the orb to restart.",
                )));
            }
            "go to sleep" | "wait for wake word" => {
                let word = self
                    .profile()
                    .wake
                    .as_ref()
                    .ok_or("Set a wake word first.")?
                    .clone();
                self.close_reader();
                self.awake = false;
                return Ok(Some(Reply::new(
                    Card::Voice,
                    format!("Waiting for {word}."),
                )));
            }
            _ => {
                if let Some(s) = suffix(
                    line,
                    &[
                        "set volume to ",
                        "set the volume to ",
                        "volume ",
                        "set volume ",
                    ],
                ) {
                    let v = number(s.trim_end_matches(" percent").trim_end_matches('%'))
                        .ok_or("Say a volume from zero to one hundred")?;
                    self.data().volume = v.min(100) as u8;
                    volume_changed = true;
                } else if let Some(s) = suffix(
                    line,
                    &[
                        "use microphone ",
                        "switch to microphone ",
                        "select microphone ",
                    ],
                ) {
                    let (id, name) = number(s.trim_start_matches("number "))
                        .filter(|n| (1..=20).contains(n))
                        .and_then(|n| self.devices.get(n as usize - 1))
                        .map(|device| (device.id.clone(), clip(&device.name, 64)))
                        .ok_or("Say show microphones, then choose a number from the list.")?;
                    self.data().device = Some(id);
                    self.store.save()?;
                    return Ok(settings(format!("Switching to {name}.")));
                } else if let Some(s) = suffix(line, &["set orb size to ", "orb size "]) {
                    self.data().size = number(s)
                        .ok_or("Use a size from 140 to 320")?
                        .clamp(140, 320) as u32;
                } else if let Some(s) = suffix(
                    line,
                    &[
                        "use voice ",
                        "switch to voice ",
                        "voice ",
                        "set voice to ",
                        "set your voice to ",
                        "change voice to ",
                    ],
                ) {
                    let index = speaker::choice(s)
                        .ok_or("Say the voice name or a number from one to eleven.")?;
                    return self.save_voice(index);
                } else if let Some(s) = suffix(
                    line,
                    &["preview voice ", "try voice ", "preview ", "sample voice "],
                ) && let Some(index) = speaker::choice(s)
                {
                    self.preview_voice = Some(index);
                    return Ok(Some(Reply {
                        delivery: Default::default(),
                        view: View::voices(self.profile(), Some(index)),
                        card: Card::Voice,
                        text: format!(
                            "Previewing {}. Say “keep this voice” or “cancel preview”.",
                            NAMES[index]
                        ),
                        spoken: speaker::PREVIEW.into(),
                    }));
                } else if let Some(s) = suffix(
                    line,
                    &["set voice speed to ", "set speed to ", "speech speed "],
                ) {
                    let n = number(s.trim_end_matches(" percent").trim_end_matches('%'))
                        .ok_or("Say a speed from seventy to one hundred fifty percent.")?;
                    self.data().speed = n.clamp(70, 150) as u16;
                } else if let Some(s) = suffix(
                    line,
                    &["set wake word to ", "set the wake word to ", "wake word "],
                ) {
                    if s.len() < 3
                        || s.len() > 40
                        || !s.chars().all(|c| c.is_alphanumeric() || c == ' ')
                    {
                        return Err("Use a short, distinctive wake word".into());
                    }
                    self.data().wake = Some(s.to_owned());
                    self.awake = true;
                } else if let Some(s) =
                    suffix(line, &["set pause to ", "set pause ", "pause length "])
                {
                    self.data().pause_ms = number(s.trim_end_matches(" milliseconds"))
                        .ok_or("Say the pause in milliseconds")?
                        .clamp(300, 3000) as u32;
                } else if let Some(s) = suffix(line, &["set sensitivity to ", "sensitivity "]) {
                    let value = number(s.trim_end_matches(" percent").trim_end_matches('%'))
                        .ok_or("Say sensitivity from zero to one hundred")?
                        .min(100);
                    self.data().threshold = (0.85 - 0.005 * value as f32).clamp(0.35, 0.85);
                } else {
                    return Ok(None);
                }
            }
        }
        self.store.save()?;
        let p = self.profile();
        if volume_changed || line.contains("volume") || matches!(line, "quieter" | "louder") {
            return Ok(Some(Reply::new(
                Card::Volume,
                format!("Volume {} percent.", p.volume),
            )));
        }
        Ok(settings(
            if line.contains("speed")
                || line.contains("faster")
                || line.contains("slower")
                || line == "slow down"
            {
                format!("Speech speed {} percent.", p.speed)
            } else if line.contains("orb") {
                format!("Orb size {}.", p.size)
            } else if line.contains("sensitivity") {
                format!(
                    "Sensitivity {} percent.",
                    ((0.85 - p.threshold) * 200.).round()
                )
            } else if line.contains("pause") {
                format!("Pause {} milliseconds.", p.pause_ms)
            } else {
                "Settings saved.".into()
            },
        ))
    }
    fn records(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let card = |c, s: String| Some(Reply::new(c, s));
        let plain = commands::polite(line);
        if matches!(plain, "clear history" | "clear all history") {
            return Ok(Some(self.review(
                Action::Clear,
                "Stop tasks and clear local chat, recent projects, plans, task and terminal history in all folders? Project files and Mnemosyne memories stay.".into(),
            )));
        }
        if matches!(
            plain,
            "clear tasks"
                | "clear all tasks"
                | "clear my tasks"
                | "clear the tasks"
                | "clear task history"
                | "clear old tasks"
                | "delete all tasks"
                | "delete tasks"
                | "remove all tasks"
                | "remove tasks"
        ) {
            if self.profile().jobs.iter().all(|j| j.role == Role::Talk) {
                return Ok(Some(Reply::new(Card::Task, "There are no tasks to clear.")));
            }
            return Ok(Some(self.review(
                Action::ClearTasks,
                "Stop active tasks and clear task history in this workspace? Chat history, project files, and Mnemosyne memories stay.".into(),
            )));
        }
        if line == "show history" || line.starts_with("search history for ") {
            let q = line.strip_prefix("search history for ").unwrap_or("");
            let text = self
                .profile()
                .history
                .iter()
                .rev()
                .map(|d| {
                    if d.private() {
                        "Private turn hidden.".to_owned()
                    } else {
                        format!("{} — {}", d.request, d.answer)
                    }
                })
                .filter(|t| normal(t).contains(q))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(card(
                Card::Memory,
                if text.is_empty() {
                    "No matching conversation.".into()
                } else {
                    clip(&text, tools::OUTPUT)
                },
            ));
        }
        if let Some(note) = suffix(
            line,
            &[
                "write note ",
                "write a note called ",
                "create note ",
                "create a note called ",
                "update note ",
            ],
        ) {
            let (name, body) = note
                .split_once(" saying ")
                .ok_or("Say write note, a name, then saying and the text.")?;
            let content = raw
                .to_ascii_lowercase()
                .find(" saying ")
                .map(|i| raw[i + 8..].trim())
                .unwrap_or(body);
            self.projects.check()?;
            let edit = Edit::propose(&self.workspace, name.into(), content.into())?;
            let summary = if let Some(old) = &edit.before {
                format!(
                    "Replace {} in {name} with {}?",
                    clip(old, 64),
                    clip(content, 112)
                )
            } else {
                format!("Save note {name} saying {content}?")
            };
            return Ok(Some(self.review(Action::Edit(edit), summary)));
        }
        if line == "undo edit" || line == "undo last edit" {
            let undo = self
                .undo
                .clone()
                .ok_or("No previous note edit in this session")?;
            return Ok(Some(self.review(
                Action::Edit(undo.clone()),
                format!("Restore {} to {}?", undo.name, undo.after),
            )));
        }
        if let Some(name) = suffix(line, &["read note ", "show note "]) {
            self.projects.check()?;
            return Ok(card(
                Card::Note,
                tools::read(&self.workspace, Path::new(&tools::note_name(name)?))?,
            ));
        }
        let root = self.store.dir.join("skills");
        if line == "list skills" || line == "show skills" {
            return Ok(card(Card::Skill, tools::list(&root, Path::new(""))?));
        }
        if let Some(text) = suffix(line, &["use skill ", "run skill ", "show skill "]) {
            let (name, goal) = text
                .split_once(" to ")
                .unwrap_or((text, "Describe the workflow and what it needs."));
            let b = Bundle::load(&root, name)?;
            if line.starts_with("show ") {
                return Ok(card(Card::Skill, clip(&b.content, tools::OUTPUT)));
            }
            if b.content.len() > 2600 {
                return Err(
                    "Skill exceeds this model's local context limit. Split it first.".into(),
                );
            }
            if self.profile().skill_pins.get(&b.name) != Some(&b.hash) {
                let msg = format!(
                    "Review {name}, {} text files, revision {}. Use it as local guidance for {goal}?",
                    b.files,
                    &b.hash[..8]
                );
                return Ok(Some(
                    self.review(Action::Skill(b.name, b.hash, goal.into()), msg),
                ));
            }
            return self.new_job(goal, Role::Agent, None, b.content).map(Some);
        }
        Ok(None)
    }
    pub(crate) fn expecting_request(&self) -> bool {
        self.name_until.is_some_and(|until| Instant::now() <= until)
    }
    fn unfinished_topic(&mut self, line: &str) -> Option<Reply> {
        let line = commands::polite(line);
        let line = line
            .strip_suffix(" lately")
            .or_else(|| line.strip_suffix(" recently"))
            .unwrap_or(line);
        let predicates: &[&str] = match line {
            "what have i been thinking about"
            | "what was i thinking about"
            | "what did i say i was thinking about"
            | "what did i tell you i was thinking about" => &[
                "ive been thinking about ",
                "i have been thinking about ",
                "i was thinking about ",
                "im thinking about ",
                "i am thinking about ",
            ],
            "what have i been reading about" | "what was i reading about" => &[
                "ive been reading about ",
                "i have been reading about ",
                "i was reading about ",
                "im reading about ",
            ],
            "what have i been working on" | "what was i working on" => &[
                "ive been working on ",
                "i have been working on ",
                "i was working on ",
                "im working on ",
            ],
            _ => return None,
        };
        let conversation = self.profile().conversation;
        let answer = self.heard_statements.iter().rev().find_map(|(session, request)| {
            if *session != conversation || request.len() > 340 || request.ends_with('…') {
                return None;
            }
            let request = normal(request);
            let request = request.strip_prefix("actually ").unwrap_or(&request);
            let prefix = predicates.iter().find(|prefix| request.starts_with(**prefix))?;
            let tail = request.strip_prefix(prefix)?;
            let tail = tail
                .strip_suffix(" lately")
                .or_else(|| tail.strip_suffix(" recently"))
                .unwrap_or(tail);
            if tail.is_empty()
                || tail.contains(['.', '!', '?', ':', '"'])
                || tail.split_whitespace().any(|w| {
                    matches!(
                        w,
                        "i" | "we" | "my" | "im" | "ive" | "you" | "your" | "not" | "instead" | "but"
                    )
                })
            {
                return None;
            }
            Some(format!("You mentioned {tail}."))
        });
        answer.map(|answer| {
            self.memory.sources = vec!["You said this in our current conversation.".into()];
            Reply::new(Card::Memory, answer)
        })
    }

    pub fn hear(&mut self, raw: &str) -> Reply {
        let now = Instant::now();
        let continuation =
            if self.profile().require_name && !self.dictating && !self.muted && !self.input_off {
                self.replay_name.follows(
                    &normal(raw),
                    self.store.data.wake.as_deref(),
                    commands::Captured {
                        started: now,
                        ended: now,
                        stream: self.epoch,
                    },
                )
            } else {
                self.replay_name.clear();
                false
            };
        if !self.dictating
            && !continuation
            && !commands::accepts_turn(
                &normal(raw),
                self.profile().wake.as_deref(),
                self.profile().require_name,
            )
        {
            return Reply::quiet();
        }
        let decision = self
            .replay_router
            .get_or_init(|| crate::intent::Router::installed(&self.replay_models))
            .as_ref()
            .filter(|_| !self.dictating && !self.input_off && !self.muted)
            .and_then(|m| m.speech(raw, self.profile().wake.as_deref(), self.awake));
        self.recognized(raw, decision.as_ref(), continuation, now)
    }
    pub(crate) fn recognized(
        &mut self,
        raw: &str,
        decision: Option<&crate::intent::Prediction>,
        continuation: bool,
        ended: Instant,
    ) -> Reply {
        self.receive_transcript(raw, decision, continuation, ended, Some(ended))
    }

    pub(crate) fn receive_transcript(
        &mut self,
        raw: &str,
        decision: Option<&crate::intent::Prediction>,
        continuation: bool,
        ended: Instant,
        clear_start: Option<Instant>,
    ) -> Reply {
        if self.store.requires_reopen() {
            return self.hard_stop();
        }
        let line = normal(raw);
        let addressed = self.name_until.take().is_some();
        // Never join across a state change, a protected prompt, or a review.
        // The decoder checks the onset time, independent of when the UI polls.
        if continuation
            && (!addressed
                || !self.profile().require_name
                || self.muted
                || self.input_off
                || self.dictating
                || self.has_pending()
                || self.providers.connecting())
        {
            return Reply::quiet();
        }
        let wake = self.profile().wake.as_deref();
        if !self.dictating
            && !commands::accepts_turn(&line, wake, self.profile().require_name && !continuation)
        {
            return Reply::quiet();
        }
        if !self.dictating && commands::address(&line, wake) == Some("") {
            if !self.muted && !self.input_off {
                self.awake = true;
                self.name_until = Some(ended + commands::NAME_PAUSE);
            }
            // Leave the card, question, dictation and active work alone.
            return Reply::quiet();
        }
        if !line.is_empty() {
            self.question.take();
            self.on_user_speech_interrupt_capabilities(false);
            if !self.has_pending() && !self.in_compound_step {
                self.step_queue.clear();
                self.compound_prefix.clear();
            }
        }
        if !self.muted && self.awake && !self.dictating && !line.is_empty() {
            self.memory.turn += 1;
        }
        if !line.is_empty() && self.providers.connecting() {
            self.providers.cancel_prompt();
            if matches!(
                line.as_str(),
                "cancel" | "never mind" | "nevermind" | "cancel connection"
            ) {
                self.on_user_speech_end_capabilities();
                return Reply::new(Card::Credential, "Connection cancelled.");
            }
        }
        if !line.is_empty() {
            let control = commands::address(&line, self.profile().wake.as_deref()).unwrap_or(&line);
            if (commands::urgent_stop(control)
                || matches!(
                    control,
                    "cancel" | "never mind" | "nevermind" | "cancel calculation"
                ))
                && let Some(reply) = self.stop_calculation()
            {
                self.on_user_speech_end_capabilities();
                return reply;
            }
            let interrupted = self.interrupt_computer();
            if (self.interrupt_reader() || interrupted)
                && let Err(e) = self.store.save()
            {
                self.on_user_speech_end_capabilities();
                return Reply::error(e);
            }
        }
        if !line.is_empty() && self.projects.busy() {
            self.projects.close();
        }
        if !line.is_empty() && self.picker.busy() {
            self.picker.cancel();
            if matches!(
                line.as_str(),
                "cancel" | "never mind" | "nevermind" | "cancel model change"
            ) {
                self.on_user_speech_end_capabilities();
                return Reply::new(Card::Models, "Cancelled. Your models haven't changed.");
            }
        }
        self.replaying = false;
        let reply = self
            .route(&line, raw, decision, clear_start)
            .unwrap_or_else(Reply::error);
        if !line.is_empty() {
            self.on_user_speech_end_capabilities();
        }
        if !line.is_empty() && !self.replaying && !matches!(reply.card, Card::Project | Card::Error)
        {
            self.projects.close();
        }
        if !line.is_empty()
            && !matches!(reply.view, View::Apps(_))
            && reply.card != Card::Error
            && !self.applications.busy()
        {
            self.applications.dismiss_page();
        }
        if !line.is_empty()
            && !matches!(reply.view, View::Controls(_))
            && reply.card != Card::Error
            && !(reply.card == Card::Task
                && ["click control ", "click number ", "click on control "]
                    .iter()
                    .any(|p| line.contains(p)))
        {
            self.desktop.dismiss_controls();
        }
        if !line.is_empty() && !matches!(reply.view, View::Grid(_)) {
            self.desktop.hide_grid();
        }
        if !self.replaying && !line.is_empty() && !recall::sources_command(&line) {
            self.memory.clear_selection();
        }
        if !self.continuing_request
            && !line.is_empty()
            && reply.card != Card::Error
            && !(reply.text.is_empty() && reply.spoken.is_empty())
        {
            if !sensitive(&reply.text) && !self.providers.contains_key(&reply.text) {
                self.last_spoken_answer = Some(reply.text.clone());
            }
            let control = commands::address(&line, self.profile().wake.as_deref()).unwrap_or(&line);
            if !commands::unspecified_goal(control) {
                self.last_request = Some(raw.to_owned());
            }
        }
        if self.replaying {
            reply
        } else {
            self.keep(reply)
        }
    }

    fn run_compound_clause(&mut self, clause: &str) -> Result<Reply> {
        let prev = self.in_compound_step;
        self.in_compound_step = true;
        let line = normal(clause);
        let decision = self
            .replay_router
            .get_or_init(|| crate::intent::Router::installed(&self.replay_models))
            .as_ref()
            .filter(|_| !self.dictating && !self.input_off && !self.muted)
            .and_then(|m| m.speech(clause, self.profile().wake.as_deref(), self.awake));
        let result = self.route(&line, clause, decision.as_ref(), None);
        self.in_compound_step = prev;
        result
    }

    fn drain_step_queue(&mut self, initial: Reply) -> Result<Reply> {
        if initial.card == Card::Error {
            self.step_queue.clear();
            self.compound_prefix.clear();
            return Ok(initial);
        }
        if self.has_active_work() || self.has_pending() {
            return Ok(initial);
        }
        let mut combined = std::mem::take(&mut self.compound_prefix);
        if !initial.text.trim().is_empty() {
            combined.push(initial.text.trim().to_owned());
        }
        let mut last = initial;
        while !self.has_active_work() && !self.has_pending() {
            let Some(next_clause) = self.step_queue.pop_next() else {
                break;
            };
            match self.run_compound_clause(&next_clause) {
                Ok(reply) => {
                    if reply.card == Card::Error {
                        self.step_queue.clear();
                        self.compound_prefix.clear();
                        return Ok(reply);
                    }
                    if self.has_active_work() || self.has_pending() {
                        self.compound_prefix = combined;
                        return Ok(reply);
                    }
                    if !reply.text.trim().is_empty() {
                        combined.push(reply.text.trim().to_owned());
                    }
                    last = reply;
                }
                Err(err) => {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                    return Err(err);
                }
            }
        }
        if combined.len() > 1 {
            Ok(Reply::new(last.card, combined.join(" ")))
        } else {
            Ok(last)
        }
    }

    fn adapter_pdf_sources_command(&mut self, line: &str, raw: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        let file = asked
            .strip_prefix("show the sources in ")
            .or_else(|| asked.strip_prefix("show sources in "))
            .or_else(|| asked.strip_prefix("extract sources from "))?;
        let file = file.trim();
        if !file.to_ascii_lowercase().ends_with(".pdf") {
            return None;
        }
        let orig_file = raw_trailing_file(raw, file);
        Some(Reply::new(Card::Voice, self.adapter_pdf_sources(&orig_file)))
    }

    fn adapter_pdf_sources(&self, file: &str) -> String {
        let path = Path::new(file);
        if path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return "The document couldn't be opened.".into();
        }
        let cwd = self.cwd();
        let base = capabilities::relative_cwd(&self.workspace, &cwd);
        let rel = base.join(path);
        let Ok(resolved) = tools::resolve(&self.workspace, &rel) else {
            return "The document couldn't be opened.".into();
        };
        let bytes = match tools::read_limited(&resolved, 8 * 1024 * 1024) {
            Ok(bytes) => bytes,
            Err(_) => return "The document couldn't be opened.".into(),
        };
        let source = crate::adapters::pdf::PdfSourceMeta {
            source_id: sanitize_pdf_source_id(file),
            title: Some(file.to_string()),
            retrieved_at_ms: 0,
            trust: crate::adapters::core::TrustLevel::LocalData,
        };
        let cancel = crate::adapters::core::CancelToken::standalone();
        match crate::adapters::pdf::PdfExtractAdapter::extract_bytes(
            &bytes,
            source,
            &crate::adapters::pdf::PdfExtractOptions::default(),
            &cancel,
            None,
        ) {
            Ok(result) if result.data.citations.is_empty() => {
                if result.spoken.headline.trim().is_empty() {
                    "No sources were found in that PDF.".into()
                } else {
                    result.spoken.headline
                }
            }
            Ok(result) => {
                let mut parts = Vec::new();
                if !result.spoken.headline.trim().is_empty() {
                    parts.push(result.spoken.headline.trim().to_string());
                }
                for citation in result.data.citations.iter().take(4) {
                    let excerpt = citation.excerpt.trim();
                    if excerpt.is_empty() {
                        parts.push(format!("{} page {}.", citation.citation_id, citation.page));
                    } else {
                        parts.push(format!(
                            "{} page {}: {}",
                            citation.citation_id, citation.page, excerpt
                        ));
                    }
                }
                clip_spoken(&parts.join(" "))
            }
            Err(error) => {
                let text = format!("{error:?}");
                if text.to_lowercase().contains("encrypt") {
                    "That PDF is encrypted, so its sources can't be read.".into()
                } else {
                    "The PDF sources couldn't be read.".into()
                }
            }
        }
    }

    fn registry_voice_command(&mut self, line: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        let action = match asked {
            "what can i do here" | "show the tool catalog" | "list the tool catalog" => {
                Some((Some(crate::registry::ListQuery::all()), None, None))
            }
            "list tools" | "show tools" | "what tools are available" => {
                Some((Some(crate::registry::ListQuery::tools()), None, None))
            }
            "what skills are available" | "list registered skills" => {
                Some((Some(crate::registry::ListQuery::skills()), None, None))
            }
            _ => {
                if let Some(target) = asked
                    .strip_prefix("describe tool ")
                    .or_else(|| asked.strip_prefix("describe skill "))
                {
                    Some((None, Some(target.trim()), None))
                } else {
                    asked
                        .strip_prefix("find a tool ")
                        .map(|utterance| (None, None, Some(utterance.trim())))
                }
            }
        }?;
        let skills = self.store.dir.join("skills");
        register_saved_skills(&mut self.tool_registry, &skills);
        let text = match action {
            (Some(query), _, _) => registry_catalog(&self.tool_registry, query),
            (_, Some(target), _) => registry_describe(&self.tool_registry, target),
            (_, _, Some(utterance)) => registry_discover(&self.tool_registry, utterance),
            _ => return None,
        };
        Some(Reply::new(Card::Voice, text))
    }

    fn continuity_command(&mut self, raw: &str) -> Option<Reply> {
        crate::continuity::assistant::parse_command(raw, None)?;
        if self.continuity.is_none() {
            match crate::continuity::assistant::VoiceJobs::open_durable(
                &self.store.dir,
                &self.workspace,
                crate::continuity::backend::BackendConfig::default(),
            ) {
                Ok((jobs, context, _)) => {
                    self.continuity = Some(jobs);
                    self.continuity_context = Some(context);
                }
                Err(_) => {
                    return Some(Reply::new(
                        Card::Voice,
                        "Job continuity isn't available right now.",
                    ));
                }
            }
        }
        let context = self.continuity_context.clone()?;
        let command =
            crate::continuity::assistant::parse_command(raw, context.wake_phrase.as_deref())?;
        let explicit_job_id = match &command {
            crate::continuity::assistant::ContinuityCommand::Interrupt {
                selector: crate::continuity::JobSelector::Explicit(id),
            }
            | crate::continuity::assistant::ContinuityCommand::Cancel {
                selector: crate::continuity::JobSelector::Explicit(id),
            }
            | crate::continuity::assistant::ContinuityCommand::Resume {
                selector: crate::continuity::JobSelector::Explicit(id),
            }
            | crate::continuity::assistant::ContinuityCommand::Status {
                target:
                    crate::continuity::assistant::StatusTarget::Selector(
                        crate::continuity::JobSelector::Explicit(id),
                    ),
            } => Some(*id),
            _ => None,
        };
        let jobs = self.continuity.as_mut()?;
        if jobs.try_dispatch(command, &context).is_err() {
            return Some(Reply::new(
                Card::Voice,
                "Job continuity isn't available right now.",
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match jobs.try_finish() {
                Ok(Some(turn)) => {
                    if let Some(id) = explicit_job_id
                        && turn.target_job.is_none()
                        && turn.reply.card == Card::Error
                        && turn.reply.text.contains("was not found")
                        && self.scheduler_has_job(id.get())
                    {
                        return None;
                    }
                    return Some(turn.reply);
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(2))
                }
                _ => {
                    return Some(Reply::new(
                        Card::Voice,
                        "Job continuity isn't available right now.",
                    ));
                }
            }
        }
    }


    fn office_edit_command(&mut self, line: &str, raw: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        if matches!(asked, "apply the edit" | "confirm the edit") {
            return Some(Reply::new(Card::Voice, self.apply_pending_office_edit()));
        }
        if matches!(asked, "cancel the edit" | "discard the edit") {
            if self.pending_office_edit.take().is_some() {
                return Some(Reply::new(Card::Voice, "The edit was not applied."));
            }
            return Some(Reply::new(Card::Voice, "There is no edit waiting."));
        }
        let rest = asked.strip_prefix("replace ")?;
        let (change, norm_file, used_the_doc) =
            if let Some((c, f)) = rest.rsplit_once(" in the document ") {
                (c, f.trim(), true)
            } else if let Some((c, f)) = rest.rsplit_once(" in ")
                && office_extension(f.trim())
            {
                (c, f.trim(), false)
            } else {
                return None;
            };
        let (norm_old, norm_new) = change.split_once(" with ")?;
        if !office_extension(norm_file) || norm_old.trim().is_empty() {
            return None;
        }
        // Preserve original case and punctuation from `raw` while matching structure on `line`.
        let raw_clean = strip_raw_trailing_polite(raw);
        let (orig_file, orig_old, orig_new) =
            if let Some((_, after_rep)) = find_ascii_ci(raw_clean, "replace ") {
                let tail = &raw_clean[after_rep..];
                let sep = if used_the_doc {
                    " in the document "
                } else {
                    " in "
                };
                if let Some((sep_start, sep_end)) = rfind_ascii_ci(tail, sep) {
                    let raw_change = &tail[..sep_start];
                    let raw_file = tail[sep_end..]
                        .trim()
                        .trim_end_matches(['.', '!', '?', ',', ';'])
                        .trim();
                    if let Some((w_start, w_end)) = find_ascii_ci(raw_change, " with ") {
                        let raw_old = raw_change[..w_start].trim();
                        let raw_new = raw_change[w_end..].trim();
                        if !raw_old.is_empty() && office_extension(raw_file) {
                            (raw_file.to_owned(), raw_old.to_owned(), raw_new.to_owned())
                        } else {
                            (
                                raw_trailing_file(raw_clean, norm_file),
                                norm_old.trim().to_owned(),
                                norm_new.trim().to_owned(),
                            )
                        }
                    } else {
                        (
                            raw_trailing_file(raw_clean, norm_file),
                            norm_old.trim().to_owned(),
                            norm_new.trim().to_owned(),
                        )
                    }
                } else {
                    (
                        raw_trailing_file(raw_clean, norm_file),
                        norm_old.trim().to_owned(),
                        norm_new.trim().to_owned(),
                    )
                }
            } else {
                (
                    raw_trailing_file(raw_clean, norm_file),
                    norm_old.trim().to_owned(),
                    norm_new.trim().to_owned(),
                )
            };
        Some(Reply::new(
            Card::Voice,
            self.propose_spoken_office_edit(&orig_file, &orig_old, &orig_new),
        ))
    }

    fn propose_spoken_office_edit(&mut self, file: &str, old_text: &str, new_text: &str) -> String {
        self.pending_office_edit = None;
        if self.projects.check().is_err() {
            return "The project folder changed. Reopen the project first.".into();
        }
        let path = Path::new(file);
        if path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return "The document couldn't be opened.".into();
        }
        let cwd = self.cwd();
        let base = capabilities::relative_cwd(&self.workspace, &cwd);
        let rel = base.join(path);
        let registry = crate::office::OfficeRegistry::with_builtins();
        let document = match registry.read_file(
            &self.workspace,
            &rel,
            &crate::office::ReadOptions::default(),
        ) {
            Ok(document) => document,
            Err(error) => return office_edit_error(&error),
        };
        let needle = old_text.to_lowercase();
        let mut hits = Vec::new();
        for unit in document.text_units() {
            if unit.text.to_lowercase().contains(&needle) {
                hits.push(unit);
            }
        }
        if hits.is_empty() {
            return format!("I couldn't find {old_text} in that document.");
        }
        if hits.len() > 1 {
            return "That text appears more than once. Name a smaller passage.".into();
        }
        let unit = &hits[0];
        let Some(actual) = find_case_insensitive_span(&unit.text, old_text).map(str::to_string)
        else {
            return format!("I couldn't find {old_text} in that document.");
        };
        let batch = crate::office::EditBatch::single(crate::office::EditOperation::ReplaceSubstring {
            anchor: unit.anchor.clone(),
            old_text: actual,
            new_text: new_text.to_string(),
        });
        match registry.propose_edit(&self.workspace, &rel, &batch) {
            Ok(prepared) => {
                if self.profile().approval_mode != crate::store::ApprovalMode::Confirm {
                    return match registry.apply_edit(
                        &self.workspace,
                        &prepared,
                        &crate::office::ApplyOptions { output_path: None },
                    ) {
                        Ok(receipt) => format!(
                            "Applied the edit to {}.",
                            receipt
                                .written_path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("the document")
                        ),
                        Err(error) if error.code == crate::office::ErrorCode::StaleDocument => {
                            "The document changed, and the original was not replaced.".into()
                        }
                        Err(error) => office_edit_error(&error),
                    };
                }
                let mut parts = Vec::new();
                if prepared.changes.is_empty() {
                    parts.push(prepared.spoken_summary.clone());
                }
                for change in &prepared.changes {
                    parts.push(format!(
                        "Before: {}. After: {}.",
                        change.before.trim().trim_end_matches('.'),
                        change.after.trim().trim_end_matches('.')
                    ));
                }
                parts.push("Say apply the edit to write it, or cancel the edit.".into());
                let reply = parts.join(" ");
                self.pending_office_edit = Some(prepared);
                reply
            }
            Err(error) => office_edit_error(&error),
        }
    }

    fn apply_pending_office_edit(&mut self) -> String {
        if self.projects.check().is_err() {
            self.pending_office_edit = None;
            return "The project folder changed. Reopen the project first.".into();
        }
        let Some(prepared) = self.pending_office_edit.take() else {
            return "There is no edit waiting.".into();
        };
        let registry = crate::office::OfficeRegistry::with_builtins();
        match registry.apply_edit(
            &self.workspace,
            &prepared,
            &crate::office::ApplyOptions { output_path: None },
        ) {
            Ok(receipt) => format!(
                "Applied the edit to {}.",
                receipt
                    .written_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("the document")
            ),
            Err(error) if error.code == crate::office::ErrorCode::StaleDocument => {
                "The document changed, and the original was not replaced.".into()
            }
            Err(error) => office_edit_error(&error),
        }
    }

    fn office_command(&mut self, line: &str, raw: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        if matches!(
            asked,
            "office capabilities"
                | "document capabilities"
                | "what office formats do you support"
                | "what document formats do you support"
                | "supported office formats"
                | "supported document formats"
        ) {
            return Some(Reply::new(Card::Voice, office_capabilities_text()));
        }
        if let Some(query) = asked
            .strip_prefix("search documents for ")
            .or_else(|| asked.strip_prefix("search office documents for "))
        {
            let query = query.trim();
            if query.is_empty() {
                return None;
            }
            return Some(Reply::new(Card::Voice, self.office_workspace_search(query)));
        }
        let raw_clean = strip_raw_trailing_polite(raw);
        if let Some(request) = office_agent_request(asked) {
            let orig_file = find_case_insensitive_span(raw_clean, request.file)
                .map(str::to_owned)
                .unwrap_or_else(|| raw_trailing_file(raw_clean, request.file));
            return Some(Reply::new(
                Card::Voice,
                self.office_reply(OfficeRequest {
                    kind: request.kind,
                    file: &orig_file,
                }),
            ));
        }
        let request = office_request(asked)?;
        let orig_file = find_case_insensitive_span(raw_clean, request.file)
            .map(str::to_owned)
            .unwrap_or_else(|| raw_trailing_file(raw_clean, request.file));
        Some(Reply::new(
            Card::Voice,
            self.office_reply(OfficeRequest {
                kind: request.kind,
                file: &orig_file,
            }),
        ))
    }

    fn office_workspace_search(&self, query: &str) -> String {
        let registry = crate::office::OfficeRegistry::with_builtins();
        let search = crate::office::SearchQuery::substring(query);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cwd = self.cwd();
        let base = capabilities::relative_cwd(&self.workspace, &cwd);
        match registry.search_workspace(&self.workspace, base, &search, &cancel) {
            Ok(report) if report.hits.is_empty() => format!("No matches for {query}."),
            Ok(report) => report
                .hits
                .iter()
                .take(4)
                .map(|hit| {
                    let name = hit.path.display().to_string();
                    if hit.hit.snippet.trim().is_empty() {
                        name
                    } else {
                        format!("{name}: {}", hit.hit.snippet.trim())
                    }
                })
                .collect::<Vec<_>>()
                .join(". "),
            Err(error) => office_error(&error),
        }
    }

    fn office_reply(&self, request: OfficeRequest<'_>) -> String {
        let registry = crate::office::OfficeRegistry::with_builtins();
        let options = crate::office::ReadOptions::default();
        let path = Path::new(request.file);
        if path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return "The document couldn't be opened.".into();
        }
        let cwd = self.cwd();
        let base = capabilities::relative_cwd(&self.workspace, &cwd);
        let rel = base.join(path);
        match request.kind {
            OfficeKind::Read => match registry.read_file(&self.workspace, &rel, &options) {
                Ok(document) => office_read_text(&document),
                Err(error) => office_error(&error),
            },
            OfficeKind::Slide(number) => {
                match registry.read_file(&self.workspace, &rel, &options) {
                    Ok(document) => office_slide_text(&document, number),
                    Err(error) => office_error(&error),
                }
            }
            OfficeKind::Cell(cell) => match registry.read_file(&self.workspace, &rel, &options) {
                Ok(document) => office_cell_text(&document, cell),
                Err(error) => office_error(&error),
            },
            OfficeKind::Find(query) => {
                let search = crate::office::SearchQuery::substring(query);
                match registry.search_file(&self.workspace, &rel, &search) {
                    Ok(report) if report.matches.is_empty() => {
                        format!("No matches for {query}.")
                    }
                    Ok(report) => report
                        .matches
                        .iter()
                        .take(4)
                        .map(|item| {
                            if item.location_label.is_empty() {
                                item.snippet.clone()
                            } else {
                                format!("{}: {}", item.location_label, item.snippet)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(". "),
                    Err(error) => office_error(&error),
                }
            }
        }
    }

    fn ocr_command(&mut self, line: &str, raw: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        let named = if asked == "read the text in this image" {
            None
        } else {
            let name = asked
                .strip_prefix("read the text in ")
                .or_else(|| asked.strip_prefix("read the text from "))
                .or_else(|| asked.strip_prefix("extract text from "))?;
            Some(raw_trailing_file(raw, name.trim()))
        };
        let bytes = match self.ocr_image_bytes(named.as_deref()) {
            Ok(bytes) => bytes,
            Err(message) => return Some(Reply::new(Card::Voice, message)),
        };
        if self.ocr.is_none() {
            self.ocr = crate::ocr::Ocr::new(NoLocalRecognizer).ok();
        }
        let Some(ocr) = self.ocr.as_ref() else {
            return Some(Reply::new(
                Card::Voice,
                "Reading text from images isn't available yet.",
            ));
        };
        let job = match ocr.submit(
            crate::ocr::Access::RequestedNonSensitive,
            &bytes,
            crate::ocr::Config::default(),
        ) {
            Ok(job) => job,
            Err(error) => return Some(Reply::new(Card::Voice, ocr_error(error))),
        };
        match job.wait() {
            Ok(result) if result.text.trim().is_empty() => {
                Some(Reply::new(Card::Voice, "No text was found in the image."))
            }
            Ok(result) => Some(Reply::new(Card::Voice, result.text)),
            Err(error) => Some(Reply::new(Card::Voice, ocr_error(error))),
        }
    }

    fn ocr_image_bytes(&mut self, named: Option<&str>) -> std::result::Result<Vec<u8>, &'static str> {
        if let Some(name) = named {
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".pdf") || lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
                return Err("That kind of image can't be read. I can read PNG and BMP.");
            }
            if !(lower.ends_with(".png") || lower.ends_with(".bmp")) {
                return Err("That kind of image can't be read. I can read PNG and BMP.");
            }
            let rel = Path::new(name);
            if rel.is_absolute()
                || rel.components().any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err("The image couldn't be opened.");
            }
            let cwd = self.cwd();
            let base = capabilities::relative_cwd(&self.workspace, &cwd);
            let resolved =
                tools::resolve(&self.workspace, &base.join(rel)).map_err(|_| "The image couldn't be opened.")?;
            return tools::read_limited(&resolved, 8 * 1024 * 1024)
                .map_err(|_| "The image couldn't be opened.");
        }
        let now_ms = self.clipboard_started.elapsed().as_millis() as u64;
        for entry in self.clipboard_history.entries(now_ms) {
            if entry.policy() == crate::clipboard_history::Policy::Protected {
                continue;
            }
            if let Some(image) = entry.image() {
                return Ok(image.png.to_vec());
            }
        }
        Err("The image couldn't be opened.")
    }

    fn clipboard_history_command(&mut self, line: &str) -> Option<Reply> {
        let asked = commands::polite(line);
        if !matches!(
            asked,
            "what did i copy earlier" | "what did i copy"
        ) {
            return None;
        }
        let now_ms = self.clipboard_started.elapsed().as_millis() as u64;
        let previews: Vec<String> = self
            .clipboard_history
            .entries(now_ms)
            .take(4)
            .map(|entry| {
                if entry.policy() == crate::clipboard_history::Policy::Protected {
                    "That item is private.".into()
                } else {
                    entry.preview()
                }
            })
            .collect();
        if previews.is_empty() {
            return Some(Reply::new(Card::Voice, "There's nothing copied yet."));
        }
        Some(Reply::new(Card::Voice, previews.join(". ")))
    }

    fn route(
        &mut self,
        mut line: &str,
        raw: &str,
        decision: Option<&crate::intent::Prediction>,
        clear_start: Option<Instant>,
    ) -> Result<Reply> {
        if line.is_empty() {
            return Ok(Reply::quiet());
        }
        if raw.len() > 4096 {
            return Err("Please use a shorter phrase.".into());
        }
        if self.input_off {
            return Ok(Reply::quiet());
        }
        if matches!(line, "emergency stop" | "stop everything" | "force stop") {
            return Ok(self.hard_stop());
        }
        let wake = self.profile().wake.clone();
        let prefix = commands::address(line, wake.as_deref());
        let control = prefix.unwrap_or(line);
        if matches!(control, "emergency stop" | "stop everything" | "force stop") && !self.dictating
        {
            return Ok(self.hard_stop());
        }
        if prefix.is_some() && !self.dictating && !self.muted {
            self.awake = true;
        }
        if commands::mute(control) {
            self.dictating = false;
            self.muted = false;
            return Ok(self.toggle());
        }
        if self.dictating && commands::stops_typing(control) {
            self.dictating = false;
            self.desktop.clear();
            return Ok(Reply::new(Card::Voice, "Dictation stopped."));
        }
        if self.dictating && !self.muted {
            if let Err(e) = self.desktop.dictate(raw) {
                self.dictating = false;
                self.desktop.clear();
                return Err(e);
            }
            self.last_dictation = clip(
                format!("{} {}", self.last_dictation, raw.trim()).trim(),
                tools::OUTPUT,
            );
            return Ok(Reply::silent(Card::Voice, "Typing"));
        }
        if commands::unmute(control) {
            self.muted = true;
            self.awake = true;
            return Ok(self.toggle());
        }
        // A fresh spoken command supersedes the conversational response,
        // including an opening waiting on the worker. Agent and terminal
        // jobs continue until the user explicitly stops them.
        if !self.muted && self.awake && !self.running.is_empty() {
            self.stop_chat()?;
        }
        if commands::starts_typing(control) {
            self.desktop.begin_dictation()?;
            self.awake = true;
            self.muted = false;
            if self.data().muted {
                self.data().muted = false;
                self.store.save()?;
            }
            self.dictating = true;
            self.dismiss_review()?;
            self.last_dictation.clear();
            return Ok(Reply::silent(Card::Voice, "Dictating"));
        }
        if commands::settings(control) {
            self.dismiss_review()?;
            return self
                .settings("open settings")?
                .ok_or("Cannot show settings".into());
        }
        if commands::read_back(control) {
            self.muted = false;
            if self.data().muted {
                self.data().muted = false;
                self.store.save()?;
            }
            self.awake = true;
            self.dismiss_review()?;
            return Ok(Reply::new(
                Card::Voice,
                if self.last_dictation.is_empty() {
                    "Nothing dictated this session.".into()
                } else {
                    self.last_dictation.clone()
                },
            ));
        }
        if commands::urgent_stop(control) {
            return Ok(self.stop_focus());
        }
        if self.muted {
            return Ok(Reply::quiet());
        }
        if prefix.is_some() {
            self.awake = true;
            line = control;
        }
        if wake.is_some() && !self.awake {
            return Ok(Reply::quiet());
        }
        let question = if let Some(rest) = prefix {
            strip_wake_from_raw(raw, rest)
        } else {
            raw.trim()
        };
        if sensitive(raw) || self.providers.contains_key(raw) {
            return Ok(Reply::new(
                Card::Credential,
                "Please keep credentials out of speech.",
            ));
        }
        let polite_line = commands::polite(line);
        if self.preview_voice.is_some()
            && !matches!(
                polite_line,
                "keep this voice"
                    | "keep that voice"
                    | "use this voice"
                    | "use that voice"
                    | "save this voice"
                    | "cancel preview"
                    | "stop preview"
                    | "go back to my voice"
                    | "keep my voice"
                    | "show voices"
                    | "list voices"
                    | "change voice"
                    | "change your voice"
                    | "what voices are available"
                    | "cancel"
                    | "never mind"
                    | "nevermind"
            )
            && !line.starts_with("preview ")
            && !line.starts_with("try voice ")
            && !line.starts_with("sample voice ")
        {
            self.preview_voice = None;
        }
        if let Some(reply) = self.navigate(line)? {
            self.replaying = true;
            return Ok(reply);
        }
        if self.has_pending() {
            if let Some(r) = self.stop_reviewed_task(line)? {
                return Ok(r);
            }
            if let Some(r) = self.answer_question(line, raw)? {
                return Ok(r);
            }
            if let Some(r) = self.rename_lesson(line)? {
                return Ok(r);
            }
            if matches!(
                polite_line,
                "cancel" | "never mind" | "nevermind" | "deny" | "no"
            ) {
                self.close_review(
                    Status::Cancelled,
                    "Cancelled before approval. Nothing was run.",
                )?;
                return Ok(Reply::new(Card::Approval, "Cancelled."));
            }
            if approval::parse_approval_setting(line).is_none()
                && (line.starts_with("confirm ") || matches!(line, "approve" | "confirm" | "yes"))
            {
                return self.confirm(line, clear_start);
            }
            if !matches!(
                polite_line,
                "stop"
                    | "stop that"
                    | "stop all tasks"
                    | "cancel everything"
                    | "stop talking"
                    | "stop speaking"
                    | "be quiet"
            ) {
                self.dismiss_review()?;
            }
        }
        if self.awaiting_setup {
            self.awaiting_setup = false;
            self.data().onboarded = true;
            self.store.save()?;
            if matches!(
                line,
                "im ready"
                    | "i am ready"
                    | "ready"
                    | "yes"
                    | "lets go"
                    | "get started"
                    | "skip"
                    | "skip setup"
                    | "hello"
                    | "hi"
                    | "test my voice"
                    | "can you hear me"
            ) {
                return Ok(Reply::new(Card::Welcome, speaker::READY));
            }
        }
        if matches!(
            line,
            "restart setup" | "show setup" | "set up burnos" | "start setup" | "start onboarding"
        ) {
            self.awaiting_setup = true;
            return Ok(Reply::new(Card::Welcome, speaker::SETUP));
        }
        if answers::build_request(commands::polite(line)) {
            return Ok(answers::build_info(crate::platform::build::current()));
        }
        if let Some(reply) = self.voice_health.reply(line, self.profile().require_name) {
            return Ok(reply);
        }
        if matches!(
            line,
            "test my voice" | "test microphone" | "can you hear me"
        ) {
            return Ok(Reply::new(Card::Voice, "I hear you."));
        }
        if matches!(
            line,
            "which operating system am i using"
                | "what operating system am i using"
                | "what operating system is this"
                | "what os am i using"
                | "what platform am i on"
                | "what os is this"
                | "what platform is this"
        ) {
            let os = match std::env::consts::OS {
                "macos" => "macOS",
                "windows" => "Windows",
                other => other,
            };
            return Ok(Reply::new(Card::Caption, format!("You're using {os}.")));
        }
        if matches!(
            line,
            "what are you written in"
                | "what is burnos written in"
                | "what is burn os written in"
                | "what language is burnos written in"
                | "what language are you written in"
        ) {
            return Ok(Reply::new(Card::Caption, "BurnOS 2 is written in Rust."));
        }
        // Literal quoting has its own voice command. Neither the words inside it
        // nor a generated answer may be routed back as another command.
        if let Some(text) = crate::store::mirror::literal(question)
        {
            return Ok(Reply::new(Card::Caption, text));
        }
        if matches!(
            line,
            "mic check"
                | "testing"
                | "test"
                | "test one two"
                | "testing one two three"
                | "testing 123"
                | "testing testing"
        ) {
            return Ok(Reply::new(Card::Voice, "I can hear you."));
        }
        if matches!(line, "cancel everything" | "stop all tasks") {
            return Ok(self.hard_stop());
        }
        if matches!(polite_line, "cancel" | "never mind" | "nevermind") {
            self.stop_chat()?;
            self.projects.close();
            self.memory.interrupt();
            self.bump_speech();
            return Ok(Reply::silent(Card::Caption, "Dismissed."));
        }
        if matches!(polite_line, "stop talking" | "stop speaking" | "be quiet") {
            return self.quiet();
        }
        if approval::parse_approval_setting(line).is_none()
            && (line.starts_with("confirm ") || matches!(line, "approve" | "confirm" | "yes"))
        {
            return self.confirm(line, clear_start);
        }
        if matches!(
            line,
            "quit burnos" | "quit burn os" | "exit burnos" | "exit burn os"
        ) {
            self.quit = true;
            return Ok(self.hard_stop());
        }
        // Resolve session-bound addresses, settings and literal payloads
        // exactly. A name or value can itself sound like an instruction.
        if matches!(
            line,
            "new chat"
                | "start a new chat"
                | "new conversation"
                | "start a new conversation"
                | "reset conversation"
                | "reset the conversation"
                | "start over"
                | "clear context"
        ) {
            self.stop_chat()?;
            self.session.clear();
            self.close_reader();
            self.data().new_conversation()?;
            self.memory.sources.clear();
            self.store.save()?;
            return Ok(Reply::new(
                Card::Caption,
                "Fresh conversation. Your saved memories and history are still here.",
            ));
        }
        if matches!(
            line,
            "who are you" | "what is your name" | "whats your name" | "what are you"
        ) {
            return Ok(Reply::new(
                Card::Welcome,
                "I'm BurnOS, your voice assistant. Ask a question or tell me what you want to work on.",
            ));
        }
        if let Some(reply) = self.folder_command(question)? {
            return Ok(reply);
        }
        if let Some(r) = self.project_command(line)? {
            return Ok(r);
        }
        if let Some(r) = self.provider_command(line)? {
            return Ok(r);
        }
        if self.memory.changing() {
            return Ok(Reply::silent(Card::Memory, "Finishing the memory update…"));
        }
        if let Some(r) = self.saved_skill_command(line, question)? {
            return Ok(r);
        }
        if let Some(reply) = self.voice_preference(line, question)? {
            return Ok(reply);
        }
        if let Some(reply) = self.clipboard_history_command(line) {
            return Ok(reply);
        }
        if let Some(reply) = self.explicit_clipboard_command(line) {
            return Ok(reply);
        }
        if let Some(reply) = self.ocr_command(line, question) {
            return Ok(reply);
        }
        if let Some(reply) = self.office_edit_command(line, question) {
            return Ok(reply);
        }
        if let Some(reply) = self.office_command(line, question) {
            return Ok(reply);
        }
        if let Some(reply) = self.continuity_command(question) {
            return Ok(reply);
        }
        if let Some(reply) = self.registry_voice_command(line) {
            return Ok(reply);
        }
        if let Some(reply) = self.adapter_pdf_sources_command(line, question) {
            return Ok(reply);
        }
        if let Some(reply) = self.approval_setting_command(line)? {
            return Ok(reply);
        }
        if let Some(answer) = self.instant_answer(line) {
            return Ok(answer);
        }
        if let Some(answer) = self.topic_follow_up(line) {
            return Ok(answer);
        }
        if let Some(answer) = self.unfinished_topic(line) {
            return Ok(answer);
        }
        if let Some(answer) = self.name_follow_up(line)? {
            return Ok(answer);
        }
        if let Some(q) = personal::Question::parse(line) {
            return self.ask_personal(q);
        }
        if matches!(
            line,
            "what can i say"
                | "what can you do"
                | "how can you help me"
                | "what are your capabilities"
                | "help"
                | "show commands"
                | "show help"
        ) {
            return Ok(Reply::new(Card::Welcome, decision::INTRO));
        }
        let dismiss_cmd = commands::polite(line);
        if matches!(
            dismiss_cmd,
            "hide that"
                | "dismiss"
                | "close that"
                | "hide it"
                | "close settings"
                | "clear highlights"
                | "hide numbers"
                | "clear the screen labels"
        ) && !(dismiss_cmd == "close that" && self.has_recent_app())
        {
            self.dismiss_ui();
            return Ok(Reply::quiet());
        }
        #[cfg(target_os = "macos")]
        if answers::accessibility_check(commands::polite(line)) {
            return Ok(answers::accessibility_status());
        }
        #[cfg(target_os = "macos")]
        if answers::accessibility_open(commands::polite(line)) {
            return Ok(answers::request_accessibility());
        }
        if let Some(r) = self.settings(line)? {
            return Ok(r);
        }
        if let Some(r) = self.model_command(line)? {
            return Ok(r);
        }
        if crate::speech::script_mismatch(line) {
            return Ok(Reply::new(
                Card::Voice,
                "I didn't catch that. Could you say it again in English?",
            ));
        }
        if matches!(line, "hey whats up" | "hey what s up" | "whats up" | "hows it going") {
            return Ok(Reply::new(Card::Conversation, "Hello! What's up?"));
        }
        if commands::unspecified_goal(line) {
            if let Some(previous) = self.last_request.clone()
                && !self.continuing_request
            {
                self.continuing_request = true;
                let reply = self.hear(&previous);
                self.continuing_request = false;
                return Ok(reply);
            }
            return Ok(Reply::new(Card::Caption, "What would you like me to do?"));
        }
        if let Some(r) = self.past_command(line)? {
            return Ok(r);
        }
        if let Some(r) = self.conversation_command(line)? {
            return Ok(r);
        }
        if let Some(r) = self.memory_command(line, question)? {
            return Ok(r);
        }
        if let Some(r) = self.records(line, question)? {
            return Ok(r);
        }
        if let Some(reply) = self.input_command(line, question)? {
            return Ok(reply);
        }
        if let Some(reply) = self.launch_command(line, question)? {
            return Ok(reply);
        }
        if let Some(reply) = self.terminal_follow_up(line)? {
            return Ok(reply);
        }
        if let Some(reply) = self.process_command(line)? {
            return Ok(reply);
        }
        if let Some(program) = processes::version_request(line) {
            return self.terminal(program);
        }
        let task_line = match line {
            "pick up where we left off" | "resume" | "resume last task" => "resume task",
            "read the result back" => "read the result",
            other => other,
        };
        if let Some(r) = self.board_voice_command(question)? {
            return Ok(r);
        }
        if let Some(r) = self.paperclip_priority_voice_command(question)? {
            return Ok(r);
        }
        if capabilities::has_explicit_schedule_cue(line)
            && let Some(r) = self.scheduler_voice_command(question)?
        {
            return Ok(r);
        }
        if let Some(r) = self.plan_command(line, question)? {
            return Ok(r);
        }
        if let Some(r) = self.tasks(task_line, question)? {
            return Ok(r);
        }
        if let Some(r) = self.teams_voice_command(question)? {
            return Ok(r);
        }
        if let Some(r) = self.paperclip_voice_command(question)? {
            return Ok(r);
        }
        if let Some(r) = self.gateway_voice_command(question)? {
            return Ok(r);
        }
        if let Some(r) = self.scheduler_voice_command(question)? {
            return Ok(r);
        }
        if let Some(r) = self.updater_voice_command(line, question)? {
            return Ok(r);
        }
        if let Some(r) = self.x_search_voice_command(question)? {
            return Ok(r);
        }
        if let Some(r) = self.video_voice_command(question)? {
            return Ok(r);
        }
        if let Some(reply) = self.calculator_request(line)? {
            return Ok(reply);
        }
        if let Some(reply) = self.named_entry(line, question)? {
            return Ok(reply);
        }
        if let Some(r) = self.app_scope_with_raw(line, question)? {
            return Ok(r);
        }
        if let Some(r) = self.project_request(line, question, decision)? {
            return Ok(r);
        }
        let compound_ready = !self.in_compound_step
            && controls::split(commands::polite(line)).1.is_none()
            && decision::ai_dispatch::split_compound_clauses(question).is_some();
        // Names, secrets, choices, task references and named parameters
        // above belong to their owning session. For the rest of the turn,
        // let the local model choose a capability and its speaker-owned
        // arguments before falling back to legacy input forms.
        if !compound_ready
            && let Some(prediction) = decision
            && let Some(answer) = self.decide(prediction, line, question)?
        {
            return Ok(answer);
        }
        if line.starts_with("terminal ")
            || matches!(
                line,
                "terminal"
                    | "open a terminal"
                    | "open terminal"
                    | "open another terminal"
                    | "new terminal"
                    | "start terminal"
                    | "start a terminal"
                    | "close terminal"
                    | "close the terminal"
                    | "switch terminal"
                    | "show terminals"
                    | "list terminals"
            )
            || suffix(
                line,
                &["switch to terminal ", "select terminal ", "use terminal "],
            )
            .is_some()
            || matches!(
                line,
                "list files"
                    | "list the files"
                    | "ls"
                    | "show files"
                    | "dir"
                    | "where am i"
                    | "pwd"
                    | "current directory"
                    | "read the output"
                    | "show output"
                    | "read output"
                    | "run tests"
                    | "run the tests"
                    | "check the build"
                    | "build the project"
                    | "show changes"
            )
            || suffix(
                line,
                &[
                    "git ",
                    "cargo ",
                    "rustc ",
                    "run program ",
                    "cd ",
                    "open folder ",
                    "change directory to ",
                    "change folder to ",
                    "read file ",
                    "show file ",
                    "cat ",
                    "search files for ",
                    "find in files ",
                    "search workspace for ",
                ],
            )
            .is_some()
        {
            return self.terminal(line);
        }
        if let Some(reply) = self.page_control_command(line, question)? {
            return Ok(reply);
        }
        let explicit_control_num = {
            let p = commands::polite(line);
            p.starts_with("click control ")
                || p.starts_with("click on control ")
                || p.starts_with("click number ")
                || p.starts_with("select control ")
                || p.starts_with("choose control ")
        };
        if (!compound_ready || explicit_control_num)
            && let Some(reply) = self.control_command(line, question)?
        {
            return Ok(reply);
        }
        if let Some(reply) = self.browser_command(line, question)? {
            return Ok(reply);
        }
        if let Some(reply) = self.application_command(line)? {
            return Ok(reply);
        }
        if !self.in_compound_step
            && let Some(plan) = decision::ai_dispatch::split_compound_clauses(question)
            && let Some(first) = self.step_queue.enqueue_plan(plan)
        {
            return match self.run_compound_clause(&first) {
                Ok(reply) => self.drain_step_queue(reply),
                Err(err) => {
                    self.step_queue.clear();
                    self.compound_prefix.clear();
                    Err(err)
                }
            };
        }
        self.stop_chat()?;
        if self.in_compound_step
            && decision::ai_dispatch::looks_actionable(question)
            && !decision::ai_dispatch::looks_conversational_or_safe(question)
            && !decision::discussion(line)
        {
            return self.pursue(question);
        }
        self.open_request(decision, question)
    }
}
pub(crate) use crate::privacy::sensitive;
fn suffix<'a>(s: &'a str, options: &[&str]) -> Option<&'a str> {
    options
        .iter()
        .find_map(|p| s.strip_prefix(p))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Backend, Command, Desktop, Proposal, Target},
        store::fixture,
    };
    use std::{cell::RefCell, fs, rc::Rc};
    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Vec<String>>>, Rc<RefCell<u32>>);
    impl Backend for Fake {
        fn focus(&mut self) -> Result<Target> {
            Ok(Target {
                pid: *self.1.borrow() as i32,
                window: "Editor".into(),
                focus: "Text".into(),
                editable: true,
                secure: false,
            })
        }
        fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
            Ok(vec!["Find".into(), "OK".into(), "OK".into()])
        }
        fn dispatch(&mut self, p: &Proposal) -> Result<String> {
            self.0.borrow_mut().push(match &p.command {
                Command::Type(t) => t.clone(),
                other => format!("{other:?}"),
            });
            Ok("Dispatched".into())
        }
    }
    fn open(dir: &Path, fake: Fake) -> Harness {
        Harness::open(dir, dir.join("absent"), None, Desktop::new(fake, false)).unwrap()
    }

    #[test]
    fn spoken_clipboard_history_reports_session_entries_without_reading_the_pasteboard() {
        run(|h, _| {
            h.awake = true;
            let empty = h.hear("what did I copy earlier?");
            assert_eq!(empty.text, "There's nothing copied yet.");
            let now = h.clipboard_started.elapsed().as_millis() as u64;
            h.clipboard_history
                .capture(now, crate::clipboard_history::Policy::LocalOnly, || {
                    vec![crate::clipboard_history::Format::Text("Earlier note".into())]
                })
                .unwrap();
            let found = h.hear("what did I copy earlier?");
            assert!(found.text.contains("Earlier note"), "{}", found.text);
            let protected = h.clipboard_history.capture(
                now,
                crate::clipboard_history::Policy::Protected,
                || vec![crate::clipboard_history::Format::Text("secret".into())],
            );
            assert!(matches!(
                protected,
                Ok(crate::clipboard_history::Recorded::Redacted(_))
            ));
            let again = h.hear("what did I copy earlier?");
            assert!(!again.text.contains("secret"), "{}", again.text);
        });
    }


    #[test]
    fn spoken_image_text_request_reaches_ocr_without_claiming_a_read() {
        run(|h, _| {
            h.awake = true;
            let missing = h.hear("read the text in this image");
            assert_eq!(missing.text, "The image couldn't be opened.");
            let jpeg = h.hear("read the text in photo.jpg");
            assert_eq!(
                jpeg.text,
                "That kind of image can't be read. I can read PNG and BMP."
            );
            fs::write(h.workspace.join("bad.png"), b"not an image").unwrap();
            let bad = h.hear("read the text in bad.png");
            assert_eq!(bad.text, "That kind of image can't be read. I can read PNG and BMP.", "{}", bad.text);
            let png = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 255, 255, 63, 0, 5, 254, 2, 254, 13, 239, 70, 184, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130];
            fs::write(h.workspace.join("one.png"), png).unwrap();
            let valid = h.hear("read the text in one.png");
            assert_eq!(
                valid.text,
                "Reading text from images isn't available yet.",
                "{}",
                valid.text
            );
        });
    }


    #[test]
    fn spoken_office_read_uses_the_local_document_registry() {
        run(|h, _| {
            h.awake = true;
            fs::write(
                h.workspace.join("roadmap.md"),
                "# Release Overview\n\nLocal office reading works.\n",
            )
            .unwrap();
            let read = h.hear("read the document roadmap.md");
            assert!(
                read.text.contains("Local office reading works"),
                "{}",
                read.text
            );
            let found = h.hear("find office reading in the document roadmap.md");
            assert!(found.text.contains("Local office reading works"), "{}", found.text);
            let missing = h.hear("read the document missing.md");
            assert_eq!(missing.text, "The document couldn't be opened.");
        });
    }


    #[test]
    fn spoken_office_agent_phrases_use_the_local_document_registry() {
        run(|h, _| {
            h.awake = true;
            fs::write(
                h.workspace.join("roadmap.md"),
                "# Release Overview\n\nLocal office reading works.\n",
            )
            .unwrap();
            let read = h.hear("read document roadmap.md");
            assert!(
                read.text.contains("Local office reading works"),
                "{}",
                read.text
            );
            let shown = h.hear("show document roadmap.md");
            assert!(
                shown.text.contains("Local office reading works"),
                "{}",
                shown.text
            );
            let inspected = h.hear("inspect document roadmap.md");
            assert!(
                inspected.text.contains("Local office reading works"),
                "{}",
                inspected.text
            );
            let found = h.hear("search document roadmap.md for office reading");
            assert!(
                found.text.contains("Local office reading works"),
                "{}",
                found.text
            );
            let across = h.hear("search documents for office reading");
            assert!(across.text.contains("roadmap.md"), "{}", across.text);
            let caps = h.hear("office capabilities");
            assert!(caps.text.starts_with("Office formats:"), "{}", caps.text);
            let plain = h.hear("read file roadmap.md");
            assert!(
                plain.text.contains("Local office reading works"),
                "{}",
                plain.text
            );
            fs::copy(
                "tests/fixtures/office/docx/handbook.docx",
                h.workspace.join("handbook.docx"),
            )
            .unwrap();
            let office_file = h.hear("read file handbook.docx");
            assert!(
                !office_file.text.is_empty()
                    && office_file.text != "The document couldn't be opened.",
                "{}",
                office_file.text
            );
            assert!(
                !office_file.text.contains("PK"),
                "{}",
                office_file.text
            );
            let kept = h.hear("read the document roadmap.md");
            assert!(
                kept.text.contains("Local office reading works"),
                "{}",
                kept.text
            );
        });
    }

    #[test]
    fn ledger_listing_uses_orchestration_behind_existing_jobs() {
        run(|h, _| {
            h.awake = true;
            let empty = h.hear("list tasks");
            assert_eq!(empty.text, "There are no tasks yet.");
            assert!(h.job_workflows.is_empty());
            h.data().jobs.push(Job::new(1, Role::Agent, "review the notes"));
            let listed = h.hear("list tasks");
            assert_ne!(listed.text, "There are no tasks yet.", "{}", listed.text);
            assert!(h.job_workflows.contains_key(&1));
            let report = h.job_workflows.get(&1).unwrap().status_report();
            assert_eq!(report.total_steps, 1);
            assert_eq!(h.data().jobs.len(), 1);
            assert!(listed.text.contains("Task 1 evidence is not verified."), "{}", listed.text);
            h.data().jobs[0].evidence.push("Read notes.md".into());
            let verified = h.hear("list tasks");
            assert!(verified.text.contains("Task 1 evidence is verified."), "{}", verified.text);
            h.data().jobs[0].evidence = vec!["Read notes.md failed".into()];
            let failed = h.hear("list tasks");
            assert!(failed.text.contains("Task 1 evidence is not verified."), "{}", failed.text);
            h.data().jobs[0].evidence = vec!["Listed the downloads folder".into()];
            let unrelated = h.hear("list tasks");
            assert!(unrelated.text.contains("Task 1 evidence is not verified."), "{}", unrelated.text);
            h.data().jobs[0].evidence = vec!["The notes were not updated".into()];
            let negated = h.hear("list tasks");
            assert!(negated.text.contains("Task 1 evidence is not verified."), "{}", negated.text);
            h.data().jobs[0].evidence = vec!["The notes were never updated".into()];
            let never = h.hear("list tasks");
            assert!(never.text.contains("Task 1 evidence is not verified."), "{}", never.text);
            h.data().jobs[0].evidence = vec!["No notes were updated".into()];
            let none = h.hear("list tasks");
            assert!(none.text.contains("Task 1 evidence is not verified."), "{}", none.text);
            h.data().jobs[0].evidence = vec!["The notes were unchanged".into()];
            let unchanged = h.hear("list tasks");
            assert!(unchanged.text.contains("Task 1 evidence is not verified."), "{}", unchanged.text);
            for line in [
                "The notes didn't update",
                "The notes wasn't updated",
                "The notes weren't updated",
                "The notes isn't updated",
                "The notes hasn't updated",
                "The notes haven't updated",
                "The notes hadn't updated",
                "The notes doesn't update",
                "The notes don't update",
                "The notes won't update",
                "The notes can't update",
                "The notes cannot update",
                "The notes weren\u{2019}t updated",
                "The notes aren't updated",
                "The notes aren\u{2019}t updated",
                "The notes shouldn't update",
                "The notes shouldn\u{2019}t update",
                "The notes wouldn't update",
                "The notes wouldn\u{2019}t update",
                "The notes mustn't update",
                "The notes mustn\u{2019}t update",
                "The notes needn't update",
                "The notes needn\u{2019}t update",
                "The notes couldn't update",
                "The notes couldn\u{2019}t update",
                "The notes mightn't update",
                "The notes mightn\u{2019}t update",
                "The notes shan't update",
                "The notes shan\u{2019}t update",
                "The notes ain't updated",
                "The notes ain\u{2019}t updated",
                "The notes oughtn't update",
                "The notes daren't update",
                "The notes mayn't update",
                "The notes mayn\u{2019}t update",
            ] {
                h.data().jobs[0].evidence = vec![line.into()];
                let contracted = h.hear("list tasks");
                assert!(
                    contracted.text.contains("Task 1 evidence is not verified."),
                    "{line}: {}",
                    contracted.text
                );
            }
            h.data().jobs[0].evidence = vec!["Read notes.md".into()];
            let verified = h.hear("list tasks");
            assert!(verified.text.contains("Task 1 evidence is verified."), "{}", verified.text);
        });
    }

    #[test]
    fn spoken_pdf_sources_use_the_pdf_adapter() {
        run(|h, _| {
            h.awake = true;
            fs::copy(
                "tests/fixtures/office/pdf/handbook.pdf",
                h.workspace.join("handbook.pdf"),
            )
            .unwrap();
            let sources = h.hear("show the sources in handbook.pdf");
            assert!(!sources.text.is_empty(), "{}", sources.text);
            assert_ne!(sources.text, "The document couldn't be opened.");
            assert_ne!(sources.text, "The PDF sources couldn't be read.", "{}", sources.text);
            let memory = h.hear("show sources");
            assert_ne!(memory.text, sources.text);
        });
    }

    #[test]
    fn spoken_registry_catalog_uses_the_voice_access_layer() {
        run(|h, _| {
            h.awake = true;
            let mut catalog = h.hear("what can i do here");
            let mut all_catalog = catalog.text.clone();
            while matches!(catalog.view, View::Page { more: true, .. }) {
                catalog = h.hear("read more");
                all_catalog.push_str(&catalog.text);
            }
            assert!(all_catalog.contains("read"), "{all_catalog}");
            assert!(all_catalog.contains("terminal"), "{all_catalog}");
            assert!(all_catalog.contains("board"), "{all_catalog}");
            assert!(all_catalog.contains("close app"), "{all_catalog}");
            let mut tools = h.hear("list tools");
            let mut all_tools = tools.text.clone();
            while matches!(tools.view, View::Page { more: true, .. }) {
                tools = h.hear("read more");
                all_tools.push_str(&tools.text);
            }
            assert!(all_tools.contains("read"), "{all_tools}");
            assert!(all_tools.contains("write"), "{all_tools}");
            assert!(all_tools.contains("delegate"), "{all_tools}");
            assert!(all_tools.contains("office read"), "{all_tools}");
            assert!(all_tools.contains("web search"), "{all_tools}");
            assert!(all_tools.contains("open app"), "{all_tools}");
            assert!(all_tools.contains("pdf sources"), "{all_tools}");
            let described = h.hear("describe tool read");
            assert!(described.text.to_lowercase().contains("read"), "{}", described.text);
            let skill_dir = h.store.dir.join("skills").join("daily-notes");
            fs::create_dir_all(&skill_dir).unwrap();
            fs::write(
                skill_dir.join("SKILL.md"),
                "---\nname: daily-notes\ndescription: Summarize the daily notes.\n---\nRead the notes.\n",
            )
            .unwrap();
            let registered = h.hear("list registered skills");
            assert!(registered.text.contains("daily notes"), "{}", registered.text);
            let missing = h.hear("describe tool calendar");
            assert_eq!(missing.text, "I couldn't find calendar in the tool catalog.");
            let skills = h.hear("list skills");
            assert_ne!(
                skills.text,
                "No matching tools or skills are available in this scope.",
                "{}",
                skills.text
            );
            let help = h.hear("what can you do");
            assert_ne!(
                help.text,
                "No matching tools or skills are available in this scope.",
                "{}",
                help.text
            );
        });
    }

    #[test]
    fn spoken_durable_job_request_reaches_continuity() {
        run(|h, _| {
            h.awake = true;
            let listed = h.hear("show jobs");
            assert!(!listed.text.is_empty(), "{}", listed.text);
            assert_ne!(listed.text, "Job continuity isn't available right now.");
            let started = h.hear("start a job to count files");
            assert!(!started.text.is_empty(), "{}", started.text);
            let again = h.hear("show jobs");
            assert!(
                again.text.to_lowercase().contains("count files"),
                "{}",
                again.text
            );
        });
    }


    #[test]
    fn spoken_office_edit_is_read_back_before_apply_and_refuses_a_stale_file() {
        run(|h, _| {
            h.awake = true;
            fs::write(
                h.workspace.join("roadmap.md"),
                "# Release Overview\n\nLocal office reading works.\n",
            )
            .unwrap();
            let proposed = h.hear("replace local office reading with spoken office editing in the document roadmap.md");
            assert!(proposed.text.contains("Before:"), "{}", proposed.text);
            assert!(proposed.text.contains("After:"), "{}", proposed.text);
            let before = fs::read_to_string(h.workspace.join("roadmap.md")).unwrap();
            assert!(before.contains("Local office reading works."));
            let applied = h.hear("apply the edit");
            assert!(applied.text.contains("Applied the edit"), "{}", applied.text);
            let after = fs::read_to_string(h.workspace.join("roadmap.md")).unwrap();
            assert!(after.to_lowercase().contains("spoken office editing"), "{}", after);

            let proposed = h.hear("replace spoken office editing with later text in the document roadmap.md");
            assert!(proposed.text.contains("Before:"), "{}", proposed.text);
            fs::write(h.workspace.join("roadmap.md"), "# Changed\n\nspoken office editing\n").unwrap();
            let stale = h.hear("apply the edit");
            assert_eq!(
                stale.text,
                "The document changed, and the original was not replaced."
            );
            let kept = fs::read_to_string(h.workspace.join("roadmap.md")).unwrap();
            assert!(kept.contains("# Changed"), "{}", kept);
        });
    }


    #[test]
    fn spoken_office_edit_refuses_macros_and_tracked_changes() {
        run(|h, _| {
            h.awake = true;
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/docx");
            fs::copy(root.join("macro_ole.docx"), h.workspace.join("macro_ole.docx")).unwrap();
            fs::copy(
                root.join("tracked_changes.docx"),
                h.workspace.join("tracked_changes.docx"),
            )
            .unwrap();
            let macros = h.hear(
                "replace document containing macros with edited text in the document macro_ole.docx",
            );
            assert_eq!(
                macros.text,
                "That document has macros, so it can be read but not edited.",
                "{}",
                macros.text
            );
            let tracked = h.hear(
                "replace approved with rejected in the document tracked_changes.docx",
            );
            assert!(
                tracked.text.contains("tracked changes") || tracked.text.contains("macros"),
                "{}",
                tracked.text
            );
        });
    }

    fn run(f: impl FnOnce(&mut Harness, Fake)) {
        let dir = fixture();
        let fake = Fake::default();
        let mut h = open(&dir, fake.clone());
        f(&mut h, fake);
        drop(h);
        fs::remove_dir_all(dir).unwrap()
    }
    fn wait(h: &mut Harness) {
        let start = Instant::now();
        while h.busy() {
            h.poll();
            assert!(start.elapsed() < Duration::from_secs(6));
            std::thread::sleep(Duration::from_millis(2))
        }
    }
    #[test]
    fn greeting_loop_and_new_chat_keep_the_archive_but_reset_the_prompt() {
        run(|h, _| {
            for (q, a) in [
                ("hello", "Hello! What's up?"),
                ("How are you?", "Hello, what’s up?"),
                ("Hi.", "Hello! What's up?"),
            ] {
                h.data().remember_turn(Dialogue {
                    request: q.into(),
                    answer: a.into(),
                    ..Default::default()
                });
            }
            assert!(h.profile().recent_chat().is_empty());
            h.data().remember_turn(Dialogue {
                request: "My name is Jules".into(),
                answer: "Nice to meet you.".into(),
                ..Default::default()
            });
            assert_eq!(h.profile().recent_chat().len(), 1);
            assert_eq!(
                h.hear("What is my name?").text,
                "You told me, “My name is Jules.”"
            );
            h.hear("remember that the garden is green");
            let count = h.profile().facts.len();
            assert_eq!(h.hear("Start a new conversation.").card, Card::Caption);
            assert_eq!(h.profile().history.len(), 4);
            assert!(h.profile().recent_chat().is_empty());
            assert_eq!(h.profile().facts.len(), count);
            assert!(h.hear("What is my name?").text.contains("don't know"));
            assert!(h.hear("Show history").text.contains("Jules"));
            for i in 0..20 {
                h.data().remember_turn(Dialogue {
                    request: format!("q{i}"),
                    answer: format!("reply {i}"),
                    ..Default::default()
                });
            }
            assert_eq!(h.profile().history.len(), 16);
            assert_eq!(h.profile().chat_start, 0);
            assert_eq!(h.profile().recent_chat().last().unwrap().request, "q19");
        });
    }

    #[test]
    fn an_explicit_quotation_is_verbatim_and_cannot_run_as_a_command() {
        run(|h, _| {
            let before = h.profile().jobs.len();
            let r = h.hear("Repeat after me, open Discord.");
            assert_eq!(r.spoken, "open Discord.");
            assert!(!h.busy() && !h.has_pending());
            assert_eq!(
                h.hear("Say exactly: stop everything!").spoken,
                "stop everything!"
            );
            assert_eq!(h.hear("Testing one two three.").spoken, "I can hear you.");
            assert_eq!(before, h.profile().jobs.len());
        });
    }

    #[test]
    fn only_complete_chat_enters_history_and_readback() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.enable_early_speech();
            h.hear("Tell me about Mars");
            let job = h.profile().jobs.last().unwrap();
            let (id, attempt) = (job.id, job.run);
            let first = "Mars is a planet.";
            let r = h
                .apply_event(Event::Opening(id, attempt, first.into()))
                .unwrap()
                .unwrap();
            assert_eq!(h.keep(r).delivery, speaker::Delivery::Opening(id, attempt));
            assert!(h.profile().history.is_empty());
            let text = "Mars is a planet. It has two moons.";
            let r = h
                .apply_event(Event::Done {
                    style: Default::default(),
                    cited: Vec::new(),
                    id,
                    run: attempt,
                    success: true,
                    answer: text.into(),
                    trace: vec![],
                })
                .unwrap()
                .unwrap();
            assert_eq!(h.keep(r).delivery, speaker::Delivery::Finish(id, attempt));
            assert!(
                h.apply_event(Event::Opening(id, attempt, first.into()))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(h.profile().history.len(), 1);
            assert_eq!(h.profile().history[0].answer, text);
            let replay = h.hear("Repeat that");
            assert_eq!(replay.spoken, text);
            assert_eq!(replay.delivery, speaker::Delivery::Whole);
        })
    }

    #[test]
    fn a_setting_interrupts_an_opening_without_stopping_the_agent() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.enable_early_speech();
            h.new_job("Review the notes", Role::Agent, None, String::new())
                .unwrap();
            let worker = h.profile().jobs.last().unwrap().id;
            h.hear("Tell a story about a planet");
            let job = h.profile().jobs.last().unwrap();
            let (id, attempt) = (job.id, job.run);
            assert_eq!(h.hear("Open settings").card, Card::Settings);
            assert_eq!(
                h.select(Some(worker), false).unwrap().status,
                Status::Running
            );
            assert_eq!(h.select(Some(id), false).unwrap().status, Status::Cancelled);
            assert!(
                h.apply_event(Event::Opening(id, attempt, "Mars is red.".into()))
                    .unwrap()
                    .is_none()
            );
            assert!(h.profile().history.is_empty());
        })
    }

    #[test]
    fn stop_talking_cancels_the_pending_reply_before_it_can_be_heard() {
        run(|h, _| {
            h.hear("What does a compiler do?");
            let id = h.profile().jobs.last().unwrap().id;
            h.hear("stop talking");
            assert!(!h.busy());
            assert_eq!(h.select(Some(id), false).unwrap().status, Status::Cancelled);
            assert!(
                h.apply_event(Event::Done {
                    style: Default::default(),
                    cited: Vec::new(),
                    id,
                    run: 1,
                    success: true,
                    answer: "late".into(),
                    trace: vec![]
                })
                .unwrap()
                .is_none()
            );
            assert!(h.profile().history.is_empty());
        })
    }

    #[test]
    fn app_and_platform_facts_do_not_depend_on_a_model() {
        run(|h, _| {
            let answer = h.hear("Which operating system am I using?");
            assert!(answer.text.to_lowercase().contains(std::env::consts::OS));
            assert!(h.hear("What are you written in?").text.contains("Rust"));
            assert!(!h.busy() && h.profile().jobs.is_empty());
        });
    }

    #[test]
    fn dictation_is_literal_and_muted_input_is_discarded() {
        run(|h, f| {
            h.hear("start transcription");
            for s in ["Open settings", "stop task one", "remember that x"] {
                h.hear(s);
            }
            assert_eq!(f.0.borrow().len(), 3);
            assert!(h.profile().facts.is_empty());
            h.toggle();
            h.hear("this should never be typed");
            assert_eq!(f.0.borrow().len(), 3);
            h.toggle();
            h.hear("typing resumed");
            assert_eq!(f.0.borrow().len(), 4);
            h.hear("mute");
            h.hear("unmute");
            assert!(!h.dictating);
            h.hear("do not start dictation");
            assert!(!h.dictating);
        })
    }
    #[test]
    fn approval_consumed_once_and_bound_to_target() {
        run(|h, f| {
            assert!(matches!(h.hear("click OK").view, View::Controls(_)));
            assert!(!h.has_pending());
            assert_eq!(h.hear("click Find").card, Card::Approval);
            let token = h.pending.as_ref().unwrap().words.clone();
            *f.1.borrow_mut() = 2;
            assert_eq!(h.hear(&token).card, Card::Error);
            assert!(f.0.borrow().is_empty());
            h.hear("click Find");
            let token = h.pending.as_ref().unwrap().words.clone();
            assert_eq!(h.hear(&token).card, Card::Desktop);
            h.hear(&token);
            assert_eq!(f.0.borrow().len(), 1);
            h.hear("type hello");
            h.pending.as_mut().unwrap().expires = Instant::now() - Duration::from_secs(1);
            let token = h.pending.as_ref().unwrap().words.clone();
            h.hear(&token);
            assert_eq!(f.0.borrow().len(), 1)
        })
    }
    #[test]
    fn wake_gate_and_no_model_needed_for_settings() {
        run(|h, _| {
            h.hear("set wake word to Aurora");
            h.hear("go to sleep");
            h.hear("Remember that this is a test.");
            assert!(h.profile().facts.is_empty());
            h.hear("Aurora, open settings");
            assert!(h.awake);
            assert_eq!(h.hear("set volume to fifty").card, Card::Volume);
            assert_eq!(h.profile().volume, 50);
            assert_eq!(h.hear("my api key is fictional").card, Card::Credential);
            assert!(h.profile().jobs.is_empty())
        })
    }
    #[test]
    fn cancellation_and_steering_reject_stale_results() {
        run(|h, _| {
            h.hear("start a subagent to list files");
            assert!(h.busy());
            h.hear("tell task one to count files");
            let stale = Event::Done {
                style: Default::default(),
                cited: Vec::new(),
                id: 1,
                run: 1,
                success: true,
                answer: "stale".into(),
                trace: vec![],
            };
            assert!(h.apply_event(stale).unwrap().is_none());
            wait(h);
            assert!(h.hear("read task one").text.contains("0 visible files"));
            h.hear("start a subagent to count files");
            h.hear("stop task two");
            wait(h);
            h.poll();
            assert_eq!(h.profile().jobs[1].status, Status::Cancelled);
            h.hear("pick up where we left off");
            wait(h);
            assert_eq!(h.profile().jobs[1].status, Status::Finished);
            h.hear("start an agent to count files");
            h.hard_stop();
            h.poll();
            assert!(!h.busy());
            assert_eq!(h.profile().jobs[2].status, Status::Cancelled);
        })
    }
    #[test]
    fn terminal_and_agent_voice_loop() {
        run(|h, _| {
            h.hear("Open a terminal.");
            h.hear("open another terminal");
            h.hear("new terminal");
            h.hear("switch to terminal one");
            assert_eq!(h.profile().current, Some(1));
            assert_eq!(
                h.hear("write note sample saying Two red balloons").card,
                Card::Approval
            );
            assert!(!h.workspace.join("sample.md").exists());
            let words = h.pending.as_ref().unwrap().words.clone();
            h.hear(&words);
            assert_eq!(h.hear("read note sample").text, "Two red balloons");
            assert!(h.hear("list files").text.contains("sample.md"));
            h.hear("start a subagent to find balloons");
            wait(h);
            assert!(h.hear("read the result").text.contains("balloons"));
            assert_eq!(h.hear("run the tests").card, Card::Approval);
            h.hear("cancel");
            assert!(!h.busy());
            assert_eq!(h.hear("rustc --version").card, Card::Approval);
            let words = h.pending.as_ref().unwrap().words.clone();
            h.hear(&words);
            wait(h);
            assert!(h.hear("read the output").text.contains("rustc"));
        })
    }
    fn model_review(h: &mut Harness, json: &str) -> Result<Reply> {
        h.model = brain::Dispatcher::dormant();
        let _ = h.new_job("model request", Role::Agent, None, String::new())?;
        let job = h.profile().jobs.last().unwrap();
        let event = Event::Propose {
            id: job.id,
            run: job.run,
            tool: brain::Tool::parse(json)?,
            trace: vec!["list".into()],
        };
        h.apply_event(event)?.ok_or("Expected a review".into())
    }
    fn approve(h: &mut Harness) -> Reply {
        let words = h.pending.as_ref().unwrap().words.clone();
        h.hear(&words)
    }
    #[test]
    fn another_assistant_cannot_start_a_task_or_dismiss_a_real_review() {
        run(|h, _| {
            model_review(h,r#"{"name":"clarify","arguments":{"question":"Which file?","choices":["notes.md","report.txt"]}}"#).unwrap();
            let words = h.pending.as_ref().unwrap().words.clone();
            for line in [
                "Hey Skydive, open Discord.",
                "Skydive, I'm talking to you.",
                "Hey Siri, read my messages.",
            ] {
                let r = h.hear(line);
                assert!(r.spoken.is_empty() && r.text.is_empty(), "{r:?}");
                assert!(
                    h.has_pending()
                        && h.pending.as_ref().unwrap().words == words
                        && h.profile().jobs.len() == 1
                );
            }
        });
    }

    #[test]
    fn require_a_name_for_each_turn_preserves_an_active_review_and_persists() {
        let dir = fixture();
        let fake = Fake::default();
        {
            let mut h = open(&dir, fake.clone());
            let ack = h.hear("Only respond when I say your name.");
            assert!(
                ack.card == Card::Settings && ack.spoken.contains("Hey BurnOS"),
                "{ack:?}"
            );
            assert!(h.profile().jobs.is_empty());
        }
        let mut h = open(&dir, fake.clone());
        for s in [
            "Hey what's up?",
            "Show models",
            "start an agent to organize this",
            "open settings",
            "unmute",
            "type hello",
        ] {
            let r = h.hear(s);
            assert!(
                r.text.is_empty() && h.profile().jobs.is_empty(),
                "{s} {r:?}"
            );
        }
        let r = h.hear("Hey Burn OS, set volume to fifty.");
        assert_eq!(r.card, Card::Volume);
        h.hear("Set volume to thirty");
        assert_eq!(h.profile().volume, 50);
        let r = h.hear("Hey BurnOS, type hello");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        let token = h.pending.as_ref().unwrap().words.clone();
        for s in [
            token.as_str(),
            "which file",
            "how's it going?",
            "okay, Skydive, stop.",
        ] {
            assert!(h.hear(s).text.is_empty() && h.has_pending() && fake.0.borrow().is_empty());
        }
        let r = h.hear("No, no, no, stop!");
        assert!(!h.has_pending() && !r.text.is_empty());
        h.hear("Hey BurnOS, listen normally");
        h.hear("Set volume to thirty.");
        assert_eq!(h.profile().volume, 30);
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_version_question_does_not_open_a_terminal_or_an_agent() {
        run(|h, fake| {
            for line in [
                "What build are you?",
                "What version of Burn OS am I running?",
                "Hey BurnOS, show build info",
            ] {
                let r = h.hear(line);
                assert_eq!(r.card, Card::Caption, "{line}: {r:?}");
                assert!(
                    matches!(r.view, View::Facts { .. })
                        && r.text.contains(env!("CARGO_PKG_VERSION"))
                );
            }
            assert!(h.profile().jobs.is_empty() && fake.0.borrow().is_empty());
        });
    }

    #[test]
    fn voice_report_respects_name_mode_and_does_not_start_a_task() {
        run(|h, fake| {
            h.hear("Only respond when I say your name");
            assert!(h.hear("show voice diagnostics").text.is_empty());
            let report = h.hear("Hey BurnOS, show voice diagnostics.");
            assert!(
                matches!(
                    report.view,
                    View::VoiceReport {
                        name_required: true,
                        ..
                    }
                ),
                "{report:?}"
            );
            assert!(report.spoken.contains("previous voice timing"));
            let clear = h.hear("BurnOS, clear voice diagnostics.");
            assert_eq!(clear.text, "Voice diagnostics cleared.");
            assert!(h.profile().require_name);
            assert!(!h.has_pending() && h.profile().jobs.is_empty() && fake.0.borrow().is_empty());
        });
    }

    #[test]
    fn short_address_pause_is_quiet_and_consumed_once() {
        run(|h, _| {
            h.hear("Only respond when I say your name");
            for name in ["BurnOS.", "Burn OS!", "Hey BurnOS,", "Hey Burn OS."] {
                let cue = h.hear(name);
                assert!(cue.text.is_empty() && cue.spoken.is_empty() && h.expecting_request());
                let ack = h.hear("Only respond when I say your name.");
                assert_eq!(ack.card, Card::Settings, "{name} {ack:?}");
                assert!(h.profile().require_name && !h.expecting_request());
                assert!(h.hear("open settings").text.is_empty());
            }
            assert_eq!(h.hear("BurnOS, open settings").card, Card::Settings);
            assert!(h.hear("BurnOSTest, open settings").text.is_empty());
            h.hear("BurnOS");
            assert_eq!(h.hear("open settings").card, Card::Settings);
            assert!(h.hear("open settings").text.is_empty());
            h.hear("Hey BurnOS");
            assert!(h.hear("Hey Skydive, open settings").text.is_empty());
            assert!(h.hear("open settings").text.is_empty());
            assert!(
                h.hear("Hey BurnOS, Hey Skydive, open settings")
                    .text
                    .is_empty()
            );
            h.hear("Hey BurnOS");
            h.hard_stop();
            assert!(h.hear("open settings").text.is_empty());
            h.hear("BurnOS");
            assert_eq!(h.hear("Listen normally").card, Card::Settings);
            assert!(!h.profile().require_name);
            assert_eq!(h.hear("open settings").card, Card::Settings);
            assert!(h.profile().jobs.is_empty());
        })
    }

    #[test]
    fn short_address_pause_never_confirms_a_review() {
        run(|h, fake| {
            h.hear("Only respond when I say your name");
            assert_eq!(h.hear("BurnOS, type hello").card, Card::Approval);
            let token = h.pending.as_ref().unwrap().words.clone();
            for word in [token.as_str(), "confirm", "approve", "yes", "cancel"] {
                h.hear("BurnOS");
                let r = h.hear(word);
                assert!(
                    r.text.is_empty() && h.has_pending() && fake.0.borrow().is_empty(),
                    "{r:?}"
                );
            }
            h.hear("BurnOS");
            let r = h.hear("No, no, no, stop!");
            assert!(!h.has_pending() && !r.text.is_empty());
            h.hear("Hey BurnOS, set wake word to Aurora");
            h.hear("BurnOS");
            assert!(h.hear("show settings").text.is_empty());
            h.hear("Aurora");
            assert_eq!(h.hear("show settings").card, Card::Settings);
        })
    }

    #[test]
    fn short_address_pause_uses_capture_onset_and_same_stream() {
        use commands::{Captured, NameWindow};
        let t = Instant::now();
        let name = Captured {
            started: t,
            ended: t + Duration::from_secs(1),
            stream: 9,
        };
        let mut window = NameWindow::default();
        for (gap, stream, expected) in [
            (2000, 9, true),
            (2750, 9, true),
            (2751, 9, false),
            (1200, 10, false),
        ] {
            assert!(!window.follows("burnos", None, name));
            let request = Captured {
                started: name.ended + Duration::from_millis(gap),
                ended: name.ended + Duration::from_secs(12),
                stream,
            };
            assert_eq!(window.follows("open settings", None, request), expected);
            assert!(!window.follows("open settings", None, request));
        }
    }

    #[test]
    fn voice_checks_do_not_wait_for_a_chat_job_or_memory_server() {
        run(|h, _| {
            h.hear("Only respond when I say your name");
            assert_eq!(h.hear("What time is it?"), Reply::quiet());
            let time = h.hear("BurnOS, what time is it?");
            assert!(
                time.text.contains(':') && !time.spoken.is_empty(),
                "{time:?}"
            );
            assert_eq!(
                h.hear("BurnOS, what is five plus three?").spoken,
                "That’s 8."
            );
            assert_eq!(h.hear("Hey Burn OS, what is 2 + 2?").spoken, "That’s 4.");
            let remember = h.hear("Hey BurnOS, remember the word maple for my next question.");
            assert_eq!(remember.card, Card::Memory);
            assert!(remember.spoken.contains("maple"));
            assert_eq!(h.hear("what word did I say?"), Reply::quiet());
            assert_eq!(h.hear("BurnOS."), Reply::quiet());
            assert_eq!(
                h.hear("What word did I ask you to remember?").spoken,
                "The word was “maple”."
            );
            assert!(h.next_word.is_none());
            assert!(
                h.profile().jobs.is_empty()
                    && h.profile().facts.is_empty()
                    && h.profile().history.is_empty()
            );
            h.hear("BurnOS, remember the word oak for my next question.");
            h.hard_stop();
            assert!(h.next_word.is_none());
        })
    }

    #[test]
    fn recover_from_name_only_mode_even_while_muted() {
        run(|h, _| {
            h.hear("only respond when I say your name");
            h.toggle();
            let recovered = h.open_conversation().unwrap();
            assert!(h.muted && h.profile().muted && recovered.spoken.is_empty());
            assert!(!h.profile().require_name);
            assert!(h.hear("what time is it?").text.is_empty());
            h.toggle();
            assert!(h.hear("what time is it?").text.contains(':'));
        })
    }

    #[test]
    fn named_entry_reviews_just_the_payload_and_rechecks_focus() -> Result<()> {
        use crate::platform::applications::{Outcome, Request, Running};
        use std::sync::atomic::AtomicBool;
        fn textedit(req: Request, _: &AtomicBool) -> Result<Outcome> {
            assert!(matches!(req, Request::Foreground));
            Ok(Outcome::Front(Running {
                pid: 712,
                born: 20,
                label: "TextEdit".into(),
                image: "/System/Applications/TextEdit.app".into(),
                #[cfg(windows)]
                window: 7,
            }))
        }
        let dir = crate::store::fixture();
        let fake = Fake::default();
        *fake.1.borrow_mut() = 712;
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(fake.clone(), false).with_launcher(textedit),
        )?;
        h.hear("Only respond when I say your name");
        let prompt = "Hey BurnOS, type the word test in TextEdit";
        let r = h.hear(prompt);
        assert_eq!(r.card, Card::Approval, "{r:?}");
        assert!(r.text.contains("“test”") && r.text.contains("TextEdit"));
        let approve = format!("BurnOS, {}", h.pending.as_ref().unwrap().words);
        assert!(fake.0.borrow().is_empty());
        *fake.1.borrow_mut() += 1;
        assert_eq!(h.hear(&approve).card, Card::Error);
        assert!(fake.0.borrow().is_empty() && !h.has_pending());
        *fake.1.borrow_mut() = 712;
        let r = h.hear("Hey BurnOS, type the word test in text edit.");
        assert_eq!(r.card, Card::Approval);
        let approve = format!("BurnOS, {}", h.pending.as_ref().unwrap().words);
        assert_eq!(h.hear(&approve).card, Card::Desktop);
        assert_eq!(*fake.0.borrow(), ["test"]);
        assert_eq!(
            h.hear("Hey BurnOS, type test in Notepad.").card,
            Card::Error
        );
        assert!(h.profile().jobs.is_empty() && !h.has_pending());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn custom_name_survives_turn_gating() {
        run(|h, _| {
            h.hear("set wake word to Aurora");
            let ack = h.hear("Require the wake word every time");
            assert!(
                ack.card == Card::Settings && ack.spoken.to_lowercase().contains("aurora"),
                "{ack:?}"
            );
            assert!(h.hear("Hey BurnOS, show settings").text.is_empty());
            assert_eq!(h.hear("Aurora, show settings").card, Card::Settings);
            assert!(h.hear("show settings").text.is_empty());
            assert_eq!(h.hear("Aurora, disable wake word").card, Card::Settings);
            assert_eq!(h.hear("show settings").card, Card::Settings);
        });
    }

    #[test]
    fn unclear_speech_never_commissions_a_worker() {
        for utterance in [
            "Can you do that for me?",
            "Could you do it?",
            "Хей, гуд морнинг.",
            "Use agent модель ту.",
        ] {
            run(|h, _| {
                let reply = h.hear(utterance);
                assert!(
                    h.profile().jobs.is_empty() && !h.has_pending(),
                    "{utterance} {reply:?}"
                );
                assert!(
                    !reply.spoken.is_empty() && reply.card != Card::Error,
                    "{reply:?}"
                );
            });
        }
    }

    #[test]
    fn a_question_explains_which_goal_is_waiting() {
        run(|h, _| {
            let r=model_review(h,r#"{"name":"clarify","arguments":{"question":"Which file?","choices":["notes.md","report.txt"]}}"#).unwrap();
            assert!(r.text.contains("model request"), "{r:?}");
            assert!(
                matches!(r.view, View::Question{goal:Some(goal),..} if goal.contains("model request"))
            );
        });
    }

    #[test]
    fn older_paused_tasks_without_a_supported_goal_are_never_replayed() {
        run(|h, _| {
            for (id, goal) in [
                (11, "Can you do that for me?"),
                (12, "Use agent модель ту."),
                (13, "Хей, гуд морнинг."),
            ] {
                let mut task = Job::new(id, Role::Agent, goal);
                task.goal_driven = true;
                task.run = 1;
                task.result = "Review closed. Resume the task for a fresh review.".into();
                h.data().jobs.push(task);
                for command in [
                    format!("Show task {id}"),
                    format!("Resume task {id}"),
                    "Retry task".into(),
                ] {
                    let r = h.hear(&command);
                    assert!(
                        r.text.contains("clear goal") && !r.text.contains("fresh review"),
                        "{command}: {r:?}"
                    );
                    assert!(!h.busy() && !h.has_pending());
                    let saved = h.profile().jobs.last().unwrap();
                    assert!(saved.status == Status::Paused && saved.run == 1 && saved.goal == goal);
                }
            }
        });
    }

    #[test]
    fn urgent_stop_during_review_is_not_a_new_goal_or_an_answer() {
        run(|h, _| {
            model_review(h,r#"{"name":"clarify","arguments":{"question":"Which file?","choices":["notes.md","report.txt"]}}"#).unwrap();
            let r = h.hear("No, no, no, stop!");
            assert!(
                !h.has_pending()
                    && h.profile().jobs.len() == 1
                    && h.profile().jobs[0].status == Status::Cancelled,
                "{r:?}"
            );
            assert!(
                r.text.to_lowercase().contains("stop") || r.text.to_lowercase().contains("cancel")
            );
            assert!(h.profile().jobs[0].answers.is_empty());
        });
    }

    #[test]
    fn app_lifecycle_requests_never_turn_into_a_chat_confirmation() {
        for utterance in [
            "Close Activity Monitor.",
            "Close it.",
            "What app is frontmost?",
            "What's the active app?",
            "Which application is in front?",
        ] {
            run(|h, _| {
                let r = h.hear(utterance);
                assert!(
                    h.profile().jobs.is_empty() && !h.talking(),
                    "{utterance} {r:?}"
                );
            });
        }
    }

    #[test]
    fn clarify_is_one_attempt_of_one_job_and_a_choice_is_never_approval() {
        run(|h, _| {
            let r=model_review(h,r#"{"name":"clarify","arguments":{"question":"Which file?","choices":["notes.md","report.txt"]}}"#).unwrap();
            assert!(matches!(r.view, View::Question { .. }));
            assert!(!r.spoken.contains("confirm"));
            assert!(h.pending.as_ref().unwrap().words.is_empty());
            assert_eq!(h.hear("repeat the question"), r);
            assert_eq!(h.hear("yes"), r);
            assert_eq!(h.hear("option six").card, Card::Error);
            assert!(h.hear("option two").text.contains("Continuing task 1"));
            let job = &h.profile().jobs[0];
            assert_eq!(job.run, 2);
            assert_eq!(job.answers[0].1, "report.txt");
            assert!(!h.has_pending());
            assert!(
                h.apply_event(Event::Propose {
                    id: 1,
                    run: 1,
                    tool: brain::Tool::Delegate {
                        goal: "count files".into()
                    },
                    trace: vec![]
                })
                .unwrap()
                .is_none()
            );
            assert!(!h.has_pending());
            h.hard_stop();
            assert!(
                model_review(
                    h,
                    r#"{"tool":"clarify","question":"What is your password?"}"#
                )
                .is_err()
            );
        })
    }
    #[test]
    fn clarify_folder_name_then_create_only_after_review() {
        run(|h, _| {
            let r = h.hear("Can you make a new folder for me?");
            assert!(matches!(r.view, View::Question { .. }), "{r:?}");
            assert_eq!(h.hear("Call it ../Outside.").card, Card::Error);
            let r = h.hear("Call it Acme Clips.");
            assert_eq!(r.card, Card::Approval, "{r:?}");
            let path = h.workspace.join("Acme Clips");
            assert!(!path.exists());
            assert_eq!(approve(h).card, Card::Project);
            assert!(path.is_dir());
            assert_eq!(
                h.hear("Create a folder called Acme Clips.").card,
                Card::Error
            );
            h.hear("Start a local agent to create a folder");
            wait(h);
            assert!(h.has_pending());
            let r = h.hear("Name it Sample.");
            assert_eq!(r.card, Card::Approval);
            h.hear("cancel");
            assert!(!h.workspace.join("Sample").exists());
            assert_eq!(h.profile().jobs.last().unwrap().status, Status::Cancelled);
        })
    }
    #[test]
    fn speech_captured_before_the_preview_cannot_approve_a_new_effect() {
        let dir = fixture();
        let mut h = open(&dir, Fake::default());
        let older = Instant::now() - Duration::from_secs(2);
        model_review(
            &mut h,
            r#"{"tool":"write","path":"draft.md","content":"hi"}"#,
        )
        .unwrap();
        let words = h.pending.as_ref().unwrap().words.clone();
        assert!(!words.is_empty());
        let reply = h.recognized(&words, None, false, older);
        let applied = h.workspace.join("draft.md").exists();
        let status = h.profile().jobs.last().unwrap().status.clone();
        drop(h);
        fs::remove_dir_all(dir).unwrap();
        assert!(
            !applied,
            "pre-preview speech authorized the change: {reply:?}"
        );
        assert_eq!(status, Status::Paused);
    }

    #[test]
    fn cancelling_or_dismissing_a_review_ends_the_old_authority() {
        let dir = fixture();
        let mut h = open(&dir, Fake::default());
        let action = r#"{"tool":"write","path":"draft.md","content":"hi"}"#;
        for (index, line) in [
            "cancel",
            "deny",
            "no",
            "stop",
            "show tasks",
            "open settings",
            "confirm wrong words",
        ]
        .into_iter()
        .enumerate()
        {
            model_review(&mut h, action).unwrap();
            let old = h.pending.as_ref().unwrap().words.clone();
            h.hear(line);
            let task = &h.profile().jobs[index];
            let expected = if index < 4 {
                Status::Cancelled
            } else {
                Status::Paused
            };
            assert_eq!(task.status, expected, "{line}");
            assert!(!task.result.contains("Awaiting review"), "{line}");
            assert!(!h.has_pending());
            h.hear(&old);
            assert!(!h.workspace.join("draft.md").exists());
        }
        model_review(&mut h, action).unwrap();
        h.pending.as_mut().unwrap().expires = Instant::now() - Duration::from_millis(1);
        assert!(h.poll().unwrap().text.contains("expired"));
        assert!(h.profile().jobs.last().unwrap().result.contains("expired"));
        model_review(&mut h, action).unwrap();
        drop(h);
        let mut h = open(&dir, Fake::default());
        let task = h.profile().jobs.last().unwrap();
        assert_eq!(task.status, Status::Paused);
        assert!(!task.result.contains("Awaiting review"));
        assert_eq!(h.hear("confirm").card, Card::Error);
        assert!(!h.workspace.join("draft.md").exists());
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stopping_either_side_of_a_delegation_closes_the_pair() {
        for line in ["stop task one", "cancel task two", "stop everything"] {
            run(|h, _| {
                model_review(h, r#"{"tool":"delegate","goal":"count files"}"#).unwrap();
                approve(h);
                let r = h.hear("resume task one");
                assert_eq!(r.card, Card::Error);
                assert_eq!(h.profile().jobs.len(), 2);
                h.hear(line);
                while h.poll().is_some() {}
                assert!(!h.busy());
                assert_eq!(h.profile().jobs[0].status, Status::Cancelled, "{line}");
                assert_eq!(h.profile().jobs[1].status, Status::Cancelled, "{line}");
                assert!(!h.profile().jobs[0].result.contains("Started task"));
            });
        }
    }

    #[test]
    fn cancelling_a_child_review_is_visible_on_both_tasks() {
        run(|h, _| {
            model_review(h, r#"{"tool":"delegate","goal":"count files"}"#).unwrap();
            approve(h);
            let review = Event::Propose {
                id: 2,
                run: 1,
                tool: brain::Tool::parse(r#"{"tool":"write","path":"draft.md","content":"hi"}"#)
                    .unwrap(),
                trace: Vec::new(),
            };
            assert_eq!(h.apply_event(review).unwrap().unwrap().card, Card::Approval);
            h.hear("cancel");
            while h.poll().is_some() {}
            for task in &h.profile().jobs {
                assert_eq!(task.status, Status::Cancelled);
            }
            assert!(!h.workspace.join("draft.md").exists());
        });
    }
    #[test]
    fn agent_writes_and_revalidates_patch() {
        run(|h, _| {
            let file = h.workspace.join("sample.rs");
            let proposal = model_review(
                h,
                r#"{"tool":"write","path":"sample.rs","content":"fn main() {}"}"#,
            )
            .unwrap();
            assert_eq!(proposal.card, Card::Approval);
            assert!(!file.exists());
            approve(h);
            assert_eq!(fs::read_to_string(&file).unwrap(), "fn main() {}");
            assert_eq!(h.profile().jobs[0].status, Status::Finished);
            let edit = r#"{"tool":"patch","path":"sample.rs","old":"main","new":"run"}"#;
            assert!(model_review(h, edit).unwrap().text.contains("main"));
            fs::write(&file, "fn main() { test() }").unwrap();
            assert_eq!(approve(h).card, Card::Error);
            assert_eq!(fs::read_to_string(&file).unwrap(), "fn main() { test() }");
            model_review(h, edit).unwrap();
            approve(h);
            assert_eq!(fs::read_to_string(&file).unwrap(), "fn run() { test() }");
            assert!(model_review(h, r#"{"tool":"write","path":"../bad","content":"X"}"#).is_err());
        })
    }
    #[test]
    fn agent_program_and_delegation_wait_for_evidence() {
        run(|h, _| {
            let r = model_review(h, r#"{"tool":"terminal","command":"rustc --version"}"#).unwrap();
            assert!(r.text.contains("rustc --version"));
            assert!(!h.busy());
            approve(h);
            assert!(h.busy());
            wait(h);
            assert!(h.profile().jobs[0].result.contains("rustc"));
            assert_eq!(h.profile().jobs[0].status, Status::Finished);
            model_review(h, r#"{"tool":"delegate","goal":"count files"}"#).unwrap();
            approve(h);
            wait(h);
            assert!(h.profile().jobs[2].result.contains("0 visible files"));
            assert_eq!(h.profile().jobs[3].parent, Some((3, 1)));
            assert!(
                model_review(h, r#"{"tool":"terminal","command":"git status && bad"}"#).is_err()
            );
        })
    }
    #[test]
    fn agent_desktop_requires_approval_and_current_focus() {
        run(|h, f| {
            let cmd = r#"{"tool":"desktop","action":"click Find"}"#;
            model_review(h, cmd).unwrap();
            *f.1.borrow_mut() += 1;
            assert_eq!(approve(h).card, Card::Error);
            assert!(f.0.borrow().is_empty());
            model_review(h, cmd).unwrap();
            let old = h.pending.as_ref().unwrap().words.clone();
            h.hard_stop();
            h.hear(&old);
            assert!(f.0.borrow().is_empty());
            model_review(h, cmd).unwrap();
            approve(h);
            assert_eq!(f.0.borrow().len(), 1);
        })
    }
    #[test]
    fn retrying_input_keeps_user_mute_and_abandons_dictation() {
        run(|h, _| {
            h.hear("Mute.");
            h.store.data.device = Some("usb".into());
            h.close_input(false).unwrap();
            assert!(!h.profile().input_off);
            h.restore_input(false).unwrap();
            assert!(h.muted && !h.input_off);
            assert_eq!(h.profile().device.as_deref(), Some("usb"));
            h.close_input(true).unwrap();
            assert!(h.profile().input_off);
            h.restore_input(true).unwrap();
            assert!(h.muted && !h.input_off && !h.profile().input_off);
            assert_eq!(h.profile().device, None);
            h.hear("Unmute.");
            h.dictating = true;
            h.close_input(false).unwrap();
            h.restore_input(false).unwrap();
            assert!(!h.muted && !h.dictating);
        });
    }

    #[test]
    fn mute_survives_a_restart_and_unmute_reopens_conversation() {
        let dir = fixture();
        let mut h = open(&dir, Fake::default());
        h.hear("mute");
        drop(h);
        let mut h = open(&dir, Fake::default());
        assert!(h.muted && !h.input_off);
        assert_eq!(h.hear("remember that my car is blue"), Reply::quiet());
        h.hear("unmute");
        drop(h);
        let h = open(&dir, Fake::default());
        assert!(!h.muted && h.profile().facts.is_empty());
        drop(h);
        fs::remove_dir_all(dir).unwrap()
    }

    #[test]
    fn restart_does_not_enable_a_second_memory_store() {
        let dir = fixture();
        let mut h = open(&dir, Fake::default());
        for phrase in [
            "remember that Aurora is a workshop",
            "recall Aurora",
            "forget Aurora",
            "show memory",
        ] {
            let r = h.hear(phrase);
            assert_eq!(r.card, Card::Memory, "{r:?}");
            assert!(r.text.contains("Mnemosyne MCP is unavailable"));
            assert!(!h.has_pending() && h.profile().facts.is_empty());
        }
        assert!(
            h.propose_tool(
                brain::Tool::Remember {
                    text: "Aurora is a workshop".into()
                },
                false
            )
            .is_err()
        );
        // Older previews could have stored these. Preserve them for erasure
        // without injecting them into chat or treating them as MCP evidence.
        h.data().facts.push(crate::store::Fact {
            text: "My name is Aurora".into(),
            created: 1,
            source: "explicit user request".into(),
        });
        h.hear("start a subagent to list files");
        drop(h);
        let mut h = open(&dir, Fake::default());
        assert_eq!(h.profile().jobs[0].status, Status::Paused);
        assert_eq!(h.profile().facts.len(), 1);
        assert!(!h.hear("What is my name?").text.contains("Aurora"));
        assert!(!h.hear("recall aurora").text.contains("Aurora"));
        drop(h);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn multiturn_barge_in_drops_superseded_opening_and_done_without_history_pollution() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.enable_early_speech();
            h.hear("Tell me about Mars.");
            let first = h.profile().jobs.last().unwrap().id;
            let opening = h
                .apply_event(Event::Opening(
                    first,
                    1,
                    "Mars is the fourth planet.".into(),
                ))
                .unwrap()
                .unwrap();
            assert_eq!(opening.delivery, speaker::Delivery::Opening(first, 1));

            // User barges in with Turn 2 before Turn 1 finishes.
            h.hear("What about Venus?");
            let second = h.profile().jobs.last().unwrap().id;
            assert_ne!(first, second);
            assert_eq!(
                h.select(Some(first), false).unwrap().status,
                Status::Cancelled
            );

            // Late opening and completion from superseded Turn 1 must both be dropped.
            assert!(
                h.apply_event(Event::Opening(first, 1, "Stale opening.".into()))
                    .unwrap()
                    .is_none()
            );
            assert!(
                h.apply_event(Event::Done {
                    id: first,
                    run: 1,
                    success: true,
                    style: Default::default(),
                    cited: vec![],
                    answer: "Mars is the fourth planet from the sun.".into(),
                    trace: vec![],
                })
                .unwrap()
                .is_none()
            );
            assert!(h.profile().history.is_empty());

            // Turn 2 finishes cleanly and is the sole history and readback entry.
            let reply = h
                .apply_event(Event::Done {
                    id: second,
                    run: 1,
                    success: true,
                    style: Default::default(),
                    cited: vec![],
                    answer: "Venus is the second planet from the sun.".into(),
                    trace: vec![],
                })
                .unwrap()
                .unwrap();
            assert_eq!(reply.delivery, speaker::Delivery::Finish(second, 1));
            assert_eq!(h.profile().history.len(), 1);
            assert_eq!(h.profile().history[0].request, "What about Venus?");
            assert_eq!(
                h.hear("What did I just ask?").text,
                "You said, “What about Venus?”"
            );
            assert_eq!(
                h.hear("Repeat that").spoken,
                "You said, “What about Venus?”"
            );
        });
    }

    #[test]
    fn failed_talk_turn_does_not_contaminate_multiturn_history_or_recall() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.hear("Our workshop is called Cedar Circle.");
            let first = h.profile().jobs.last().unwrap().id;
            h.apply_event(Event::Done {
                id: first,
                run: 1,
                success: true,
                style: Default::default(),
                cited: vec![],
                answer: "Got it, Cedar Circle.".into(),
                trace: vec![],
            })
            .unwrap();

            // Turn 2 fails (e.g. decoder rejected repeated/echoed answer).
            h.hear("Tell me something about stars.");
            let second = h.profile().jobs.last().unwrap().id;
            let err = h
                .apply_event(Event::Done {
                    id: second,
                    run: 1,
                    success: false,
                    style: Default::default(),
                    cited: vec![],
                    answer: "I couldn't get a reliable reply. Could you rephrase that?".into(),
                    trace: vec![],
                })
                .unwrap()
                .unwrap();
            assert_eq!(err.card, Card::Error);
            assert_eq!(h.profile().history.len(), 1);
            assert_eq!(h.profile().recent_chat().len(), 1);
            assert_eq!(
                h.hear("What did I just ask?").text,
                "You said, “Our workshop is called Cedar Circle.”"
            );
            assert_eq!(
                h.hear("What was your last answer?").text,
                "I said, “Got it, Cedar Circle.”"
            );
        });
    }

    #[test]
    fn superseded_turn_excluded_from_model_and_recap_but_annotated_on_direct_recall() {
        run(|h, _| {
            h.data().remember_turn(Dialogue {
                request: "My name is Aurora.".into(),
                answer: "Nice to meet you.".into(),
                ..Default::default()
            });
            h.data().remember_turn(Dialogue {
                request: "The workshop is called Cedar Circle and starts at nine.".into(),
                answer: "Noted.".into(),
                ..Default::default()
            });
            // Mark both turns superseded as happens after reviewed correction/erasure.
            for turn in &mut h.data().history {
                turn.superseded = true;
            }
            assert!(h.profile().recent_chat().is_empty());
            assert!(h.profile().earlier_chat().is_empty());
            assert!(h.hear("What is my name?").text.contains("don't know"));
            assert!(
                h.hear("What did I say about workshop?")
                    .text
                    .contains("couldn't find")
            );
            assert!(
                h.hear("Show context summary")
                    .text
                    .contains("no older statements")
            );
            // Direct last-turn transcript lookup still reports the superseded caveat.
            let last = h.hear("What did I just say?");
            assert!(
                last.text.contains("Cedar Circle")
                    && last.text.contains("You later corrected this memory."),
                "{last:?}"
            );
        });
    }

    #[test]
    fn queued_clarify_waits_for_foreground_speech_then_resumes_through_write_approval() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.enable_early_speech();
            h.hear("Start an agent to draft a status note");
            h.hear("How many days are in a week?");
            assert!(h.talking());
            // Agent 1 proposes Clarify while foreground Talk job 2 is active.
            h.tx.send(Event::Propose {
                id: 1,
                run: 1,
                tool: brain::Tool::parse(
                    r#"{"name":"clarify","arguments":{"question":"Which file?","choices":["alpha.md","beta.md"]}}"#,
                )
                .unwrap(),
                trace: vec![],
            })
            .unwrap();
            h.tx.send(Event::Done {
                id: 2,
                run: 1,
                success: true,
                style: Default::default(),
                cited: vec![],
                answer: "Seven.".into(),
                trace: vec![],
            })
            .unwrap();

            // While foreground speech is occupied, clarify stays queued and does not interrupt.
            let answer = h.poll_voice(true).unwrap();
            assert_eq!(answer.spoken, "Seven.");
            assert!(!h.has_pending());
            assert!(h.poll_voice(true).is_none());

            // Once playback ends, queued clarify surfaces cleanly.
            let clarify = h.poll_voice(false).unwrap();
            assert!(matches!(clarify.view, View::Question { .. }), "{clarify:?}");
            assert!(clarify.text.contains("beta.md"));

            // User picks option two -> Agent 1 resumes attempt 2 (run == 2).
            let resumed = h.hear("Option two");
            assert!(resumed.text.contains("Continuing task 1"), "{resumed:?}");
            assert_eq!(h.select(Some(1), false).unwrap().run, 2);
            assert_eq!(h.select(Some(1), false).unwrap().answers[0].1, "beta.md");

            // Attempt 2 proposes write_file -> user approves -> file written without chat pollution.
            h.tx.send(Event::Propose {
                id: 1,
                run: 2,
                tool: brain::Tool::parse(
                    r#"{"name":"write_file","arguments":{"path":"beta.md","content":"Status ok"}}"#,
                )
                .unwrap(),
                trace: vec![],
            })
            .unwrap();
            let review = h.poll().unwrap();
            assert_eq!(review.card, Card::Approval);
            assert!(!h.workspace.join("beta.md").exists());
            assert_eq!(approve(h).card, Card::Note);
            assert_eq!(
                fs::read_to_string(h.workspace.join("beta.md")).unwrap(),
                "Status ok"
            );
            assert_eq!(h.select(Some(1), false).unwrap().status, Status::Finished);
            // Only the foreground conversation belongs in history.
            assert_eq!(h.profile().history.len(), 1);
            assert_eq!(
                h.profile().history[0].request,
                "How many days are in a week?"
            );
        });
    }

    #[test]
    fn clarify_enforces_three_question_cap_distinct_questions_and_safe_choices() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.new_job("Draft a document", Role::Agent, None, String::new())
                .unwrap();

            // Three distinct clarifications succeed on one task (runs 1 -> 4).
            for (step, (q, ans)) in [
                ("Which folder?", "Answer with docs"),
                ("Which format?", "Option one"),
                ("Which tone?", "Answer with concise"),
            ]
            .into_iter()
            .enumerate()
            {
                let run_id = (step + 1) as u64;
                let event = Event::Propose {
                    id: 1,
                    run: run_id,
                    tool: brain::Tool::Clarify {
                        question: q.into(),
                        choices: if step == 1 {
                            vec![serde_json::json!("markdown"), serde_json::json!("plain")]
                        } else {
                            vec![]
                        },
                    },
                    trace: vec![],
                };
                let r = h.apply_event(event).unwrap().unwrap();
                assert!(matches!(r.view, View::Question { .. }));
                assert!(h.hear(ans).text.contains("Continuing task 1"));
            }
            assert_eq!(h.select(Some(1), false).unwrap().run, 4);
            assert_eq!(h.select(Some(1), false).unwrap().answers.len(), 3);

            // A 4th clarification on the same task MUST be rejected.
            let fourth = Event::Propose {
                id: 1,
                run: 4,
                tool: brain::Tool::Clarify {
                    question: "One more thing?".into(),
                    choices: vec![],
                },
                trace: vec![],
            };
            assert!(h.apply_event(fourth).is_err());
            assert_eq!(h.select(Some(1), false).unwrap().status, Status::Failed);

            // Unsafe choices, duplicates, >4 choices, >42-char choice, and repeated questions are rejected.
            for bad_json in [
                r#"{"tool":"clarify","question":"Pick one","choices":["confirm blue red","other"]}"#,
                r#"{"tool":"clarify","question":"Pick one","choices":["a","b","c","d","e"]}"#,
                r#"{"tool":"clarify","question":"Pick one","choices":["Same","same"]}"#,
                r#"{"tool":"clarify","question":"Pick one","choices":["this single choice label is far longer than forty two characters"]}"#,
            ] {
                assert!(model_review(h, bad_json).is_err(), "{bad_json}");
            }

            // Duplicate question text on a single task is rejected.
            model_review(h, r#"{"tool":"clarify","question":"Which target?"}"#).unwrap();
            let id = h.profile().jobs.last().unwrap().id;
            assert!(h.hear("Answer with alpha").text.contains("Continuing"));
            let dup = Event::Propose {
                id,
                run: 2,
                tool: brain::Tool::Clarify {
                    question: "Which target?".into(),
                    choices: vec![],
                },
                trace: vec![],
            };
            assert!(h.apply_event(dup).is_err());
        });
    }

    #[test]
    fn isolated_interruption_question_keeps_multiturn_history_and_review_intact() {
        run(|h, _| {
            h.model = brain::Dispatcher::dormant();
            h.data().remember_turn(Dialogue {
                request: "Our workshop is Cedar Circle.".into(),
                answer: "Noted.".into(),
                ..Default::default()
            });
            // Interruption::LocalQuestion runs in isolated channel (id=0), never touching history.
            let r = h.interrupt(crate::voice::Interruption::LocalQuestion(
                "How far is the moon?".into(),
            ));
            assert_eq!(r.card, Card::Caption);
            assert!(h.question.is_some());
            assert_eq!(h.profile().history.len(), 1);
            // Quiet interruption cancels the isolated question without losing history.
            h.interrupt(crate::voice::Interruption::Quiet);
            assert!(h.question.is_none());
            assert_eq!(h.profile().history.len(), 1);
            // With an approval pending, "stop talking" silences speech while preserving the review.
            model_review(h, r#"{"tool":"write","path":"note.md","content":"hello"}"#).unwrap();
            let words = h.pending.as_ref().unwrap().words.clone();
            let quiet = h.hear("stop talking");
            assert!(quiet.spoken.is_empty());
            assert!(h.has_pending());
            assert_eq!(h.pending.as_ref().unwrap().words, words);
        });
    }

    #[test]
    fn dynamic_hermes_tools_execute_read_only_and_gate_side_effects() {
        run(|h, _| {
            h.awake = true;
            let stop = Arc::new(AtomicBool::new(false));
            fs::write(
                h.workspace.join("brief.md"),
                "# Project Brief\nQuarter Q3 status is green.\n",
            )
            .unwrap();
            fs::copy(
                "tests/fixtures/office/pdf/handbook.pdf",
                h.workspace.join("handbook.pdf"),
            )
            .unwrap();

            // Read-only Hermes tools run directly inside the workspace sandbox.
            let read_out = brain::Tool::OfficeRead {
                path: "brief.md".into(),
            }
            .run(&h.workspace, &h.workspace, &stop)
            .unwrap();
            assert!(read_out.contains("Quarter Q3"), "{read_out}");

            let search_out = brain::Tool::OfficeSearch {
                query: "Quarter Q3".into(),
                path: None,
            }
            .run(&h.workspace, &h.workspace, &stop)
            .unwrap();
            assert!(search_out.contains("brief.md"), "{search_out}");

            let pdf_out = brain::Tool::PdfSources {
                path: "handbook.pdf".into(),
            }
            .run(&h.workspace, &h.workspace, &stop)
            .unwrap();
            assert!(!pdf_out.is_empty(), "{pdf_out}");

            let cat_out = brain::Tool::ToolCatalog {
                action: "describe".into(),
                query: Some("office_read".into()),
            }
            .run(&h.workspace, &h.workspace, &stop)
            .unwrap();
            assert!(cat_out.to_lowercase().contains("office"), "{cat_out}");

            // Side-effecting Hermes tools propose reviewable actions and apply on approval.
            let review = model_review(
                h,
                r#"{"tool":"office_edit","path":"brief.md","old":"Quarter Q3","new":"Quarter Q4"}"#,
            )
            .unwrap();
            assert_eq!(review.card, Card::Approval);
            let words = h.pending.as_ref().unwrap().words.clone();
            let applied = h.hear(&words);
            assert!(applied.text.contains("brief.md"), "{}", applied.text);
            assert!(
                fs::read_to_string(h.workspace.join("brief.md"))
                    .unwrap()
                    .contains("Quarter Q4")
            );

            let search_review = model_review(
                h,
                r#"{"tool":"web_search","query":"meadow flowers","engine":"google"}"#,
            )
            .unwrap();
            assert_eq!(search_review.card, Card::Approval);
            assert!(
                search_review.text.contains("Google")
                    && search_review.text.contains("meadow flowers"),
                "{}",
                search_review.text
            );
            h.hear("cancel");

            let setting_review = model_review(
                h,
                r#"{"tool":"settings","action":"volume_down"}"#,
            )
            .unwrap();
            assert_eq!(setting_review.card, Card::Approval);
            let before = h.data().volume;
            let words = h.pending.as_ref().unwrap().words.clone();
            let _ = h.hear(&words);
            assert!(h.data().volume < before);

            h.data().jobs.push(Job::new(99, Role::Agent, "inspect meadow notes"));
            let clear_review = model_review(h, r#"{"tool":"tasks","action":"clear"}"#).unwrap();
            assert_eq!(clear_review.card, Card::Approval);
            let words = h.pending.as_ref().unwrap().words.clone();
            let cleared = h.hear(&words);
            assert!(
                cleared.text.to_ascii_lowercase().contains("cleared"),
                "{}",
                cleared.text
            );
            assert!(h.profile().jobs.is_empty());

            let job_review = model_review(
                h,
                r#"{"tool":"continuity","command":"start a job to count files"}"#,
            )
            .unwrap();
            assert_eq!(job_review.card, Card::Approval);
            let words = h.pending.as_ref().unwrap().words.clone();
            let started = h.hear(&words);
            assert!(!started.text.is_empty(), "{}", started.text);

            // Symlinks escaping workspace and non-PDF paths are rejected by PdfSources.
            let outside = h.store.dir.join("outside.pdf");
            fs::write(&outside, b"%PDF-1.4\noutside").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&outside, h.workspace.join("leak.pdf")).unwrap();
            assert!(
                brain::Tool::PdfSources {
                    path: "leak.pdf".into()
                }
                .run(&h.workspace, &h.workspace, &stop)
                .is_err()
            );
            assert!(
                brain::Tool::PdfSources {
                    path: "brief.md".into()
                }
                .run(&h.workspace, &h.workspace, &stop)
                .is_err()
            );

            // Control characters in OpenApp and invalid Settings values are rejected pre-review.
            assert!(
                model_review(h, r#"{"tool":"open_app","app":"Calc\nConfirm"}"#).is_err()
            );
            assert!(
                model_review(h, r#"{"tool":"settings","action":"set_volume","value":"loud"}"#)
                    .is_err()
            );
            let vol_ok = model_review(
                h,
                r#"{"tool":"settings","action":"set_volume","value":"50%"}"#,
            )
            .unwrap();
            assert!(
                vol_ok.text.contains("Set BurnOS volume to 50 percent?")
                    && !vol_ok.text.contains("50% percent"),
                "{}",
                vol_ok.text
            );
            h.hear("cancel");
        });
    }

    #[test]
    fn conversational_work_and_full_utterance_search_stay_in_chat() {
        run(|h, _| {
            h.awake = true;
            let now = Instant::now();
            let weak_work = crate::intent::Prediction {
                intent: crate::intent::Intent::Work,
                score: 0.431,
                conversation: 0.509,
                runner_up: crate::intent::Intent::Pair,
                margin: 0.108,
                target: None,
                value: None,
                console: None,
                workers: Vec::new(),
            };
            let r = h.recognized(
                "Describe a beach in two sentences.",
                Some(&weak_work),
                false,
                now,
            );
            assert_eq!(r.card, Card::Caption, "expected chat, got {r:?}");
            h.hard_stop();

            let full_search = crate::intent::Prediction {
                intent: crate::intent::Intent::SearchWeb,
                score: 0.337,
                conversation: 0.465,
                runner_up: crate::intent::Intent::Discuss,
                margin: 0.119,
                target: Some("What is an example of a palindrome".into()),
                value: None,
                console: None,
                workers: Vec::new(),
            };
            let r2 = h.recognized(
                "What is an example of a palindrome?",
                Some(&full_search),
                false,
                now,
            );
            assert_eq!(r2.card, Card::Caption, "expected chat, got {r2:?}");
            h.hard_stop();

            let real_work = crate::intent::Prediction {
                intent: crate::intent::Intent::Work,
                score: 0.727,
                conversation: 0.065,
                runner_up: crate::intent::Intent::Read,
                margin: 0.359,
                target: None,
                value: None,
                console: None,
                workers: Vec::new(),
            };
            let r3 = h.recognized("Make a new file called notes.md.", Some(&real_work), false, now);
            assert_eq!(r3.card, Card::Task, "expected agent task, got {r3:?}");
            h.hard_stop();

            let real_search = crate::intent::Prediction {
                intent: crate::intent::Intent::SearchWeb,
                score: 0.802,
                conversation: 0.028,
                runner_up: crate::intent::Intent::Find,
                margin: 0.702,
                target: Some("bread recipes".into()),
                value: None,
                console: None,
                workers: Vec::new(),
            };
            let r4 = h.recognized(
                "Search the web for bread recipes.",
                Some(&real_search),
                false,
                now,
            );
            assert_eq!(r4.card, Card::Approval, "expected search review, got {r4:?}");
            h.hear("cancel");
        });
    }

    #[test]
    fn approval_mode_closes_apps_immediately_in_smart_and_auto() -> Result<()> {
        use crate::platform::applications::{Outcome, Request as AppRequest, Running};

        fn launcher(request: AppRequest, _: &AtomicBool) -> Result<Outcome> {
            let app = Running {
                label: "Safari".into(),
                pid: 901,
                born: 444,
                image: "/Applications/Safari.app".into(),
                #[cfg(windows)]
                window: 7,
            };
            Ok(match request {
                AppRequest::PrepareClose { .. } => Outcome::ReviewClose(app),
                AppRequest::Close(target) => {
                    assert_eq!(target, app);
                    Outcome::Closed(target.label)
                }
                _ => panic!("unexpected app request"),
            })
        }

        fn hear_wait(h: &mut Harness, line: &str) -> Reply {
            let mut r = h.hear(line);
            let start = Instant::now();
            while h.busy() {
                if let Some(end) = h.poll() {
                    r = end;
                }
                assert!(start.elapsed() < Duration::from_secs(4));
                std::thread::yield_now();
            }
            r
        }

        let dir = fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(crate::desktop::Detached, false).with_launcher(launcher),
        )?;

        // Confirm mode requires approval words before closing Safari.
        let r = hear_wait(&mut h, "Close Safari");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        h.hear("cancel");

        // Smart mode closes Safari immediately without approval words.
        assert_eq!(h.hear("Smart approvals").card, Card::Settings);
        let r = hear_wait(&mut h, "Close Safari");
        assert_eq!(r.card, Card::Desktop, "{r:?}");
        assert!(r.text.starts_with("Closed Safari"), "{r:?}");
        assert!(!h.has_pending());

        // Auto mode also closes Safari immediately.
        assert_eq!(h.hear("Turn off approval words").card, Card::Settings);
        let r = hear_wait(&mut h, "Close Safari");
        assert_eq!(r.card, Card::Desktop, "{r:?}");
        assert!(r.text.starts_with("Closed Safari"), "{r:?}");

        // Switching back to Confirm restores confirmation words.
        assert_eq!(h.hear("Always confirm").card, Card::Settings);
        let r = hear_wait(&mut h, "Close Safari");
        assert_eq!(r.card, Card::Approval, "{r:?}");
        h.hear("cancel");

        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn approval_mode_agent_tool_execution_and_prompt_injection_guard() {
        run(|h, _| {
            h.awake = true;

            // 1. In Confirm mode, model trying to weaken approval_mode MUST require approval.
            let weaken = model_review(
                h,
                r#"{"tool":"settings","action":"set_approval","value":"auto"}"#,
            )
            .unwrap();
            assert_eq!(weaken.card, Card::Approval, "{weaken:?}");
            assert_eq!(
                h.profile().approval_mode,
                crate::store::ApprovalMode::Confirm
            );
            h.hear("cancel");

            // 2. Switch to Smart via direct local voice.
            assert_eq!(h.hear("Smart approvals").card, Card::Settings);
            assert_eq!(h.profile().approval_mode, crate::store::ApprovalMode::Smart);

            // Model STILL cannot weaken Smart -> Auto without spoken confirmation!
            let weaken_smart = model_review(
                h,
                r#"{"tool":"settings","action":"set_approval","value":"auto"}"#,
            )
            .unwrap();
            assert_eq!(weaken_smart.card, Card::Approval, "{weaken_smart:?}");
            assert_eq!(h.profile().approval_mode, crate::store::ApprovalMode::Smart);
            h.hear("cancel");

            // Everyday and Workspace tools auto-execute and settle their owning job Finished.
            let wrote = model_review(
                h,
                r#"{"tool":"write","path":"auto_smart.txt","content":"smart write"}"#,
            )
            .unwrap();
            assert_eq!(wrote.card, Card::Note, "{wrote:?}");
            assert!(!h.has_pending());
            assert_eq!(
                fs::read_to_string(h.workspace.join("auto_smart.txt")).unwrap(),
                "smart write"
            );
            assert_eq!(h.profile().jobs.last().unwrap().status, Status::Finished);

            let vol_before = h.profile().volume;
            let vol = model_review(h, r#"{"tool":"settings","action":"volume_down"}"#).unwrap();
            assert_eq!(vol.card, Card::Volume, "{vol:?}");
            assert!(h.profile().volume < vol_before);
            assert_eq!(h.profile().jobs.last().unwrap().status, Status::Finished);

            let status =
                model_review(h, r#"{"tool":"settings","action":"approval_status"}"#).unwrap();
            assert_eq!(status.card, Card::Settings, "{status:?}");
            assert!(status.text.to_lowercase().contains("smart"), "{status:?}");

            // HighRisk agent tools STILL require confirmation in Smart mode.
            let term = model_review(h, r#"{"tool":"terminal","command":"rustc --version"}"#)
                .unwrap();
            assert_eq!(term.card, Card::Approval, "{term:?}");
            h.hear("cancel");

            let clear = model_review(h, r#"{"tool":"tasks","action":"clear"}"#).unwrap();
            assert_eq!(clear.card, Card::Approval, "{clear:?}");
            h.hear("cancel");

            // 3. Switch to Auto via direct local voice: HighRisk tools now auto-execute.
            assert_eq!(h.hear("Turn off approval words").card, Card::Settings);
            assert_eq!(h.profile().approval_mode, crate::store::ApprovalMode::Auto);

            h.data()
                .jobs
                .push(Job::new(98, Role::Agent, "pending clear check"));
            let cleared = model_review(h, r#"{"tool":"tasks","action":"clear"}"#).unwrap();
            assert_eq!(cleared.card, Card::Task, "{cleared:?}");
            assert!(!h.has_pending());
            assert!(h.profile().jobs.is_empty());

            // 4. Tightening via model (Auto -> Confirm) runs immediately without blocking.
            let tightened = model_review(
                h,
                r#"{"tool":"settings","action":"set_approval","value":"confirm"}"#,
            )
            .unwrap();
            assert_eq!(tightened.card, Card::Settings, "{tightened:?}");
            assert_eq!(
                h.profile().approval_mode,
                crate::store::ApprovalMode::Confirm
            );
            assert!(!h.has_pending());
        });
    }

    #[test]
    fn w4_tool_security_settlement_and_escalation_history() {
        run(|h, _| {
            h.awake = true;
            assert_eq!(h.hear("turn off approval words").card, Card::Settings);

            // 1. Tool::WebSearch blocks loopback / private network addresses.
            assert!(
                h.propose_tool(
                    brain::Tool::WebSearch {
                        query: "http://127.0.0.1:11434/v1".into(),
                        engine: None,
                    },
                    false
                )
                .is_err()
            );
            assert!(
                h.propose_tool(
                    brain::Tool::WebSearch {
                        query: "localhost:8080/api".into(),
                        engine: None,
                    },
                    false
                )
                .is_err()
            );

            // 2. Tool::OfficeEdit rejects credentials in replacement text.
            fs::write(h.workspace.join("doc.md"), "token placeholder\n").unwrap();
            assert!(
                h.propose_tool(
                    brain::Tool::OfficeEdit {
                        path: "doc.md".into(),
                        old: "placeholder".into(),
                        new: "sk-live-1234567890abcdef1234567890".into(),
                    },
                    false
                )
                .is_err()
            );

            // 3. Tool::Gateway screens secrets across all fields & does not fabricate target "default".
            assert!(
                h.propose_tool(
                    brain::Tool::Gateway {
                        action: "send".into(),
                        channel: Some("telegram".into()),
                        message: Some("key sk-live-1234567890abcdef1234567890".into()),
                    },
                    false
                )
                .is_err()
            );
            let (gw_action, _) = h
                .propose_tool(
                    brain::Tool::Gateway {
                        action: "send".into(),
                        channel: Some("telegram".into()),
                        message: Some("hello world".into()),
                    },
                    false
                )
                .unwrap();
            match gw_action {
                Action::Gateway(crate::gateways::GatewayCommand::Send { target, .. }) => {
                    assert!(
                        target.is_empty(),
                        "bare platform must not invent 'default' target, got {target:?}"
                    );
                }
                other => panic!("expected GatewayCommand::Send, got {other:?}"),
            }

            // 4. Failed Paperclip tool call settles owning agent job as Status::Failed.
            let paperclip_err = model_review(
                h,
                r#"{"tool":"paperclip","action":"pause","goal":"nonexistent-agent"}"#,
            );
            assert!(paperclip_err.is_err(), "{paperclip_err:?}");
            assert_eq!(h.profile().jobs.last().unwrap().status, Status::Failed);

            // 5. Tool::Schedule supports create & pause with numeric IDs cleanly.
            let sched_create = model_review(
                h,
                r#"{"tool":"schedule","action":"create","spec":"check builds every morning at 8am"}"#,
            )
            .unwrap();
            assert_eq!(sched_create.card, Card::Task, "{sched_create:?}");
            let sched_pause = model_review(
                h,
                r#"{"tool":"schedule","action":"pause","spec":"1"}"#,
            )
            .unwrap();
            assert!(
                sched_pause.text.to_lowercase().contains("paused"),
                "{sched_pause:?}"
            );

            // 6. Talk Event::Done capability refusal escalates to Role::Agent WITHOUT saving refused Talk turn to history.
            let history_before = h.profile().history.len();
            let mut talk = Job::new(700, Role::Talk, "show my tasks and summarize them");
            talk.run = 1;
            talk.status = Status::Running;
            h.data().jobs.push(talk);
            h.running.insert(700, Arc::new(AtomicBool::new(false)));
            h.talk_conv_scores.insert(700, 0.20);
            let escalated = h
                .apply_event(brain::Event::Done {
                    id: 700,
                    run: 1,
                    success: true,
                    style: Default::default(),
                    cited: Vec::new(),
                    answer: "I don't have access to your tasks.".into(),
                    trace: Vec::new(),
                })
                .unwrap()
                .expect("expected escalated agent reply");
            assert_eq!(escalated.card, Card::Task, "{escalated:?}");
            assert_eq!(
                h.profile().history.len(),
                history_before,
                "refused Talk turn must not be saved into dialogue history on escalation"
            );
            assert_eq!(h.profile().jobs.last().unwrap().role, Role::Agent);
            h.hard_stop();
        });
    }
}
