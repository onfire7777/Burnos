//! Multiple concurrent named voice agent teams with global one-speaker-at-a-time
//! arbitration, cross-team handoffs, per-team pause/resume/cancel isolation, and
//! persistent JSON state.
#![forbid(unsafe_code)]

pub mod arbitrator;
pub mod handoff;
#[cfg(test)]
mod tests;

pub use arbitrator::{
    DEFAULT_MAX_QUEUE, DEFAULT_PROGRESS_TTL_SECS, EnqueueOutcome, FloorGrant, FloorState,
    MAX_SPEECH_BYTES, MAX_SPOKEN_HISTORY, PreemptReason, PreemptionRecord, SpeakerRef, SpeechFloor,
    SpeechPriority, SpeechRequest, format_attributed_speech, format_team_label, format_team_name,
};
pub use handoff::{
    ArtifactKind, HandoffLedger, HandoffPacket, HandoffRequest, HandoffStatus,
    MAX_ARTIFACT_BYTES, MAX_ARTIFACTS_PER_HANDOFF, MAX_CONTEXT_ENTRIES, MAX_LEDGER_PACKETS,
    MAX_SUMMARY_BYTES, TeamArtifact, build_context_brief, spoken_summary,
};

use crate::Result;
use crate::kokoro::VOICES;
use crate::store::{atomic_write, now};
use crate::tools::clip;
use handoff::{reject_sensitive, sanitize_text};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// Current JSON schema version for persisted team state.
pub const TEAMS_SCHEMA_VERSION: u32 = 1;

/// Filename written inside the caller-supplied profile directory.
pub const TEAMS_STATE_FILE: &str = "teams.json";

/// Maximum concurrent live teams allowed at one time.
pub const MAX_LIVE_TEAMS: usize = 12;

/// Maximum members allowed in a single team.
pub const MAX_MEMBERS_PER_TEAM: usize = 16;

/// Maximum artifacts stored directly on one team.
pub const MAX_ARTIFACTS_PER_TEAM: usize = 64;

/// Lifecycle status of an agent team or individual team member.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TeamStatus {
    Active,
    Paused,
    Waiting,
    Completed,
    Cancelled,
    Failed,
}

impl TeamStatus {
    /// Whether this team is still open and can run, pause, resume, or receive handoffs.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Active | Self::Paused | Self::Waiting)
    }

    /// Whether this team has reached a terminal state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }

    /// Concise spoken/display word for the status.
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Waiting => "waiting",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// One specialist agent belonging to an [`AgentTeam`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TeamMember {
    pub id: u64,
    pub name: String,
    pub role: String,
    pub status: TeamStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_index: Option<usize>,
    /// Optional BurnOS ledger job ID bound by the host harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_job_id: Option<u64>,
    pub updated_at: u64,
}

/// Named concurrent agent team with isolated lifecycle, members, artifacts, and context.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AgentTeam {
    pub id: u64,
    pub name: String,
    pub slug: String,
    pub goal: String,
    pub status: TeamStatus,
    pub members: Vec<TeamMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<TeamArtifact>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shared_context: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    /// Default Kokoro voice index hint (`0..crate::kokoro::VOICES.len()`).
    pub voice_index: usize,
    /// When `true`, suppresses non-urgent progress chatter while keeping the team running.
    #[serde(default)]
    pub muted: bool,
    pub created_at: u64,
    pub updated_at: u64,
    /// Per-team run generation incremented on pause, resume, redirect, or stop so
    /// stale worker callbacks are ignored cleanly.
    pub generation: u64,
}

impl AgentTeam {
    /// Count of members currently in [`TeamStatus::Active`].
    pub fn active_member_count(&self) -> usize {
        self.members
            .iter()
            .filter(|m| m.status == TeamStatus::Active)
            .count()
    }

    /// Build a [`SpeakerRef`] for this team or one of its named members.
    pub fn speaker_ref(&self, member: Option<&str>) -> SpeakerRef {
        match member {
            Some(member_name) => {
                let voice = self
                    .members
                    .iter()
                    .find(|m| m.name.eq_ignore_ascii_case(member_name))
                    .and_then(|m| m.voice_index)
                    .or(Some(self.voice_index));
                SpeakerRef::member(self.id, self.name.clone(), member_name, voice)
            }
            None => SpeakerRef::team(self.id, self.name.clone(), Some(self.voice_index)),
        }
    }

    /// Concise screen-free spoken status line for this team.
    pub fn brief_status(&self) -> String {
        let label = format_team_label(&self.name);
        let detail = match self.status {
            TeamStatus::Completed => self
                .result_summary
                .as_deref()
                .or(self.latest_progress.as_deref())
                .unwrap_or("finished"),
            TeamStatus::Failed => self
                .result_summary
                .as_deref()
                .unwrap_or("stopped after an error"),
            TeamStatus::Paused => self
                .latest_progress
                .as_deref()
                .or((!self.goal.is_empty()).then_some(self.goal.as_str()))
                .unwrap_or("on hold"),
            TeamStatus::Cancelled => "stopped",
            TeamStatus::Active | TeamStatus::Waiting => self
                .latest_progress
                .as_deref()
                .or((!self.goal.is_empty()).then_some(self.goal.as_str()))
                .unwrap_or("standing by for instructions"),
        };
        let muted = if self.muted { ", muted" } else { "" };
        format!(
            "{label} is {}{muted}: {}.",
            self.status.label(),
            clip(detail, 140)
        )
    }

    fn merge_handoff(&mut self, packet: &HandoffPacket, now_secs: u64) {
        for (k, v) in &packet.context {
            if self.shared_context.len() < MAX_CONTEXT_ENTRIES
                || self.shared_context.contains_key(k)
            {
                self.shared_context.insert(k.clone(), v.clone());
            }
        }
        self.shared_context.insert(
            format!("handoff_{}_from", packet.id),
            packet.from_team_name.clone(),
        );
        self.shared_context
            .insert(format!("handoff_{}_summary", packet.id), packet.summary.clone());

        for artifact in &packet.artifacts {
            if !self.artifacts.iter().any(|existing| existing.id == artifact.id) {
                self.artifacts.push(artifact.clone());
            }
        }
        if self.artifacts.len() > MAX_ARTIFACTS_PER_TEAM {
            let excess = self.artifacts.len() - MAX_ARTIFACTS_PER_TEAM;
            self.artifacts.drain(0..excess);
        }

        if let Some(instructions) = &packet.instructions {
            self.goal = instructions.clone();
        } else if self.goal.is_empty() {
            self.goal = format!(
                "Continue work from {}: {}",
                format_team_label(&packet.from_team_name),
                clip(&packet.summary, 200)
            );
        }
        self.latest_progress = Some(format!(
            "Received handoff from {}",
            format_team_label(&packet.from_team_name)
        ));
        if self.status == TeamStatus::Waiting {
            self.status = TeamStatus::Active;
            for member in &mut self.members {
                if member.status == TeamStatus::Waiting {
                    member.status = TeamStatus::Active;
                    member.updated_at = now_secs;
                }
            }
        }
        self.updated_at = now_secs;
    }
}

/// Declarative specification for creating a team (alone or in a batch).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TeamSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// Optional explicit `(member_name, role)` overrides; empty uses smart defaults.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<(String, String)>,
}

impl TeamSpec {
    /// Build a team spec with default specialist members.
    pub fn new(name: impl Into<String>, goal: Option<String>) -> Self {
        Self {
            name: name.into(),
            goal,
            members: Vec::new(),
        }
    }
}

/// Structured voice command parsed by [`parse_voice_command`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TeamCommand {
    CreateTeam {
        name: String,
        goal: String,
        members: Vec<(String, String)>,
    },
    CreateMultipleTeams {
        teams: Vec<TeamSpec>,
    },
    StatusAll,
    StatusTeam {
        team: String,
    },
    DirectTeam {
        team: String,
        instruction: String,
    },
    Handoff {
        from: String,
        to: String,
        instructions: Option<String>,
    },
    PauseTeam {
        team: String,
    },
    ResumeTeam {
        team: String,
    },
    StopTeam {
        team: String,
    },
    PauseAll,
    ResumeAll,
    StopAll,
    AddMember {
        team: String,
        member_name: String,
        role: String,
    },
    ReadArtifacts {
        team: String,
    },
    ShowHandoffs {
        team: Option<String>,
    },
    MuteTeam {
        team: String,
    },
    UnmuteTeam {
        team: String,
    },
    FloorStatus,
    NextSpeaker,
    StopSpeaking,
    ClearFinished,
}

/// Structured spoken and compact-card response returned by [`TeamManager`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TeamReply {
    /// Concise screen-free sentence for immediate TTS output.
    pub spoken: String,
    /// Compact card heading shown next to the orb when appropriate.
    pub card_title: String,
    /// Compact card detail lines.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub card_lines: Vec<String>,
    /// Team IDs created or affected by this command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected_team_ids: Vec<u64>,
    /// Active floor grant acquired or advanced by this command, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub floor_grant: Option<FloorGrant>,
    /// True when an in-flight speaker was preempted and host audio should cut immediately.
    pub preempted: bool,
    /// Created handoff ID, if this command initiated a cross-team handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<u64>,
    /// True when persistent team state was modified and saved to disk.
    pub changed_state: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct PersistedState {
    schema_version: u32,
    next_team_id: u64,
    next_member_id: u64,
    teams: Vec<AgentTeam>,
    handoffs: HandoffLedger,
}

impl Default for PersistedState {
    fn default() -> Self {
        Self {
            schema_version: TEAMS_SCHEMA_VERSION,
            next_team_id: 1,
            next_member_id: 1,
            teams: Vec::new(),
            handoffs: HandoffLedger::new(),
        }
    }
}

/// Coordinates multiple concurrent named voice agent teams, persistent JSON state,
/// cross-team handoffs, and the single global [`SpeechFloor`] arbitrator.
pub struct TeamManager {
    store_path: Option<PathBuf>,
    state: PersistedState,
    floor: SpeechFloor,
}

impl TeamManager {
    /// Open or initialize persistent team state inside `profile_dir`.
    ///
    /// Restores teams, members, artifacts, shared context, and the handoff ledger
    /// from `<profile_dir>/teams.json`. The live [`SpeechFloor`] always starts idle
    /// on open so no ghost speaker holds audio after a restart.
    pub fn open(profile_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = profile_dir.as_ref();
        fs::create_dir_all(dir)?;
        let store_path = dir.join(TEAMS_STATE_FILE);
        if store_path.is_symlink() {
            return Err("Refusing to open symlinked teams state file.".into());
        }
        let mut state = if store_path.try_exists()? {
            let bytes = fs::read(&store_path)?;
            if bytes.is_empty() {
                PersistedState::default()
            } else {
                let parsed: PersistedState = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("Failed to parse {}: {e}", store_path.display()))?;
                if parsed.schema_version > TEAMS_SCHEMA_VERSION {
                    return Err(format!(
                        "Unsupported teams state schema version {} (expected <= {TEAMS_SCHEMA_VERSION}).",
                        parsed.schema_version
                    )
                    .into());
                }
                parsed
            }
        } else {
            PersistedState::default()
        };
        let min_team_id = state
            .teams
            .iter()
            .map(|t| t.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        state.next_team_id = state.next_team_id.max(min_team_id).max(1);
        let min_member_id = state
            .teams
            .iter()
            .flat_map(|t| t.members.iter().map(|m| m.id))
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        state.next_member_id = state.next_member_id.max(min_member_id).max(1);
        Ok(Self {
            store_path: Some(store_path),
            state,
            floor: SpeechFloor::new(),
        })
    }

    /// Create a non-persistent in-memory manager (useful for ephemeral runs).
    pub fn in_memory() -> Self {
        Self {
            store_path: None,
            state: PersistedState::default(),
            floor: SpeechFloor::new(),
        }
    }

    /// Path to `<profile_dir>/teams.json`, or `None` when running in memory.
    pub fn store_path(&self) -> Option<&Path> {
        self.store_path.as_deref()
    }

