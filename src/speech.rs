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
    fn invalid_levels_are_never_a_boundary() {
        assert_eq!(trailing_request(&[f32::NAN; 320]), None);
        assert_eq!(trailing_request(&[f32::INFINITY; 320]), None);
    }
}
