//! Feed synthetic playback and microphone frames through the production
//! buffer. Never open an audio device or use a personal profile.
use super::{Buffer, Ears, Interruption, Piece, echo::Reference};
use crate::{Result, speaker::Synth, speech, store::Profile, tools::normal, vad::VoiceDetector};
use std::{path::PathBuf, time::Instant};

#[test]
fn stopped_clips_and_input_gaps_cannot_lend_the_next_clip_a_reference() {
    use super::echo::Canceller;
    let reference = Reference::default();
    let mut filter = Canceller::default();
    let clip = reference.start(vec![0.2; 16000]);
    let id = reference.sequence();
    drop(clip);
    let _second = reference.start(vec![0.1; 16000]);
    let mut piece = [0.; 320];
    assert!(!filter.clean(&mut piece, id, &reference));
    let current = reference.sequence();
    assert!(filter.clean(&mut piece, current, &reference));
    assert!(!filter.clean(&mut piece[1..], current, &reference));
    assert!(!filter.clean(&mut piece, current, &reference));
    drop(_second);
    let _third = reference.start(vec![0.; 16000]);
    assert!(filter.clean(&mut piece, reference.sequence(), &reference));
    filter.reset();
    assert!(!filter.clean(&mut piece, reference.sequence(), &reference));
}

#[test]
fn idle_microphone_is_a_bit_exact_passthrough() {
    let reference = Reference::default();
    let mut filter = super::echo::Canceller::default();
    let mut input = [0.03125; 320];
    for _ in 0..100 {
        assert!(!filter.clean(&mut input, reference.sequence(), &reference));
        assert_eq!([0.03125; 320], input);
    }
    assert!(!filter.returned_speech());
}

#[test]
fn h1_multi_clause_transition_preserves_prior_clip_echo_history() {
    let reference = Reference::default();
    let mut filter = super::echo::Canceller::default();
    // Clip 1: recognizable non-zero wave (16000 samples = 1s)
    let clip1: Vec<f32> = (0..16000)
        .map(|i| (i as f32 * 0.08).sin() * 0.4 + (i as f32 * 0.19).cos() * 0.25)
        .collect();
    let play1 = reference.start(clip1.clone());
    let seq1 = reference.sequence();
    let delay = 200 * 16; // 200 ms acoustic delay
    for frame_idx in 0..50 {
        let start = frame_idx * 320;
        let mut mic = [0.0f32; 320];
        for j in 0..320 {
            let idx = start + j;
            if idx >= delay && idx - delay < clip1.len() {
                mic[j] = clip1[idx - delay] * 0.35;
            }
        }
        assert!(filter.clean(&mut mic, seq1, &reference));
    }
    // Clip 1 ends and Clip 2 starts immediately (typical multi-clause Kokoro handoff)
    drop(play1);
    let clip2 = vec![0.0f32; 16000]; // quiet start of Clip 2 while Clip 1's echo tail arrives
    let _play2 = reference.start(clip2);
    let seq2 = reference.sequence();
    // Feed 6 frames (120 ms) carrying Clip 1's delayed tail (200 ms delay -> still arriving!)
    for frame_idx in 0..6 {
        let start = 16000 + frame_idx * 320;
        let mut mic = [0.0f32; 320];
        for j in 0..320 {
            let idx = start + j;
            if idx >= delay && idx - delay < clip1.len() {
                mic[j] = clip1[idx - delay] * 0.35;
            }
        }
        assert!(filter.clean(&mut mic, seq2, &reference));
    }
    assert!(
        filter.returned_speech(),
        "Clip 1's delayed echo tail must still correlate after Clip 2 starts"
    );
}

struct Scenario<'a> {
    speaker: &'a [f32],
    user: &'a [f32],
    onset: usize,
    delay: usize,
    leak: f32,
    shift: usize,
    distorted: bool,
}

#[derive(Default)]
struct Trial {
    cut: Option<usize>,
    audio: Option<Vec<f32>>,
    duplicate: bool,
    overlap: bool,
    isolated: bool,
}

