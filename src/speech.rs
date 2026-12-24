//! Audio data stays in memory unless the caller explicitly requests a WAV.
use crate::{Result, hash_file};
use std::{fs::File, path::Path};
use telmo::{Model, Options, model::ModelType, pack};
pub const ASSETS: [(&str, u64, &str); 2] = [
    (
        "parakeet-tdt-0.6b-v3.q8_0.gguf",
        713975456,
        "e3880d0aaaaf2c308ea2c35016b2b895c423eb3fda924c1b463d1c19b7f4d32e",
    ),
    (
        "tokenizer.json",
        1159960,
        "bd321b096832a3f270bd3b2a88823957920f1a5c5ada71114a26ea729d0cbe91",
    ),
];
pub const ORIGIN: &str = "https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/resolve/541d1f99c6b0c3cd0b11a95167540bb8edefd82b";
pub fn prepare(dir: &Path, out: &Path) -> Result<()> {
    for (file, size, hash) in ASSETS {
        let path = dir.join(file);
        if path.metadata()?.len() != size || hash_file(&path)? != hash {
            return Err(format!("Wrong size or checksum for {file}").into());
        }
    }
    if out.try_exists()? || out.with_extension("pack.partial").try_exists()? {
        return Err("Pack exists. Choose a new output.".into());
    }
    let path = dir.join(ASSETS[0].0);
    let kind = ModelType::detect(&path)?;
    let precision = kind.recommended_precision();
    let mut sink =
        pack::FileSink::create(out, kind.pack_model(), pack::metadata_for(&path, precision))?;
    kind.convert_path(&path, precision, &mut sink)?;
    sink.finish()?;
    Ok(())
}

pub fn load(path: &Path) -> Result<Model> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(6));
    Ok(Model::load(
        path,
        &Options {
            threads,
            ..Default::default()
        },
    )?)
}
pub fn read(path: &Path) -> Result<Vec<f32>> {
    if path.metadata()?.len() > 64 * 1024 * 1024 {
        return Err("WAV exceeds 64 MiB".into());
    }
    let wav = telmo::wav::read(path)?;
    if !(8000..=192000).contains(&wav.sample_rate)
        || wav.samples.len() > 120 * wav.sample_rate as usize
    {
        return Err("Expected 8–192 kHz, up to two minutes".into());
    }
    Ok(telmo::resample::resample(
        &wav.samples,
        wav.sample_rate,
        16000,
    ))
}
pub fn voice(name: &str) -> Result<flite_rs::Engine> {
    let mut synth = flite_rs::Engine::new();
    if !synth.select_voice(name) {
        return Err(format!("Unknown voice {name}").into());
    }
    Ok(synth)
}
pub fn export(name: &str, text: &str, path: &Path) -> Result<()> {
    let audio = voice(name)?.synthesize(text);
    flite_rs::write_wav(&audio, &mut File::create_new(path)?)?;
    Ok(())
}

pub fn rms(samples: &[f32]) -> f32 {
    (samples.iter().map(|x| x * x).sum::<f32>() / samples.len().max(1) as f32).sqrt()
}
/// Locate one pause of at least 80ms with sufficient speech on both sides.
fn trailing_request(samples: &[f32]) -> Option<&[f32]> {
    let energy: Vec<_> = samples
        .as_chunks::<160>()
        .0
        .iter()
        .map(|f| rms(f))
        .collect();
    if !energy.iter().all(|v| v.is_finite()) {
        return None;
    }
    let quiet = (energy.iter().copied().fold(0.0, f32::max) * 0.1).min(0.01);
    let voiced = |s: &[f32]| s.iter().filter(|v| **v > quiet * 2.).take(8).count() == 8;
    let mut cut = None;
    let mut i = 0;
    while i < energy.len() {
        if energy[i] > quiet {
            i += 1;
            continue;
        }
        let start = i;
        while i < energy.len() && energy[i] <= quiet {
            i += 1
        }
        if i - start >= 8
            && voiced(&energy[start.saturating_sub(25)..start])
            && voiced(&energy[i..(i + 25).min(energy.len())])
        {
            if cut.is_some() {
                return None;
            }
            cut = Some((start + i) * 80)
        }
    }
    cut.map(|i| &samples[i..])
}
/// The shipped control router is trained on English. Parakeet can
/// switch scripts in short clips. Keep dictation and quoted text intact.
pub(crate) fn script_mismatch(text: &str) -> bool {
    text.chars().any(|ch| matches!(ch, '\u{0400}'..='\u{052f}'))
}

