//! Voice-friendly metadata builders, concise spoken entry cards, catalog
//! pagination, and sensitive-field text safety utilities.

use super::super::descriptor::{
    Descriptor, EntryId, EntryKind, MAX_ALIASES, MAX_SPOKEN_NAME_LEN, MAX_SPOKEN_SUMMARY_LEN,
    Version, VoiceMetadata,
};
use super::super::router::ScopedCatalogMatch;
use super::super::scope::ApprovalPolicy;
use serde::{Deserialize, Serialize};

/// Default upper UTF-8 byte bound for a single concise spoken utterance.
pub const MAX_SPOKEN_UTTERANCE_LEN: usize = 320;
/// Default number of catalog entries spoken per page ("What can I do here?").
pub const DEFAULT_CATALOG_PAGE_SIZE: usize = 4;
/// Hard ceiling on catalog entries spoken in a single page.
pub const MAX_CATALOG_PAGE_SIZE: usize = 8;

/// Sanitizes arbitrary text into concise, printable prose safe for speech output,
/// clipped cleanly at a UTF-8 character boundary within `max_bytes`.
pub fn sanitize_spoken_text(raw: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    let mut cleaned = String::with_capacity(raw.len().min(max_bytes));
    let mut prev_space = true;
    for ch in raw.chars() {
        let mapped = match ch {
            '\n' | '\r' | '\t' => ' ',
            '`' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(mapped);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    clip_utf8(trimmed, max_bytes)
}

/// Clips `text` to at most `max_bytes` UTF-8 bytes, appending `…` when truncated.
pub(crate) fn clip_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let ellipsis = '…';
    let ellipsis_len = ellipsis.len_utf8();
    if max_bytes <= ellipsis_len {
        let end = text.floor_char_boundary(max_bytes);
        return text[..end].to_owned();
    }
    let mut end = text.floor_char_boundary(max_bytes - ellipsis_len);
    // Prefer clipping on a word boundary when it does not discard too much text.
    if let Some(space_idx) = text[..end].rfind(' ')
        && space_idx >= end / 2
    {
        end = space_idx;
    }
    let prefix = text[..end].trim_end_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':'));
    format!("{prefix}{ellipsis}")
}

/// Converts a canonical ID, slash command, or snake/kebab identifier into natural
/// speakable words (users never need to say or hear "slash" or underscores).
pub fn humanize_identifier(raw: &str) -> String {
    let stripped = raw.trim().trim_start_matches('/');
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = true;
    for ch in stripped.chars() {
        if matches!(ch, '_' | '-' | ':' | '.' | '/') || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

/// Ensures a non-empty spoken sentence terminates cleanly with punctuation.
pub(crate) fn ensure_sentence_end(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.ends_with(['.', '?', '!', '…']) {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.")
    }
}

/// Ergonomic builder for constructing or enriching bounded [`VoiceMetadata`]
/// compatible with [`Descriptor::validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoiceMetadataBuilder {
    meta: VoiceMetadata,
}

impl VoiceMetadataBuilder {
    /// Starts from concise auto-derived defaults for an `EntryId` and description.
    pub fn for_entry(id: &EntryId, description: &str) -> Self {
        Self {
            meta: VoiceMetadata::from_id_and_description(id, description),
        }
    }

    /// Starts from an existing [`VoiceMetadata`] value to enrich or refine it.
    pub fn from_existing(meta: VoiceMetadata) -> Self {
        Self { meta }
    }

    /// Sets the concise spoken display name (sanitized and bounded to `MAX_SPOKEN_NAME_LEN`).
    pub fn spoken_name(mut self, name: impl AsRef<str>) -> Self {
        let cleaned = sanitize_spoken_text(name.as_ref(), MAX_SPOKEN_NAME_LEN);
        if !cleaned.is_empty() {
            self.meta.spoken_name = cleaned;
        }
        self
    }

    /// Sets the concise spoken summary (sanitized and bounded to `MAX_SPOKEN_SUMMARY_LEN`).
    pub fn spoken_summary(mut self, summary: impl AsRef<str>) -> Self {
        let cleaned = sanitize_spoken_text(summary.as_ref(), MAX_SPOKEN_SUMMARY_LEN);
        if !cleaned.is_empty() {
            self.meta.spoken_summary = cleaned;
        }
        self
    }

    /// Appends one voice-friendly spoken alias, deduplicating case-insensitively
    /// and enforcing `MAX_ALIASES` and `MAX_SPOKEN_NAME_LEN`.
    pub fn alias(mut self, alias: impl AsRef<str>) -> Self {
        let cleaned = sanitize_spoken_text(alias.as_ref(), MAX_SPOKEN_NAME_LEN);
        if cleaned.is_empty() || self.meta.spoken_aliases.len() >= MAX_ALIASES {
            return self;
        }
        if !self
            .meta
            .spoken_aliases
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&cleaned))
            && !self.meta.spoken_name.eq_ignore_ascii_case(&cleaned)
        {
            self.meta.spoken_aliases.push(cleaned);
        }
        self
    }

    /// Appends multiple voice-friendly spoken aliases.
    pub fn aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for alias in aliases {
            self = self.alias(alias);
        }
        self
    }

    /// Sets a custom spoken confirmation phrase used when approval is required.
    pub fn confirmation_phrase(mut self, phrase: impl AsRef<str>) -> Self {
        let cleaned = sanitize_spoken_text(phrase.as_ref(), MAX_SPOKEN_SUMMARY_LEN);
        self.meta.confirmation_phrase = if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        };
        self
    }

    /// Sets a short disambiguation hint read alongside the spoken name when multiple
    /// candidates match an utterance.
    pub fn disambiguation_hint(mut self, hint: impl AsRef<str>) -> Self {
        let cleaned = sanitize_spoken_text(hint.as_ref(), MAX_SPOKEN_SUMMARY_LEN);
        self.meta.disambiguation_hint = if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        };
        self
    }

    /// Finalizes the bounded [`VoiceMetadata`].
    pub fn build(self) -> VoiceMetadata {
        self.meta
    }
}

