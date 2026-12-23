//! Offline regressions: evaluate what a turn did, not the role selected for it.
#[allow(dead_code)]
mod common;

use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, View},
    store::{Dialogue, Profile, Status},
};
use common::ProfileDir;
use std::{
    fs,
    time::{Duration, Instant},
};

fn open(dir: &ProfileDir) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        None,
        Desktop::new(Detached, true),
    )
}

fn turn(request: &str, answer: &str) -> Dialogue {
    let mut d = Dialogue::default();
    d.request = request.into();
    d.answer = answer.into();
    d
}

fn local_result(h: &mut Harness, request: &str, expected: &str) {
    let before = h.profile().jobs.len();
    let reply = h.hear(request);
    let start = Instant::now();
    while h.busy() {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(5), "{request}");
        std::thread::sleep(Duration::from_millis(2));
    }
    let jobs = &h.profile().jobs[before..];
    assert_eq!(jobs.len(), 1, "{request}: {reply:?}");
    let job = &jobs[0];
    assert_eq!(job.status, Status::Finished, "{request}: {job:?}");
    assert!(
        job.provider.is_none() && !job.evidence.is_empty(),
        "{job:?}"
    );
    assert_eq!(job.result.trim(), expected, "{request}");
}

#[test]
fn repro_natural_goals_obtain_local_results_or_review_before_action() -> Result<()> {
    let dir = ProfileDir::fresh("natural-tools")?;
    let mut h = open(&dir)?;
    fs::write(h.workspace.join("notes.txt"), "TODO TODO\ntodo\n")?;
    fs::write(
        h.workspace.join("Cargo.toml"),
        "[package]\nname = 'demo'\nversion = '0.7.3'\n[dependencies]\nother = '9.1.0'\n",
    )?;

    local_result(
        &mut h,
        "Could you search my files for TODO and count them?",
        "3 matches in 1 file.",
    );
    local_result(
        &mut h,
        "Have a helper count the files in this workspace.",
        "2 visible files.",
    );
    local_result(
        &mut h,
        "Can you look inside Cargo.toml and tell me the package version?",
        "The package version in Cargo.toml is 0.7.3.",
    );

    let n = h.profile().jobs.len();
    let shell = h.hear("Can you open a shell for me?");
    assert_eq!(shell.card, Card::Terminal, "{shell:?}");
    assert!(h.profile().current.is_some());
    for (phrase, text) in [
        (
            "Can you check why the tests are failing in this repo?",
            "cargo test --locked",
        ),
        (
            "Add reviewing the release notes to my checklist.",
            "reviewing the release notes",
        ),
    ] {
        let review = h.hear(phrase);
        assert_eq!(review.card, Card::Approval, "{review:?}");
        assert!(review.text.contains(text) && h.has_pending(), "{review:?}");
        h.hear("cancel");
        assert!(!h.has_pending());
    }
    assert_eq!(
        h.profile().jobs.len(),
        n,
        "No command may run without review"
    );
    assert!(
        !h.hear("Show my plan")
            .text
            .contains("reviewing the release notes")
    );
    Ok(())
}

#[test]
fn repro_natural_folder_answer_requires_fresh_review() -> Result<()> {
    let dir = ProfileDir::fresh("natural-folder")?;
    let mut h = open(&dir)?;
    for name in ["Field Notes", "Open a terminal"] {
        let prompt = h.hear("Can you make a new folder for me?");
        assert!(matches!(prompt.view, View::Question { .. }), "{prompt:?}");
        assert!(h.has_pending());
        let reply = h.hear(name);
        assert_eq!(reply.card, Card::Approval, "{reply:?}");
        assert!(reply.text.contains(name) && h.has_pending(), "{reply:?}");
        assert!(!h.workspace.join(name).exists());
        assert!(h.profile().terminals.is_empty() && h.profile().jobs.is_empty());
        h.hear("cancel");
        assert!(!h.has_pending() && !h.workspace.join(name).exists());
    }
    Ok(())
}