    /// Atomically persist current team and handoff state to disk.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.store_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if path.is_symlink() {
            return Err("Refusing to write symlinked teams state file.".into());
        }
        let bytes = serde_json::to_vec_pretty(&self.state)?;
        atomic_write(path, &bytes)
    }

    /// Read-only access to the global one-speaker-at-a-time speech floor.
    pub fn floor(&self) -> &SpeechFloor {
        &self.floor
    }

    /// Mutable access to the global speech floor for advanced scheduling tests or hooks.
    pub fn floor_mut(&mut self) -> &mut SpeechFloor {
        &mut self.floor
    }

    /// Read-only access to the cross-team handoff ledger.
    pub fn handoffs(&self) -> &HandoffLedger {
        &self.state.handoffs
    }

    /// All known teams (live and terminal), oldest first.
    pub fn teams(&self) -> &[AgentTeam] {
        &self.state.teams
    }

    /// Currently live teams (`Active`, `Paused`, or `Waiting`).
    pub fn live_teams(&self) -> Vec<&AgentTeam> {
        self.state.teams.iter().filter(|t| t.status.is_live()).collect()
    }

    /// Look up a team by its numeric ID.
    pub fn team(&self, id: u64) -> Option<&AgentTeam> {
        self.state.teams.iter().find(|t| t.id == id)
    }

    /// Resolve a team by name, slug, `"the <name> team"`, numeric ID, or unique prefix.
    ///
    /// Prefers live teams over terminal history when names overlap.
    pub fn find_team(&self, query: &str) -> Result<&AgentTeam> {
        let id = self.resolve_team_id(query)?;
        self.team(id)
            .ok_or_else(|| format!("I couldn't find a team matching \"{query}\".").into())
    }

    /// Mutable lookup by team name, slug, or ID.
    pub fn find_team_mut(&mut self, query: &str) -> Result<&mut AgentTeam> {
        let id = self.resolve_team_id(query)?;
        self.state
            .teams
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("I couldn't find a team matching \"{query}\".").into())
    }

    /// Parse and execute a natural spoken utterance if it targets agent teams.
    ///
    /// Returns `Ok(None)` when the utterance is unrelated so the host harness can
    /// fall through cleanly to ordinary conversation or other routers.
    pub fn handle_voice(&mut self, utterance: &str) -> Result<Option<TeamReply>> {
        self.handle_voice_at(utterance, now())
    }

    /// Deterministic-clock variant of [`Self::handle_voice`].
    pub fn handle_voice_at(&mut self, utterance: &str, now_secs: u64) -> Result<Option<TeamReply>> {
        let Some(cmd) = parse_voice_command(utterance) else {
            return Ok(None);
        };
        let reply = self.execute_at(cmd, now_secs)?;
        Ok(Some(reply))
    }

    /// Execute a structured [`TeamCommand`] using the wall clock.
    pub fn execute(&mut self, cmd: TeamCommand) -> Result<TeamReply> {
        self.execute_at(cmd, now())
    }

    /// Execute a structured [`TeamCommand`] at an explicit timestamp.
    pub fn execute_at(&mut self, cmd: TeamCommand, now_secs: u64) -> Result<TeamReply> {
        match cmd {
            TeamCommand::CreateTeam {
                name,
                goal,
                members,
            } => {
                let team = self.create_team_at(&name, &goal, members, now_secs)?;
                let label = format_team_label(&team.name);
                let spoken = if team.goal.is_empty() {
                    format!(
                        "Created {label} with {} members, standing by.",
                        team.members.len()
                    )
                } else {
                    let clean_goal = team.goal.trim().trim_end_matches('.');
                    format!(
                        "Created {label} with {} members {}.",
                        team.members.len(),
                        format_team_goal_phrase(clean_goal)
                    )
                };
                let card_lines = vec![team.brief_status()];
                Ok(self.finish_reply(
                    spoken,
                    label,
                    card_lines,
                    vec![team.id],
                    false,
                    None,
                    true,
                    false,
                    now_secs,
                ))
            }
            TeamCommand::CreateMultipleTeams { teams } => {
                let created = self.create_teams_at(teams, now_secs)?;
                let names: Vec<String> = created
                    .iter()
                    .map(|t| format_team_label(&t.name))
                    .collect();
                let ids: Vec<u64> = created.iter().map(|t| t.id).collect();
                let card_lines: Vec<String> = created.iter().map(AgentTeam::brief_status).collect();
                let spoken = format!(
                    "Spun up {} teams: {}. Only one team will speak at a time.",
                    created.len(),
                    join_spoken_list(&names)
                );
                Ok(self.finish_reply(
                    spoken,
                    "Agent teams".to_owned(),
                    card_lines,
                    ids,
                    false,
                    None,
                    true,
                    false,
                    now_secs,
                ))
            }
            TeamCommand::StatusAll => Ok(self.status_all_at(now_secs)),
            TeamCommand::StatusTeam { team } => self.status_team_at(&team, now_secs),
            TeamCommand::DirectTeam { team, instruction } => {
                self.direct_team_at(&team, &instruction, now_secs)
            }
            TeamCommand::Handoff {
                from,
                to,
                instructions,
            } => self.handoff_at(&from, &to, instructions.as_deref(), now_secs),
            TeamCommand::PauseTeam { team } => self.pause_team_at(&team, now_secs),
            TeamCommand::ResumeTeam { team } => self.resume_team_at(&team, now_secs),
            TeamCommand::StopTeam { team } => self.stop_team_at(&team, now_secs),
            TeamCommand::PauseAll => self.pause_all_at(now_secs),
            TeamCommand::ResumeAll => self.resume_all_at(now_secs),
            TeamCommand::StopAll => self.stop_all_at(now_secs),
            TeamCommand::AddMember {
                team,
                member_name,
                role,
            } => self.add_member_at(&team, &member_name, &role, now_secs),
            TeamCommand::ReadArtifacts { team } => self.read_artifacts_at(&team, now_secs),
            TeamCommand::ShowHandoffs { team } => self.show_handoffs_at(team.as_deref(), now_secs),
            TeamCommand::MuteTeam { team } => self.set_team_muted_at(&team, true, now_secs),
            TeamCommand::UnmuteTeam { team } => self.set_team_muted_at(&team, false, now_secs),
            TeamCommand::FloorStatus => {
                self.floor.deduplicate_stale_progress(now_secs);
                let spoken = self.floor.spoken_status();
                let mut lines = vec![spoken.clone()];
                for req in self.floor.pending_queue().iter().take(4) {
                    lines.push(format!(
                        "[{}] {}: {}",
                        req.priority.label(),
                        req.speaker.display_label(),
                        clip(&req.text, 80)
                    ));
                }
                Ok(TeamReply {
                    spoken,
                    card_title: "Speech floor".to_owned(),
                    card_lines: lines,
                    affected_team_ids: Vec::new(),
                    floor_grant: self.floor.current_speaker().cloned(),
                    preempted: false,
                    handoff_id: None,
                    changed_state: false,
                })
            }
            TeamCommand::NextSpeaker => {
                let preempted = self.floor.current_speaker().is_some();
                if let Some(active_id) = self.floor.current_speaker().map(|g| g.request_id) {
                    let _ = self.floor.finish_active_without_advancing(active_id);
                }
                self.floor.clear_user_speech();
                let next = self.floor.take_next_for_delivery(now_secs);
                match next {
                    Some(grant) => Ok(TeamReply {
                        spoken: grant.attributed_text.clone(),
                        card_title: grant.speaker.display_label(),
                        card_lines: vec![grant.attributed_text.clone()],
                        affected_team_ids: grant.speaker.team_id.into_iter().collect(),
                        floor_grant: Some(grant),
                        preempted,
                        handoff_id: None,
                        changed_state: false,
                    }),
                    None => Ok(TeamReply {
                        spoken: "There are no waiting team updates.".to_owned(),
                        card_title: "Speech floor".to_owned(),
                        card_lines: vec!["Queue is empty.".to_owned()],
                        affected_team_ids: Vec::new(),
                        floor_grant: None,
                        preempted,
                        handoff_id: None,
                        changed_state: false,
                    }),
                }
            }
            TeamCommand::StopSpeaking => {
                let record = self.floor.preempt_for_cancel(false, now_secs);
                let spoken = if record.is_some() {
                    "Silenced team speech. Running teams continue in the background.".to_owned()
                } else {
                    "No team was speaking.".to_owned()
                };
                Ok(TeamReply {
                    spoken,
                    card_title: "Speech floor".to_owned(),
                    card_lines: vec![self.floor.spoken_status()],
                    affected_team_ids: Vec::new(),
                    floor_grant: None,
                    preempted: record.is_some(),
                    handoff_id: None,
                    changed_state: false,
                })
            }
            TeamCommand::ClearFinished => self.clear_finished_at(now_secs),
        }
    }

    /// Create a new named agent team and persist state.
    pub fn create_team(
        &mut self,
        name: &str,
        goal: &str,
        members: Vec<(String, String)>,
    ) -> Result<AgentTeam> {
        self.create_team_at(name, goal, members, now())
    }

    /// Deterministic-clock variant of [`Self::create_team`].
    pub fn create_team_at(
        &mut self,
        name: &str,
        goal: &str,
        members: Vec<(String, String)>,
        now_secs: u64,
    ) -> Result<AgentTeam> {
        let mut created = self.create_teams_at(
            vec![TeamSpec {
                name: name.to_owned(),
                goal: (!goal.trim().is_empty()).then(|| goal.trim().to_owned()),
                members,
            }],
            now_secs,
        )?;
        Ok(created.remove(0))
    }

    /// Atomically validate and create multiple concurrent teams at once.
    pub fn create_teams(&mut self, specs: Vec<TeamSpec>) -> Result<Vec<AgentTeam>> {
        self.create_teams_at(specs, now())
    }

    /// Deterministic-clock variant of [`Self::create_teams`].
    pub fn create_teams_at(
        &mut self,
        specs: Vec<TeamSpec>,
        now_secs: u64,
    ) -> Result<Vec<AgentTeam>> {
        if specs.is_empty() {
            return Err("Specify at least one team to create.".into());
        }
        let current_live = self.live_teams().len();
        if current_live + specs.len() > MAX_LIVE_TEAMS {
            return Err(format!(
                "You can have at most {MAX_LIVE_TEAMS} active teams at once. Stop a team first."
            )
            .into());
        }

        // Validate the whole batch before mutating state so failures stay atomic.
        let mut normalized_specs = Vec::with_capacity(specs.len());
        let mut batch_slugs = std::collections::BTreeSet::new();
        for spec in specs {
            let raw_name = clean_team_ref(&spec.name);
            let name = sanitize_text(&raw_name, 80, "Team name")?;
            if name.is_empty() {
                return Err("Give the team a name, like research, coding, or QA.".into());
            }
            let slug = canonical_slug(&name);
            if slug.is_empty() {
                return Err("Give the team a valid name.".into());
            }
            if !batch_slugs.insert(slug.clone()) {
                return Err(format!(
                    "Duplicate team name \"{}\" in the same request.",
                    format_team_name(&name)
                )
                .into());
            }
            if self
                .state
                .teams
                .iter()
                .any(|t| t.status.is_live() && t.slug == slug)
            {
                return Err(format!("{} is already active.", format_team_label(&name)).into());
            }
            let goal = match spec.goal {
                Some(g) => sanitize_text(&g, 512, "Team goal")?,
                None => String::new(),
            };
            if spec.members.len() > MAX_MEMBERS_PER_TEAM {
                return Err(format!(
                    "A team can have at most {MAX_MEMBERS_PER_TEAM} members."
                )
                .into());
            }
            let mut clean_members = Vec::with_capacity(spec.members.len());
            for (m_name, m_role) in spec.members {
                let mn = sanitize_text(&m_name, 80, "Member name")?;
                let mr = sanitize_text(&m_role, 80, "Member role")?;
                if mn.is_empty() || mr.is_empty() {
                    return Err("Each team member needs a name and role.".into());
                }
                clean_members.push((mn, mr));
            }
            normalized_specs.push((name, slug, goal, clean_members));
        }

        let mut created = Vec::with_capacity(normalized_specs.len());
        for (name, slug, goal, explicit_members) in normalized_specs {
            let team_id = self.state.next_team_id.max(1);
            self.state.next_team_id = team_id.saturating_add(1);
            let voice_index = (team_id.saturating_sub(1) as usize) % VOICES.len();
            let member_defs = if explicit_members.is_empty() {
                default_members_for(&slug, &name)
            } else {
                explicit_members
            };
            let mut members = Vec::with_capacity(member_defs.len());
            for (idx, (m_name, m_role)) in member_defs.into_iter().enumerate() {
                let member_id = self.state.next_member_id.max(1);
                self.state.next_member_id = member_id.saturating_add(1);
                members.push(TeamMember {
                    id: member_id,
                    name: m_name,
                    role: m_role,
                    status: TeamStatus::Active,
                    current_task: (!goal.is_empty()).then(|| goal.clone()),
                    last_output: None,
                    voice_index: Some((voice_index + idx) % VOICES.len()),
                    linked_job_id: None,
                    updated_at: now_secs,
                });
            }
            let team = AgentTeam {
                id: team_id,
                name: format_team_name(&name),
                slug,
                goal,
                status: TeamStatus::Active,
                members,
                artifacts: Vec::new(),
                shared_context: BTreeMap::new(),
                latest_progress: None,
                result_summary: None,
                voice_index,
                muted: false,
                created_at: now_secs,
                updated_at: now_secs,
                generation: 1,
            };
            self.state.teams.push(team.clone());
            created.push(team);
        }

        self.save()?;
        Ok(created)
    }

    /// Direct or update the active goal of a specific team.
    pub fn direct_team(&mut self, query: &str, instruction: &str) -> Result<TeamReply> {
        self.direct_team_at(query, instruction, now())
    }

    /// Deterministic-clock variant of [`Self::direct_team`].
    pub fn direct_team_at(
        &mut self,
        query: &str,
        instruction: &str,
        now_secs: u64,
    ) -> Result<TeamReply> {
        let clean = sanitize_text(instruction, 512, "Team instruction")?;
        if clean.is_empty() {
            return Err("Tell me what you want the team to do.".into());
        }
        let id = self.resolve_team_id(query)?;
        let (label, status_note) = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Team not found.")?;
            if team.status == TeamStatus::Cancelled {
                return Err(format!(
                    "{} was stopped. Create a new team to start fresh.",
                    format_team_label(&team.name)
                )
                .into());
            }
            team.generation += 1;
            team.goal = clean.clone();
            team.latest_progress = None;
            if team.status == TeamStatus::Waiting || team.status == TeamStatus::Completed {
                team.status = TeamStatus::Active;
            }
            for member in &mut team.members {
                if member.status != TeamStatus::Paused && member.status != TeamStatus::Cancelled {
                    member.status = TeamStatus::Active;
                    member.current_task = Some(clean.clone());
                    member.updated_at = now_secs;
                }
            }
            team.updated_at = now_secs;
            (
                format_team_label(&team.name),
                if team.status == TeamStatus::Paused {
                    " (still paused until you resume it)"
                } else {
                    ""
                },
            )
        };
        self.save()?;
        let spoken = format!("Updated {label} to {clean}{status_note}.");
        Ok(self.finish_reply(
            spoken,
            label,
            vec![format!("Goal: {clean}")],
            vec![id],
            false,
            None,
            true,
            false,
            now_secs,
        ))
    }

    /// Add a specialist member to a live team.
    pub fn add_member(
        &mut self,
        query: &str,
        member_name: &str,
        role: &str,
    ) -> Result<TeamReply> {
        self.add_member_at(query, member_name, role, now())
    }

    /// Deterministic-clock variant of [`Self::add_member`].
    pub fn add_member_at(
        &mut self,
        query: &str,
        member_name: &str,
        role: &str,
        now_secs: u64,
    ) -> Result<TeamReply> {
        let clean_name = sanitize_text(member_name, 80, "Member name")?;
        let clean_role = sanitize_text(role, 80, "Member role")?;
        if clean_name.is_empty() || clean_role.is_empty() {
            return Err("Specify the new member's name or role.".into());
        }
        let id = self.resolve_team_id(query)?;
        let member_id = self.state.next_member_id;
        let label = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Team not found.")?;
            if !team.status.is_live() {
                return Err(format!(
                    "{} is {} and cannot accept new members.",
                    format_team_label(&team.name),
                    team.status.label()
                )
                .into());
            }
            if team.members.len() >= MAX_MEMBERS_PER_TEAM {
                return Err(format!(
                    "{} already has the maximum of {MAX_MEMBERS_PER_TEAM} members.",
                    format_team_label(&team.name)
                )
                .into());
            }
            let voice = (team.voice_index + team.members.len()) % VOICES.len();
            team.members.push(TeamMember {
                id: member_id,
                name: clean_name.clone(),
                role: clean_role.clone(),
                status: team.status,
                current_task: (!team.goal.is_empty()).then(|| team.goal.clone()),
                last_output: None,
                voice_index: Some(voice),
                linked_job_id: None,
                updated_at: now_secs,
            });
            team.updated_at = now_secs;
            format_team_label(&team.name)
        };
        self.state.next_member_id += 1;
        self.save()?;
        let spoken = format!("Added {clean_name} ({clean_role}) to {label}.");
        Ok(self.finish_reply(
            spoken,
            label,
            vec![format!("Added {clean_name} as {clean_role}")],
            vec![id],
            false,
            None,
            true,
            false,
            now_secs,
        ))
    }

    /// Pause one team in complete isolation without disturbing other teams.
    pub fn pause_team(&mut self, query: &str) -> Result<TeamReply> {
        self.pause_team_at(query, now())
    }

    /// Deterministic-clock variant of [`Self::pause_team`].
    pub fn pause_team_at(&mut self, query: &str, now_secs: u64) -> Result<TeamReply> {
        let id = self.resolve_team_id(query)?;
        let (label, already_paused) = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Team not found.")?;
            let label = format_team_label(&team.name);
            if team.status.is_terminal() {
                return Err(format!("{label} is already {}.", team.status.label()).into());
            }
            if team.status == TeamStatus::Paused {
                (label, true)
            } else {
                team.status = TeamStatus::Paused;
                team.generation += 1;
                team.updated_at = now_secs;
                for member in &mut team.members {
                    if member.status == TeamStatus::Active || member.status == TeamStatus::Waiting {
                        member.status = TeamStatus::Paused;
                        member.updated_at = now_secs;
                    }
                }
                (label, false)
            }
        };

        let (preempted, _) = self.floor.cancel_team(id, now_secs);
        if !already_paused {
            self.save()?;
        }
        let spoken = if already_paused {
            format!("{label} is already paused.")
        } else {
            format!("Paused {label}. Other teams keep running.")
        };
        Ok(self.finish_reply(
            spoken,
            label,
            vec!["Status: paused".to_string()],
            vec![id],
            preempted,
            None,
            !already_paused,
            false,
            now_secs,
        ))
    }

    /// Resume one paused team in isolation and automatically accept any pending handoffs.
    pub fn resume_team(&mut self, query: &str) -> Result<TeamReply> {
        self.resume_team_at(query, now())
    }

    /// Deterministic-clock variant of [`Self::resume_team`].
    pub fn resume_team_at(&mut self, query: &str, now_secs: u64) -> Result<TeamReply> {
        let id = self.resolve_team_id(query)?;
        let accepted = self.state.handoffs.accept_pending_for(id, now_secs);
        let (label, already_active) = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Team not found.")?;
            let label = format_team_label(&team.name);
            if team.status.is_terminal() {
                return Err(format!(
                    "{label} is {} and cannot be resumed.",
                    team.status.label()
                )
                .into());
            }
            let already = team.status == TeamStatus::Active && accepted.is_empty();
            if !already {
                team.status = TeamStatus::Active;
                team.generation += 1;
                team.updated_at = now_secs;
                for member in &mut team.members {
                    if member.status == TeamStatus::Paused || member.status == TeamStatus::Waiting {
                        member.status = TeamStatus::Active;
                        member.updated_at = now_secs;
                    }
                }
                for packet in &accepted {
                    team.merge_handoff(packet, now_secs);
                }
            }
            (label, already)
        };
        if !already_active {
            self.save()?;
        }
        let spoken = if already_active {
            format!("{label} is already running.")
        } else if accepted.is_empty() {
            format!("Resumed {label}.")
        } else {
            let count = accepted.len();
            let noun = if count == 1 { "handoff" } else { "handoffs" };
            format!("Resumed {label} and delivered {count} pending {noun}.")
        };
        let mut lines = vec!["Status: active".to_owned()];
        for packet in &accepted {
            lines.push(spoken_summary(packet));
        }
        Ok(self.finish_reply(
            spoken,
            label,
            lines,
            vec![id],
            false,
            accepted.last().map(|p| p.id),
            !already_active,
            false,
            now_secs,
        ))
    }

    /// Stop (cancel) one team in isolation without disturbing other teams.
    pub fn stop_team(&mut self, query: &str) -> Result<TeamReply> {
        self.stop_team_at(query, now())
    }

    /// Deterministic-clock variant of [`Self::stop_team`].
    pub fn stop_team_at(&mut self, query: &str, now_secs: u64) -> Result<TeamReply> {
        let id = self.resolve_team_id(query)?;
        let (label, already_stopped) = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Team not found.")?;
            let label = format_team_label(&team.name);
            if team.status == TeamStatus::Cancelled {
                (label, true)
            } else {
                team.status = TeamStatus::Cancelled;
                team.generation += 1;
                team.updated_at = now_secs;
                for member in &mut team.members {
                    if !member.status.is_terminal() {
                        member.status = TeamStatus::Cancelled;
                        member.updated_at = now_secs;
                    }
                }
                (label, false)
            }
        };

        let (preempted, _) = self.floor.cancel_team(id, now_secs);
        let rejected = self
            .state
            .handoffs
            .reject_pending_for_team(id, "Target team was stopped.", now_secs);
        if !already_stopped || rejected > 0 {
            self.save()?;
        }
        let remaining_live = self.live_teams().len();
        let spoken = if already_stopped {
            format!("{label} is already stopped.")
        } else if remaining_live == 0 {
            format!("Stopped {label}.")
        } else if remaining_live == 1 {
            format!("Stopped {label}. 1 other team is still running.")
        } else {
            format!("Stopped {label}. {remaining_live} other teams are still running.")
        };
        Ok(self.finish_reply(
            spoken,
            label,
            vec!["Status: cancelled".to_owned()],
            vec![id],
            preempted,
            None,
            !already_stopped,
            false,
            now_secs,
        ))
    }

    /// Pause all active teams at once.
    pub fn pause_all(&mut self) -> Result<TeamReply> {
        self.pause_all_at(now())
    }

    /// Deterministic-clock variant of [`Self::pause_all`].
    pub fn pause_all_at(&mut self, now_secs: u64) -> Result<TeamReply> {
        let mut paused_ids = Vec::new();
        for team in &mut self.state.teams {
            if matches!(team.status, TeamStatus::Active | TeamStatus::Waiting) {
                team.status = TeamStatus::Paused;
                team.generation += 1;
                team.updated_at = now_secs;
                for member in &mut team.members {
                    if matches!(member.status, TeamStatus::Active | TeamStatus::Waiting) {
                        member.status = TeamStatus::Paused;
                        member.updated_at = now_secs;
                    }
                }
                paused_ids.push(team.id);
            }
        }
        let preempted = self.floor.preempt_for_cancel(false, now_secs).is_some();
        if !paused_ids.is_empty() {
            self.save()?;
        }
        let spoken = match paused_ids.len() {
            0 => "No active teams to pause.".to_owned(),
            1 => "Paused 1 team.".to_owned(),
            n => format!("Paused all {n} active teams."),
        };
        Ok(self.finish_reply(
            spoken,
            "Agent teams".to_owned(),
            vec![format!("Paused: {}", paused_ids.len())],
            paused_ids.clone(),
            preempted,
            None,
            !paused_ids.is_empty(),
            false,
            now_secs,
        ))
    }

    /// Resume all paused teams and deliver any pending handoffs to each.
    pub fn resume_all(&mut self) -> Result<TeamReply> {
        self.resume_all_at(now())
    }

    /// Deterministic-clock variant of [`Self::resume_all`].
    pub fn resume_all_at(&mut self, now_secs: u64) -> Result<TeamReply> {
        let paused_ids: Vec<u64> = self
            .state
            .teams
            .iter()
            .filter(|t| t.status == TeamStatus::Paused)
            .map(|t| t.id)
            .collect();
        let mut delivered = 0usize;
        for id in &paused_ids {
            let accepted = self.state.handoffs.accept_pending_for(*id, now_secs);
            delivered += accepted.len();
            if let Some(team) = self.state.teams.iter_mut().find(|t| t.id == *id) {
                team.status = TeamStatus::Active;
                team.generation += 1;
                team.updated_at = now_secs;
                for member in &mut team.members {
                    if member.status == TeamStatus::Paused {
                        member.status = TeamStatus::Active;
                        member.updated_at = now_secs;
                    }
                }
                for packet in &accepted {
                    team.merge_handoff(packet, now_secs);
                }
            }
        }
        if !paused_ids.is_empty() {
            self.save()?;
        }
        let spoken = match (paused_ids.len(), delivered) {
            (0, _) => "No paused teams to resume.".to_owned(),
            (1, 0) => "Resumed 1 team.".to_owned(),
            (n, 0) => format!("Resumed all {n} paused teams."),
            (n, d) => {
                let team_word = if n == 1 { "team" } else { "teams" };
                let handoff_word = if d == 1 { "handoff" } else { "handoffs" };
                format!("Resumed {n} {team_word} and delivered {d} pending {handoff_word}.")
            }
        };
        Ok(self.finish_reply(
            spoken,
            "Agent teams".to_owned(),
            vec![format!("Resumed: {}", paused_ids.len())],
            paused_ids.clone(),
            false,
            None,
            !paused_ids.is_empty(),
            false,
            now_secs,
        ))
    }

    /// Stop all live teams immediately and clear the speech floor.
    pub fn stop_all(&mut self) -> Result<TeamReply> {
        self.stop_all_at(now())
    }

    /// Deterministic-clock variant of [`Self::stop_all`].
    pub fn stop_all_at(&mut self, now_secs: u64) -> Result<TeamReply> {
        let mut stopped_ids = Vec::new();
        for team in &mut self.state.teams {
            if team.status.is_live() {
                team.status = TeamStatus::Cancelled;
                team.generation += 1;
                team.updated_at = now_secs;
                for member in &mut team.members {
                    if !member.status.is_terminal() {
                        member.status = TeamStatus::Cancelled;
                        member.updated_at = now_secs;
                    }
                }
                stopped_ids.push(team.id);
            }
        }
        for id in &stopped_ids {
            self.state
                .handoffs
                .reject_pending_for_team(*id, "All teams were stopped.", now_secs);
        }
        let preempted = self.floor.preempt_for_cancel(true, now_secs).is_some();
        if !stopped_ids.is_empty() {
            self.save()?;
        }
        let spoken = match stopped_ids.len() {
            0 => "There are no active teams to stop.".to_owned(),
            1 => "Stopped 1 team and cleared the speech queue.".to_owned(),
            n => format!("Stopped all {n} teams and cleared the speech queue."),
        };
        Ok(TeamReply {
            spoken,
            card_title: "Agent teams".to_owned(),
            card_lines: vec![format!("Stopped: {}", stopped_ids.len())],
            affected_team_ids: stopped_ids.clone(),
            floor_grant: None,
            preempted,
            handoff_id: None,
            changed_state: !stopped_ids.is_empty(),
        })
    }

    /// Mute or unmute non-urgent progress chatter for one team.
    pub fn set_team_muted(&mut self, query: &str, muted: bool) -> Result<TeamReply> {
        self.set_team_muted_at(query, muted, now())
    }

    /// Deterministic-clock variant of [`Self::set_team_muted`].
    pub fn set_team_muted_at(
        &mut self,
        query: &str,
        muted: bool,
        now_secs: u64,
    ) -> Result<TeamReply> {
        let id = self.resolve_team_id(query)?;
        let label = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or("Team not found.")?;
            team.muted = muted;
            team.updated_at = now_secs;
            format_team_label(&team.name)
        };
        let preempted = if muted {
            self.floor.cancel_team(id, now_secs).0
        } else {
            false
        };
        self.save()?;
        let spoken = if muted {
            format!("Muted {label}. Urgent alerts will still come through.")
        } else {
            format!("Unmuted {label}.")
        };
        Ok(self.finish_reply(
            spoken,
            label,
            vec![format!("Muted: {muted}")],
            vec![id],
            preempted,
            None,
            true,
            false,
            now_secs,
        ))
    }

    /// Remove terminal (`Completed`, `Cancelled`, `Failed`) teams from the roster.
    pub fn clear_finished(&mut self) -> Result<TeamReply> {
        self.clear_finished_at(now())
    }

    /// Deterministic-clock variant of [`Self::clear_finished`].
    pub fn clear_finished_at(&mut self, now_secs: u64) -> Result<TeamReply> {
        let before = self.state.teams.len();
        self.state.teams.retain(|t| t.status.is_live());
        let removed = before - self.state.teams.len();
        if removed > 0 {
            self.save()?;
        }
        let spoken = match removed {
            0 => "There are no finished teams to clear.".to_owned(),
            1 => "Cleared 1 finished team.".to_owned(),
            n => format!("Cleared {n} finished teams."),
        };
        Ok(self.finish_reply(
            spoken,
            "Agent teams".to_owned(),
            vec![format!("Cleared: {removed}")],
            Vec::new(),
            false,
            None,
            removed > 0,
            false,
            now_secs,
        ))
    }

    /// Execute a cross-team handoff transferring summary, artifacts, and shared context.
    pub fn handoff(
        &mut self,
        from_query: &str,
        to_query: &str,
        instructions: Option<&str>,
    ) -> Result<TeamReply> {
        self.handoff_at(from_query, to_query, instructions, now())
    }

    /// Deterministic-clock variant of [`Self::handoff`].
    pub fn handoff_at(
        &mut self,
        from_query: &str,
        to_query: &str,
        instructions: Option<&str>,
        now_secs: u64,
    ) -> Result<TeamReply> {
        let from_id = self.resolve_team_id(from_query)?;
        let to_id = self.resolve_team_id(to_query)?;
        if from_id == to_id {
            return Err("A team cannot hand off to itself.".into());
        }

        let (from_name, from_status, summary, artifacts, context) = {
            let src = self
                .state
                .teams
                .iter()
                .find(|t| t.id == from_id)
                .ok_or("Source team not found.")?;
            if src.status == TeamStatus::Cancelled {
                return Err(format!(
                    "{} was stopped and cannot hand off.",
                    format_team_label(&src.name)
                )
                .into());
            }
            let summary = src
                .result_summary
                .clone()
                .or_else(|| src.latest_progress.clone())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| (!src.goal.is_empty()).then(|| format!("Work on: {}", src.goal)))
                .unwrap_or_else(|| format!("Handoff from {}", format_team_label(&src.name)));
            let artifacts = src
                .artifacts
                .iter()
                .take(MAX_ARTIFACTS_PER_HANDOFF)
                .cloned()
                .collect::<Vec<_>>();
            let context = src
                .shared_context
                .iter()
                .take(MAX_CONTEXT_ENTRIES)
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect::<BTreeMap<_, _>>();
            (src.name.clone(), src.status, summary, artifacts, context)
        };
        let _ = from_status;

        let (to_name, target_accepts_immediately) = {
            let dst = self
                .state
                .teams
                .iter()
                .find(|t| t.id == to_id)
                .ok_or("Target team not found.")?;
            if dst.status.is_terminal() {
                return Err(format!(
                    "{} is {} and cannot receive a handoff.",
                    format_team_label(&dst.name),
                    dst.status.label()
                )
                .into());
            }
            (
                dst.name.clone(),
                matches!(dst.status, TeamStatus::Active | TeamStatus::Waiting),
            )
        };

        let packet = self.state.handoffs.create_handoff(
            HandoffRequest {
                from_team_id: from_id,
                from_team_name: from_name,
                to_team_id: to_id,
                to_team_name: to_name,
                summary,
                instructions: instructions.map(str::to_owned),
                artifacts,
                context,
            },
            target_accepts_immediately,
            now_secs,
        )?;

        if packet.status == HandoffStatus::Accepted
            && let Some(dst) = self.state.teams.iter_mut().find(|t| t.id == to_id)
        {
            dst.merge_handoff(&packet, now_secs);
        }

        self.save()?;
        let spoken = spoken_summary(&packet);
        let brief_lines = build_context_brief(&packet)
            .lines()
            .take(6)
            .map(str::to_owned)
            .collect();
        Ok(self.finish_reply(
            spoken,
            "Team handoff".to_owned(),
            brief_lines,
            vec![from_id, to_id],
            false,
            Some(packet.id),
            true,
            false,
            now_secs,
        ))
    }

    /// Record a validated artifact on a team and persist state.
    pub fn record_artifact(
        &mut self,
        team_id: u64,
        title: &str,
        kind: ArtifactKind,
        content: &str,
        member: Option<&str>,
        tags: Vec<String>,
    ) -> Result<TeamArtifact> {
        self.record_artifact_at(team_id, title, kind, content, member, tags, now())
    }

    /// Deterministic-clock variant of [`Self::record_artifact`].
    #[allow(clippy::too_many_arguments)]
    pub fn record_artifact_at(
        &mut self,
        team_id: u64,
        title: &str,
        kind: ArtifactKind,
        content: &str,
        member: Option<&str>,
        tags: Vec<String>,
        now_secs: u64,
    ) -> Result<TeamArtifact> {
        let team_name = self
            .team(team_id)
            .ok_or_else(|| format!("Unknown team #{team_id}."))?
            .name
            .clone();
        let artifact_id = self.state.handoffs.allocate_artifact_id();
        let artifact = TeamArtifact::new(
            artifact_id,
            title,
            kind,
            content,
            team_id,
            team_name,
            member.map(str::to_owned),
            now_secs,
            tags,
        )?;
        let team = self
            .state
            .teams
            .iter_mut()
            .find(|t| t.id == team_id)
            .ok_or_else(|| format!("Unknown team #{team_id}."))?;
        team.artifacts.push(artifact.clone());
        if team.artifacts.len() > MAX_ARTIFACTS_PER_TEAM {
            let excess = team.artifacts.len() - MAX_ARTIFACTS_PER_TEAM;
            team.artifacts.drain(0..excess);
        }
        team.updated_at = now_secs;
        self.save()?;
        Ok(artifact)
    }

    /// Set a validated key-value entry in a team's shared context.
    pub fn set_context(&mut self, team_id: u64, key: &str, value: &str) -> Result<()> {
        self.set_context_at(team_id, key, value, now())
    }

    /// Deterministic-clock variant of [`Self::set_context`].
    pub fn set_context_at(
        &mut self,
        team_id: u64,
        key: &str,
        value: &str,
        now_secs: u64,
    ) -> Result<()> {
        let k = sanitize_text(key, 120, "Context key")?;
        if k.is_empty() {
            return Err("Context key cannot be empty.".into());
        }
        let v = sanitize_text(value, 2048, "Context value")?;
        let team = self
            .state
            .teams
            .iter_mut()
            .find(|t| t.id == team_id)
            .ok_or_else(|| format!("Unknown team #{team_id}."))?;
        if team.shared_context.len() >= MAX_CONTEXT_ENTRIES && !team.shared_context.contains_key(&k)
        {
            return Err(format!(
                "Shared context limit of {MAX_CONTEXT_ENTRIES} entries reached."
            )
            .into());
        }
        team.shared_context.insert(k, v);
        team.updated_at = now_secs;
        self.save()
    }

    /// Submit a background progress update from a running team worker.
    ///
    /// Drops stale callbacks whose `team_generation` no longer matches the team,
    /// drops updates from paused or terminal teams, suppresses speech if muted, and
    /// deduplicates stale progress updates on the global [`SpeechFloor`].
    pub fn report_progress(
        &mut self,
        team_id: u64,
        team_generation: u64,
        member: Option<&str>,
        message: &str,
        dedupe_key: Option<&str>,
    ) -> Result<EnqueueOutcome> {
        self.report_progress_at(team_id, team_generation, member, message, dedupe_key, now())
    }

    /// Deterministic-clock variant of [`Self::report_progress`].
    pub fn report_progress_at(
        &mut self,
        team_id: u64,
        team_generation: u64,
        member: Option<&str>,
        message: &str,
        dedupe_key: Option<&str>,
        now_secs: u64,
    ) -> Result<EnqueueOutcome> {
        let clean = match sanitize_text(message, MAX_SPEECH_BYTES, "Progress update") {
            Ok(text) if !text.is_empty() => text,
            Ok(_) => {
                return Ok(EnqueueOutcome::Dropped {
                    reason: "Empty progress update ignored.".to_owned(),
                });
            }
            Err(err) => {
                return Ok(EnqueueOutcome::Dropped {
                    reason: err.to_string(),
                });
            }
        };

        let (speaker, muted) = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == team_id)
                .ok_or_else(|| format!("Unknown team #{team_id}."))?;
            if team.generation != team_generation {
                return Ok(EnqueueOutcome::Dropped {
                    reason: "Stale progress from an earlier team generation.".to_owned(),
                });
            }
            if team.status != TeamStatus::Active {
                return Ok(EnqueueOutcome::Dropped {
                    reason: format!(
                        "{} is {} and cannot speak progress.",
                        format_team_label(&team.name),
                        team.status.label()
                    ),
                });
            }
            team.latest_progress = Some(clean.clone());
            team.updated_at = now_secs;
            if let Some(m_name) = member
                && let Some(m) = team
                    .members
                    .iter_mut()
                    .find(|m| m.name.eq_ignore_ascii_case(m_name))
            {
                m.last_output = Some(clean.clone());
                m.updated_at = now_secs;
            }
            (team.speaker_ref(member), team.muted)
        };

        self.save()?;
        if muted {
            return Ok(EnqueueOutcome::Dropped {
                reason: "Team is muted; progress recorded without speaking.".to_owned(),
            });
        }
        Ok(self.floor.submit(
            speaker,
            SpeechPriority::Progress,
            clean,
            dedupe_key.map(str::to_owned),
            now_secs,
        ))
    }

    /// Record a team's completion, attach any produced artifacts, and submit its
    /// summary to the global [`SpeechFloor`] at [`SpeechPriority::Completion`].
    pub fn report_completion(
        &mut self,
        team_id: u64,
        team_generation: u64,
        summary: &str,
        artifacts: Vec<TeamArtifact>,
    ) -> Result<EnqueueOutcome> {
        self.report_completion_at(team_id, team_generation, summary, artifacts, now())
    }

    /// Deterministic-clock variant of [`Self::report_completion`].
    pub fn report_completion_at(
        &mut self,
        team_id: u64,
        team_generation: u64,
        summary: &str,
        artifacts: Vec<TeamArtifact>,
        now_secs: u64,
    ) -> Result<EnqueueOutcome> {
        let clean = sanitize_text(summary, MAX_SUMMARY_BYTES, "Completion summary")?;
        if clean.is_empty() {
            return Err("Completion summary cannot be empty.".into());
        }
        let mut validated_artifacts = Vec::with_capacity(artifacts.len());
        for mut artifact in artifacts {
            artifact.validate()?;
            if artifact.id == 0 {
                artifact.id = self.state.handoffs.allocate_artifact_id();
            }
            validated_artifacts.push(artifact);
        }

        let speaker = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == team_id)
                .ok_or_else(|| format!("Unknown team #{team_id}."))?;
            if team.generation != team_generation {
                return Ok(EnqueueOutcome::Dropped {
                    reason: "Stale completion from an earlier team generation.".to_owned(),
                });
            }
            if team.status == TeamStatus::Cancelled {
                return Ok(EnqueueOutcome::Dropped {
                    reason: "Team was cancelled.".to_owned(),
                });
            }
            team.status = TeamStatus::Completed;
            team.result_summary = Some(clean.clone());
            team.latest_progress = Some(clean.clone());
            team.updated_at = now_secs;
            for member in &mut team.members {
                if !member.status.is_terminal() {
                    member.status = TeamStatus::Completed;
                    member.updated_at = now_secs;
                }
            }
            for artifact in validated_artifacts {
                if !team.artifacts.iter().any(|a| a.id == artifact.id) {
                    team.artifacts.push(artifact);
                }
            }
            if team.artifacts.len() > MAX_ARTIFACTS_PER_TEAM {
                let excess = team.artifacts.len() - MAX_ARTIFACTS_PER_TEAM;
                team.artifacts.drain(0..excess);
            }
            team.speaker_ref(None)
        };

        self.save()?;
        Ok(self
            .floor
            .submit(speaker, SpeechPriority::Completion, clean, None, now_secs))
    }

    /// Submit an urgent alert from a live team (bypasses team mute and queues at
    /// [`SpeechPriority::Urgent`]).
    pub fn report_urgent(
        &mut self,
        team_id: u64,
        team_generation: u64,
        member: Option<&str>,
        alert: &str,
    ) -> Result<EnqueueOutcome> {
        self.report_urgent_at(team_id, team_generation, member, alert, now())
    }

    /// Deterministic-clock variant of [`Self::report_urgent`].
    pub fn report_urgent_at(
        &mut self,
        team_id: u64,
        team_generation: u64,
        member: Option<&str>,
        alert: &str,
        now_secs: u64,
    ) -> Result<EnqueueOutcome> {
        let clean = sanitize_text(alert, MAX_SPEECH_BYTES, "Urgent alert")?;
        if clean.is_empty() {
            return Ok(EnqueueOutcome::Dropped {
                reason: "Empty urgent alert ignored.".to_owned(),
            });
        }
        let team = self
            .team(team_id)
            .ok_or_else(|| format!("Unknown team #{team_id}."))?;
        if team.generation != team_generation {
            return Ok(EnqueueOutcome::Dropped {
                reason: "Stale urgent alert from an earlier team generation.".to_owned(),
            });
        }
        if !team.status.is_live() {
            return Ok(EnqueueOutcome::Dropped {
                reason: format!("Team is {}.", team.status.label()),
            });
        }
        let speaker = team.speaker_ref(member);
        Ok(self
            .floor
            .submit(speaker, SpeechPriority::Urgent, clean, None, now_secs))
    }

    /// Mark a team failed and announce the failure at [`SpeechPriority::Completion`].
    pub fn report_failure(
        &mut self,
        team_id: u64,
        team_generation: u64,
        error: &str,
    ) -> Result<EnqueueOutcome> {
        self.report_failure_at(team_id, team_generation, error, now())
    }

    /// Deterministic-clock variant of [`Self::report_failure`].
    pub fn report_failure_at(
        &mut self,
        team_id: u64,
        team_generation: u64,
        error: &str,
        now_secs: u64,
    ) -> Result<EnqueueOutcome> {
        let clean = sanitize_text(error, MAX_SUMMARY_BYTES, "Failure message")?;
        let speaker = {
            let team = self
                .state
                .teams
                .iter_mut()
                .find(|t| t.id == team_id)
                .ok_or_else(|| format!("Unknown team #{team_id}."))?;
            if team.generation != team_generation {
                return Ok(EnqueueOutcome::Dropped {
                    reason: "Stale failure from an earlier team generation.".to_owned(),
                });
            }
            if team.status == TeamStatus::Cancelled {
                return Ok(EnqueueOutcome::Dropped {
                    reason: "Team was cancelled.".to_owned(),
                });
            }
            team.status = TeamStatus::Failed;
            team.result_summary = Some(clean.clone());
            team.updated_at = now_secs;
            for member in &mut team.members {
                if !member.status.is_terminal() {
                    member.status = TeamStatus::Failed;
                    member.updated_at = now_secs;
                }
            }
            team.speaker_ref(None)
        };
        self.save()?;
        Ok(self.floor.submit(
            speaker,
            SpeechPriority::Completion,
            format!("Failed: {clean}"),
            None,
            now_secs,
        ))
    }

    /// Hook called by the host voice loop when the user begins speaking (barge-in).
    pub fn on_user_speech_start(&mut self) -> Option<PreemptionRecord> {
        self.on_user_speech_start_at(now())
    }

    /// Deterministic-clock variant of [`Self::on_user_speech_start`].
    pub fn on_user_speech_start_at(&mut self, now_secs: u64) -> Option<PreemptionRecord> {
        self.floor.preempt_for_user_speech(now_secs)
    }

    /// Release the user speech hold without auto-popping a waiting team turn.
    pub fn clear_user_speech(&mut self) {
        self.floor.clear_user_speech();
    }

    /// Hook called when the user finishes speaking without claiming the floor.
    pub fn on_user_speech_end(&mut self) -> Option<FloorGrant> {
        self.on_user_speech_end_at(now())
    }

    /// Deterministic-clock variant of [`Self::on_user_speech_end`].
    pub fn on_user_speech_end_at(&mut self, now_secs: u64) -> Option<FloorGrant> {
        self.floor.end_user_speech(now_secs)
    }

    /// Hook called on global user cancel/stop to silence the active speaker immediately.
    pub fn on_user_cancel(&mut self, clear_queue: bool) -> Option<PreemptionRecord> {
        self.on_user_cancel_at(clear_queue, now())
    }

    /// Deterministic-clock variant of [`Self::on_user_cancel`].
    pub fn on_user_cancel_at(
        &mut self,
        clear_queue: bool,
        now_secs: u64,
    ) -> Option<PreemptionRecord> {
        self.floor.preempt_for_cancel(clear_queue, now_secs)
    }

    /// Mark the active floor grant complete and advance to the next waiting speaker.
    pub fn finish_speaking(&mut self, request_id: u64) -> Option<FloorGrant> {
        self.finish_speaking_at(request_id, now())
    }

    /// Deterministic-clock variant of [`Self::finish_speaking`].
    pub fn finish_speaking_at(&mut self, request_id: u64, now_secs: u64) -> Option<FloorGrant> {
        self.floor.finish_current(request_id, now_secs)
    }

    /// Non-blocking poll designed for `Harness::poll()` to advance the speech floor
    /// when idle and drop expired progress items.
    pub fn poll_floor(&mut self) -> Option<FloorGrant> {
        self.poll_floor_at(now())
    }

    /// Deterministic-clock variant of [`Self::poll_floor`].
    pub fn poll_floor_at(&mut self, now_secs: u64) -> Option<FloorGrant> {
        self.floor.advance(now_secs)
    }

    /// Poll one undelivered speech grant for immediate TTS delivery without
    /// leaving `active` wedged or dropping subsequent queued updates.
    pub fn poll_floor_for_delivery(&mut self, now_secs: u64) -> Option<FloorGrant> {
        self.floor.take_next_for_delivery(now_secs)
    }

    fn status_all_at(&mut self, now_secs: u64) -> TeamReply {
        let live: Vec<&AgentTeam> = self.live_teams();
        if live.is_empty() {
            let completed = self
                .state
                .teams
                .iter()
                .filter(|t| t.status == TeamStatus::Completed)
                .count();
            let spoken = if completed == 0 {
                "You don't have any active teams right now.".to_owned()
            } else if completed == 1 {
                "No teams are currently running. 1 team has completed.".to_owned()
            } else {
                format!("No teams are currently running. {completed} teams have completed.")
            };
            return self.finish_reply(
                spoken,
                "Agent teams".to_owned(),
                vec![format!("Active: 0, Completed: {completed}")],
                Vec::new(),
                false,
                None,
                false,
                true,
                now_secs,
            );
        }

        let ids: Vec<u64> = live.iter().map(|t| t.id).collect();
        let summaries: Vec<String> = live.iter().map(|t| t.brief_status()).collect();
        let spoken = format!(
            "You have {} {}: {}",
            live.len(),
            if live.len() == 1 {
                "active team"
            } else {
                "active teams"
            },
            summaries.join(" ")
        );
        self.finish_reply(
            spoken,
            "Agent teams".to_owned(),
            summaries,
            ids,
            false,
            None,
            false,
            true,
            now_secs,
        )
    }

    fn status_team_at(&mut self, query: &str, now_secs: u64) -> Result<TeamReply> {
        let id = self.resolve_team_id(query)?;
        let (label, brief, mut lines) = {
            let team = self.team(id).ok_or("Team not found.")?;
            let label = format_team_label(&team.name);
            let brief = team.brief_status();
            let mut lines = vec![brief.clone()];
            if !team.goal.is_empty() {
                lines.push(format!("Goal: {}", team.goal));
            }
            lines.push(format!(
                "Members: {} ({} active)",
                team.members.len(),
                team.active_member_count()
            ));
            if !team.artifacts.is_empty() {
                lines.push(format!("Artifacts: {}", team.artifacts.len()));
            }
            (label, brief, lines)
        };
        let pending = self.state.handoffs.pending_for(id).len();
        if pending > 0 {
            lines.push(format!("Pending handoffs: {pending}"));
        }
        Ok(self.finish_reply(
            brief,
            label,
            lines,
            vec![id],
            false,
            None,
            false,
            true,
            now_secs,
        ))
    }

    fn read_artifacts_at(&mut self, query: &str, now_secs: u64) -> Result<TeamReply> {
        let id = self.resolve_team_id(query)?;
        let (label, spoken, lines) = {
            let team = self.team(id).ok_or("Team not found.")?;
            let label = format_team_label(&team.name);
            if team.artifacts.is_empty() {
                let fallback = match &team.result_summary {
                    Some(summary) => format!("{label} summary: {summary}"),
                    None => match &team.latest_progress {
                        Some(progress) => {
                            format!("{label} has no artifacts yet. Latest update: {progress}")
                        }
                        None => format!("{label} hasn't produced any results or artifacts yet."),
                    },
                };
                (label, fallback.clone(), vec![fallback])
            } else {
                let mut lines = Vec::new();
                let mut spoken_parts = Vec::new();
                for artifact in team.artifacts.iter().rev().take(3) {
                    let line = format!(
                        "{} ({}): {}",
                        artifact.title,
                        artifact.kind.label(),
                        clip(&artifact.content, 160)
                    );
                    lines.push(line.clone());
                    spoken_parts.push(line);
                }
                let spoken = format!(
                    "{label} has {} {}: {}",
                    team.artifacts.len(),
                    if team.artifacts.len() == 1 {
                        "artifact"
                    } else {
                        "artifacts"
                    },
                    spoken_parts.join(" ")
                );
                (label, spoken, lines)
            }
        };
        Ok(self.finish_reply(
            spoken,
            label,
            lines,
            vec![id],
            false,
            None,
            false,
            true,
            now_secs,
        ))
    }

    fn show_handoffs_at(&mut self, team_query: Option<&str>, now_secs: u64) -> Result<TeamReply> {
        let (title, packets, ids) = match team_query {
            Some(q) => {
                let id = self.resolve_team_id(q)?;
                let label = format_team_label(&self.team(id).ok_or("Team not found.")?.name);
                let packets: Vec<HandoffPacket> = self
                    .state
                    .handoffs
                    .all()
                    .iter()
                    .filter(|p| p.from_team_id == id || p.to_team_id == id)
                    .cloned()
                    .collect();
                (format!("{label} handoffs"), packets, vec![id])
            }
            None => (
                "Team handoffs".to_owned(),
                self.state.handoffs.all().to_vec(),
                Vec::new(),
            ),
        };
        if packets.is_empty() {
            return Ok(self.finish_reply(
                "There are no recorded handoffs yet.".to_owned(),
                title,
                vec!["No handoffs.".to_owned()],
                ids,
                false,
                None,
                false,
                true,
                now_secs,
            ));
        }
        let lines: Vec<String> = packets
            .iter()
            .rev()
            .take(5)
            .map(spoken_summary)
            .collect();
        let spoken = format!(
            "{} recorded {}. Latest: {}",
            packets.len(),
            if packets.len() == 1 {
                "handoff"
            } else {
                "handoffs"
            },
            lines[0]
        );
        Ok(self.finish_reply(
            spoken,
            title,
            lines,
            ids,
            false,
            packets.last().map(|p| p.id),
            false,
            true,
            now_secs,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_reply(
        &mut self,
        spoken: String,
        card_title: String,
        card_lines: Vec<String>,
        affected_team_ids: Vec<u64>,
        preempted: bool,
        handoff_id: Option<u64>,
        changed_state: bool,
        claim_floor_as_user_requested: bool,
        now_secs: u64,
    ) -> TeamReply {
        let floor_grant = if claim_floor_as_user_requested {
            // Coordinator status replies are spoken directly by the caller; record
            // them in floor history without leaving them wedged in `floor.active`
            // and clear any stale user-speech hold without dropping queued items.
            self.floor.clear_user_speech();
            self.floor.record_direct_reply(
                SpeakerRef::coordinator(),
                SpeechPriority::UserRequested,
                spoken.clone(),
                now_secs,
            )
        } else {
            self.floor.current_speaker().cloned()
        };

        TeamReply {
            spoken,
            card_title,
            card_lines,
            affected_team_ids,
            floor_grant,
            preempted,
            handoff_id,
            changed_state,
        }
    }

    fn resolve_team_id(&self, query: &str) -> Result<u64> {
        let cleaned = clean_team_ref(query);
        if cleaned.is_empty() {
            return Err("Which team do you mean?".into());
        }
        if let Some(num_str) = cleaned
            .strip_prefix("team ")
            .or(Some(cleaned.as_str()))
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            && let Ok(id) = num_str.parse::<u64>()
            && let Some(team) = self.team(id)
        {
            return Ok(team.id);
        }

        let target_slug = canonical_slug(&cleaned);
        // 1. Exact slug match among live teams.
        if let Some(team) = self
            .state
            .teams
            .iter()
            .rev()
            .find(|t| t.status.is_live() && t.slug == target_slug)
        {
            return Ok(team.id);
        }
        // 2. Prefix match among live teams (only if unambiguous).
        let live_prefix: Vec<&AgentTeam> = self
            .state
            .teams
            .iter()
            .filter(|t| t.status.is_live() && t.slug.starts_with(&target_slug))
            .collect();
        if live_prefix.len() == 1 {
            return Ok(live_prefix[0].id);
        }
        if live_prefix.len() > 1 {
            let names: Vec<String> = live_prefix
                .iter()
                .map(|t| format_team_label(&t.name))
                .collect();
            return Err(format!(
                "Several teams match \"{cleaned}\": {}. Say the full team name.",
                join_spoken_list(&names)
            )
            .into());
        }
        // 3. Fallback to most recent terminal team with exact slug (e.g. completed research team).
        if let Some(team) = self
            .state
            .teams
            .iter()
            .rev()
            .find(|t| t.slug == target_slug)
        {
            return Ok(team.id);
        }
        Err(format!("I couldn't find a {cleaned} team.").into())
    }
}

/// Parse natural spoken English into a structured [`TeamCommand`].
///
/// Returns `None` for non-team utterances, general questions, and negated phrases
/// so ordinary conversation and single-agent commands remain untouched.
pub fn parse_voice_command(utterance: &str) -> Option<TeamCommand> {
    let raw = utterance.trim();
    if raw.is_empty() || raw.len() > 600 {
        return None;
    }
    if reject_sensitive(raw, "utterance").is_err() {
        return None;
    }

    let cleaned = strip_address_and_politeness(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }

    let lower = normalize_for_parse(trimmed);
    if lower.is_empty() || is_negated_or_meta(&lower) {
        return None;
    }

    // 1. Global all-teams lifecycle commands.
    if let Some(cmd) = parse_global_team_command(&lower) {
        return Some(cmd);
    }

    // 2. Cross-team handoff (checked before generic "have/tell the X team").
    if let Some(cmd) = parse_handoff_command(trimmed, &lower) {
        return Some(cmd);
    }

    // 3. Speech floor status / advance.
    if let Some(cmd) = parse_floor_command(&lower) {
        return Some(cmd);
    }

    // 4. Handoff inspection.
    if let Some(cmd) = parse_show_handoffs(&lower) {
        return Some(cmd);
    }

    // 5. All-teams status query.
    if is_status_all(&lower) {
        return Some(TeamCommand::StatusAll);
    }

    // 6. Create one or multiple teams.
    if let Some(cmd) = parse_create_teams(trimmed, &lower) {
        return Some(cmd);
    }

    // 7. Add member to a team.
    if let Some(cmd) = parse_add_member(trimmed, &lower) {
        return Some(cmd);
    }

    // 8. Per-team pause / resume / stop / mute / unmute.
    if let Some(cmd) = parse_single_team_lifecycle(&lower) {
        return Some(cmd);
    }

    // 9. Read artifacts / results of a specific team.
    if let Some(cmd) = parse_read_artifacts(&lower) {
        return Some(cmd);
    }

    // 10. Status of a specific team.
    if let Some(cmd) = parse_status_team(&lower) {
        return Some(cmd);
    }

    // 11. Direct / assign an existing team.
    if let Some(cmd) = parse_direct_team(trimmed, &lower) {
        return Some(cmd);
    }

    None
}

fn default_members_for(slug: &str, display_name: &str) -> Vec<(String, String)> {
    match slug {
        "research" | "discovery" | "analysis" => vec![
            ("Lead Researcher".to_owned(), "lead".to_owned()),
            ("Fact Checker".to_owned(), "analyst".to_owned()),
        ],
        "coding" | "code" | "engineering" | "dev" | "development" | "build" | "backend"
        | "frontend" => vec![
            ("Tech Lead".to_owned(), "lead".to_owned()),
            ("Implementer".to_owned(), "engineer".to_owned()),
            ("Code Reviewer".to_owned(), "reviewer".to_owned()),
        ],
        "qa" | "test" | "testing" | "verification" | "quality" => vec![
            ("QA Lead".to_owned(), "lead".to_owned()),
            ("Test Runner".to_owned(), "verifier".to_owned()),
        ],
        "design" | "product" | "ux" | "ui" | "ui ux" => vec![
            ("Design Lead".to_owned(), "lead".to_owned()),
            ("UX Reviewer".to_owned(), "critic".to_owned()),
        ],
        "security" | "ops" | "devops" | "release" => vec![
            ("Ops Lead".to_owned(), "lead".to_owned()),
            ("Auditor".to_owned(), "auditor".to_owned()),
        ],
        "docs" | "documentation" | "writing" | "content" => vec![
            ("Lead Writer".to_owned(), "lead".to_owned()),
            ("Editor".to_owned(), "editor".to_owned()),
        ],
        _ => {
            let label = format_team_name(display_name);
            vec![
                (format!("{label} Lead"), "lead".to_owned()),
                (format!("{label} Specialist"), "specialist".to_owned()),
            ]
        }
    }
}

fn canonical_slug(name: &str) -> String {
    name.to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn clean_team_ref(raw: &str) -> String {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ';' | ':' | '"' | '\''));
    for prefix in [
        "the ", "my ", "our ", "a ", "an ", "agent ", "active ", "running ", "paused ",
    ] {
        if let Some(rest) = strip_prefix_ci(s, prefix) {
            s = rest.trim();
        }
    }
    // Strip possessive suffixes like "research team's" or "coding team’s".
    for suffix in ["'s", "’s", "'", "’"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest.trim();
        }
    }
    for suffix in [" agent team", " team"] {
        if let Some(rest) = strip_suffix_ci(s, suffix) {
            s = rest.trim();
        }
    }
    for prefix in ["the ", "my ", "a ", "an "] {
        if let Some(rest) = strip_prefix_ci(s, prefix) {
            s = rest.trim();
        }
    }
    s.to_owned()
}

