//! Utterance/intent-oriented lookup, negation rejection, and scope-aware
//! candidate disambiguation over [`ToolSkillRouter`].

use super::super::descriptor::{Descriptor, EntryId, EntryKind};
use super::super::router::{ResolveOutcome, ScopedCatalogMatch, ToolSkillRouter};
use super::super::scope::ScopeContext;
use super::super::store::ListQuery;
use super::metadata::{
    MAX_SPOKEN_UTTERANCE_LEN, VoiceEntryCard, humanize_identifier, sanitize_spoken_text,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Hard upper bound on candidates returned by voice discovery.
pub const HARD_MAX_VOICE_CANDIDATES: usize = 16;
/// Hard upper bound on options read aloud in a single disambiguation prompt.
pub const HARD_MAX_SPOKEN_OPTIONS: usize = 5;

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "can", "command", "could", "for", "help", "hey", "i", "in", "it", "me",
    "my", "now", "of", "on", "please", "run", "skill", "the", "this", "to", "tool", "use",
    "want", "with", "would", "you",
];

const LEADING_FILLERS: &[&str] = &[
    "please", "hey", "ok", "okay", "burnos", "can you", "could you", "would you", "help me",
    "i want to", "i need to", "go ahead and", "let's", "lets", "actually", "wait",
];

const NEGATION_LEAD_WORDS: &[&str] = &[
    "no",
    "nope",
    "nah",
    "not",
    "never",
    "nevermind",
    "stop",
    "skip",
    "cancel",
    "abort",
    "don't",
    "dont",
    "doesn't",
    "doesnt",
    "didn't",
    "didnt",
    "won't",
    "wont",
    "wouldn't",
    "wouldnt",
    "shouldn't",
    "shouldnt",
    "can't",
    "cant",
    "cannot",
];

const NEGATION_CLAUSE_WORDS: &[&str] = &[
    "not",
    "never",
    "nevermind",
    "don't",
    "dont",
    "doesn't",
    "doesnt",
    "didn't",
    "didnt",
    "won't",
    "wont",
    "wouldn't",
    "wouldnt",
    "shouldn't",
    "shouldnt",
    "can't",
    "cant",
    "cannot",
];

const NEGATION_BIGRAMS: &[(&str, &str)] = &[
    ("do", "not"),
    ("does", "not"),
    ("did", "not"),
    ("will", "not"),
    ("would", "not"),
    ("should", "not"),
    ("can", "not"),
    ("hold", "off"),
    ("never", "mind"),
    ("stop", "before"),
    ("no", "thanks"),
    ("no", "way"),
];

/// Bounded tuning parameters for voice-first lookup and disambiguation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceDiscoveryConfig {
    /// Maximum ranked candidates retained in discovery output (clamped to `1..=16`).
    pub max_candidates: usize,
    /// Maximum numbered options spoken aloud during disambiguation (clamped to `2..=5`).
    pub max_spoken_options: usize,
    /// Minimum score required for an entry to count as a match.
    pub min_match_score: u32,
    /// Minimum score for a single match to be considered a clear winner.
    pub clear_match_min_score: u32,
    /// Minimum score margin between `#1` and `#2` to avoid disambiguation when neither is a unique exact match.
    pub ambiguity_margin: u32,
}

impl Default for VoiceDiscoveryConfig {
    fn default() -> Self {
        Self {
            max_candidates: 5,
            max_spoken_options: 3,
            min_match_score: 25,
            clear_match_min_score: 60,
            ambiguity_margin: 25,
        }
    }
}

impl VoiceDiscoveryConfig {
    pub const fn clamped(self) -> Self {
        let max_candidates = if self.max_candidates == 0 {
            1
        } else if self.max_candidates > HARD_MAX_VOICE_CANDIDATES {
            HARD_MAX_VOICE_CANDIDATES
        } else {
            self.max_candidates
        };
        let max_spoken_options = if self.max_spoken_options < 2 {
            2
        } else if self.max_spoken_options > HARD_MAX_SPOKEN_OPTIONS {
            HARD_MAX_SPOKEN_OPTIONS
        } else {
            self.max_spoken_options
        };
        Self {
            max_candidates,
            max_spoken_options,
            min_match_score: self.min_match_score,
            clear_match_min_score: self.clear_match_min_score,
            ambiguity_margin: self.ambiguity_margin,
        }
    }
}

