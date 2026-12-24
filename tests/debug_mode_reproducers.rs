//! Debug Mode Phase 3 failing reproducers & permanent regressions for H1-H12.
//! Purely headless, deterministic, no BurnOS.app launch or live desktop access.
#[allow(dead_code)]
mod common;

use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, View},
    phonemes,
    store::Job,
};
use common::ProfileDir;

fn open(dir: &ProfileDir) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        None,
        Desktop::new(Detached, true),
    )
}

#[test]
fn h3_wake_name_punctuation_and_hyphens() -> Result<()> {
    let dir = ProfileDir::fresh("h3-wake-punct")?;
    let mut h = open(&dir)?;
    h.hear("Only respond when I say your name");
    for phrase in [
        "Hey. BurnOS, what time is it?",
        "Hey! Burn OS, what time is it?",
        "Burn-OS, what time is it?",
        "Hey Burn-OS, what time is it?",
        "Burn O.S., what time is it?",
        "Hey Burn O S, what time is it?",
    ] {
        let r = h.hear(phrase);
        assert!(
            r.text.contains(':') && !r.spoken.is_empty(),
            "expected wake address + clock answer for {phrase:?}, got {r:?}"
        );
    }
    Ok(())
}

#[test]
fn h4_urgent_stop_works_while_muted_or_asleep() -> Result<()> {
    let dir = ProfileDir::fresh("h4-urgent-stop")?;
    let mut h = open(&dir)?;
    h.store.data.wake = Some("computer".into());
    h.awake = false;
    let prompt = h.hear("Computer, can you make a new folder for me?");
    assert!(matches!(prompt.view, View::Question { .. }), "{prompt:?}");
    assert!(h.has_pending());

    // Asleep with custom wake word: urgent stop still cancels the pending review.
    h.awake = false;
    let stopped = h.hear("No, no, no, stop!");
    assert!(!h.has_pending(), "urgent stop failed while asleep: {stopped:?}");
    assert!(!stopped.text.is_empty(), "{stopped:?}");

    // Muted: urgent stop still works and clears pending state instead of silently dropping.
    h.awake = true;
    let prompt2 = h.hear("Can you make a new folder for me?");
    assert!(h.has_pending(), "{prompt2:?}");
    h.muted = true;
    let stopped_muted = h.hear("Stop!");
    assert!(
        !h.has_pending(),
        "urgent stop failed while muted: {stopped_muted:?}"
    );
    Ok(())
}

#[test]
fn h5_phonemes_normalizes_case_insensitive_burnos_and_markdown() {
    let p = phonemes::plain("Talk to **burnos** about BurnOS's `PDF` and `OCR` via `MCP`");
    assert!(
        p.contains("Burn O S") && p.contains("Burn O S's"),
        "expected case-insensitive BurnOS & possessive pronunciation in {p:?}"
    );
    assert!(
        !p.contains("**") && !p.contains('`'),
        "expected markdown syntax stripped in {p:?}"
    );
}

#[test]
fn h6_hide_that_and_dismiss_do_not_submit_as_question_answers() -> Result<()> {
    let dir = ProfileDir::fresh("h6-question-dismiss")?;
    let mut h = open(&dir)?;
    let prompt = h.hear("Can you make a new folder for me?");
    assert!(matches!(prompt.view, View::Question { .. }), "{prompt:?}");
    assert!(h.has_pending());

    let reply = h.hear("Hide that");
    assert_ne!(
        reply.card,
        Card::Approval,
        "Hide that must not be submitted as a folder name: {reply:?}"
    );
    assert!(!h.has_pending(), "Hide that should dismiss the question");
    Ok(())
}

#[test]
fn h7_show_apps_variants_never_dump_visible_list() -> Result<()> {
    let dir = ProfileDir::fresh("h7-apps")?;
    let mut h = open(&dir)?;
    for phrase in [
        "What apps do I have?",
        "What apps are installed?",
        "Show me my apps",
        "List my apps",
        "Show all apps",
    ] {
        let r = h.hear(phrase);
        assert_eq!(r.card, Card::Desktop, "{phrase}: {r:?}");
        assert!(
            !matches!(r.view, View::Apps(_)),
            "{phrase} must not render visible View::Apps dump: {r:?}"
        );
        assert!(
            r.text.contains("Which app would you like to open?"),
            "{phrase}: {r:?}"
        );
    }
    Ok(())
}

#[test]
fn h10_accessibility_paraphrase_and_clear_tasks_ignores_talk() -> Result<()> {
    let dir = ProfileDir::fresh("h10-ax-clear")?;
    let mut h = open(&dir)?;

    #[cfg(target_os = "macos")]
    {
        let r = h.hear("check accessibility status");
        assert!(
            r.text.to_lowercase().contains("accessibility"),
            "Expected accessibility status reply, got: {r:?}"
        );
    }

    // Create a completed Role::Talk record and verify "clear tasks" ignores Talk entries.
    let talk_job: Job = serde_json::from_value(serde_json::json!({
        "id": 1,
        "run": 0,
        "role": "Talk",
        "goal": "hello",
        "status": "Finished",
        "result": "Hi!",
        "progress": "",
        "created": 0,
        "terminal": null,
        "cwd": "",
        "evidence": []
    }))?;
    h.store.data.jobs.push(talk_job);
    let clear = h.hear("clear tasks");
    assert!(
        !h.has_pending(),
        "Clear tasks should not prompt when only Role::Talk chat records exist: {clear:?}"
    );
    Ok(())
}

#[test]
fn h11_open_settings_app_routes_toward_system_settings_not_voice_settings() -> Result<()> {
    let dir = ProfileDir::fresh("h11-settings-app")?;
    let mut h = open(&dir)?;
    let r = h.hear("open the settings app");
    assert_ne!(
        r.card,
        Card::Settings,
        "'open the settings app' should not hijack to BurnOS voice settings: {r:?}"
    );
    Ok(())
}
