//! Global one-speaker-at-a-time speech floor arbitrator for concurrent voice agent teams.
//!
//! Guarantees that at most one team or agent holds the audio output floor at any
//! moment, orders waiting turns by strict priority (`Urgent` > `UserRequested` >
//! `Completion` > `Progress`), preempts immediately on user speech or cancel via a
//! monotonic generation counter, and deduplicates stale progress updates.

use crate::privacy::{sensitive, strip_ansi};
use crate::tools::clip;
use serde::{Deserialize, Serialize};

/// Default upper bound for queued speech turns.
pub const DEFAULT_MAX_QUEUE: usize = 64;

/// Default time-to-live for queued progress updates, in seconds.
pub const DEFAULT_PROGRESS_TTL_SECS: u64 = 60;

/// Maximum number of completed utterances retained in spoken history.
pub const MAX_SPOKEN_HISTORY: usize = 32;

/// Maximum character byte length for a single spoken turn on the floor.
pub const MAX_SPEECH_BYTES: usize = 1200;

/// Relative speaking priority on the global floor.
///
/// Ordering is strictly `Urgent > UserRequested > Completion > Progress`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SpeechPriority {
    Progress = 1,
    Completion = 2,
    UserRequested = 3,
    Urgent = 4,
}

impl SpeechPriority {
    /// Human-readable label suitable for logs and compact UI cards.
    pub fn label(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Completion => "completion",
            Self::UserRequested => "user requested",
            Self::Urgent => "urgent",
        }
    }
}

/// Identifies the team or agent requesting the global speech floor.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SpeakerRef {
    /// Owning team identifier, or `None` for coordinator/system announcements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<u64>,
    /// Display name of the team (for example `"research"` or `"coding"`).
    pub team_name: String,
    /// Optional member name within the team (for example `"Lead"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_name: Option<String>,
    /// Optional Kokoro voice index hint (`0..crate::kokoro::VOICES.len()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
}

impl SpeakerRef {
    /// Create a team-level speaker reference.
    pub fn team(team_id: u64, team_name: impl Into<String>, voice_index: Option<usize>) -> Self {
        Self {
            team_id: Some(team_id),
            team_name: team_name.into(),
            member_name: None,
            voice_index,
        }
    }

    /// Create a member-level speaker reference belonging to a team.
    pub fn member(
        team_id: u64,
        team_name: impl Into<String>,
        member_name: impl Into<String>,
        voice_index: Option<usize>,
    ) -> Self {
        Self {
            team_id: Some(team_id),
            team_name: team_name.into(),
            member_name: Some(member_name.into()),
            voice_index,
        }
    }

    /// Create a coordinator-level speaker reference not bound to a single team.
    pub fn coordinator() -> Self {
        Self {
            team_id: None,
            team_name: "coordinator".to_owned(),
            member_name: None,
            voice_index: None,
        }
    }

    /// Concise spoken attribution label, such as `"Research team"` or `"Coding team, Reviewer"`.
    pub fn display_label(&self) -> String {
        if self.team_id.is_none() && self.team_name.eq_ignore_ascii_case("coordinator") {
            return "Teams".to_owned();
        }
        let base = format_team_label(&self.team_name);
        match &self.member_name {
            Some(member) if !member.trim().is_empty() => format!("{base}, {}", member.trim()),
            _ => base,
        }
    }
}

/// Queued speech request awaiting the floor.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SpeechRequest {
    pub id: u64,
    pub speaker: SpeakerRef,
    pub priority: SpeechPriority,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    pub generation: u64,
    pub enqueued_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_secs: Option<u64>,
}

impl SpeechRequest {
    /// Whether this request has expired relative to `now_secs`.
    pub fn is_expired(&self, now_secs: u64) -> bool {
        self.ttl_secs
            .is_some_and(|ttl| now_secs.saturating_sub(self.enqueued_at) > ttl)
    }

