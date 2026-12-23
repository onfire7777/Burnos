//! Privacy-enforced mid-conversation handoff and request assembly (`t_d34bffe9`).
//!
//! Guarantees that switching routes mid-conversation preserves eligible local context
//! and verified Mnemosyne memory bindings while strictly upholding BurnOS's privacy
//! boundary:
//! - Hosted routes NEVER receive `LocalOnly` turns, `SensitiveBlocked` turns, other-grant
//!   turns, non-active turns, `recap_excerpts`, or Mnemosyne `memory_bindings`.
//! - Local routes retain ordinary + `LocalOnly` active turns (including turns previously
//!   conducted under hosted grants) and verified `burnos`/`owner`/`main` sensitivity-0
//!   Mnemosyne memory bindings.

use crate::continuity::privacy::{ExportTarget, PrivacyDecision, PrivacyGuard, PrivacyLevel};
use crate::continuity::provider::classify::{scrub_voice_text, validate_model_id};
use crate::continuity::traits::{
    ContextError, ContextView, ContinuityHandoff, LocalContextWindow, ProviderRequest,
    SwitchDecision, TokenEstimator,
};
use crate::continuity::types::{
    BURNOS_OWNER_ID, BURNOS_TENANT_ID, ContextTurn, MemoryRecord, ModelRole, ProviderError,
    ProviderErrorKind, ProviderRoute, SessionGrantId,
};

/// Maximum UTF-8 byte length permitted for a single user prompt sent to a hosted route
/// (mirrors `Burnos/src/cloud/protocol.rs`).
pub const MAX_HOSTED_PROMPT_BYTES: usize = 4_096;

/// Returns `true` only when `turn` may safely be transmitted to a hosted route authorized
/// under `grant`.
pub fn is_turn_eligible_for_hosted(
    turn: &ContextTurn,
    grant: SessionGrantId,
    guard: &dyn PrivacyGuard,
) -> bool {
    if !turn.status.is_active() || turn.privacy.level != PrivacyLevel::Ordinary {
        return false;
    }
    let grant_ok = match (turn.hosted_grant, turn.privacy.allowed_hosted_grant) {
        (Some(a), Some(b)) => a == grant && b == grant,
        (Some(a), None) => a == grant,
        (None, Some(b)) => b == grant,
        (None, None) => false,
    };
    if !grant_ok {
        return false;
    }
    let target = ExportTarget::HostedProvider { grant };
    guard.inspect(&turn.user_text, target) == PrivacyDecision::Allow
        && guard.inspect(&turn.assistant_text, target) == PrivacyDecision::Allow
}

/// Returns `true` only when `turn` may safely enter an on-device local model prompt.
pub fn is_turn_eligible_for_local(turn: &ContextTurn, guard: &dyn PrivacyGuard) -> bool {
    if !turn.status.is_active() || turn.privacy.level == PrivacyLevel::SensitiveBlocked {
        return false;
    }
    let target = ExportTarget::LocalModelPrompt;
    guard.inspect(&turn.user_text, target) == PrivacyDecision::Allow
        && guard.inspect(&turn.assistant_text, target) == PrivacyDecision::Allow
}

/// Returns `true` only when a Mnemosyne [`MemoryRecord`] passes BurnOS's strict scope,
/// sensitivity, and privacy gates for local prompt binding.
pub fn is_memory_eligible_for_local(record: &MemoryRecord, guard: &dyn PrivacyGuard) -> bool {
    record.tenant_id == BURNOS_TENANT_ID
        && record.user_id == BURNOS_OWNER_ID
        && record.branch == "main"
        && record.sensitivity == 0
        && !record.text.trim().is_empty()
        && guard.inspect(&record.text, ExportTarget::LocalModelPrompt) == PrivacyDecision::Allow
}

