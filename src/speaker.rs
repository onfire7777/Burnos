//! Offline speech generation. Each call yields complete clauses so playback
//! of the first clause can overlap synthesis of the next. The packaged cues
//! contain only fixed app text. No user request or response is cached to disk.
mod cue_identity;
use crate::{
    Result, hash_bytes,
    kokoro::{Kokoro, RATE, VOICES},
    phonemes::English,
};
use flite_rs::Audio;
use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

pub const NAMES: [&str; 11] = [
    "Original", "Bella", "Nicole", "Sarah", "Sky", "Adam", "Michael", "Emma", "Isabella", "George",
    "Lewis",
];
pub const HELLO: &str = "Hi, I’m BurnOS. I’m running on this computer. What can I help with?";
pub const READY: &str = "I hear you. What would you like to do first?";
pub const SETUP: &str = "We can start here without an account. You can change my voice or connect another model whenever you like.";
pub const SETTINGS: &str = "You can change my voice, volume, or how long I wait when you pause.";
pub const PREVIEW: &str = "Here’s how I sound. Would you like to keep this voice?";
pub const CONFIRM: &str = "I'll use this voice from now on.";
const CUES: &[&str] = &[
    HELLO,
    READY,
    SETUP,
    SETTINGS,
    "I hear you.",
    "Listening.",
    "Settings saved.",
    "Stopped.",
];

pub fn voice_id(name: &str) -> Option<usize> {
    VOICES.iter().position(|&key| key == name)
}

pub fn choice(name: &str) -> Option<usize> {
    let normalized = name.strip_prefix("number ").unwrap_or(name);
    let normalized = match normalized {
        "default" | "original voice" => "original",
        "sara" => "sarah",
        "skye" => "sky",
        "louis" => "lewis",
        other => other,
    };
    NAMES
        .iter()
        .position(|s| s.eq_ignore_ascii_case(normalized))
        .or_else(|| {
            crate::tools::number(normalized)?
                .checked_sub(1)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n < VOICES.len())
        })
}

/// Only a foreground conversation may have an audible opening. A finished
/// answer retains its complete text for captions, history and readback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Delivery {
    #[default]
    Whole,
    Opening(u64, u64),
    Finish(u64, u64),
}

pub struct Synth {
    opening: Option<(u64, u64, String)>,
    voice: Kokoro,
    english: English,
}
impl Synth {
    pub fn new(dir: &Path, voice: usize) -> Result<Self> {
        // Voice data and the language lexicon have no ordering dependency.
        let (model, english) = std::thread::scope(|s| {
            let task = s.spawn(move || English::new(voice));
            (Kokoro::load(dir), task.join())
        });
        Ok(Self {
            opening: None,
            voice: model?,
            english: english.map_err(|_| "The pronunciation dictionary failed to load")??,
        })
    }

    pub fn speak(
        &mut self,
        text: &str,
        index: usize,
        speed: u16,
        cancelled: impl Fn() -> bool + Sync,
        output: impl FnMut(Audio) -> Result<()>,
    ) -> Result<()> {
        self.speak_part(Delivery::Whole, text, index, speed, cancelled, output)
    }

    pub(crate) fn note_opening(&mut self, job: u64, run: u64, text: &str) {
        self.opening = Some((job, run, text.into()));
    }

