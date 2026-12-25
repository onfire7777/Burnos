//! Grok Bot style Voice Board of Directors for BurnOS 2.0 (Chair: Jake).
//!
//! 100% screen-free voice deliberation with customizable director seats,
//! strict one-speaker-at-a-time floor arbitration, concise spoken attribution
//! with optional Kokoro voice-index hints, automatic Chair synthesis, formal
//! roll-call voting, injectable [`DirectorResponder`] models, and atomic JSON
//! persistence in a caller-supplied profile directory.
#![forbid(unsafe_code)]

pub mod chair;
pub mod deliberation;

#[cfg(test)]
mod tests;

pub use chair::{BoardCommand, parse_voice_command, parse_voice_command_with_context};
pub use deliberation::{
    ActiveSpeaker, BOARD_STYLE, BoardSession, BoardTurn, ChairSynthesis, DEFAULT_CHAIR_NAME,
    DEFAULT_MAX_SPOKEN_CHARS, DecisionRecord, DirectorContext, DirectorResponder,
    DirectorResponse, DirectorSeat, MAX_DECISIONS, MAX_DIRECTORS, MAX_QUEUE_DEPTH,
    MAX_TURNS_PER_SESSION, MockDirectorResponder, OfflineBoardResponder, RecordedResponderCall,
    SessionStatus, SpokenUtterance, TurnPriority, TurnRequest, TurnSummary, UtteranceKind,
    VoiceTurnQueue, VoteBallot, VoteOutcome, VoteRecord, VoteStance, VoteTally, clip_spoken,
    format_spoken_attribution, next_available_voice_index, resolve_director, resolve_kokoro_voice,
    sanitize_for_speech, seat_slug, synthesize_deterministic, validate_voice_index,
};

use crate::{
    Result,
    store::{atomic_write, now},
    tools::normal,
};
use deliberation::redact_for_storage;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Persisted JSON schema version for the Voice Board of Directors store.
pub const BOARD_SCHEMA_VERSION: u32 = 1;
/// Filename inside the caller-supplied profile directory.
pub const BOARD_STORE_FILENAME: &str = "board_directors.json";

/// Persistent board configuration (Chair identity, voice hint, and synthesis cadence).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardConfig {
    pub chair_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chair_voice_index: Option<usize>,
    pub style: String,
    pub max_spoken_chars: usize,
    pub auto_synthesize_after_round: bool,
}

impl Default for BoardConfig {
    fn default() -> Self {
        Self {
            chair_name: DEFAULT_CHAIR_NAME.to_owned(),
            chair_voice_index: Some(0), // Kokoro "af" (Original)
            style: BOARD_STYLE.to_owned(),
            max_spoken_chars: DEFAULT_MAX_SPOKEN_CHARS,
            auto_synthesize_after_round: true,
        }
    }
}

/// Complete serializable state stored in `<profile_dir>/board_directors.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoardStoreData {
    pub version: u32,
    pub next_session_id: u64,
    pub next_decision_id: u64,
    pub next_vote_id: u64,
    pub config: BoardConfig,
    pub roster: Vec<DirectorSeat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session: Option<BoardSession>,
    #[serde(default)]
    pub decisions: Vec<DecisionRecord>,
}

impl Default for BoardStoreData {
    fn default() -> Self {
        Self {
            version: BOARD_SCHEMA_VERSION,
            next_session_id: 1,
            next_decision_id: 1,
            next_vote_id: 1,
            config: BoardConfig::default(),
            roster: DirectorSeat::default_roster(),
            active_session: None,
            decisions: Vec::new(),
        }
    }
}

/// Atomic JSON persistence wrapper scoped to a caller-supplied profile directory.
#[derive(Clone, Debug)]
pub struct BoardStore {
    dir: PathBuf,
    path: PathBuf,
}

impl BoardStore {
    /// Open or initialize the persistent board store inside `profile_dir`.
    pub fn open(profile_dir: &Path) -> Result<(Self, BoardStoreData)> {
        fs::create_dir_all(profile_dir)?;
        let path = profile_dir.join(BOARD_STORE_FILENAME);
        if path.is_symlink() {
            return Err("Refusing to open symlinked board store file".into());
        }
        let mut data = if path.exists() {
            let bytes = fs::read(&path)?;
            if bytes.is_empty() {
                BoardStoreData::default()
            } else {
                let parsed = serde_json::from_slice::<BoardStoreData>(&bytes)
                    .map_err(|e| format!("Failed to parse board store JSON: {e}"))?;
                if parsed.version > BOARD_SCHEMA_VERSION {
                    return Err(format!(
                        "Unsupported board store schema version {} (expected <= {BOARD_SCHEMA_VERSION})",
                        parsed.version
                    )
                    .into());
                }
                parsed
            }
        } else {
            BoardStoreData::default()
        };

        if data.roster.is_empty() {
            data.roster = DirectorSeat::default_roster();
        }
        if data.config.chair_name.trim().is_empty() {
            data.config.chair_name = DEFAULT_CHAIR_NAME.to_owned();
        }
        if data.config.max_spoken_chars < 80 {
            data.config.max_spoken_chars = DEFAULT_MAX_SPOKEN_CHARS;
        }
        data.config.chair_voice_index = validate_voice_index(data.config.chair_voice_index)?;
        for seat in &mut data.roster {
            seat.voice_index = validate_voice_index(seat.voice_index)?;
        }
        if let Some(session) = &mut data.active_session {
            session.queue.clear_stale_active_after_reload();
        }
        if data.next_session_id == 0 {
            data.next_session_id = 1;
        }
        if data.next_decision_id == 0 {
            data.next_decision_id = 1;
        }
        if data.next_vote_id == 0 {
            data.next_vote_id = 1;
        }

        let store = Self {
            dir: profile_dir.to_owned(),
            path,
        };
        Ok((store, data))
    }

    /// Persist `data` atomically to `<profile_dir>/board_directors.json`.
    pub fn save(&self, data: &BoardStoreData) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        if self.path.is_symlink() {
            return Err("Refusing to write symlinked board store file".into());
        }
        let bytes = serde_json::to_vec_pretty(data)?;
        atomic_write(&self.path, &bytes)
    }

    /// File path of the persisted JSON store.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Voice-first response returned from a board operation for TTS playback and optional captions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardReply {
    /// Ordered sequence of single-speaker attributed utterances (never overlapping).
    pub utterances: Vec<SpokenUtterance>,
    /// Current speaker holding the voice floor after this command, if any.
    pub active_speaker: Option<ActiveSpeaker>,
    /// Current voice-floor generation counter for TTS cancellation checks.
    pub generation: u64,
    /// True when the caller must cancel any currently playing board audio first.
    pub interrupt_audio: bool,
    /// Session status after executing the command.
    pub session_status: Option<SessionStatus>,
    /// Latest Chair synthesis if generated by this command.
    pub synthesis: Option<ChairSynthesis>,
    /// Vote record if a vote was called, updated, or tallied.
    pub vote: Option<VoteRecord>,
    /// Archived decision record if the session was adjourned.
    pub decision: Option<DecisionRecord>,
}