fn sample(s: &[f32], at: usize) -> f32 {
    s.get(at).copied().unwrap_or_default()
}

impl Scenario<'_> {
    fn run(&self, buffer: &mut Buffer, filtered: bool) -> Trial {
        buffer.reset();
        buffer.filter = super::echo::Canceller::default();
        let ears = Ears::new(&Profile::default(), false);
        let reference = Reference::default();
        let rendered: Vec<_> = (0..self.speaker.len())
            .map(|i| {
                let shift = if i / 320 % 5 < 2 { self.shift } else { 0 };
                sample(self.speaker, i + shift)
            })
            .collect();
        let mut playing = filtered.then(|| reference.start(rendered.clone()));
        let mut trial = Trial::default();
        let mut end = self.speaker.len();
        let mut rng = 27u32;
        let last = end.max(self.onset + self.user.len()) + 20480;
        for at in (0..last).step_by(320) {
            if at >= end {
                playing.take();
            }
            let samples = (at..at + 320)
                .map(|i| {
                    let reflected = |offset: usize| {
                        let j = i.wrapping_sub(self.delay + offset);
                        if j < end { sample(self.speaker, j) } else { 0. }
                    };
                    let echo = if self.distorted {
                        let band = reflected(0) - 0.7 * reflected(1) + 0.41 * reflected(331)
                            - 0.33 * reflected(78)
                            + 0.22 * reflected(750);
                        (band * 6.).tanh() * self.leak / 4.
                    } else {
                        (reflected(0) + reflected(95) * 0.31 - reflected(372) * 0.21
                            + reflected(704) * 0.09)
                            * self.leak
                    };
                    rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                    let noise = (rng as i32 as f32 / i32::MAX as f32) * 0.0008;
                    (sample(self.user, i.wrapping_sub(self.onset)) * 0.68 + echo + noise)
                        .clamp(-1., 1.)
                })
                .collect();
            let output_level = rendered
                .get(at..)
                .unwrap_or_default()
                .iter()
                .take(320.min(end.saturating_sub(at)))
                .map(|v| v.abs())
                .fold(0., f32::max);
            let piece = Piece {
                samples,
                rate: 16000,
                stamp: super::CaptureStamp {
                    input: 0,
                    epoch: 7,
                    playing: u64::from(at < end + 1920),
                },
                output_level,
                render: reference.sequence(),
                when: Instant::now(),
            };
            if let Some(utterance) = buffer.consume(piece, &ears, &reference) {
                trial.duplicate |= trial.audio.replace(utterance.samples).is_some();
                trial.overlap = utterance.overlap;
                trial.isolated = utterance.isolated;
            }
            if buffer.interrupted {
                trial.duplicate |= trial.cut.replace(at + 320).is_some();
                end = end.min(at + 640);
            }
        }
        trial
    }
}

fn equipment() -> Result<(PathBuf, Buffer, Synth)> {
    let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let buffer = Buffer::new(VoiceDetector::load(&root.join("silero.bin"))?);
    let speaker = Synth::new(&root.join("kokoro"), 0)?;
    Ok((root, buffer, speaker))
}

