//! Core data types, strict one-speaker-at-a-time voice turn queue, voting,
//! deterministic synthesis, and injectable director responder contracts for
//! BurnOS 2.0's Grok Bot style Voice Board of Directors.

use crate::{
    Result,
    kokoro::VOICES,
    speaker::{self, NAMES},
    store::now,
    tools::normal,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

/// Naming aligned with BurnOS 2.0 specifications.
pub const BOARD_STYLE: &str = "Grok Bot";
/// Default Chair name for the Voice Board of Directors.
pub const DEFAULT_CHAIR_NAME: &str = "Jake";
/// Default spoken budget per attributed utterance for screen-free TTS clarity.
pub const DEFAULT_MAX_SPOKEN_CHARS: usize = 280;
/// Upper bound on simultaneous seats on a board.
pub const MAX_DIRECTORS: usize = 12;
/// Upper bound on queued speakers waiting for the voice floor.
pub const MAX_QUEUE_DEPTH: usize = 32;
/// Upper bound on retained transcript turns per session.
pub const MAX_TURNS_PER_SESSION: usize = 200;
/// Upper bound on persisted archived decisions.
pub const MAX_DECISIONS: usize = 200;

/// Resolve a spoken or symbolic Kokoro voice hint (e.g. `"George"`, `"bm_george"`,
/// `"number 3"`, `"index 7"`) to a valid Kokoro voice index in `0..VOICES.len()`.
pub fn resolve_kokoro_voice(hint: &str) -> Option<usize> {
    let trimmed = hint.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(id) = speaker::voice_id(trimmed) {
        return Some(id);
    }
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(id) = speaker::voice_id(&lowered) {
        return Some(id);
    }
    if let Some(raw_idx) = lowered.strip_prefix("index ") {
        let idx = raw_idx.trim().parse::<usize>().ok()?;
        return (idx < VOICES.len()).then_some(idx);
    }
    speaker::choice(&lowered)
}

/// Validate that a Kokoro voice index lies within `0..VOICES.len()`.
pub fn validate_voice_index(index: Option<usize>) -> Result<Option<usize>> {
    match index {
        Some(idx) if idx < VOICES.len() => Ok(Some(idx)),
        Some(idx) => Err(format!(
            "Kokoro voice index {idx} is out of range (expected 0..{})",
            VOICES.len()
        )
        .into()),
        None => Ok(None),
    }
}

/// Choose the next unused non-chair Kokoro voice index for a newly added director.
pub fn next_available_voice_index(roster: &[DirectorSeat], chair_voice: Option<usize>) -> usize {
    for idx in 1..VOICES.len() {
        if chair_voice == Some(idx) {
            continue;
        }
        if roster.iter().all(|seat| seat.voice_index != Some(idx)) {
            return idx;
        }
    }
    (roster.len() % (VOICES.len() - 1)) + 1
}

/// Normalize a director name into a stable lowercase slug identifier.
pub fn seat_slug(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

/// Clean markdown and irregular whitespace so screen-free TTS speaks naturally.
pub fn sanitize_for_speech(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = true;
    for line in text.lines() {
        let trimmed = line
            .trim()
            .trim_start_matches(['#', '*', '-', '•', '>'])
            .trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() && !prev_space {
            out.push(' ');
            prev_space = true;
        }
        for ch in trimmed.chars() {
            if matches!(ch, '*' | '`' | '_' | '~') {
                continue;
            }
            if ch.is_whitespace() {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                out.push(ch);
                prev_space = false;
            }
        }
    }
    out.trim().to_owned()
}

/// Clip spoken text cleanly on a word boundary within `max_chars`.
pub fn clip_spoken(text: &str, max_chars: usize) -> String {
    let clean = sanitize_for_speech(text);
    if max_chars == 0 || clean.len() <= max_chars {
        return clean;
    }
    let limit = clean.floor_char_boundary(max_chars.saturating_sub(1));
    let slice = &clean[..limit];
    let cut = slice
        .rfind(['.', '!', '?'])
        .filter(|&i| i >= limit / 2)
        .map(|i| i + 1)
        .or_else(|| slice.rfind(' ').filter(|&i| i >= limit / 3))
        .unwrap_or(limit);
    let head = clean[..cut].trim_end_matches([',', ';', ':', ' ']);
    if head.ends_with(['.', '!', '?']) {
        head.to_owned()
    } else {
        format!("{head}…")
    }
}

/// Format a concise spoken utterance with explicit speaker attribution.
pub fn format_spoken_attribution(speaker_name: &str, body: &str, max_chars: usize) -> String {
    let clean_body = sanitize_for_speech(body);
    if clean_body.is_empty() {
        return speaker_name.trim().to_owned();
    }
    let speaker = speaker_name.trim();
    let prefix = format!("{speaker}:");
    let combined = if speaker.is_empty()
        || clean_body
            .to_ascii_lowercase()
            .starts_with(&prefix.to_ascii_lowercase())
    {
        clean_body
    } else {
        format!("{speaker}: {clean_body}")
    };
    clip_spoken(&combined, max_chars)
}

/// Redact credential-like text before storing transcripts on disk.
pub(crate) fn redact_for_storage(text: &str) -> String {
    if crate::privacy::sensitive(text) {
        "[redacted sensitive detail]".to_owned()
    } else {
        text.to_owned()
    }
}

/// A single seat on the Voice Board of Directors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorSeat {
    pub id: String,
    pub name: String,
    pub title: String,
    pub mandate: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub builtin: bool,
}

impl DirectorSeat {
    /// Default five-seat Grok Bot executive board with distinct Kokoro voices.
    pub fn default_roster() -> Vec<Self> {
        vec![
            Self {
                id: "strategist".into(),
                name: "Strategist".into(),
                title: "Chief Strategist".into(),
                mandate: "Evaluate long-term positioning, leverage, competitive moat, and second-order effects.".into(),
                voice_index: Some(9), // bm_george (George)
                model_hint: None,
                aliases: vec!["strategy".into(), "vision".into(), "chief strategist".into()],
                builtin: true,
            },
            Self {
                id: "engineer".into(),
                name: "Engineer".into(),
                title: "Principal Engineer".into(),
                mandate: "Evaluate technical feasibility, architecture simplicity, failure modes, latency, and Rust craftsmanship.".into(),
                voice_index: Some(5), // am_adam (Adam)
                model_hint: None,
                aliases: vec![
                    "engineering".into(),
                    "architect".into(),
                    "tech".into(),
                    "cto".into(),
                    "principal engineer".into(),
                ],
                builtin: true,
            },
            Self {
                id: "skeptic".into(),
                name: "Skeptic".into(),
                title: "Chief Skeptic".into(),
                mandate: "Stress-test hidden assumptions, surface security and execution risks, and run a sharp pre-mortem.".into(),
                voice_index: Some(7), // bf_emma (Emma)
                model_hint: None,
                aliases: vec![
                    "critic".into(),
                    "devils advocate".into(),
                    "devil advocate".into(),
                    "risk".into(),
                    "red team".into(),
                ],
                builtin: true,
            },
            Self {
                id: "operator".into(),
                name: "Operator".into(),
                title: "Chief Operator".into(),
                mandate: "Evaluate execution sequence, milestones, resource cost, dependencies, and day-two reliability.".into(),
                voice_index: Some(6), // am_michael (Michael)
                model_hint: None,
                aliases: vec![
                    "ops".into(),
                    "operations".into(),
                    "coo".into(),
                    "execution".into(),
                ],
                builtin: true,
            },
            Self {
                id: "product".into(),
                name: "Product".into(),
                title: "Head of Product".into(),
                mandate: "Evaluate user clarity, screen-free voice ergonomics, scope focus, and immediate customer value.".into(),
                voice_index: Some(3), // af_sarah (Sarah)
                model_hint: None,
                aliases: vec![
                    "pm".into(),
                    "ux".into(),
                    "product lead".into(),
                    "head of product".into(),
                ],
                builtin: true,
            },
        ]
    }

    /// Construct a validated custom director seat.
    pub fn custom(
        name: impl Into<String>,
        mandate: Option<String>,
        voice_index: Option<usize>,
        model_hint: Option<String>,
    ) -> Result<Self> {
        let raw_name = name.into();
        let cleaned_name = raw_name.trim();
        if cleaned_name.is_empty() {
            return Err("Director name cannot be empty".into());
        }
        if crate::privacy::sensitive(cleaned_name) {
            return Err("Director name cannot contain credentials or secrets".into());
        }
        if cleaned_name.len() > 48 {
            return Err("Director name is too long (maximum 48 characters)".into());
        }
        let id = seat_slug(cleaned_name);
        if id.is_empty() {
            return Err("Director name must include letters or digits".into());
        }
        let voice_index = validate_voice_index(voice_index)?;
        let display_name = title_case_label(cleaned_name);
        let raw_mandate = mandate
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        if raw_mandate
            .as_deref()
            .is_some_and(crate::privacy::sensitive)
        {
            return Err("Director mandate cannot contain credentials or secrets".into());
        }
        let mandate_text = raw_mandate.unwrap_or_else(|| {
            format!(
                "Represent the {display_name} perspective concisely with clear tradeoffs and actionable advice."
            )
        });
        let model_hint = model_hint
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        if model_hint
            .as_deref()
            .is_some_and(crate::privacy::sensitive)
        {
            return Err("Director model hint cannot contain credentials or secrets".into());
        }
        Ok(Self {
            id,
            name: display_name.clone(),
            title: format!("{display_name} Director"),
            mandate: mandate_text,
            voice_index,
            model_hint,
            aliases: Vec::new(),
            builtin: false,
        })
    }

    /// Kokoro voice key (e.g. `"bm_george"`) if configured.
    pub fn kokoro_voice_key(&self) -> Option<&'static str> {
        self.voice_index.and_then(|idx| VOICES.get(idx).copied())
    }

    /// Friendly BurnOS Kokoro voice name (e.g. `"George"`) if configured.
    pub fn kokoro_voice_label(&self) -> Option<&'static str> {
        self.voice_index.and_then(|idx| NAMES.get(idx).copied())
    }

    /// Check whether a spoken reference matches this seat.
    pub fn matches_query(&self, query: &str) -> bool {
        let q = clean_seat_query(query);
        if q.is_empty() {
            return false;
        }
        if q == self.id || q == self.id.replace('-', " ") {
            return true;
        }
        if q == normal(&self.name) || q == normal(&self.title) {
            return true;
        }
        self.aliases.iter().any(|alias| normal(alias) == q)
    }
}