fn estimate_view_tokens(
    turns: &[ContextTurn],
    recaps: &[String],
    estimator: &dyn TokenEstimator,
) -> usize {
    let turn_tokens: usize = turns
        .iter()
        .map(|t| {
            estimator.estimate_tokens(&t.user_text) + estimator.estimate_tokens(&t.assistant_text)
        })
        .sum();
    let recap_tokens: usize = recaps.iter().map(|r| estimator.estimate_tokens(r)).sum();
    turn_tokens.saturating_add(recap_tokens)
}

/// Build an auditable [`SwitchDecision`] and defense-in-depth [`ContinuityHandoff`]
/// when switching `role` from `previous` to `next`.
#[allow(clippy::too_many_arguments)]
pub fn build_switch_handoff(
    role: ModelRole,
    previous: Option<ProviderRoute>,
    next: ProviderRoute,
    generation: u64,
    context: &dyn LocalContextWindow,
    memory_bindings: &[MemoryRecord],
    guard: &dyn PrivacyGuard,
    estimator: &dyn TokenEstimator,
) -> Result<(SwitchDecision, ContinuityHandoff), ProviderError> {
    if next.role != role {
        return Err(ProviderError::new(
            ProviderErrorKind::CapabilityMismatch,
            next.provider,
            "Requested route role does not match target role.",
        ));
    }
    validate_model_id(&next.model_id, &next.provider, guard)?;

    let export_target = if next.provider.is_hosted() {
        let grant = next.grant.ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::AuthDenied,
                next.provider.clone(),
                format!(
                    "{} requires an active session approval grant.",
                    next.provider.display_name()
                ),
            )
        })?;
        ExportTarget::HostedProvider { grant }
    } else {
        ExportTarget::LocalModelPrompt
    };

    let raw_view = context
        .export_view(export_target, guard, estimator)
        .map_err(|err| map_context_error(err, &next.provider, guard))?;

    // Defense-in-depth re-filtering even if `LocalContextWindow::export_view` was permissive.
    let mut kept_turns = Vec::with_capacity(raw_view.turns.len());
    let mut extra_filtered = 0usize;
    for turn in raw_view.turns {
        let eligible = match export_target {
            ExportTarget::HostedProvider { grant } => {
                is_turn_eligible_for_hosted(&turn, grant, guard)
            }
            _ => is_turn_eligible_for_local(&turn, guard),
        };
        if eligible {
            kept_turns.push(turn);
        } else {
            extra_filtered += 1;
        }
    }

    let kept_recaps = match export_target {
        ExportTarget::HostedProvider { .. } => Vec::new(),
        _ => raw_view
            .recap_excerpts
            .into_iter()
            .filter(|r| guard.inspect(r, ExportTarget::LocalModelPrompt) == PrivacyDecision::Allow)
            .collect(),
    };

    let (kept_memories, stripped_memory_bindings) = if next.provider.is_hosted() {
        (Vec::new(), memory_bindings.len())
    } else {
        let mut kept = Vec::with_capacity(memory_bindings.len());
        let mut stripped = 0usize;
        for record in memory_bindings {
            if is_memory_eligible_for_local(record, guard) {
                kept.push(record.clone());
            } else {
                stripped += 1;
            }
        }
        (kept, stripped)
    };

    let total_filtered_turns = raw_view.filtered_count.saturating_add(extra_filtered);
    let estimated_tokens = estimate_view_tokens(&kept_turns, &kept_recaps, estimator);
    let context_view = ContextView {
        conversation: raw_view.conversation,
        turns: kept_turns,
        recap_excerpts: kept_recaps,
        estimated_tokens,
        compacted_count: raw_view.compacted_count,
        filtered_count: total_filtered_turns,
    };

    let preserved_turn_count = context_view.turns.len();
    let preserved_memory_bindings = kept_memories.len();
    let role_label = match role {
        ModelRole::Chat => "chat",
        ModelRole::Agent => "agent",
    };
    let voice_notice = if next.provider.is_hosted() {
        scrub_voice_text(
            &format!(
                "Switched {role_label} to {} ({}). Kept {preserved_turn_count} approved turns; local history and memories stay on this device.",
                next.provider.display_name(),
                next.model_id
            ),
            guard,
        )
    } else {
        scrub_voice_text(
            &format!(
                "Switched {role_label} to {} ({}). Preserved {preserved_turn_count} turns and {preserved_memory_bindings} memory bindings on this device.",
                next.provider.display_name(),
                next.model_id
            ),
            guard,
        )
    };

    let decision = SwitchDecision {
        previous,
        active: next.clone(),
        preserved_turn_count,
        filtered_turn_count: total_filtered_turns,
        preserved_memory_bindings,
        stripped_memory_bindings,
        voice_notice,
    };

    let handoff = ContinuityHandoff {
        conversation: context_view.conversation,
        context_view,
        memory_bindings: kept_memories,
        active_route: next,
        generation,
    };

    Ok((decision, handoff))
}

