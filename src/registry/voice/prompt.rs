//! Concise spoken prompt and confirmation representations for required
//! parameters, input validation errors, elevated scopes, and policy denials.
//!
//! Aligns with `docs/v2/HERMES.md`:
//! - Ask one question at a time.
//! - Never request dictated secrets (`sensitive == true` fields require protected input).
//! - Redact sensitive input fields from spoken confirmation previews.
//! - Hiding or dismissing a confirmation declines the action.

use super::super::descriptor::{Descriptor, EntryId, Version};
use super::super::router::PreflightOutcome;
use super::super::schema::{MissingField, Schema, SchemaType, ValidationError, ValidationErrorKind};
use super::super::scope::{ApprovalPolicy, ScopeDenial, ScopeDenialReason};
use super::metadata::{
    MAX_SPOKEN_UTTERANCE_LEN, VoiceEntryCard, ensure_sentence_end, humanize_identifier,
    join_spoken_list, sanitize_spoken_text,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

/// Maximum enum choices read aloud in a single parameter prompt.
pub const MAX_SPOKEN_ENUM_CHOICES: usize = 5;
/// Maximum parameter preview items spoken in a confirmation prompt.
pub const MAX_CONFIRMATION_PREVIEW_ITEMS: usize = 3;

/// Concise spoken question requesting one missing required parameter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenParameterPrompt {
    pub entry_id: EntryId,
    pub spoken_name: String,
    pub field_name: String,
    pub field_label: String,
    pub schema_type: SchemaType,
    /// True when the schema marks this field as sensitive/protected.
    pub protected_input: bool,
    /// False for sensitive fields (`HERMES.md`: never request dictated secrets).
    pub allow_voice_dictation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// Number of additional required fields remaining after this question.
    pub remaining_missing_count: usize,
    pub spoken_prompt: String,
}

/// Redaction-safe summary of one supplied parameter for spoken confirmation previews.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterPreviewEntry {
    pub name: String,
    pub label: String,
    pub value_preview: String,
    pub redacted: bool,
}

/// Distinguishes standard approval, elevated confirmation, and re-approval triggers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmationLevel {
    Standard,
    Elevated,
    ReapproveExpired,
    ReapproveChanged,
}

/// Concise spoken confirmation prompt for actions requiring host consent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenConfirmationPrompt {
    pub entry_id: EntryId,
    pub entry_version: Version,
    pub spoken_name: String,
    pub level: ConfirmationLevel,
    pub scope_label: String,
    pub risk_label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameter_preview: Vec<ParameterPreviewEntry>,
    pub denial_reason: ScopeDenialReason,
    /// `HERMES.md`: hiding or dismissing a permission card declines the action.
    pub dismiss_declines: bool,
    pub spoken_prompt: String,
}

/// Concise spoken explanation when an invocation cannot proceed due to scope,
/// drift, version mismatch, or missing entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenDenialNotice {
    pub target: String,
    pub spoken_name: String,
    pub reason_code: String,
    pub spoken_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actionable_hint: Option<String>,
}

/// Voice-first interpretation of [`PreflightOutcome`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VoicePreflightOutcome {
    Ready {
        entry: VoiceEntryCard,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matched_grant_id: Option<String>,
        spoken_summary: String,
    },
    NeedsParameter {
        entry: VoiceEntryCard,
        prompt: SpokenParameterPrompt,
        missing_count: usize,
        validation_error_count: usize,
    },
    NeedsInputCorrection {
        entry: VoiceEntryCard,
        error_count: usize,
        spoken_prompt: String,
    },
    NeedsConfirmation {
        entry: VoiceEntryCard,
        prompt: SpokenConfirmationPrompt,
    },
    Denied {
        notice: SpokenDenialNotice,
    },
}

impl VoicePreflightOutcome {
    pub fn spoken_text(&self) -> &str {
        match self {
            Self::Ready { spoken_summary, .. } => spoken_summary,
            Self::NeedsParameter { prompt, .. } => &prompt.spoken_prompt,
            Self::NeedsInputCorrection { spoken_prompt, .. } => spoken_prompt,
            Self::NeedsConfirmation { prompt, .. } => &prompt.spoken_prompt,
            Self::Denied { notice } => &notice.spoken_message,
        }
    }
}