/// Concise voice-first presentation card derived from a scope-accessible [`Descriptor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceEntryCard {
    pub id: EntryId,
    pub version: Version,
    pub kind: EntryKind,
    pub spoken_name: String,
    pub spoken_summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spoken_aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disambiguation_hint: Option<String>,
    pub scope_label: String,
    pub risk_label: String,
    pub approval_required: bool,
    pub elevated_confirmation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_parameters: Vec<String>,
    #[serde(default)]
    pub has_sensitive_parameters: bool,
    #[serde(default)]
    pub has_scripts: bool,
    /// Single concise spoken blurb suitable for catalog readouts or acknowledgements.
    pub spoken_brief: String,
    /// Expanded concise spoken explanation for "describe" / "show details".
    pub spoken_details: String,
}

impl VoiceEntryCard {
    /// Builds a concise, voice-safe card from a [`Descriptor`] and whether
    /// execution currently requires host consent.
    pub fn from_descriptor(descriptor: &Descriptor, approval_required: bool) -> Self {
        let spoken_name = sanitize_spoken_text(&descriptor.voice.spoken_name, MAX_SPOKEN_NAME_LEN);
        let spoken_summary =
            sanitize_spoken_text(&descriptor.voice.spoken_summary, MAX_SPOKEN_SUMMARY_LEN);
        let spoken_aliases: Vec<String> = descriptor
            .voice
            .spoken_aliases
            .iter()
            .map(|a| sanitize_spoken_text(a, MAX_SPOKEN_NAME_LEN))
            .filter(|a| !a.is_empty())
            .collect();
        let disambiguation_hint = descriptor
            .voice
            .disambiguation_hint
            .as_deref()
            .map(|h| sanitize_spoken_text(h, MAX_SPOKEN_SUMMARY_LEN))
            .filter(|h| !h.is_empty());

        let kind_word = match descriptor.kind {
            EntryKind::Tool => "tool",
            EntryKind::Skill => "skill",
        };
        let scope_label = descriptor.scope.scope_level.spoken_label().to_owned();
        let risk_label = descriptor.scope.risk.spoken_label().to_owned();
        let elevated_confirmation =
            descriptor.scope.approval == ApprovalPolicy::ElevatedConfirmation;

        let required_parameters: Vec<String> = descriptor
            .input_schema
            .required
            .iter()
            .map(|name| humanize_identifier(name))
            .collect();
        let has_sensitive_parameters = !descriptor.input_schema.sensitive_field_paths().is_empty();
        let has_scripts = descriptor
            .skill
            .as_ref()
            .is_some_and(|bundle| bundle.has_scripts);

        let approval_tag = if elevated_confirmation {
            ", requires elevated approval"
        } else if approval_required {
            ", requires approval"
        } else {
            ""
        };
        let spoken_brief = sanitize_spoken_text(
            &format!(
                "{spoken_name} ({kind_word}{approval_tag}): {}",
                ensure_sentence_end(&spoken_summary)
            ),
            MAX_SPOKEN_UTTERANCE_LEN,
        );

        let mut detail_parts = vec![format!(
            "{spoken_name} is a {risk_label} {kind_word} for {scope_label}. {}",
            ensure_sentence_end(&spoken_summary)
        )];
        if !required_parameters.is_empty() {
            let params_list = join_spoken_list(&required_parameters, 4);
            detail_parts.push(format!("Required inputs: {params_list}."));
        }
        if has_sensitive_parameters {
            detail_parts.push("Protected credentials must be entered securely, not spoken.".to_owned());
        }
        if elevated_confirmation {
            detail_parts.push("Needs elevated confirmation before running.".to_owned());
        } else if approval_required {
            detail_parts.push("Needs your approval before running.".to_owned());
        }
        if has_scripts {
            detail_parts.push("Includes helper scripts in its skill bundle.".to_owned());
        }
        let spoken_details = sanitize_spoken_text(&detail_parts.join(" "), MAX_SPOKEN_UTTERANCE_LEN * 2);

        Self {
            id: descriptor.id.clone(),
            version: descriptor.version.clone(),
            kind: descriptor.kind,
            spoken_name,
            spoken_summary,
            spoken_aliases,
            disambiguation_hint,
            scope_label,
            risk_label,
            approval_required,
            elevated_confirmation,
            required_parameters,
            has_sensitive_parameters,
            has_scripts,
            spoken_brief,
            spoken_details,
        }
    }