/// A short, mixed “no, no, stop” often ends in a foreign inflection.
/// Reuse the acoustic encoding, and only accept a second reading if both
/// the original and the biased result support a stop. Never promote an
/// alternate decode to an approval, ordinary command, or question.
pub(crate) fn overlap(model: &Model, samples: &[f32]) -> Result<String> {
    let Model::Parakeet(m) = model else {
        return recognize(model, samples, None, false);
    };
    if samples.is_empty() || !samples.iter().all(|s| s.is_finite()) {
        return Err("Invalid audio samples".into());
    }
    let mut timings = telmo::parakeet::Timings::default();
    let features = m.features(samples)?;
    let encoded = m.encode(
        &features.data,
        features.frames,
        &mut timings,
        &mut |_, _, _| {},
    );
    let text = |tokens: Vec<telmo::parakeet::Token>| {
        m.tokenizer()
            .decode(&tokens.iter().map(|t| t.id).collect::<Vec<_>>())
    };
    let original = text(m.decode(&encoded, &mut timings, None));
    if samples.len() <= 16000 * 4 && stop_candidate(&original) {
        let mut words = telmo::biasing::SpecialWords::new();
        words.set_boost(telmo::biasing::Boost::new(1.5, 4, 4., 2.)?);
        for word in ["stop", "no no", "please", "cancel"] {
            words.add(word)?;
        }
        let decoded = text(m.decode_biased(&encoded, &words, &mut timings));
        if crate::commands::urgent_stop(&crate::tools::normal(&decoded)) {
            return Ok(decoded);
        }
    }
    Ok(original)
}

fn stop_candidate(raw: &str) -> bool {
    let line = crate::tools::normal(raw);
    let line = crate::commands::address(&line, None).unwrap_or(&line);
    if crate::commands::urgent_stop(line) {
        return false;
    }
    let mut words = line
        .split_whitespace()
        .map(|w| w.trim_end_matches(['.', '!', '?']))
        .peekable();
    let mut refusals = 0;
    if words.peek() == Some(&"oh") {
        words.next();
    }
    while words.peek() == Some(&"no") && refusals < 5 {
        words.next();
        refusals += 1;
    }
    let Some(verb) = words.next() else {
        return false;
    };
    let plausible = verb.starts_with("stop") || verb.starts_with("stap");
    plausible
        && verb.len() <= 9
        && (refusals == 0 || refusals >= 2)
        && match words.next() {
            None => true,
            Some("him") => refusals >= 2 && words.next().is_none(),
            _ => false,
        }
}
pub(crate) fn repair_default_address(original: String, wake: Option<&str>) -> String {
    if matches!(wake, None | Some("hey burnos" | "hey burn os")) {
        default_address(original)
    } else {
        original
    }
}

/// Parakeet may render the spelled-out OS ending as one syllable. Match
/// only measured, complete tokens in the address position. A common phrase
/// such as "burn us", a review response and a dictated payload stay literal.
fn default_address(original: String) -> String {
    use crate::{commands::name_prefix, tools::normal};
    let lower = original.trim_start().to_ascii_lowercase();
    let (lead, rest) = if let Some(rest) = name_prefix(&lower, "hey") {
        ("Hey BurnOS", rest)
    } else if name_prefix(&lower, "burno s").is_some() {
        ("BurnOS", lower.as_str())
    } else {
        return original;
    };
    // Preserve the exact suffix from the recognizer, including its case.
    let Some(alias) = [
        "burno s",
        "burnoes",
        "burnoess",
        "burnois",
        "burnous",
        "bernoess",
        "bernous",
        "bernaues",
        "bern wess",
        "bernwess",
        "bernaus",
        "bern os",
    ]
    .into_iter()
    .find(|alias| {
        rest.strip_prefix(alias)
            .is_some_and(|s| s.is_empty() || s.starts_with([' ', '.', '!', '?', ',', ':', '—']))
    }) else {
        return original;
    };
    let suffix = &original[original.len() - (rest.len() - alias.len())..];
    let payload = normal(suffix.trim_start_matches([' ', '.', '!', '?', ',', ':', '—']));
    if payload.starts_with("confirm ")
        || matches!(payload.as_str(), "approve" | "yes" | "confirm" | "allow")
    {
        return original;
    }
    format!("{lead}{suffix}")
}