fn title_case_label(raw: &str) -> String {
    raw.split_whitespace()
        .map(|word| {
            if word.chars().all(|c| !c.is_ascii_lowercase()) && word.len() <= 5 {
                // Preserve acronyms like CFO, CTO, QA, UX.
                word.to_owned()
            } else {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => {
                        let mut out = String::new();
                        out.extend(first.to_uppercase());
                        out.push_str(chars.as_str());
                        out
                    }
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Strip articles and seat/director nouns from a spoken target reference.
pub(crate) fn clean_seat_query(raw: &str) -> String {
    let mut s = normal(raw);
    for prefix in [
        "the ",
        "director ",
        "seat ",
        "our ",
        "my ",
        "board member ",
        "member ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim().to_owned();
        }
    }
    for suffix in [" director", " seat", " member"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest.trim().to_owned();
        }
    }
    s
}

/// Resolve a spoken director reference against the current board roster.
pub fn resolve_director<'a>(roster: &'a [DirectorSeat], query: &str) -> Option<&'a DirectorSeat> {
    let q = clean_seat_query(query);
    if q.is_empty() {
        return None;
    }
    if let Some(exact) = roster.iter().find(|seat| seat.matches_query(&q)) {
        return Some(exact);
    }
    let prefix_matches: Vec<&DirectorSeat> = roster
        .iter()
        .filter(|seat| {
            normal(&seat.name).starts_with(&q)
                || seat.id.starts_with(&q)
                || seat.aliases.iter().any(|a| normal(a).starts_with(&q))
        })
        .collect();
    if prefix_matches.len() == 1 {
        return Some(prefix_matches[0]);
    }
    None
}

