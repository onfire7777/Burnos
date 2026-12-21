//! Source-derived contracts from the two 0.27 trees in docs/v2/LEGACY.md.
//! These exercise the real Rust router and renderer. Only the receiving editor
//! is simulated. The separate opt-in recording test loads the real recognizer.
use burnos::{
    Result,
    desktop::{Backend, Command, Desktop, Proposal, Target},
    harness::{Card, Harness},
    orb::{Orb, State},
    speech,
};
use std::{
    cell::RefCell,
    fs,
    path::PathBuf,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Default)]
struct Editor(Rc<RefCell<String>>);
impl Backend for Editor {
    fn focus(&mut self) -> Result<Target> {
        Ok(Target {
            pid: 1,
            window: "Example editor".into(),
            focus: "Body".into(),
            editable: true,
            secure: false,
        })
    }
    fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
        Ok(vec![])
    }
    fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
        let Command::Type(text) = &proposal.command else {
            panic!("Unexpected editor command {:?}", proposal.command)
        };
        self.0.borrow_mut().push_str(text);
        Ok("Inserted".into())
    }
}

struct ProfileDir(PathBuf);
impl ProfileDir {
    fn create() -> Self {
        static ID: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "burnos-legacy-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed),
        ));
        // Never reuse an existing directory, even on a PID collision.
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
    fn open(&self, editor: &Editor) -> Harness {
        Harness::open(
            &self.0,
            self.0.join("no-chat-model"),
            None,
            Desktop::new(editor.clone(), false),
        )
        .unwrap()
    }
}
impl Drop for ProfileDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap()
    }
}

fn run(test: impl FnOnce(&mut Harness, &Editor)) {
    let profile = ProfileDir::create();
    let edit = Editor::default();
    let mut app = profile.open(&edit);
    test(&mut app, &edit);
}

#[test]
fn saved_size_anchor_and_pin_survive_reopening() {
    let profile = ProfileDir::create();
    let edit = Editor::default();
    let mut h = profile.open(&edit);
    assert_eq!(h.profile().size, 210);
    assert_eq!(h.profile().location, None);
    assert!(h.profile().topmost && h.awake && !h.muted);
    assert!(h.profile().wake.is_none());

    for (requested, expected) in [(95, 140), (140, 140), (211, 211), (320, 320), (456, 320)] {
        h.hear(&format!("Set orb size to {requested}."));
        assert_eq!(h.profile().size, expected);
    }
    h.hear("Disable always on top.");
    h.hear("Set volume to zero.");
    assert_eq!(h.profile().volume, 0);
    h.hear("Set volume to 101.");
    assert_eq!(h.profile().volume, 100);
    h.hear("Set volume to 63.");
    h.hear("Set pause to 3000 milliseconds.");
    assert_eq!(h.profile().pause_ms, 3000);
    h.hear("Set pause to 1789 milliseconds.");
    h.store.data.location = Some([0, 0]);
    h.store.save().unwrap();
    drop(h);

    let mut h = profile.open(&edit);
    assert_eq!(h.profile().location, Some([0, 0]));
    assert_eq!(h.profile().volume, 63);
    assert_eq!(h.profile().pause_ms, 1789);
    assert_eq!(h.profile().size, 320);
    assert!(!h.profile().topmost);
    h.hear("Keep on top.");
    assert!(h.profile().topmost);
    assert!(h.profile().jobs.is_empty());
}

#[test]
fn local_control_phrases_do_not_need_a_chat_model() {
    // The representative phrases here and below follow mac_command_tests.cpp
    // lines 501–518 and include independent variants from mainwindow.cpp.
    let mut misses = vec![];
    for phrase in [
        "mute",
        "Mute, please.",
        "stop listening",
        "hey Burnos mute",
        "Could you go on mute for a bit?",
    ] {
        run(|h, _| {
            h.hear(phrase);
            if !h.muted || !h.profile().jobs.is_empty() {
                misses.push(phrase);
            }
        });
    }
    for phrase in [
        "unmute",
        "start listening",
        "resume listening",
        "listen again",
        "on mute",
        "begin listening",
    ] {
        run(|h, _| {
            h.hear("mute");
            h.hear(phrase);
            if h.muted || !h.awake || !h.profile().jobs.is_empty() {
                misses.push(phrase);
            }
        });
    }
    for phrase in [
        "settings",
        "open app settings",
        "show preferences",
        "Hey Burnos open settings",
        "Open setting.",
        "Open preferences.",
    ] {
        run(|h, _| {
            if h.hear(phrase).card != Card::Settings || !h.profile().jobs.is_empty() {
                misses.push(phrase);
            }
        });
    }
    assert!(misses.is_empty(), "Local commands missed: {misses:?}");
}

