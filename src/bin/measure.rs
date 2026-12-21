//! Repeatable local benchmarks. No microphone, provider calls or app actions.
use burnos::{
    Result,
    orb::{Orb, State},
    speech,
    tools::normal,
};
use std::{hint::black_box, path::Path, time::Instant};
fn summary(label: &str, mut us: Vec<u128>) {
    us.sort_unstable();
    let n = us.len();
    let q = |pct: usize| us[(n * pct).div_ceil(100) - 1];
    println!(
        "{label} n={n} p50={} p95={} p99={} max={} us",
        q(50),
        q(95),
        q(99),
        q(100)
    );
}
#[path = "measure/overlap.rs"]
mod overlap;

fn main() -> Result<()> {
    // SAFETY: First operation in main, before starting any workers.
    unsafe { burnos::brain::initialize_cpu() };
    if std::env::args().nth(1).as_deref() == Some("--overlap") {
        return overlap::measure();
    }
    for n in [210, 420] {
        for mode in ["idle", "listening", "working", "speaking"] {
            let state = State {
                mic: if mode == "listening" { 0.7 } else { 0. },
                working: mode == "working",
                speaking: mode == "speaking",
                voice: 0.9,
                ..State::default()
            };
            let mut orb = Orb::default();
            let mut times = vec![];
            for i in 0..180 {
                let t = Instant::now();
                orb.update(state, 0.016);
                black_box(orb.frame(n, false));
                if i >= 30 {
                    times.push(t.elapsed().as_micros())
                }
            }
            summary(&format!("{n}px {mode}"), times)
        }
    }
    let Some(model) = std::env::args().nth(1) else {
        return Ok(());
    };
    let mut samples = vec![];
    for name in ["slt", "kal16"] {
        let tts = speech::voice(name)?;
        let mut times = vec![];
        for text in [
            "Open settings",
            "Read that back",
            "Scroll down",
            "Start dictation",
            "Stop listening",
            "What time is it",
            "Open a terminal",
            "List files",
            "What are you working on",
            "Stop task one",
            "Switch to terminal two",
            "What can I say",
            "Say that again",
            "Turn the volume up",
            "Use local mode",
        ] {
            let t = Instant::now();
            let wav = tts.synthesize(&format!("{text}."));
            times.push(t.elapsed().as_micros());
            assert_eq!(wav.sample_rate, 16000);
            samples.push((
                name,
                text,
                wav.samples
                    .into_iter()
                    .map(|x| x as f32 / 32768.)
                    .collect::<Vec<_>>(),
            ));
        }
        summary(&format!("TTS {name}"), times);
    }
    for threads in std::env::args()
        .skip(2)
        .map(|s| s.parse::<usize>().expect("thread count"))
    {
        let t = Instant::now();
        let engine = telmo::Model::load(
            Path::new(&model),
            &telmo::Options {
                threads,
                ..Default::default()
            },
        )?;
        println!("threads={threads} load={} us", t.elapsed().as_micros());
        black_box(engine.transcribe(&samples[0].2)?);
        let mut times = vec![];
        let mut exact = 0;
        for (name, text, wav) in &samples {
            let t = Instant::now();
            let answer = engine.transcribe(wav)?.text;
            let us = t.elapsed().as_micros();
            times.push(us);
            let ok = normal(text) == normal(&answer);
            exact += usize::from(ok);
            println!("{threads}\t{name}\t{us}\t{ok}\t{text}\t{answer}");
        }
        summary(
            &format!(
                "Parakeet {threads} threads, exact {exact}/{}",
                samples.len()
            ),
            times,
        );
    }
    Ok(())
}