/// Priority of a queued speaker on the voice floor.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnPriority {
    #[default]
    NormalRound,
    ChairDirected,
}

/// Queued request for one director to take the voice floor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRequest {
    pub seat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub priority: TurnPriority,
}

/// The sole active speaker holding the voice floor right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSpeaker {
    pub seat_id: String,
    pub speaker_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
    pub generation: u64,
    pub turn_id: u64,
    pub started_at: u64,
}

/// Strict one-speaker-at-a-time voice floor turn queue.
///
/// At most one [`ActiveSpeaker`] may hold the floor at any instant. Every
/// interrupt, yield, pause, or clear advances `generation` so any in-flight
/// playback or stale callback is rejected before it can speak or release
/// another speaker's floor.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceTurnQueue {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<ActiveSpeaker>,
    #[serde(default)]
    pending: VecDeque<TurnRequest>,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    next_turn_id: u64,
    #[serde(default)]
    paused: bool,
}

impl VoiceTurnQueue {
    /// Create a fresh idle queue at generation 0.
    pub fn new() -> Self {
        Self::default()
    }

    /// Currently speaking director, if the floor is occupied.
    pub fn active_speaker(&self) -> Option<&ActiveSpeaker> {
        self.active.as_ref()
    }

    /// True whenever a speaker currently holds the voice floor.
    pub fn is_floor_busy(&self) -> bool {
        self.active.is_some()
    }

    /// Monotonic floor generation counter incremented on every stop/yield/interrupt.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True while the turn queue is paused.
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Number of queued speakers waiting for the floor.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Ordered slice-like view of queued speaker IDs.
    pub fn pending_requests(&self) -> &VecDeque<TurnRequest> {
        &self.pending
    }

    /// Append a director to the back of the voice turn queue.
    pub fn enqueue(&mut self, seat_id: impl Into<String>, prompt: Option<String>) -> Result<()> {
        if self.pending.len() >= MAX_QUEUE_DEPTH {
            return Err("Voice turn queue is full".into());
        }
        let seat_id = seat_id.into();
        self.pending.push_back(TurnRequest {
            seat_id,
            prompt,
            priority: TurnPriority::NormalRound,
        });
        Ok(())
    }

    /// Place a Chair-directed speaker at the front of the queue.
    pub fn enqueue_next(
        &mut self,
        seat_id: impl Into<String>,
        prompt: Option<String>,
    ) -> Result<()> {
        if self.pending.len() >= MAX_QUEUE_DEPTH {
            return Err("Voice turn queue is full".into());
        }
        let seat_id = seat_id.into();
        self.pending.push_front(TurnRequest {
            seat_id,
            prompt,
            priority: TurnPriority::ChairDirected,
        });
        Ok(())
    }

