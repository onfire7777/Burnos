//! Offline batch-one inference for the original English Kokoro v0.19 pack.
//! Text normalization, pronunciation, chunking and playback belong to callers.
mod decoder;
mod encoder;
mod math;
mod source;
#[cfg(test)]
mod tests;
mod vocoder;
mod weights;

use decoder::Decoder;
use encoder::Encoder;
use std::path::Path;
use vocoder::Vocoder;
use weights::{Result, Weights};

pub const RATE: u32 = 24_000;
/// In the exact order of the pack's `speaker_names` metadata.
pub const VOICES: [&str; 11] = [
    "af",
    "af_bella",
    "af_nicole",
    "af_sarah",
    "af_sky",
    "am_adam",
    "am_michael",
    "bf_emma",
    "bf_isabella",
    "bm_george",
    "bm_lewis",
];

pub struct Kokoro {
    pool: rayon::ThreadPool,
    styles: Vec<f32>,
    encoder: Encoder,
    decoder: Decoder,
    vocoder: Vocoder,
}

impl Kokoro {
    /// Load the original model.onnx and voices.bin from the same directory.
    pub fn load(dir: &Path) -> Result<Self> {
        let styles = weights::styles(dir)?;
        let w = Weights::load(dir)?;
        // Leave CPU time for the microphone, Parakeet and desktop. Apple
        // Accelerate can also use internal workers for large projections.
        let cap = if math::portable_backend() { 6 } else { 4 };
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get().saturating_sub(2).clamp(1, cap));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("kokoro-{i}"))
            .build()
            .map_err(|e| format!("Cannot start Kokoro workers: {e}"))?;
        let model = Self {
            pool,
            styles,
            encoder: Encoder::load(&w)?,
            decoder: Decoder::load(&w)?,
            vocoder: Vocoder::load(&w)?,
        };
        w.finish()?;
        Ok(model)
    }

    /// Accept unpadded phoneme IDs from the v0.19 vocabulary. Return 24 kHz
    /// mono samples, or an empty vector if the caller interrupted generation.
    pub fn synthesize(
        &self,
        phonemes: &[u8],
        voice: usize,
        speed: f32,
        cancelled: impl Fn() -> bool + Sync,
    ) -> Result<Vec<f32>> {
        validate(phonemes, voice, speed)?;
        self.pool
            .install(|| self.render(phonemes, voice, speed, &cancelled))
    }

    fn render(
        &self,
        phonemes: &[u8],
        voice: usize,
        speed: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<f32>> {
        if cancelled() {
            return Ok(Vec::new());
        }
        let start = (voice * 511 + phonemes.len()) * 256;
        let style = &self.styles[start..start + 256];
        let mut tokens = vec![0; phonemes.len() + 2];
        tokens[1..=phonemes.len()].copy_from_slice(phonemes);
        let Some((encoding, durations)) =
            self.encoder
                .timing(&tokens, &style[128..], speed, cancelled)
        else {
            return Ok(Vec::new());
        };
        // Bound the largest intermediate activation before expanding time.
        if durations.iter().sum::<usize>() > 3600 {
            return Err(
                "Kokoro phrase exceeds 90 seconds. Split the text into shorter phrases.".into(),
            );
        }
        let run = || {
            let acoustic = self.encoder.acoustic(&tokens, cancelled)?;
            let (hidden, pitch) = self.decoder.apply(
                &encoding.repeat(&durations),
                &acoustic.repeat(&durations),
                style,
                cancelled,
            )?;
            self.vocoder.apply(hidden, &pitch, &style[..128], cancelled)
        };
        let Some(mut samples) = run() else {
            return Ok(Vec::new());
        };
        if cancelled() {
            return Ok(Vec::new());
        }
        if !samples.iter().all(|x| x.is_finite()) {
            return Err("Kokoro produced non-finite audio".into());
        }
        trim_edges(&mut samples);
        Ok(samples)
    }
}

fn validate(phonemes: &[u8], voice: usize, speed: f32) -> Result<()> {
    if voice >= VOICES.len() {
        return Err("Unknown Kokoro voice".into());
    }
    if !(0.5..=2.).contains(&speed) {
        return Err("Expected Kokoro speed from 0.5 to 2".into());
    }
    if !(1..=510).contains(&phonemes.len())
        || phonemes.iter().any(|id| !matches!(id, 1..=173 | 175..=177))
    {
        return Err("Expected 1–510 unpadded Kokoro phoneme IDs".into());
    }
    Ok(())
}

// The default style can produce over half a second of quiet before speech.
// Retain margins for low-energy consonants and leave internal pauses intact.
fn trim_edges(samples: &mut Vec<f32>) {
    let peak = samples.iter().map(|x| x.abs()).fold(0., f32::max);
    let threshold = (peak / 80.).clamp(0.001, 0.008);
    let active = |x: &f32| x.abs() >= threshold;
    if let (Some(first), Some(last)) = (
        samples.iter().position(active),
        samples.iter().rposition(active),
    ) {
        let orig_len = samples.len();
        let start = first.saturating_sub(RATE as usize * 60 / 1000);
        let end = (last + 1 + RATE as usize / 10).min(orig_len);
        samples.copy_within(start..end, 0);
        samples.truncate(end - start);
        // Smooth short 2 ms ramps at trimmed edges to eliminate click artifacts.
        let fade = (RATE as usize * 2 / 1000).min(samples.len() / 2);
        if start > 0 && fade > 0 {
            for (i, s) in samples[..fade].iter_mut().enumerate() {
                *s *= i as f32 / fade as f32;
            }
        }
        if end < orig_len && fade > 0 {
            let tail = samples.len() - fade;
            for (i, s) in samples[tail..].iter_mut().enumerate() {
                *s *= (fade - 1 - i) as f32 / fade as f32;
            }
        }
    }
    if peak > 0.99 {
        let scale = 0.99 / peak;
        for sample in samples {
            *sample *= scale;
        }
    }
}