/// Utterance/intent query plus optional structural scope-safe filters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceLookupRequest {
    pub utterance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EntryKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default)]
    pub include_deprecated: bool,
}

impl VoiceLookupRequest {
    pub fn new(utterance: impl Into<String>) -> Self {
        Self {
            utterance: utterance.into(),
            ..Self::default()
        }
    }

    pub fn with_kind(mut self, kind: EntryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    pub fn with_toolset(mut self, toolset: impl Into<String>) -> Self {
        self.toolset = Some(toolset.into());
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tag = Some(tag.into().to_ascii_lowercase());
        self
    }

    pub fn with_category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    pub fn with_include_deprecated(mut self, include: bool) -> Self {
        self.include_deprecated = include;
        self
    }

    fn to_base_list_query(&self) -> ListQuery {
        ListQuery {
            kind: self.kind,
            toolset: self.toolset.clone(),
            tag: self.tag.clone(),
            category: self.category.clone(),
            text_query: None,
            include_deprecated: self.include_deprecated,
            limit: None,
        }
    }
}

/// Signals explaining why a candidate matched a spoken utterance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchReason {
    ExactId,
    ExactFormalAlias,
    ExactSpokenName,
    ExactSpokenAlias,
    SpokenNamePhrase,
    SpokenAliasPhrase,
    TriggerMatch,
    TagMatch,
    ToolsetMatch,
    TitleMatch,
    SearchHintMatch,
    SummaryOrDescriptionMatch,
}

/// Ranked scope-accessible candidate produced by voice discovery.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceCandidate {
    pub entry: VoiceEntryCard,
    pub descriptor: Descriptor,
    pub score: u32,
    pub exact_match: bool,
    pub match_reasons: Vec<MatchReason>,
}

/// Single numbered option presented to the user during spoken disambiguation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisambiguationOption {
    /// 1-indexed spoken option number.
    pub position: usize,
    pub entry_id: EntryId,
    pub spoken_name: String,
    pub spoken_hint: String,
    pub approval_required: bool,
}

/// Spoken disambiguation prompt with deterministic follow-up reply resolution.
///
/// Selecting an option resolves *which* tool or skill the user meant and never
/// grants execution consent (`HERMES.md`: "A choice is independent of action approval").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisambiguationPrompt {
    pub utterance: String,
    pub options: Vec<DisambiguationOption>,
    pub additional_matches: usize,
    pub spoken_prompt: String,
}

/// Outcome of resolving a user's spoken reply to a [`DisambiguationPrompt`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SelectionOutcome {
    Selected {
        position: usize,
        entry_id: EntryId,
        spoken_name: String,
    },
    Cancelled {
        spoken_message: String,
    },
    Unrecognized {
        spoken_reprompt: String,
    },
}

