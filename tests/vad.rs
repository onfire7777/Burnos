//! Headless replay. Model weights and synthetic speech stay outside git.
//! See rust/research/vad.md for paths, fixture provenance and measured limits.
use burnos::{Result, hash_file, speech, vad::VoiceDetector};
use std::{env, path::PathBuf};

fn path(key: &str) -> Result<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .ok_or_else(|| format!("Set {key}").into())
}

fn detector() -> Result<VoiceDetector> {
    VoiceDetector::load(&path("BURNOS_SILERO")?)
}

fn recordings() -> Result<(Vec<f32>, Vec<f32>)> {
    let root = path("BURNOS_LEGACY_FIXTURES")?;
    let note = root.join("kokoro-blue-notebook.wav");
    let stop = root.join("kokoro-prefixed-stop.wav");
    assert_eq!(
        hash_file(&note)?,
        "adfb5f0d2ececf3c6a9f6bc19f1eda5e7d423d1100535b129d207e29d69aa80a"
    );
    assert_eq!(
        hash_file(&stop)?,
        "ae5a19cc0c16ad9f73b175058d4656c71faa1f20f8d8c3ab89d9faa527b6d941"
    );
    Ok((speech::read(&note)?, speech::read(&stop)?))
}

fn replay(v: &mut VoiceDetector, input: &[f32], pause: u32, size: usize) -> Vec<(usize, Vec<f32>)> {
    v.reset();
    input
        .chunks(size)
        .enumerate()
        .filter_map(|(i, x)| v.push(x, 0.40, pause).map(|clip| ((i + 1) * size, clip)))
        .collect()
}

fn padded(pcm: &[f32], phase: usize, gain: f32) -> Vec<f32> {
    let mut input = vec![0.; 8000 + phase];
    input.extend(pcm.iter().map(|s| s * gain));
    input.resize(input.len() + 25_600, 0.);
    input
}