    pub fn speak_part(
        &mut self,
        delivery: Delivery,
        text: &str,
        index: usize,
        speed: u16,
        cancelled: impl Fn() -> bool + Sync,
        mut output: impl FnMut(Audio) -> Result<()>,
    ) -> Result<()> {
        if cancelled() {
            return Ok(());
        }
        self.english.select(index)?;
        let earlier = self.opening.take();
        let mut parts = match self.english.chunks(text) {
            Ok(parts) => parts,
            Err(e) if e.to_string() == "No English words to speak." => return Ok(()),
            Err(e) => return Err(e),
        };
        if let Delivery::Finish(job, run) = delivery
            && let Some((id, attempt, opening)) = earlier
            && (job, run) == (id, attempt)
            && let Some(rest) = text.strip_prefix(&opening)
        {
            if rest.trim().is_empty() {
                return Ok(());
            }
            // Keep the same prosody as a single, complete utterance. A G2P
            // tag can change with extra context, so check the actual phonemes.
            let head = match self.english.chunks(&opening) {
                Ok(h) => h,
                Err(e) if e.to_string() == "No English words to speak." => vec![],
                Err(e) => return Err(e),
            };
            if !head.is_empty() && parts.starts_with(&head) {
                parts.drain(..head.len());
            } else {
                // Already played words must never be pronounced a second time.
                parts = match self.english.chunks(rest.trim_start()) {
                    Ok(p) => p,
                    Err(e) if e.to_string() == "No English words to speak." => return Ok(()),
                    Err(e) => return Err(e),
                };
            }
        }
        for part in parts {
            if cancelled() {
                break;
            }
            let samples = self
                .voice
                .synthesize(&part, index, speed as f32 / 100., &cancelled)?;
            if cancelled() || samples.is_empty() {
                break;
            }
            let audio = Audio {
                sample_rate: RATE,
                samples: samples
                    .into_iter()
                    .map(|x| (x * 32767.).round() as i16)
                    .collect(),
            };
            output(audio)?;
        }
        if let Delivery::Opening(job, run) = delivery
            && !cancelled()
        {
            self.opening = Some((job, run, text.into()));
        }
        Ok(())
    }
    pub fn render(&mut self, text: &str, index: usize, speed: u16) -> Result<Audio> {
        let mut joined = Audio {
            samples: Vec::new(),
            sample_rate: RATE,
        };
        self.speak(
            text,
            index,
            speed,
            || false,
            |clip| {
                joined.samples.extend(clip.samples);
                Ok(())
            },
        )?;
        Ok(joined)
    }
}

fn cue_path(root: &Path, index: usize, speed: u16, text: &str) -> Option<PathBuf> {
    if speed != 100
        || index >= VOICES.len()
        || !(index == 0 && CUES.contains(&text) || text == PREVIEW || text == CONFIRM)
    {
        return None;
    }
    let key = hash_bytes(format!("v019/{index}/{text}").as_bytes());
    Some(root.join("cues").join(format!("{key}.pcm")))
}

pub fn cue(root: &Path, index: usize, speed: u16, text: &str) -> Option<Audio> {
    let request = cue_identity::CueRequest::standard(index, speed, text);
    match cue_identity::resolve_cue_file(root, &request) {
        Ok(cue_identity::CueResolution::CacheHit(clip)) => Some(Audio {
            samples: clip.samples,
            sample_rate: clip.sample_rate,
        }),
        // A missing or mismatched cue, including a legacy unbound file, falls
        // back to the live render for this same requested voice.
        _ => None,
    }
}

pub fn prepare(root: &Path) -> Result<()> {
    fs::create_dir_all(root.join("cues"))?;
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    for (index, &voice) in VOICES.iter().enumerate() {
        let prompts = if index == 0 { CUES } else { &[] };
        for text in prompts.iter().copied().chain([PREVIEW, CONFIRM]) {
            let audio = synth.render(text, index, 100)?;
            let identity = cue_identity::CueIdentity::fixed(index, 100, RATE, text)
                .map_err(|e| format!("Unexpected cue: {e:?}"))?;
            let encoded = cue_identity::encode_cue(&identity, &audio.samples)
                .map_err(|e| format!("Could not bind voice cue for {voice}: {e:?}"))?;
            let path = identity.cache_path(root);
            let mut file = File::create_new(path)?;
            file.write_all(&encoded)?;
            drop(file);
            if cue(root, index, 100, text).is_none_or(|a| a.samples != audio.samples) {
                return Err(format!("Could not verify voice cue for {voice}").into());
            }
        }
    }
    Ok(())
}

