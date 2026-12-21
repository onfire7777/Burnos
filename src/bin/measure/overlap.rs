//! Measure a real chat arriving during local text inference. All actions
//! remain unapproved. No speech, external accounts or user workspace.
use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness},
    store::{self, Role, Status},
};
use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
pub(super) fn measure() -> Result<()> {
    let args = std::env::args().collect::<Vec<_>>();
    let model = PathBuf::from(args.get(2).ok_or("measure --overlap model.gguf [runs]")?);
    let runs = args
        .get(3)
        .map_or(Ok(3), |n| n.parse::<usize>())?
        .clamp(1, 10);
    let mut synth = if args.iter().any(|a| a == "--audio") {
        Some(burnos::speaker::Synth::new(
            &model.parent().ok_or("Invalid model path")?.join("kokoro"),
            0,
        )?)
    } else {
        None
    };
    let dir = std::env::temp_dir().join(format!(
        "burnos-overlap-{}-{}",
        std::process::id(),
        store::now()
    ));
    std::fs::create_dir(&dir)?;
    let root = Temp(dir);
    store::private_dir(&root.0)?;
    let mut h = Harness::open(&root.0, model, None, Desktop::new(Detached, true))?;
    h.enable_early_speech();
    h.warm_builtin_chat()?
        .recv_timeout(Duration::from_secs(60))??;
    println!(
        "trial\tagents\tfirst_ms\tanswer_ms\tall_ms\tagents_busy_at_reply\toutputs\tpcm_ms\tpcm_sha256"
    );
    for n in 1..=runs {
        for count in [0, 1, 2] {
            h.hear("New conversation");
            let first = h.profile().next_id;
            let start = Instant::now();
            for line in [
                "Start an agent to answer this question. What is the capital of France?",
                "Start an agent to answer this question. How many days are there in a week?",
            ]
            .into_iter()
            .take(count)
            {
                let r = h.hear(line);
                if r.card != Card::Task {
                    return Err(format!("Agent rejected. {}", r.text).into());
                }
            }
            if count > 0 {
                while !h
                    .profile()
                    .jobs
                    .iter()
                    .any(|j| j.id == first && j.progress == "Thinking")
                {
                    h.poll();
                    if start.elapsed() > Duration::from_secs(30) || !h.busy() {
                        return Err("Agent did not reach inference".into());
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                thread::sleep(Duration::from_millis(120));
            }
            let talk_start = Instant::now();
            // Use a model request. Integer addition resolves locally.
            let r = h.hear("What is the capital of France?");
            if r.card != Card::Caption {
                return Err(format!("Chat rejected. {}", r.text).into());
            }
            let mut opening = None;
            let mut answer = None;
            let mut active = 0;
            let mut pcm = vec![];
            let mut first_pcm = None;
            while h.busy() {
                let voice = h.poll().filter(|r| r.card == Card::Caption);
                if voice.is_some() {
                    opening.get_or_insert(talk_start.elapsed());
                }
                let tasks = h.profile().jobs.iter().filter(|j| j.id >= first);
                if answer.is_none()
                    && tasks
                        .clone()
                        .any(|j| j.role == Role::Talk && j.status != Status::Running)
                {
                    answer = Some(talk_start.elapsed());
                    active = tasks
                        .filter(|j| j.role == Role::Agent && j.status == Status::Running)
                        .count();
                }
                if let (Some(s), Some(r)) = (&mut synth, voice) {
                    s.speak_part(
                        r.delivery,
                        &r.spoken,
                        0,
                        100,
                        || false,
                        |clip| {
                            first_pcm.get_or_insert(talk_start.elapsed());
                            pcm.extend(clip.samples.iter().flat_map(|s| s.to_le_bytes()));
                            Ok(())
                        },
                    )?;
                }
                if start.elapsed() > Duration::from_secs(100) {
                    return Err("Timed out".into());
                }
                thread::sleep(Duration::from_millis(2));
            }
            let tasks = &h.profile().jobs;
            let slice = &tasks[tasks.len() - count - 1..];
            let digest = slice
                .iter()
                .map(|j| {
                    format!(
                        "{:?}-{}",
                        j.status,
                        &burnos::hash_bytes(j.result.as_bytes())[..12]
                    )
                })
                .collect::<Vec<_>>();
            println!(
                "{n}\t{count}\t{}\t{}\t{}\t{active}\t{}\t{}\t{}",
                opening
                    .ok_or_else(|| format!("No voice text delivered. {slice:?}"))?
                    .as_millis(),
                answer.ok_or("No reply")?.as_millis(),
                start.elapsed().as_millis(),
                digest.join(","),
                first_pcm.map_or("-".into(), |t| t.as_millis().to_string()),
                if pcm.is_empty() {
                    "-".into()
                } else {
                    burnos::hash_bytes(&pcm)
                }
            );
            if synth.is_some() && pcm.is_empty()
                || h.has_pending()
                || slice.iter().any(|j| j.status != Status::Finished)
                || !slice
                    .last()
                    .is_some_and(|j| j.result.contains("four") || j.result.contains('4'))
            {
                return Err(format!("Unsuccessful trial. {slice:?}").into());
            }
        }
    }
    Ok(())
}