#[test]
fn commands_stay_local_in_the_appropriate_listening_modes() {
    run(|h, edit| {
        h.hear("Set wake word to Silver comet.");
        h.hear("Go to sleep.");
        assert!(!h.awake);
        h.hear("Remember that a room voice said this.");
        assert!(h.profile().facts.is_empty());
        assert_eq!(h.hear("Open app settings.").card, Card::Settings);
        assert!(!h.awake);
        h.hear("Mute.");
        h.hear("Silver comet.");
        assert!(h.muted);
        assert_eq!(h.hear("Settings.").card, Card::Settings);
        assert!(h.muted);
        h.hear("Start transcription.");
        assert!(h.awake && h.dictating && !h.muted);
        h.hear("First sentence.");
        h.hear("Stop typing.");
        h.hear("Go to sleep.");
        assert!(!h.awake);
        h.hear("Begin dictation.");
        assert!(h.awake && h.dictating);
        h.hear("Second sentence.");
        h.hear("Stop dictation.");
        assert_eq!(*edit.0.borrow(), "First sentence. Second sentence. ");
        assert!(!h.dictating);
        assert!(h.profile().jobs.is_empty());
    });
}

#[test]
fn voice_mute_ends_dictation_but_a_click_can_pause_it() {
    run(|h, edit| {
        h.hear("Start dictation.");
        h.hear("One.");
        h.toggle();
        h.hear("Private room conversation.");
        assert!(h.muted && h.dictating);
        h.toggle();
        h.hear("Two.");
        h.hear("Mute.");
        assert!(h.muted && !h.dictating);
        h.hear("Three.");
        h.hear("Unmute.");
        assert!(!h.muted && !h.dictating);
        assert_eq!(*edit.0.borrow(), "One. Two. ");
        h.hear("Start dictation.");
        h.toggle();
        h.hear("Stop typing.");
        h.toggle();
        assert!(
            !h.dictating,
            "An explicit stop while paused must end typing."
        );
        assert!(h.profile().jobs.is_empty());
    });
}

#[test]
fn readback_is_local_and_scoped_to_the_latest_dictation() {
    for phrase in [
        "read last transcription back",
        "repeat my dictation",
        "read that back",
        "read the last transcription back",
    ] {
        run(|h, _| {
            h.hear("Start dictation.");
            h.hear("Draft one.");
            h.hear("Stop typing.");
            h.hear("Start transcription.");
            h.hear("Draft two.");
            h.hear("Stop transcription.");
            let reply = h.hear(phrase);
            assert_eq!(reply.spoken, "Draft two.", "{phrase}");
            h.hear("Mute.");
            let reply = h.hear(phrase);
            assert!(!h.muted, "{phrase}");
            assert_eq!(reply.spoken, "Draft two.", "{phrase}");
            assert!(h.profile().jobs.is_empty());
            assert!(h.profile().history.is_empty());
        });
    }
}

