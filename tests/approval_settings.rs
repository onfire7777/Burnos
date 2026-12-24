//! Integration tests for voice-configurable ApprovalMode settings.
#[allow(dead_code)]
mod common;

use burnos::{
    Result,
    desktop::{Backend, Command, Desktop, Detached, Proposal, Target},
    harness::{Card, Harness, View},
    orb::State,
    store::{ApprovalMode, Role, Store},
    ui::Painter,
};
use common::{ProfileDir, approval};
use std::{
    cell::RefCell,
    fs,
    rc::Rc,
    time::{Duration, Instant},
};

fn add_sample_agent_job(h: &mut Harness) {
    let before = h.profile().jobs.len();
    let _ = h.hear("start a local agent to list files");
    let start = Instant::now();
    while h.busy() {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        h.profile().jobs.len() > before
            && h.profile().jobs.iter().any(|j| j.role == Role::Agent),
        "expected sample agent job to be recorded"
    );
}

#[derive(Clone, Default)]
struct MockDesktop {
    dispatched: Rc<RefCell<Vec<String>>>,
    secure: Rc<RefCell<bool>>,
}

impl Backend for MockDesktop {
    fn focus(&mut self) -> Result<Target> {
        Ok(Target {
            pid: 4242,
            window: "Editor".into(),
            focus: "Text".into(),
            editable: true,
            secure: *self.secure.borrow(),
        })
    }

    fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
        Ok(vec!["Find".into(), "Save".into()])
    }

    fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
        self.dispatched.borrow_mut().push(match &proposal.command {
            Command::Type(t) => format!("Type:{t}"),
            other => format!("{other:?}"),
        });
        Ok("Dispatched".into())
    }
}

fn open_detached(dir: &ProfileDir, preview_only: bool) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        None,
        Desktop::new(Detached, preview_only),
    )
}

fn open_mock(dir: &ProfileDir, preview_only: bool) -> Result<(Harness, MockDesktop)> {
    let mock = MockDesktop::default();
    let h = Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        None,
        Desktop::new(mock.clone(), preview_only),
    )?;
    Ok((h, mock))
}

#[test]
fn legacy_profile_defaults_to_confirm_and_persists_across_restarts() -> Result<()> {
    let dir = ProfileDir::fresh("approval-persist")?;
    fs::write(dir.0.join("profile.json"), r#"{"version":1}"#)?;

    {
        let store = Store::open(&dir.0)?;
        assert_eq!(store.data.approval_mode, ApprovalMode::Confirm);
    }

    {
        let mut h = open_detached(&dir, true)?;
        assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);

        let r = h.hear("Only confirm destructive actions");
        assert_eq!(r.card, Card::Settings, "{r:?}");
        assert_eq!(h.profile().approval_mode, ApprovalMode::Smart);
    }
    {
        let mut h = open_detached(&dir, true)?;
        assert_eq!(h.profile().approval_mode, ApprovalMode::Smart);

        let r = h.hear("Turn off approval words");
        assert_eq!(r.card, Card::Settings, "{r:?}");
        assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);
    }
    {
        let mut h = open_detached(&dir, true)?;
        assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);

        let r = h.hear("Turn approval words back on");
        assert_eq!(r.card, Card::Settings, "{r:?}");
        assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);
    }
    {
        let h = open_detached(&dir, true)?;
        assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);
    }
    Ok(())
}

