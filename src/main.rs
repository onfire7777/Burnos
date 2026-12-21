use burnos::{Result, speech};
use std::{path::Path, time::Instant};
fn main() -> Result<()> {
    let a = std::env::args().skip(1).collect::<Vec<_>>();
    match a.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["ask", path, text @ ..] if !text.is_empty() => println!(
            "{}",
            burnos::brain::Brain::load(Path::new(path))?.ask(&text.join(" "))?
        ),
        ["preview", out] => burnos::orb::preview(Path::new(out))?,
        ["pack", source, out] => speech::prepare(Path::new(source), Path::new(out))?,
        ["synthesize", name, out, words @ ..] if !words.is_empty() => {
            speech::export(name, &words.join(" "), Path::new(out))?
        }
        ["transcribe", pack, files @ ..] if !files.is_empty() => {
            let t = Instant::now();
            let model = speech::load(Path::new(pack))?;
            eprintln!(
                "{} • {} threads • {:.2?} load",
                model.name(),
                model.threads(),
                t.elapsed()
            );
            for file in files {
                let audio = speech::read(Path::new(file))?;
                let t = Instant::now();
                let result = model.transcribe(&audio)?;
                println!(
                    "{file} • {:.2}s • {:.2?} • {}",
                    audio.len() as f32 / 16000.,
                    t.elapsed(),
                    result.text
                );
            }
        }
        _ => {
            return Err(
                "Use pack DIR OUT.pack, synthesize VOICE OUT.wav WORDS, or transcribe MODEL WAV…"
                    .into(),
            );
        }
    }
    Ok(())
}