#[test]
fn complete_requests_start_and_end_dictation_without_typing_the_command() {
    let mut misses = vec![];
    for phrase in [
        "start transcription",
        "begin dictation",
        "turn transcription on",
        "take dictation",
        "Silver comet, start transcription.",
    ] {
        run(|h, edit| {
            h.hear("Set wake word to Silver comet.");
            h.hear(phrase);
            if !h.dictating || !h.profile().jobs.is_empty() || !edit.0.borrow().is_empty() {
                misses.push(phrase);
            }
        });
    }
    // mac_command_tests.cpp lines 604–620.
    for phrase in [
        "stop transcription",
        "end dictation",
        "stop typing",
        "turn transcription off",
        "Could you stop transcription?",
        "Would you please stop dictation?",
        "Please stop my dictation?",
        "I'm done dictating.",
        "That’s enough typing.",
        "Turn my dictation off.",
        "I'm finished with the transcription.",
        "No more typing.",
        "Silver comet. Stop transcription.",
        "Silver comet, could you stop typing?",
    ] {
        run(|h, edit| {
            h.hear("Set wake word to Silver comet.");
            h.hear("Start transcription.");
            assert!(h.dictating);
            h.hear(phrase);
            if h.dictating || !h.profile().jobs.is_empty() || !edit.0.borrow().is_empty() {
                misses.push(phrase);
            }
        });
    }
    assert!(misses.is_empty(), "Dictation controls missed: {misses:?}");
}

#[test]
fn dictation_preserves_mentions_punctuation_case_and_negations() {
    // Select the more precise Mac behavior where the original parsers disagree.
    run(|h, edit| {
        h.hear("Set wake word to Silver comet.");
        h.hear("Start transcription.");
        let mut expected = String::new();
        for phrase in [
            "Open settings.",
            "Remember that the café is open.",
            "Silver comet, do not stop transcription.",
            "The note says stop transcription after the meeting.",
            "She said quote stop transcription end quote.",
            "How do I stop transcription?",
            "Should I stop transcription?",
            "I am not done dictating.",
            "That is enough typing practice.",
            "Silver comet, start transcription.",
            "Silver comet, store transcription.",
            "  One emoji 🌕.  ",
        ] {
            h.hear(phrase);
            expected.push_str(phrase.trim());
            expected.push(' ');
            assert!(h.dictating, "{phrase}");
            assert_eq!(*edit.0.borrow(), expected);
        }
        assert!(h.profile().facts.is_empty());
        assert!(h.profile().jobs.is_empty());
        assert!(h.profile().history.is_empty());
        h.hard_stop();
        assert!(!h.dictating && !h.busy() && !h.has_pending());
    })
}

#[test]
fn commands_about_another_app_and_negations_cannot_change_local_mode() {
    for phrase in [
        "mute the TV",
        "unmute Discord",
        "tell me about transcription",
        "transcription",
        "stop transcription",
        "do not start dictation",
        "Don't mute.",
        "How do I start dictation?",
    ] {
        run(|h, edit| {
            h.hear(phrase);
            assert!(!h.muted && !h.dictating, "{phrase}");
            assert!(edit.0.borrow().is_empty());
        });
    }
    run(|h, _| {
        h.hear("Mute.");
        for phrase in [
            "Unmute Discord.",
            "Do not start listening.",
            "Ordinary conversation.",
            "Hey Burnos.",
        ] {
            h.hear(phrase);
            assert!(h.muted, "{phrase}");
            assert!(h.profile().jobs.is_empty());
        }
    });
}

