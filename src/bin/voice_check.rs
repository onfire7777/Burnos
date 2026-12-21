//! Render the same corpus through all packaged voices. Compare transcription
//! on raw speech, zero-padded speech and the exact production endpoint policy.
//! No speaker, microphone, saved conversations or executed commands.
#[path = "voice_check/dialogue.rs"]
mod dialogue;
use burnos::{
    Result,
    kokoro::VOICES,
    speaker::Synth,
    speech,
    store::Profile,
    vad::{self, VoiceDetector},
};
use std::{path::PathBuf, time::Instant};

const PHRASES: [&str; 19] = [
    "Open settings.",
    "Open settings",
    "Check the battery.",
    "Save the meeting notes.",
    "I hear you.",
    "Open a letter.",
    "Read that back.",
    "Set a timer.",
    "Set volume to fifty.",
    "Start a task.",
    "Start dictation.",
    "Stop listening.",
    "Stop transcription.",
    "Tell me the weather.",
    "Join the call.",
    "Change the page.",
    "Choose a voice.",
    "Open a new project.",
    "Just a moment.",
];

const TASKS: &[&str] = &[
    "Read the first agent.",
    "Read task twenty three.",
    "Redirect the first agent to find Canary.",
    "Read that back.",
    "I read the letter yesterday.",
    "We need to feed the cat.",
    "Did you read my message?",
    "Show my agents.",
    "Stop the second agent.",
];