    /// Short hint preferred during disambiguation readouts.
    pub fn disambiguation_text(&self) -> &str {
        self.disambiguation_hint
            .as_deref()
            .unwrap_or(&self.spoken_summary)
    }
}

/// Paginated, concise spoken catalog view for voice browsing ("What can I do here?").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpokenCatalogPage {
    pub items: Vec<VoiceEntryCard>,
    /// 1-indexed page number.
    pub page: usize,
    pub page_size: usize,
    pub total_matched: usize,
    pub has_more: bool,
    pub spoken_summary: String,
}

/// Formats a bounded, paginated spoken overview of scope-accessible entries.
pub fn format_spoken_catalog(
    matches: &[ScopedCatalogMatch],
    total_matched: usize,
    truncated_by_router: bool,
    page: usize,
    page_size: usize,
) -> SpokenCatalogPage {
    let effective_page = page.max(1);
    let effective_size = page_size.clamp(1, MAX_CATALOG_PAGE_SIZE);
    let start = (effective_page - 1).saturating_mul(effective_size);

    if matches.is_empty() || total_matched == 0 {
        return SpokenCatalogPage {
            items: Vec::new(),
            page: effective_page,
            page_size: effective_size,
            total_matched: 0,
            has_more: false,
            spoken_summary: "No matching tools or skills are available in this scope.".to_owned(),
        };
    }

    if start >= matches.len() {
        return SpokenCatalogPage {
            items: Vec::new(),
            page: effective_page,
            page_size: effective_size,
            total_matched,
            has_more: false,
            spoken_summary: "There are no more matching tools or skills on this page.".to_owned(),
        };
    }

    let end = (start + effective_size).min(matches.len());
    let items: Vec<VoiceEntryCard> = matches[start..end]
        .iter()
        .map(|m| VoiceEntryCard::from_descriptor(&m.descriptor, m.approval_required))
        .collect();
    let has_more = end < matches.len() || (truncated_by_router && end < total_matched);

    let listed = items
        .iter()
        .enumerate()
        .map(|(idx, card)| {
            let num = start + idx + 1;
            let short_hint = sanitize_spoken_text(card.disambiguation_text(), 64);
            format!("{num}, {} — {short_hint}", card.spoken_name)
        })
        .collect::<Vec<_>>()
        .join("; ");

    let header = if effective_page == 1 && !has_more {
        let noun = if total_matched == 1 {
            "option is"
        } else {
            "options are"
        };
        format!("{total_matched} {noun} available here:")
    } else {
        let shown_start = start + 1;
        let shown_end = start + items.len();
        format!("Showing {shown_start} to {shown_end} of {total_matched} available options:")
    };

    let footer = if has_more {
        "Say a name or number, or say read more."
    } else {
        "Say a name or number for details."
    };

    let spoken_summary = sanitize_spoken_text(
        &format!("{header} {listed}. {footer}"),
        MAX_SPOKEN_UTTERANCE_LEN * 2,
    );

    SpokenCatalogPage {
        items,
        page: effective_page,
        page_size: effective_size,
        total_matched,
        has_more,
        spoken_summary,
    }
}

/// Joins a short list of labels naturally for speech ("a, b, and c"), capping at `max_items`.
pub(crate) fn join_spoken_list(items: &[String], max_items: usize) -> String {
    if items.is_empty() {
        return String::new();
    }
    let cap = max_items.max(1);
    let shown = &items[..items.len().min(cap)];
    let remaining = items.len().saturating_sub(shown.len());
    let base = match shown {
        [only] => only.clone(),
        [a, b] if remaining == 0 => format!("{a} and {b}"),
        _ => {
            if remaining == 0 {
                let (last, head) = shown.split_last().unwrap();
                format!("{}, and {last}", head.join(", "))
            } else {
                shown.join(", ")
            }
        }
    };
    if remaining > 0 {
        format!("{base}, and {remaining} more")
    } else {
        base
    }
}