    fn effective_dedupe_key(&self) -> (Option<u64>, String) {
        let key = match &self.dedupe_key {
            Some(explicit) if !explicit.trim().is_empty() => explicit.trim().to_ascii_lowercase(),
            _ => {
                let team = self.speaker.team_name.trim().to_ascii_lowercase();
                match &self.speaker.member_name {
                    Some(member) if !member.trim().is_empty() => {
                        format!("{team}:{}", member.trim().to_ascii_lowercase())
                    }
                    _ => team,
                }
            }
        };
        (self.speaker.team_id, key)
    }
}

/// Active grant authorizing exactly one speaker to output audio.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FloorGrant {
    pub request_id: u64,
    pub generation: u64,
    pub speaker: SpeakerRef,
    pub priority: SpeechPriority,
    pub text: String,
    pub attributed_text: String,
    pub granted_at: u64,
}

impl FloorGrant {
    /// Returns `true` only if this grant matches the current floor generation.
    pub fn is_valid_for(&self, floor_generation: u64) -> bool {
        self.generation == floor_generation
    }
}

/// Cause of an immediate floor preemption.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PreemptReason {
    UserSpeech,
    UserCancel,
    UrgentInterrupt,
    TeamStopped,
}

/// Audit record of a speaker whose active floor turn was interrupted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PreemptionRecord {
    pub grant: FloorGrant,
    pub reason: PreemptReason,
    pub requeued: bool,
    pub at: u64,
}

/// Observable snapshot of who currently controls the speech floor.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FloorState {
    Idle,
    Speaking(FloorGrant),
    UserHoldingFloor { since: u64 },
}

/// Result returned when submitting an utterance to the global speech floor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// Floor was available (or explicitly preempted) and this speaker now holds it.
    Granted(FloorGrant),
    /// Another speaker or the user holds the floor; request is queued by priority.
    Queued {
        request_id: u64,
        position: usize,
        replaced_stale: usize,
    },
    /// Request was rejected or suppressed without queueing.
    Dropped { reason: String },
}

/// Global one-speaker-at-a-time speech floor arbitrator shared across all teams.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SpeechFloor {
    generation: u64,
    next_request_id: u64,
    active: Option<FloorGrant>,
    user_speaking: bool,
    user_speaking_since: Option<u64>,
    queue: Vec<SpeechRequest>,
    max_queue: usize,
    progress_ttl_secs: u64,
    dropped_stale_count: u64,
    preemption_count: u64,
    last_preemption: Option<PreemptionRecord>,
    spoken_history: Vec<FloorGrant>,
}

impl Default for SpeechFloor {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeechFloor {
    /// Create a fresh idle speech floor with default bounds.
    pub fn new() -> Self {
        Self {
            generation: 1,
            next_request_id: 1,
            active: None,
            user_speaking: false,
            user_speaking_since: None,
            queue: Vec::new(),
            max_queue: DEFAULT_MAX_QUEUE,
            progress_ttl_secs: DEFAULT_PROGRESS_TTL_SECS,
            dropped_stale_count: 0,
            preemption_count: 0,
            last_preemption: None,
            spoken_history: Vec::new(),
        }
    }

    /// Configure maximum queued utterances and progress TTL.
    pub fn with_limits(mut self, max_queue: usize, progress_ttl_secs: u64) -> Self {
        self.max_queue = max_queue.max(1);
        self.progress_ttl_secs = progress_ttl_secs.max(1);
        self
    }

    /// Monotonic generation bumped on every preemption or stop.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// True when neither an agent team nor the user holds the floor.
    pub fn is_idle(&self) -> bool {
        self.active.is_none() && !self.user_speaking
    }

    /// True while the user is actively speaking and blocking agent audio.
    pub fn is_user_speaking(&self) -> bool {
        self.user_speaking
    }

    /// Returns the single currently speaking grant, if any.
    pub fn current_speaker(&self) -> Option<&FloorGrant> {
        self.active.as_ref()
    }