    /// Pop the next queued speaker only when the floor is completely free and unpaused.
    pub fn pop_next_if_free(&mut self) -> Option<TurnRequest> {
        if self.paused || self.active.is_some() {
            return None;
        }
        self.pending.pop_front()
    }

    /// Acquire exclusive ownership of the voice floor for `seat`.
    ///
    /// Returns an error if the queue is paused or another speaker already holds the floor.
    pub fn claim_floor(&mut self, seat: &DirectorSeat, timestamp: u64) -> Result<ActiveSpeaker> {
        if self.paused {
            return Err("The board is paused; resume before giving a director the floor".into());
        }
        if let Some(current) = &self.active {
            return Err(format!(
                "{} currently holds the voice floor; yield or finish before seating {}",
                current.speaker_name, seat.name
            )
            .into());
        }
        self.next_turn_id += 1;
        let active = ActiveSpeaker {
            seat_id: seat.id.clone(),
            speaker_name: seat.name.clone(),
            voice_index: seat.voice_index,
            generation: self.generation,
            turn_id: self.next_turn_id,
            started_at: timestamp,
        };
        self.active = Some(active.clone());
        Ok(active)
    }

    /// Release the voice floor when playback completes for `generation`.
    /// Stale generations are ignored and return `false`.
    pub fn release_floor(&mut self, generation: u64) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|speaker| speaker.generation == generation)
        {
            self.active = None;
            true
        } else {
            false
        }
    }

    /// Yield the current speaker immediately, advancing generation while keeping pending speakers.
    pub fn yield_current(&mut self) -> (Option<ActiveSpeaker>, u64) {
        self.generation += 1;
        let previous = self.active.take();
        (previous, self.generation)
    }

    /// Chair interrupt: vacate the floor immediately, advance generation, and optionally clear queue.
    pub fn interrupt_for_chair(&mut self, clear_pending: bool) -> (Option<ActiveSpeaker>, u64) {
        self.generation += 1;
        let previous = self.active.take();
        if clear_pending {
            self.pending.clear();
        }
        (previous, self.generation)
    }

    /// Pause deliberation, vacating any active audio and advancing generation.
    pub fn pause(&mut self) -> (Option<ActiveSpeaker>, u64) {
        self.paused = true;
        self.generation += 1;
        let previous = self.active.take();
        (previous, self.generation)
    }

    /// Resume a paused deliberation queue.
    pub fn resume(&mut self) {
        self.paused = false;
    }

    /// Remove a director from the queue and vacate the floor if they were speaking.
    pub fn remove_seat(&mut self, seat_id: &str) -> bool {
        let mut removed = false;
        let before = self.pending.len();
        self.pending.retain(|req| req.seat_id != seat_id);
        if self.pending.len() != before {
            removed = true;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|speaker| speaker.seat_id == seat_id)
        {
            self.active = None;
            self.generation += 1;
            removed = true;
        }
        removed
    }

    /// Clear active speaker and all queued turns, advancing generation.
    pub fn clear(&mut self) -> u64 {
        self.active = None;
        self.pending.clear();
        self.paused = false;
        self.generation += 1;
        self.generation
    }

    /// On reload from disk, drop any stale in-flight active speaker and bump generation.
    pub(crate) fn clear_stale_active_after_reload(&mut self) {
        if self.active.take().is_some() {
            self.generation += 1;
        }
    }
}

/// Classification of a spoken utterance for captions, TTS cadence, and UI routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UtteranceKind {
    ChairAnnouncement,
    DirectorStatement,
    DirectorVote,
    ChairSynthesis,
    DecisionRecord,
    StatusNotice,
}

/// One atomic spoken utterance attributed to a single speaker with an optional Kokoro voice hint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenUtterance {
    pub turn_id: u64,
    pub generation: u64,
    pub speaker_id: String,
    pub speaker_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
    pub kind: UtteranceKind,
    pub text: String,
    pub spoken: String,
    pub created_at: u64,
}

impl SpokenUtterance {
    /// Construct an attributed screen-free utterance.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        turn_id: u64,
        generation: u64,
        speaker_id: impl Into<String>,
        speaker_name: impl Into<String>,
        voice_index: Option<usize>,
        kind: UtteranceKind,
        text: impl Into<String>,
        max_spoken_chars: usize,
        created_at: u64,
    ) -> Self {
        let speaker_id = speaker_id.into();
        let speaker_name = speaker_name.into();
        let text = sanitize_for_speech(&text.into());
        let spoken = format_spoken_attribution(&speaker_name, &text, max_spoken_chars);
        Self {
            turn_id,
            generation,
            speaker_id,
            speaker_name,
            voice_index,
            kind,
            text,
            spoken,
            created_at,
        }
    }

    /// Kokoro voice key if a voice hint is set.
    pub fn voice_key(&self) -> Option<&'static str> {
        self.voice_index.and_then(|idx| VOICES.get(idx).copied())
    }
}

