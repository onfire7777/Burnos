use super::*;

const THRESHOLD: usize = 10_000;
/// The hard limit the threshold is 80% of.
const LIMIT: usize = 12_500;

/// One completed compaction, its first reading, `calls` more readings, then the next check.
fn cycle(watch: &mut RefillWatch, cleared_at: usize, calls: usize, due_at: usize) -> RefillGate {
    watch.note_compacted();
    watch.note_reading(cleared_at, THRESHOLD);
    for i in 0..calls {
        watch.note_reading(cleared_at + 100 * (i + 1), THRESHOLD);
    }
    watch.gate(due_at, THRESHOLD, LIMIT)
}

fn tripped_watch() -> RefillWatch {
    let mut watch = RefillWatch::default();
    for _ in 0..3 {
        cycle(&mut watch, 9_600, 1, 10_050);
    }
    assert!(watch.tripped());
    watch
}

#[test]
fn repeated_marginal_refills_pause_elective_compaction_and_warn_once() {
    let mut watch = RefillWatch::default();
    let verdicts: Vec<_> = (0..3)
        .map(|_| cycle(&mut watch, 9_600, 1, 10_050))
        .collect();

    assert_eq!(verdicts[..2], [RefillGate::Compact, RefillGate::Compact]);
    let RefillGate::Paused(Some(warning)) = &verdicts[2] else {
        panic!("third marginal refill must pause with a warning: {verdicts:?}");
    };
    assert!(warning.contains("/compress <topic>"), "{warning}");
    assert!(warning.contains("9,600"), "{warning}");
    assert!(warning.contains("10,000"), "{warning}");
    assert!(warning.contains("within 2 tool turn(s)"), "{warning}");
    // Every later blocked check re-reports the pause; the user hears it once.
    for _ in 0..3 {
        assert_eq!(
            watch.gate(10_200, THRESHOLD, LIMIT),
            RefillGate::Paused(None)
        );
    }
    // A compaction that buys real headroom re-enables automatic summaries.
    assert_eq!(cycle(&mut watch, 5_000, 1, 10_050), RefillGate::Compact);
    assert!(!watch.tripped());
    assert_eq!(watch.strikes(), 0);
    // A new pause warns once more.
    cycle(&mut watch, 9_600, 1, 10_050);
    cycle(&mut watch, 9_600, 1, 10_050);
    assert!(matches!(
        cycle(&mut watch, 9_600, 1, 10_050),
        RefillGate::Paused(Some(_))
    ));
    assert_eq!(
        watch.gate(10_200, THRESHOLD, LIMIT),
        RefillGate::Paused(None)
    );
}

#[test]
fn a_reading_exactly_at_the_threshold_clears_the_compaction() {
    let mut watch = RefillWatch::default();
    watch.note_compacted();
    watch.note_reading(THRESHOLD, THRESHOLD);
    // Cleared with no headroom left: the next crossing is a strike.
    watch.note_over_threshold(THRESHOLD + 1, THRESHOLD);
    assert_eq!(watch.strikes(), 1);
}

#[test]
fn a_step_of_exactly_a_quarter_of_the_threshold_is_large() {
    assert!(is_large_step(7_500, 10_000, THRESHOLD));
    assert!(!is_large_step(7_501, 10_000, THRESHOLD));
    assert!(
        !is_large_step(10_000, 9_000, THRESHOLD),
        "a shrinking context"
    );
    assert!(
        !is_large_step(0, 5, 0),
        "a zero threshold makes no step large"
    );
}

#[test]
fn a_paused_context_past_the_midpoint_or_the_hard_limit_still_compacts() {
    let mut watch = tripped_watch();
    // 11,250 is the midpoint between the 10,000 threshold and the 12,500 limit.
    assert!(matches!(
        watch.gate(11_250, THRESHOLD, LIMIT),
        RefillGate::Paused(_)
    ));
    assert_eq!(watch.gate(11_251, THRESHOLD, LIMIT), RefillGate::Compact);
    assert_eq!(watch.gate(LIMIT + 1, THRESHOLD, LIMIT), RefillGate::Compact);
    // Neither lifts the pause; only a compaction that pays off does.
    assert!(watch.tripped());
}

#[test]
fn a_slow_refill_lifts_the_pause_and_a_later_pause_warns_again() {
    let mut watch = tripped_watch();
    // Marginal, but it lasted 5 tool turns.
    assert_eq!(cycle(&mut watch, 9_600, 4, 10_050), RefillGate::Compact);
    assert!(!watch.tripped());
    assert_eq!(watch.strikes(), 0);
    cycle(&mut watch, 9_600, 1, 10_050);
    cycle(&mut watch, 9_600, 1, 10_050);
    assert!(matches!(
        cycle(&mut watch, 9_600, 1, 10_050),
        RefillGate::Paused(Some(_))
    ));
}

#[test]
fn one_large_new_attachment_does_not_trip_the_guard() {
    let mut watch = RefillWatch::default();
    cycle(&mut watch, 9_600, 1, 10_050);
    cycle(&mut watch, 9_600, 1, 10_050);
    // The third refill comes from a single 4K attachment on top of the cleared context.
    assert_eq!(cycle(&mut watch, 9_600, 0, 13_600), RefillGate::Compact);
    assert!(!watch.tripped());
    assert_eq!(watch.strikes(), 2);
}