pub fn export(root: &Path, name: &str, text: &str, destination: &Path) -> Result<()> {
    let index = voice_id(name)
        .or_else(|| choice(name))
        .ok_or("Unknown Kokoro voice")?;
    let load = std::time::Instant::now();
    let mut synth = Synth::new(&root.join("kokoro"), index)?;
    let loaded = load.elapsed();
    let start = std::time::Instant::now();
    let mut samples = vec![];
    let mut first = None;
    synth.speak(
        text,
        index,
        100,
        || false,
        |part| {
            first.get_or_insert(start.elapsed());
            samples.extend(part.samples);
            Ok(())
        },
    )?;
    let wave = Audio {
        samples,
        sample_rate: RATE,
    };
    eprintln!(
        "Kokoro {} • load {:.1?} • first clause {:.1?} • total {:.1?} • audio {:.2}s",
        VOICES[index],
        loaded,
        first.ok_or("No speech generated")?,
        start.elapsed(),
        wave.duration_seconds()
    );
    flite_rs::write_wav(&wave, &mut File::create_new(destination)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "uses original Kokoro data at BURNOS_KOKORO"]
    fn same_audio_and_no_repeated_words_after_early_speech() -> Result<()> {
        let mut synth = Synth::new(Path::new(&std::env::var("BURNOS_KOKORO")?), 0)?;
        for (index, opening, end) in [
            (0, "The sun is a star.", " It lights the Earth."),
            (8, "When the sky gets dark,", " the stars come out."),
        ] {
            let full = format!("{opening}{end}");
            let baseline = synth.render(&full, index, 100)?;
            let mut received = Vec::new();
            for (delivery, text) in [
                (Delivery::Opening(3, 2), opening),
                (Delivery::Finish(3, 2), &full),
            ] {
                synth.speak_part(
                    delivery,
                    text,
                    index,
                    100,
                    || false,
                    |clip| {
                        received.extend(clip.samples);
                        Ok(())
                    },
                )?;
                assert!(!received.is_empty());
            }
            assert!(
                received == baseline.samples,
                "different speech on voice {index}"
            );
        }
        Ok(())
    }

    #[test]
    fn choices_and_cues_are_bound_to_original_voice_and_speed() {
        for (i, name) in NAMES.iter().enumerate() {
            assert_eq!(choice(name), Some(i));
            assert_eq!(choice(&(i + 1).to_string()), Some(i));
            assert_eq!(voice_id(VOICES[i]), Some(i));
        }
        assert_eq!(choice("zero"), None);
        assert_eq!(choice("twelve"), None);
        assert!(cue_path(Path::new("."), 0, 100, HELLO).is_some());
        assert!(cue_path(Path::new("."), 1, 100, HELLO).is_none());
        assert!(cue_path(Path::new("."), 0, 120, HELLO).is_none());
        assert!(cue_path(Path::new("."), 0, 100, "A private answer").is_none());
    }

    #[test]
    #[ignore = "requires original voice weights and a Parakeet pack"]
    fn full_text_to_voice_to_words() -> Result<()> {
        use crate::{speech, tools::normal};
        let mut synth = Synth::new(Path::new(&std::env::var("BURNOS_KOKORO")?), 0)?;
        let recognizer = speech::load(Path::new(&std::env::var("BURNOS_TEST_PACK")?))?;
        let mut failures = vec![];
        for (i, &name) in VOICES.iter().enumerate() {
            let phrases: &[&str] = if i == 0 {
                &[
                    "Open settings.",
                    "Stop transcription.",
                    "Check the battery.",
                    "I hear you.",
                    "Start a task.",
                    "Set volume to fifty.",
                ]
            } else {
                &["Open settings.", "Check the battery."]
            };
            for &text in phrases {
                let start = std::time::Instant::now();
                let audio = synth.render(text, i, 100)?;
                let elapsed = start.elapsed();
                let samples = audio
                    .samples
                    .iter()
                    .map(|v| *v as f32 / 32768.)
                    .collect::<Vec<_>>();
                let pcm = telmo::resample::resample(&samples, RATE, 16000);
                let words = recognizer.transcribe(&pcm)?.text;
                eprintln!(
                    "{} {text} → {words} • {:.2}s in {elapsed:.1?}",
                    name,
                    audio.duration_seconds()
                );
                if normal(text).replace("fifty", "50") != normal(&words).replace("fifty", "50") {
                    failures.push((name, text, words));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:?}");
        Ok(())
    }
}
