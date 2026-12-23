//! Local post-final repair for blank or whitespace-only transcripts.
//!
//! `src/voice.rs` drops blank final decodes silently and `src/app.rs` only
//! reports capture/queue drops (`Event::AudioDrop`). After a confirmed final
//! decode completes, this leaf offers at most a single local repeat hint for a
//! blank or whitespace-only final when the listening turn is explicitly open,
//! awake, addressed, and outside blocking flows (overlap, mute/off, dictation,
//! review, or protected input).
//!
//! Invariants:
//! - Never invents transcript text, runs an alternate decode, pads audio,
//!   estimates confidence, or grants command authority.
//! - Passes valid non-blank final transcripts through byte-identical.
//! - Keys decisions by `(input_generation, utterance)`, suppresses duplicate,
//!   stale, and repeated hints, and expires active hints on reset.
#![forbid(unsafe_code)]

/// Identifies one decoded utterance within an input generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TurnKey {
    pub input_generation: u64,
    pub utterance: u64,
}

impl TurnKey {
    pub const fn new(input_generation: u64, utterance: u64) -> Self {
        Self {
            input_generation,
            utterance,
        }
    }
}

/// Distinguishes speculative preview decodes from confirmed final decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeStage {
    /// Speculative preview before endpointing completes. Never emits a final
    /// transcript or repeat hint and never consumes the utterance key.
    Preview,
    /// Confirmed final decode after endpointing completes.
    Final {
        /// True when the final decode reused a matching preview result.
        reused_preview: bool,
    },
}

impl DecodeStage {
    pub const FINAL_FRESH: Self = Self::Final {
        reused_preview: false,
    };
    pub const FINAL_REUSED: Self = Self::Final {
        reused_preview: true,
    };
}

/// Whether wake-word or addressing requirements are satisfied for this turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Addressing {
    /// Wake-word or addressing requirement is not satisfied.
    #[default]
    Unmet,
    /// No wake word is required, or this turn is explicitly addressed.
    Satisfied,
}

/// Snapshot of the listening turn state when a decode completes.
///
/// Defaults fail closed so callers must explicitly mark a turn as open, awake,
/// and addressed before a blank final can produce a local repeat hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TurnContext {
    pub turn_open: bool,
    pub awake: bool,
    pub addressing: Addressing,
    pub muted: bool,
    pub input_off: bool,
    pub overlap: bool,
    pub dictating: bool,
    pub review_active: bool,
    pub protected_flow: bool,
}

impl TurnContext {
    /// Explicitly open, awake, addressed listening turn with no blocking flows.
    pub const fn open_awake() -> Self {
        Self {
            turn_open: true,
            awake: true,
            addressing: Addressing::Satisfied,
            muted: false,
            input_off: false,
            overlap: false,
            dictating: false,
            review_active: false,
            protected_flow: false,
        }
    }

    /// Returns `None` when a blank final may produce a local repeat hint, or
    /// the blocking suppression reason otherwise.
    pub const fn blank_hint_blocker(&self) -> Option<SuppressionReason> {
        if self.input_off {
            return Some(SuppressionReason::InputOff);
        }
        if self.muted {
            return Some(SuppressionReason::Muted);
        }
        if self.overlap {
            return Some(SuppressionReason::Overlap);
        }
        if self.protected_flow {
            return Some(SuppressionReason::ProtectedFlow);
        }
        if self.review_active {
            return Some(SuppressionReason::ReviewActive);
        }
        if self.dictating {
            return Some(SuppressionReason::DictationActive);
        }
        if !self.turn_open {
            return Some(SuppressionReason::TurnClosed);
        }
        if !self.awake {
            return Some(SuppressionReason::NotAwake);
        }
        if matches!(self.addressing, Addressing::Unmet) {
            return Some(SuppressionReason::UnmetAddressing);
        }
        None
    }
}

/// Structured reason a local repeat hint was offered.
///
/// Carries a reason only — never synthesized transcript text or command intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintReason {
    /// Confirmed final decode produced an empty string (`""`).
    EmptyFinal,
    /// Confirmed final decode produced whitespace characters only.
    WhitespaceFinal,
}

/// Single local, non-authoritative repeat hint keyed by generation and utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepeatHint {
    pub key: TurnKey,
    pub reason: HintReason,
}