/// Translates a router [`PreflightOutcome`] plus the candidate input payload into
/// a concise, voice-safe prompt, confirmation, denial, or ready acknowledgement.
pub fn build_preflight_outcome(
    preflight: &PreflightOutcome,
    input: &Value,
) -> VoicePreflightOutcome {
    match preflight {
        PreflightOutcome::Ready {
            descriptor,
            matched_grant_id,
        } => {
            let entry = VoiceEntryCard::from_descriptor(descriptor, false);
            let spoken_summary = sanitize_spoken_text(
                &format!("Ready to run {}.", entry.spoken_name),
                MAX_SPOKEN_UTTERANCE_LEN,
            );
            VoicePreflightOutcome::Ready {
                entry,
                matched_grant_id: matched_grant_id.clone(),
                spoken_summary,
            }
        }
        PreflightOutcome::NeedsInput {
            descriptor,
            missing_required,
            validation_errors,
        } => {
            let approval_required = matches!(
                descriptor.scope.approval,
                ApprovalPolicy::PerInvocation | ApprovalPolicy::ElevatedConfirmation
            );
            let entry = VoiceEntryCard::from_descriptor(descriptor, approval_required);
            if let Some(first_missing) = missing_required.first() {
                let prompt = build_parameter_prompt(
                    descriptor,
                    first_missing,
                    missing_required.len().saturating_sub(1),
                );
                VoicePreflightOutcome::NeedsParameter {
                    entry,
                    prompt,
                    missing_count: missing_required.len(),
                    validation_error_count: validation_errors.len(),
                }
            } else {
                let spoken_prompt =
                    format_validation_correction(descriptor, validation_errors);
                VoicePreflightOutcome::NeedsInputCorrection {
                    entry,
                    error_count: validation_errors.len(),
                    spoken_prompt,
                }
            }
        }
        PreflightOutcome::NeedsApproval { descriptor, denial } => {
            let entry = VoiceEntryCard::from_descriptor(descriptor, true);
            let prompt = build_confirmation_prompt(descriptor, denial, input);
            VoicePreflightOutcome::NeedsConfirmation { entry, prompt }
        }
        PreflightOutcome::ScopeDenied { descriptor, denial } => VoicePreflightOutcome::Denied {
            notice: format_scope_denial(Some(descriptor), denial),
        },
        PreflightOutcome::VersionMismatch {
            descriptor,
            expected,
            actual,
        } => {
            let spoken_name = sanitize_spoken_text(&descriptor.voice.spoken_name, 80);
            VoicePreflightOutcome::Denied {
                notice: SpokenDenialNotice {
                    target: descriptor.id.to_string(),
                    spoken_name: spoken_name.clone(),
                    reason_code: "version_mismatch".to_owned(),
                    spoken_message: sanitize_spoken_text(
                        &format!(
                            "{spoken_name} is at version {actual}, not the requested version {expected}. Please review it before running."
                        ),
                        MAX_SPOKEN_UTTERANCE_LEN,
                    ),
                    actionable_hint: Some("Inspect the updated version and approve again.".to_owned()),
                },
            }
        }
        PreflightOutcome::ContentDrift { descriptor, .. } => {
            let spoken_name = sanitize_spoken_text(&descriptor.voice.spoken_name, 80);
            VoicePreflightOutcome::Denied {
                notice: SpokenDenialNotice {
                    target: descriptor.id.to_string(),
                    spoken_name: spoken_name.clone(),
                    reason_code: "content_drift".to_owned(),
                    spoken_message: sanitize_spoken_text(
                        &format!(
                            "The skill files for {spoken_name} changed since it was last reviewed. Please inspect the changes before running it."
                        ),
                        MAX_SPOKEN_UTTERANCE_LEN,
                    ),
                    actionable_hint: Some("Review the updated skill bundle and re-approve.".to_owned()),
                },
            }
        }
        PreflightOutcome::NotFound { requested } => {
            let label = humanize_identifier(requested);
            let shown = if label.is_empty() {
                "that tool".to_owned()
            } else {
                label
            };
            VoicePreflightOutcome::Denied {
                notice: SpokenDenialNotice {
                    target: requested.clone(),
                    spoken_name: shown.clone(),
                    reason_code: "not_found".to_owned(),
                    spoken_message: sanitize_spoken_text(
                        &format!("I couldn't find {shown} in the active scope."),
                        MAX_SPOKEN_UTTERANCE_LEN,
                    ),
                    actionable_hint: Some("Say 'what can I do here' to hear available options.".to_owned()),
                },
            }
        }
    }
}

