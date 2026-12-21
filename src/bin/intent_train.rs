//! Build the intent heads offline, then optionally score held-out sentences from stdin.
use burnos::{
    Result,
    intent::{MODEL, train},
};
use std::{io, path::Path, time::Instant};
fn main() -> Result<()> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [models, source, out] = args.as_slice() else {
        return Err("intent_train MODELS CORPUS NEW_HEAD_FILE < held-out.txt".into());
    };
    let path = Path::new(out);
    if path.try_exists()? {
        return Err("Choose a new output file".into());
    }
    let start = Instant::now();
    let (model, count) = train::fit(
        &Path::new(models).join(MODEL),
        &std::fs::read_to_string(source)?,
    )?;
    train::export(&model, path)?;
    eprintln!(
        "Fitted {count} examples in {:.2?}. Head digest {}",
        start.elapsed(),
        burnos::hash_file(path)?
    );
    let mut console = std::env::var_os("BURNOS_CONSOLE_PROBES")
        .map(std::fs::File::create_new)
        .transpose()?;
    let mut dialogue = std::env::var_os("BURNOS_DIALOGUE_PROBES")
        .map(std::fs::File::create_new)
        .transpose()?;
    for line in io::stdin().lines() {
        let line = line?;
        let start = Instant::now();
        if let Some(p) = model.predict(&line) {
            if let Some(out) = &mut dialogue {
                use std::io::Write;
                writeln!(
                    out,
                    "{:.3}\t{:?}\t{:.3}\t{}",
                    p.conversation, p.intent, p.score, line
                )?;
            }
            if let (Some(out), Some(t)) = (&mut console, &p.console) {
                use std::io::Write;
                writeln!(
                    out,
                    "{:?}\t{:.3}\t{:.3}\t{:?}\t{}\t{}\t{}\t{}",
                    t.intent,
                    t.score,
                    t.margin,
                    t.runner_up,
                    t.target.as_deref().unwrap_or_default(),
                    t.value.as_deref().unwrap_or_default(),
                    start.elapsed().as_micros(),
                    line
                )?;
            }
            println!(
                "{:?}\t{:.3}\t{:.3}\t{:?}\t{}\t{}\t{}\t{}",
                p.intent,
                p.score,
                p.margin,
                p.runner_up,
                p.target.as_deref().unwrap_or_default(),
                p.value.as_deref().unwrap_or_default(),
                start.elapsed().as_micros(),
                line
            );
        }
    }
    Ok(())
}