fn recorded_audio() -> Result<(telmo::Model, Vec<f32>, Vec<f32>)> {
    let fixtures = PathBuf::from(
        std::env::var_os("BURNOS_LEGACY_FIXTURES").ok_or("Set BURNOS_LEGACY_FIXTURES")?,
    );
    let pack = PathBuf::from(std::env::var_os("BURNOS_TEST_PACK").ok_or("Set BURNOS_TEST_PACK")?);
    let notebook = fixtures.join("kokoro-blue-notebook.wav");
    let stop = fixtures.join("kokoro-prefixed-stop.wav");
    assert_eq!(
        burnos::hash_file(&notebook)?,
        "adfb5f0d2ececf3c6a9f6bc19f1eda5e7d423d1100535b129d207e29d69aa80a"
    );
    assert_eq!(
        burnos::hash_file(&stop)?,
        "ae5a19cc0c16ad9f73b175058d4656c71faa1f20f8d8c3ab89d9faa527b6d941"
    );
    let model = speech::load(&pack)?;
    let note = speech::read(&notebook)?;
    let control = speech::read(&stop)?;

    Ok((model, note, control))
}
#[test]
#[ignore = "requires BURNOS_SILERO, the pinned Mac Kokoro fixtures and a local Parakeet TDT v3 pack"]
fn replay_original_recordings() -> Result<()> {
    let (model, note, control) = recorded_audio()?;
    for bad in [&[][..], &[f32::NAN; 320][..], &[f32::INFINITY; 320][..]] {
        assert!(speech::recognize(&model, bad, Some("silver comet"), true).is_err());
    }
    let profile = ProfileDir::create();
    let editor = Editor::default();
    let mut h = profile.open(&editor);
    h.hear("Set wake word to Silver comet.");
    for _ in 0..2 {
        h.hear("Start transcription.");
        assert!(h.dictating);
        let text = speech::recognize(&model, &note, h.profile().wake.as_deref(), h.dictating)?;
        assert!(
            text.to_lowercase().contains("blue notebook"),
            "Decoded {text:?}"
        );
        let mut expected = editor.0.borrow().clone();
        expected.push_str(text.trim());
        expected.push(' ');
        h.hear(&text);
        assert_eq!(*editor.0.borrow(), expected);

        let raw = model.transcribe(&control)?.text;
        let routed = speech::recognize(&model, &control, h.profile().wake.as_deref(), h.dictating)?;
        eprintln!("Kokoro fixture. Primary {raw:?}, routed {routed:?}");
        h.hear(&routed);
        assert!(!h.dictating, "Stop failed for {routed:?}");
        assert_eq!(
            *editor.0.borrow(),
            expected,
            "A stop command reached the editor"
        );
        assert!(h.profile().history.is_empty() && h.profile().jobs.is_empty());
    }
    Ok(())
}

// Independent floating-point sampling of the *outer* 0.27 atmosphere,
// orbwidget.cpp:81–101 and 395–473. Test points lie beyond the core and
// specular highlight, so this does not need Qt's path antialiasing.
fn atmosphere(x: f64, y: f64, phase: f64, glow: [f64; 3], aura: [f64; 3]) -> [f64; 4] {
    let pulse = 0.5 + 0.5 * (phase * 1.7).sin();
    let shimmer = 0.5 + 0.5 * (phase * 5.3 + 1.1).sin();
    let mut pixel = [0.0; 4];
    let mut halo = |cx: f64, cy: f64, r: f64, colour: [f64; 3], strength: f64| {
        let d = (x - cx).hypot(y - cy) / r;
        // Piecewise-linear opacity through (0,1), (.45,.35), (1,0).
        let opacity = strength
            * (1.0 - 0.65 * d / 0.45)
                .max(0.35 * (1.0 - d) / 0.55)
                .max(0.0);
        let [red, green, blue] = colour;
        for (v, k) in pixel.iter_mut().zip([blue, green, red, 255.]) {
            *v += opacity * k;
        }
    };
    halo(0., 0., 0.96 + 0.04 * pulse, aura, 0.13 + 0.06 * pulse);
    halo(0., 0., 0.78 + 0.06 * pulse, glow, 0.24 + 0.10 * pulse);
    for i in 0..5 {
        let k = i as f64;
        let theta = phase * (0.6 + 0.12 * k) + std::f64::consts::TAU * k / 5.;
        let offset = 0.3 + 0.05 * (1.3 * phase + k).sin();
        halo(
            offset * theta.cos(),
            0.55 * offset * theta.sin(),
            0.22 + 0.04 * (2.1 * phase + 0.7 * k).sin(),
            if i % 2 == 0 { glow } else { aura },
            0.13 + 0.05 * shimmer,
        );
    }
    halo(
        0.,
        0.,
        1.9 * (0.36 + 0.03 * pulse),
        glow,
        0.30 + 0.12 * shimmer,
    );
    pixel
}