/// Position cast by a director or the Chair during a formal board vote.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoteStance {
    Approve,
    Conditional,
    Reject,
    Abstain,
}

impl VoteStance {
    /// Short spoken label for TTS readouts.
    pub fn spoken_label(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Conditional => "approve with conditions",
            Self::Reject => "reject",
            Self::Abstain => "abstain",
        }
    }
}

/// Single ballot cast on a motion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteBallot {
    pub voter_id: String,
    pub voter_name: String,
    #[serde(default)]
    pub is_chair: bool,
    pub stance: VoteStance,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
    pub timestamp: u64,
}

/// Outcome of a board vote tally.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoteOutcome {
    Passed,
    Rejected,
    Tied,
    NoQuorum,
}

impl VoteOutcome {
    /// Short spoken outcome description.
    pub fn spoken_label(self) -> &'static str {
        match self {
            Self::Passed => "passes",
            Self::Rejected => "fails",
            Self::Tied => "is tied",
            Self::NoQuorum => "has no decisive ballots",
        }
    }
}

/// Aggregate count of ballots on a motion.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteTally {
    pub approve: usize,
    pub conditional: usize,
    pub reject: usize,
    pub abstain: usize,
    pub outcome: Option<VoteOutcome>,
}

impl VoteTally {
    /// Compute tally counts and outcome from a slice of ballots.
    pub fn from_ballots(ballots: &[VoteBallot]) -> Self {
        let mut tally = Self::default();
        for ballot in ballots {
            match ballot.stance {
                VoteStance::Approve => tally.approve += 1,
                VoteStance::Conditional => tally.conditional += 1,
                VoteStance::Reject => tally.reject += 1,
                VoteStance::Abstain => tally.abstain += 1,
            }
        }
        let in_favor = tally.approve + tally.conditional;
        let outcome = if in_favor == 0 && tally.reject == 0 {
            VoteOutcome::NoQuorum
        } else if in_favor > tally.reject {
            VoteOutcome::Passed
        } else if tally.reject > in_favor {
            VoteOutcome::Rejected
        } else {
            VoteOutcome::Tied
        };
        tally.outcome = Some(outcome);
        tally
    }

    /// Outcome value with `NoQuorum` fallback.
    pub fn resolved_outcome(&self) -> VoteOutcome {
        self.outcome.unwrap_or(VoteOutcome::NoQuorum)
    }

    /// Concise screen-free spoken tally summary.
    pub fn spoken_summary(&self, motion: &str) -> String {
        let mut parts = Vec::new();
        parts.push(format!("{} approve", self.approve));
        if self.conditional > 0 {
            parts.push(format!("{} conditional", self.conditional));
        }
        parts.push(format!("{} reject", self.reject));
        if self.abstain > 0 {
            parts.push(format!("{} abstain", self.abstain));
        }
        let counts = parts.join(", ");
        let outcome = self.resolved_outcome().spoken_label();
        format!("Vote on {motion}: {counts}. Motion {outcome}.")
    }
}

/// Complete record of a board vote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteRecord {
    pub id: u64,
    pub motion: String,
    pub ballots: Vec<VoteBallot>,
    pub tally: VoteTally,
    pub called_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<u64>,
}

impl VoteRecord {
    /// Create a fresh vote record for `motion`.
    pub fn new(id: u64, motion: impl Into<String>, called_at: u64) -> Self {
        Self {
            id,
            motion: motion.into(),
            ballots: Vec::new(),
            tally: VoteTally::default(),
            called_at,
            closed_at: None,
        }
    }

    /// Insert or replace a voter's ballot and recompute the tally.
    pub fn record_ballot(&mut self, ballot: VoteBallot) {
        if let Some(existing) = self
            .ballots
            .iter_mut()
            .find(|b| b.voter_id == ballot.voter_id)
        {
            *existing = ballot;
        } else {
            self.ballots.push(ballot);
        }
        self.tally = VoteTally::from_ballots(&self.ballots);
    }

    /// Spoken summary of this vote record.
    pub fn spoken_report(&self) -> String {
        self.tally.spoken_summary(&self.motion)
    }
}

/// Recorded director or chair contribution within a deliberation session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardTurn {
    pub turn_id: u64,
    pub round: u32,
    pub speaker_id: String,
    pub speaker_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    pub statement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_point: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
    pub timestamp: u64,
}

/// Automatic Chair synthesis distilled from deliberation turns and optional vote.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChairSynthesis {
    pub chair_name: String,
    pub topic: String,
    #[serde(default)]
    pub consensus: Vec<String>,
    #[serde(default)]
    pub tensions: Vec<String>,
    pub recommendation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_summary: Option<String>,
    pub spoken_summary: String,
    pub generated_at: u64,
}

