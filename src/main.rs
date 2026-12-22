#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
use burnos::{Result, speech};
use std::{path::Path, time::Instant};
fn replay(dir: &str, model: &str, runtime: Option<&str>, lines: &[&str]) -> Result<()> {
    use burnos::{
        desktop::{Desktop, Detached},
        harness::{Harness, Reply},
    };
    use std::{io::BufRead, time::Duration};
    let mut h = Harness::open(
        Path::new(dir),
        model.into(),
        None,
        Desktop::new(Detached, true),
    )?;
    if let Some(runtime) = runtime {
        h.attach_memory(runtime.into());
    }
    let print = |r: Reply| println!("{} | {}", r.card.title(), r.text);
    let mut say = |line: &str| -> Result<()> {
        let start = Instant::now();
        print(h.hear(line));
        while h.busy() {
            if let Some(r) = h.poll() {
                print(r)
            }
            if start.elapsed() > Duration::from_secs(190) {
                h.hard_stop();
                return Err("Timed out".into());
            }
            std::thread::sleep(Duration::from_millis(2))
        }
        eprintln!("{:.2?}", start.elapsed());
        Ok(())
    };
    if lines.is_empty() {
        for line in std::io::stdin().lock().lines() {
            say(&line?)?
        }
    } else {
        for line in lines {
            say(line)?
        }
    }
    Ok(())
}
fn main() -> Result<()> {
    // SAFETY: First operation in main, before starting any workers.
    unsafe { burnos::brain::initialize_cpu() };
    let a = std::env::args().skip(1).collect::<Vec<_>>();
    match a.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        #[cfg(any(target_os = "macos", windows))]
        [] => burnos::app::run(burnos::app::Launch {
            limit: None,
            wav: None,
        })?,
        #[cfg(any(target_os = "macos", windows))]
        ["rehearse", seconds, files @ ..] => burnos::app::run(burnos::app::Launch {
            limit: Some(std::time::Duration::from_secs(seconds.parse()?)),
            wav: files.first().map(std::path::PathBuf::from),
        })?,
        #[cfg(all(debug_assertions, target_os = "macos"))]
        ["test-local-controls"] => burnos::platform::ax::test_local_controls()?,
        #[cfg(debug_assertions)]
        ["test-key-field"] => {
            println!(
                "Private test field accepted synthetic input: {}",
                burnos::app::check_key_prompt()?
            );
        }
        ["replay", dir, model, lines @ ..] => replay(dir, model, None, lines)?,
        ["replay-memory", dir, model, runtime, lines @ ..] => {
            replay(dir, model, Some(runtime), lines)?
        }
        ["ask", path, text @ ..] if !text.is_empty() => println!(
            "{}",
            burnos::brain::Brain::load(Path::new(path))?.ask(&text.join(" "))?
        ),
        ["--version"] => {
            println!("BurnOS {}", env!("CARGO_PKG_VERSION"));
            if let Some(id) = burnos::platform::build::ID {
                if burnos::platform::build::current().is_none() {
                    return Err("Invalid embedded build ID".into());
                }
                println!("{id}");
            }
        }
        ["cards", dir] => burnos::ui::preview(Path::new(dir))?,
        ["preview", out] => burnos::orb::preview(Path::new(out))?,
        ["pack", source, out] => speech::prepare(Path::new(source), Path::new(out))?,
        ["voice", name, out, words @ ..] if !words.is_empty() => burnos::speaker::export(
            &burnos::app::resources()?,
            name,
            &words.join(" "),
            Path::new(out),
        )?,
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