#[test]
fn palette_and_moving_halos_track_the_original_equations() {
    let idle = State::default();
    for (state, glow, aura) in [
        (idle, [90., 210., 255.], [150., 110., 255.]),
        (
            State {
                muted: true,
                ..idle
            },
            [206., 213., 223.],
            [148., 156., 170.],
        ),
        (
            State {
                waiting: true,
                ..idle
            },
            [255., 196., 104.],
            [236., 138., 72.],
        ),
        (
            State {
                speaking: true,
                ..idle
            },
            [28., 104., 255.],
            [78., 44., 225.],
        ),
        (
            State {
                dictating: true,
                waiting: true,
                ..idle
            },
            [96., 236., 168.],
            [30., 168., 150.],
        ),
        (
            State {
                stopped: true,
                dictating: true,
                speaking: true,
                ..idle
            },
            [255., 84., 84.],
            [214., 36., 78.],
        ),
    ] {
        let mut orb = Orb::default();
        for tick in 1..=90 {
            orb.update(state, 0.016);
            if ![25, 53, 90].contains(&tick) {
                continue;
            }
            let n = 210;
            let pixels = orb.frame(n, state.muted);
            for (i, pixel) in pixels.iter().enumerate().step_by(17) {
                let x = ((i % n) as f64 + 0.5 - 105.) / (105. * 1.18);
                let y = ((i / n) as f64 + 0.5 - 105.) / (105. * 1.18);
                if !(0.45..0.95).contains(&x.hypot(y)) {
                    continue;
                }
                let expected = atmosphere(x, y, 0.018 * tick as f64, glow, aura);
                for (actual, ideal) in pixel.iter().zip(expected) {
                    // Eight additive layers can each round by half a byte.
                    // In this annulus, quantizing squared radius to 511 steps
                    // contributes less than a further byte across all layers.
                    assert!(
                        (f64::from(*actual) - ideal).abs() <= 5.0,
                        "{state:?} t={tick}, pixel {i}: {pixel:?} vs {expected:?}"
                    );
                }
            }
        }
    }
}

fn radial_pixel(frame: &[[u8; 4]], n: usize, radius: f64, angle: f64) -> [u8; 4] {
    let a = angle.to_radians();
    let idx = |v: f64| ((1. + radius * v) * n as f64 / 2.).floor() as usize;
    frame[idx(a.sin()) * n + idx(a.cos())]
}

#[test]
fn two_opposite_work_arcs_rotate_then_linger_after_completion() {
    let idle = State::default();
    let busy = State {
        working: true,
        ..idle
    };
    let (mut work, mut reference) = (Orb::default(), Orb::default());
    const N: usize = 420;
    for tick in 1..=59 {
        work.update(if tick <= 25 { busy } else { idle }, 0.016);
        reference.update(idle, 0.016);
        if ![25, 45, 59].contains(&tick) {
            continue;
        }
        let a = work.frame(N, false);
        let b = reference.frame(N, false);
        if tick == 59 {
            assert_eq!(a, b);
            continue;
        }
        let angle = tick as f64 * 0.018 * 135.;
        // At tick 45 the legacy animator retains 1 - 20 × .03 = .40.
        for degree in 0..360 {
            let theta = angle + degree as f64;
            let value = |frame: &[[u8; 4]]| i32::from(radial_pixel(frame, N, 0.86, theta)[3]);
            let diff = value(a) - value(b);
            match degree % 180 {
                3..=47 => assert!(
                    diff > if tick == 25 { 130 } else { 55 },
                    "Arc lost at t={tick}, angle={theta}, alpha delta {diff}"
                ),
                54..=176 => assert!(
                    (1..=30).contains(&diff),
                    "Track lost at t={tick}, angle={theta}, alpha delta {diff}"
                ),
                _ => {} // Qt's rounded arc caps need a native raster comparison.
            }
        }
    }
}

#[test]
fn measured_speech_has_a_ring_that_mic_input_alone_cannot_create() {
    const N: usize = 420;
    let idle = State::default();
    let ring = 1.18 * (0.5 + 0.05 * 0.90);
    for s in [
        State {
            speaking: true,
            voice: 0.90,
            ..idle
        },
        State { mic: 0.90, ..idle },
        idle,
    ] {
        let mut orb = Orb::default();
        for _ in 0..50 {
            orb.update(s, 0.016);
        }
        let image = orb.frame(N, false);
        let mut peaks = 0;
        for theta in 0..360 {
            let value = |r: f64| i32::from(radial_pixel(image, N, r, theta as f64)[3]);
            // The center stroke overlays a broader halo on both sides.
            if value(ring) > value(ring - 0.037).max(value(ring + 0.037)) + 20 {
                peaks += 1;
            }
        }
        assert_eq!(peaks, if s.speaking { 360 } else { 0 }, "{s:?}");
    }
}