/// Lifecycle state of a board session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    Active,
    Paused,
    Adjourned,
}

/// Active or paused deliberation session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSession {
    pub id: u64,
    pub topic: String,
    pub chair_name: String,
    pub status: SessionStatus,
    pub round: u32,
    pub seated_ids: Vec<String>,
    #[serde(default)]
    pub queue: VoiceTurnQueue,
    #[serde(default)]
    pub turns: Vec<BoardTurn>,
    #[serde(default)]
    pub votes: Vec<VoteRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synthesis: Option<ChairSynthesis>,
    pub started_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjourned_at: Option<u64>,
}

/// Permanent archived board decision stored in the profile JSON store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub id: u64,
    pub session_id: u64,
    pub topic: String,
    pub chair_name: String,
    pub decision: String,
    pub synthesis: ChairSynthesis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote: Option<VoteRecord>,
    #[serde(default)]
    pub directors: Vec<String>,
    pub decided_at: u64,
}

impl DecisionRecord {
    /// Concise screen-free spoken readout of a past board decision.
    pub fn spoken_brief(&self) -> String {
        let clean_decision = self.decision.trim().trim_end_matches('.');
        let vote_note = self
            .vote
            .as_ref()
            .map(|v| format!(" {}", v.spoken_report()))
            .unwrap_or_default();
        format!(
            "Decision {} on {}: {}.{}",
            self.id, self.topic, clean_decision, vote_note
        )
    }
}

/// Compact representation of an earlier turn passed into a director's context.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSummary {
    pub speaker_id: String,
    pub speaker_name: String,
    pub statement: String,
}

/// Context passed to a [`DirectorResponder`] when requesting a statement or ballot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorContext {
    pub chair_name: String,
    pub topic: String,
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default)]
    pub recent_turns: Vec<TurnSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<String>,
    pub max_spoken_chars: usize,
}

/// Structured output returned by a [`DirectorResponder`] for one director's turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectorResponse {
    pub statement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stance: Option<VoteStance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_point: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
}

/// Injectable inference boundary so `Harness` can route each director seat to
/// local Qwen3 or a configured cloud provider while tests run deterministically offline.
pub trait DirectorResponder {
    /// Generate one concise director statement given the seat persona and deliberation context.
    fn respond(&self, seat: &DirectorSeat, context: &DirectorContext) -> Result<DirectorResponse>;

    /// Cast a structured vote ballot on `motion`. Defaults to deriving a ballot from `respond()`.
    fn vote(
        &self,
        seat: &DirectorSeat,
        motion: &str,
        context: &DirectorContext,
    ) -> Result<VoteBallot> {
        let mut vote_ctx = context.clone();
        vote_ctx.motion = Some(motion.to_owned());
        let response = self.respond(seat, &vote_ctx)?;
        let stance = response.stance.unwrap_or(VoteStance::Approve);
        Ok(VoteBallot {
            voter_id: seat.id.clone(),
            voter_name: seat.name.clone(),
            is_chair: false,
            stance,
            rationale: clip_spoken(&response.statement, context.max_spoken_chars),
            voice_index: seat.voice_index,
            timestamp: now(),
        })
    }

    /// Synthesize deliberation turns and an optional vote tally into a Chair summary.
    fn synthesize(
        &self,
        chair_name: &str,
        topic: &str,
        turns: &[BoardTurn],
        vote: Option<&VoteRecord>,
    ) -> Result<ChairSynthesis> {
        Ok(synthesize_deterministic(chair_name, topic, turns, vote))
    }
}

