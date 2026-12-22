//! Measures only the intent decision after recognition. The fixture never
//! executes predictions, opens an input device, or reads a user profile.
use super::Router;
use std::{hint::black_box, path::Path, time::Instant};

#[test]
#[ignore = "requires BURNOS_MODELS and an optimized build"]
fn warmed_voice_decisions_by_request() {
    let root = std::env::var("BURNOS_MODELS").unwrap();
    let router = Router::installed(Path::new(&root)).expect("intent encoder");
    let phrases = [
        ("time", "BurnOS, what time is it?"),
        ("addition", "Hey BurnOS, what is five plus three?"),
        (
            "temporary",
            "Hey BurnOS, remember the word maple for my next question.",
        ),
        ("settings", "BurnOS, open settings."),
        ("model", "Use agent model one."),
        ("app", "Open Discord."),
        ("task", "Can you get another agent to list the files?"),
        ("chat", "I've been thinking about telescopes lately."),
        ("stop", "No, no, no, stop."),
    ];
    const RUNS: usize = 21;
    let mut elapsed = [[0_u128; RUNS]; 9];
    let mut hit = [false; 9];
    // Rotate cases so the same request is not always first or last.
    for round in 0..=RUNS {
        for i in 0..phrases.len() {
            let k = (i + round) % phrases.len();
            let raw = black_box(phrases[k].1);
            let start = Instant::now();
            let used = black_box(router.speech(raw, None, true)).is_some();
            let ns = start.elapsed().as_nanos();
            if round > 0 {
                elapsed[k][round - 1] = ns;
                assert_eq!(used, hit[k]);
            } else {
                hit[k] = used;
            }
        }
    }
    for (k, (label, _)) in phrases.into_iter().enumerate() {
        elapsed[k].sort_unstable();
        eprintln!(
            "decision\t{label}\t{}\t{}\t{}\t{}",
            hit[k], elapsed[k][10], elapsed[k][19], elapsed[k][20]
        );
    }
    assert!(hit[5] && hit[6] && hit[7]);
    assert!(!hit[8]);
}