#[test]
fn changing_wake_phrase_excludes_the_previous_name() {
    run(|h, _| {
        h.hear("Set wake word to Silver comet.");
        h.hear("Go to sleep.");
        for prefix in [
            "Hey Burn OS",
            "Hey Burnos",
            "Silver cometary",
            "Orange comet",
        ] {
            h.hear(&format!(
                "{prefix}, remember that orange is the test color."
            ));
            assert!(!h.awake, "Unconfigured name woke the app: {prefix}");
            assert!(h.profile().facts.is_empty());
            assert!(h.profile().jobs.is_empty());
        }
        let reply = h.hear("Silver comet, remember that blue is the test color.");
        assert!(h.awake);
        assert_eq!(reply.card, Card::Memory);
        assert!(reply.text.contains("Mnemosyne MCP is unavailable"));
        assert!(h.profile().facts.is_empty());
    });
}

#[test]
#[ignore = "requires the pinned Mac Kokoro fixtures and a local Parakeet TDT v3 pack"]
fn replay_stop_through_live_segmentation() -> Result<()> {
    let (model, _, pcm) = recorded_audio()?;
    // Vary the 500 ms opening silence in 5 ms steps to cover four offsets
    // within the audio callback's 20 ms frame.
    let mut failures = vec![];
    for phase in [0, 80, 160, 240] {
        let profile = ProfileDir::create();
        let editor = Editor::default();
        let mut h = profile.open(&editor);
        h.hear("Set wake word to Silver comet.");
        h.hear("Start transcription.");
        assert!(h.dictating);
        let mut segmenter = burnos::vad::VoiceDetector::load(&std::path::PathBuf::from(
            std::env::var("BURNOS_SILERO")?,
        ))?;
        let mut input = vec![0.; 8000 + phase];
        input.extend_from_slice(&pcm);
        input.resize(input.len() + 48000, 0.);
        for frame in input.as_chunks::<320>().0 {
            if let Some(chunk) = segmenter.push(frame, h.profile().threshold, h.profile().pause_ms)
            {
                let routed =
                    speech::recognize(&model, &chunk, h.profile().wake.as_deref(), h.dictating)?;
                eprintln!(
                    "Live segmentation at offset {phase}. {} samples → {routed:?}",
                    chunk.len()
                );
                h.hear(&routed);
            }
        }
        if h.dictating
            || !editor.0.borrow().is_empty()
            || !h.profile().history.is_empty()
            || !h.profile().jobs.is_empty()
        {
            failures.push((phase, h.dictating, editor.0.borrow().clone()));
        }
    }
    assert!(
        failures.is_empty(),
        "Stop failed (offset, dictating, typed): {failures:?}"
    );
    Ok(())
}

// The old orb cleared every frame. Adding transient text and controls must
// preserve that property even when a shorter line has the same outer size.
#[test]
fn replacing_a_caption_erases_the_old_edges() -> Result<()> {
    use burnos::{harness::Reply, store::Profile, ui::Painter};
    let mut profile = Profile::default();
    profile.size = 320;
    let mut used = Painter::new()?;
    let mut fresh = Painter::new()?;
    let first = Reply::silent(Card::Caption, "The example file was saved.");
    let next = Reply::silent(Card::Caption, "Ready.");
    let state = State::default();
    for scale in [1.0, 1.25, 2.0] {
        used.compose(state, 0., scale, &profile, Some(&first));
        let after = used.compose(state, 0., scale, &profile, Some(&next));
        let reference = fresh.compose(state, 0., scale, &profile, Some(&next));
        assert_eq!((after.w, after.h), (reference.w, reference.h));
        let stale = after
            .pixels
            .iter()
            .zip(&reference.pixels)
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(stale, 0, "Stale caption pixels at {scale}×");
    }
    Ok(())
}