#[test]
fn missing_or_invalid_model_cannot_enable_listening() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    assert!(VoiceDetector::load(&manifest).is_err());
    assert!(VoiceDetector::load(&manifest.join("missing")).is_err());
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn scores_match_an_independent_scalar_evaluation_and_reset() -> Result<()> {
    let mut v = detector()?;
    let (_, stop) = recordings()?;
    // Row-major, untransposed scalar evaluation of the mac.15 graph. Both
    // transitions across the internal pause matter as much as peak speech.
    let expected = [
        (0, 0.00171512),
        (4, 0.06931259),
        (5, 0.5514941),
        (8, 0.9727375),
        (30, 0.9999101),
        (35, 0.3102303),
        (36, 0.02768578),
        (40, 0.7864838),
        (52, 0.9905968),
        (80, 0.7791175),
    ];
    for _ in 0..2 {
        v.reset();
        assert_eq!(v.probability(), 0.);
        for (i, frame) in stop.as_chunks::<512>().0.iter().enumerate() {
            v.push(frame, 0.40, 700);
            if let Some((_, p)) = expected.iter().find(|(n, _)| *n == i) {
                assert!(
                    (v.probability() - p).abs() < 0.0001,
                    "step {i} scored {}",
                    v.probability()
                );
            }
        }
        v.push(&stop[..123], 0.40, 700);
    }
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn irregular_callbacks_clipping_boundaries_and_invalid_samples() -> Result<()> {
    let mut v = detector()?;
    let (note, stop) = recordings()?;
    let mut input = padded(&note, 80, 3.);
    input.extend(padded(&stop, 160, 1.));
    let regular = replay(&mut v, &input, 700, 320);
    assert_eq!(regular.len(), 2);
    assert!(regular[0].1.iter().any(|s| s.abs() == 1.));
    assert!(regular[0].1.iter().all(|s| s.abs() <= 1.));
    for size in [37, 128, 511, 512, 1024, 1901] {
        let batched = replay(&mut v, &input, 700, size);
        assert_eq!(batched.len(), 2);
        for ((_, a), (_, b)) in regular.iter().zip(&batched) {
            assert!(a == b, "packet size {size} changed the audio");
        }
    }
    v.reset();
    assert!(v.push(&input, 0.40, 700).as_ref() == Some(&regular[0].1));
    assert!(v.push(&[], 0.40, 700).as_ref() == Some(&regular[1].1));
    assert!(v.push(&[], 0.40, 700).is_none());
    for invalid in [f32::NAN, f32::NEG_INFINITY, f32::INFINITY] {
        v.push(&note[..15_000], 0.40, 700);
        assert!(v.active());
        assert!(v.push(&[invalid], 0.40, 700).is_none());
        assert!(!v.active());
        assert_eq!(v.probability(), 0.);
        assert!(v.push(&[0.; 20_000], 0.40, 700).is_none());
    }
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn speech_and_short_stop_survive_gain_and_start_offsets() -> Result<()> {
    let mut v = detector()?;
    let (note, control) = recordings()?;
    let word = &control[19_100..26_100];
    for pcm in [note.as_slice(), control.as_slice(), word] {
        for gain in [1.0, 0.2, 0.05, 0.02, 0.01, 3.0] {
            for phase in (0..512).step_by(16) {
                let input = padded(pcm, phase, gain);
                let out = replay(&mut v, &input, 700, 320);
                let case = (pcm.len(), gain, phase);
                assert_eq!(out.len(), 1, "length, gain, phase {case:?}");
                let last = input.iter().rposition(|s| s.abs() > 0.005 * gain).unwrap();
                assert!(out[0].0 > last, "premature endpoint {case:?}");
                if gain < 1.0 {
                    let peak = |x: &[f32]| x.iter().map(|v| v.abs()).fold(0., f32::max);
                    assert!(peak(&out[0].1) <= peak(&input), "altered gain {case:?}");
                }
            }
        }
    }
    let input = padded(word, 0, 1.);
    let mut end = |pause| replay(&mut v, &input, pause, 320)[0].0;
    assert_eq!(end(1000) - end(700), 16 * 320);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO, BURNOS_LEGACY_FIXTURES and BURNOS_TEST_PACK"]
fn parakeet_recognizes_a_single_soft_stop_without_extra_words() -> Result<()> {
    let mut v = detector()?;
    let model = speech::load(&path("BURNOS_TEST_PACK")?)?;
    let (_, control) = recordings()?;
    for gain in [1.0, 0.01] {
        for phase in [0, 80, 160, 240] {
            let input = padded(&control[19_100..26_100], phase, gain);
            let out = replay(&mut v, &input, 700, 320);
            assert_eq!(out.len(), 1);
            let decoded = model.transcribe(&out[0].1)?.text;
            assert_eq!(
                burnos::tools::normal(&decoded),
                "stop",
                "gain {gain}, phase {phase}"
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO"]
fn quiet_and_loud_non_speech_do_not_trigger_capture() -> Result<()> {
    let mut v = detector()?;
    let mut seed = 0x12345678u32;
    for amplitude in [0.0001, 0.001, 0.003, 0.01, 0.1, 0.5] {
        for kind in ["white", "rumble", "tone", "bursts", "clicks"] {
            let mut noise = vec![0.; 16000 * 10];
            let mut last = 0.;
            for (i, x) in noise.iter_mut().enumerate() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let r = 2. * (seed as f32 / u32::MAX as f32) - 1.;
                last = 0.96 * last + r * 0.04;
                *x = amplitude
                    * match kind {
                        "white" => r,
                        "rumble" => last,
                        "tone" => (i as f32 * std::f32::consts::TAU * 440. / 16_000.).sin(),
                        "bursts" => {
                            if i % 2400 < 32 {
                                r
                            } else {
                                0.
                            }
                        }
                        _ => r * 0.01 + if i % 8111 == 0 { 1. } else { 0. },
                    };
            }
            noise.resize(noise.len() + 16_000, 0.);
            v.reset();
            for frame in noise.chunks(320) {
                assert!(v.push(frame, 0.40, 700).is_none(), "{kind} at {amplitude}");
                assert!(!v.active(), "{kind} at {amplitude}");
            }
        }
    }
    Ok(())
}

fn playback_trial(v: &mut VoiceDetector, mic: &[f32], playback: &[f32]) -> (usize, usize, usize) {
    v.reset();
    let (mut opens, mut segments, mut interrupts) = (0, 0, 0);
    for (i, frame) in mic.chunks(320).enumerate() {
        let at = i * 320;
        let peak = playback
            .get(at..)
            .unwrap_or_default()
            .iter()
            .take(320)
            .map(|x| x.abs())
            .fold(0., f32::max);
        let active = v.active();
        // Same 120 ms release as the output worker.
        v.playback(at < playback.len() + 1920, peak);
        segments += usize::from(v.push(frame, 0.40, 700).is_some());
        opens += usize::from(!active && v.active());
        interrupts += usize::from(v.take_interruption());
        assert!(!v.take_interruption());
    }
    (opens, segments, interrupts)
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn simulated_echo_is_rejected_but_a_near_interruption_is_reported_once() -> Result<()> {
    let mut v = detector()?;
    let (playback, control) = recordings()?;
    for gain in [0., 0.01, 0.03, 0.05, 0.075, 0.10, 0.20, 0.50] {
        // Microphone return 256 ms behind the output device.
        let mut mic = vec![0.; 4096];
        mic.extend(playback.iter().map(|s| s * gain));
        mic.resize(mic.len() + 18_000, 0.);
        for near in [false, true] {
            if near {
                for (dst, word) in mic[30_720..].iter_mut().zip(&control[19_100..26_100]) {
                    *dst += word;
                }
            }
            // At 20% and 50% return the word no longer clears the 8x margin.
            let expected = usize::from(near && gain <= 0.10);
            assert_eq!(
                playback_trial(&mut v, &mic, &playback),
                (expected, expected, expected),
                "gain {gain}, near {near}"
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn abruptly_stopped_output_does_not_reopen_but_a_quiet_reply_can() -> Result<()> {
    let mut v = detector()?;
    let (note, control) = recordings()?;
    for delay in [1920, 3072, 4096, 4320, 4608, 5120] {
        for clip in [&note, &control] {
            for cut in [
                18_000,
                23_000,
                29_000,
                33_000,
                35_000,
                39_000,
                43_000,
                clip.len(),
            ] {
                let playing = &clip[..cut];
                for gain in [0.005, 0.01, 0.03, 0.1, 0.2, 0.5] {
                    let mut mic = vec![0.; delay];
                    mic.extend(playing.iter().map(|s| s * gain));
                    mic.resize(mic.len() + 18_000, 0.);
                    assert_eq!(
                        playback_trial(&mut v, &mic, playing),
                        (0, 0, 0),
                        "echo reopened at delay {delay}, cut {cut}, gain {gain}"
                    );
                }
            }
        }
    }
    let playing = &note[..56_000];
    for delay in [1920, 4096, 5120] {
        for gain in [0., 0.01, 0.1, 0.2] {
            for near in [1., 0.3, 0.1] {
                for gap in [0, 640, 1920, 3200, 4000] {
                    let mut mic = vec![0.; delay];
                    mic.extend(playing.iter().map(|s| s * gain));
                    mic.resize(mic.len() + 30_000, 0.);
                    let onset = playing.len() + 1920 + gap;
                    for (dst, src) in mic[onset..].iter_mut().zip(&control[19_100..26_100]) {
                        *dst += src * near;
                    }
                    assert_eq!(
                        playback_trial(&mut v, &mic, playing),
                        (1, 1, 0),
                        "near {near}, delay {delay}, gain {gain}, gap {gap}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO, BURNOS_LEGACY_FIXTURES and BURNOS_TEST_PACK"]
fn simulated_tv_does_not_hold_or_replace_the_near_command() -> Result<()> {
    let mut v = detector()?;
    let (background, control) = recordings()?;
    let mut mixed: Vec<_> = background.iter().map(|s| s * 0.10).collect();
    for (dst, word) in mixed[30_720..].iter_mut().zip(&control[19_100..26_100]) {
        *dst += word;
    }
    mixed.resize(mixed.len() + 18_000, 0.);
    let out = replay(&mut v, &mixed, 700, 320);
    let (end, command) = out.first().expect("missed nearby command");
    assert!(*end < background.len(), "waited for TV to end");
    assert!(command.len() < 16_000, "kept too much background");
    let model = speech::load(&path("BURNOS_TEST_PACK")?)?;
    let decoded = model.transcribe(command)?.text;
    assert_eq!(burnos::tools::normal(&decoded), "stop");
    assert_eq!(out.len(), 1, "the same distant TV speech reopened a turn");
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES. Run alone in release mode"]
fn measure_streaming_step_latency() -> Result<()> {
    use std::time::Instant;
    let (note, control) = recordings()?;
    let start = Instant::now();
    let mut v = detector()?;
    let load = start.elapsed();
    let mut times = Vec::with_capacity(2040);
    for pcm in [note, control] {
        for _ in 0..10 {
            v.reset();
            for frame in pcm.as_chunks::<512>().0 {
                let t = Instant::now();
                std::hint::black_box(v.push(frame, 0.40, 700));
                times.push(t.elapsed());
                assert!(v.probability().is_finite());
            }
        }
    }
    times.sort_unstable();
    let n = times.len();
    assert_eq!(n, 2040);
    eprintln!(
        "Loaded in {load:?}. {n} steps. Median {:?}, p95 {:?}, p99 {:?}, max {:?}",
        times[n / 2],
        times[n * 95 / 100],
        times[n * 99 / 100],
        times[n - 1]
    );
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn preview_never_changes_final_pcm_or_ends_a_pause_early() -> Result<()> {
    let mut v = detector()?;
    let (note, command) = recordings()?;
    let mut hits = 0;
    let mut misses = 0;
    for pcm in [&note, &command] {
        for phase in [0, 80, 160, 240] {
            let input = padded(pcm, phase, 1.);
            let endpoint = replay(&mut v, &input, 700, 320);
            v.reset();
            let mut previews = vec![];
            let mut final_audio = vec![];
            for (i, frame) in input.chunks(320).enumerate() {
                if let Some(turn) = v.push(frame, 0.4, 700) {
                    if let Some((at, early)) = previews.last() {
                        assert!(*at < i);
                        if early == &turn {
                            hits += 1;
                        } else {
                            misses += 1;
                        }
                    }
                    final_audio.push(((i + 1) * 320, turn));
                    previews.clear();
                } else if let Some(early) = v.take_preview(700) {
                    previews.push((i, early));
                    assert!(v.take_preview(700).is_none());
                }
            }
            assert_eq!(final_audio, endpoint);
        }
    }
    eprintln!("unchanged early transcripts eligible {hits} changed {misses}");
    assert!(hits > 0);
    Ok(())
}