#[test]
fn reset_lifts_the_pause() {
    let mut watch = tripped_watch();
    assert!(matches!(
        watch.gate(10_200, THRESHOLD, LIMIT),
        RefillGate::Paused(_)
    ));
    watch.reset();
    assert_eq!(watch, RefillWatch::default());
    assert_eq!(watch.gate(10_200, THRESHOLD, LIMIT), RefillGate::Compact);
}

#[test]
fn reading_first_large_input_stays_neutral_and_preserves_strikes() {
    let mut watch = RefillWatch::default();
    cycle(&mut watch, 9_600, 1, 10_050);
    cycle(&mut watch, 9_600, 1, 10_050);
    // The 4K jump is read before the check runs: neutral, neither a strike nor a reset.
    watch.note_compacted();
    watch.note_reading(9_600, THRESHOLD);
    watch.note_reading(13_600, THRESHOLD);
    assert_eq!(watch.gate(13_600, THRESHOLD, LIMIT), RefillGate::Compact);
    assert_eq!(watch.strikes(), 2);
    // The next marginal refill is the third real strike and trips.
    assert!(matches!(
        cycle(&mut watch, 9_600, 1, 10_050),
        RefillGate::Paused(Some(_))
    ));
}

#[test]
fn note_not_cleared_resets_untripped_strike_streak() {
    let mut watch = RefillWatch::default();
    for _ in 0..2 {
        cycle(&mut watch, 9_600, 1, 10_050);
    }
    assert_eq!(watch.strikes(), 2);
    watch.note_not_cleared();
    assert_eq!(watch.strikes(), 0);
    cycle(&mut watch, 9_600, 1, 10_050);
    assert!(!watch.tripped());
    assert_eq!(watch.strikes(), 1);
}

#[test]
fn a_compaction_that_never_clears_is_not_a_refill_strike() {
    let mut watch = RefillWatch::default();
    cycle(&mut watch, 9_600, 1, 10_050);
    // The first check after this compaction is still over the threshold.
    watch.note_compacted();
    assert_eq!(watch.gate(10_300, THRESHOLD, LIMIT), RefillGate::Compact);
    assert_eq!(watch.strikes(), 0);
    // A pause survives an ineffective pass.
    let mut tripped = tripped_watch();
    tripped.note_compacted();
    assert!(matches!(
        tripped.gate(10_300, THRESHOLD, LIMIT),
        RefillGate::Paused(_)
    ));
}

#[test]
fn slow_or_roomy_refills_reset_the_streak() {
    let mut watch = RefillWatch::default();
    cycle(&mut watch, 9_600, 1, 10_050);
    // Marginal, but it lasted 5 tool turns.
    assert_eq!(cycle(&mut watch, 9_600, 4, 10_050), RefillGate::Compact);
    assert_eq!(watch.strikes(), 0);
    cycle(&mut watch, 9_600, 3, 10_050);
    assert_eq!(watch.strikes(), 1, "4 tool turns is still rapid");
    // Rapid, but the compaction left real headroom.
    assert_eq!(cycle(&mut watch, 8_000, 1, 10_050), RefillGate::Compact);
    assert_eq!(watch.strikes(), 0);
}

#[test]
fn headroom_boundary_and_zero_threshold_are_not_marginal() {
    let mut watch = RefillWatch::default();
    // Exactly 10% headroom is not marginal.
    cycle(&mut watch, 9_000, 1, 10_050);
    assert_eq!(watch.strikes(), 0);
    cycle(&mut watch, 9_001, 1, 10_050);
    assert_eq!(watch.strikes(), 1);
    let mut zero = RefillWatch::default();
    zero.note_cleared(0, 0);
    zero.note_over_threshold(1, 0);
    assert_eq!(zero.strikes(), 0);
}

#[test]
fn checks_without_a_compaction_score_nothing() {
    let mut watch = RefillWatch::default();
    watch.note_reading(9_900, THRESHOLD);
    assert_eq!(watch.gate(10_050, THRESHOLD, LIMIT), RefillGate::Compact);
    assert_eq!(watch, RefillWatch::default());
}

#[test]
fn the_warning_carries_counts_only() {
    let watch = tripped_watch();
    assert_eq!(
        watch.warning(THRESHOLD),
        "Pausing automatic summaries: the last 3 each left ~9,600 of 10,000 chars in use and \
         refilled within 2 tool turn(s). Run /compress <topic> or /new."
    );
}

#[test]
fn a_pause_straight_after_the_verdict_counts_one_tool_turn() {
    let mut watch = RefillWatch::default();
    cycle(&mut watch, 9_600, 0, 10_050);
    cycle(&mut watch, 9_600, 0, 10_050);
    let RefillGate::Paused(Some(warning)) = cycle(&mut watch, 9_600, 0, 10_050) else {
        panic!("third marginal refill must pause with a warning");
    };
    assert!(warning.contains("within 1 tool turn(s)"), "{warning}");
}

#[test]
fn the_warning_fits_a_status_line_at_any_size() {
    // The CLI shows 199 characters of a status line; a trip needs at most 4 turns.
    let watch = RefillWatch {
        floor: usize::MAX,
        calls_at_trip: RAPID_REFILL_TURNS,
        ..RefillWatch::default()
    };
    let text = watch.warning(usize::MAX);
    assert!(text.starts_with("Pausing automatic summaries:"), "{text}");
    let chars = text.chars().count();
    assert!(chars <= 199, "{chars} chars: {text}");
}