/// Builds a concise, single-question spoken prompt for one [`MissingField`].
///
/// Respects `MissingField::sensitive` by disabling voice dictation and directing
/// the user to a protected input field (`HERMES.md`: "Never request dictated secrets").
pub fn build_parameter_prompt(
    descriptor: &Descriptor,
    missing: &MissingField,
    remaining_missing_count: usize,
) -> SpokenParameterPrompt {
    let spoken_name = sanitize_spoken_text(&descriptor.voice.spoken_name, 80);
    let field_label = humanize_identifier(&missing.name);
    let display_label = if field_label.is_empty() {
        missing.name.clone()
    } else {
        field_label
    };

    if missing.sensitive {
        let spoken_prompt = sanitize_spoken_text(
            &format!(
                "{spoken_name} needs a protected value for {display_label}. Please enter it in the secure field instead of saying it aloud."
            ),
            MAX_SPOKEN_UTTERANCE_LEN,
        );
        return SpokenParameterPrompt {
            entry_id: descriptor.id.clone(),
            spoken_name,
            field_name: missing.name.clone(),
            field_label: display_label,
            schema_type: missing.schema_type,
            protected_input: true,
            allow_voice_dictation: false,
            choices: Vec::new(),
            remaining_missing_count,
            spoken_prompt,
        };
    }

    let choices: Vec<String> = missing
        .enum_values
        .iter()
        .take(MAX_SPOKEN_ENUM_CHOICES)
        .filter_map(format_simple_json_value)
        .collect();

    let base_question = if let Some(custom) = &missing.spoken_prompt {
        sanitize_spoken_text(custom, MAX_SPOKEN_UTTERANCE_LEN)
    } else if !choices.is_empty() {
        let choice_text = join_spoken_list(&choices, MAX_SPOKEN_ENUM_CHOICES);
        format!("For {spoken_name}, which {display_label} should I use: {choice_text}?")
    } else if !missing.description.trim().is_empty() {
        let desc = sanitize_spoken_text(&missing.description, 120);
        format!("For {spoken_name}, what is the {display_label}? ({desc})")
    } else {
        format!("For {spoken_name}, what should I use for {display_label}?")
    };

    let spoken_prompt = sanitize_spoken_text(&base_question, MAX_SPOKEN_UTTERANCE_LEN);

    SpokenParameterPrompt {
        entry_id: descriptor.id.clone(),
        spoken_name,
        field_name: missing.name.clone(),
        field_label: display_label,
        schema_type: missing.schema_type,
        protected_input: false,
        allow_voice_dictation: true,
        choices,
        remaining_missing_count,
        spoken_prompt,
    }
}