    /// Current floor state snapshot.
    pub fn state(&self) -> FloorState {
        if self.user_speaking {
            FloorState::UserHoldingFloor {
                since: self.user_speaking_since.unwrap_or(0),
            }
        } else if let Some(grant) = &self.active {
            FloorState::Speaking(grant.clone())
        } else {
            FloorState::Idle
        }
    }

    /// Number of utterances waiting behind the active speaker.
    pub fn pending_count(&self) -> usize {
        self.queue.len()
    }

    /// Priority-ordered view of waiting utterances (index 0 speaks next).
    pub fn pending_queue(&self) -> &[SpeechRequest] {
        &self.queue
    }

    /// Recently completed floor grants (newest last).
    pub fn spoken_history(&self) -> &[FloorGrant] {
        &self.spoken_history
    }

    /// Total stale progress updates replaced or expired so far.
    pub fn dropped_stale_count(&self) -> u64 {
        self.dropped_stale_count
    }

    /// Total number of preemptions triggered on this floor.
    pub fn preemption_count(&self) -> u64 {
        self.preemption_count
    }

    /// Most recent preemption event, if any.
    pub fn last_preemption(&self) -> Option<&PreemptionRecord> {
        self.last_preemption.as_ref()
    }

    /// Callback guard: returns `true` only if `(request_id, generation)` is still
    /// the sole active grant on the floor.
    pub fn is_grant_valid(&self, request_id: u64, generation: u64) -> bool {
        self.generation == generation
            && !self.user_speaking
            && self
                .active
                .as_ref()
                .is_some_and(|grant| grant.request_id == request_id && grant.generation == generation)
    }

    /// Submit a speech turn to the global floor.
    ///
    /// - If the floor is idle and the user is not speaking, grants immediately.
    /// - If busy, inserts into the strict priority queue (`Urgent` > `UserRequested`
    ///   > `Completion` > `Progress`, FIFO within each priority).
    /// - For `Progress` turns, replaces any queued stale progress sharing the same
    ///   dedupe key and drops duplicate text identical to the currently speaking turn.
    pub fn submit(
        &mut self,
        speaker: SpeakerRef,
        priority: SpeechPriority,
        text: impl Into<String>,
        dedupe_key: Option<String>,
        now_secs: u64,
    ) -> EnqueueOutcome {
        let raw = text.into();
        let cleaned = strip_ansi(&raw).trim().to_owned();
        if cleaned.is_empty() {
            return EnqueueOutcome::Dropped {
                reason: "Empty utterance ignored.".to_owned(),
            };
        }
        if sensitive(&cleaned) {
            return EnqueueOutcome::Dropped {
                reason: "Blocked sensitive credential text from speech floor.".to_owned(),
            };
        }
        let clipped = clip(&cleaned, MAX_SPEECH_BYTES);

        // Always expire stale queued progress before making scheduling decisions.
        self.prune_expired(now_secs);

        // Suppress exact duplicate progress if the active speaker is already reading it.
        if priority == SpeechPriority::Progress
            && let Some(active) = &self.active
            && active.priority == SpeechPriority::Progress
            && active.speaker.team_id == speaker.team_id
            && active.speaker.member_name == speaker.member_name
            && active.text.eq_ignore_ascii_case(&clipped)
        {
            self.dropped_stale_count += 1;
            return EnqueueOutcome::Dropped {
                reason: "Duplicate of currently spoken progress update.".to_owned(),
            };
        }

        let id = self.allocate_id();
        let request = SpeechRequest {
            id,
            speaker,
            priority,
            text: clipped,
            dedupe_key,
            generation: self.generation,
            enqueued_at: now_secs,
            ttl_secs: (priority == SpeechPriority::Progress).then_some(self.progress_ttl_secs),
        };

        // Fast path: floor is idle and user is not speaking.
        if self.active.is_none() && !self.user_speaking {
            let grant = self.grant_request(request, now_secs);
            self.active = Some(grant.clone());
            return EnqueueOutcome::Granted(grant);
        }

        // Deduplicate stale queued progress matching the same team/key.
        let mut replaced_stale = 0usize;
        if request.priority == SpeechPriority::Progress {
            let key = request.effective_dedupe_key();
            let before = self.queue.len();
            self.queue.retain(|existing| {
                !(existing.priority == SpeechPriority::Progress
                    && existing.effective_dedupe_key() == key)
            });
            replaced_stale = before - self.queue.len();
            self.dropped_stale_count += replaced_stale as u64;
        }

        // Enforce queue capacity by dropping oldest lowest-priority item first.
        if self.queue.len() >= self.max_queue {
            if let Some(evict_idx) = self.find_eviction_candidate(request.priority) {
                let evicted = self.queue.remove(evict_idx);
                if evicted.priority == SpeechPriority::Progress {
                    self.dropped_stale_count += 1;
                }
            } else {
                return EnqueueOutcome::Dropped {
                    reason: "Speech floor queue is full with higher-priority turns.".to_owned(),
                };
            }
        }

        let pos = self.insert_sorted(request);
        EnqueueOutcome::Queued {
            request_id: id,
            position: pos,
            replaced_stale,
        }
    }