fn strip_address_and_politeness(raw: &str) -> String {
    let mut s = raw
        .trim()
        .trim_end_matches(['.', '!', '?'])
        .trim()
        .to_owned();
    for _ in 0..8 {
        let before = s.clone();
        for prefix in [
            "hey burnos",
            "hey burn os",
            "hey burn-os",
            "burnos",
            "burn os",
            "burn-os",
            "hey",
            "um",
            "uh",
            "okay",
            "ok",
            "please",
            "can you",
            "could you",
            "would you",
            "will you",
            "go ahead and",
            "i want you to",
            "i need you to",
            "just",
            "let's",
            "lets",
        ] {
            if let Some(rest) = strip_word_prefix_ci(&s, prefix) {
                s = rest
                    .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '-'))
                    .to_owned();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    for _ in 0..4 {
        let before = s.clone();
        for suffix in [
            " please",
            " for me",
            " thanks",
            " thank you",
            " right now",
            " now",
        ] {
            if let Some(rest) = strip_suffix_ci(&s, suffix) {
                s = rest.trim_end_matches([',', ' ']).to_owned();
                break;
            }
        }
        if s == before {
            break;
        }
    }
    s
}

fn format_team_goal_phrase(goal: &str) -> String {
    let lower = goal.to_ascii_lowercase();
    if lower.starts_with("to ")
        || lower.starts_with("for ")
        || lower.starts_with("working on ")
        || lower.starts_with("focused on ")
        || lower.starts_with("on ")
    {
        goal.to_owned()
    } else if lower.starts_with("the ")
        || lower.starts_with("a ")
        || lower.starts_with("an ")
        || lower.starts_with("my ")
        || lower.starts_with("our ")
        || lower.starts_with("this ")
        || lower.starts_with("that ")
    {
        format!("for {goal}")
    } else {
        format!("to {goal}")
    }
}

fn normalize_for_parse(text: &str) -> String {
    text.replace(['’', '‘'], "'")
        .replace(['—', '–'], " ")
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_negated_or_meta(lower: &str) -> bool {
    let negated_prefixes = [
        "don't ",
        "dont ",
        "do not ",
        "never ",
        "not ",
        "no don't ",
        "no dont ",
        "no do not ",
        "stop trying to ",
    ];
    if negated_prefixes.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    let meta_prefixes = [
        "what is a ",
        "what is an ",
        "what's a ",
        "whats a ",
        "what are agent teams",
        "what are voice teams",
        "how do ",
        "how does ",
        "why do ",
        "why would ",
        "explain ",
        "define ",
        "describe ",
    ];
    if meta_prefixes.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    if lower.starts_with("tell me about ")
        && !lower.contains("my teams")
        && !lower.contains("the teams")
    {
        return true;
    }
    false
}

fn parse_global_team_command(lower: &str) -> Option<TeamCommand> {
    let clean = lower.trim_end_matches(['.', '!', '?']);
    if matches!(
        clean,
        "stop team speech"
            | "stop teams talking"
            | "stop teams from talking"
            | "stop the teams from talking"
            | "stop the teams talking"
            | "stop all teams from talking"
            | "silence teams"
            | "silence the teams"
            | "silence all teams"
            | "quiet the teams"
            | "mute all teams"
    ) {
        return Some(TeamCommand::StopSpeaking);
    }

    let targets_all = |tail: &str| {
        matches!(
            tail,
            "all teams"
                | "all my teams"
                | "all the teams"
                | "all of my teams"
                | "all of the teams"
                | "all agent teams"
                | "all active teams"
                | "all running teams"
                | "all paused teams"
                | "every team"
                | "every agent team"
        )
    };

    for verb in [
        "stop ",
        "cancel ",
        "shut down ",
        "shutdown ",
        "kill ",
        "halt ",
        "end ",
        "terminate ",
        "disband ",
    ] {
        if let Some(rest) = clean.strip_prefix(verb)
            && targets_all(rest.trim())
        {
            return Some(TeamCommand::StopAll);
        }
    }
    for verb in ["pause ", "hold ", "suspend ", "freeze "] {
        if let Some(rest) = clean.strip_prefix(verb)
            && targets_all(rest.trim())
        {
            return Some(TeamCommand::PauseAll);
        }
    }
    for verb in ["resume ", "unpause ", "continue ", "restart "] {
        if let Some(rest) = clean.strip_prefix(verb)
            && targets_all(rest.trim())
        {
            return Some(TeamCommand::ResumeAll);
        }
    }
    for verb in ["clear ", "clean up ", "cleanup ", "remove ", "prune ", "dismiss "] {
        if let Some(rest) = clean.strip_prefix(verb)
            && matches!(
                rest.trim(),
                "finished teams"
                    | "completed teams"
                    | "stopped teams"
                    | "cancelled teams"
                    | "canceled teams"
                    | "done teams"
                    | "old teams"
                    | "all finished teams"
                    | "all completed teams"
                    | "the finished teams"
                    | "my finished teams"
            )
        {
            return Some(TeamCommand::ClearFinished);
        }
    }
    None
}

fn parse_handoff_command(raw: &str, lower: &str) -> Option<TeamCommand> {
    let has_handoff_verb = [
        "hand off",
        "handoff",
        "hand over",
        "handover",
        "transfer",
        "pass ",
        "send ",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    if !has_handoff_verb {
        return None;
    }

    // Pattern 1: "[have|tell|ask] <from> [to] hand off/hand over [work/findings] to <to> [instructions]"
    for marker in [" to hand off ", " hand off ", " to handoff ", " handoff ", " to hand over ", " hand over ", " to handover ", " handover "] {
        if let Some(idx) = lower.find(marker) {
            let left = lower[..idx].trim();
            let right_raw = slice_tail_after_case_insensitive(raw, &lower[idx + marker.len()..]);
            let right_lower = lower[idx + marker.len()..].trim();

            if left.is_empty() {
                // Pattern 2: "hand off [work] from <from> to <to> [instructions]"
                if let Some((from, to, instructions)) =
                    parse_from_to_clause(&right_raw, right_lower)
                {
                    return Some(TeamCommand::Handoff {
                        from,
                        to,
                        instructions,
                    });
                }
                continue;
            }

            let left_stripped = ["have ", "tell ", "ask ", "get ", "make "]
                .iter()
                .find_map(|p| left.strip_prefix(p))
                .unwrap_or(left)
                .trim();

            // Right side may begin with "to <to>" or "its findings to <to>".
            let to_tail_lower = if let Some(rest) = right_lower.strip_prefix("to ") {
                rest
            } else if let Some(pos) = right_lower.find(" to ") {
                &right_lower[pos + 4..]
            } else {
                continue;
            };
            let to_tail_raw = slice_tail_after_case_insensitive(raw, to_tail_lower);
            let (to_raw, instructions) = split_target_and_instructions(&to_tail_raw, to_tail_lower);

            let from = clean_team_ref(left_stripped);
            let to = clean_team_ref(&to_raw);
            if !from.is_empty() && !to.is_empty() && from != to {
                return Some(TeamCommand::Handoff {
                    from,
                    to,
                    instructions,
                });
            }
        }
    }

    // Pattern 2b: "transfer/pass/send [work|findings|context] from <from> to <to> [instructions]"
    for lead in [
        "hand off ",
        "handoff ",
        "hand over ",
        "handover ",
        "transfer ",
        "pass ",
        "send ",
    ] {
        if let Some(rest_lower) = lower.strip_prefix(lead) {
            let explicit_handoff = matches!(
                lead,
                "hand off " | "handoff " | "hand over " | "handover "
            );
            if !explicit_handoff && !contains_word(rest_lower, "team") {
                continue;
            }
            let rest_raw = slice_tail_after_case_insensitive(raw, rest_lower);
            if let Some((from, to, instructions)) = parse_from_to_clause(&rest_raw, rest_lower) {
                return Some(TeamCommand::Handoff {
                    from,
                    to,
                    instructions,
                });
            }
            // Pattern 3: "pass/send/transfer the research team's findings to the coding team [to ...]"
            if contains_word(rest_lower, "team")
                && let Some(pos) = find_transfer_to_boundary(rest_lower)
            {
                let left = rest_lower[..pos].trim();
                let to_lower = rest_lower[pos + 4..].trim();
                let to_raw = slice_tail_after_case_insensitive(raw, to_lower);
                let left_clean = strip_artifact_noun_suffix(left);
                let had_artifact_noun = left_clean.len() < left.len();
                let target_mentions_team = contains_word(to_lower, "team");
                if !had_artifact_noun && !target_mentions_team {
                    continue;
                }
                let (to_name_raw, instructions) = split_target_and_instructions(&to_raw, to_lower);
                let from = clean_team_ref(&left_clean);
                let to = clean_team_ref(&to_name_raw);
                if contains_word(left, "team") && !from.is_empty() && !to.is_empty() && from != to
                {
                    return Some(TeamCommand::Handoff {
                        from,
                        to,
                        instructions,
                    });
                }
            }
        }
    }

    None
}

fn parse_from_to_clause(rest_raw: &str, rest_lower: &str) -> Option<(String, String, Option<String>)> {
    let from_pos = if rest_lower.starts_with("from ") {
        Some(0)
    } else {
        rest_lower.find(" from ").map(|i| i + 1)
    }?;
    let after_from_lower = &rest_lower[from_pos + 5..];
    let to_pos = find_transfer_to_boundary(after_from_lower)?;
    let from_part = after_from_lower[..to_pos].trim();
    let to_tail_lower = after_from_lower[to_pos + 4..].trim();
    let to_tail_raw = slice_tail_after_case_insensitive(rest_raw, to_tail_lower);
    let (to_part, instructions) = split_target_and_instructions(&to_tail_raw, to_tail_lower);
    let from = clean_team_ref(from_part);
    let to = clean_team_ref(&to_part);
    if from.is_empty() || to.is_empty() || from == to {
        return None;
    }
    Some((from, to, instructions))
}

fn find_transfer_to_boundary(text: &str) -> Option<usize> {
    // Prefer " to " immediately after "team" or the first " to " if neither says "team".
    text.match_indices(" to ")
        .map(|(idx, _)| idx)
        .find(|&idx| {
            let left = text[..idx].trim();
            !left.is_empty()
        })
}

fn strip_artifact_noun_suffix(text: &str) -> String {
    let mut s = text.trim();
    for noun in [
        " findings",
        " results",
        " result",
        " work",
        " output",
        " outputs",
        " artifacts",
        " artifact",
        " context",
        " summary",
        " report",
        " notes",
    ] {
        if let Some(rest) = s.strip_suffix(noun) {
            s = rest.trim();
        }
    }
    s.to_owned()
}

fn split_target_and_instructions(raw: &str, lower: &str) -> (String, Option<String>) {
    // Match optional trailing instructions after the receiving team name, such as
    // "the coding team to implement the fix" or "coding with focus on latency".
    for sep in [
        " to ",
        " with focus on ",
        " with ",
        " so they can ",
        " and have them ",
        " for ",
    ] {
        if let Some(idx) = lower.find(sep) {
            let left = lower[..idx].trim();
            let right_lower = lower[idx + sep.len()..].trim();
            if !left.is_empty() && !right_lower.is_empty() {
                let instr_prefix = if sep == " with focus on " {
                    "focus on "
                } else {
                    ""
                };
                let right_raw = slice_tail_after_case_insensitive(raw, right_lower);
                return (
                    left.to_owned(),
                    Some(format!("{instr_prefix}{}", right_raw.trim())),
                );
            }
        }
    }
    (lower.to_owned(), None)
}

fn parse_floor_command(lower: &str) -> Option<TeamCommand> {
    let clean = lower.trim_end_matches(['.', '!', '?']);
    if matches!(
        clean,
        "who is speaking"
            | "who's speaking"
            | "whos speaking"
            | "who has the floor"
            | "who has the speech floor"
            | "who wants to speak"
            | "speech floor status"
            | "team speech queue"
            | "show speech queue"
            | "show the speech queue"
            | "what is in the speech queue"
            | "what's in the speech queue"
            | "whats in the speech queue"
            | "what is in the team speech queue"
            | "what's in the team speech queue"
    ) {
        return Some(TeamCommand::FloorStatus);
    }
    if matches!(
        clean,
        "next speaker"
            | "next team speaker"
            | "next team update"
            | "let the next team speak"
            | "hear the next team"
            | "advance speech floor"
    ) {
        return Some(TeamCommand::NextSpeaker);
    }
    None
}

fn parse_show_handoffs(lower: &str) -> Option<TeamCommand> {
    let clean = lower.trim_end_matches(['.', '!', '?']);
    if matches!(
        clean,
        "show handoffs"
            | "show all handoffs"
            | "show team handoffs"
            | "list handoffs"
            | "list team handoffs"
            | "recent handoffs"
            | "what handoffs happened"
    ) {
        return Some(TeamCommand::ShowHandoffs { team: None });
    }
    for prefix in [
        "show handoffs for ",
        "list handoffs for ",
        "handoffs for ",
        "show handoffs from ",
    ] {
        if let Some(rest) = clean.strip_prefix(prefix) {
            let team = clean_team_ref(rest);
            if !team.is_empty() {
                return Some(TeamCommand::ShowHandoffs { team: Some(team) });
            }
        }
    }
    if let Some(rest) = clean
        .strip_prefix("what handoffs does ")
        .and_then(|s| s.strip_suffix(" have"))
    {
        let team = clean_team_ref(rest);
        if !team.is_empty() {
            return Some(TeamCommand::ShowHandoffs { team: Some(team) });
        }
    }
    None
}

fn is_status_all(lower: &str) -> bool {
    let clean = lower.trim_end_matches(['.', '!', '?']);
    matches!(
        clean,
        "what are my teams doing"
            | "what are the teams doing"
            | "what are my agent teams doing"
            | "what are all my teams doing"
            | "what are all the teams doing"
            | "how are my teams doing"
            | "how are the teams doing"
            | "how are all my teams doing"
            | "show my teams"
            | "show all teams"
            | "show all my teams"
            | "show teams"
            | "show agent teams"
            | "list my teams"
            | "list all teams"
            | "list teams"
            | "list agent teams"
            | "team status"
            | "teams status"
            | "status of my teams"
            | "status of all teams"
            | "check on my teams"
            | "check my teams"
            | "give me a team update"
            | "give me a teams update"
            | "update on my teams"
            | "update on all teams"
            | "status of all my teams"
    )
}

fn parse_create_teams(raw: &str, lower: &str) -> Option<TeamCommand> {
    let lead = [
        "create ",
        "spin up ",
        "start ",
        "launch ",
        "build ",
        "make ",
        "form ",
        "set up ",
        "setup ",
        "spawn ",
        "new ",
    ]
    .iter()
    .find_map(|prefix| lower.strip_prefix(prefix))?;

    if !contains_word(lead, "team") && !contains_word(lead, "teams") {
        return None;
    }

    // Strip optional count lead-in like "two teams: a coding team and a QA team".
    let mut body_lower = lead.trim();
    for count_prefix in [
        "two teams",
        "three teams",
        "four teams",
        "2 teams",
        "3 teams",
        "4 teams",
        "multiple teams",
        "a few teams",
        "agent teams",
        "teams",
    ] {
        if let Some(rest) = body_lower.strip_prefix(count_prefix) {
            let trimmed = rest.trim_start_matches([' ', ':', ',', '-', '—']);
            if !trimmed.is_empty() {
                body_lower = trimmed;
                break;
            }
        }
    }
    let body_raw = slice_tail_after_case_insensitive(raw, body_lower);

    let clauses = split_multi_team_clauses(&body_raw, body_lower);
    let mut specs = Vec::new();
    for (clause_raw, clause_lower) in clauses {
        let spec = parse_single_team_spec(&clause_raw, &clause_lower)?;
        specs.push(spec);
    }

    match specs.len() {
        0 => None,
        1 => {
            let spec = specs.remove(0);
            Some(TeamCommand::CreateTeam {
                name: spec.name,
                goal: spec.goal.unwrap_or_default(),
                members: spec.members,
            })
        }
        _ => Some(TeamCommand::CreateMultipleTeams { teams: specs }),
    }
}

fn split_multi_team_clauses(raw: &str, lower: &str) -> Vec<(String, String)> {
    // Split on ", and ", ", ", " and ", " & " ONLY when the right-hand side begins
    // a new team declaration (for example "a QA team" or "coding team").
    // That preserves "and" inside a team's goal, like "compare Rust and Go".
    let bytes = lower.as_bytes();
    let mut cut_points: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &lower[i..];
        let sep_len = if rest.starts_with(", and ") {
            Some(6)
        } else if rest.starts_with(", ") {
            Some(2)
        } else if rest.starts_with(" and ") {
            Some(5)
        } else if rest.starts_with(" & ") {
            Some(3)
        } else {
            None
        };
        if let Some(len) = sep_len {
            let rhs = lower[i + len..].trim_start();
            if looks_like_team_clause_start(rhs) {
                cut_points.push((i, i + len));
                i += len;
                continue;
            }
        }
        i += lower[i..].chars().next().map_or(1, char::len_utf8);
    }

    if cut_points.is_empty() {
        return vec![(raw.trim().to_owned(), lower.trim().to_owned())];
    }

    let mut segments = Vec::with_capacity(cut_points.len() + 1);
    let mut start = 0;
    for (cut_start, cut_end) in cut_points {
        let seg_lower = lower[start..cut_start].trim();
        if !seg_lower.is_empty() {
            let seg_raw = slice_segment_case_insensitive(raw, seg_lower);
            segments.push((seg_raw, seg_lower.to_owned()));
        }
        start = cut_end;
    }
    let last_lower = lower[start..].trim();
    if !last_lower.is_empty() {
        let last_raw = slice_segment_case_insensitive(raw, last_lower);
        segments.push((last_raw, last_lower.to_owned()));
    }
    segments
}

fn looks_like_team_clause_start(rhs: &str) -> bool {
    let mut words = rhs.split_whitespace().take(6).peekable();
    if matches!(words.peek().copied(), Some("a" | "an" | "the" | "another" | "one" | "new")) {
        words.next();
    }
    // Check either "team called/named <x>" or "<1..=3 name words> team".
    let rest: Vec<&str> = words.collect();
    if rest.is_empty() {
        return false;
    }
    if rest[0] == "team" && matches!(rest.get(1).copied(), Some("called" | "named")) {
        return true;
    }
    for (idx, &word) in rest.iter().enumerate() {
        let clean = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if matches!(clean, "to" | "for" | "that" | "which" | "and" | "with") {
            return false;
        }
        if clean == "team" && (1..=3).contains(&idx) {
            return true;
        }
    }
    false
}

fn parse_single_team_spec(raw: &str, lower: &str) -> Option<TeamSpec> {
    let mut body_lower = lower.trim();
    for article in ["a ", "an ", "the ", "new ", "another ", "one "] {
        if let Some(rest) = body_lower.strip_prefix(article) {
            body_lower = rest.trim();
            break;
        }
    }

    // Pattern A: "team called <name> [to|for|focused on|about <goal>]"
    if let Some(after_called) = body_lower
        .strip_prefix("team called ")
        .or_else(|| body_lower.strip_prefix("team named "))
        .or_else(|| body_lower.strip_prefix("agent team called "))
        .or_else(|| body_lower.strip_prefix("agent team named "))
    {
        let (name_part, goal) = split_goal_clause(raw, after_called);
        let name = clean_team_ref(&name_part);
        if name.is_empty() {
            return None;
        }
        return Some(TeamSpec::new(name, goal));
    }

    // Pattern B: "<name> [agent] team [called <alias>] [to|for|focused on|about <goal>]"
    let team_pos = find_whole_word(body_lower, "team")?;
    let before_team = body_lower[..team_pos].trim();
    let after_team = body_lower[team_pos + 4..].trim();

    let before_words: Vec<&str> = before_team.split_whitespace().collect();
    if before_words.is_empty()
        || before_words.len() > 4
        || before_words.iter().any(|w| {
            matches!(
                *w,
                "for"
                    | "to"
                    | "of"
                    | "with"
                    | "in"
                    | "on"
                    | "about"
                    | "from"
                    | "the"
                    | "my"
                    | "our"
                    | "a"
                    | "an"
            )
        })
    {
        return None;
    }

    let mut name = before_team
        .strip_suffix(" agent")
        .unwrap_or(before_team)
        .trim()
        .to_owned();

    let mut goal_source = after_team;
    if let Some(alias_tail) = after_team
        .strip_prefix("called ")
        .or_else(|| after_team.strip_prefix("named "))
    {
        let (alias, goal) = split_goal_clause(raw, alias_tail);
        let alias = clean_team_ref(&alias);
        if !alias.is_empty() {
            name = alias;
        }
        return (!name.is_empty()).then(|| TeamSpec::new(name, goal));
    }

    let name = clean_team_ref(&name);
    if name.is_empty() || matches!(name.as_str(), "agent" | "voice" | "my" | "all") {
        return None;
    }

    if goal_source.is_empty() {
        return Some(TeamSpec::new(name, None));
    }
    goal_source = goal_source.trim_start_matches([':', ',', '-']).trim();
    if goal_source.is_empty() {
        return Some(TeamSpec::new(name, None));
    }
    let goal = extract_goal_after_team(raw, goal_source)?;
    Some(TeamSpec::new(name, Some(goal)))
}

fn split_goal_clause(raw: &str, lower: &str) -> (String, Option<String>) {
    for sep in [
        " to ",
        " for ",
        " focused on ",
        " working on ",
        " about ",
        " tasked with ",
    ] {
        if let Some(idx) = lower.find(sep) {
            let name = lower[..idx].trim().to_owned();
            let goal_lower = lower[idx + sep.len()..].trim();
            let goal = (!goal_lower.is_empty())
                .then(|| slice_tail_after_case_insensitive(raw, goal_lower));
            return (name, goal);
        }
    }
    (lower.trim().to_owned(), None)
}

fn extract_goal_after_team(raw: &str, after_team_lower: &str) -> Option<String> {
    let trimmed = after_team_lower.trim();
    if trimmed.is_empty() {
        return None;
    }
    for prefix in [
        "to ",
        "for ",
        "focused on ",
        "working on ",
        "about ",
        "tasked with ",
        "that will ",
        "that ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && !rest.trim().is_empty()
        {
            return Some(slice_tail_after_case_insensitive(raw, rest.trim()));
        }
    }
    None
}

fn parse_add_member(raw: &str, lower: &str) -> Option<TeamCommand> {
    let rest = lower.strip_prefix("add ")?;
    let to_idx = rest.rfind(" to ")?;
    let member_spec = rest[..to_idx].trim();
    let team_part = rest[to_idx + 4..].trim();
    if !team_part.ends_with("team") {
        return None;
    }
    let team = clean_team_ref(team_part);
    if team.is_empty() || member_spec.is_empty() {
        return None;
    }

    if let Some(as_idx) = member_spec.find(" as ") {
        let name_lower = member_spec[..as_idx].trim();
        let role_lower = member_spec[as_idx + 4..].trim();
        let clean_name = strip_leading_article(name_lower);
        let clean_role = strip_leading_article(role_lower);
        if clean_name.is_empty() || clean_role.is_empty() {
            return None;
        }
        let raw_name = slice_segment_case_insensitive(raw, clean_name);
        return Some(TeamCommand::AddMember {
            team,
            member_name: format_team_name(&raw_name),
            role: clean_role.to_owned(),
        });
    }

    let role_clean = strip_leading_article(member_spec);
    if role_clean.is_empty() {
        return None;
    }
    Some(TeamCommand::AddMember {
        team,
        member_name: format_team_name(role_clean),
        role: role_clean.to_owned(),
    })
}

fn parse_single_team_lifecycle(lower: &str) -> Option<TeamCommand> {
    let clean = lower.trim_end_matches(['.', '!', '?']);
    if let Some(mid) = clean
        .strip_prefix("put ")
        .and_then(|s| s.strip_suffix(" on hold"))
        && contains_word(mid, "team")
    {
        let team = clean_team_ref(mid);
        if !team.is_empty() {
            return Some(TeamCommand::PauseTeam { team });
        }
    }

    let check = |prefixes: &[&str]| -> Option<String> {
        for prefix in prefixes {
            if let Some(rest) = clean.strip_prefix(prefix)
                && rest.trim().ends_with("team")
            {
                let team = clean_team_ref(rest);
                if !team.is_empty() && !matches!(team.as_str(), "all" | "every") {
                    return Some(team);
                }
            }
        }
        None
    };

    if let Some(team) = check(&["pause ", "hold ", "suspend ", "freeze "]) {
        return Some(TeamCommand::PauseTeam { team });
    }
    if let Some(team) = check(&["resume ", "unpause ", "continue ", "restart ", "wake "]) {
        return Some(TeamCommand::ResumeTeam { team });
    }
    if let Some(team) = check(&[
        "stop ",
        "cancel ",
        "shut down ",
        "shutdown ",
        "kill ",
        "halt ",
        "end ",
        "terminate ",
        "disband ",
    ]) {
        return Some(TeamCommand::StopTeam { team });
    }
    if let Some(team) = check(&["mute ", "silence ", "quiet "]) {
        return Some(TeamCommand::MuteTeam { team });
    }
    if let Some(team) = check(&["unmute "]) {
        return Some(TeamCommand::UnmuteTeam { team });
    }
    None
}

fn parse_read_artifacts(lower: &str) -> Option<TeamCommand> {
    let clean = lower.trim_end_matches(['.', '!', '?']);

    // "what did the research team find/produce/say/report/output?"
    if let Some(rest) = clean.strip_prefix("what did ") {
        for verb in [
            " find",
            " produce",
            " deliver",
            " output",
            " report",
            " discover",
            " say",
            " return",
            " finish",
            " come up with",
        ] {
            if let Some(subject) = rest.strip_suffix(verb)
                && contains_word(subject, "team")
            {
                let team = clean_team_ref(subject);
                if !team.is_empty() {
                    return Some(TeamCommand::ReadArtifacts { team });
                }
            }
        }
    }

    // "read/show the research team's results/artifacts/findings/output/summary"
    for lead in ["read ", "show ", "get ", "give me "] {
        if let Some(rest) = clean.strip_prefix(lead) {
            for noun in [
                " results",
                " result",
                " artifacts",
                " artifact",
                " findings",
                " output",
                " outputs",
                " summary",
                " report",
            ] {
                if let Some(owner) = rest.strip_suffix(noun)
                    && contains_word(owner, "team")
                {
                    let team = clean_team_ref(owner);
                    if !team.is_empty() {
                        return Some(TeamCommand::ReadArtifacts { team });
                    }
                }
            }
            for prep in [" from ", " for ", " of "] {
                if let Some(idx) = rest.find(prep) {
                    let head = rest[..idx].trim();
                    let tail = rest[idx + prep.len()..].trim();
                    let head_clean = strip_leading_article(head);
                    if matches!(
                        head_clean,
                        "results"
                            | "result"
                            | "artifacts"
                            | "artifact"
                            | "findings"
                            | "output"
                            | "outputs"
                            | "summary"
                            | "report"
                    ) && contains_word(tail, "team")
                    {
                        let team = clean_team_ref(tail);
                        if !team.is_empty() {
                            return Some(TeamCommand::ReadArtifacts { team });
                        }
                    }
                }
            }
        }
    }
    None
}

fn parse_status_team(lower: &str) -> Option<TeamCommand> {
    let clean = lower.trim_end_matches(['.', '!', '?']);
    for prefix in [
        "what is ",
        "what's ",
        "whats ",
        "how is ",
        "how's ",
        "hows ",
    ] {
        if let Some(rest) = clean.strip_prefix(prefix) {
            for suffix in [" doing", " working on", " up to", " going", " progressing"] {
                if let Some(subject) = rest.strip_suffix(suffix)
                    && contains_word(subject, "team")
                {
                    let team = clean_team_ref(subject);
                    if !team.is_empty() {
                        return Some(TeamCommand::StatusTeam { team });
                    }
                }
            }
        }
    }
    for prefix in [
        "status of ",
        "status for ",
        "check on ",
        "check ",
        "update on ",
        "show status of ",
        "show status for ",
    ] {
        if let Some(rest) = clean.strip_prefix(prefix)
            && contains_word(rest, "team")
        {
            let team = clean_team_ref(rest);
            if !team.is_empty() {
                return Some(TeamCommand::StatusTeam { team });
            }
        }
    }
    if let Some(subject) = clean.strip_suffix(" status")
        && contains_word(subject, "team")
    {
        let team = clean_team_ref(subject);
        if !team.is_empty() {
            return Some(TeamCommand::StatusTeam { team });
        }
    }
    None
}

fn parse_direct_team(raw: &str, lower: &str) -> Option<TeamCommand> {
    for verb in [
        "tell ",
        "ask ",
        "have ",
        "direct ",
        "instruct ",
        "assign ",
        "redirect ",
    ] {
        if let Some(rest) = lower.strip_prefix(verb) {
            let team_pos = find_whole_word(rest, "team")?;
            let team_part = rest[..team_pos + 4].trim();
            let after_team = rest[team_pos + 4..].trim();
            let instruction_lower = if let Some(instr) = after_team.strip_prefix("to ") {
                instr.trim()
            } else if verb == "have " && !after_team.is_empty() {
                after_team
            } else {
                return None;
            };
            if instruction_lower.is_empty() {
                return None;
            }
            let team = clean_team_ref(team_part);
            if team.is_empty() {
                return None;
            }
            let instruction = slice_tail_after_case_insensitive(raw, instruction_lower);
            return Some(TeamCommand::DirectTeam { team, instruction });
        }
    }
    None
}

fn strip_leading_article(s: &str) -> &str {
    for art in ["a ", "an ", "the "] {
        if let Some(rest) = s.strip_prefix(art) {
            return rest.trim();
        }
    }
    s.trim()
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    find_whole_word(haystack, needle).is_some()
}

fn find_whole_word(haystack: &str, needle: &str) -> Option<usize> {
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let start = offset + pos;
        let end = start + needle.len();
        let left_ok = start == 0
            || !haystack[..start]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
        let right_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric);
        if left_ok && right_ok {
            return Some(start);
        }
        offset = start + needle.len().max(1);
    }
    None
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let cut = s.len().checked_sub(suffix.len())?;
    let tail = s.get(cut..)?;
    tail.eq_ignore_ascii_case(suffix).then(|| &s[..cut])
}