fn normal(text: &str) -> String {
    text.to_ascii_lowercase()
        .replace("fifty", "50")
        .replace("twenty three", "23")
        .replace("twenty-three", "23")
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn transcribe(model: &telmo::Model, clips: &[Vec<f32>]) -> Result<String> {
    let turns = clips
        .iter()
        .map(|clip| speech::recognize(model, clip, None, false))
        .collect::<Result<Vec<_>>>()?;
    Ok(turns.join(" / ").replace(['\n', '\t', '\r'], " "))
}

// Replay a WAV at capture speed on the application's own worker threads.
// The voice input closes before the next file. No transcript is dispatched.
fn replay(root: PathBuf, files: Vec<PathBuf>) -> Result<()> {
    use burnos::voice::{Event, Source, Voice};
    use std::{thread, time::Duration};
    if files.is_empty() {
        return Err("Supply at least one WAV".into());
    }
    let p = Profile::default();
    let voice = Voice::start(root, &p, false);
    let mut loaded = false;
    println!("clip\taudio_ms\treplay_ms\tpost_endpoint_us\ttext\treused");
    for path in files {
        let samples = speech::read(&path)?;
        let duration = samples.len() / 16;
        if duration > 30000 {
            return Err("Use a single short utterance".into());
        }
        let start = Instant::now();
        let mut ready = None;
        voice.connect(Source::Recording(path.clone()));
        loop {
            if start.elapsed().as_secs() > 45 {
                return Err("Recording did not yield a turn".into());
            }
            match voice.poll() {
                None => thread::sleep(Duration::from_millis(1)),
                Some(Event::Loaded(_)) => loaded = true,
                Some(Event::Ready(_)) => ready = Some(Instant::now()),
                Some(Event::Heard {
                    line,
                    decode,
                    reused,
                    ..
                }) if loaded => {
                    let total = ready.ok_or("Missing start time")?.elapsed();
                    println!(
                        "{}\t{duration}\t{}\t{}\t{}\t{reused}",
                        path.file_name().unwrap_or_default().to_string_lossy(),
                        total.as_millis(),
                        decode.as_micros(),
                        line.replace(['\t', '\r', '\n'], " ")
                    );
                    break;
                }
                Some(event) => return Err(format!("Recording failed. {event:?}").into()),
            }
        }
        voice.close();
    }
    Ok(())
}

fn main() -> Result<()> {
    // SAFETY: First operation in main, before starting any workers.
    unsafe { burnos::brain::initialize_cpu() };
    let root = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("Supply the models directory")?,
    );
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--dialogue")) {
        return dialogue::run(&root);
    }
    if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--replay")) {
        return replay(
            root,
            std::env::args_os().skip(3).map(PathBuf::from).collect(),
        );
    }
    let phrases = if std::env::args_os().nth(2).as_deref() == Some(std::ffi::OsStr::new("--agents"))
    {
        TASKS
    } else {
        &PHRASES[..]
    };
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    let recognizer = speech::load(&root.join("parakeet.pack"))?;
    let mut vad = VoiceDetector::load(&root.join(vad::MODEL_FILE))?;
    let p = Profile::default();
    let mut totals = [0; 3];
    let mut matched = 0;
    let mut timings = Vec::new();
    println!(
        "voice\ttext\trender_us\tduration_ms\traw\tpadded\tturns\tendpoint\tdecode_us\traw_ok\tpadded_ok\tendpoint_ok\tpreview_match"
    );
    for (index, voice) in VOICES.iter().enumerate() {
        let mut counts = [0; 3];
        for &phrase in phrases {
            let t = Instant::now();
            let audio = synth.render(phrase, index, 100)?;
            let render = t.elapsed().as_micros();
            let pcm: Vec<_> = audio
                .samples
                .into_iter()
                .map(|x| x as f32 / 32768.)
                .collect();
            let mut signal = telmo::resample::resample(&pcm, audio.sample_rate, 16000);
            let duration = signal.len() / 16;
            let raw = transcribe(&recognizer, std::slice::from_ref(&signal))?;
            signal.resize(signal.len() + 8000, 0.);
            let padded = transcribe(&recognizer, std::slice::from_ref(&signal))?;
            // Feed 20 ms frames after half a second of leading quiet. Include
            // another second of silence after the padding so VAD can release.
            let mut room = vec![0.; 8000];
            room.extend(signal);
            room.resize(room.len() + 16000, 0.);
            vad.reset();
            let mut clips = Vec::new();
            let mut preview = None;
            for f in room.chunks(320) {
                if let Some(clip) = vad.push(f, p.threshold, p.pause_ms) {
                    clips.push(clip);
                } else if let Some(early) = vad.take_preview(p.pause_ms) {
                    preview = Some(early);
                }
            }
            let hit = clips.len() == 1
                && preview.is_some_and(|v| {
                    v.len() == clips[0].len()
                        && v.iter()
                            .zip(&clips[0])
                            .all(|(a, b)| a.to_bits() == b.to_bits())
                });
            matched += usize::from(hit);
            let t = Instant::now();
            let endpoint = transcribe(&recognizer, &clips)?;
            let decode = t.elapsed().as_micros();
            if clips.len() == 1 {
                timings.push(decode);
            }
            let good = [&raw, &padded, &endpoint].map(|s| normal(s) == normal(phrase));
            let [ra, pa, ep] = [good[0], good[1], good[2] && clips.len() == 1];
            for (i, ok) in [ra, pa, ep].into_iter().enumerate() {
                counts[i] += usize::from(ok);
                totals[i] += usize::from(ok);
            }
            println!(
                "{voice}\t{phrase}\t{render}\t{duration}\t{raw}\t{padded}\t{}\t{endpoint}\t{decode}\t{ra}\t{pa}\t{ep}\t{hit}",
                clips.len()
            );
        }
        eprintln!(
            "{voice} exact raw, padded, segmented {counts:?} of {}",
            phrases.len()
        );
    }
    eprintln!("All voices {totals:?} of {}", phrases.len() * VOICES.len());
    eprintln!("Identical preview waveforms {matched}");
    if timings.is_empty() {
        return Err("No single utterances detected".into());
    }
    timings.sort_unstable();
    for p in [50, 95, 99, 100] {
        eprintln!(
            "Endpoint recognition p{p} {} us",
            timings[(timings.len() * p).div_ceil(100) - 1]
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalization_retains_added_words() {
        assert_eq!(normal("Set volume to fifty."), normal("Set volume to 50!"));
        assert_ne!(normal("Open a letter."), normal("Open a letter for me."));
    }
}
