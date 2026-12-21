//! Simulated AX elements, actual wake gate, command router, review,
//! polling, foreground checks and Mac adapter. No desktop interaction.
use super::{Card, Harness, Reply};
use crate::{
    Result as BurnResult,
    desktop::{Button, Desktop},
    platform::{
        applications::{Outcome, Request, Running},
        ax::*,
    },
};
use AxAttr as A;
use AxAttrValue as V;
use std::sync::atomic::AtomicBool;
include!("../../../tests/support/ax.rs");

fn system(q: Request, _: &AtomicBool) -> BurnResult<Outcome> {
    assert!(matches!(q, Request::Foreground));
    Ok(Outcome::Front(Running {
        pid: PID,
        born: 10,
        label: "Calculator".into(),
        image: "/System/Applications/Calculator.app".into(),
    }))
}

const ASK: &str = "Hey BurnOS, use Calculator to enter 23 plus 19.";
const DISPLAY: u32 = 5;
fn run(f: impl FnOnce(&mut Harness, &Mock)) {
    let root = crate::store::fixture();
    let m = Mock::new();
    m.node(3, WIN, "AXGroup", "Buttons");
    m.node(4, WIN, "AXScrollArea", "Display");
    m.string(4, A::Identifier, "StandardInputView");
    m.node(DISPLAY, 4, "AXStaticText", "");
    m.string(DISPLAY, A::Value, "\u{200e}0");
    for (i, name) in ["Two", "Three", "Add", "One", "Nine", "Equals"]
        .into_iter()
        .enumerate()
    {
        let node = 10 + i as u32;
        m.node(node, 3, "AXButton", name);
        m.string(node, A::Identifier, name);
        m.actions(node, &["AXPress"]);
    }
    let mut h = Harness::open(
        &root,
        root.join("absent"),
        None,
        Desktop::new(m.native(), false).with_launcher(system),
    )
    .unwrap();
    h.hear("Only respond when I say your name");
    f(&mut h, &m);
    assert!(h.profile().jobs.is_empty());
    drop(h);
    std::fs::remove_dir_all(root).unwrap()
}

fn ask(h: &mut Harness, phrase: &str) -> String {
    let msg = h.hear(phrase);
    assert_eq!(msg.card, Card::Approval, "{msg:?}");
    assert!(
        msg.text.contains("23 plus 19") && msg.text.contains("Calculator"),
        "{msg:?}"
    );
    format!("BurnOS, {}", h.pending.as_ref().unwrap().words)
}

fn tick(h: &mut Harness, occupied: bool) -> BurnResult<Option<Reply>> {
    let at = h.calculation.as_ref().expect("pending plan").next;
    h.poll_calculation(at, occupied)
}

#[test]
fn calculator_interrupt_fresh_preview_then_confirm_and_read_42() {
    run(|h, m| {
        assert!(h.hear("Use Calculator to enter 23 plus 19").text.is_empty());
        let old = ask(h, ASK);
        m.no_writes();
        assert!(h.hear("No, no, no, stop").text.contains("Cancelled"));
        assert_eq!(h.hear(&old).card, Card::Error);
        assert!(!h.has_pending());
        let fresh = ask(
            h,
            "BurnOS, use Calculator to enter twenty-three, plus nineteen.",
        );
        assert_ne!(old, fresh);
        m.no_writes();
        let start = h.hear(&fresh);
        assert_eq!(start.card, Card::Desktop, "{start:?}");
        assert!(h.busy() && start.spoken.is_empty());
        assert!(tick(h, true).unwrap().is_none());
        m.no_writes();
        for (i, after) in ["2", "23", "23+", "23+1", "23+19", "42"].iter().enumerate() {
            assert!(tick(h, false).unwrap().is_none());
            assert_eq!(m.writes()[i], (10 + i as u32, "AXPress".into()));
            // Delayed read-back must never send the button again.
            assert!(tick(h, false).unwrap().is_none());
            assert_eq!(m.writes().len(), i + 1);
            m.string(DISPLAY, A::Value, after);
        }
        let finish = tick(h, false).unwrap().unwrap();
        assert_eq!(finish.spoken, "Calculator shows 42.");
        assert!(!h.busy());
        assert_eq!(h.hear(&fresh).card, Card::Error);
        assert_eq!(m.writes().len(), 6);
    });
}

