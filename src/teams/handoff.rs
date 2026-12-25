//! Cross-team handoffs and artifact/context transfer for voice agent teams.
//!
//! Transferred artifacts and shared context entries are strictly validated data
//! (never executable capabilities or raw credentials). Secret patterns are
//! blocked before entering the handoff ledger or crossing team boundaries.

use crate::Result;
use crate::privacy::{sensitive, strip_ansi};
use crate::teams::arbitrator::format_team_label;
use crate::tools::clip;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum byte size of a single artifact body.
pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024;

/// Maximum byte size of a handoff summary or instruction.
pub const MAX_SUMMARY_BYTES: usize = 2048;

/// Maximum artifacts carried in one handoff packet.
pub const MAX_ARTIFACTS_PER_HANDOFF: usize = 32;

/// Maximum key-value context entries carried in one handoff packet.
pub const MAX_CONTEXT_ENTRIES: usize = 64;

/// Maximum packets retained in the persistent handoff ledger.
pub const MAX_LEDGER_PACKETS: usize = 128;

/// Category of an artifact produced by or transferred between agent teams.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Summary,
    CodePatch,
    FileRef,
    TestReport,
    Checklist,
    Data,
}

impl ArtifactKind {
    /// Short spoken/display label for the artifact kind.
    pub fn label(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::CodePatch => "code patch",
            Self::FileRef => "file reference",
            Self::TestReport => "test report",
            Self::Checklist => "checklist",
            Self::Data => "data",
        }
    }
}

/// Bounded, privacy-checked artifact created by a team and transferable in handoffs.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TeamArtifact {
    pub id: u64,
    pub title: String,
    pub kind: ArtifactKind,
    pub content: String,
    pub source_team_id: u64,
    pub source_team_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_member: Option<String>,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl TeamArtifact {
    /// Build a validated artifact, stripping ANSI sequences and rejecting secrets.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: u64,
        title: impl Into<String>,
        kind: ArtifactKind,
        content: impl Into<String>,
        source_team_id: u64,
        source_team_name: impl Into<String>,
        source_member: Option<String>,
        created_at: u64,
        tags: Vec<String>,
    ) -> Result<Self> {
        let title = sanitize_text(&title.into(), 240, "Artifact title")?;
        if title.is_empty() {
            return Err("Artifact title cannot be empty.".into());
        }
        let content = sanitize_text(&content.into(), MAX_ARTIFACT_BYTES, "Artifact content")?;
        if content.is_empty() {
            return Err("Artifact content cannot be empty.".into());
        }
        let source_team_name = sanitize_text(&source_team_name.into(), 120, "Source team name")?;
        let source_member = match source_member {
            Some(member) => {
                let clean = sanitize_text(&member, 120, "Source member")?;
                (!clean.is_empty()).then_some(clean)
            }
            None => None,
        };
        let mut clean_tags = Vec::new();
        for tag in tags.into_iter().take(16) {
            let clean = sanitize_text(&tag, 64, "Artifact tag")?;
            if !clean.is_empty() && !clean_tags.contains(&clean) {
                clean_tags.push(clean);
            }
        }
        Ok(Self {
            id,
            title,
            kind,
            content,
            source_team_id,
            source_team_name,
            source_member,
            created_at,
            tags: clean_tags,
        })
    }

    /// Re-validate an existing artifact before transfer across team boundaries.
    pub fn validate(&self) -> Result<()> {
        if self.title.trim().is_empty() || self.content.trim().is_empty() {
            return Err("Artifact title and content must be non-empty.".into());
        }
        reject_sensitive(&self.title, "Artifact title")?;
        reject_sensitive(&self.content, "Artifact content")?;
        for tag in &self.tags {
            reject_sensitive(tag, "Artifact tag")?;
        }
        Ok(())
    }
}

/// Lifecycle state of a cross-team handoff packet.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    /// Queued for a paused or idle receiving team until it resumes.
    Pending,
    /// Accepted into the receiving team's context and artifacts.
    Accepted,
    /// Completed by the receiving team.
    Completed,
    /// Rejected because the receiving team was cancelled or declined the handoff.
    Rejected,
}