#[test]
fn only_a_whole_recognizer_address_can_be_repaired() {
    for (spoken, expected) in [
        ("Hey Burnoes.", "Hey BurnOS."),
        ("Hey Burnoess, type AcMe", "Hey BurnOS, type AcMe"),
        ("Hey Bernous, show models", "Hey BurnOS, show models"),
        ("Burno S, what time is it?", "BurnOS, what time is it?"),
        (
            "Hey Bernaues, listen normally",
            "Hey BurnOS, listen normally",
        ),
        ("Hey Bern OS, what time is it?", "Hey BurnOS, what time is it?"),
        ("Hey Bern OS.", "Hey BurnOS."),
    ] {
        assert_eq!(default_address(spoken.into()), expected);
    }
    for unchanged in [
        "Hey burn us a copy",
        "hey burnout",
        "hey burnoessence",
        "I said hey burnoes",
        "Hey Bernous, confirm blue green",
        "Hey Skydive, open settings.",
        "Hey Burnoes, yes",
        "burnous open Calculator",
        "hello",
        "hey burner",
        "Hey bern also open settings",
        "I said hey bern os",
    ] {
        assert_eq!(default_address(unchanged.into()), unchanged);
    }
}

pub fn recognize(
    model: &Model,
    samples: &[f32],
    wake: Option<&str>,
    dictating: bool,
) -> Result<String> {
    if samples.is_empty() || !samples.iter().all(|v| v.is_finite()) {
        return Err("Invalid audio samples".into());
    }
    let original = model.transcribe(samples)?.text;
    if !dictating && script_mismatch(&original) {
        // Parakeet TDT v3 can switch to Cyrillic on tightly-endpointed short
        // English clips. Pad both ends with 250 ms of silence and decode once
        // more before asking the speaker to repeat in English.
        let pad = 4000;
        let mut padded = Vec::with_capacity(samples.len() + pad * 2);
        padded.resize(pad, 0.);
        padded.extend_from_slice(samples);
        padded.resize(padded.len() + pad, 0.);
        if let Ok(alt) = model.transcribe(&padded)
            && !alt.text.trim().is_empty()
            && !script_mismatch(&alt.text)
        {
            return Ok(repair_default_address(alt.text, wake));
        }
    }
    if !dictating {
        return Ok(repair_default_address(original, wake));
    }
    if dictating
        && let Some(name) = wake
        && let Some(object) = crate::commands::ambiguous_stop(&original, name)
        && let Some(tail) = trailing_request(samples)
    {
        // Give Parakeet a full final blank region even with a short live endpoint.
        // This adds no capture delay. It never relaxes the exact command check.
        let mut padded = Vec::with_capacity(tail.len() + 1600);
        padded.extend_from_slice(tail);
        padded.resize(tail.len() + 1600, 0.);
        let Ok(alt) = model.transcribe(&padded) else {
            return Ok(original);
        };
        let alt = alt.text;
        let phrase = crate::tools::normal(&alt);
        if phrase.ends_with(&format!(" {object}")) && crate::commands::stops_typing(&phrase) {
            return Ok(alt);
        }
    }
    Ok(original)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn interruption_recheck_cannot_reinterpret_a_normal_request() {
        for line in [
            "Don't stop",
            "No need to stop",
            "No, start",
            "Stop the agent",
            "no no don't stop",
            "Hey Skydive stop",
            "No, no, no, stop!",
            "I bought a staple",
            "stop talking",
            "Confirm silver blue",
        ] {
            assert!(!stop_candidate(line), "{line}");
        }
        for line in ["No no no. Stoppen!", "Oh no no, stapen.", "Stape."] {
            assert!(stop_candidate(line), "{line}");
        }
    }

    #[test]
    fn invalid_levels_are_never_a_boundary() {
        assert_eq!(trailing_request(&[f32::NAN; 320]), None);
        assert_eq!(trailing_request(&[f32::INFINITY; 320]), None);
    }
}