#[test]
fn calculator_never_clears_a_value_or_reads_hidden_content() {
    run(|h, m| {
        m.string(DISPLAY, A::Value, "120");
        assert_eq!(h.hear(ASK).card, Card::Error);
        m.string(DISPLAY, A::Value, "0");
        m.put(4, A::ContainsProtectedContent, V::Bool(true));
        m.0.borrow_mut().reads.clear();
        assert_eq!(h.hear(ASK).card, Card::Error);
        assert!(!m.0.borrow().reads.contains(&(DISPLAY, A::Value)));
        m.put(4, A::ContainsProtectedContent, V::Bool(false));
        m.string(15, A::Identifier, "Unknown");
        assert_eq!(h.hear(ASK).card, Card::Error);
        m.no_writes();
    });
}

#[test]
fn calculator_drops_stale_windows_and_ambiguous_delivery() {
    for drift in 0..6 {
        run(|h, m| {
            let yes = ask(h, ASK);
            h.hear(&yes);
            match drift {
                0 => m.put(APP, A::FocusedWindow, V::Element(400)),
                1 => m.string(10, A::Identifier, "Three"),
                2 => m.0.borrow_mut().revoked = true,
                3 => m.put(3, A::Children, V::Elements(vec![])),
                4 => m.string(DISPLAY, A::Value, "9"),
                _ => m.0.borrow_mut().reject = Some(AxStatus::CannotComplete),
            }
            assert!(tick(h, false).is_err());
            assert!(h.poll().is_none());
            assert_eq!(m.writes().len(), usize::from(drift == 5));
            assert!(!h.busy());
        })
    }
}

#[test]
fn calculator_stops_before_another_press_on_interrupt_timeout_or_divergence() {
    for mode in 0..4 {
        run(|h, m| {
            let yes = ask(h, ASK);
            h.hear(&yes);
            assert!(tick(h, false).unwrap().is_none());
            m.string(DISPLAY, A::Value, "2");
            match mode {
                0 => {
                    assert!(h.hear("Stop!").text.contains("partial input"));
                }
                1 => {
                    let late = h.calculation.as_ref().unwrap().expiry;
                    assert!(h.poll_calculation(late, false).is_err());
                }
                2 => {
                    m.string(DISPLAY, A::Value, "5");
                    assert!(tick(h, false).is_err());
                }
                _ => {
                    h.hear("BurnOS, what time is it?");
                }
            }
            assert!(!h.busy());
            assert!(h.poll().is_none());
            assert_eq!(m.writes().len(), 1);
        })
    }
}

#[test]
fn calculator_lost_input_invalidates_review_and_stops_partial_entry() {
    run(|h, m| {
        let words = ask(h, ASK);
        let closed = h.input_gap();
        assert!(!h.has_pending());
        assert!(closed.text.contains("Review closed"));
        h.hear(&words);
        assert!(h.calculation.is_none());
        m.no_writes();

        let fresh = ask(h, ASK);
        assert_ne!(fresh, words);
        h.hear(&fresh);
        assert!(tick(h, false).unwrap().is_none());
        assert_eq!(m.writes().len(), 1);
        let stopped = h.input_gap();
        assert!(stopped.text.contains("partial input"));
        m.string(DISPLAY, A::Value, "2");
        assert!(h.calculation.is_none());
        assert!(h.poll().is_none());
        assert_eq!(m.writes().len(), 1);
    })
}

#[test]
fn calculator_approval_must_start_after_preview_with_no_later_speech_queued() {
    run(|h, m| {
        for queued in [false, true] {
            let pre_preview = std::time::Instant::now() - std::time::Duration::from_secs(1);
            let words = ask(h, ASK);
            let clear_start = (!queued).then_some(pre_preview);
            let rejected =
                h.receive_transcript(&words, None, false, std::time::Instant::now(), clear_start);
            assert_eq!(rejected.card, Card::Error, "{rejected:?}");
            assert!(rejected.text.contains("interrupted"));
            assert!(!h.has_pending());
            assert!(h.calculation.is_none());
            m.no_writes();
        }
    })
}