/// Builds a concise spoken confirmation prompt with sensitive-field redaction.
pub fn build_confirmation_prompt(
    descriptor: &Descriptor,
    denial: &ScopeDenial,
    input: &Value,
) -> SpokenConfirmationPrompt {
    let spoken_name = sanitize_spoken_text(&descriptor.voice.spoken_name, 80);
    let scope_label = descriptor.scope.scope_level.spoken_label().to_owned();
    let risk_label = descriptor.scope.risk.spoken_label().to_owned();
    let required_capabilities: Vec<String> = descriptor
        .scope
        .required_capabilities
        .iter()
        .map(|cap| humanize_identifier(&cap.to_string()))
        .collect();

    let level = match &denial.reason {
        ScopeDenialReason::ElevatedConfirmationRequired => ConfirmationLevel::Elevated,
        ScopeDenialReason::ApprovalRequired {
            policy: ApprovalPolicy::ElevatedConfirmation,
        } => ConfirmationLevel::Elevated,
        ScopeDenialReason::ConsentExpired { .. }
        | ScopeDenialReason::ConsentNotYetValid { .. } => ConfirmationLevel::ReapproveExpired,
        ScopeDenialReason::ConsentVersionMismatch { .. }
        | ScopeDenialReason::ConsentHashMismatch { .. }
        | ScopeDenialReason::ConsentCapabilitiesInsufficient { .. } => {
            ConfirmationLevel::ReapproveChanged
        }
        _ => ConfirmationLevel::Standard,
    };

    let parameter_preview = redact_input_preview(&descriptor.input_schema, input);

    let lead = match level {
        ConfirmationLevel::Elevated => format!(
            "Elevated confirmation needed to run {spoken_name} ({risk_label} on {scope_label})."
        ),
        ConfirmationLevel::ReapproveExpired => format!(
            "Your previous approval for {spoken_name} expired. Confirm again to run it on {scope_label}."
        ),
        ConfirmationLevel::ReapproveChanged => format!(
            "{spoken_name} changed since it was last approved. Please review and confirm again before running on {scope_label}."
        ),
        ConfirmationLevel::Standard => {
            if let Some(custom) = &descriptor.voice.confirmation_phrase {
                ensure_sentence_end(&sanitize_spoken_text(custom, 160))
            } else {
                format!(
                    "Approval needed to run {spoken_name} ({risk_label} on {scope_label})."
                )
            }
        }
    };

    let mut parts = vec![lead];
    if !parameter_preview.is_empty() {
        let preview_items: Vec<String> = parameter_preview
            .iter()
            .take(MAX_CONFIRMATION_PREVIEW_ITEMS)
            .map(|p| format!("{} {}", p.label, p.value_preview))
            .collect();
        parts.push(format!("Using {}.", preview_items.join(", ")));
    }
    let cta = match level {
        ConfirmationLevel::Elevated => "Say confirm elevated action to continue, or cancel to decline.",
        _ => "Say approve to continue, or cancel to decline.",
    };
    parts.push(cta.to_owned());

    let spoken_prompt = sanitize_spoken_text(&parts.join(" "), MAX_SPOKEN_UTTERANCE_LEN);

    SpokenConfirmationPrompt {
        entry_id: descriptor.id.clone(),
        entry_version: descriptor.version.clone(),
        spoken_name,
        level,
        scope_label,
        risk_label,
        required_capabilities,
        parameter_preview,
        denial_reason: denial.reason.clone(),
        dismiss_declines: true,
        spoken_prompt,
    }
}

/// Builds a concise, redaction-safe preview of top-level input parameters.
///
/// Any field marked `sensitive` anywhere in the schema (top-level or nested) is
/// replaced with `"[protected]"` so secrets are never spoken or echoed.
pub fn redact_input_preview(schema: &Schema, input: &Value) -> Vec<ParameterPreviewEntry> {
    let Some(obj) = input.as_object() else {
        return Vec::new();
    };
    let sensitive_paths: BTreeSet<String> = schema.sensitive_field_paths().into_iter().collect();
    let mut entries = Vec::new();
    for (key, val) in obj {
        let prop_path = format!("$.{key}");
        let is_sensitive = sensitive_paths.contains("$")
            || sensitive_paths.contains(&prop_path)
            || sensitive_paths
                .iter()
                .any(|p| p.starts_with(&format!("{prop_path}.")) || p.starts_with(&format!("{prop_path}[")))
            || schema
                .properties
                .get(key)
                .is_some_and(schema_contains_sensitive);
        let label = humanize_identifier(key);
        let display_label = if label.is_empty() { key.clone() } else { label };
        let value_preview = if is_sensitive {
            "[protected]".to_owned()
        } else {
            format_preview_value(val)
        };
        entries.push(ParameterPreviewEntry {
            name: key.clone(),
            label: display_label,
            value_preview,
            redacted: is_sensitive,
        });
    }
    entries
}

fn schema_contains_sensitive(schema: &Schema) -> bool {
    if schema.sensitive {
        return true;
    }
    if schema.properties.values().any(schema_contains_sensitive) {
        return true;
    }
    schema
        .items
        .as_deref()
        .is_some_and(schema_contains_sensitive)
}