impl DisambiguationPrompt {
    /// Resolves a follow-up spoken reply ("first", "number 2", "last", the tool name,
    /// or "cancel") against the presented options without guessing.
    pub fn select_by_reply(&self, reply: &str) -> SelectionOutcome {
        let normalized = normalize_utterance(reply);
        if normalized.is_empty() {
            return SelectionOutcome::Unrecognized {
                spoken_reprompt: self.build_reprompt(),
            };
        }

        if is_cancellation_reply(&normalized) || is_negated_utterance(&normalized) {
            return SelectionOutcome::Cancelled {
                spoken_message: "Cancelled selection.".to_owned(),
            };
        }

        // 1. Exact match on entry ID or spoken name BEFORE heuristic ordinal extraction
        // so spoken names containing numbers/ordinals ("alpha terminal two") select the
        // named option rather than an unrelated positional index.
        let cleaned_reply = strip_leading_fillers(&normalized);
        let selection_target = strip_selection_verb(&cleaned_reply);
        let exact_matches: Vec<&DisambiguationOption> = self
            .options
            .iter()
            .filter(|opt| {
                let id_norm = normalize_utterance(opt.entry_id.as_str());
                let id_human = normalize_utterance(&humanize_identifier(opt.entry_id.as_str()));
                let name_norm = normalize_utterance(&opt.spoken_name);
                matches_exact_option(&normalized, &cleaned_reply, selection_target, &id_norm)
                    || matches_exact_option(&normalized, &cleaned_reply, selection_target, &id_human)
                    || matches_exact_option(&normalized, &cleaned_reply, selection_target, &name_norm)
            })
            .collect();
        if exact_matches.len() == 1 {
            let opt = exact_matches[0];
            return SelectionOutcome::Selected {
                position: opt.position,
                entry_id: opt.entry_id.clone(),
                spoken_name: opt.spoken_name.clone(),
            };
        }

        // 2. Explicit numeric or ordinal selection ("1", "option 2", "the first one", "last").
        if let Some(pos) = parse_ordinal_choice(&normalized, self.options.len()) {
            if let Some(opt) = self.options.iter().find(|o| o.position == pos) {
                return SelectionOutcome::Selected {
                    position: opt.position,
                    entry_id: opt.entry_id.clone(),
                    spoken_name: opt.spoken_name.clone(),
                };
            }
            return SelectionOutcome::Unrecognized {
                spoken_reprompt: sanitize_spoken_text(
                    &format!(
                        "There are only {} options. {}",
                        self.options.len(),
                        self.build_reprompt()
                    ),
                    MAX_SPOKEN_UTTERANCE_LEN,
                ),
            };
        }

        // 3. Unique token/phrase match across option spoken names and hints.
        let reply_tokens = meaningful_tokens(&cleaned_reply);
        if !reply_tokens.is_empty() {
            let mut scored: Vec<(u32, &DisambiguationOption)> = self
                .options
                .iter()
                .filter_map(|opt| {
                    let name_norm = normalize_utterance(&opt.spoken_name);
                    let hint_norm = normalize_utterance(&opt.spoken_hint);
                    let id_human = normalize_utterance(&humanize_identifier(opt.entry_id.as_str()));
                    let mut score = 0u32;
                    for tok in &reply_tokens {
                        if word_contains(&name_norm, tok) || word_contains(&id_human, tok) {
                            score += 40;
                        } else if word_contains(&hint_norm, tok) {
                            score += 15;
                        }
                    }
                    (score > 0).then_some((score, opt))
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.position.cmp(&b.1.position)));
            if scored.len() == 1 || (scored.len() > 1 && scored[0].0 > scored[1].0) {
                let opt = scored[0].1;
                return SelectionOutcome::Selected {
                    position: opt.position,
                    entry_id: opt.entry_id.clone(),
                    spoken_name: opt.spoken_name.clone(),
                };
            }
        }

        SelectionOutcome::Unrecognized {
            spoken_reprompt: self.build_reprompt(),
        }
    }

    fn build_reprompt(&self) -> String {
        let count = self.options.len();
        let names = self
            .options
            .iter()
            .map(|o| format!("{}, {}", o.position, o.spoken_name))
            .collect::<Vec<_>>()
            .join("; ");
        sanitize_spoken_text(
            &format!("Please choose a number from 1 to {count} ({names}), or say cancel."),
            MAX_SPOKEN_UTTERANCE_LEN,
        )
    }
}

/// Canonical outcome of scope-aware voice discovery for a spoken utterance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DiscoveryOutcome {
    /// Utterance was negated ("don't run ...", "never delete ..."); no tool selected.
    Negated {
        utterance: String,
        spoken_message: String,
    },
    /// No scope-accessible entry matched the utterance.
    NoMatch {
        query: String,
        available_in_scope: usize,
        spoken_message: String,
    },
    /// Exactly one unambiguous top candidate matched within the active scope.
    ClearMatch {
        candidate: Box<VoiceCandidate>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        alternatives: Vec<VoiceCandidate>,
        spoken_acknowledgement: String,
    },
    /// Multiple scope-accessible candidates matched closely and require user choice.
    Ambiguous {
        candidates: Vec<VoiceCandidate>,
        prompt: DisambiguationPrompt,
    },
}