#[test]
#[ignore = "requires BURNOS_MODELS with Silero and Kokoro"]
fn distorted_speaker_cannot_interrupt_itself() -> Result<()> {
    let (_, mut buffer, mut synth) = equipment()?;
    let mut trials = 0;
    let mut rejected = 0;
    for id in [0, 2, 6, 8] {
        let clip=synth.render("Here are your choices. Confirm blue red. Delete one file. Start a new conversation and turn on the microphone.",id,100)?;
        let mut speaker = Reference::prepare(&clip);
        for s in &mut speaker {
            *s *= 0.72
        }
        for distorted in [false, true] {
            for shift in [0, 3, 32] {
                for delay in [25, 147, 270, 320, 400] {
                    for leak in [0.015, 0.1, 0.3, 0.7] {
                        let trial = Scenario {
                            speaker: &speaker,
                            user: &[],
                            onset: 16800,
                            delay: 16 * delay,
                            leak,
                            shift,
                            distorted,
                        }
                        .run(&mut buffer, true);
                        trials += 1;
                        if trial.cut.is_none() && trial.audio.is_none() {
                            rejected += 1;
                        } else {
                            eprintln!(
                                "False onset voice={id} distorted={distorted} shift={shift} delay={delay} gain={leak} cut={:?}",
                                trial.cut
                            );
                        }
                    }
                }
            }
        }
    }
    assert_eq!(trials, 480);
    assert_eq!(rejected, trials);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS with Silero, Kokoro and Parakeet"]
fn interruptions_keep_words_and_stay_marked() -> Result<()> {
    let (root, mut buffer, mut synth) = equipment()?;
    let model = speech::load(&root.join("parakeet.pack"))?;
    let speaker=Reference::prepare(&synth.render("You can review each step. Say confirm blue red, then go to the next task. Create a file called notes.",0,100)?);
    let stop = Reference::prepare(&synth.render("Stop talking.", 6, 100)?);
    let question = Reference::prepare(&synth.render("What is the capital of Japan?", 1, 100)?);
    let mut hits = [[0; 2]; 2];
    let mut cuts = [0; 2];
    let mut elapsed = [vec![], vec![]];
    for shift in [0, 3, 32] {
        for delay in [48, 153, 270] {
            for leak in [0., 0.05, 0.2, 0.5] {
                for onset in [1050, 2400] {
                    for (kind, (phrase, user)) in [
                        ("stop talking", &stop),
                        ("what is the capital of japan", &question),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let scenario = Scenario {
                            speaker: &speaker,
                            user,
                            onset: 16 * onset,
                            delay: 16 * delay,
                            leak,
                            shift,
                            distorted: false,
                        };
                        for (i, filtered) in [false, true].into_iter().enumerate() {
                            let trial = scenario.run(&mut buffer, filtered);
                            if let Some(cut) = trial.cut {
                                cuts[i] += 1;
                                assert!(cut > scenario.onset);
                                elapsed[i].push((cut - scenario.onset) / 16);
                            }
                            assert!(!trial.duplicate);
                            let transcript = if let Some(samples) = trial.audio {
                                assert!(trial.overlap);
                                speech::overlap(&model, &samples)?
                            } else {
                                String::new()
                            };
                            if normal(&transcript) == phrase && trial.cut.is_some() {
                                let action = Interruption::parse(&transcript, trial.isolated);
                                assert_eq!(trial.isolated, filtered);
                                if kind == 0 {
                                    assert_eq!(action, Some(Interruption::Quiet));
                                } else {
                                    assert_eq!(
                                        action,
                                        filtered.then_some(Interruption::LocalQuestion(transcript))
                                    );
                                }
                                hits[i][kind] += 1;
                            } else if filtered {
                                eprintln!(
                                    "Miss kind={kind} shift={shift} delay={delay} gain={leak} onset={onset} decoded={transcript:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    for (i, ms) in elapsed.iter_mut().enumerate() {
        ms.sort_unstable();
        eprintln!(
            "Reference={i} cuts={} exact={:?} med={}ms p95={}ms worst={}ms",
            cuts[i],
            hits[i],
            ms[ms.len() / 2],
            ms[(ms.len() * 95).div_ceil(100) - 1],
            ms.last().unwrap()
        );
    }
    assert!(hits[1][0] >= 66 && hits[1][1] >= 64);
    assert!(hits[1][0] > hits[0][0] && hits[1][1] > hits[0][1]);
    Ok(())
}

/// Same words the speaker used over a task question. Measure clipping,
/// decoder, parser, acknowledgement and the review owner's state together.
#[test]
#[ignore = "requires BURNOS_MODELS with Silero, Kokoro and Parakeet"]
fn spoken_stop_at_task_card() -> Result<()> {
    use crate::{
        desktop::{Desktop, Detached},
        harness::{Harness, View},
    };
    let (root, mut buffer, mut synth) = equipment()?;
    let model = speech::load(&root.join("parakeet.pack"))?;
    let speaker = Reference::prepare(&synth.render(
        "Which file? Notes dot M D, or draft dot M D? Choose by name or number or say cancel.",
        0,
        100,
    )?);
    let dir = crate::store::fixture();
    let mut h = Harness::open(
        &dir,
        dir.join("missing"),
        None,
        Desktop::new(Detached, true),
    )?;
    let mut detected = Vec::new();
    let mut accepted = 0;
    for voice in [1, 6] {
        let user = Reference::prepare(&synth.render("No, no, no, stop!", voice, 100)?);
        for onset in [500, 1050, 2400] {
            for (delay, leak, shift) in
                [(48, 0.05, 0), (153, 0.2, 3), (270, 0.2, 32), (270, 0.5, 0)]
            {
                let prompt = h.hear("Can you make a new folder for me?");
                assert!(
                    matches!(prompt.view, View::Question { .. }) && h.has_pending(),
                    "{prompt:?}"
                );
                let before = h.profile().jobs.len();
                let trial = Scenario {
                    speaker: &speaker,
                    user: &user,
                    onset: onset * 16,
                    delay: delay * 16,
                    shift,
                    leak,
                    distorted: false,
                }
                .run(&mut buffer, true);
                assert!(!trial.duplicate);
                let mut ack = false;
                if let Some(cut) = trial.cut {
                    assert!(cut > onset * 16);
                    detected.push(cut / 16 - onset);
                    if let Some(audio) = trial.audio {
                        assert!(trial.overlap);
                        let text = speech::overlap(&model, &audio)?;
                        let action = Interruption::parse(&text, trial.isolated);
                        if matches!(action, Some(Interruption::Stop)) {
                            let r = h.interrupt(action.unwrap());
                            ack = !h.has_pending()
                                && r.text.to_lowercase().contains("cancel")
                                && r.spoken.is_empty();
                        }
                    }
                }
                assert_eq!(h.profile().jobs.len(), before);
                if ack {
                    accepted += 1;
                } else {
                    eprintln!("Missed stop voice={voice} onset={onset} delay={delay} gain={leak}");
                    h.hard_stop();
                }
            }
        }
    }
    assert!(std::fs::read_dir(&h.workspace)?.next().is_none());
    drop(h);
    std::fs::remove_dir_all(dir)?;
    detected.sort_unstable();
    eprintln!(
        "Task stop accepted {accepted}/24, cuts {}/24, median {:?} ms, worst {:?} ms",
        detected.len(),
        detected.get(detected.len() / 2),
        detected.last()
    );
    assert!(accepted >= 20 && detected.len() >= 22);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn legacy_short_replies_after_playback_are_preserved() -> Result<()> {
    let fixtures = PathBuf::from(std::env::var("BURNOS_LEGACY_FIXTURES")?);
    let mut buffer = Buffer::new(VoiceDetector::load(&PathBuf::from(std::env::var(
        "BURNOS_SILERO",
    )?))?);
    let note = speech::read(&fixtures.join("kokoro-blue-notebook.wav"))?;
    let controls = speech::read(&fixtures.join("kokoro-prefixed-stop.wav"))?;
    let playing = &note[..56_000];
    let mut successes = [0; 2];
    let mut changes = 0;
    for delay in [1920, 4096, 5120] {
        for leak in [0., 0.01, 0.1, 0.2] {
            for gain in [1., 0.3, 0.1] {
                let command: Vec<_> = controls[19_100..26_100]
                    .iter()
                    .map(|v| v * gain / 0.68)
                    .collect();
                for gap in [0, 640, 1920, 3200, 4000] {
                    let scenario = Scenario {
                        speaker: playing,
                        user: &command,
                        onset: playing.len() + 1920 + gap,
                        delay,
                        leak,
                        shift: 0,
                        distorted: false,
                    };
                    let mut before = false;
                    for (i, total) in successes.iter_mut().enumerate() {
                        let trial = scenario.run(&mut buffer, i == 1);
                        let kept = trial.audio.is_some()
                            && trial.cut.is_none()
                            && !trial.duplicate
                            && !trial.overlap;
                        if !kept && before {
                            changes += 1;
                            eprintln!(
                                "Dropped legacy reply delay={delay} leak={leak} gain={gain} gap={gap}"
                            );
                        }
                        *total += usize::from(kept);
                        before = kept;
                    }
                }
            }
        }
    }
    eprintln!("Legacy replies before and after {successes:?}");
    assert_eq!(changes, 0);
    assert_eq!(successes, [180, 180]);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
fn abrupt_cuts_never_open_a_fresh_turn() -> Result<()> {
    let fixtures = PathBuf::from(std::env::var("BURNOS_LEGACY_FIXTURES")?);
    let mut buffer = Buffer::new(VoiceDetector::load(&PathBuf::from(std::env::var(
        "BURNOS_SILERO",
    )?))?);
    let mut failures = 0;
    for name in ["kokoro-blue-notebook.wav", "kokoro-prefixed-stop.wav"] {
        let note = speech::read(&fixtures.join(name))?;
        for cut in [
            18_000,
            23_000,
            29_000,
            33_000,
            35_000,
            39_000,
            43_000,
            note.len(),
        ] {
            for delay in [1920, 3072, 4096, 4320, 4608, 5120] {
                for leak in [0.005, 0.01, 0.03, 0.1, 0.2, 0.5] {
                    let trial = Scenario {
                        speaker: &note[..cut],
                        user: &[],
                        onset: 0,
                        delay,
                        leak,
                        shift: 0,
                        distorted: false,
                    }
                    .run(&mut buffer, true);
                    if trial.audio.is_some() || trial.cut.is_some() {
                        eprintln!(
                            "Reopened {name} cut={cut} delay={delay} leak={leak} overlap={}",
                            trial.overlap
                        );
                        failures += 1;
                    }
                }
            }
        }
    }
    assert_eq!(failures, 0);
    Ok(())
}

#[test]
#[ignore = "requires BURNOS_MODELS and BURNOS_TEST_MEMORY"]
fn talk_over_a_reply_and_check_the_memory_boundary() -> Result<()> {
    use crate::{
        desktop::{Desktop, Detached},
        harness::{Card, Harness, Reply},
    };
    fn finish(h: &mut Harness, mut reply: Reply) -> Reply {
        let start = Instant::now();
        while h.busy() {
            if let Some(r) = h.poll() {
                reply = r;
            }
            assert!(start.elapsed().as_secs() < 45);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        eprintln!("{:?} {}", reply.card, reply.text);
        reply
    }
    let (root, mut buffer, mut synth) = equipment()?;
    let clip=synth.render("Here are your choices. Say confirm blue red, then go to the next task. Create a file called notes.",0,100)?;
    let speaker = Reference::prepare(&clip);
    let user = Reference::prepare(&synth.render("What is the capital of Japan?", 1, 100)?);
    let trial = Scenario {
        speaker: &speaker,
        user: &user,
        onset: 16800,
        delay: 2448,
        leak: 0.2,
        shift: 0,
        distorted: false,
    }
    .run(&mut buffer, true);
    assert!(trial.isolated && trial.overlap && !trial.duplicate);
    let model = speech::load(&root.join("parakeet.pack"))?;
    let line = speech::overlap(&model, &trial.audio.unwrap())?;
    assert_eq!(normal(&line), "what is the capital of japan");
    drop(model);
    let action = Interruption::parse(&line, trial.isolated).unwrap();
    let dir = crate::store::fixture();
    let mut h = Harness::open(
        &dir,
        root.join("qwen3.gguf"),
        None,
        Desktop::new(Detached, true),
    )?;
    h.attach_memory(std::env::var("BURNOS_TEST_MEMORY")?.into());
    h.enable_early_speech();
    let status = h.hear("Memory status");
    assert!(finish(&mut h, status).text.contains("Mnemosyne"));
    let previous = serde_json::to_vec(h.profile())?;
    let start = h.interrupt(action);
    assert!(start.spoken.is_empty() && h.in_conversation());
    let response = finish(&mut h, start);
    assert_eq!(response.card, Card::Caption);
    assert!(response.spoken.contains("Tokyo"));
    assert!(matches!(
        response.delivery,
        crate::speaker::Delivery::Finish(0, _)
    ));
    assert!(!synth.render(&response.spoken, 0, 100)?.samples.is_empty());
    assert!(!h.in_conversation());
    assert_eq!(previous, serde_json::to_vec(h.profile())?);
    let check = h.hear("Forget about Japan");
    assert!(finish(&mut h, check).text.contains("No matching"));
    assert!(!h.has_pending());
    drop(h);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
#[ignore = "uses packaged Kokoro, Silero, Parakeet and intent models with the recording input"]
fn a_real_pause_after_the_name_reaches_one_settings_reply() -> Result<()> {
    use super::{Event, Source, Voice};
    use crate::{
        desktop::{Desktop, Detached},
        harness::{Card, Harness},
        store::fixture,
    };
    use std::{fs, thread, time::Duration};

    let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let dir = fixture();
    let mut h = Harness::open(
        &dir,
        root.join("qwen3.gguf"),
        None,
        Desktop::new(Detached, true),
    )?;
    h.hear("Only respond when I say your name.");
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    let mut wave = synth.render("BurnOS.", 6, 100)?;
    let next = synth.render("Open settings.", 6, 100)?;
    let silence = wave.sample_rate as usize * 2;
    wave.samples.resize(wave.samples.len() + silence, 0);
    wave.samples.extend(next.samples);
    let path = dir.join("paused-name.wav");
    flite_rs::write_wav(&wave, &mut fs::File::create_new(&path)?)?;
    drop(synth);

    let voice = Voice::start(root, h.profile(), false);
    let start = Instant::now();
    let mut turns = 0;
    let mut name_end = None;
    while turns < 2 && start.elapsed() < Duration::from_secs(40) {
        match voice.poll() {
            None => thread::sleep(Duration::from_millis(4)),
            Some(Event::Loaded(_)) => voice.connect(Source::Recording(path.clone())),
            Some(Event::Ready(_)) => (),
            Some(Event::Heard {
                line,
                decision,
                continuation,
                started,
                ended,
                decode,
                ..
            }) => {
                eprintln!(
                    "Synthetic turn {turns} {line:?} paired={continuation} decoded {decode:.2?}"
                );
                let clear = (!voice.input_pending()).then_some(started);
                let reply =
                    h.receive_transcript(&line, decision.as_deref(), continuation, ended, clear);
                if turns == 0 {
                    name_end = Some(ended);
                    assert!(
                        !continuation && reply.text.is_empty() && reply.spoken.is_empty(),
                        "{reply:?}"
                    );
                } else {
                    let gap = started.duration_since(name_end.unwrap());
                    eprintln!("Captured pause {gap:.3?}");
                    assert!(gap <= crate::commands::NAME_PAUSE && continuation);
                    assert_eq!(reply.card, Card::Settings, "{reply:?}");
                    assert!(!reply.spoken.is_empty());
                }
                turns += 1;
                voice.configure(h.profile(), h.dictating, h.awake);
            }
            Some(event) => panic!("Unexpected event {event:?}"),
        }
    }
    voice.close();
    assert_eq!(turns, 2);
    assert!(h.profile().require_name && h.profile().jobs.is_empty());
    assert!(h.hear("show settings").text.is_empty());
    drop(h);
    fs::remove_dir_all(dir)?;
    Ok(())
}