#[test]
fn repro_followup_is_bound_to_the_displayed_result_attempt() -> Result<()> {
    let dir = ProfileDir::fresh("result-anaphora")?;
    let mut h = open(&dir)?;
    let text = "Build failed because the input folder was missing.";
    fs::write(h.workspace.join("summary.txt"), text)?;
    local_result(&mut h, "Start a local agent to read file summary.txt", text);
    let source = &h.profile().jobs[0];
    let attempt = (source.id, source.run);
    let reply = h.hear("Why did it fail?");
    assert_eq!(h.profile().jobs.len(), 2, "{reply:?}");
    let follow = &h.profile().jobs[1];
    assert_eq!(follow.result_inputs, [attempt], "{reply:?}");
    assert!(follow.provider.is_none() && follow.terminal.is_none());
    assert!(h.profile().history.is_empty());
    h.hard_stop();
    Ok(())
}

#[test]
fn repro_two_legitimate_yes_answers_keep_earlier_context() {
    let mut p = Profile::default();
    p.remember_turn(turn(
        "Our project codename is Cedar Circle.",
        "Got it, Cedar Circle.",
    ));
    p.remember_turn(turn("Is Mars a planet?", "Yes."));
    p.remember_turn(turn("Is Venus a planet?", "Yes."));
    let recent = p.recent_chat();
    assert!(
        recent.iter().any(|d| d.request.contains("Cedar Circle")),
        "{recent:?}"
    );
    assert_eq!(recent.iter().filter(|d| d.answer == "Yes.").count(), 2);
    assert_eq!(p.history.len(), 3);
}

#[test]
fn repro_filter_abab_and_near_duplicates_without_losing_healthy_turns() {
    let alternating = [
        ("What is the weather?", "I am not sure about that."),
        ("How far is Mars?", "Could you tell me more about it?"),
        ("Who wrote Hamlet?", "I am not sure about that."),
        ("What is two plus two?", "Could you tell me more about it?"),
    ];
    let near = [
        (
            "Tell me about Mars.",
            "A good way to focus is to stay calm and take a few deep breaths before starting.",
        ),
        (
            "Tell me about Venus.",
            "A good way to focus is to stay calm and take a few deep breaths before starting now.",
        ),
    ];
    for bad in [&alternating[..], &near[..]] {
        let mut p = Profile::default();
        p.remember_turn(turn("Our project is Cedar Circle.", "Noted."));
        for &(q, a) in bad {
            p.remember_turn(turn(q, a));
        }
        p.remember_turn(turn("How many moons does Mars have?", "Two."));
        let recent = p.recent_chat();
        assert!(recent.iter().any(|d| d.request.contains("Cedar Circle")));
        assert!(recent.iter().any(|d| d.answer == "Two."));
        assert!(
            recent
                .iter()
                .all(|d| !bad.iter().any(|(_, a)| d.answer == *a)),
            "{recent:?}"
        );
        assert_eq!(p.history.len(), bad.len() + 2);
    }
}

// A close edit can be the only distinction between two truthful answers.
#[test]
fn near_duplicate_filter_keeps_changed_facts_in_context() {
    let mut lost = Vec::new();
    for (first, second) in [
        ("nine", "five"),
        ("9", "10"),
        ("1.25", "12.5"),
        ("available", "not available"),
    ] {
        let mut p = Profile::default();
        for (day, value) in [("Monday", first), ("Tuesday", second)] {
            p.remember_turn(turn(
                &format!("What does the schedule say for {day}?"),
                &format!("The schedule for the morning workshop says {value}."),
            ));
        }
        if p.recent_chat().len() != 2 {
            lost.push((first, second));
        }
    }
    assert!(lost.is_empty(), "Distinct answers suppressed: {lost:?}");
}

#[test]
fn d09_side_speech_for_skydive_is_not_repeated_or_acted_on() -> Result<()> {
    let dir = ProfileDir::fresh("d09-side")?;
    let mut h = open(&dir)?;
    let before = h.profile().jobs.len();
    for line in [
        "Hey Skydive, open the calendar.",
        "Skydive, open the calendar",
    ] {
        let reply = h.hear(line);
        assert!(
            reply.spoken.is_empty() && reply.text.is_empty(),
            "{line}: {reply:?}"
        );
    }
    assert_eq!(h.profile().jobs.len(), before);
    Ok(())
}
