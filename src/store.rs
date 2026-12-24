//! Versioned, isolated per-user state. A crash must never replay a side effect.
use crate::Result;
mod commit;
pub use commit::atomic_write;
#[cfg(test)]
pub(crate) use commit::interrupt_sync;
pub(crate) use commit::{REOPEN, UnconfirmedWrite, sync_parent};
pub(crate) mod mirror;
pub mod plan;
mod projects;
pub(crate) use projects::pin_registered;
pub(crate) use mirror::copied_request;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub fn home() -> PathBuf {
    if let Some(path) = std::env::var_os("BURNOS_HOME") {
        return PathBuf::from(path);
    }
    #[cfg(windows)]
    let p = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let p = std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library/Application Support"));
    p.expect("A user profile is required").join("BurnOS 2")
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Review,
    Applying,
    Waiting,
    Paused,
    Cancelled,
    Finished,
    Failed,
    Unconfirmed,
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum Role {
    Talk,
    Agent,
    Terminal,
}
/// A local read of the *result*, never permission to launch another program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FollowUp {
    ExplainFailures,
    Summarize,
    Explain,
}
/// A validated local workspace read. Only paths and search terms from the
/// original utterance are stored. A retry remains tied to this project.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) enum LocalRead {
    CountMatches(String),
    PackageVersion(crate::tools::Manifest),
    List,
    Count,
    Read(String),
    Find(String),
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Job {
    /// Bound to the live attempt and provider grant. Never restore a
    /// pending question or answer automatically after a restart.
    #[serde(skip)]
    pub(crate) answers: Vec<(String, String)>,
    #[serde(skip)]
    pub(crate) follow_up: Option<FollowUp>,
    pub id: u64,
    pub role: Role,
    pub goal: String,
    pub run: u64,
    pub status: Status,
    pub result: String,
    pub progress: String,
    pub created: u64,
    pub terminal: Option<u64>,
    #[serde(default)]
    pub parent: Option<(u64, u64)>,
    /// First task number in a pair spoken together. Neither task owns the other.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<u64>,
    /// Source IDs and attempts for an answer about a finished task. These
    /// are citations only. The original output stays with its owning job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub result_inputs: Vec<(u64, u64)>,
    pub cwd: PathBuf,
    pub evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) usage: Option<crate::usage::Usage>,
    /// An open-ended work request inferred from ordinary speech. Require
    /// an observed source or a tool proposal before reporting progress.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) goal_driven: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) local_read: Option<LocalRead>,
    /// True only when this attempt actually bypassed model dispatch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) direct: bool,
    /// Reference only. The reviewed skill body stays in the memory service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<crate::memory::skills::Skill>,
    #[serde(default)]
    pub skill_rated: bool,
    /// Pinned non-secret route. Retries must not silently change providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Refuse to resubmit text after a restart, disconnect or new approval,
    /// even when the new credential selects an identically named model.
    #[serde(skip)]
    pub(crate) grant: Option<u64>,
    /// A one-use, reviewed local Mnemosyne reference. Never store the
    /// background quotation as a task instruction or transferable grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_source: Option<String>,
}
impl Job {
    pub(crate) fn new(id: u64, role: Role, goal: &str) -> Self {
        Self {
            id,
            role,
            goal: goal.to_owned(),
            run: 0,
            status: Status::Paused,
            result: String::new(),
            progress: String::new(),
            created: now(),
            terminal: None,
            follow_up: None,
            answers: vec![],
            parent: None,
            batch: None,
            cwd: PathBuf::new(),
            evidence: vec![],
            usage: None,
            direct: false,
            goal_driven: false,
            local_read: None,
            skill: None,
            skill_rated: false,
            provider: None,
            grant: None,
            memory_source: None,
            result_inputs: vec![],
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Terminal {
    pub cwd: PathBuf,
    pub last: String,
}
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Fact {
    pub text: String,
    pub created: u64,
    pub source: String,
}
/// Receipt key for an eligible turn whose durable save is unconfirmed.
/// No separate queue of conversation text survives removal of the turn.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub id: u64,
    pub run: u64,
    pub said: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Dialogue {
    pub request: String,
    pub answer: String,
    /// Reopening the app automatically resets this marker. The saved
    /// conversation and its session number can span multiple launches.
    #[serde(skip)]
    pub(crate) this_launch: bool,
    /// Zero means archived by an older release with no reliable session ID.
    #[serde(default)]
    pub session: u64,
    /// A turn recorded with memory paused must not be added to a later query.
    #[serde(default)]
    pub allow_lookup: bool,
    /// Exact local memory references supplied to the decoder. They never
    /// enter the chat prompt or leave the device as part of hosted history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) source_ids: Vec<String>,
    /// Keep exact transcript playback without reusing an outdated fact.
    #[serde(default)]
    pub superseded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pending: Option<Observation>,
    /// Only turns generated since this approval may go back to the same
    /// hosted chat. A restarted app never inherits a transmission grant.
    #[serde(skip)]
    pub(crate) hosted: Option<u64>,
    /// Session-specific counters never enter provider history or prompt data.
    #[serde(skip)]
    pub(crate) usage: Option<crate::usage::Usage>,
}

impl Dialogue {
    pub(crate) fn private(&self) -> bool {
        crate::privacy::sensitive(&self.request) || crate::privacy::sensitive(&self.answer)
    }
    /// Check the original, complete exchange before clipping, recap, retry
    /// or reuse. Retiring one side invalidates the other as context too.
    pub(crate) fn eligible_text(&self) -> bool {
        !self.superseded && !self.request.trim().is_empty() && !self.private()
    }
    pub(crate) fn reusable(&self) -> bool {
        self.eligible_text() && !self.answer.trim().is_empty()
    }
}

pub const CHAT_HISTORY: usize = 16;
pub const EXTENDED_HISTORY: usize = 40;

/// Voice stays active in every mode. This setting controls output only.
#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presentation {
    #[default]
    Orb,
    Captions,
    Written,
}

/// Controls when BurnOS requires spoken two-word confirmation before acting.
#[derive(Default, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Require two-word confirmation for every reviewed action.
    #[default]
    Confirm,
    /// Run everyday and workspace actions immediately; confirm destructive,
    /// terminal, and paid cloud actions only.
    Smart,
    /// Execute actions immediately without approval words while keeping
    /// workspace sandbox, secret scrubbing, and system-app guards active.
    Auto,
}

impl ApprovalMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Confirm => "Confirm all",
            Self::Smart => "Smart (destructive only)",
            Self::Auto => "Off (auto-run)",
        }
    }

    pub fn spoken_name(self) -> &'static str {
        match self {
            Self::Confirm => "always confirm",
            Self::Smart => "smart approvals",
            Self::Auto => "auto-run without approval words",
        }
    }

    /// Higher value indicates stricter approval enforcement.
    pub fn strictness(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Smart => 1,
            Self::Confirm => 2,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "confirm" | "always" | "on" | "strict" | "all" => Some(Self::Confirm),
            "smart" | "destructive" | "destructive_only" | "destructive only" | "high_risk"
            | "high risk" => Some(Self::Smart),
            "auto" | "off" | "none" | "disabled" | "no_approval" | "no approval" => {
                Some(Self::Auto)
            }
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Profile {
    pub version: u32,
    pub onboarded: bool,
    pub next_id: u64,
    pub jobs: Vec<Job>,
    pub projects: projects::Projects,
    pub terminals: BTreeMap<u64, Terminal>,
    pub current: Option<u64>,
    pub next_terminal: u64,
    /// Preserve early preview records for user-directed erasure only.
    /// Long-term reads and writes must go through the Mnemosyne MCP server.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub facts: Vec<Fact>,
    pub history: Vec<Dialogue>,
    /// First turn of the active conversation in the bounded history.
    pub chat_start: usize,
    pub conversation: u64,
    pub conversation_serial: u64,
    pub context_turns: usize,
    /// Turns omitted at the head of this chat after a context rollover.
    pub context_offset: usize,
    pub memory_on: bool,
    pub record_turns: bool,
    pub suggest_skills: bool,
    pub voice: String,
    pub speed: u16,
    pub volume: u8,
    pub pause_ms: u32,
    pub threshold: f32,
    pub wake: Option<String>,
    /// Require an explicit address on every ordinary turn, even mid-review.
    pub require_name: bool,
    pub size: u32,
    pub topmost: bool,
    pub presentation: Presentation,
    #[serde(default)]
    pub approval_mode: ApprovalMode,
    pub location: Option<[i32; 2]>,
    pub device: Option<String>,
    pub input_off: bool,
    pub muted: bool,
    pub(crate) web: crate::web::Preferences,
    pub chat_model: crate::models::Selection,
    pub agent_model: crate::models::Selection,
    pub skill_pins: BTreeMap<String, String>,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            version: 1,
            onboarded: false,
            next_id: 1,
            next_terminal: 1,
            voice: "af".into(),
            speed: 100,
            volume: 72,
            pause_ms: 700,
            threshold: 0.40,
            size: 210,
            topmost: true,
            presentation: Presentation::default(),
            approval_mode: ApprovalMode::default(),
            jobs: vec![],
            projects: Default::default(),
            terminals: BTreeMap::new(),
            current: None,
            facts: vec![],
            history: vec![],
            chat_start: 0,
            conversation: 1,
            conversation_serial: 1,
            context_turns: CHAT_HISTORY,
            context_offset: 0,
            memory_on: true,
            record_turns: true,
            suggest_skills: true,
            wake: None,
            require_name: false,
            location: None,
            device: None,
            input_off: false,
            muted: false,
            web: Default::default(),
            chat_model: Default::default(),
            agent_model: Default::default(),
            skill_pins: BTreeMap::new(),
        }
    }
}
impl Profile {
    pub fn active_chat(&self) -> &[Dialogue] {
        &self.history[self.chat_start.min(self.history.len())..]
    }
    pub fn new_conversation(&mut self) -> Result<()> {
        self.conversation_serial = self
            .conversation_serial
            .max(self.conversation)
            .checked_add(1)
            .ok_or("Conversation index is full")?;
        self.conversation = self.conversation_serial;
        self.chat_start = self.history.len();
        self.context_offset = 0;
        Ok(())
    }
    pub fn select_conversation(&mut self, id: u64) -> Result<()> {
        if id == 0 || !self.history.iter().any(|d| d.session == id) {
            return Err("I can't find that conversation. Say show conversations.".into());
        }
        // Keep the current conversation as a contiguous tail for both new
        // and older readers. Preserve chronological order within each chat.
        self.history.sort_by_key(|d| d.session == id);
        self.chat_start = self.history.partition_point(|d| d.session != id);
        self.conversation = id;
        self.context_offset = 0;
        Ok(())
    }
    // Older local material eligible for a transient recap. Never reintroduce
    // an echo loop, anything outside the selected retention, or retired data.
    pub(crate) fn earlier_chat(&self) -> Vec<Dialogue> {
        let turns = self.active_chat();
        let start = turns.len().saturating_sub(self.context_turns);
        let end = self.context_offset.min(turns.len());
        if start >= end {
            return vec![];
        }
        self.model_dialogue(start, end)
    }
    pub fn recent_chat(&self) -> Vec<Dialogue> {
        let turns = self.active_chat();
        let from = self
            .context_offset
            .min(turns.len())
            .max(turns.len().saturating_sub(self.context_turns));
        self.model_dialogue(from, turns.len())
    }
    fn model_dialogue(&self, from: usize, to: usize) -> Vec<Dialogue> {
        use crate::tools::clip;
        let turns = self.active_chat();
        let looped = mirror::looped(turns);
        turns[from..to]
            .iter()
            .enumerate()
            .filter(|(i, d)| !looped[from + *i] && mirror::usable(d, &turns[..from + *i]))
            .map(|(_, d)| d)
            .map(|d| Dialogue {
                request: clip(&d.request, 180),
                answer: clip(&d.answer, 320),
                session: d.session,
                this_launch: d.this_launch,
                allow_lookup: d.allow_lookup,
                superseded: false,
                pending: None,
                source_ids: vec![],
                hosted: d.hosted,
                usage: None,
            })
            .collect()
    }
    pub fn remember_turn(&mut self, mut turn: Dialogue) {
        turn.session = self.conversation;
        turn.this_launch = true;
        turn.allow_lookup = self.memory_on && self.record_turns;
        self.chat_start = self.chat_start.min(self.history.len());
        let current = self.active_chat().len();
        // Moving the oldest turn every time would invalidate every cached
        // attention row. Fold a full window back to four turns at once.
        // The full retained transcript remains available for direct recall.
        if self.context_turns > 4
            && current.saturating_sub(self.context_offset) >= self.context_turns
        {
            self.context_offset = current.saturating_sub(3);
        }
        self.history.push(turn);
        // Reduce the model window without suddenly deleting older entries.
        // History still rolls forward by one turn at its prior high-water mark.
        let limit = self
            .context_turns
            .max(self.history.len() - 1)
            .clamp(CHAT_HISTORY, EXTENDED_HISTORY);
        if self.history.len() > limit {
            let drop = self.history.len() - limit;
            self.history.drain(..drop);
            self.context_offset = self
                .context_offset
                .saturating_sub(drop.saturating_sub(self.chat_start));
            self.chat_start = self.chat_start.saturating_sub(drop);
        }
    }
}