    /// Submit an `Urgent` turn that immediately preempts a lower-priority active
    /// speaker (for example interrupting a `Progress` or `Completion` turn).
    ///
    /// Never preempts active user speech or another `Urgent` speaker.
    pub fn submit_urgent_preempting(
        &mut self,
        speaker: SpeakerRef,
        text: impl Into<String>,
        now_secs: u64,
    ) -> EnqueueOutcome {
        let raw = text.into();
        let cleaned = strip_ansi(&raw).trim().to_owned();
        if cleaned.is_empty() {
            return EnqueueOutcome::Dropped {
                reason: "Empty utterance ignored.".to_owned(),
            };
        }
        if sensitive(&cleaned) {
            return EnqueueOutcome::Dropped {
                reason: "Blocked sensitive credential text from speech floor.".to_owned(),
            };
        }

        let should_preempt = !self.user_speaking
            && self
                .active
                .as_ref()
                .is_some_and(|grant| grant.priority < SpeechPriority::Urgent);

        if should_preempt && let Some(preempted) = self.active.take() {
            self.generation += 1;
            self.preemption_count += 1;
            let requeued = preempted.priority >= SpeechPriority::Completion;
            if requeued {
                let requeue_req = SpeechRequest {
                    id: preempted.request_id,
                    speaker: preempted.speaker.clone(),
                    priority: preempted.priority,
                    text: preempted.text.clone(),
                    dedupe_key: None,
                    generation: self.generation,
                    enqueued_at: now_secs,
                    ttl_secs: None,
                };
                self.insert_sorted(requeue_req);
            } else {
                self.dropped_stale_count += 1;
            }
            self.last_preemption = Some(PreemptionRecord {
                grant: preempted,
                reason: PreemptReason::UrgentInterrupt,
                requeued,
                at: now_secs,
            });
        }

        self.submit(speaker, SpeechPriority::Urgent, cleaned, None, now_secs)
    }

    /// Mark the active utterance with `request_id` complete and grant the floor
    /// to the next highest-priority waiting speaker, if any.
    ///
    /// Ignores stale completions whose `request_id` does not match the active grant.
    pub fn finish_current(&mut self, request_id: u64, now_secs: u64) -> Option<FloorGrant> {
        if !self.finish_active_without_advancing(request_id) {
            return None;
        }
        self.advance(now_secs)
    }

    /// Retire the active grant matching `request_id` into spoken history without
    /// popping or activating the next queued request.
    pub(crate) fn finish_active_without_advancing(&mut self, request_id: u64) -> bool {
        let matches_active = self
            .active
            .as_ref()
            .is_some_and(|grant| grant.request_id == request_id);
        if !matches_active {
            return false;
        }
        if let Some(done) = self.active.take() {
            self.record_history(done);
        }
        true
    }