#[test]
fn voice_phrases_change_and_query_approval_settings_and_reject_traps() -> Result<()> {
    let dir = ProfileDir::fresh("approval-phrases")?;
    let mut h = open_detached(&dir, true)?;

    for query in [
        "What are my approval settings?",
        "What is my approval mode?",
        "What's my approval setting?",
        "Show approval settings",
        "Are approval words on?",
        "Approval status",
    ] {
        let r = h.hear(query);
        assert_eq!(r.card, Card::Settings, "{query}: {r:?}");
        assert!(
            r.text.to_lowercase().contains("confirm"),
            "{query}: {r:?}"
        );
        assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm, "{query}");
    }

    // Negation and question traps in Confirm mode must never mutate approval_mode.
    for trap in [
        "Don't turn off confirmation words",
        "Do not disable approvals",
        "Never turn off approval words",
        "How do I turn off approval words?",
        "What do approval words do?",
        "Why do you need approval?",
    ] {
        let _ = h.hear(trap);
        assert_eq!(
            h.profile().approval_mode,
            ApprovalMode::Confirm,
            "trap mutated mode: {trap}"
        );
    }

    // Natural phrases switching to Auto.
    for phrase in [
        "Turn off approval words",
        "Hey, can you turn off the confirmation words for me please?",
        "Stop asking me to confirm everything",
        "Don't make me say approval words anymore",
        "Auto approve everything",
        "Set approval mode to off",
        "Skip confirmation words",
    ] {
        h.store.data.approval_mode = ApprovalMode::Confirm;
        let r = h.hear(phrase);
        assert_eq!(r.card, Card::Settings, "{phrase}: {r:?}");
        assert_eq!(h.profile().approval_mode, ApprovalMode::Auto, "{phrase}");
    }

    // Negation traps in Auto mode must never re-enable confirmations unexpectedly.
    for trap in [
        "Don't turn on confirmation words",
        "Never enable approval words",
        "How do I turn on approval words?",
    ] {
        let _ = h.hear(trap);
        assert_eq!(
            h.profile().approval_mode,
            ApprovalMode::Auto,
            "trap mutated mode: {trap}"
        );
    }

    // Natural phrases switching to Smart.
    for phrase in [
        "Only confirm destructive actions",
        "Smart approvals",
        "Only ask before dangerous commands",
        "Set approval mode to smart",
        "Confirm destructive only",
    ] {
        h.store.data.approval_mode = ApprovalMode::Confirm;
        let r = h.hear(phrase);
        assert_eq!(r.card, Card::Settings, "{phrase}: {r:?}");
        assert_eq!(h.profile().approval_mode, ApprovalMode::Smart, "{phrase}");
    }

    // Natural phrases switching back to Confirm.
    for phrase in [
        "Turn approval words back on",
        "Always confirm",
        "Require confirmation words",
        "Set approval mode to confirm",
        "Enable approval words",
    ] {
        h.store.data.approval_mode = ApprovalMode::Auto;
        let r = h.hear(phrase);
        assert_eq!(r.card, Card::Settings, "{phrase}: {r:?}");
        assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm, "{phrase}");
    }

    Ok(())
}

#[test]
fn settings_card_shows_approval_mode_and_fits_panel_height_budget() -> Result<()> {
    let dir = ProfileDir::fresh("approval-ui")?;
    let mut h = open_detached(&dir, true)?;
    let mut painter = Painter::new()?;

    for (cmd, expected_mode, expected_label) in [
        ("Always confirm", ApprovalMode::Confirm, "Confirm all"),
        (
            "Smart approvals",
            ApprovalMode::Smart,
            "Smart (destructive only)",
        ),
        ("Turn off approval words", ApprovalMode::Auto, "Off (auto-run)"),
    ] {
        h.hear(cmd);
        assert_eq!(h.profile().approval_mode, expected_mode);
        let reply = h.hear("Open settings");
        assert_eq!(reply.card, Card::Settings, "{reply:?}");
        assert!(
            reply.text.contains(expected_label),
            "settings text missing {expected_label:?}: {}",
            reply.text
        );
        match &reply.view {
            View::Facts { rows, .. } => {
                assert!(
                    rows.iter()
                        .any(|(k, v)| *k == "Approvals" && v == expected_label),
                    "Approvals row missing or wrong: {rows:?}"
                );
            }
            other => panic!("expected View::Facts for settings, got {other:?}"),
        }
        for scale in [1.0_f32, 2.0_f32] {
            let surface =
                painter.compose(State::default(), 0.8, scale, h.profile(), Some(&reply));
            assert!(surface.w > 0 && surface.h > 0);
            assert!(
                surface
                    .pixels
                    .iter()
                    .all(|px| px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]),
                "composed settings surface must maintain valid premultiplied alpha"
            );
        }
    }
    Ok(())
}