/// Deterministic, screen-free Chair synthesis usable offline without extra model calls.
pub fn synthesize_deterministic(
    chair_name: &str,
    topic: &str,
    turns: &[BoardTurn],
    vote: Option<&VoteRecord>,
) -> ChairSynthesis {
    let mut consensus = Vec::new();
    let mut tensions = Vec::new();

    for turn in turns.iter().filter(|t| t.speaker_id != "chair") {
        let summary_line = turn
            .key_point
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(sanitize_for_speech)
            .unwrap_or_else(|| clip_spoken(&turn.statement, 110));
        let entry = format!("{}: {}", turn.speaker_name, summary_line);
        let lower = summary_line.to_ascii_lowercase();
        let is_tension = turn.speaker_id == "skeptic"
            || lower.contains("risk")
            || lower.contains("concern")
            || lower.contains("caution")
            || lower.contains("fail")
            || lower.contains("block")
            || lower.contains("avoid");
        if is_tension {
            if tensions.len() < 3 {
                tensions.push(entry);
            }
        } else if consensus.len() < 3 {
            consensus.push(entry);
        }
    }

    if let Some(record) = vote {
        for ballot in &record.ballots {
            if matches!(ballot.stance, VoteStance::Reject | VoteStance::Conditional)
                && tensions.len() < 4
            {
                let line = format!(
                    "{} ({}): {}",
                    ballot.voter_name,
                    ballot.stance.spoken_label(),
                    clip_spoken(&ballot.rationale, 90)
                );
                if !tensions.contains(&line) {
                    tensions.push(line);
                }
            }
        }
    }

    let vote_summary = vote.map(VoteRecord::spoken_report);
    let recommendation = match vote.map(|v| v.tally.resolved_outcome()) {
        Some(VoteOutcome::Passed) => {
            if tensions.is_empty() {
                format!("Proceed on {topic} with board alignment.")
            } else {
                format!("Proceed on {topic} while addressing the raised guardrails.")
            }
        }
        Some(VoteOutcome::Rejected) => {
            format!("Hold off on {topic} until the blocking objections are resolved.")
        }
        Some(VoteOutcome::Tied) => {
            format!("Board is split on {topic}; Chair {chair_name} can cast the tie-breaking vote.")
        }
        Some(VoteOutcome::NoQuorum) => {
            format!("Gather more input before deciding on {topic}.")
        }
        None => {
            if turns.is_empty() {
                format!("No director input yet on {topic}; call on a director or start a round.")
            } else if tensions.is_empty() {
                format!(
                    "Directors align on moving forward with {topic}; ready for a vote or adjournment."
                )
            } else {
                format!(
                    "Balance momentum on {topic} against the risk checks raised, then call a vote or adjourn."
                )
            }
        }
    };

    let spoken_summary = {
        let mut parts = Vec::new();
        parts.push(format!("Chair summary for {chair_name} on {topic}."));
        if let Some(vs) = &vote_summary {
            parts.push(vs.clone());
        } else if !turns.is_empty() {
            let unique_speakers: Vec<&str> = {
                let mut seen = Vec::new();
                for t in turns.iter().filter(|t| t.speaker_id != "chair") {
                    if !seen.contains(&t.speaker_name.as_str()) {
                        seen.push(t.speaker_name.as_str());
                    }
                }
                seen
            };
            parts.push(format!(
                "{} directors weighed in: {}.",
                unique_speakers.len(),
                unique_speakers.join(", ")
            ));
        }
        if let Some(first_consensus) = consensus.first() {
            parts.push(format!("Key signal: {first_consensus}."));
        }
        if let Some(first_tension) = tensions.first() {
            parts.push(format!("Watchout: {first_tension}."));
        }
        parts.push(recommendation.clone());
        clip_spoken(&parts.join(" "), 260)
    };

    ChairSynthesis {
        chair_name: chair_name.to_owned(),
        topic: topic.to_owned(),
        consensus,
        tensions,
        recommendation,
        vote_summary,
        spoken_summary,
        generated_at: now(),
    }
}

/// Built-in zero-network deterministic responder for offline board deliberation and tests.
#[derive(Clone, Debug, Default)]
pub struct OfflineBoardResponder;

impl OfflineBoardResponder {
    fn risky_motion(text: &str) -> bool {
        let lower = normal(text);
        [
            "skip tests",
            "without tests",
            "disable security",
            "bypass security",
            "rush without",
            "no backup",
            "untested",
            "remove approvals",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    }
}

impl DirectorResponder for OfflineBoardResponder {
    fn respond(&self, seat: &DirectorSeat, context: &DirectorContext) -> Result<DirectorResponse> {
        let focus = context
            .prompt
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(context.motion.as_deref())
            .unwrap_or(&context.topic);
        let risky = Self::risky_motion(focus) || Self::risky_motion(&context.topic);
        let prior_note = context
            .recent_turns
            .last()
            .map(|t| format!(" Building on {}'s point,", t.speaker_name))
            .unwrap_or_default();

        let (statement, key_point, stance) = match seat.id.as_str() {
            "strategist" => (
                format!(
                    "On {focus}, anchor on long-term leverage and reversible bets.{prior_note}"
                ),
                format!("Anchor {focus} on long-term leverage and reversible bets"),
                if risky {
                    VoteStance::Conditional
                } else {
                    VoteStance::Approve
                },
            ),
            "engineer" => (
                format!(
                    "For {focus}, keep the architecture deterministic, narrow the blast radius, and verify every invariant offline."
                ),
                format!("Keep {focus} deterministic with tight failure boundaries"),
                if risky {
                    VoteStance::Reject
                } else {
                    VoteStance::Approve
                },
            ),
            "skeptic" => (
                format!(
                    "My concern on {focus} is silent failure and unvalidated assumptions. Require a rollback path and concrete proof."
                ),
                format!("Require rollback proof and address risk on {focus}"),
                if risky {
                    VoteStance::Reject
                } else {
                    VoteStance::Conditional
                },
            ),
            "operator" => (
                format!(
                    "To execute {focus}, stage one measurable milestone first with a single owner before scaling."
                ),
                format!("Stage {focus} in one measurable milestone first"),
                if risky {
                    VoteStance::Reject
                } else {
                    VoteStance::Approve
                },
            ),
            "product" => (
                format!(
                    "From the user's seat on {focus}, keep the spoken flow effortless and make the next action clear without a screen."
                ),
                format!("Keep {focus} effortless and clear without a screen"),
                if risky {
                    VoteStance::Conditional
                } else {
                    VoteStance::Approve
                },
            ),
            _ => (
                format!(
                    "From the {} perspective on {focus}, apply our mandate directly: {}",
                    seat.name,
                    clip_spoken(&seat.mandate, 110)
                ),
                format!("Apply {} perspective to {focus}", seat.name),
                if risky {
                    VoteStance::Conditional
                } else {
                    VoteStance::Approve
                },
            ),
        };

        Ok(DirectorResponse {
            statement: clip_spoken(&statement, context.max_spoken_chars),
            stance: Some(stance),
            key_point: Some(key_point),
            model_used: seat
                .model_hint
                .clone()
                .or_else(|| Some("offline:deterministic".into())),
        })
    }
}

/// Recorded invocation captured by [`MockDirectorResponder`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedResponderCall {
    pub seat_id: String,
    pub model_hint: Option<String>,
    pub round: u32,
    pub topic: String,
    pub prompt: Option<String>,
    pub motion: Option<String>,
    pub history_len: usize,
}