    /// Record a direct coordinator spoken reply in history without placing it in
    /// `active` or the pending queue (preventing coordinator replies from wedging
    /// the speech floor).
    pub(crate) fn record_direct_reply(
        &mut self,
        speaker: SpeakerRef,
        priority: SpeechPriority,
        text: impl Into<String>,
        now_secs: u64,
    ) -> Option<FloorGrant> {
        let raw = text.into();
        let cleaned = strip_ansi(&raw).trim().to_owned();
        if cleaned.is_empty() || sensitive(&cleaned) {
            return None;
        }
        let clipped = clip(&cleaned, MAX_SPEECH_BYTES);
        let id = self.allocate_id();
        let request = SpeechRequest {
            id,
            speaker,
            priority,
            text: clipped,
            dedupe_key: None,
            generation: self.generation,
            enqueued_at: now_secs,
            ttl_secs: None,
        };
        let grant = self.grant_request(request, now_secs);
        self.record_history(grant.clone());
        Some(grant)
    }

    /// Convenience helper when the caller finishes whoever currently holds the floor.
    pub fn complete_current(&mut self, now_secs: u64) -> Option<FloorGrant> {
        let id = self.active.as_ref()?.request_id;
        self.finish_current(id, now_secs)
    }

    /// Advance the floor if idle and the user is not speaking.
    pub fn advance(&mut self, now_secs: u64) -> Option<FloorGrant> {
        self.prune_expired(now_secs);
        if self.active.is_some() || self.user_speaking {
            return None;
        }
        let next = self.queue.first().cloned()?;
        self.queue.remove(0);
        let grant = self.grant_request(next, now_secs);
        self.active = Some(grant.clone());
        Some(grant)
    }

    /// Take the next undelivered grant for immediate TTS delivery without
    /// leaving `active` wedged or pre-popping/dropping subsequent queued turns.
    ///
    /// - Returns `None` while the user is speaking.
    /// - If an undelivered `active` grant exists, takes it once, records it in
    ///   history, and clears `active = None`.
    /// - Otherwise pops the highest-priority queued turn, records it in history,
    ///   leaves `active = None`, and returns the grant.
    pub fn take_next_for_delivery(&mut self, now_secs: u64) -> Option<FloorGrant> {
        self.prune_expired(now_secs);
        if self.user_speaking {
            return None;
        }
        if let Some(grant) = self.active.take() {
            self.record_history(grant.clone());
            return Some(grant);
        }
        if self.queue.is_empty() {
            return None;
        }
        let next = self.queue.remove(0);
        let grant = self.grant_request(next, now_secs);
        self.record_history(grant.clone());
        Some(grant)
    }

    /// Immediate preemption when the user begins speaking (voice barge-in).
    ///
    /// Bumps the floor generation (immediately invalidating any active audio stream),
    /// drops stale queued `Progress` updates, and holds the floor until
    /// [`Self::end_user_speech`] is called.
    pub fn preempt_for_user_speech(&mut self, now_secs: u64) -> Option<PreemptionRecord> {
        self.user_speaking = true;
        self.user_speaking_since = Some(now_secs);
        self.generation += 1;

        // Drop ephemeral progress updates so they do not play stale chatter after the user speaks.
        let before = self.queue.len();
        self.queue
            .retain(|req| req.priority != SpeechPriority::Progress);
        self.dropped_stale_count += (before - self.queue.len()) as u64;

        let preempted = self.active.take()?;
        self.preemption_count += 1;
        let record = PreemptionRecord {
            grant: preempted,
            reason: PreemptReason::UserSpeech,
            requeued: false,
            at: now_secs,
        };
        self.last_preemption = Some(record.clone());
        Some(record)
    }

    /// Release the user speech hold without automatically popping or granting a
    /// waiting turn from the queue.
    pub fn clear_user_speech(&mut self) {
        self.user_speaking = false;
        self.user_speaking_since = None;
    }

    /// Release the user speech hold and immediately advance to the highest-priority
    /// waiting team utterance, if any.
    pub fn end_user_speech(&mut self, now_secs: u64) -> Option<FloorGrant> {
        self.clear_user_speech();
        self.advance(now_secs)
    }

