//! End-to-end with a real filesystem, two workers, and a restarted profile.
//! Voice fixtures never require a microphone, a cloud account or a model server.
mod common;
use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, Reply, View},
    store::{Role, Status},
};
use common::{ProfileDir, approval, spoken};
use std::time::{Duration, Instant};

fn open(dir: &ProfileDir) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("no-chat-model"),
        None,
        Desktop::new(Detached, true),
    )
}

fn wait(h: &mut Harness) {
    let start = Instant::now();
    while h.busy() {
        if let Some(reply) = h.poll() {
            assert_eq!(reply.card, Card::Task, "{reply:?}");
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn hear(h: &mut Harness, text: &str) -> Reply {
    let r = h.hear(text);
    println!("{text} → {}", r.text);
    r
}

fn session(mut say: impl FnMut(&mut Harness, &str) -> Result<Reply>) -> Result<()> {
    let dir = ProfileDir::fresh("voice-pair")?;
    let mut h = open(&dir)?;
    let draft = say(&mut h, "Write note sample saying Canary.")?;
    let confirm = approval(&draft);
    assert_eq!(say(&mut h, &confirm)?.card, Card::Note);
    let start = "Start two local agents, one to count the files and one to list files.";
    let pair = say(&mut h, start)?;
    assert!(
        matches!(pair.view,View::Tasks(ref p) if p.rows.len()==2),
        "{pair:?}"
    );
    wait(&mut h);
    assert!(
        say(&mut h, "Read the first agent.")?
            .text
            .contains("1 visible file")
    );
    assert!(
        say(&mut h, "Read the second agent.")?
            .text
            .contains("sample.md")
    );
    let both = say(&mut h, "Compare their results.")?;
    assert!(both.text.contains("1 visible file") && both.text.contains("sample.md"));
    assert_eq!(h.profile().history.len(), 0);
    drop(h);
    let mut h = open(&dir)?;
    let all = say(&mut h, "Show subagents.")?;
    assert!(matches!(all.view,View::Tasks(ref p) if p.rows.len()==2 && p.rows[0].id==1));
    assert!(
        say(&mut h, "Show the evidence for task one.")?
            .text
            .contains("Workspace read")
    );
    // Hold back delivery until after the two new voice controls. A real
    // run may already have completed at that point. A late result from
    // either superseded attempt must not replace the speaker's decision.
    assert!(matches!(say(&mut h, start)?.view, View::Tasks(_)));
    assert_eq!(
        say(&mut h, "Redirect the first agent to find Canary.")?.card,
        Card::Task
    );
    assert_eq!(say(&mut h, "Stop the other agent.")?.card, Card::Task);
    wait(&mut h);
    while h.poll().is_some() {}
    let jobs = &h.profile().jobs;
    assert_eq!(jobs.len(), 4);
    assert!(
        jobs.iter()
            .all(|j| j.role == Role::Agent && j.provider.is_none())
    );
    assert_eq!(jobs[2].run, 2);
    assert_eq!(jobs[2].status, Status::Finished);
    assert_eq!(jobs[3].status, Status::Cancelled);
    let answer = say(&mut h, "Read the first agent.")?;
    assert!(
        answer.text.contains("sample.md") && answer.text.to_lowercase().contains("canary"),
        "{answer:?}"
    );
    assert_eq!(h.profile().history.len(), 0);
    Ok(())
}

#[test]
fn start_direct_and_read_a_pair_without_a_model() -> Result<()> {
    session(|h, t| Ok(hear(h, t)))
}

#[test]
#[ignore = "requires BURNOS_MODELS"]
fn start_direct_and_read_a_pair_with_local_voice() -> Result<()> {
    session(spoken(hear)?)
}

#[test]
#[ignore = "requires the built-in BURNOS_QWEN model"]
fn local_followup_explains_the_report_without_turning_its_filename_into_a_cause() -> Result<()> {
    let dir = ProfileDir::fresh("result-reader")?;
    let mut h = Harness::open(
        &dir.0,
        std::env::var("BURNOS_QWEN")?.into(),
        None,
        Desktop::new(Detached, true),
    )?;
    std::fs::write(
        h.workspace.join("summary.txt"),
        "Build failed because the input folder was missing.\n",
    )?;
    h.hear("Start two local agents one to read file summary.txt and one to count files.");
    wait(&mut h);
    for (index, phrase) in [
        "Ask the first agent to explain why the build failed.",
        "Explain task one.",
    ]
    .into_iter()
    .enumerate()
    {
        let r = hear(&mut h, phrase);
        assert_eq!(r.card, Card::Task);
        let start = Instant::now();
        while h.busy() {
            if let Some(r) = h.poll() {
                assert_eq!(r.card, Card::Task);
            }
            assert!(start.elapsed() < Duration::from_secs(45));
            std::thread::sleep(Duration::from_millis(4));
        }
        let j = &h.profile().jobs[index + 2];
        assert!(j.provider.is_none());
        assert_eq!(
            (j.role.clone(), j.status.clone()),
            (Role::Agent, Status::Finished),
            "{j:?}"
        );
        assert_eq!(j.result_inputs, [(1, 1)]);
        let answer = j.result.to_ascii_lowercase();
        println!("Local explanation: {answer}");
        assert!(
            answer.contains("folder")
                && (answer.contains("missing") || answer.contains("not found")),
            "{answer}"
        );
        assert!(!answer.contains("summary.txt"), "{answer}");
        assert!(!h.has_pending());
    }
    assert!(h.profile().history.is_empty());
    assert!(
        h.hear("Review task three.")
            .text
            .contains("task 1, attempt 1")
    );
    Ok(())
}
