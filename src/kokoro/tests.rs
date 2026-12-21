use super::*;
use std::{
    env,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

#[test]
fn bound_token_and_style_inputs_before_inference() {
    assert!(validate(&[1; 510], 10, 2.).is_ok());
    assert!(validate(&[177], 0, 0.5).is_ok());
    assert!(validate(&[1; 511], 0, 1.).is_err());
    assert!(validate(&[], 0, 1.).is_err());
    for id in [0, 174, 178, 255] {
        assert!(validate(&[id], 0, 1.).is_err());
    }
    for rate in [0., -1., 0.49, 2.01, f32::INFINITY, f32::NAN] {
        assert!(validate(&[1], 0, rate).is_err());
    }
    assert!(validate(&[1], 11, 1.).is_err());
    assert!(
        Kokoro::load(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("Cargo.toml")
                .as_path()
        )
        .is_err()
    );
}

#[test]
fn trim_keeps_soft_consonants_and_internal_pause() {
    let mut audio = vec![0.; RATE as usize];
    audio[4000] = 0.0005;
    audio[5200] = -0.35;
    audio[17000] = 0.50;
    audio[19000] = -0.0004;
    trim_edges(&mut audio);
    assert_eq!(audio.len(), (17000 + 2401) - (5200 - 1440));
    assert_eq!(audio[240], 0.0005);
    assert_eq!(audio[19000 - (5200 - 1440)], -0.0004);
    assert!(audio[2000..12000].iter().all(|v| *v == 0.));
}

#[test]
fn clipping_protection_preserves_relative_amplitudes() {
    let mut audio = vec![0.75, -1.5, 0.];
    trim_edges(&mut audio);
    assert!(audio.iter().all(|v| v.abs() < 1.));
    assert_eq!(audio[0], -audio[1] / 2.);
}

// Fixed unpadded v0.19 token IDs. These exercise the decoder independently
// of English pronunciation rules, front-end dictionaries and playback.
const SETTINGS: &[u8] = &[156, 57, 135, 58, 83, 56, 16, 61, 156, 86, 125, 102, 112, 68];
const STOP: &[u8] = &[
    61, 62, 156, 69, 158, 58, 16, 62, 123, 72, 56, 61, 53, 123, 156, 102, 58, 131, 83, 56, 4,
];
const READY: &[u8] = &[
    43, 102, 16, 50, 156, 102, 123, 16, 52, 63, 158, 4, 16, 52, 135, 123, 16, 123, 156, 86, 46, 51,
    16, 62, 83, 16, 92, 156, 57, 135, 4,
];
const SOFT: &[u8] = &[
    61, 156, 47, 102, 16, 48, 156, 43, 102, 64, 16, 61, 156, 76, 158, 48, 62, 16, 65, 156, 87, 158,
    46, 68, 4,
];

#[test]
#[ignore = "requires BURNOS_KOKORO and BURNOS_PARAKEET, optionally BURNOS_KOKORO_OUT"]
fn replay_original_speakers() -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let start = Instant::now();
    let model = Kokoro::load(&PathBuf::from(env::var("BURNOS_KOKORO")?))?;
    eprintln!(
        "Kokoro loaded in {:?}, {} workers, portable={}",
        start.elapsed(),
        model.pool.current_num_threads(),
        math::portable_backend()
    );
    let speech = telmo::Model::load(
        &PathBuf::from(env::var("BURNOS_PARAKEET")?),
        &telmo::Options {
            threads: 6,
            ..Default::default()
        },
    )?;
    let target = env::var_os("BURNOS_KOKORO_OUT").map(PathBuf::from);
    if let Some(dir) = &target {
        std::fs::create_dir_all(dir)?;
    }
    let checks = AtomicUsize::new(0);
    let cancelled = model.synthesize(READY, 0, 1., || {
        checks.fetch_add(1, Ordering::Relaxed) >= 18
    })?;
    assert!(cancelled.is_empty());
    let mut clips = Vec::new();
    let mut cases = vec![
        ("open-settings", 0, SETTINGS, "opensettings"),
        ("stop-transcription", 0, STOP, "stoptranscription"),
        ("i-hear-you", 0, READY, "ihearyouyourereadytogo"),
        ("soft-consonants", 0, SOFT, "sayfivesoftwords"),
    ];
    for id in 1..VOICES.len() {
        cases.push(("open-settings", id, SETTINGS, "opensettings"));
    }
    let mut mismatches = Vec::new();
    for (name, id, tokens, expected) in cases {
        let start = Instant::now();
        let samples = model.synthesize(tokens, id, 1., || false)?;
        let elapsed = start.elapsed();
        assert!(samples.len() > RATE as usize / 3);
        assert!(samples.iter().all(|v| v.is_finite() && v.abs() <= 1.));
        assert!(samples.iter().any(|v| v.abs() > 0.02));
        let wav = telmo::wav::encode_pcm16(&samples, RATE);
        let file = if id == 0 {
            format!("{name}.wav")
        } else {
            format!("{name}-{id}.wav")
        };
        if let Some(dir) = &target {
            std::fs::write(dir.join(&file), &wav)?;
        }
        let pcm = telmo::wav::parse(&wav)?;
        let mono = telmo::resample::resample(&pcm.samples, RATE, 16_000);
        let actual = speech.transcribe(&mono)?.text;
        let words: String = actual.chars().filter(char::is_ascii_alphanumeric).collect();
        if !words.eq_ignore_ascii_case(expected) {
            mismatches.push((file.clone(), actual.clone()));
        }
        eprintln!(
            "{file} {} {:.3}s audio {:.3}s render {actual}",
            VOICES[id],
            samples.len() as f32 / RATE as f32,
            elapsed.as_secs_f32()
        );
        if name == "open-settings" {
            assert!(clips.iter().all(|other| *other != wav));
            clips.push(wav);
        }
    }
    assert_eq!(clips.len(), VOICES.len());
    assert!(
        mismatches.is_empty(),
        "Unexpected recognition: {mismatches:?}"
    );
    Ok(())
}
