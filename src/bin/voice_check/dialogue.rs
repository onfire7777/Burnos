//! First audio on the production local model and Kokoro path, with no device
//! I/O, cloud requests or personal data. Start at the end of transcription.
use super::*;
use burnos::{
    desktop::{Desktop, Detached},
    harness::{Card, Harness},
    store,
};
use std::{path::Path, thread, time::Duration};

const QUESTIONS: &[&str] = &[
    "What is the capital of France?",
    "Why is the sky blue?",
    "Explain what a compiler does in two sentences.",
    "Explain in one sentence why ice floats on water.",
    "Tell me a two sentence story about a dog.",
    "What are two ways I can focus while studying?",
    "Which is bigger, the sun or the moon, and why?",
    "Describe a beach in two sentences.",
    "How do seeds grow into plants?",
    "What is an example of a palindrome?",
    "What is the difference between RAM and storage?",
    "Name two planets in our solar system.",
];

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn run(root: &Path) -> Result<()> {
    let path = std::env::temp_dir().join(format!(
        "burnos-dialogue-{}-{}",
        std::process::id(),
        store::now()
    ));
    std::fs::create_dir(&path)?;
    let temp = Scratch(path);
    store::private_dir(&temp.0)?;
    let mut h = Harness::open(
        &temp.0,
        root.join("qwen3.gguf"),
        None,
        Desktop::new(Detached, true),
    )?;
    if !std::env::args_os().skip(3).any(|v| v == "--whole") {
        h.enable_early_speech();
    }
    let mut synth = Synth::new(&root.join("kokoro"), 0)?;
    if std::env::args_os().skip(3).any(|v| v == "--prime") {
        let start = Instant::now();
        h.warm_builtin_chat()?
            .recv_timeout(Duration::from_secs(45))??;
        eprintln!("Startup chat preparation {:.1?}", start.elapsed());
    }
    println!("question\tfirst_text_ms\tfirst_pcm_ms\ttotal_ms\tclips\tpcm_sha256\tanswer");
    let mut failed = 0;
    'question: for (i, q) in QUESTIONS.iter().enumerate() {
        h.hear("New conversation");
        let started = Instant::now();
        let pending = h.hear(q);
        if pending.card != Card::Caption || !h.busy() {
            return Err(format!("Unexpected routing for question {}.", i + 1).into());
        }
        let mut first_text = None;
        let mut first_pcm = None;
        let mut answer = String::new();
        let mut bytes = vec![];
        let mut clips = 0;
        while h.busy() {
            if started.elapsed() > Duration::from_secs(90) {
                return Err("Conversation timed out".into());
            }
            let Some(reply) = h.poll() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            if reply.card == Card::Error {
                failed += 1;
                println!(
                    "{}\t-\t-\t{}\t0\t-\t{}",
                    i + 1,
                    started.elapsed().as_millis(),
                    reply.text
                );
                continue 'question;
            }
            if reply.card != Card::Caption {
                return Err(reply.text.into());
            }
            if reply.spoken.is_empty() {
                continue;
            }
            first_text.get_or_insert_with(|| started.elapsed());
            answer = reply.spoken;
            synth.speak_part(
                reply.delivery,
                &answer,
                0,
                100,
                || false,
                |clip| {
                    first_pcm.get_or_insert_with(|| started.elapsed());
                    clips += 1;
                    bytes.extend(clip.samples.iter().flat_map(|s| s.to_le_bytes()));
                    Ok(())
                },
            )?;
        }
        let total = started.elapsed();
        if bytes.is_empty() {
            return Err("Empty voice reply.".into());
        }
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            i + 1,
            first_text.ok_or("No text")?.as_millis(),
            first_pcm.ok_or("No audio")?.as_millis(),
            total.as_millis(),
            clips,
            burnos::hash_bytes(&bytes),
            answer.replace(['\n', '\t', '\r'], " ")
        );
    }
    if failed > 0 {
        return Err(format!("{failed} questions failed").into());
    }
    Ok(())
}