#[test]
fn background_work_does_not_replace_the_idle_center_with_a_foreground_hint() -> Result<()> {
    use burnos::{store::Profile, ui::Painter};
    let profile = Profile::default();
    let mut painter = Painter::new()?;
    let mut raw = Orb::default();
    let busy = State {
        working: true,
        ..State::default()
    };
    let n = profile.size as usize;
    let image = painter.compose(busy, 0.5, 1., &profile, None);
    assert_eq!((image.w, image.h), (n, n));
    raw.update(busy, 0.5);
    let reference = raw.frame(n, false);
    for y in n / 2 - 12..n / 2 + 12 {
        let row = (y * n + n / 4)..(y * n + 3 * n / 4);
        assert!(
            image.pixels[row.clone()] == reference[row],
            "Unexpected label over background work at row {y}"
        );
    }
    Ok(())
}

#[test]
fn local_voice_preview_rate_and_detection_survive_restart() {
    let dir = ProfileDir::create();
    let editor = Editor::default();
    let mut h = dir.open(&editor);
    assert_eq!(h.profile().voice, "af");
    assert_eq!(h.profile().pause_ms, 700);
    assert_eq!(h.profile().threshold, 0.4);
    let reply = h.hear("Preview Bella.");
    assert_eq!(reply.card, Card::Voice);
    assert_eq!(h.preview_voice, Some(1));
    assert_eq!(h.profile().voice, "af");
    h.hear("Cancel preview.");
    assert_eq!(h.preview_voice, None);
    assert_eq!(h.profile().voice, "af");
    h.hear("Preview voice eleven.");
    h.hear("Keep this voice.");
    assert_eq!(h.profile().voice, "bm_lewis");
    h.hear("Use voice Michael.");
    assert_eq!(h.profile().voice, "am_michael");
    h.hear("Set speed to one hundred twenty-five percent.");
    assert_eq!(h.profile().speed, 125);
    h.hear("Set sensitivity to ninety percent.");
    assert!((h.profile().threshold - 0.40).abs() < 1e-6);
    h.hear("Set pause to six hundred milliseconds.");
    assert_eq!(h.profile().pause_ms, 600);
    h.hear("Preview Emma.");
    h.hard_stop();
    assert_eq!(h.preview_voice, None);
    assert!(h.profile().jobs.is_empty());
    drop(h);
    let h = dir.open(&editor);
    assert_eq!(h.profile().voice, "am_michael");
    assert_eq!(h.profile().speed, 125);
    assert_eq!(h.profile().pause_ms, 600);
}

#[test]
fn early_development_profile_upgrades_only_legacy_voice_fields() {
    let dir = ProfileDir::create();
    let editor = Editor::default();
    let mut h = dir.open(&editor);
    h.store.data.threshold = 0.012;
    h.store.data.pause_ms = 300;
    h.store.data.voice = "slt".into();
    h.store.data.volume = 45;
    h.store.data.wake = Some("blue notebook".into());
    h.store.save().unwrap();
    drop(h);
    let mut h = dir.open(&editor);
    assert_eq!(h.profile().threshold, 0.40);
    assert_eq!(h.profile().voice, "af");
    assert_eq!(h.profile().volume, 45);
    assert_eq!(h.profile().wake.as_deref(), Some("blue notebook"));
    assert_eq!(h.profile().pause_ms, 700);
    h.store.data.pause_ms = 300;
    h.store.save().unwrap();
    drop(h);
    assert_eq!(dir.open(&editor).profile().pause_ms, 300);
}

#[test]
fn closing_input_stays_off_across_restarts() {
    let dir = ProfileDir::create();
    let editor = Editor::default();
    let mut h = dir.open(&editor);
    assert_eq!(h.hear("Use microphone two.").card, Card::Error);
    assert!(h.profile().device.is_none());
    let off = h.hear("Turn off the microphone.");
    assert_eq!(off.card, Card::Microphone);
    assert!(off.spoken.is_empty() && off.text.contains("Click the orb"));
    assert!(h.input_off && h.muted);
    drop(h);
    let mut h = dir.open(&editor);
    assert!(h.input_off && h.muted);
    assert!(
        h.hear("Remember that blue is the test color.")
            .text
            .is_empty()
    );
    assert!(h.profile().facts.is_empty());
}