    /// Immediate preemption on user cancel / stop.
    ///
    /// Bumps the floor generation and silences the active speaker. When `clear_queue`
    /// is `true`, clears every queued utterance; otherwise clears `Progress` and
    /// `UserRequested` turns while keeping `Urgent` and `Completion` items.
    pub fn preempt_for_cancel(
        &mut self,
        clear_queue: bool,
        now_secs: u64,
    ) -> Option<PreemptionRecord> {
        self.generation += 1;
        self.user_speaking = false;
        self.user_speaking_since = None;

        if clear_queue {
            let progress_dropped = self
                .queue
                .iter()
                .filter(|r| r.priority == SpeechPriority::Progress)
                .count();
            self.dropped_stale_count += progress_dropped as u64;
            self.queue.clear();
        } else {
            let before = self.queue.len();
            self.queue.retain(|r| {
                matches!(
                    r.priority,
                    SpeechPriority::Urgent | SpeechPriority::Completion
                )
            });
            self.dropped_stale_count += (before - self.queue.len()) as u64;
        }

        let preempted = self.active.take()?;
        self.preemption_count += 1;
        let record = PreemptionRecord {
            grant: preempted,
            reason: PreemptReason::UserCancel,
            requeued: false,
            at: now_secs,
        };
        self.last_preemption = Some(record.clone());
        Some(record)
    }

    /// Isolate pause/cancel of one team: removes queued turns for `team_id` and
    /// immediately preempts the active speaker if and only if it belongs to `team_id`.
    ///
    /// Returns `(preempted_active, removed_queued_count)`.
    pub fn cancel_team(&mut self, team_id: u64, now_secs: u64) -> (bool, usize) {
        let before = self.queue.len();
        self.queue
            .retain(|req| req.speaker.team_id != Some(team_id));
        let removed_queued = before - self.queue.len();

        let active_matches = self
            .active
            .as_ref()
            .is_some_and(|grant| grant.speaker.team_id == Some(team_id));
        if active_matches && let Some(preempted) = self.active.take() {
            self.generation += 1;
            self.preemption_count += 1;
            self.last_preemption = Some(PreemptionRecord {
                grant: preempted,
                reason: PreemptReason::TeamStopped,
                requeued: false,
                at: now_secs,
            });
            return (true, removed_queued);
        }

        (false, removed_queued)
    }

    /// Explicitly prune expired progress items and collapse any duplicate progress
    /// keys, returning the number of stale entries removed.
    pub fn deduplicate_stale_progress(&mut self, now_secs: u64) -> usize {
        let mut removed = self.prune_expired(now_secs);
        // Walk backwards (newest first within equal priority) and retain only the
        // newest Progress entry per effective dedupe key.
        let mut seen = std::collections::BTreeSet::new();
        let mut keep = vec![true; self.queue.len()];
        for idx in (0..self.queue.len()).rev() {
            let req = &self.queue[idx];
            if req.priority == SpeechPriority::Progress {
                let key = req.effective_dedupe_key();
                if !seen.insert(key) {
                    keep[idx] = false;
                    removed += 1;
                    self.dropped_stale_count += 1;
                }
            }
        }
        let mut iter = keep.into_iter();
        self.queue.retain(|_| iter.next().unwrap_or(true));
        removed
    }

    /// Concise voice summary of who currently holds the floor and how many updates wait.
    pub fn spoken_status(&self) -> String {
        let head = match self.state() {
            FloorState::UserHoldingFloor { .. } => "You have the floor.".to_owned(),
            FloorState::Speaking(grant) => {
                format!("{} is speaking.", grant.speaker.display_label())
            }
            FloorState::Idle => "No team is speaking right now.".to_owned(),
        };
        match self.queue.len() {
            0 => head,
            1 => {
                let next = &self.queue[0];
                format!(
                    "{head} One update waiting from {} ({}).",
                    next.speaker.display_label(),
                    next.priority.label()
                )
            }
            n => {
                let next = &self.queue[0];
                format!(
                    "{head} {n} updates queued, next from {} ({}).",
                    next.speaker.display_label(),
                    next.priority.label()
                )
            }
        }
    }