impl HandoffStatus {
    /// Short human-readable status word.
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Completed => "completed",
            Self::Rejected => "rejected",
        }
    }
}

/// Persistent record of a cross-team handoff with transferred artifacts and context.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HandoffPacket {
    pub id: u64,
    pub from_team_id: u64,
    pub from_team_name: String,
    pub to_team_id: u64,
    pub to_team_name: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<TeamArtifact>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context: BTreeMap<String, String>,
    pub status: HandoffStatus,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Input payload for creating a cross-team handoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffRequest {
    pub from_team_id: u64,
    pub from_team_name: String,
    pub to_team_id: u64,
    pub to_team_name: String,
    pub summary: String,
    pub instructions: Option<String>,
    pub artifacts: Vec<TeamArtifact>,
    pub context: BTreeMap<String, String>,
}

/// Persistent ledger tracking every artifact ID and cross-team handoff packet.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HandoffLedger {
    next_handoff_id: u64,
    next_artifact_id: u64,
    packets: Vec<HandoffPacket>,
}

impl Default for HandoffLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoffLedger {
    /// Create an empty handoff ledger.
    pub fn new() -> Self {
        Self {
            next_handoff_id: 1,
            next_artifact_id: 1,
            packets: Vec::new(),
        }
    }

    /// Allocate the next unique artifact ID.
    pub fn allocate_artifact_id(&mut self) -> u64 {
        let id = self.next_artifact_id;
        self.next_artifact_id += 1;
        id
    }

    /// Validate and record a cross-team handoff packet.
    ///
    /// When `target_accepts_immediately` is `true`, the packet starts in
    /// [`HandoffStatus::Accepted`]; otherwise it starts in [`HandoffStatus::Pending`]
    /// so a paused target team receives it cleanly upon resume.
    pub fn create_handoff(
        &mut self,
        req: HandoffRequest,
        target_accepts_immediately: bool,
        now_secs: u64,
    ) -> Result<HandoffPacket> {
        if req.from_team_id == req.to_team_id {
            return Err("A team cannot hand off to itself.".into());
        }
        let from_team_name = sanitize_text(&req.from_team_name, 120, "Source team")?;
        let to_team_name = sanitize_text(&req.to_team_name, 120, "Target team")?;
        let summary = sanitize_text(&req.summary, MAX_SUMMARY_BYTES, "Handoff summary")?;
        if summary.is_empty() {
            return Err("Handoff summary cannot be empty.".into());
        }
        let instructions = match req.instructions {
            Some(text) => {
                let clean = sanitize_text(&text, MAX_SUMMARY_BYTES, "Handoff instructions")?;
                (!clean.is_empty()).then_some(clean)
            }
            None => None,
        };

        if req.artifacts.len() > MAX_ARTIFACTS_PER_HANDOFF {
            return Err(format!(
                "A handoff can transfer at most {MAX_ARTIFACTS_PER_HANDOFF} artifacts."
            )
            .into());
        }
        let mut clean_artifacts = Vec::with_capacity(req.artifacts.len());
        for mut artifact in req.artifacts {
            artifact.validate()?;
            if artifact.id == 0 {
                artifact.id = self.allocate_artifact_id();
            } else if artifact.id >= self.next_artifact_id {
                self.next_artifact_id = artifact.id + 1;
            }
            artifact.title = clip(&strip_ansi(&artifact.title), 240);
            artifact.content = clip(&strip_ansi(&artifact.content), MAX_ARTIFACT_BYTES);
            clean_artifacts.push(artifact);
        }

        if req.context.len() > MAX_CONTEXT_ENTRIES {
            return Err(format!(
                "A handoff can transfer at most {MAX_CONTEXT_ENTRIES} context entries."
            )
            .into());
        }
        let mut clean_context = BTreeMap::new();
        for (k, v) in req.context {
            let key = sanitize_text(&k, 120, "Context key")?;
            let val = sanitize_text(&v, 2048, "Context value")?;
            if !key.is_empty() {
                clean_context.insert(key, val);
            }
        }

        let id = self.next_handoff_id;
        self.next_handoff_id += 1;

        let packet = HandoffPacket {
            id,
            from_team_id: req.from_team_id,
            from_team_name,
            to_team_id: req.to_team_id,
            to_team_name,
            summary,
            instructions,
            artifacts: clean_artifacts,
            context: clean_context,
            status: if target_accepts_immediately {
                HandoffStatus::Accepted
            } else {
                HandoffStatus::Pending
            },
            created_at: now_secs,
            updated_at: now_secs,
            note: None,
        };

        self.packets.push(packet.clone());
        self.prune_if_needed();
        Ok(packet)
    }