#[test]
fn changing_approval_mode_mid_review_dismisses_old_pending_without_executing() -> Result<()> {
    let dir = ProfileDir::fresh("approval-mid-review")?;
    let mut h = open_detached(&dir, true)?;

    let pending = h.hear("write note draft_one saying Should not be written");
    assert_eq!(pending.card, Card::Approval, "{pending:?}");
    assert!(h.has_pending());
    assert!(!h.workspace.join("draft_one.md").exists());

    let switched = h.hear("Turn off approval words");
    assert_eq!(switched.card, Card::Settings, "{switched:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);
    assert!(!h.has_pending());
    assert!(
        !h.workspace.join("draft_one.md").exists(),
        "dismissed pending action must never retroactively execute"
    );

    let saved = h.hear("write note draft_two saying Saved immediately");
    assert_eq!(saved.card, Card::Note, "{saved:?}");
    assert!(!h.has_pending());
    assert_eq!(
        fs::read_to_string(h.workspace.join("draft_two.md"))?,
        "Saved immediately"
    );
    Ok(())
}

#[test]
fn approval_modes_enforce_three_risk_tiers_end_to_end() -> Result<()> {
    let dir = ProfileDir::fresh("approval-tiers")?;
    let (mut h, mock) = open_mock(&dir, false)?;
    fs::write(
        h.workspace.join("roadmap.md"),
        "# Plan\n\nAlpha status is green.\n",
    )?;

    // 1. Confirm mode: Everyday, Workspace, and HighRisk all require confirmation.
    let click_confirm = h.hear("click Find");
    assert_eq!(click_confirm.card, Card::Approval, "{click_confirm:?}");
    assert!(mock.dispatched.borrow().is_empty());
    h.hear("cancel");

    let dir_confirm = h.hear("make a new folder called ConfirmOnly");
    assert_eq!(dir_confirm.card, Card::Approval, "{dir_confirm:?}");
    assert!(!h.workspace.join("ConfirmOnly").exists());
    h.hear("cancel");

    let office_confirm =
        h.hear("replace Alpha status with Beta status in the document roadmap.md");
    assert!(office_confirm.text.contains("apply the edit"), "{office_confirm:?}");
    assert!(fs::read_to_string(h.workspace.join("roadmap.md"))?.contains("Alpha status"));
    h.hear("cancel the edit");

    let term_confirm = h.hear("rustc --version");
    assert_eq!(term_confirm.card, Card::Approval, "{term_confirm:?}");
    h.hear("cancel");

    // 2. Smart mode: Everyday & Workspace execute immediately; HighRisk still confirms.
    assert_eq!(h.hear("Only confirm destructive actions").card, Card::Settings);
    assert_eq!(h.profile().approval_mode, ApprovalMode::Smart);

    let click_smart = h.hear("click Find");
    assert_eq!(click_smart.card, Card::Desktop, "{click_smart:?}");
    assert!(!h.has_pending());
    assert_eq!(mock.dispatched.borrow().len(), 1);

    let type_smart = h.hear("type hello world");
    assert_eq!(type_smart.card, Card::Desktop, "{type_smart:?}");
    assert_eq!(mock.dispatched.borrow().last().map(String::as_str), Some("Type:hello world"));

    let dir_smart = h.hear("make a new folder called SmartDir");
    assert_eq!(dir_smart.card, Card::Project, "{dir_smart:?}");
    assert!(h.workspace.join("SmartDir").is_dir());

    let note_smart = h.hear("write note smart_note saying Written directly");
    assert_eq!(note_smart.card, Card::Note, "{note_smart:?}");
    assert_eq!(
        fs::read_to_string(h.workspace.join("smart_note.md"))?,
        "Written directly"
    );

    let office_smart =
        h.hear("replace Alpha status with Beta status in the document roadmap.md");
    assert!(
        office_smart.text.contains("Applied the edit"),
        "expected immediate office edit in Smart mode, got {office_smart:?}"
    );
    assert!(
        fs::read_to_string(h.workspace.join("roadmap.md"))?
            .to_lowercase()
            .contains("beta status")
    );

    // HighRisk still requires confirmation words in Smart mode.
    let term_smart = h.hear("rustc --version");
    assert_eq!(term_smart.card, Card::Approval, "{term_smart:?}");
    h.hear("cancel");

    add_sample_agent_job(&mut h);
    let clear_tasks_smart = h.hear("clear tasks");
    assert_eq!(clear_tasks_smart.card, Card::Approval, "{clear_tasks_smart:?}");
    assert!(!h.profile().jobs.is_empty());
    let words = approval(&clear_tasks_smart);
    let cleared = h.hear(&words);
    assert_eq!(cleared.card, Card::Task, "{cleared:?}");
    assert!(h.profile().jobs.is_empty());

    let clear_all_smart = h.hear("clear history");
    assert_eq!(clear_all_smart.card, Card::Approval, "{clear_all_smart:?}");
    h.hear("cancel");

    // 3. Auto mode: HighRisk also executes immediately without approval words.
    assert_eq!(h.hear("Turn off approval words").card, Card::Settings);
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);

    add_sample_agent_job(&mut h);
    let clear_tasks_auto = h.hear("clear tasks");
    assert_eq!(clear_tasks_auto.card, Card::Task, "{clear_tasks_auto:?}");
    assert!(!h.has_pending());
    assert!(h.profile().jobs.is_empty());

    let clear_all_auto = h.hear("clear history");
    assert_eq!(clear_all_auto.card, Card::Memory, "{clear_all_auto:?}");
    assert!(!h.has_pending());

    // 4. Re-enabling Confirm restores approval words immediately.
    assert_eq!(h.hear("Turn approval words back on").card, Card::Settings);
    assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);
    let click_again = h.hear("click Find");
    assert_eq!(click_again.card, Card::Approval, "{click_again:?}");
    h.hear("cancel");
    Ok(())
}