    fn allocate_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn prune_expired(&mut self, now_secs: u64) -> usize {
        let before = self.queue.len();
        self.queue.retain(|req| !req.is_expired(now_secs));
        let removed = before - self.queue.len();
        self.dropped_stale_count += removed as u64;
        removed
    }

    fn insert_sorted(&mut self, request: SpeechRequest) -> usize {
        // Higher priority comes first; within equal priority, lower id (older) comes first.
        let pos = self
            .queue
            .iter()
            .position(|existing| {
                request.priority > existing.priority
                    || (request.priority == existing.priority && request.id < existing.id)
            })
            .unwrap_or(self.queue.len());
        self.queue.insert(pos, request);
        pos
    }

    fn find_eviction_candidate(&self, incoming_priority: SpeechPriority) -> Option<usize> {
        // Evict the oldest item of the lowest priority strictly lower than (or equal to
        // Progress) the incoming priority.
        let mut best: Option<(SpeechPriority, u64, usize)> = None;
        for (idx, item) in self.queue.iter().enumerate() {
            let eligible = item.priority < incoming_priority
                || (item.priority == SpeechPriority::Progress
                    && incoming_priority == SpeechPriority::Progress);
            if !eligible {
                continue;
            }
            let replace = match best {
                None => true,
                Some((p, id, _)) => item.priority < p || (item.priority == p && item.id < id),
            };
            if replace {
                best = Some((item.priority, item.id, idx));
            }
        }
        best.map(|(_, _, idx)| idx)
    }

    fn grant_request(&self, request: SpeechRequest, now_secs: u64) -> FloorGrant {
        let attributed_text = format_attributed_speech(&request.speaker, &request.text);
        FloorGrant {
            request_id: request.id,
            generation: self.generation,
            speaker: request.speaker,
            priority: request.priority,
            text: request.text,
            attributed_text,
            granted_at: now_secs,
        }
    }

    fn record_history(&mut self, grant: FloorGrant) {
        self.spoken_history.push(grant);
        if self.spoken_history.len() > MAX_SPOKEN_HISTORY {
            let excess = self.spoken_history.len() - MAX_SPOKEN_HISTORY;
            self.spoken_history.drain(0..excess);
        }
    }
}

/// Format spoken output with concise speaker attribution for screen-free listening.
pub fn format_attributed_speech(speaker: &SpeakerRef, text: &str) -> String {
    let trimmed = text.trim();
    if speaker.team_id.is_none() && speaker.team_name.eq_ignore_ascii_case("coordinator") {
        return trimmed.to_owned();
    }
    let label = speaker.display_label();
    let lower_text = trimmed.to_ascii_lowercase();
    let lower_label = label.to_ascii_lowercase();
    if lower_text.starts_with(&lower_label) {
        return trimmed.to_owned();
    }
    format!("{label}: {trimmed}")
}

/// Format a team name as a natural spoken label (for example `"qa"` -> `"QA team"`).
pub fn format_team_label(name: &str) -> String {
    let clean = name.trim();
    if clean.is_empty() {
        return "Team".to_owned();
    }
    let formatted = format_team_name(clean);
    if formatted.to_ascii_lowercase().ends_with(" team") {
        formatted
    } else {
        format!("{formatted} team")
    }
}

/// Capitalize a team name naturally while preserving common acronyms like `QA` and `UI`.
pub fn format_team_name(name: &str) -> String {
    name.split_whitespace()
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "qa" | "ui" | "ux" | "api" | "ai" | "ml" | "sre" | "ci" | "cd" | "ios" | "tts"
            ) {
                lower.to_ascii_uppercase()
            } else {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => {
                        let mut out = first.to_uppercase().to_string();
                        out.push_str(&chars.as_str().to_ascii_lowercase());
                        out
                    }
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