/// Performs scope-aware voice-first discovery strictly through [`ToolSkillRouter`].
pub fn discover_for_voice(
    router: &dyn ToolSkillRouter,
    scope: &ScopeContext,
    request: &VoiceLookupRequest,
    config: VoiceDiscoveryConfig,
) -> DiscoveryOutcome {
    let config = config.clamped();
    let normalized = normalize_utterance(&request.utterance);
    if normalized.is_empty() {
        let base_catalog = router.discover(scope, &request.to_base_list_query());
        return DiscoveryOutcome::NoMatch {
            query: String::new(),
            available_in_scope: base_catalog.total_matched,
            spoken_message: if base_catalog.total_matched == 0 {
                "No tools or skills are available in this scope.".to_owned()
            } else {
                format!(
                    "Tell me what you'd like to do, or say 'what can I do here' to hear the {} available options.",
                    base_catalog.total_matched
                )
            },
        };
    }

    if is_negated_utterance(&normalized) {
        return DiscoveryOutcome::Negated {
            utterance: sanitize_spoken_text(&request.utterance, MAX_SPOKEN_UTTERANCE_LEN),
            spoken_message: "Okay, I won't run anything.".to_owned(),
        };
    }

    let intent_phrase = strip_leading_fillers(&normalized);
    let tokens = meaningful_tokens(&intent_phrase);
    let raw_tokens = split_tokens(&intent_phrase);
    let effective_tokens = if tokens.is_empty() {
        &raw_tokens
    } else {
        &tokens
    };

    // Gather scope-accessible candidates strictly through ToolSkillRouter::discover & resolve.
    let base_query = request.to_base_list_query();
    let catalog = router.discover(scope, &base_query);
    let available_in_scope = catalog.total_matched;

    let mut pool: BTreeMap<EntryId, ScopedCatalogMatch> = BTreeMap::new();
    for item in catalog.entries {
        pool.insert(item.descriptor.id.clone(), item);
    }

    // If the scope catalog was truncated by router limits, also query with text_query and
    // direct resolution so exact matches are never hidden by pagination ceilings.
    if catalog.truncated {
        let mut text_query = base_query.clone();
        text_query.text_query = Some(intent_phrase.clone());
        for item in router.discover(scope, &text_query).entries {
            pool.entry(item.descriptor.id.clone()).or_insert(item);
        }
    }
    for candidate_key in [&normalized, &intent_phrase] {
        if !candidate_key.is_empty()
            && let ResolveOutcome::Resolved {
                descriptor,
                approval_required,
            } = router.resolve(candidate_key, scope)
            && matches_structural_filters(router, &descriptor, request)
        {
            pool.entry(descriptor.id.clone())
                .or_insert(ScopedCatalogMatch {
                    descriptor,
                    approval_required,
                    match_score: 0,
                });
        }
    }

    let mut candidates: Vec<VoiceCandidate> = Vec::new();
    for item in pool.into_values() {
        let toolsets = router.registry().effective_toolsets_for(&item.descriptor);
        let (score, exact_match, reasons) = score_voice_candidate(
            &item.descriptor,
            &toolsets,
            &normalized,
            &intent_phrase,
            effective_tokens,
        );
        if score >= config.min_match_score || exact_match {
            let entry = VoiceEntryCard::from_descriptor(&item.descriptor, item.approval_required);
            candidates.push(VoiceCandidate {
                entry,
                descriptor: item.descriptor,
                score,
                exact_match,
                match_reasons: reasons,
            });
        }
    }

    // Strictly deterministic ranking: score DESC, exact_match DESC, canonical EntryId ASC.
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.exact_match.cmp(&a.exact_match))
            .then_with(|| a.descriptor.id.cmp(&b.descriptor.id))
    });
    candidates.truncate(config.max_candidates);

    if candidates.is_empty() {
        let query_display = sanitize_spoken_text(&request.utterance, 96);
        let spoken_message = if available_in_scope == 0 {
            format!("I couldn't find anything for \"{query_display}\"; no tools or skills are enabled in this scope.")
        } else {
            format!(
                "I couldn't find a matching tool or skill for \"{query_display}\" in this scope. Say 'what can I do here' to hear available options."
            )
        };
        return DiscoveryOutcome::NoMatch {
            query: query_display,
            available_in_scope,
            spoken_message: sanitize_spoken_text(&spoken_message, MAX_SPOKEN_UTTERANCE_LEN),
        };
    }

    let is_clear_winner = if candidates.len() == 1 {
        candidates[0].exact_match || candidates[0].score >= config.clear_match_min_score
    } else {
        let first = &candidates[0];
        let second = &candidates[1];
        let unique_exact = first.exact_match && !second.exact_match;
        let strong_margin = first.score >= config.clear_match_min_score
            && first.score.saturating_sub(second.score) >= config.ambiguity_margin;
        unique_exact || strong_margin
    };

    if is_clear_winner {
        let mut iter = candidates.into_iter();
        let winner = iter.next().unwrap();
        let alternatives: Vec<VoiceCandidate> = iter.collect();
        let spoken_acknowledgement = sanitize_spoken_text(
            &format!("Matched {}.", winner.entry.spoken_name),
            MAX_SPOKEN_UTTERANCE_LEN,
        );
        return DiscoveryOutcome::ClearMatch {
            candidate: Box::new(winner),
            alternatives,
            spoken_acknowledgement,
        };
    }

    // Ambiguous (or single low-confidence candidate that should be confirmed with the user).
    let shown_count = candidates.len().min(config.max_spoken_options);
    let options: Vec<DisambiguationOption> = candidates[..shown_count]
        .iter()
        .enumerate()
        .map(|(idx, cand)| DisambiguationOption {
            position: idx + 1,
            entry_id: cand.descriptor.id.clone(),
            spoken_name: cand.entry.spoken_name.clone(),
            spoken_hint: sanitize_spoken_text(cand.entry.disambiguation_text(), 72),
            approval_required: cand.entry.approval_required,
        })
        .collect();
    let additional_matches = candidates.len().saturating_sub(shown_count);
    let query_display = sanitize_spoken_text(&request.utterance, 64);

    let spoken_prompt = if options.len() == 1 {
        let only = &options[0];
        sanitize_spoken_text(
            &format!(
                "Did you mean {}, {}? Say 1 or yes to choose it, or cancel.",
                only.spoken_name, only.spoken_hint
            ),
            MAX_SPOKEN_UTTERANCE_LEN,
        )
    } else {
        let listed = options
            .iter()
            .map(|o| format!("{}, {} — {}", o.position, o.spoken_name, o.spoken_hint))
            .collect::<Vec<_>>()
            .join("; ");
        let extra = if additional_matches > 0 {
            format!(" ({additional_matches} more available)")
        } else {
            String::new()
        };
        sanitize_spoken_text(
            &format!(
                "I found {} matches for \"{query_display}\"{extra}: {listed}. Say the number or name, or say cancel.",
                options.len()
            ),
            MAX_SPOKEN_UTTERANCE_LEN * 2,
        )
    };

    DiscoveryOutcome::Ambiguous {
        candidates,
        prompt: DisambiguationPrompt {
            utterance: query_display,
            options,
            additional_matches,
            spoken_prompt,
        },
    }
}