/// Validate a prompt and construct a privacy-enforced [`ProviderRequest`] for `target_route`.
///
/// - When `is_fallback == false` (primary route): fails closed with `PrivacyBlocked` if the
///   handoff itself was tampered with to smuggle ineligible turns, recaps, or memories.
/// - When `is_fallback == true` (approved fallback route): safely re-filters turns, strips
///   recaps/memories for hosted targets, and preserves eligible state for local targets.
pub fn build_dispatch_request(
    handoff: &ContinuityHandoff,
    target_route: &ProviderRoute,
    user_prompt: &str,
    max_output_tokens: usize,
    is_fallback: bool,
    guard: &dyn PrivacyGuard,
) -> Result<ProviderRequest, ProviderError> {
    if max_output_tokens == 0 {
        return Err(ProviderError::new(
            ProviderErrorKind::CapabilityMismatch,
            target_route.provider.clone(),
            "Reply token budget must be greater than zero.",
        ));
    }
    if user_prompt.trim().is_empty() {
        return Err(ProviderError::new(
            ProviderErrorKind::CapabilityMismatch,
            target_route.provider.clone(),
            "Prompt text cannot be empty.",
        ));
    }
    if target_route.provider.is_hosted() && user_prompt.len() > MAX_HOSTED_PROMPT_BYTES {
        return Err(ProviderError::new(
            ProviderErrorKind::CapabilityMismatch,
            target_route.provider.clone(),
            "Prompt exceeds the hosted request size limit. Try a shorter request or use local.",
        ));
    }
    validate_model_id(&target_route.model_id, &target_route.provider, guard)?;

    let export_target = if target_route.provider.is_hosted() {
        let grant = target_route.grant.ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::AuthDenied,
                target_route.provider.clone(),
                format!(
                    "{} requires an active session approval grant.",
                    target_route.provider.display_name()
                ),
            )
        })?;
        ExportTarget::HostedProvider { grant }
    } else {
        ExportTarget::LocalModelPrompt
    };

    if guard.inspect(user_prompt, export_target) != PrivacyDecision::Allow {
        return Err(ProviderError::new(
            ProviderErrorKind::PrivacyBlocked,
            target_route.provider.clone(),
            "Blocked sensitive content before sending to the model provider.",
        ));
    }

    if !is_fallback {
        // Strict fail-closed validation on primary handoff to catch tampering.
        if let ExportTarget::HostedProvider { grant } = export_target {
            if !handoff.memory_bindings.is_empty()
                || !handoff.context_view.recap_excerpts.is_empty()
            {
                return Err(ProviderError::new(
                    ProviderErrorKind::PrivacyBlocked,
                    target_route.provider.clone(),
                    "Blocked hosted request carrying local memory bindings or recaps.",
                ));
            }
            for turn in &handoff.context_view.turns {
                if !is_turn_eligible_for_hosted(turn, grant, guard) {
                    return Err(ProviderError::new(
                        ProviderErrorKind::PrivacyBlocked,
                        target_route.provider.clone(),
                        "Blocked hosted request containing an unapproved or sensitive context turn.",
                    ));
                }
            }
        } else {
            for turn in &handoff.context_view.turns {
                if !is_turn_eligible_for_local(turn, guard) {
                    return Err(ProviderError::new(
                        ProviderErrorKind::PrivacyBlocked,
                        target_route.provider.clone(),
                        "Blocked local request containing a sensitive or retracted context turn.",
                    ));
                }
            }
            for record in &handoff.memory_bindings {
                if !is_memory_eligible_for_local(record, guard) {
                    return Err(ProviderError::new(
                        ProviderErrorKind::PrivacyBlocked,
                        target_route.provider.clone(),
                        "Blocked local request containing an out-of-scope or sensitive memory.",
                    ));
                }
            }
            for recap in &handoff.context_view.recap_excerpts {
                if guard.inspect(recap, ExportTarget::LocalModelPrompt) != PrivacyDecision::Allow {
                    return Err(ProviderError::new(
                        ProviderErrorKind::PrivacyBlocked,
                        target_route.provider.clone(),
                        "Blocked local request containing sensitive recap content.",
                    ));
                }
            }
        }

        return Ok(ProviderRequest {
            conversation: handoff.conversation,
            role: target_route.role,
            route: target_route.clone(),
            turns: handoff.context_view.turns.clone(),
            memory_bindings: handoff.memory_bindings.clone(),
            recap_excerpts: handoff.context_view.recap_excerpts.clone(),
            user_prompt: user_prompt.to_owned(),
            max_output_tokens,
        });
    }

    // Approved fallback boundary: re-filter strictly for the fallback route's privacy scope.
    let (turns, memory_bindings, recap_excerpts) = match export_target {
        ExportTarget::HostedProvider { grant } => {
            let filtered_turns = handoff
                .context_view
                .turns
                .iter()
                .filter(|t| is_turn_eligible_for_hosted(t, grant, guard))
                .cloned()
                .collect();
            (filtered_turns, Vec::new(), Vec::new())
        }
        _ => {
            let filtered_turns = handoff
                .context_view
                .turns
                .iter()
                .filter(|t| is_turn_eligible_for_local(t, guard))
                .cloned()
                .collect();
            let filtered_memories = handoff
                .memory_bindings
                .iter()
                .filter(|m| is_memory_eligible_for_local(m, guard))
                .cloned()
                .collect();
            let filtered_recaps = handoff
                .context_view
                .recap_excerpts
                .iter()
                .filter(|r| {
                    guard.inspect(r, ExportTarget::LocalModelPrompt) == PrivacyDecision::Allow
                })
                .cloned()
                .collect();
            (filtered_turns, filtered_memories, filtered_recaps)
        }
    };

    Ok(ProviderRequest {
        conversation: handoff.conversation,
        role: target_route.role,
        route: target_route.clone(),
        turns,
        memory_bindings,
        recap_excerpts,
        user_prompt: user_prompt.to_owned(),
        max_output_tokens,
    })
}

fn map_context_error(
    err: ContextError,
    provider: &crate::continuity::types::ProviderId,
    guard: &dyn PrivacyGuard,
) -> ProviderError {
    match err {
        ContextError::PrivacyBlocked(_) => ProviderError::new(
            ProviderErrorKind::PrivacyBlocked,
            provider.clone(),
            "Local context blocked sensitive content from crossing the route boundary.",
        ),
        ContextError::BudgetExceeded { .. } => ProviderError::new(
            ProviderErrorKind::CapabilityMismatch,
            provider.clone(),
            "Conversation context exceeded the active model token budget.",
        ),
        other => ProviderError::new(
            ProviderErrorKind::HardOutage,
            provider.clone(),
            scrub_voice_text(&other.to_string(), guard),
        ),
    }
}