pub(crate) fn same_answer(a: &str, b: &str) -> bool {
    let words = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect::<String>()
    };
    let a = words(a);
    !a.is_empty() && a == words(b)
}

pub struct Store {
    pub dir: PathBuf,
    pub data: Profile,
    _lock: ProfileLock,
    reopen: std::sync::atomic::AtomicBool,
}

/// Unix can briefly duplicate the open file description when a terminal
/// or MCP process starts. Release the lock when its owner goes away, even
/// if a child has not reached exec yet. Closing still handles process exits.
struct ProfileLock(File);

impl Drop for ProfileLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        let mut create = fs::DirBuilder::new();
        create.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            create.mode(0o700);
        }
        create.create(path)?;
    }
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err("Expected a real profile directory".into());
    }
    Ok(())
}
impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        private_dir(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("active.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err("This BurnOS profile is already in use".into());
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let lock = ProfileLock(lock);
        let path = dir.join("profile.json");
        let mut data: Profile = match File::open(&path) {
            Ok(file) => serde_json::from_reader(file.take(8 * 1024 * 1024))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Profile::default(),
            Err(e) => return Err(e.into()),
        };
        if data.version != 1 {
            return Err("Unsupported profile version. Open with its original version.".into());
        }
        data.chat_start = data.chat_start.min(data.history.len());
        data.conversation = data.conversation.max(1);
        data.conversation_serial = data.conversation_serial.max(data.conversation);
        // Profiles through build 20005 knew only the active boundary. Keep
        // older, undifferentiated history searchable without merging chats.
        for (index, turn) in data.history.iter_mut().enumerate() {
            if index >= data.chat_start && turn.session == 0 {
                turn.session = data.conversation;
            }
            if index >= data.chat_start && turn.session != data.conversation {
                return Err("Conversation boundaries are inconsistent. Check your backup.".into());
            }
            data.conversation_serial = data.conversation_serial.max(turn.session);
        }
        data.context_turns = data.context_turns.clamp(1, EXTENDED_HISTORY);
        data.context_offset = data.context_offset.min(data.active_chat().len());
        data.volume = data.volume.min(100);
        data.size = data.size.clamp(140, 320);
        // Early 2.0 profiles stored amplitude. Only those profiles need
        // converting to probability, original speaker IDs and a longer pause.
        if data.threshold < 0.35 {
            if data.pause_ms == 300 {
                data.pause_ms = 700;
            }
            data.threshold = if (data.threshold - 0.012).abs() < 0.00001 {
                0.40
            } else {
                (0.34 + data.threshold * 10.).clamp(0.35, 0.85)
            };
            data.voice = match data.voice.as_str() {
                "kal16" => "am_michael",
                "kal" => "am_adam",
                _ => "af",
            }
            .to_owned();
        }
        data.threshold = data.threshold.clamp(0.35, 0.85);
        data.pause_ms = data.pause_ms.clamp(300, 3000);
        data.speed = data.speed.clamp(70, 150);
        for j in data.all_jobs_mut() {
            // No live approval survives a relaunch. An already approved
            // operation may have completed just before an interruption.
            match j.status {
                Status::Review => {
                    j.status = Status::Paused;
                    j.progress.clear();
                    j.result =
                        "Review expired on restart. Resume the task for a new review.".into();
                }
                Status::Paused if j.progress == "Review required" => {
                    j.progress.clear();
                    j.result = "The prior review closed. Check the outcome before retrying.".into();
                }
                Status::Paused if j.progress.starts_with("Waiting for task ") => {
                    j.status = Status::Unconfirmed;
                    j.result = "Check the delegated task before starting more work.".into();
                }
                Status::Running if j.role != Role::Terminal => {
                    j.status = Status::Paused;
                    j.result = "Interrupted during the last session.".into();
                    j.progress.clear();
                }
                Status::Running | Status::Applying | Status::Waiting => {
                    j.status = Status::Unconfirmed;
                    j.result = "Interrupted. Check the outcome before starting more work.".into();
                    j.progress.clear();
                }
                _ => {}
            }
        }
        for name in ["workspace", "skills", "models"] {
            private_dir(&dir.join(name))?;
        }
        Ok(Self {
            dir: dir.canonicalize()?,
            _lock: lock,
            reopen: Default::default(),
            data,
        })
    }
    pub(crate) fn requires_reopen(&self) -> bool {
        self.reopen.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn save(&self) -> Result<()> {
        if self.requires_reopen() {
            return Err(REOPEN.into());
        }
        let bytes = serde_json::to_vec(&self.data)?;
        if bytes.len() > 7 * 1024 * 1024 {
            return Err("Profile is full. Clear old tasks to continue.".into());
        }
        match atomic_write(&self.dir.join("profile.json"), &bytes) {
            Err(e) if e.is::<UnconfirmedWrite>() => {
                self.reopen
                    .store(true, std::sync::atomic::Ordering::Release);
                Err(REOPEN.into())
            }
            result => result,
        }
    }
    pub fn workspace(&self) -> PathBuf {
        self.dir.join("workspace")
    }
}

#[cfg(test)]
pub(crate) fn fixture() -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "burnos-fixture-{}-{}-{}",
        std::process::id(),
        now(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn reopening_a_profile_does_not_wait_for_a_spawned_process_to_exec() -> Result<()> {
        let dir = fixture();
        let owner = Store::open(&dir)?;
        // Deterministically keep the same open file description alive,
        // as can briefly happen between a concurrent fork and exec.
        let inherited = owner._lock.0.try_clone()?;
        assert!(Store::open(&dir).is_err());
        drop(owner);
        let next = Store::open(&dir)?;
        drop(inherited);
        assert!(Store::open(&dir).is_err());
        drop(next);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn older_archives_do_not_get_attached_to_the_active_chat() -> Result<()> {
        let dir = fixture();
        private_dir(&dir)?;
        fs::write(
            dir.join("profile.json"),
            r#"{"version":1,"chat_start":1,"conversation":9,
            "history":[{"request":"other conversation","answer":"one"},
                       {"request":"latest conversation","answer":"two"}]}"#,
        )?;
        let mut store = Store::open(&dir)?;
        assert_eq!(store.data.active_chat().len(), 1);
        assert_eq!(store.data.history[0].session, 0);
        assert_eq!(store.data.recent_chat()[0].session, 9);
        assert!(!store.data.recent_chat()[0].allow_lookup);
        store.data.new_conversation()?;
        assert_eq!(store.data.conversation, 10);
        assert!(store.data.select_conversation(0).is_err());
        store.data.select_conversation(9)?;
        assert_eq!(store.data.active_chat().len(), 1);
        store.save()?;
        drop(store);
        let mut store = Store::open(&dir)?;
        store.data.new_conversation()?;
        assert_eq!(store.data.conversation, 11);
        drop(store);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn recurring_answers_do_not_erase_surrounding_facts_or_pollute_recap() {
        let mut p = Profile::default();
        for (q, a) in [
            ("I like comet hunting.", "What equipment do you use?"),
            ("Is Jupiter a planet?", "Yes."),
            ("Is Saturn a planet?", "Yes."),
            ("What am I holding?", "I can't see that."),
            ("Where are we?", "Tell me a little more."),
            ("Where is Pluto?", "I can't see that."),
            ("Can you hear me?", "Tell me a little more."),
            ("What size is Earth?", "I would need to look that up first."),
            (
                "What size is Mars?",
                "I would need to look that up first now.",
            ),
            ("My telescope is named Lumi.", "What do you use it for?"),
        ] {
            p.remember_turn(Dialogue {
                request: q.into(),
                answer: a.into(),
                ..Default::default()
            });
        }
        assert_eq!(p.history.len(), 10);
        assert_eq!(p.recent_chat().len(), 4);
        p.context_offset = 5;
        assert_eq!(p.earlier_chat().len(), 3);
        assert_eq!(p.recent_chat()[0].request, "My telescope is named Lumi.");
        assert_eq!(p.history.len(), 10);
    }

    #[test]
    fn context_rollover_preserves_archives_and_adjacent_windows() {
        let mut p = Profile::default();
        for i in 0..60 {
            p.remember_turn(Dialogue {
                request: format!("q{i}"),
                answer: format!("a{i}"),
                ..Default::default()
            });
            let context = p.recent_chat();
            assert_eq!(context.last().unwrap().request, format!("q{i}"));
            assert!((i + 1).min(4) <= context.len() && context.len() <= CHAT_HISTORY);
            if i == 16 {
                assert_eq!(context[0].request, "q13");
                assert_eq!(p.history[0].request, "q1");
            }
        }
        p.new_conversation().unwrap();
        assert!(p.recent_chat().is_empty());
        p.remember_turn(Dialogue {
            request: "a new chat".into(),
            answer: "hello".into(),
            ..Default::default()
        });
        assert_eq!(p.recent_chat().len(), 1);
        p.select_conversation(1).unwrap();
        assert!(p.recent_chat().iter().all(|d| d.session == 1));
    }
    #[test]
    fn excludes_simultaneous_writer_and_wont_clobber_broken_state() {
        let dir = fixture();
        let s = Store::open(&dir).unwrap();
        s.save().unwrap();
        assert!(Store::open(&dir).is_err());
        drop(s);
        fs::write(dir.join("profile.json"), "{broken").unwrap();
        assert!(Store::open(&dir).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("profile.json")).unwrap(),
            "{broken"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn approval_mode_defaults_cleanly_for_legacy_profiles_and_round_trips() -> Result<()> {
        let dir = fixture();
        private_dir(&dir)?;
        fs::write(dir.join("profile.json"), r#"{"version":1}"#)?;
        {
            let mut store = Store::open(&dir)?;
            assert_eq!(store.data.approval_mode, ApprovalMode::Confirm);
            store.data.approval_mode = ApprovalMode::Smart;
            store.save()?;
        }
        {
            let mut store = Store::open(&dir)?;
            assert_eq!(store.data.approval_mode, ApprovalMode::Smart);
            store.data.approval_mode = ApprovalMode::Auto;
            store.save()?;
        }
        {
            let store = Store::open(&dir)?;
            assert_eq!(store.data.approval_mode, ApprovalMode::Auto);
        }
        assert_eq!(ApprovalMode::parse("strict"), Some(ApprovalMode::Confirm));
        assert_eq!(
            ApprovalMode::parse("destructive_only"),
            Some(ApprovalMode::Smart)
        );
        assert_eq!(ApprovalMode::parse("off"), Some(ApprovalMode::Auto));
        assert_eq!(ApprovalMode::parse("bogus"), None);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