fn format_preview_value(value: &Value) -> String {
    match value {
        Value::Null => "none".to_owned(),
        Value::Bool(b) => if *b { "yes" } else { "no" }.to_owned(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => sanitize_spoken_text(s, 48),
        Value::Array(items) => format!("{} item(s)", items.len()),
        Value::Object(map) => format!("{} field(s)", map.len()),
    }
}

fn format_simple_json_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let cleaned = sanitize_spoken_text(s, 32);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "yes" } else { "no" }.to_owned()),
        _ => None,
    }
}

/// Formats a concise spoken explanation for input validation errors without echoing sensitive values.
pub fn format_validation_correction(
    descriptor: &Descriptor,
    errors: &[ValidationError],
) -> String {
    let spoken_name = sanitize_spoken_text(&descriptor.voice.spoken_name, 80);
    let Some(first) = errors.first() else {
        return sanitize_spoken_text(
            &format!("The inputs for {spoken_name} need correction before running."),
            MAX_SPOKEN_UTTERANCE_LEN,
        );
    };
    let sensitive_paths: BTreeSet<String> = descriptor
        .input_schema
        .sensitive_field_paths()
        .into_iter()
        .collect();
    let is_sensitive = sensitive_paths.contains(&first.path);
    let field = humanize_json_path(&first.path);
    let detail = match &first.kind {
        ValidationErrorKind::TypeMismatch { expected, .. } => {
            format!("{field} must be a {expected}")
        }
        ValidationErrorKind::MissingRequired { field: missing } => {
            format!("{} is required", humanize_identifier(missing))
        }
        ValidationErrorKind::UnknownProperty { field: unknown, .. } => {
            format!("{} is not a supported option", humanize_identifier(unknown))
        }
        ValidationErrorKind::EnumMismatch { allowed } => {
            if is_sensitive {
                format!("{field} is not an accepted protected value")
            } else {
                let choices: Vec<String> = allowed
                    .iter()
                    .take(MAX_SPOKEN_ENUM_CHOICES)
                    .filter_map(format_simple_json_value)
                    .collect();
                if choices.is_empty() {
                    format!("{field} is not one of the allowed choices")
                } else {
                    format!(
                        "{field} must be one of {}",
                        join_spoken_list(&choices, MAX_SPOKEN_ENUM_CHOICES)
                    )
                }
            }
        }
        ValidationErrorKind::StringTooShort { min, .. } => {
            format!("{field} must be at least {min} characters")
        }
        ValidationErrorKind::StringTooLong { max, .. } => {
            format!("{field} must be at most {max} characters")
        }
        ValidationErrorKind::NumberTooSmall { min, .. } => {
            format!("{field} must be at least {min}")
        }
        ValidationErrorKind::NumberTooLarge { max, .. } => {
            format!("{field} must be at most {max}")
        }
        ValidationErrorKind::ArrayTooShort { min, .. } => {
            format!("{field} needs at least {min} item(s)")
        }
        ValidationErrorKind::ArrayTooLong { max, .. } => {
            format!("{field} accepts at most {max} item(s)")
        }
        ValidationErrorKind::DepthExceeded { .. } => {
            "the input is too deeply nested".to_owned()
        }
    };
    let more = if errors.len() > 1 {
        format!(" ({} more input issue(s)).", errors.len() - 1)
    } else {
        ".".to_owned()
    };
    sanitize_spoken_text(
        &format!("I couldn't validate {spoken_name}: {detail}{more}"),
        MAX_SPOKEN_UTTERANCE_LEN,
    )
}

