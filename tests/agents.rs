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

#[test]
#[ignore = "requires the packaged local speech stack and intent model"]
fn natural_requests_use_the_same_voice_stack_as_setup() -> Result<()> {
    let dir = ProfileDir::fresh("natural-worker")?;
    let models = std::path::PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let mut h = Harness::open(
        &dir.0,
        models.join("qwen3.gguf"),
        None,
        Desktop::new(Detached, true),
    )?;
    let mut say = spoken(hear)?;
    let r = say(&mut h, "Would you mind pulling Discord up real quick?")?;
    assert!(r.text.contains("Preview only"), "{r:?}");
    let r = say(&mut h, "I need to adjust some preferences.")?;
    assert_eq!(r.card, Card::Settings, "{r:?}");
    let r = say(&mut h, "Let me know what branch we're currently on.")?;
    assert_eq!(r.card, Card::Approval, "{r:?}");
    assert!(r.text.contains("git branch --show-current"), "{r:?}");
    say(&mut h, "Cancel.")?;
    let r = say(&mut h, "Can you get another agent to list the files?")?;
    assert_eq!(r.card, Card::Task, "{r:?}");
    wait(&mut h);
    let job = h.profile().jobs.last().unwrap();
    assert_eq!(job.status, Status::Finished, "{job:?}");
    assert_eq!(job.result, "This folder is empty.");
    assert_eq!(job.role, Role::Agent);
    Ok(())
}

#[test]
#[ignore = "optional local application launch with an explicit test flag"]
fn spoken_request_launches_an_installed_app() -> Result<()> {
    if std::env::var("BURNOS_TEST_OPEN_DISCORD").as_deref() != Ok("1") {
        return Ok(());
    }
    let dir = ProfileDir::fresh("natural-launch")?;
    let models = std::path::PathBuf::from(std::env::var("BURNOS_MODELS")?);
    let mut h = Harness::open(
        &dir.0,
        models.join("qwen3.gguf"),
        None,
        burnos::platform::desktop(false),
    )?;
    let mut say = spoken(|h, text| {
        assert_eq!(
            burnos::tools::normal(text),
            "would you mind pulling discord up real quick"
        );
        let t = Instant::now();
        let mut r = hear(h, text);
        while h.busy() {
            if let Some(last) = h.poll() {
                r = last
            }
            assert!(t.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(2));
        }
        println!("Application receipt after {:.2?}: {}", t.elapsed(), r.text);
        r
    })?;
    let r = say(&mut h, "Would you mind pulling Discord up real quick?")?;
    assert_eq!(r.spoken, "Discord is in front.", "{r:?}");
    assert!(h.profile().jobs.is_empty());
    Ok(())
}

// The same request must still deliver a bounded local result when chat
// inference is unavailable. Check effects and evidence, not just card names.
fn project_questions(model: Option<std::path::PathBuf>) -> Result<()> {
    let dir = ProfileDir::fresh("project-questions")?;
    let mut h = Harness::open(
        &dir.0,
        model.unwrap_or_else(|| dir.0.join("no-chat-model")),
        None,
        Desktop::new(Detached, true),
    )?;
    let manifest = h.workspace.join("Cargo.toml");
    std::fs::write(
        &manifest,
        "[package]\nname = 'catalogue'\nversion = '1.7.2-beta.1'\n[dependencies]\nexample = {version = '5.0.1'}\n",
    )?;
    std::fs::write(
        h.workspace.join("one.md"),
        "TODO: yes\nAnother todo and TODO.\n",
    )?;
    std::fs::write(h.workspace.join(".hidden"), "TODO\n")?;
    for (line, expected) in [
        (
            "Could you search my files for TODO and count them?",
            "3 matches in 1 file",
        ),
        (
            "Can you look inside Cargo.toml and tell me the package version?",
            "1.7.2-beta.1",
        ),
        (
            "Have a helper count the files in this workspace.",
            "2 visible files",
        ),
    ] {
        let r = hear(&mut h, line);
        assert_eq!(r.card, Card::Task, "{r:?}");
        let start = Instant::now();
        let mut result = None;
        while h.busy() {
            if let Some(r) = h.poll() {
                result = Some(r);
            }
            assert!(start.elapsed() < Duration::from_secs(6));
            std::thread::sleep(Duration::from_millis(2));
        }
        let r = result.expect("show the outcome");
        eprintln!("Result {} | {}", r.text, r.spoken);
        assert!(
            matches!(r.view, View::Outcome { success: true, .. })
                && r.text.contains(expected)
                && r.spoken.contains(expected),
            "{r:?}"
        );
        let job = h.profile().jobs.last().unwrap();
        assert!(
            job.provider.is_none() && job.status == Status::Finished && !job.evidence.is_empty()
        );
    }
    let tests = hear(
        &mut h,
        "Can you check why the tests are failing in this repo?",
    );
    assert_eq!(tests.card, Card::Approval, "{tests:?}");
    assert!(tests.text.contains("cargo test --locked"), "{tests:?}");
    h.hear("Cancel");
    let add = hear(&mut h, "Add reviewing the release notes to my checklist.");
    assert_eq!(add.card, Card::Approval, "{add:?}");
    assert!(
        add.text.contains("reviewing the release notes") && !add.text.contains("to my checklist"),
        "{add:?}"
    );
    h.hear(&approval(&add));
    assert!(
        h.hear("Show my plan")
            .text
            .contains("reviewing the release notes")
    );
    assert_eq!(h.hear("Can you open a shell for me?").card, Card::Terminal);
    assert!(!h.workspace.join("target").exists());
    assert_eq!(h.profile().jobs.len(), 3);
    Ok(())
}

#[test]
fn project_questions_work_without_any_models() -> Result<()> {
    project_questions(None)
}

#[test]
#[ignore = "requires packaged BURNOS_MODELS intent model"]
fn project_questions_work_with_the_installed_router() -> Result<()> {
    project_questions(Some(
        std::path::PathBuf::from(std::env::var("BURNOS_MODELS")?).join("missing-chat"),
    ))
}