    /// Transition all `Pending` handoffs addressed to `team_id` into `Accepted`
    /// and return cloned packets for context/artifact delivery.
    pub fn accept_pending_for(&mut self, team_id: u64, now_secs: u64) -> Vec<HandoffPacket> {
        let mut accepted = Vec::new();
        for packet in &mut self.packets {
            if packet.to_team_id == team_id && packet.status == HandoffStatus::Pending {
                packet.status = HandoffStatus::Accepted;
                packet.updated_at = now_secs;
                accepted.push(packet.clone());
            }
        }
        accepted
    }

    /// Mark an accepted or pending handoff complete.
    pub fn complete(
        &mut self,
        handoff_id: u64,
        note: Option<String>,
        now_secs: u64,
    ) -> Result<&HandoffPacket> {
        let clean_note = match note {
            Some(text) => {
                let clean = sanitize_text(&text, MAX_SUMMARY_BYTES, "Completion note")?;
                (!clean.is_empty()).then_some(clean)
            }
            None => None,
        };
        let packet = self
            .packets
            .iter_mut()
            .find(|p| p.id == handoff_id)
            .ok_or_else(|| format!("Unknown handoff #{handoff_id}."))?;
        if packet.status == HandoffStatus::Rejected {
            return Err(format!("Handoff #{handoff_id} was already rejected.").into());
        }
        packet.status = HandoffStatus::Completed;
        packet.updated_at = now_secs;
        if clean_note.is_some() {
            packet.note = clean_note;
        }
        Ok(packet)
    }

    /// Reject a specific handoff with a reason.
    pub fn reject(
        &mut self,
        handoff_id: u64,
        reason: impl Into<String>,
        now_secs: u64,
    ) -> Result<&HandoffPacket> {
        let clean_reason = sanitize_text(&reason.into(), MAX_SUMMARY_BYTES, "Rejection reason")?;
        let packet = self
            .packets
            .iter_mut()
            .find(|p| p.id == handoff_id)
            .ok_or_else(|| format!("Unknown handoff #{handoff_id}."))?;
        if packet.status == HandoffStatus::Completed {
            return Err(format!("Handoff #{handoff_id} is already completed.").into());
        }
        packet.status = HandoffStatus::Rejected;
        packet.updated_at = now_secs;
        if !clean_reason.is_empty() {
            packet.note = Some(clean_reason);
        }
        Ok(packet)
    }

    /// Reject all `Pending` handoffs waiting on `team_id` (for example when that
    /// team is cancelled), returning how many were rejected.
    pub fn reject_pending_for_team(&mut self, team_id: u64, reason: &str, now_secs: u64) -> usize {
        let mut count = 0;
        for packet in &mut self.packets {
            if packet.to_team_id == team_id && packet.status == HandoffStatus::Pending {
                packet.status = HandoffStatus::Rejected;
                packet.updated_at = now_secs;
                packet.note = Some(reason.to_owned());
                count += 1;
            }
        }
        count
    }

    /// Look up one handoff packet by ID.
    pub fn get(&self, handoff_id: u64) -> Option<&HandoffPacket> {
        self.packets.iter().find(|p| p.id == handoff_id)
    }

    /// All recorded handoff packets, oldest first.
    pub fn all(&self) -> &[HandoffPacket] {
        &self.packets
    }

    /// Packets sent by `team_id`.
    pub fn for_source(&self, team_id: u64) -> Vec<&HandoffPacket> {
        self.packets
            .iter()
            .filter(|p| p.from_team_id == team_id)
            .collect()
    }

    /// Packets addressed to `team_id`.
    pub fn for_target(&self, team_id: u64) -> Vec<&HandoffPacket> {
        self.packets
            .iter()
            .filter(|p| p.to_team_id == team_id)
            .collect()
    }