fn matches_structural_filters(
    router: &dyn ToolSkillRouter,
    desc: &Descriptor,
    request: &VoiceLookupRequest,
) -> bool {
    if let Some(kind) = request.kind
        && desc.kind != kind
    {
        return false;
    }
    if desc.discovery.deprecated && !request.include_deprecated {
        return false;
    }
    if let Some(tag) = &request.tag
        && !desc
            .discovery
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case(tag))
    {
        return false;
    }
    if let Some(category) = &request.category
        && desc.discovery.category.as_deref() != Some(category.as_str())
    {
        return false;
    }
    if let Some(toolset) = &request.toolset {
        let effective = router.registry().effective_toolsets_for(desc);
        if !effective.contains(toolset) {
            return false;
        }
    }
    true
}

fn score_voice_candidate(
    desc: &Descriptor,
    effective_toolsets: &std::collections::BTreeSet<String>,
    normalized_full: &str,
    intent_phrase: &str,
    tokens: &[String],
) -> (u32, bool, Vec<MatchReason>) {
    let mut score = 0u32;
    let mut exact = false;
    let mut reasons = Vec::new();

    let id_raw = desc.id.as_str().to_ascii_lowercase();
    let id_human = normalize_utterance(&humanize_identifier(desc.id.as_str()));
    let spoken_name = normalize_utterance(&desc.voice.spoken_name);
    let title = normalize_utterance(&desc.discovery.title);
    let spoken_summary = normalize_utterance(&desc.voice.spoken_summary);
    let description = normalize_utterance(&desc.discovery.description);
    let search_hint = desc
        .discovery
        .search_hint
        .as_deref()
        .map(normalize_utterance)
        .unwrap_or_default();

    // 1. Exact ID / formal alias / spoken name / spoken alias matching.
    if matches_exact_phrase(normalized_full, intent_phrase, &id_raw)
        || matches_exact_phrase(normalized_full, intent_phrase, &id_human)
    {
        score = score.saturating_add(180);
        exact = true;
        push_reason(&mut reasons, MatchReason::ExactId);
    }

    if desc.discovery.aliases.iter().any(|a| {
        let norm = normalize_utterance(a);
        let human = normalize_utterance(&humanize_identifier(a));
        matches_exact_phrase(normalized_full, intent_phrase, &norm)
            || matches_exact_phrase(normalized_full, intent_phrase, &human)
    }) {
        score = score.saturating_add(160);
        exact = true;
        push_reason(&mut reasons, MatchReason::ExactFormalAlias);
    }

    if matches_exact_phrase(normalized_full, intent_phrase, &spoken_name) {
        score = score.saturating_add(170);
        exact = true;
        push_reason(&mut reasons, MatchReason::ExactSpokenName);
    } else if !spoken_name.is_empty() && phrase_contained(intent_phrase, &spoken_name) {
        score = score.saturating_add(110);
        push_reason(&mut reasons, MatchReason::SpokenNamePhrase);
    }

    let mut alias_exact = false;
    let mut alias_phrase = false;
    for alias in &desc.voice.spoken_aliases {
        let norm = normalize_utterance(alias);
        if norm.is_empty() {
            continue;
        }
        if matches_exact_phrase(normalized_full, intent_phrase, &norm) {
            alias_exact = true;
        } else if phrase_contained(intent_phrase, &norm) || phrase_contained(&norm, intent_phrase) {
            alias_phrase = true;
        }
    }
    if alias_exact {
        score = score.saturating_add(165);
        exact = true;
        push_reason(&mut reasons, MatchReason::ExactSpokenAlias);
    } else if alias_phrase {
        score = score.saturating_add(95);
        push_reason(&mut reasons, MatchReason::SpokenAliasPhrase);
    }

    // 2. Phrase match on Hermes/Universal triggers.
    for trigger in &desc.discovery.triggers {
        let norm = normalize_utterance(trigger);
        if !norm.is_empty()
            && (matches_exact_phrase(normalized_full, intent_phrase, &norm)
                || phrase_contained(intent_phrase, &norm)
                || phrase_contained(&norm, intent_phrase))
        {
            score = score.saturating_add(80);
            push_reason(&mut reasons, MatchReason::TriggerMatch);
            break;
        }
    }

    // 3. Token-level scoring across voice & discovery fields.
    let mut matched_tokens = 0usize;
    for tok in tokens {
        let mut tok_hit = false;
        if word_contains(&spoken_name, tok) || word_contains(&id_human, tok) {
            score = score.saturating_add(45);
            push_reason(&mut reasons, MatchReason::SpokenNamePhrase);
            tok_hit = true;
        }
        if desc
            .voice
            .spoken_aliases
            .iter()
            .any(|a| word_contains(&normalize_utterance(a), tok))
        {
            score = score.saturating_add(40);
            push_reason(&mut reasons, MatchReason::SpokenAliasPhrase);
            tok_hit = true;
        }
        if desc
            .discovery
            .triggers
            .iter()
            .any(|t| word_contains(&normalize_utterance(t), tok))
        {
            score = score.saturating_add(30);
            push_reason(&mut reasons, MatchReason::TriggerMatch);
            tok_hit = true;
        }
        if desc
            .discovery
            .tags
            .iter()
            .any(|t| t.eq_ignore_ascii_case(tok))
        {
            score = score.saturating_add(35);
            push_reason(&mut reasons, MatchReason::TagMatch);
            tok_hit = true;
        }
        if effective_toolsets
            .iter()
            .any(|ts| normalize_utterance(&humanize_identifier(ts)) == *tok || ts.eq_ignore_ascii_case(tok))
        {
            score = score.saturating_add(30);
            push_reason(&mut reasons, MatchReason::ToolsetMatch);
            tok_hit = true;
        }
        if word_contains(&title, tok) {
            score = score.saturating_add(20);
            push_reason(&mut reasons, MatchReason::TitleMatch);
            tok_hit = true;
        }
        if !search_hint.is_empty() && word_contains(&search_hint, tok) {
            score = score.saturating_add(20);
            push_reason(&mut reasons, MatchReason::SearchHintMatch);
            tok_hit = true;
        }
        if word_contains(&spoken_summary, tok) || word_contains(&description, tok) {
            score = score.saturating_add(12);
            push_reason(&mut reasons, MatchReason::SummaryOrDescriptionMatch);
            tok_hit = true;
        }
        if tok_hit {
            matched_tokens += 1;
        }
    }

    // Full token-coverage bonus when multi-word utterances match every intent keyword.
    if tokens.len() >= 2 && matched_tokens == tokens.len() {
        score = score.saturating_add(25);
    }

    (score, exact, reasons)
}