/// Formats a concise spoken denial notice for any [`ScopeDenial`].
pub fn format_scope_denial(
    descriptor: Option<&Descriptor>,
    denial: &ScopeDenial,
) -> SpokenDenialNotice {
    let spoken_name = descriptor
        .map(|d| sanitize_spoken_text(&d.voice.spoken_name, 80))
        .unwrap_or_else(|| {
            let h = humanize_identifier(&denial.target_id);
            if h.is_empty() {
                "that action".to_owned()
            } else {
                h
            }
        });

    let (reason_code, message, hint) = match &denial.reason {
        ScopeDenialReason::ExplicitlyDenied => (
            "explicitly_denied",
            format!("{spoken_name} is blocked in the current scope."),
            None,
        ),
        ScopeDenialReason::PolicyDenied => (
            "policy_denied",
            format!("{spoken_name} is disabled by policy."),
            None,
        ),
        ScopeDenialReason::PlatformIncompatible { .. } => (
            "platform_incompatible",
            format!("{spoken_name} is not available on this platform."),
            None,
        ),
        ScopeDenialReason::InternalSkillHidden => (
            "internal_hidden",
            format!("{spoken_name} is an internal skill and is hidden in this scope."),
            None,
        ),
        ScopeDenialReason::DelegationDisallowed => (
            "delegation_disallowed",
            format!("Delegated workers cannot run {spoken_name}."),
            Some("Run this from the primary session instead.".to_owned()),
        ),
        ScopeDenialReason::UntrustedContextDisallowed => (
            "untrusted_disallowed",
            format!("{spoken_name} cannot be triggered from untrusted input."),
            None,
        ),
        ScopeDenialReason::ToolsetDisabled { toolset } => (
            "toolset_disabled",
            format!(
                "{spoken_name} is unavailable because the {} toolset is disabled.",
                humanize_identifier(toolset)
            ),
            None,
        ),
        ScopeDenialReason::ToolsetNotEnabled { .. } => (
            "toolset_not_enabled",
            format!("{spoken_name} is not enabled in the active toolsets."),
            None,
        ),
        ScopeDenialReason::ScopeLevelNotAllowed { required } => (
            "scope_not_allowed",
            format!(
                "{spoken_name} requires access to {}, which is outside the active scope.",
                required.spoken_label()
            ),
            None,
        ),
        ScopeDenialReason::OriginNotAllowed { .. } => (
            "origin_not_allowed",
            format!("{spoken_name} is not allowed for the active workspace or origin."),
            None,
        ),
        ScopeDenialReason::MissingCapabilities { missing } => {
            let caps: Vec<String> = missing
                .iter()
                .map(|c| humanize_identifier(&c.to_string()))
                .collect();
            (
                "missing_capabilities",
                format!(
                    "{spoken_name} is missing permission for {}.",
                    join_spoken_list(&caps, 3)
                ),
                None,
            )
        }
        ScopeDenialReason::RiskLevelExceeded { required, .. } => (
            "risk_exceeded",
            format!(
                "{spoken_name} requires {} permission, above the current safety limit.",
                required.spoken_label()
            ),
            None,
        ),
        ScopeDenialReason::ApprovalRequired { .. } => (
            "approval_required",
            format!("{spoken_name} needs your approval before running."),
            Some("Review and approve to proceed.".to_owned()),
        ),
        ScopeDenialReason::ElevatedConfirmationRequired => (
            "elevated_confirmation_required",
            format!("{spoken_name} needs elevated confirmation before running."),
            Some("Confirm the elevated action explicitly to proceed.".to_owned()),
        ),
        ScopeDenialReason::ConsentExpired { .. }
        | ScopeDenialReason::ConsentNotYetValid { .. } => (
            "consent_expired",
            format!("Approval for {spoken_name} is no longer active."),
            Some("Review and approve again.".to_owned()),
        ),
        ScopeDenialReason::ConsentVersionMismatch { .. }
        | ScopeDenialReason::ConsentHashMismatch { .. }
        | ScopeDenialReason::ConsentCapabilitiesInsufficient { .. } => (
            "consent_stale",
            format!("{spoken_name} changed since approval was granted."),
            Some("Inspect the changes and approve again.".to_owned()),
        ),
    };

    SpokenDenialNotice {
        target: denial.target_id.clone(),
        spoken_name,
        reason_code: reason_code.to_owned(),
        spoken_message: sanitize_spoken_text(&message, MAX_SPOKEN_UTTERANCE_LEN),
        actionable_hint: hint,
    }
}

fn humanize_json_path(path: &str) -> String {
    let trimmed = path.trim_start_matches('$').trim_start_matches('.');
    if trimmed.is_empty() {
        "the input".to_owned()
    } else {
        humanize_identifier(trimmed)
    }
}