    /// Pending packets waiting for `team_id` to resume.
    pub fn pending_for(&self, team_id: u64) -> Vec<&HandoffPacket> {
        self.packets
            .iter()
            .filter(|p| p.to_team_id == team_id && p.status == HandoffStatus::Pending)
            .collect()
    }

    /// Most recent handoff packet delivered to `team_id`.
    pub fn latest_for_target(&self, team_id: u64) -> Option<&HandoffPacket> {
        self.packets
            .iter()
            .rev()
            .find(|p| p.to_team_id == team_id)
    }

    fn prune_if_needed(&mut self) {
        if self.packets.len() <= MAX_LEDGER_PACKETS {
            return;
        }
        // Prefer pruning oldest Completed or Rejected packets before touching Pending/Accepted.
        while self.packets.len() > MAX_LEDGER_PACKETS {
            if let Some(idx) = self.packets.iter().position(|p| {
                matches!(p.status, HandoffStatus::Completed | HandoffStatus::Rejected)
            }) {
                self.packets.remove(idx);
            } else {
                self.packets.remove(0);
            }
        }
    }
}

/// Build a concise, bounded context block for feeding a handoff into the receiving
/// team's worker prompt. Artifacts are framed strictly as data.
pub fn build_context_brief(packet: &HandoffPacket) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Handoff #{} from {} to {} ({}):\n",
        packet.id,
        format_team_label(&packet.from_team_name),
        format_team_label(&packet.to_team_name),
        packet.status.label(),
    ));
    out.push_str(&format!("Summary: {}\n", packet.summary));
    if let Some(instructions) = &packet.instructions {
        out.push_str(&format!("Instructions: {instructions}\n"));
    }
    if !packet.context.is_empty() {
        out.push_str("Shared context (data only):\n");
        for (k, v) in &packet.context {
            out.push_str(&format!("- {k}: {}\n", clip(v, 240)));
        }
    }
    if !packet.artifacts.is_empty() {
        out.push_str("Transferred artifacts (data only):\n");
        for artifact in &packet.artifacts {
            out.push_str(&format!(
                "- [{}] {} (#{}): {}\n",
                artifact.kind.label(),
                artifact.title,
                artifact.id,
                clip(&artifact.content, 400),
            ));
        }
    }
    out
}

/// Build a concise, screen-free spoken confirmation of a handoff.
pub fn spoken_summary(packet: &HandoffPacket) -> String {
    let from = format_team_label(&packet.from_team_name);
    let to = format_team_label(&packet.to_team_name);
    let transfer_note = match (packet.artifacts.len(), packet.context.len()) {
        (0, 0) => String::new(),
        (1, 0) => " with 1 artifact".to_owned(),
        (a, 0) => format!(" with {a} artifacts"),
        (0, 1) => " with 1 context item".to_owned(),
        (0, c) => format!(" with {c} context items"),
        (a, c) => {
            let a_word = if a == 1 { "artifact" } else { "artifacts" };
            let c_word = if c == 1 {
                "context item"
            } else {
                "context items"
            };
            format!(" with {a} {a_word} and {c} {c_word}")
        }
    };
    match packet.status {
        HandoffStatus::Pending => format!(
            "Queued handoff from {from} to {to}{transfer_note}. {to} is paused and will receive it on resume."
        ),
        HandoffStatus::Accepted => {
            format!("Handed off from {from} to {to}{transfer_note}.")
        }
        HandoffStatus::Completed => format!("Completed handoff from {from} to {to}."),
        HandoffStatus::Rejected => format!("Rejected handoff from {from} to {to}."),
    }
}

pub(crate) fn sanitize_text(input: &str, max_bytes: usize, field: &str) -> Result<String> {
    let stripped = strip_ansi(input);
    let trimmed = stripped.trim();
    reject_sensitive(trimmed, field)?;
    Ok(clip(trimmed, max_bytes))
}

pub(crate) fn reject_sensitive(text: &str, field: &str) -> Result<()> {
    if !text.is_empty() && sensitive(text) {
        return Err(format!("{field} contains sensitive credential text and was blocked.").into());
    }
    Ok(())
}