impl RepeatHint {
    /// Repeat hints are strictly local UI/listening cues and never confer
    /// command, confirmation, or dictation authority.
    pub const fn has_command_authority(&self) -> bool {
        false
    }
}

/// Reason a decode produced neither a transcript nor a repeat hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuppressionReason {
    PreviewOnly,
    StaleGeneration,
    DuplicateUtterance,
    StaleUtterance,
    RepeatSuppressed,
    InputOff,
    Muted,
    Overlap,
    ProtectedFlow,
    ReviewActive,
    DictationActive,
    TurnClosed,
    NotAwake,
    UnmetAddressing,
}

/// Result of evaluating a decode against blank-final repair rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FinalOutcome {
    /// Non-blank final transcript passed through byte-identical.
    Transcript(String),
    /// Single local repeat hint for a blank/whitespace final in an eligible turn.
    RepeatHint(RepeatHint),
    /// Suppressed case: produces neither transcript nor repeat hint.
    Suppressed(SuppressionReason),
}

impl FinalOutcome {
    /// Returns the valid transcript bytes unchanged, or `None` for hints and
    /// suppressed cases.
    pub fn transcript(&self) -> Option<&str> {
        match self {
            Self::Transcript(text) => Some(text.as_str()),
            Self::RepeatHint(_) | Self::Suppressed(_) => None,
        }
    }

    /// Returns the local repeat hint when offered, or `None` otherwise.
    pub const fn hint(&self) -> Option<RepeatHint> {
        match self {
            Self::RepeatHint(hint) => Some(*hint),
            Self::Transcript(_) | Self::Suppressed(_) => None,
        }
    }

    /// Returns the suppression reason when suppressed.
    pub const fn suppression(&self) -> Option<SuppressionReason> {
        match self {
            Self::Suppressed(reason) => Some(*reason),
            Self::Transcript(_) | Self::RepeatHint(_) => None,
        }
    }

    /// True when the outcome produces neither transcript nor repeat hint.
    pub const fn produces_nothing(&self) -> bool {
        matches!(self, Self::Suppressed(_))
    }
}

/// Stateful per-pipeline tracker for post-final blank-transcript repeat hints.
#[derive(Debug, Clone, Default)]
pub struct FinalRepair {
    active_generation: u64,
    last_final_utterance: Option<u64>,
    active_hint: Option<RepeatHint>,
    hint_suppressed: bool,
}

impl FinalRepair {
    /// Creates a tracker pinned to `initial_generation`.
    pub const fn new(initial_generation: u64) -> Self {
        Self {
            active_generation: initial_generation,
            last_final_utterance: None,
            active_hint: None,
            hint_suppressed: false,
        }
    }

    /// Current active input generation.
    pub const fn active_generation(&self) -> u64 {
        self.active_generation
    }

    /// Currently active (unexpired) repeat hint, if any.
    pub const fn active_hint(&self) -> Option<RepeatHint> {
        self.active_hint
    }

    /// Returns `true` iff `key` matches the currently active, unexpired hint.
    pub fn is_hint_active(&self, key: TurnKey) -> bool {
        self.active_hint.is_some_and(|hint| hint.key == key)
    }

    /// Resets hint state for a new input generation and expires any active hint.
    ///
    /// Monotonic guard: a stale `next_generation < active_generation` is
    /// ignored and returns `false` so old resets cannot rewind state.
    /// Calling `reset` with the current generation expires the active hint and
    /// clears repeat suppression while preserving duplicate-utterance tracking.
    pub fn reset(&mut self, next_generation: u64) -> bool {
        if next_generation < self.active_generation {
            return false;
        }
        if next_generation > self.active_generation {
            self.active_generation = next_generation;
            self.last_final_utterance = None;
        }
        self.active_hint = None;
        self.hint_suppressed = false;
        true
    }

    /// Advances to the next input generation, expiring prior state.
    pub fn advance_generation(&mut self) -> u64 {
        let next = self.active_generation.saturating_add(1);
        let _ = self.reset(next);
        self.active_generation
    }