/// Deterministic mock responder for integration and unit tests.
///
/// Supports per-seat scripted responses, scripted votes, injected errors,
/// custom synthesis, and full call recording.
#[derive(Default)]
pub struct MockDirectorResponder {
    responses: Mutex<BTreeMap<String, VecDeque<DirectorResponse>>>,
    votes: Mutex<BTreeMap<String, VoteStance>>,
    failures: Mutex<BTreeMap<String, String>>,
    synthesis: Mutex<Option<ChairSynthesis>>,
    calls: Mutex<Vec<RecordedResponderCall>>,
    fallback: OfflineBoardResponder,
}

impl MockDirectorResponder {
    /// Create an empty mock responder that falls back to [`OfflineBoardResponder`] for unscripted seats.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a scripted response for `seat_id`.
    pub fn script_response(&self, seat_id: &str, response: DirectorResponse) {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(seat_slug(seat_id))
            .or_default()
            .push_back(response);
    }

    /// Script a fixed vote stance for `seat_id`.
    pub fn script_vote(&self, seat_id: &str, stance: VoteStance) {
        self.votes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seat_slug(seat_id), stance);
    }

    /// Cause `seat_id` to fail with `message` when invoked.
    pub fn fail_seat(&self, seat_id: &str, message: impl Into<String>) {
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(seat_slug(seat_id), message.into());
    }

    /// Override `synthesize()` with a canned [`ChairSynthesis`].
    pub fn script_synthesis(&self, synthesis: ChairSynthesis) {
        *self.synthesis.lock().unwrap_or_else(|e| e.into_inner()) = Some(synthesis);
    }

    /// Return all recorded invocations in call order.
    pub fn recorded_calls(&self) -> Vec<RecordedResponderCall> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl DirectorResponder for MockDirectorResponder {
    fn respond(&self, seat: &DirectorSeat, context: &DirectorContext) -> Result<DirectorResponse> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedResponderCall {
                seat_id: seat.id.clone(),
                model_hint: seat.model_hint.clone(),
                round: context.round,
                topic: context.topic.clone(),
                prompt: context.prompt.clone(),
                motion: context.motion.clone(),
                history_len: context.recent_turns.len(),
            });

        if let Some(err) = self
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&seat.id)
        {
            return Err(err.clone().into());
        }

        if let Some(scripted) = self
            .responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&seat.id)
            .and_then(|queue| {
                if queue.len() > 1 {
                    queue.pop_front()
                } else {
                    queue.front().cloned()
                }
            })
        {
            return Ok(scripted);
        }

        self.fallback.respond(seat, context)
    }

    fn vote(
        &self,
        seat: &DirectorSeat,
        motion: &str,
        context: &DirectorContext,
    ) -> Result<VoteBallot> {
        let mut vote_ctx = context.clone();
        vote_ctx.motion = Some(motion.to_owned());
        let response = self.respond(seat, &vote_ctx)?;
        let stance = self
            .votes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&seat.id)
            .copied()
            .or(response.stance)
            .unwrap_or(VoteStance::Approve);
        Ok(VoteBallot {
            voter_id: seat.id.clone(),
            voter_name: seat.name.clone(),
            is_chair: false,
            stance,
            rationale: clip_spoken(&response.statement, context.max_spoken_chars),
            voice_index: seat.voice_index,
            timestamp: now(),
        })
    }

    fn synthesize(
        &self,
        chair_name: &str,
        topic: &str,
        turns: &[BoardTurn],
        vote: Option<&VoteRecord>,
    ) -> Result<ChairSynthesis> {
        if let Some(canned) = self
            .synthesis
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(canned);
        }
        Ok(synthesize_deterministic(chair_name, topic, turns, vote))
    }
}