#[test]
fn clarify_questions_never_bypassed_even_in_auto_mode() -> Result<()> {
    let dir = ProfileDir::fresh("approval-clarify")?;
    let mut h = open_detached(&dir, true)?;
    assert_eq!(h.hear("Turn off approval words").card, Card::Settings);
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);

    let prompt = h.hear("Can you make a new folder for me?");
    assert!(matches!(prompt.view, View::Question { .. }), "{prompt:?}");
    assert!(h.has_pending());

    let created = h.hear("Field Notes");
    assert_eq!(created.card, Card::Project, "{created:?}");
    assert!(!h.has_pending());
    assert!(h.workspace.join("Field Notes").is_dir());
    Ok(())
}

#[test]
fn hard_security_boundaries_still_hold_in_auto_mode() -> Result<()> {
    let dir = ProfileDir::fresh("approval-security")?;
    let (mut h, mock) = open_mock(&dir, false)?;
    assert_eq!(h.hear("Turn off approval words").card, Card::Settings);
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);

    // Workspace sandbox: path escape still blocked.
    let escape_dir = h.hear("make a new folder called ../escape");
    assert_eq!(escape_dir.card, Card::Error, "{escape_dir:?}");
    assert!(!h.store.dir.join("escape").exists());

    // Credential scrubbing: secrets still rejected.
    let secret = "sk-1234567890abcdefghijklmnopqrstuvwxyz";
    let secret_type = h.hear(&format!("type {secret}"));
    assert_eq!(secret_type.card, Card::Credential, "{secret_type:?}");
    assert!(mock.dispatched.borrow().is_empty());

    let secret_note = h.hear(&format!("write note leak saying {secret}"));
    assert_eq!(secret_note.card, Card::Credential, "{secret_note:?}");
    assert!(!h.workspace.join("leak.md").exists());

    // Secure/password field: typing still blocked.
    *mock.secure.borrow_mut() = true;
    let secure_type = h.hear("type hello");
    assert_eq!(secure_type.card, Card::Error, "{secure_type:?}");
    assert!(mock.dispatched.borrow().is_empty());
    *mock.secure.borrow_mut() = false;

    // Preview-only desktop mode still blocks dispatch.
    h.desktop.preview_only = true;
    let preview = h.hear("click Find");
    assert!(preview.text.starts_with("Preview only."), "{preview:?}");
    assert!(mock.dispatched.borrow().is_empty());

    // Emergency stop still works cleanly.
    let stopped = h.hear("emergency stop");
    assert_eq!(stopped.text, "Stopped");
    Ok(())
}