    /// Expires any active repeat hint and clears repeat suppression within the
    /// current generation (e.g., on turn close, wake sleep, or audio drop)
    /// without allowing previously finalized utterance keys to replay.
    pub fn expire(&mut self) {
        self.active_hint = None;
        self.hint_suppressed = false;
    }

    /// Evaluates a decode result for `key` at `stage` under `context`.
    ///
    /// - Previews never produce output and never consume utterance keys.
    /// - Stale generations and duplicate/stale utterances produce nothing.
    /// - Valid non-blank finals are returned byte-identical.
    /// - Blank/whitespace finals produce at most one `RepeatHint` when
    ///   `context` is an explicitly open, awake, addressed, unblocked turn.
    pub fn evaluate(
        &mut self,
        key: TurnKey,
        stage: DecodeStage,
        context: TurnContext,
        text: String,
    ) -> FinalOutcome {
        if key.input_generation != self.active_generation {
            return FinalOutcome::Suppressed(SuppressionReason::StaleGeneration);
        }
        if matches!(stage, DecodeStage::Preview) {
            return FinalOutcome::Suppressed(SuppressionReason::PreviewOnly);
        }
        if let Some(last) = self.last_final_utterance {
            if key.utterance == last {
                return FinalOutcome::Suppressed(SuppressionReason::DuplicateUtterance);
            }
            if key.utterance < last {
                return FinalOutcome::Suppressed(SuppressionReason::StaleUtterance);
            }
        }
        self.last_final_utterance = Some(key.utterance);

        if !text.trim().is_empty() {
            self.active_hint = None;
            if context.blank_hint_blocker().is_none() {
                self.hint_suppressed = false;
            }
            return FinalOutcome::Transcript(text);
        }

        if let Some(blocker) = context.blank_hint_blocker() {
            self.active_hint = None;
            return FinalOutcome::Suppressed(blocker);
        }
        if self.hint_suppressed {
            return FinalOutcome::Suppressed(SuppressionReason::RepeatSuppressed);
        }

        let reason = if text.is_empty() {
            HintReason::EmptyFinal
        } else {
            HintReason::WhitespaceFinal
        };
        let hint = RepeatHint { key, reason };
        self.active_hint = Some(hint);
        self.hint_suppressed = true;
        FinalOutcome::RepeatHint(hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_whitespace_finals_offer_single_local_hint_with_reason_only() {
        let mut repair = FinalRepair::new(1);
        let key = TurnKey::new(1, 0);

        // Synthetic empty final (e.g., blank replay of a short command).
        let outcome = repair.evaluate(
            key,
            DecodeStage::FINAL_FRESH,
            TurnContext::open_awake(),
            String::new(),
        );
        let hint = outcome.hint().expect("empty final should emit repeat hint");
        assert_eq!(hint.key, key);
        assert_eq!(hint.reason, HintReason::EmptyFinal);
        assert!(!hint.has_command_authority());
        assert_eq!(outcome.transcript(), None);
        assert!(!outcome.produces_nothing());
        assert!(repair.is_hint_active(key));

        // Reset to a new generation and verify whitespace-only final distinction.
        assert!(repair.reset(2));
        assert!(!repair.is_hint_active(key));
        assert_eq!(repair.active_hint(), None);

        for ws in [" ", "   \t\r\n  ", "\u{00A0}\u{2003}\u{3000}"] {
            let generation = repair.advance_generation();
            let ws_key = TurnKey::new(generation, 1);
            let out = repair.evaluate(
                ws_key,
                DecodeStage::FINAL_FRESH,
                TurnContext::open_awake(),
                ws.to_string(),
            );
            assert_eq!(
                out,
                FinalOutcome::RepeatHint(RepeatHint {
                    key: ws_key,
                    reason: HintReason::WhitespaceFinal,
                })
            );
            assert_eq!(out.transcript(), None);
        }
    }

    #[test]
    fn duplicate_utterance_and_consecutive_blank_repeats_are_suppressed() {
        let mut repair = FinalRepair::new(4);
        let open = TurnContext::open_awake();

        // First blank emits a single hint.
        let k0 = TurnKey::new(4, 0);
        let first = repair.evaluate(k0, DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            first.hint(),
            Some(RepeatHint {
                key: k0,
                reason: HintReason::EmptyFinal,
            })
        );

        // Exact duplicate key produces nothing.
        let dup = repair.evaluate(k0, DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(dup, FinalOutcome::Suppressed(SuppressionReason::DuplicateUtterance));
        assert!(dup.produces_nothing());
        assert_eq!(dup.hint(), None);
        assert_eq!(dup.transcript(), None);

        // Consecutive new blank utterance in the same turn is repeat-suppressed.
        let k1 = TurnKey::new(4, 1);
        let repeat = repair.evaluate(k1, DecodeStage::FINAL_FRESH, open, "   ".into());
        assert_eq!(
            repeat,
            FinalOutcome::Suppressed(SuppressionReason::RepeatSuppressed)
        );
        assert!(repeat.produces_nothing());
        assert!(repair.is_hint_active(k0));

        // Duplicate of a valid utterance also produces nothing.
        let k2 = TurnKey::new(4, 2);
        let valid = repair.evaluate(k2, DecodeStage::FINAL_FRESH, open, "Open settings.".into());
        assert_eq!(valid.transcript(), Some("Open settings."));

        let dup_valid = repair.evaluate(k2, DecodeStage::FINAL_FRESH, open, "Open settings.".into());
        assert_eq!(
            dup_valid,
            FinalOutcome::Suppressed(SuppressionReason::DuplicateUtterance)
        );
        assert!(dup_valid.produces_nothing());
    }

    #[test]
    fn stale_generation_stale_utterance_and_reset_expiration() {
        let mut repair = FinalRepair::new(10);
        let open = TurnContext::open_awake();

        let k5 = TurnKey::new(10, 5);
        assert_eq!(
            repair
                .evaluate(k5, DecodeStage::FINAL_FRESH, open, String::new())
                .hint(),
            Some(RepeatHint {
                key: k5,
                reason: HintReason::EmptyFinal,
            })
        );
        assert!(repair.is_hint_active(k5));

        // Earlier utterance in the same generation is stale.
        let earlier = repair.evaluate(TurnKey::new(10, 4), DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            earlier,
            FinalOutcome::Suppressed(SuppressionReason::StaleUtterance)
        );
        assert!(earlier.produces_nothing());

        let earlier_valid = repair.evaluate(
            TurnKey::new(10, 3),
            DecodeStage::FINAL_FRESH,
            open,
            "Show status".into(),
        );
        assert_eq!(
            earlier_valid,
            FinalOutcome::Suppressed(SuppressionReason::StaleUtterance)
        );

        // Future unmatched generation is rejected.
        let future = repair.evaluate(TurnKey::new(11, 0), DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            future,
            FinalOutcome::Suppressed(SuppressionReason::StaleGeneration)
        );

        // Reset advances generation, expires previous hint, and rejects old gen.
        assert!(repair.reset(11));
        assert!(!repair.is_hint_active(k5));
        assert_eq!(repair.active_hint(), None);

        // Stale reset cannot rewind generation.
        assert!(!repair.reset(10));
        assert_eq!(repair.active_generation(), 11);

        let stale_blank = repair.evaluate(TurnKey::new(10, 6), DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            stale_blank,
            FinalOutcome::Suppressed(SuppressionReason::StaleGeneration)
        );
        let stale_text = repair.evaluate(
            TurnKey::new(10, 7),
            DecodeStage::FINAL_FRESH,
            open,
            "Open settings.".into(),
        );
        assert_eq!(
            stale_text,
            FinalOutcome::Suppressed(SuppressionReason::StaleGeneration)
        );

        // Fresh generation can issue a new hint starting from utterance 0 again.
        let fresh_key = TurnKey::new(11, 0);
        let fresh = repair.evaluate(fresh_key, DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            fresh.hint(),
            Some(RepeatHint {
                key: fresh_key,
                reason: HintReason::EmptyFinal,
            })
        );

        // Soft expire clears active hint and repeat suppression, but keeps
        // duplicate-utterance protection within the same generation.
        repair.expire();
        assert!(!repair.is_hint_active(fresh_key));
        assert_eq!(
            repair.evaluate(fresh_key, DecodeStage::FINAL_FRESH, open, String::new()),
            FinalOutcome::Suppressed(SuppressionReason::DuplicateUtterance)
        );
        let next_key = TurnKey::new(11, 1);
        assert_eq!(
            repair
                .evaluate(next_key, DecodeStage::FINAL_FRESH, open, " \n".into())
                .hint(),
            Some(RepeatHint {
                key: next_key,
                reason: HintReason::WhitespaceFinal,
            })
        );
    }

    #[test]
    fn success_then_blank_rearms_single_hint_without_inventing_text() {
        let mut repair = FinalRepair::new(1);
        let open = TurnContext::open_awake();

        // Successful turn followed by a new blank utterance offers one hint.
        let ok1 = repair.evaluate(
            TurnKey::new(1, 1),
            DecodeStage::FINAL_FRESH,
            open,
            "Check the build.".into(),
        );
        assert_eq!(ok1, FinalOutcome::Transcript("Check the build.".into()));

        // Duplicate blank on the already-succeeded utterance key is suppressed.
        let dup_after_ok = repair.evaluate(
            TurnKey::new(1, 1),
            DecodeStage::FINAL_FRESH,
            open,
            String::new(),
        );
        assert_eq!(
            dup_after_ok,
            FinalOutcome::Suppressed(SuppressionReason::DuplicateUtterance)
        );

        // Next utterance is blank -> gets a single hint with reason only.
        let k2 = TurnKey::new(1, 2);
        let blank2 = repair.evaluate(k2, DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            blank2,
            FinalOutcome::RepeatHint(RepeatHint {
                key: k2,
                reason: HintReason::EmptyFinal,
            })
        );
        assert_eq!(blank2.transcript(), None);

        // Consecutive blank is suppressed.
        let blank3 = repair.evaluate(TurnKey::new(1, 3), DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            blank3,
            FinalOutcome::Suppressed(SuppressionReason::RepeatSuppressed)
        );

        // Valid text during overlap passes through byte-identical but does not
        // re-arm repeat hints for an open listening turn.
        let mut overlap_ctx = open;
        overlap_ctx.overlap = true;
        let barged = repair.evaluate(
            TurnKey::new(1, 4),
            DecodeStage::FINAL_FRESH,
            overlap_ctx,
            "Stop talking.".into(),
        );
        assert_eq!(barged, FinalOutcome::Transcript("Stop talking.".into()));
        let still_suppressed =
            repair.evaluate(TurnKey::new(1, 5), DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            still_suppressed,
            FinalOutcome::Suppressed(SuppressionReason::RepeatSuppressed)
        );

        // A valid open-turn transcript re-arms the single repeat hint.
        let ok6 = repair.evaluate(
            TurnKey::new(1, 6),
            DecodeStage::FINAL_FRESH,
            open,
            "Open settings.".into(),
        );
        assert_eq!(ok6, FinalOutcome::Transcript("Open settings.".into()));
        assert_eq!(repair.active_hint(), None);

        let k7 = TurnKey::new(1, 7);
        let blank7 = repair.evaluate(k7, DecodeStage::FINAL_FRESH, open, "\t".into());
        assert_eq!(
            blank7,
            FinalOutcome::RepeatHint(RepeatHint {
                key: k7,
                reason: HintReason::WhitespaceFinal,
            })
        );
        let blank8 = repair.evaluate(TurnKey::new(1, 8), DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            blank8,
            FinalOutcome::Suppressed(SuppressionReason::RepeatSuppressed)
        );
    }

    #[test]
    fn preview_to_final_transitions_never_poison_or_invent_text() {
        let mut repair = FinalRepair::new(3);
        let open = TurnContext::open_awake();

        // 1. Blank preview produces nothing and does not consume key (3, 1).
        let k1 = TurnKey::new(3, 1);
        let p1 = repair.evaluate(k1, DecodeStage::Preview, open, String::new());
        assert_eq!(p1, FinalOutcome::Suppressed(SuppressionReason::PreviewOnly));
        assert!(p1.produces_nothing());

        // Matching final (fresh) blank on (3, 1) emits the hint.
        let f1 = repair.evaluate(k1, DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            f1,
            FinalOutcome::RepeatHint(RepeatHint {
                key: k1,
                reason: HintReason::EmptyFinal,
            })
        );

        // Late preview for an already-finalized key produces nothing and does
        // not clear the active hint.
        let late_p1 = repair.evaluate(k1, DecodeStage::Preview, open, "Open".into());
        assert_eq!(
            late_p1,
            FinalOutcome::Suppressed(SuppressionReason::PreviewOnly)
        );
        assert!(repair.is_hint_active(k1));

        // 2. Non-blank preview followed by blank final must NOT invent/promote
        //    preview text; after reset it emits a hint with reason only.
        assert!(repair.reset(4));
        let k2 = TurnKey::new(4, 1);
        let p2 = repair.evaluate(k2, DecodeStage::Preview, open, "Open settings".into());
        assert_eq!(p2, FinalOutcome::Suppressed(SuppressionReason::PreviewOnly));

        let f2 = repair.evaluate(k2, DecodeStage::FINAL_FRESH, open, String::new());
        assert_eq!(
            f2,
            FinalOutcome::RepeatHint(RepeatHint {
                key: k2,
                reason: HintReason::EmptyFinal,
            })
        );
        assert_eq!(f2.transcript(), None);

        // 3. Blank preview followed by valid final returns byte-identical text.
        let k3 = TurnKey::new(4, 2);
        let p3 = repair.evaluate(k3, DecodeStage::Preview, open, "  ".into());
        assert_eq!(p3, FinalOutcome::Suppressed(SuppressionReason::PreviewOnly));

        let f3 = repair.evaluate(
            k3,
            DecodeStage::FINAL_FRESH,
            open,
            "  Open settings.  ".into(),
        );
        assert_eq!(f3, FinalOutcome::Transcript("  Open settings.  ".into()));

        // 4. Final that reused a cached blank preview still offers one hint.
        let k4 = TurnKey::new(4, 3);
        let f4 = repair.evaluate(k4, DecodeStage::FINAL_REUSED, open, " ".into());
        assert_eq!(
            f4,
            FinalOutcome::RepeatHint(RepeatHint {
                key: k4,
                reason: HintReason::WhitespaceFinal,
            })
        );

        // 5. Final that reused a cached non-blank preview stays byte-identical.
        let k5 = TurnKey::new(4, 4);
        let f5 = repair.evaluate(k5, DecodeStage::FINAL_REUSED, open, "Show voices".into());
        assert_eq!(f5, FinalOutcome::Transcript("Show voices".into()));
    }

    #[test]
    fn blocked_contexts_suppress_blank_hints_and_preserve_valid_text() {
        let cases: [(&str, TurnContext, SuppressionReason, &str); 9] = [
            (
                "overlap",
                TurnContext {
                    overlap: true,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::Overlap,
                "Stop talking.",
            ),
            (
                "muted",
                TurnContext {
                    muted: true,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::Muted,
                "unmute",
            ),
            (
                "input_off",
                TurnContext {
                    input_off: true,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::InputOff,
                "unmute",
            ),
            (
                "unmet_addressing",
                TurnContext {
                    addressing: Addressing::Unmet,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::UnmetAddressing,
                "Hey BurnOS, show voices",
            ),
            (
                "not_awake",
                TurnContext {
                    awake: false,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::NotAwake,
                "Hey BurnOS",
            ),
            (
                "turn_closed",
                TurnContext {
                    turn_open: false,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::TurnClosed,
                "Show status",
            ),
            (
                "dictation",
                TurnContext {
                    dictating: true,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::DictationActive,
                "  Literal line one.\nLine two.  ",
            ),
            (
                "review",
                TurnContext {
                    review_active: true,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::ReviewActive,
                "confirm blue green",
            ),
            (
                "protected_flow",
                TurnContext {
                    protected_flow: true,
                    ..TurnContext::open_awake()
                },
                SuppressionReason::ProtectedFlow,
                "cancel",
            ),
        ];

        for (idx, (label, ctx, expected_reason, sample_valid)) in cases.into_iter().enumerate() {
            let generation = (idx as u64) + 1;
            let mut repair = FinalRepair::new(generation);

            // Blank final produces nothing under blocked context.
            let blank = repair.evaluate(
                TurnKey::new(generation, 1),
                DecodeStage::FINAL_FRESH,
                ctx,
                String::new(),
            );
            assert_eq!(
                blank,
                FinalOutcome::Suppressed(expected_reason),
                "case {label} blank final"
            );
            assert!(blank.produces_nothing(), "case {label}");
            assert_eq!(blank.hint(), None, "case {label}");
            assert_eq!(blank.transcript(), None, "case {label}");
            assert_eq!(repair.active_hint(), None, "case {label}");

            // Valid non-blank text remains byte-identical.
            let valid = repair.evaluate(
                TurnKey::new(generation, 2),
                DecodeStage::FINAL_FRESH,
                ctx,
                sample_valid.to_string(),
            );
            assert_eq!(
                valid,
                FinalOutcome::Transcript(sample_valid.to_string()),
                "case {label} valid text"
            );
            assert_eq!(
                valid.transcript().map(str::as_bytes),
                Some(sample_valid.as_bytes()),
                "case {label} byte-identical"
            );

            // A blocked blank final must not have consumed the single-hint budget
            // once the turn returns to an open, awake, unblocked state.
            let later_key = TurnKey::new(generation, 3);
            let later = repair.evaluate(
                later_key,
                DecodeStage::FINAL_FRESH,
                TurnContext::open_awake(),
                String::new(),
            );
            assert_eq!(
                later,
                FinalOutcome::RepeatHint(RepeatHint {
                    key: later_key,
                    reason: HintReason::EmptyFinal,
                }),
                "case {label} later open turn"
            );
        }

        // Default TurnContext fails closed.
        let mut repair = FinalRepair::default();
        let default_blank = repair.evaluate(
            TurnKey::new(0, 0),
            DecodeStage::FINAL_FRESH,
            TurnContext::default(),
            String::new(),
        );
        assert!(default_blank.produces_nothing());
        assert_eq!(default_blank.hint(), None);
    }

    #[test]
    fn valid_text_is_strictly_byte_identical() {
        let mut repair = FinalRepair::new(1);
        let open = TurnContext::open_awake();
        let samples = [
            "Open settings.",
            "  leading and trailing spaces  ",
            "\tTabbed\ttext\nwith\r\nnewlines",
            "“Smart quotes” — café — 日本語 — blue-green",
            ".",
            "0",
            "   a",
            "a   ",
        ];

        for (i, sample) in samples.into_iter().enumerate() {
            let out = repair.evaluate(
                TurnKey::new(1, i as u64),
                DecodeStage::FINAL_FRESH,
                open,
                sample.to_string(),
            );
            assert_eq!(out.hint(), None);
            assert_eq!(out.suppression(), None);
            assert_eq!(out.transcript().map(str::as_bytes), Some(sample.as_bytes()));
        }
    }

    #[test]
    fn active_hint_clears_when_later_turn_enters_blocked_flow_and_handles_u64_max() {
        let mut repair = FinalRepair::new(u64::MAX);
        let open = TurnContext::open_awake();

        let k0 = TurnKey::new(u64::MAX, 0);
        assert_eq!(
            repair
                .evaluate(k0, DecodeStage::FINAL_FRESH, open, String::new())
                .hint(),
            Some(RepeatHint {
                key: k0,
                reason: HintReason::EmptyFinal,
            })
        );
        assert!(repair.is_hint_active(k0));

        // Entering a protected or review flow clears the prior active hint
        // without re-arming repeat suppression.
        let blocked = repair.evaluate(
            TurnKey::new(u64::MAX, 1),
            DecodeStage::FINAL_FRESH,
            TurnContext {
                protected_flow: true,
                ..open
            },
            String::new(),
        );
        assert_eq!(
            blocked,
            FinalOutcome::Suppressed(SuppressionReason::ProtectedFlow)
        );
        assert_eq!(repair.active_hint(), None);
        assert!(!repair.is_hint_active(k0));

        // Repeat suppression remains intact until success or reset/expire.
        let still_suppressed = repair.evaluate(
            TurnKey::new(u64::MAX, u64::MAX),
            DecodeStage::FINAL_FRESH,
            open,
            String::new(),
        );
        assert_eq!(
            still_suppressed,
            FinalOutcome::Suppressed(SuppressionReason::RepeatSuppressed)
        );

        // Advancing at u64::MAX saturates without panicking and expires state.
        assert_eq!(repair.advance_generation(), u64::MAX);
        assert_eq!(repair.active_hint(), None);
    }
}