fn strip_word_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = strip_prefix_ci(s, prefix)?;
    if rest.is_empty()
        || !rest
            .chars()
            .next()
            .is_some_and(|c| c.is_alphanumeric() || c == '\'')
    {
        Some(rest)
    } else {
        None
    }
}

fn slice_tail_after_case_insensitive(raw: &str, needle_lower: &str) -> String {
    let raw_norm = raw.replace(['’', '‘'], "'");
    let raw_lower = raw_norm.to_ascii_lowercase();
    if let Some(pos) = raw_lower.rfind(needle_lower) {
        return raw_norm[pos..pos + needle_lower.len()]
            .trim()
            .trim_end_matches(['.', '!', '?'])
            .trim()
            .to_owned();
    }
    // Fallback when multiple spaces collapsed during normalization: match word tokens.
    let target_words: Vec<&str> = needle_lower.split_whitespace().collect();
    if target_words.is_empty() {
        return String::new();
    }
    let raw_words: Vec<&str> = raw_norm.split_whitespace().collect();
    if raw_words.len() >= target_words.len() {
        for start in (0..=raw_words.len() - target_words.len()).rev() {
            let matches = raw_words[start..start + target_words.len()]
                .iter()
                .zip(&target_words)
                .all(|(rw, tw)| {
                    rw.trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ':' | ';'))
                        .eq_ignore_ascii_case(tw.trim_matches(|c: char| {
                            matches!(c, '.' | '!' | '?' | ',' | ':' | ';')
                        }))
                });
            if matches {
                return raw_words[start..start + target_words.len()]
                    .join(" ")
                    .trim_end_matches(['.', '!', '?'])
                    .trim()
                    .to_owned();
            }
        }
    }
    needle_lower.to_owned()
}

fn slice_segment_case_insensitive(raw: &str, needle_lower: &str) -> String {
    let raw_norm = raw.replace(['’', '‘'], "'");
    let raw_lower = raw_norm.to_ascii_lowercase();
    if let Some(pos) = raw_lower.find(needle_lower) {
        return raw_norm[pos..pos + needle_lower.len()].trim().to_owned();
    }
    slice_tail_after_case_insensitive(raw, needle_lower)
}

fn join_spoken_list(items: &[String]) -> String {
    match items.len() {
        0 => String::new(),
        1 => items[0].clone(),
        2 => format!("{} and {}", items[0], items[1]),
        _ => {
            let head = &items[..items.len() - 1];
            format!("{}, and {}", head.join(", "), items[items.len() - 1])
        }
    }
}
