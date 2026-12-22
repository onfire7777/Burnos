//! Voice-only setup and short answers through the same recording, wake gate
//! and router used by the orb. No microphone, speaker or live app actions.
use super::{Event, Source, Voice};
use crate::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness},
    speaker::Synth,
    store::fixture,
};
use std::{
    fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

#[test]
#[ignore = "requires BURNOS_MODELS with Kokoro, Silero, Parakeet and intent weights"]
fn named_setup_then_clock_arithmetic_and_short_memory() -> Result<()> {
    let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let dir = fixture();
    let mut h = Harness::open(
        &dir,
        dir.join("no-chat-model"),
        None,
        Desktop::new(Detached, true),
    )?;
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    let mut wave = synth.render("Hey BurnOS.", 6, 100)?;
    for (pause, request) in [
        (1700, "Only respond when I say your name."),
        // This request must not generate a reply or start an agent.
        (1450, "What time is it?"),
        (1450, "BurnOS, what time is it?"),
        (1450, "BurnOS, what is five plus three?"),
        (
            1450,
            "Hey BurnOS, remember the word maple for my next question.",
        ),
        (1450, "BurnOS, what was the word?"),
        (1450, "BurnOS, listen normally."),
        (1450, "What is two plus two?"),
    ] {
        let clip = synth.render(request, 6, 100)?;
        assert_eq!(wave.sample_rate, clip.sample_rate);
        wave.samples.resize(
            wave.samples.len() + wave.sample_rate as usize * pause / 1000,
            0,
        );
        wave.samples.extend(clip.samples);
    }
    drop(synth);
    let duration = Duration::from_secs_f64(wave.samples.len() as f64 / wave.sample_rate as f64);
    let path = dir.join("local-session.wav");
    flite_rs::write_wav(&wave, &mut fs::File::create_new(&path)?)?;

    let voice = Voice::start(root, h.profile(), false);
    h.voice_health = voice.health();
    let mut until = Instant::now() + Duration::from_secs(40);
    let mut turns = Vec::new();
    while Instant::now() < until {
        match voice.poll() {
            None => thread::sleep(Duration::from_millis(4)),
            Some(Event::Loaded(_)) => voice.connect(Source::Recording(path.clone())),
            Some(Event::Ready(_)) => until = Instant::now() + duration + Duration::from_secs(5),
            Some(Event::Heard {
                line,
                continuation,
                started,
                ended,
                decision,
                decode,
                reused,
                ..
            }) => {
                let clear = (!voice.input_pending()).then_some(started);
                let r =
                    h.receive_transcript(&line, decision.as_deref(), continuation, ended, clear);
                eprintln!(
                    "Recorded {line:?} -> {:?}, reply after endpoint {:.1?}, decode {decode:.1?}, preview {reused}",
                    r.text,
                    ended.elapsed()
                );
                turns.push((r, h.profile().require_name));
                voice.configure(h.profile(), h.dictating, h.awake);
            }
            Some(event) => panic!("Unexpected recording event {event:?}"),
        }
    }
    voice.close();
    let report = h.hear("Show voice diagnostics.");
    assert_eq!(report.card, Card::Voice, "{report:?}");
    assert!(report.text.contains("Skipped without name 1"), "{report:?}");
    assert!(report.text.contains("Last input to orb"), "{report:?}");
    assert!(!report.text.contains("maple"));
    let jobs = h.profile().jobs.len();
    let pending = h.has_pending();
    drop(h);
    fs::remove_dir_all(dir)?;
    assert_eq!(jobs, 0);
    assert!(!pending);
    assert_eq!(turns.len(), 8, "{turns:?}");
    assert!(turns[0].0.text.is_empty() && turns[0].0.spoken.is_empty());
    assert!(turns[1].1 && turns[1].0.card == Card::Settings);
    assert!(turns[2].0.text.contains(':') && !turns[2].0.spoken.is_empty());
    assert_eq!(turns[3].0.spoken, "That’s 8.");
    assert!(turns[4].0.spoken.to_lowercase().contains("maple"));
    assert_eq!(turns[5].0.spoken.to_lowercase(), "the word was “maple”.");
    assert!(!turns[6].1);
    assert_eq!(turns[7].0.spoken, "That’s 4.");
    Ok(())
}