impl BoardReply {
    /// Combined spoken script across all utterances in sequential playback order.
    ///
    /// For multi-ballot vote replies, leads with the upfront vote tally and
    /// compact per-director stances so screen-free TTS stays sentence-bounded
    /// within a single 300-byte spoken window while [`Self::utterances`] retains
    /// every individual director utterance and Kokoro voice hint.
    pub fn spoken_script(&self) -> String {
        if let Some(vote) = &self.vote
            && self.utterances.len() > 2
        {
            let chair_prefix = self
                .utterances
                .last()
                .map(|u| u.speaker_name.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Chair");
            let mut body = vote.spoken_report();
            if vote.tally.resolved_outcome() == VoteOutcome::Tied {
                let chair_only = chair_prefix.strip_prefix("Chair ").unwrap_or(chair_prefix);
                body.push_str(&format!(
                    " Chair {chair_only}, say chair votes yes or chair votes no to break the tie."
                ));
            }
            if !vote.ballots.is_empty() {
                let stances: Vec<String> = vote
                    .ballots
                    .iter()
                    .map(|b| format!("{} {}", b.voter_name, b.stance.spoken_label()))
                    .collect();
                let candidate = format!("{body} Ballots: {}.", stances.join(", "));
                let full_len = chair_prefix.len() + 2 + candidate.len();
                if full_len <= 295 {
                    body = candidate;
                }
            }
            return format_spoken_attribution(chair_prefix, &body, 295);
        }
        self.utterances
            .iter()
            .map(|u| u.spoken.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Spoken string of the primary (last) utterance, or empty string if none.
    pub fn primary_spoken(&self) -> &str {
        self.utterances
            .last()
            .map(|u| u.spoken.as_str())
            .unwrap_or("")
    }

    /// Kokoro voice index hint of the primary (last) utterance, if any.
    pub fn primary_voice_index(&self) -> Option<usize> {
        self.utterances.last().and_then(|u| u.voice_index)
    }
}

/// Stateful, persistent coordinator for the Voice Board of Directors.
#[derive(Clone, Debug)]
pub struct BoardRoom {
    store: BoardStore,
    data: BoardStoreData,
}

impl BoardRoom {
    /// Open or initialize the Voice Board of Directors in `profile_dir`.
    pub fn open(profile_dir: &Path) -> Result<Self> {
        let (store, data) = BoardStore::open(profile_dir)?;
        Ok(Self { store, data })
    }

    /// Open the board room and configure a custom Chair name (default is `"Jake"`).
    pub fn open_with_chair(profile_dir: &Path, chair_name: impl Into<String>) -> Result<Self> {
        let mut room = Self::open(profile_dir)?;
        room.set_chair_name(chair_name)?;
        Ok(room)
    }

    /// Path to `<profile_dir>/board_directors.json`.
    pub fn store_path(&self) -> &Path {
        self.store.path()
    }

    /// Current board configuration.
    pub fn config(&self) -> &BoardConfig {
        &self.data.config
    }

    /// Update the Chair name and persist immediately.
    pub fn set_chair_name(&mut self, chair_name: impl Into<String>) -> Result<()> {
        let name = chair_name.into();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("Chair name cannot be empty".into());
        }
        if crate::privacy::sensitive(trimmed) {
            return Err("Chair name cannot contain credentials or secrets".into());
        }
        self.data.config.chair_name = trimmed.to_owned();
        if let Some(session) = &mut self.data.active_session {
            session.chair_name = trimmed.to_owned();
        }
        self.store.save(&self.data)
    }

    /// Update the Chair's Kokoro voice index hint and persist immediately.
    pub fn set_chair_voice_index(&mut self, voice_index: Option<usize>) -> Result<()> {
        self.data.config.chair_voice_index = validate_voice_index(voice_index)?;
        self.store.save(&self.data)
    }

    /// Assign or clear a per-director model routing hint (e.g. `"local:qwen3"` or `"claude-sonnet"`).
    pub fn set_seat_model_hint(
        &mut self,
        target: &str,
        model_hint: Option<String>,
    ) -> Result<DirectorSeat> {
        let idx = self
            .find_roster_index(target)
            .ok_or_else(|| format!("No director matching '{target}' is on the board"))?;
        let cleaned = model_hint
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        if cleaned
            .as_deref()
            .is_some_and(crate::privacy::sensitive)
        {
            return Err("Director model hint cannot contain credentials or secrets".into());
        }
        self.data.roster[idx].model_hint = cleaned;
        let updated = self.data.roster[idx].clone();
        self.store.save(&self.data)?;
        Ok(updated)
    }

    /// Assign or clear a per-director Kokoro voice index hint (`0..11`).
    pub fn set_seat_voice_index(
        &mut self,
        target: &str,
        voice_index: Option<usize>,
    ) -> Result<DirectorSeat> {
        let validated = validate_voice_index(voice_index)?;
        let idx = self
            .find_roster_index(target)
            .ok_or_else(|| format!("No director matching '{target}' is on the board"))?;
        self.data.roster[idx].voice_index = validated;
        let updated = self.data.roster[idx].clone();
        self.store.save(&self.data)?;
        Ok(updated)
    }

    /// Current director roster.
    pub fn roster(&self) -> &[DirectorSeat] {
        &self.data.roster
    }

    /// Active or paused deliberation session, if one is open.
    pub fn active_session(&self) -> Option<&BoardSession> {
        self.data.active_session.as_ref()
    }

    /// True if a session is currently active or paused.
    pub fn has_live_session(&self) -> bool {
        self.data
            .active_session
            .as_ref()
            .is_some_and(|s| matches!(s.status, SessionStatus::Active | SessionStatus::Paused))
    }

    /// True only when a session is actively running (NOT paused or adjourned).
    pub fn is_session_active(&self) -> bool {
        self.data
            .active_session
            .as_ref()
            .is_some_and(|s| s.status == SessionStatus::Active)
    }

    /// Current sole speaker holding the voice floor, if any.
    pub fn active_speaker(&self) -> Option<&ActiveSpeaker> {
        self.data
            .active_session
            .as_ref()
            .and_then(|s| s.queue.active_speaker())
    }

    /// Current monotonic floor generation counter (0 when no session is open).
    pub fn floor_generation(&self) -> u64 {
        self.data
            .active_session
            .as_ref()
            .map_or(0, |s| s.queue.generation())
    }

    /// Archived board decisions persisted in chronological order.
    pub fn decisions(&self) -> &[DecisionRecord] {
        &self.data.decisions
    }

    /// Release the voice floor after TTS finishes speaking `generation`.
    /// Returns `true` if the active speaker was released, `false` for stale generations.
    pub fn complete_current_turn(&mut self, generation: u64) -> Result<bool> {
        let released = self
            .data
            .active_session
            .as_mut()
            .is_some_and(|s| s.queue.release_floor(generation));
        if released {
            if let Some(session) = &mut self.data.active_session {
                session.updated_at = now();
            }
            self.store.save(&self.data)?;
        }
        Ok(released)
    }

    /// Strictly advance to the next queued director ONLY when the voice floor is free.
    ///
    /// Returns an error if a speaker still occupies the floor (call [`Self::complete_current_turn`]
    /// or issue [`BoardCommand::Yield`] / [`BoardCommand::Interrupt`] first).
    pub fn try_claim_next_speaker(
        &mut self,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let Some(session) = self.data.active_session.as_ref() else {
            return Err("No board session is currently active".into());
        };
        if session.status == SessionStatus::Paused {
            return Err("The board is paused; resume before advancing speakers".into());
        }
        if let Some(active) = session.queue.active_speaker() {
            return Err(format!(
                "{} still holds the voice floor (generation {}); finish or yield first",
                active.speaker_name, active.generation
            )
            .into());
        }
        self.advance_after_floor_clear(responder, false, None)
    }

    /// Parse a spoken utterance in context and execute it if recognized as a board command.
    pub fn handle_voice(
        &mut self,
        utterance: &str,
        responder: &dyn DirectorResponder,
    ) -> Result<Option<BoardReply>> {
        let Some(cmd) = parse_voice_command_with_context(
            utterance,
            &self.data.roster,
            self.is_session_active(),
        ) else {
            return Ok(None);
        };
        self.handle_command(cmd, responder).map(Some)
    }

    /// Convenience wrapper for [`Self::handle_voice`] using [`OfflineBoardResponder`].
    pub fn handle_voice_offline(&mut self, utterance: &str) -> Result<Option<BoardReply>> {
        self.handle_voice(utterance, &OfflineBoardResponder)
    }

    /// Convenience wrapper for [`Self::handle_command`] using [`OfflineBoardResponder`].
    pub fn handle_command_offline(&mut self, command: BoardCommand) -> Result<BoardReply> {
        self.handle_command(command, &OfflineBoardResponder)
    }

    /// Execute a parsed [`BoardCommand`] using the supplied [`DirectorResponder`].
    pub fn handle_command(
        &mut self,
        command: BoardCommand,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        match command {
            BoardCommand::Convene { topic, seats } => self.cmd_convene(topic, seats, responder),
            BoardCommand::AskDirector { target, prompt } => {
                self.cmd_ask_director(&target, prompt, responder)
            }
            BoardCommand::RunRound { prompt } => self.cmd_run_round(prompt, responder),
            BoardCommand::NextSpeaker => self.cmd_next_speaker(responder),
            BoardCommand::Yield => self.cmd_yield(responder),
            BoardCommand::Interrupt { note } => self.cmd_interrupt(note),
            BoardCommand::CallVote { motion } => self.cmd_call_vote(motion, responder),
            BoardCommand::TallyVote => self.cmd_tally_vote(),
            BoardCommand::ChairVote { stance, rationale } => {
                self.cmd_chair_vote(stance, rationale, responder)
            }
            BoardCommand::AddDirector {
                name,
                mandate,
                voice_hint,
                model_hint,
            } => self.cmd_add_director(name, mandate, voice_hint, model_hint),
            BoardCommand::RemoveDirector { target } => self.cmd_remove_director(&target),
            BoardCommand::ResetDirectors => self.cmd_reset_directors(),
            BoardCommand::ListDirectors => Ok(self.cmd_list_directors()),
            BoardCommand::BoardStatus => Ok(self.cmd_board_status()),
            BoardCommand::Summarize => self.cmd_summarize(responder),
            BoardCommand::Pause => self.cmd_pause(),
            BoardCommand::Resume => self.cmd_resume(),
            BoardCommand::Adjourn { decision } => self.cmd_adjourn(decision, responder),
            BoardCommand::PastDecisions { query, limit } => {
                Ok(self.cmd_past_decisions(query.as_deref(), limit))
            }
        }
    }

    fn cmd_convene(
        &mut self,
        raw_topic: String,
        requested_seats: Vec<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let topic = sanitize_for_speech(&raw_topic);
        if topic.is_empty() {
            return Ok(self.chair_notice(
                format!(
                    "{}, what topic would you like to convene the board on?",
                    self.data.config.chair_name
                ),
                UtteranceKind::ChairAnnouncement,
                false,
            ));
        }

        // Validate requested seats BEFORE taking or archiving any existing session
        // so an invalid seat selection never mutates in-memory or on-disk state.
        let selected_seats: Vec<DirectorSeat> = if requested_seats.is_empty() {
            self.data.roster.clone()
        } else {
            let mut chosen = Vec::new();
            let mut missing = Vec::new();
            for query in &requested_seats {
                if let Some(seat) = resolve_director(&self.data.roster, query) {
                    if !chosen.iter().any(|s: &DirectorSeat| s.id == seat.id) {
                        chosen.push(seat.clone());
                    }
                } else {
                    missing.push(query.clone());
                }
            }
            if chosen.is_empty() {
                return Ok(self.chair_notice(
                    format!(
                        "I couldn't find directors matching {}. Seated directors are {}.",
                        missing.join(", "),
                        self.roster_names_joined()
                    ),
                    UtteranceKind::StatusNotice,
                    false,
                ));
            }
            chosen
        };

        let mut interrupt_audio = false;
        if let Some(prev) = self.data.active_session.take() {
            interrupt_audio = true;
            let _ = self.archive_session(prev, None, responder)?;
        }

        let ts = now();
        let session_id = self.data.next_session_id;
        self.data.next_session_id += 1;
        let stored_topic = redact_for_storage(&topic);
        let mut queue = VoiceTurnQueue::new();
        for seat in &selected_seats {
            queue.enqueue(seat.id.clone(), None)?;
        }

        let seat_names: Vec<String> = selected_seats.iter().map(|s| s.name.clone()).collect();
        let seated_ids: Vec<String> = selected_seats.iter().map(|s| s.id.clone()).collect();
        let first_name = seat_names
            .first()
            .cloned()
            .unwrap_or_else(|| "first director".into());

        let session = BoardSession {
            id: session_id,
            topic: stored_topic.clone(),
            chair_name: self.data.config.chair_name.clone(),
            status: SessionStatus::Active,
            round: 1,
            seated_ids,
            queue,
            turns: Vec::new(),
            votes: Vec::new(),
            last_synthesis: None,
            started_at: ts,
            updated_at: ts,
            adjourned_at: None,
        };
        self.data.active_session = Some(session);

        let opening = format!(
            "{} board convened on {} with Chair {} ({} seats). {} has the floor.",
            self.data.config.style,
            stored_topic,
            self.data.config.chair_name,
            seat_names.len(),
            first_name
        );
        let intro = self.make_chair_utterance(opening, UtteranceKind::ChairAnnouncement);
        let reply = self.advance_after_floor_clear(responder, interrupt_audio, Some(intro))?;
        Ok(reply)
    }

    fn cmd_ask_director(
        &mut self,
        target: &str,
        prompt: Option<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let Some(status) = self.data.active_session.as_ref().map(|s| s.status) else {
            return Ok(self.chair_notice(
                "No board session is open. Say convene the board on a topic first.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if status == SessionStatus::Paused {
            return Ok(self.chair_notice(
                "The board is paused. Say resume the board to continue.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let Some(seat) = resolve_director(&self.data.roster, target).cloned() else {
            return Ok(self.chair_notice(
                format!(
                    "I don't have a director named {}. Seated directors are {}.",
                    target.trim(),
                    self.roster_names_joined()
                ),
                UtteranceKind::StatusNotice,
                false,
            ));
        };

        let mut interrupt_audio = false;
        if let Some(session) = &mut self.data.active_session {
            if !session.seated_ids.iter().any(|id| id == &seat.id) {
                session.seated_ids.push(seat.id.clone());
            }
            if session.queue.is_floor_busy() {
                session.queue.interrupt_for_chair(false);
                interrupt_audio = true;
            }
            // Remove any duplicate pending slot for this seat so they speak once right now.
            let _ = session.queue.remove_seat(&seat.id);
            let clean_prompt = prompt
                .map(|p| redact_for_storage(&sanitize_for_speech(&p)))
                .filter(|p| !p.is_empty());
            session.queue.enqueue_next(seat.id.clone(), clean_prompt)?;
        }

        self.advance_after_floor_clear(responder, interrupt_audio, None)
    }

    fn cmd_run_round(
        &mut self,
        prompt: Option<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let Some(status) = self.data.active_session.as_ref().map(|s| s.status) else {
            return Ok(self.chair_notice(
                "No board session is open. Say convene the board on a topic first.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if status == SessionStatus::Paused {
            return Ok(self.chair_notice(
                "The board is paused. Say resume the board first.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let clean_prompt = prompt
            .map(|p| redact_for_storage(&sanitize_for_speech(&p)))
            .filter(|p| !p.is_empty());

        let (round_num, interrupt_audio) = {
            let session = self.data.active_session.as_mut().expect("checked");
            let was_busy = session.queue.is_floor_busy();
            session.queue.interrupt_for_chair(true);
            session.round += 1;
            let ids = session.seated_ids.clone();
            for id in ids {
                session.queue.enqueue(id, clean_prompt.clone())?;
            }
            session.updated_at = now();
            (session.round, was_busy)
        };

        let intro_text = match &clean_prompt {
            Some(p) => format!("Starting round {round_num} across the board on {p}."),
            None => format!("Starting round {round_num} around the table."),
        };
        let intro = self.make_chair_utterance(intro_text, UtteranceKind::ChairAnnouncement);
        self.advance_after_floor_clear(responder, interrupt_audio, Some(intro))
    }

    fn cmd_next_speaker(&mut self, responder: &dyn DirectorResponder) -> Result<BoardReply> {
        let Some(status) = self.data.active_session.as_ref().map(|s| s.status) else {
            return Ok(self.chair_notice(
                "No board session is open. Say convene the board on a topic first.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if status == SessionStatus::Paused {
            return Ok(self.chair_notice(
                "The board is paused. Say resume the board to continue.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let interrupt_audio = {
            let session = self.data.active_session.as_mut().expect("checked");
            if session.queue.is_floor_busy() {
                session.queue.yield_current();
                true
            } else {
                false
            }
        };

        self.advance_after_floor_clear(responder, interrupt_audio, None)
    }

    fn cmd_yield(&mut self, responder: &dyn DirectorResponder) -> Result<BoardReply> {
        let Some(status) = self.data.active_session.as_ref().map(|s| s.status) else {
            return Ok(self.chair_notice(
                "No board session is open.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if status == SessionStatus::Paused {
            return Ok(self.chair_notice(
                "The board is paused. Say resume the board to continue.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let (yielded_name, has_pending) = {
            let session = self.data.active_session.as_mut().expect("checked");
            let (prev, _) = session.queue.yield_current();
            session.updated_at = now();
            (
                prev.map(|p| p.speaker_name),
                session.queue.pending_len() > 0,
            )
        };

        if !has_pending {
            self.store.save(&self.data)?;
            let msg = match yielded_name {
                Some(name) => format!(
                    "{name} yielded the floor. No other directors are queued, {}.",
                    self.data.config.chair_name
                ),
                None => format!(
                    "Floor is open, {}. Say ask a director, call a vote, or adjourn.",
                    self.data.config.chair_name
                ),
            };
            return Ok(self.chair_notice(msg, UtteranceKind::ChairAnnouncement, true));
        }

        let note = yielded_name.map(|name| {
            self.make_chair_utterance(
                format!("{name} yields the floor."),
                UtteranceKind::ChairAnnouncement,
            )
        });
        self.advance_after_floor_clear(responder, true, note)
    }

    fn cmd_interrupt(&mut self, note: Option<String>) -> Result<BoardReply> {
        let Some(session) = self.data.active_session.as_mut() else {
            return Ok(self.chair_notice(
                "No board session is open.",
                UtteranceKind::StatusNotice,
                true,
            ));
        };

        let (interrupted, gen_id) = session.queue.interrupt_for_chair(false);
        let ts = now();
        session.updated_at = ts;

        let clean_note = note
            .map(|n| redact_for_storage(&sanitize_for_speech(&n)))
            .filter(|n| !n.is_empty());

        if let Some(ref steering) = clean_note {
            let turn_id = (session.turns.len() as u64) + 1;
            session.turns.push(BoardTurn {
                turn_id,
                round: session.round,
                speaker_id: "chair".into(),
                speaker_name: self.data.config.chair_name.clone(),
                voice_index: self.data.config.chair_voice_index,
                prompt: None,
                statement: steering.clone(),
                key_point: Some(clip_spoken(steering, 110)),
                model_used: None,
                timestamp: ts,
            });
            if session.turns.len() > MAX_TURNS_PER_SESSION {
                let overflow = session.turns.len() - MAX_TURNS_PER_SESSION;
                session.turns.drain(0..overflow);
            }
        }

        let pending_count = session.queue.pending_len();
        self.store.save(&self.data)?;

        let msg = match (interrupted, clean_note) {
            (Some(prev), Some(steering)) => format!(
                "Interrupted {}. Chair note recorded: {}. {} speakers remain in queue.",
                prev.speaker_name, steering, pending_count
            ),
            (Some(prev), None) => format!(
                "Interrupted {}. Floor is yours, {}.",
                prev.speaker_name, self.data.config.chair_name
            ),
            (None, Some(steering)) => format!(
                "Chair note recorded: {}. Say next speaker or ask a director.",
                steering
            ),
            (None, None) => format!("Floor is yours, {}.", self.data.config.chair_name),
        };

        let mut reply = self.chair_notice(msg, UtteranceKind::ChairAnnouncement, true);
        reply.generation = gen_id;
        Ok(reply)
    }

    fn cmd_call_vote(
        &mut self,
        motion: Option<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let Some(status) = self.data.active_session.as_ref().map(|s| s.status) else {
            return Ok(self.chair_notice(
                "No board session is open. Convene the board before calling a vote.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if status == SessionStatus::Paused {
            return Ok(self.chair_notice(
                "The board is paused. Say resume the board before calling a vote.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let ts = now();
        let (vote_id, motion_text, seated_ids, topic, round, recent_turns) = {
            let session = self.data.active_session.as_mut().expect("checked");
            session.queue.interrupt_for_chair(false);
            let vote_id = self.data.next_vote_id;
            self.data.next_vote_id += 1;
            let raw_motion = motion
                .map(|m| redact_for_storage(&sanitize_for_speech(&m)))
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| session.topic.clone());
            let recent = recent_turn_summaries(&session.turns);
            (
                vote_id,
                raw_motion,
                session.seated_ids.clone(),
                session.topic.clone(),
                session.round,
                recent,
            )
        };

        let mut vote_record = VoteRecord::new(vote_id, motion_text.clone(), ts);
        let mut utterances = Vec::new();
        utterances.push(self.make_chair_utterance(
            format!("Calling a board vote on {motion_text}. One director at a time."),
            UtteranceKind::ChairAnnouncement,
        ));

        let context = DirectorContext {
            chair_name: self.data.config.chair_name.clone(),
            topic: topic.clone(),
            round,
            prompt: None,
            recent_turns,
            motion: Some(motion_text.clone()),
            max_spoken_chars: self.data.config.max_spoken_chars,
        };

        // Strict one-speaker-at-a-time roll call through the VoiceTurnQueue floor lock.
        for seat_id in &seated_ids {
            let Some(seat) = self.data.roster.iter().find(|s| &s.id == seat_id).cloned() else {
                continue;
            };
            let active = {
                let session = self.data.active_session.as_mut().expect("checked");
                session.queue.claim_floor(&seat, now())?
            };
            let ballot = match responder.vote(&seat, &motion_text, &context) {
                Ok(mut b) => {
                    b.rationale = redact_for_storage(&sanitize_for_speech(&b.rationale));
                    b.voice_index = seat.voice_index;
                    b
                }
                Err(err) => {
                    let safe_err = redact_for_storage(&sanitize_for_speech(&err.to_string()));
                    VoteBallot {
                        voter_id: seat.id.clone(),
                        voter_name: seat.name.clone(),
                        is_chair: false,
                        stance: VoteStance::Abstain,
                        rationale: format!("Could not deliver ballot: {safe_err}"),
                        voice_index: seat.voice_index,
                        timestamp: now(),
                    }
                }
            };

            let vote_line = format!(
                "I vote {}. {}",
                ballot.stance.spoken_label(),
                clip_spoken(&ballot.rationale, 150)
            );
            utterances.push(SpokenUtterance::new(
                active.turn_id,
                active.generation,
                &seat.id,
                &seat.name,
                seat.voice_index,
                UtteranceKind::DirectorVote,
                vote_line,
                self.data.config.max_spoken_chars,
                ballot.timestamp,
            ));
            vote_record.record_ballot(ballot);

            // Release floor strictly before moving to the next director.
            let session = self.data.active_session.as_mut().expect("checked");
            let released = session.queue.release_floor(active.generation);
            debug_assert!(released);
        }

        vote_record.closed_at = Some(now());

        let synthesis = {
            let session = self.data.active_session.as_mut().expect("checked");
            session.votes.push(vote_record.clone());
            let synth = responder.synthesize(
                &self.data.config.chair_name,
                &session.topic,
                &session.turns,
                Some(&vote_record),
            )?;
            session.last_synthesis = Some(synth.clone());
            session.updated_at = now();
            synth
        };

        self.store.save(&self.data)?;

        let mut closing = vote_record.spoken_report();
        if vote_record.tally.resolved_outcome() == VoteOutcome::Tied {
            closing.push_str(&format!(
                " Chair {}, say chair votes yes or chair votes no to break the tie.",
                self.data.config.chair_name
            ));
        }
        utterances.push(self.make_chair_utterance(closing, UtteranceKind::ChairSynthesis));

        Ok(BoardReply {
            utterances,
            active_speaker: None,
            generation: self.floor_generation(),
            interrupt_audio: true,
            session_status: Some(SessionStatus::Active),
            synthesis: Some(synthesis),
            vote: Some(vote_record),
            decision: None,
        })
    }

    fn cmd_tally_vote(&self) -> Result<BoardReply> {
        let vote = self
            .data
            .active_session
            .as_ref()
            .and_then(|s| s.votes.last().cloned())
            .or_else(|| {
                self.data
                    .decisions
                    .last()
                    .and_then(|d| d.vote.clone())
            });

        let Some(record) = vote else {
            return Ok(self.chair_notice(
                "No vote has been taken yet. Say call a vote when ready.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };

        let mut report = record.spoken_report();
        if record.tally.resolved_outcome() == VoteOutcome::Tied {
            report.push_str(&format!(
                " Chair {}, you can break the tie with chair votes yes or chair votes no.",
                self.data.config.chair_name
            ));
        }
        let mut reply = self.chair_notice(report, UtteranceKind::ChairAnnouncement, false);
        reply.vote = Some(record);
        Ok(reply)
    }

    fn cmd_chair_vote(
        &mut self,
        stance: VoteStance,
        rationale: Option<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let Some(session) = self.data.active_session.as_mut() else {
            return Ok(self.chair_notice(
                "No board session is open.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };

        let ts = now();
        if session.votes.is_empty() {
            let vote_id = self.data.next_vote_id;
            self.data.next_vote_id += 1;
            session
                .votes
                .push(VoteRecord::new(vote_id, session.topic.clone(), ts));
        }

        let clean_rationale = rationale
            .map(|r| redact_for_storage(&sanitize_for_speech(&r)))
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| format!("Chair {} cast {}.", self.data.config.chair_name, stance.spoken_label()));

        let ballot = VoteBallot {
            voter_id: "chair".into(),
            voter_name: self.data.config.chair_name.clone(),
            is_chair: true,
            stance,
            rationale: clean_rationale,
            voice_index: self.data.config.chair_voice_index,
            timestamp: ts,
        };

        let updated_vote = {
            let vote = session.votes.last_mut().expect("exists");
            vote.record_ballot(ballot);
            vote.closed_at = Some(ts);
            vote.clone()
        };

        let synthesis = responder.synthesize(
            &self.data.config.chair_name,
            &session.topic,
            &session.turns,
            Some(&updated_vote),
        )?;
        session.last_synthesis = Some(synthesis.clone());
        session.updated_at = ts;

        self.store.save(&self.data)?;

        let msg = format!(
            "Chair {} votes {}. {}",
            self.data.config.chair_name,
            stance.spoken_label(),
            updated_vote.spoken_report()
        );
        let mut reply = self.chair_notice(msg, UtteranceKind::ChairSynthesis, false);
        reply.vote = Some(updated_vote);
        reply.synthesis = Some(synthesis);
        Ok(reply)
    }

    fn cmd_add_director(
        &mut self,
        name: String,
        mandate: Option<String>,
        voice_hint: Option<String>,
        model_hint: Option<String>,
    ) -> Result<BoardReply> {
        if self.data.roster.len() >= MAX_DIRECTORS {
            return Ok(self.chair_notice(
                format!(
                    "The board already has the maximum of {MAX_DIRECTORS} seats. Remove a seat before adding another."
                ),
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let slug = seat_slug(&name);
        if slug.is_empty() {
            return Ok(self.chair_notice(
                "Please provide a valid name for the new director seat.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }
        if self
            .data
            .roster
            .iter()
            .any(|s| s.id == slug || s.matches_query(&name))
        {
            return Ok(self.chair_notice(
                format!("A director named {} is already on the board.", name.trim()),
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let voice_index = match voice_hint.as_deref() {
            Some(hint) => {
                if let Some(idx) = resolve_kokoro_voice(hint) {
                    Some(idx)
                } else {
                    Some(next_available_voice_index(
                        &self.data.roster,
                        self.data.config.chair_voice_index,
                    ))
                }
            }
            None => Some(next_available_voice_index(
                &self.data.roster,
                self.data.config.chair_voice_index,
            )),
        };

        let seat = DirectorSeat::custom(name, mandate, voice_index, model_hint)?;
        let voice_note = seat
            .kokoro_voice_label()
            .map(|label| format!(" using voice {label}"))
            .unwrap_or_default();
        let model_note = seat
            .model_hint
            .as_deref()
            .map(|m| format!(" routed to {m}"))
            .unwrap_or_default();
        let added_name = seat.name.clone();
        let added_id = seat.id.clone();

        self.data.roster.push(seat);
        if let Some(session) = &mut self.data.active_session
            && !session.seated_ids.iter().any(|id| id == &added_id)
        {
            session.seated_ids.push(added_id);
            session.updated_at = now();
        }

        self.store.save(&self.data)?;

        Ok(self.chair_notice(
            format!(
                "Added {added_name} to the board{voice_note}{model_note}. {} directors are now seated.",
                self.data.roster.len()
            ),
            UtteranceKind::ChairAnnouncement,
            false,
        ))
    }

    fn cmd_remove_director(&mut self, target: &str) -> Result<BoardReply> {
        let Some(idx) = self.find_roster_index(target) else {
            return Ok(self.chair_notice(
                format!(
                    "I couldn't find a director named {}. Seated directors are {}.",
                    target.trim(),
                    self.roster_names_joined()
                ),
                UtteranceKind::StatusNotice,
                false,
            ));
        };

        if self.data.roster.len() <= 1 {
            return Ok(self.chair_notice(
                "The board needs at least one director seat.",
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let removed = self.data.roster.remove(idx);
        let mut interrupt_audio = false;
        if let Some(session) = &mut self.data.active_session {
            session.seated_ids.retain(|id| id != &removed.id);
            if session.seated_ids.is_empty() {
                session.seated_ids = self.data.roster.iter().map(|s| s.id.clone()).collect();
            }
            if session
                .queue
                .active_speaker()
                .is_some_and(|a| a.seat_id == removed.id)
            {
                interrupt_audio = true;
            }
            session.queue.remove_seat(&removed.id);
            session.updated_at = now();
        }

        self.store.save(&self.data)?;

        Ok(self.chair_notice(
            format!(
                "Removed {} from the board. Remaining seats: {}.",
                removed.name,
                self.roster_names_joined()
            ),
            UtteranceKind::ChairAnnouncement,
            interrupt_audio,
        ))
    }

    fn cmd_reset_directors(&mut self) -> Result<BoardReply> {
        self.data.roster = DirectorSeat::default_roster();
        let mut interrupt_audio = false;
        if let Some(session) = &mut self.data.active_session {
            if session.queue.is_floor_busy() {
                session.queue.interrupt_for_chair(true);
                interrupt_audio = true;
            }
            session.seated_ids = self.data.roster.iter().map(|s| s.id.clone()).collect();
            session.updated_at = now();
        }
        self.store.save(&self.data)?;

        Ok(self.chair_notice(
            format!(
                "Restored the default five {} board seats: {}.",
                self.data.config.style,
                self.roster_names_joined()
            ),
            UtteranceKind::ChairAnnouncement,
            interrupt_audio,
        ))
    }

    fn cmd_list_directors(&self) -> BoardReply {
        let entries: Vec<String> = self
            .data
            .roster
            .iter()
            .map(|seat| {
                let voice = seat
                    .kokoro_voice_label()
                    .map(|v| format!(" ({v})"))
                    .unwrap_or_default();
                format!("{}{voice}", seat.name)
            })
            .collect();
        self.chair_notice(
            format!(
                "Chair is {}. {} directors seated: {}.",
                self.data.config.chair_name,
                entries.len(),
                entries.join(", ")
            ),
            UtteranceKind::StatusNotice,
            false,
        )
    }

    fn cmd_board_status(&self) -> BoardReply {
        let Some(session) = &self.data.active_session else {
            return self.chair_notice(
                format!(
                    "No board session is active. {} directors are ready: {}. Say convene the board on a topic to start.",
                    self.data.roster.len(),
                    self.roster_names_joined()
                ),
                UtteranceKind::StatusNotice,
                false,
            );
        };

        let state_word = match session.status {
            SessionStatus::Active => "active",
            SessionStatus::Paused => "paused",
            SessionStatus::Adjourned => "adjourned",
        };
        let floor_desc = match session.queue.active_speaker() {
            Some(active) => format!("{} holds the floor.", active.speaker_name),
            None => "Floor is open.".into(),
        };
        let queued_names: Vec<String> = session
            .queue
            .pending_requests()
            .iter()
            .filter_map(|req| self.seat_name_by_id(&req.seat_id))
            .collect();
        let queue_desc = if queued_names.is_empty() {
            "No speakers queued.".into()
        } else {
            format!("Up next: {}.", queued_names.join(", "))
        };
        self.chair_notice(
            format!(
                "Board session {} is {} on {}, round {}. {} {}",
                session.id, state_word, session.topic, session.round, floor_desc, queue_desc
            ),
            UtteranceKind::StatusNotice,
            false,
        )
    }

    fn cmd_summarize(&mut self, responder: &dyn DirectorResponder) -> Result<BoardReply> {
        let Some(session) = self.data.active_session.as_mut() else {
            if let Some(latest) = self.data.decisions.last() {
                return Ok(self.chair_notice(
                    format!(
                        "No live session is open. Most recent decision: {}",
                        latest.spoken_brief()
                    ),
                    UtteranceKind::DecisionRecord,
                    false,
                ));
            }
            return Ok(self.chair_notice(
                "No board session is open to summarize.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };

        let synthesis = responder.synthesize(
            &self.data.config.chair_name,
            &session.topic,
            &session.turns,
            session.votes.last(),
        )?;
        session.last_synthesis = Some(synthesis.clone());
        session.updated_at = now();
        self.store.save(&self.data)?;

        let mut reply = self.chair_notice(
            synthesis.spoken_summary.clone(),
            UtteranceKind::ChairSynthesis,
            false,
        );
        reply.synthesis = Some(synthesis);
        Ok(reply)
    }

    fn cmd_pause(&mut self) -> Result<BoardReply> {
        let Some(session) = self.data.active_session.as_mut() else {
            return Ok(self.chair_notice(
                "No board session is active to pause.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if session.status == SessionStatus::Paused {
            let topic = session.topic.clone();
            return Ok(self.chair_notice(
                format!("The board on {topic} is already paused."),
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        let (_, gen_id) = session.queue.pause();
        session.status = SessionStatus::Paused;
        session.updated_at = now();
        let topic = session.topic.clone();
        let queued = session.queue.pending_len();
        self.store.save(&self.data)?;

        let mut reply = self.chair_notice(
            format!(
                "Board paused on {topic} with {queued} speakers remaining in queue. Say resume the board whenever you are ready."
            ),
            UtteranceKind::ChairAnnouncement,
            true,
        );
        reply.generation = gen_id;
        Ok(reply)
    }

    fn cmd_resume(&mut self) -> Result<BoardReply> {
        let Some(session) = self.data.active_session.as_mut() else {
            return Ok(self.chair_notice(
                "No paused board session to resume. Say convene the board on a topic to start a new one.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };
        if session.status == SessionStatus::Active {
            let topic = session.topic.clone();
            return Ok(self.chair_notice(
                format!("The board on {topic} is already in session."),
                UtteranceKind::StatusNotice,
                false,
            ));
        }

        session.queue.resume();
        session.status = SessionStatus::Active;
        session.updated_at = now();
        let topic = session.topic.clone();
        let next_seat_id = session
            .queue
            .pending_requests()
            .front()
            .map(|req| req.seat_id.clone());
        let next_hint = next_seat_id
            .as_deref()
            .and_then(|id| self.seat_name_by_id(id))
            .map(|name| format!(" {name} is next in queue. Say next speaker to continue."))
            .unwrap_or_else(|| " Say ask a director, call a vote, or summarize.".into());
        self.store.save(&self.data)?;

        Ok(self.chair_notice(
            format!("Board resumed on {topic}.{next_hint}"),
            UtteranceKind::ChairAnnouncement,
            false,
        ))
    }

    fn cmd_adjourn(
        &mut self,
        decision_override: Option<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<BoardReply> {
        let Some(mut session) = self.data.active_session.take() else {
            return Ok(self.chair_notice(
                "No board session is open to adjourn.",
                UtteranceKind::StatusNotice,
                false,
            ));
        };

        let gen_id = session.queue.clear();
        session.status = SessionStatus::Adjourned;
        session.adjourned_at = Some(now());
        session.updated_at = now();

        let record = self.archive_session(session, decision_override, responder)?;
        self.store.save(&self.data)?;

        let clean_decision = record.decision.trim().trim_end_matches('.');
        let vote_note = record
            .vote
            .as_ref()
            .map(|v| format!(" {}", v.spoken_report()))
            .unwrap_or_default();
        let msg = format!(
            "Board adjourned on {}. Recorded decision {}: {}.{}",
            record.topic, record.id, clean_decision, vote_note
        );
        let mut reply = self.chair_notice(msg, UtteranceKind::DecisionRecord, true);
        reply.generation = gen_id;
        reply.session_status = Some(SessionStatus::Adjourned);
        reply.synthesis = Some(record.synthesis.clone());
        reply.vote = record.vote.clone();
        reply.decision = Some(record);
        Ok(reply)
    }

    fn cmd_past_decisions(&self, query: Option<&str>, limit: Option<usize>) -> BoardReply {
        if self.data.decisions.is_empty() {
            return self.chair_notice(
                "No past board decisions have been recorded yet.",
                UtteranceKind::DecisionRecord,
                false,
            );
        }

        let needle = query.map(normal).filter(|q| !q.is_empty());
        let max_items = limit.unwrap_or(5).clamp(1, 20);
        let matched: Vec<&DecisionRecord> = self
            .data
            .decisions
            .iter()
            .rev()
            .filter(|rec| match &needle {
                None => true,
                Some(q) => {
                    let haystack = normal(&format!(
                        "{} {} {} {}",
                        rec.topic,
                        rec.decision,
                        rec.synthesis.recommendation,
                        rec.directors.join(" ")
                    ));
                    q.split_whitespace().all(|tok| haystack.contains(tok))
                }
            })
            .take(max_items)
            .collect();

        if matched.is_empty() {
            return self.chair_notice(
                format!(
                    "No past board decisions matched {}.",
                    query.unwrap_or_default().trim()
                ),
                UtteranceKind::DecisionRecord,
                false,
            );
        }

        let mut utterances = Vec::new();
        let intro = match query.map(str::trim).filter(|s| !s.is_empty()) {
            Some(q) => format!(
                "Found {} past board decisions on {q}.",
                matched.len()
            ),
            None => format!(
                "Showing the {} most recent board decisions.",
                matched.len()
            ),
        };
        utterances.push(self.make_chair_utterance(intro, UtteranceKind::ChairAnnouncement));
        for rec in matched {
            utterances.push(self.make_chair_utterance(
                rec.spoken_brief(),
                UtteranceKind::DecisionRecord,
            ));
        }

        BoardReply {
            utterances,
            active_speaker: self.active_speaker().cloned(),
            generation: self.floor_generation(),
            interrupt_audio: false,
            session_status: self.data.active_session.as_ref().map(|s| s.status),
            synthesis: None,
            vote: None,
            decision: None,
        }
    }

    fn advance_after_floor_clear(
        &mut self,
        responder: &dyn DirectorResponder,
        interrupt_audio: bool,
        leading_utterance: Option<SpokenUtterance>,
    ) -> Result<BoardReply> {
        let mut utterances = Vec::new();
        if let Some(intro) = leading_utterance {
            utterances.push(intro);
        }

        let next_req = {
            let session = self
                .data
                .active_session
                .as_mut()
                .ok_or("No active board session")?;
            session.queue.pop_next_if_free()
        };

        let Some(req) = next_req else {
            // Queue is empty: synthesize what has been discussed so far.
            let synthesis = {
                let session = self.data.active_session.as_mut().expect("checked");
                let synth = responder.synthesize(
                    &self.data.config.chair_name,
                    &session.topic,
                    &session.turns,
                    session.votes.last(),
                )?;
                session.last_synthesis = Some(synth.clone());
                session.updated_at = now();
                synth
            };
            self.store.save(&self.data)?;
            utterances.push(self.make_chair_utterance(
                format!(
                    "No more speakers in queue. {} Say ask a director, run a round, call a vote, or adjourn.",
                    synthesis.spoken_summary
                ),
                UtteranceKind::ChairSynthesis,
            ));
            return Ok(BoardReply {
                utterances,
                active_speaker: None,
                generation: self.floor_generation(),
                interrupt_audio,
                session_status: self.data.active_session.as_ref().map(|s| s.status),
                synthesis: Some(synthesis),
                vote: None,
                decision: None,
            });
        };

        let Some(seat) = self
            .data
            .roster
            .iter()
            .find(|s| s.id == req.seat_id)
            .cloned()
        else {
            // Seat was removed after queueing; recurse cleanly to the next queued seat.
            return self.advance_after_floor_clear(responder, interrupt_audio, utterances.pop());
        };

        let ts = now();
        let (active, context) = {
            let session = self.data.active_session.as_mut().expect("checked");
            let active = session.queue.claim_floor(&seat, ts)?;
            let context = DirectorContext {
                chair_name: self.data.config.chair_name.clone(),
                topic: session.topic.clone(),
                round: session.round,
                prompt: req.prompt.clone(),
                recent_turns: recent_turn_summaries(&session.turns),
                motion: None,
                max_spoken_chars: self.data.config.max_spoken_chars,
            };
            (active, context)
        };

        match responder.respond(&seat, &context) {
            Ok(response) => {
                let stored_statement =
                    redact_for_storage(&sanitize_for_speech(&response.statement));
                let stored_key = response
                    .key_point
                    .map(|k| redact_for_storage(&sanitize_for_speech(&k)))
                    .filter(|k| !k.is_empty());

                let utterance = SpokenUtterance::new(
                    active.turn_id,
                    active.generation,
                    &seat.id,
                    &seat.name,
                    seat.voice_index,
                    UtteranceKind::DirectorStatement,
                    &stored_statement,
                    self.data.config.max_spoken_chars,
                    ts,
                );
                utterances.push(utterance);

                let (auto_synthesis, status) = {
                    let session = self.data.active_session.as_mut().expect("checked");
                    session.turns.push(BoardTurn {
                        turn_id: active.turn_id,
                        round: session.round,
                        speaker_id: seat.id.clone(),
                        speaker_name: seat.name.clone(),
                        voice_index: seat.voice_index,
                        prompt: req.prompt,
                        statement: stored_statement,
                        key_point: stored_key,
                        model_used: response.model_used.or_else(|| seat.model_hint.clone()),
                        timestamp: ts,
                    });
                    if session.turns.len() > MAX_TURNS_PER_SESSION {
                        let overflow = session.turns.len() - MAX_TURNS_PER_SESSION;
                        session.turns.drain(0..overflow);
                    }
                    session.updated_at = ts;

                    let round_complete = session.queue.pending_len() == 0
                        && self.data.config.auto_synthesize_after_round
                        && session.turns.iter().filter(|t| t.speaker_id != "chair").count() >= 2;
                    let synth = if round_complete {
                        let s = responder.synthesize(
                            &self.data.config.chair_name,
                            &session.topic,
                            &session.turns,
                            session.votes.last(),
                        )?;
                        session.last_synthesis = Some(s.clone());
                        Some(s)
                    } else {
                        None
                    };
                    (synth, session.status)
                };

                if let Some(ref synth) = auto_synthesis {
                    utterances.push(self.make_chair_utterance(
                        synth.spoken_summary.clone(),
                        UtteranceKind::ChairSynthesis,
                    ));
                }

                self.store.save(&self.data)?;

                Ok(BoardReply {
                    utterances,
                    active_speaker: Some(active),
                    generation: self.floor_generation(),
                    interrupt_audio,
                    session_status: Some(status),
                    synthesis: auto_synthesis,
                    vote: None,
                    decision: None,
                })
            }
            Err(err) => {
                // Never wedge the voice floor when a director's model/provider fails.
                let safe_err = redact_for_storage(&sanitize_for_speech(&err.to_string()));
                let status = {
                    let session = self.data.active_session.as_mut().expect("checked");
                    session.queue.release_floor(active.generation);
                    session.updated_at = now();
                    session.status
                };
                self.store.save(&self.data)?;
                utterances.push(self.make_chair_utterance(
                    format!(
                        "{} could not respond right now ({safe_err}). Say next speaker or ask another director.",
                        seat.name
                    ),
                    UtteranceKind::StatusNotice,
                ));
                Ok(BoardReply {
                    utterances,
                    active_speaker: None,
                    generation: self.floor_generation(),
                    interrupt_audio,
                    session_status: Some(status),
                    synthesis: None,
                    vote: None,
                    decision: None,
                })
            }
        }
    }

    fn archive_session(
        &mut self,
        session: BoardSession,
        decision_override: Option<String>,
        responder: &dyn DirectorResponder,
    ) -> Result<DecisionRecord> {
        let latest_vote = session.votes.last().cloned();
        let synthesis = responder.synthesize(
            &self.data.config.chair_name,
            &session.topic,
            &session.turns,
            latest_vote.as_ref(),
        )?;
        let decision_text = decision_override
            .map(|d| redact_for_storage(&sanitize_for_speech(&d)))
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| synthesis.recommendation.clone());
        let directors: Vec<String> = session
            .seated_ids
            .iter()
            .filter_map(|id| self.seat_name_by_id(id))
            .collect();

        let id = self.data.next_decision_id;
        self.data.next_decision_id += 1;
        let record = DecisionRecord {
            id,
            session_id: session.id,
            topic: session.topic,
            chair_name: session.chair_name,
            decision: decision_text,
            synthesis,
            vote: latest_vote,
            directors,
            decided_at: now(),
        };
        self.data.decisions.push(record.clone());
        if self.data.decisions.len() > MAX_DECISIONS {
            let overflow = self.data.decisions.len() - MAX_DECISIONS;
            self.data.decisions.drain(0..overflow);
        }
        Ok(record)
    }

    fn find_roster_index(&self, target: &str) -> Option<usize> {
        let seat = resolve_director(&self.data.roster, target)?;
        self.data.roster.iter().position(|s| s.id == seat.id)
    }

    fn seat_name_by_id(&self, id: &str) -> Option<String> {
        self.data
            .roster
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone())
    }

    fn roster_names_joined(&self) -> String {
        self.data
            .roster
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn make_chair_utterance(&self, text: impl Into<String>, kind: UtteranceKind) -> SpokenUtterance {
        SpokenUtterance::new(
            0,
            self.floor_generation(),
            "chair",
            format!("Chair {}", self.data.config.chair_name),
            self.data.config.chair_voice_index,
            kind,
            text,
            self.data.config.max_spoken_chars.min(290),
            now(),
        )
    }

    fn chair_notice(
        &self,
        text: impl Into<String>,
        kind: UtteranceKind,
        interrupt_audio: bool,
    ) -> BoardReply {
        BoardReply {
            utterances: vec![self.make_chair_utterance(text, kind)],
            active_speaker: self.active_speaker().cloned(),
            generation: self.floor_generation(),
            interrupt_audio,
            session_status: self.data.active_session.as_ref().map(|s| s.status),
            synthesis: None,
            vote: None,
            decision: None,
        }
    }
}

fn recent_turn_summaries(turns: &[BoardTurn]) -> Vec<TurnSummary> {
    let start = turns.len().saturating_sub(10);
    turns[start..]
        .iter()
        .map(|t| TurnSummary {
            speaker_id: t.speaker_id.clone(),
            speaker_name: t.speaker_name.clone(),
            statement: t.statement.clone(),
        })
        .collect()
}