fn push_reason(reasons: &mut Vec<MatchReason>, reason: MatchReason) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn matches_exact_phrase(full: &str, stripped: &str, target: &str) -> bool {
    !target.is_empty() && (full == target || stripped == target)
}

fn phrase_contained(haystack: &str, needle: &str) -> bool {
    if haystack.is_empty() || needle.len() < 3 {
        return false;
    }
    let padded_h = format!(" {haystack} ");
    let padded_n = format!(" {needle} ");
    padded_h.contains(&padded_n)
}

fn word_contains(haystack: &str, token: &str) -> bool {
    haystack.split_whitespace().any(|w| w == token)
}

/// Normalizes a spoken transcript into lowercase space-separated words, preserving
/// apostrophes inside contractions (`don't`) and stripping leading `/` command syntax.
pub(crate) fn normalize_utterance(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('/');
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_space = true;
    for ch in trimmed.chars() {
        let c = match ch {
            '\u{2019}' | '\u{2018}' => '\'',
            c if c.is_alphanumeric() => c.to_ascii_lowercase(),
            '\'' => '\'',
            _ => ' ',
        };
        if c == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

/// Detects negated commands (`SOURCES.md` B05: reject negated commands),
/// including leading `"no ..."`, `"stop ..."`, and negation clauses such as
/// `"I don't want to ..."` or `"do not ..."`.
pub fn is_negated_utterance(input: &str) -> bool {
    let normalized = normalize_utterance(input);
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }

    // Strip only genuinely non-negating conversational politeness prefixes.
    // Never strip "no" — "no <action>" is an explicit negation.
    let mut start = 0usize;
    while start < words.len() {
        if matches!(
            words[start],
            "please" | "hey" | "actually" | "wait" | "ok" | "okay" | "burnos"
        ) {
            start += 1;
        } else {
            break;
        }
    }

    let rest = &words[start..];
    if let Some(&first) = rest.first()
        && NEGATION_LEAD_WORDS.contains(&first)
    {
        return true;
    }

    // Trailing standalone "no" or "stop" negates the utterance.
    if matches!(words.last().copied(), Some("no" | "stop")) {
        return true;
    }

    // Whole-word negation clauses anywhere in the utterance (e.g. "I don't want to write file").
    if words.iter().any(|w| NEGATION_CLAUSE_WORDS.contains(w)) {
        return true;
    }

    // Two-word negation phrases anywhere in the utterance (e.g. "stop before submitting").
    words
        .windows(2)
        .any(|pair| NEGATION_BIGRAMS.contains(&(pair[0], pair[1])))
}

fn is_cancellation_reply(normalized: &str) -> bool {
    matches!(
        normalized,
        "cancel"
            | "never mind"
            | "nevermind"
            | "none"
            | "neither"
            | "none of them"
            | "none of these"
            | "stop"
            | "hide"
            | "hide that"
            | "dismiss"
            | "forget it"
            | "no"
    )
}

fn strip_leading_fillers(normalized: &str) -> String {
    let mut s = normalized.trim();
    loop {
        let mut changed = false;
        for filler in LEADING_FILLERS {
            if let Some(rest) = s.strip_prefix(filler)
                && (rest.is_empty() || rest.starts_with(' '))
            {
                let next = rest.trim_start();
                if !next.is_empty() {
                    s = next;
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    s.to_owned()
}

fn split_tokens(normalized: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in normalized.split_whitespace() {
        let clean = tok.trim_matches('\'');
        if !clean.is_empty() && !out.iter().any(|t| t == clean) {
            out.push(clean.to_owned());
        }
    }
    out
}

fn meaningful_tokens(normalized: &str) -> Vec<String> {
    split_tokens(normalized)
        .into_iter()
        .filter(|tok| !STOP_WORDS.contains(&tok.as_str()))
        .collect()
}

fn strip_selection_verb(s: &str) -> &str {
    let trimmed = s.trim();
    for verb in ["choose ", "pick ", "select ", "use ", "run ", "open "] {
        if let Some(rest) = trimmed.strip_prefix(verb) {
            let next = rest.trim_start();
            if !next.is_empty() {
                return next;
            }
        }
    }
    trimmed
}

fn matches_exact_option(full: &str, cleaned: &str, selection_target: &str, candidate: &str) -> bool {
    !candidate.is_empty()
        && (full == candidate || cleaned == candidate || selection_target == candidate)
}

fn parse_ordinal_choice(normalized: &str, option_count: usize) -> Option<usize> {
    let cleaned = strip_leading_fillers(normalized);
    let trimmed = strip_selection_verb(&cleaned);
    if trimmed == "yes" && option_count == 1 {
        return Some(1);
    }
    if matches!(trimmed, "last" | "the last" | "the last one" | "last one") && option_count > 0 {
        return Some(option_count);
    }

    // Direct digit string ("1", "2", ...).
    if let Ok(n) = trimmed.parse::<usize>()
        && n >= 1
    {
        return Some(n);
    }

    // Only recognize explicit positional/ordinal choice phrases so arbitrary option
    // names containing number words (e.g. "alpha terminal two") are not misrouted.
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    match words.as_slice() {
        [ord] => word_to_ordinal(ord),
        ["the", ord] => word_to_ordinal(ord),
        [ord, "one" | "option" | "choice"] => word_to_ordinal(ord),
        ["the", ord, "one" | "option" | "choice"] => word_to_ordinal(ord),
        ["option" | "number" | "choice" | "item", ord] => word_to_ordinal(ord),
        ["the", "option" | "number" | "choice" | "item", ord] => word_to_ordinal(ord),
        _ => None,
    }
}

fn word_to_ordinal(word: &str) -> Option<usize> {
    if let Ok(n) = word.parse::<usize>()
        && n >= 1
    {
        return Some(n);
    }
    match word {
        "first" | "1st" | "one" => Some(1),
        "second" | "2nd" | "two" => Some(2),
        "third" | "3rd" | "three" => Some(3),
        "fourth" | "4th" | "four" => Some(4),
        "fifth" | "5th" | "five" => Some(5),
        _ => None,
    }
}
