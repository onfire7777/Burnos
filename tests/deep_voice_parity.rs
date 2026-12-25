//! End-to-end Wave 2/3 integration tests exercising BurnOS 2.0 voice capabilities
//! through `Harness::hear` inside isolated disposable directories.
#[allow(dead_code)]
mod common;

use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, Reply},
    store::ApprovalMode,
};
use common::ProfileDir;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

fn open_simulated(dir: &ProfileDir) -> Result<Harness> {
    Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        Some(&dir.0.join("workspace")),
        Desktop::new(Detached, false).with_simulated_apps(),
    )
}

fn hear_and_settle(h: &mut Harness, utterance: &str) -> Reply {
    let mut reply = h.hear(utterance);
    let start = Instant::now();
    while h.busy() {
        if let Some(next) = h.poll() {
            reply = next;
        }
        assert!(
            start.elapsed() < Duration::from_secs(6),
            "timed out waiting for '{utterance}'; last reply: {reply:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    reply
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn build_stored_zip(parts: &[(&str, Vec<u8>)]) -> Vec<u8> {
    struct Entry {
        name: Vec<u8>,
        crc: u32,
        len: u32,
        offset: u32,
    }
    let mut out = Vec::new();
    let mut entries = Vec::with_capacity(parts.len());

    for (name, data) in parts {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let len = data.len() as u32;
        let name_bytes = name.as_bytes();
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5996u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);
        entries.push(Entry {
            name: name_bytes.to_vec(),
            crc,
            len,
            offset,
        });
    }

    let cd_offset = out.len() as u32;
    for e in &entries {
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x5996u16.to_le_bytes());
        out.extend_from_slice(&e.crc.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&e.len.to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&e.offset.to_le_bytes());
        out.extend_from_slice(&e.name);
    }
    let cd_size = out.len() as u32 - cd_offset;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn assemble_budget_xlsx(dest: &Path) -> Result<()> {
    let fixture_root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/office/xlsx/budget");
    let part_names = [
        "[Content_Types].xml",
        "_rels/.rels",
        "docProps/core.xml",
        "docProps/app.xml",
        "xl/workbook.xml",
        "xl/_rels/workbook.xml.rels",
        "xl/sharedStrings.xml",
        "xl/styles.xml",
        "xl/calcChain.xml",
        "xl/worksheets/sheet1.xml",
        "xl/worksheets/_rels/sheet1.xml.rels",
        "xl/comments1.xml",
        "xl/worksheets/sheet2.xml",
        "xl/worksheets/sheet3.xml",
        "xl/drawings/drawing1.xml",
        "xl/charts/chart1.xml",
        "xl/pivotTables/pivotTable1.xml",
    ];
    let mut parts = Vec::with_capacity(part_names.len());
    for name in part_names {
        let bytes = fs::read(fixture_root.join(name))?;
        parts.push((name, bytes));
    }
    fs::write(dest, build_stored_zip(&parts))?;
    Ok(())
}

#[test]
fn approval_mode_voice_toggles_and_auto_mode_executes_without_confirm_words() -> Result<()> {
    let dir = ProfileDir::fresh("deep-approval")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);

    // Confirm -> Smart -> Auto -> Confirm
    let r = h.hear("Only confirm destructive actions");
    assert_eq!(r.card, Card::Settings, "{r:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Smart);

    let r = h.hear("Turn off confirmation words");
    assert_eq!(r.card, Card::Settings, "{r:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);

    // In Auto mode: app open, app close, folder creation, and office edit all execute with zero confirmation words.
    let opened = hear_and_settle(&mut h, "Open Notes");
    assert_eq!(opened.card, Card::Desktop, "{opened:?}");
    assert!(opened.text.contains("Notes"), "{opened:?}");
    assert!(!h.has_pending());

    let closed = hear_and_settle(&mut h, "Kill Calculator");
    assert_eq!(closed.card, Card::Desktop, "{closed:?}");
    assert!(closed.text.contains("Closed Calculator"), "{closed:?}");
    assert!(!h.has_pending());

    let folder = h.hear("Create a folder called AutoDrafts");
    assert_ne!(folder.card, Card::Approval, "{folder:?}");
    assert!(dir.0.join("workspace").join("AutoDrafts").is_dir());
    assert!(!h.has_pending());

    fs::write(dir.0.join("workspace").join("Notes.md"), "Q3 roadmap\n")?;
    let edit = h.hear("Replace Q3 with Q4 in the document Notes.md");
    assert_eq!(edit.card, Card::Voice, "{edit:?}");
    assert!(edit.text.contains("Applied the edit"), "{edit:?}");
    assert_eq!(
        fs::read_to_string(dir.0.join("workspace").join("Notes.md"))?,
        "Q4 roadmap\n"
    );

    // Toggle back to Confirm
    let back = h.hear("Turn approval words back on");
    assert_eq!(back.card, Card::Settings, "{back:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);
    Ok(())
}

#[test]
fn background_app_close_natural_variants_close_that_and_compound_sequences() -> Result<()> {
    let dir = ProfileDir::fresh("deep-apps")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    // In default Confirm mode, natural variants propose CloseApp approval (no bypass!).
    for (phrase, expected) in [
        ("kill Calculator", "Calculator"),
        ("hey can you close Safari for me", "Safari"),
        ("please quit Notes right now", "Notes"),
    ] {
        let review = hear_and_settle(&mut h, phrase);
        assert_eq!(review.card, Card::Approval, "{phrase} -> {review:?}");
        assert!(review.text.contains(expected), "{phrase} -> {review:?}");
        h.hear("cancel");
    }

    // "Open Activity Monitor" -> "Close that" routes to app_scope instead of dismiss_ui!
    let opened = hear_and_settle(&mut h, "Open Activity Monitor");
    assert_eq!(opened.card, Card::Desktop, "{opened:?}");
    assert!(opened.text.contains("Activity Monitor"), "{opened:?}");
    let close_that = hear_and_settle(&mut h, "Close that");
    assert_eq!(close_that.card, Card::Approval, "{close_that:?}");
    assert!(
        close_that.text.contains("Activity Monitor"),
        "{close_that:?}"
    );
    h.hear("cancel");

    // Mixed StepQueue compound: "Turn off confirmation words and close Calculator"
    let mixed = hear_and_settle(&mut h, "Turn off confirmation words and close Calculator");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);
    assert_eq!(mixed.card, Card::Desktop, "{mixed:?}");
    assert!(mixed.text.contains("Closed Calculator"), "{mixed:?}");

    // Pure app compound in Auto mode executes both open and close with zero confirmation words.
    let compound = hear_and_settle(&mut h, "open Notes and close Calculator");
    assert_eq!(compound.card, Card::Desktop, "{compound:?}");
    assert!(
        compound.text.contains("Notes") && compound.text.contains("Closed Calculator"),
        "{compound:?}"
    );

    // "Close website" must NOT be routed to app close (leaves website close to reader_command).
    let web_close = hear_and_settle(&mut h, "Close website");
    assert!(
        !web_close.text.contains("Closed website") && !web_close.text.contains("isn't running"),
        "{web_close:?}"
    );
    Ok(())
}

#[test]
fn voice_board_of_directors_end_to_end_and_persistence() -> Result<()> {
    let dir = ProfileDir::fresh("deep-board")?;
    fs::create_dir_all(dir.0.join("workspace"))?;

    {
        let mut h = open_simulated(&dir)?;
        let convened = h.hear("convene the board on shipping 2.0");
        assert_eq!(convened.card, Card::Voice, "{convened:?}");
        assert!(
            convened.text.to_lowercase().contains("shipping 2.0")
                || convened.text.to_lowercase().contains("board"),
            "{convened:?}"
        );

        let vote = h.hear("call a vote");
        assert_eq!(vote.card, Card::Voice, "{vote:?}");
        assert!(
            vote.text.to_lowercase().contains("vote")
                || vote.text.to_lowercase().contains("approve")
                || vote.text.to_lowercase().contains("tally"),
            "{vote:?}"
        );

        let adjourned = h.hear("adjourn the board");
        assert_eq!(adjourned.card, Card::Voice, "{adjourned:?}");
        assert!(
            adjourned.text.to_lowercase().contains("adjourn")
                || adjourned.text.to_lowercase().contains("decision")
                || adjourned.text.to_lowercase().contains("saved"),
            "{adjourned:?}"
        );
    }

    assert!(
        dir.0.join("board_directors.json").is_file(),
        "expected board_directors.json inside disposable profile dir"
    );
    Ok(())
}

#[test]
fn multiple_voice_agent_teams_end_to_end_and_persistence() -> Result<()> {
    let dir = ProfileDir::fresh("deep-teams")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    let created = h.hear("create a research team to compare Rust browsers");
    assert_eq!(created.card, Card::Task, "{created:?}");
    assert!(
        created.text.to_lowercase().contains("research"),
        "{created:?}"
    );

    let status = h.hear("what are my teams doing?");
    assert_eq!(status.card, Card::Task, "{status:?}");
    assert!(
        status.text.to_lowercase().contains("research"),
        "{status:?}"
    );

    let stopped = h.hear("stop all teams");
    assert_eq!(stopped.card, Card::Task, "{stopped:?}");
    assert!(
        stopped.text.to_lowercase().contains("stop"),
        "{stopped:?}"
    );

    assert!(
        dir.0.join("teams.json").is_file(),
        "expected teams.json inside disposable profile dir"
    );
    Ok(())
}

#[test]
fn paperclip_coordination_by_voice_and_budgets() -> Result<()> {
    let dir = ProfileDir::fresh("deep-paperclip")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    let created = h.hear("create a persistent researcher agent with a 5 dollar budget");
    assert_eq!(created.card, Card::Task, "{created:?}");
    assert!(
        created.text.to_lowercase().contains("researcher")
            || created.text.contains("$5"),
        "{created:?}"
    );

    let budgets = h.hear("show agent budgets");
    assert_eq!(budgets.card, Card::Task, "{budgets:?}");
    assert!(
        budgets.text.to_lowercase().contains("spend")
            || budgets.text.to_lowercase().contains("budget"),
        "{budgets:?}"
    );
    let agent_budget = h.hear("check budget for researcher");
    assert_eq!(agent_budget.card, Card::Task, "{agent_budget:?}");
    assert!(
        agent_budget.text.to_lowercase().contains("researcher")
            && (agent_budget.text.contains("$5")
                || agent_budget.text.to_lowercase().contains("5 dollars")),
        "{agent_budget:?}"
    );

    assert!(
        dir.0.join("paperclip_state.json").is_file(),
        "expected paperclip_state.json inside disposable profile dir"
    );
    Ok(())
}

#[test]
fn hermes_scheduler_gateways_updater_x_search_and_video_voice_parity() -> Result<()> {
    let dir = ProfileDir::fresh("deep-hermes")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    // Scheduler
    let created = h.hear("schedule check builds every morning at 8am");
    assert_eq!(created.card, Card::Task, "{created:?}");
    assert!(
        created.text.to_lowercase().contains("check builds")
            || created.text.to_lowercase().contains("scheduled"),
        "{created:?}"
    );
    let listed = h.hear("list my scheduled jobs");
    assert_eq!(listed.card, Card::Task, "{listed:?}");
    assert!(
        listed.text.to_lowercase().contains("check builds"),
        "{listed:?}"
    );
    assert!(dir.0.join("schedules.json").is_file());

    // Gateways: status + pause + HighRisk send gating (Confirm & Smart review, Auto executes)
    let shown = h.hear("show messaging gateways");
    assert_eq!(shown.card, Card::Voice, "{shown:?}");
    let paused = h.hear("pause messaging gateways");
    assert_eq!(paused.card, Card::Voice, "{paused:?}");
    assert!(paused.text.to_lowercase().contains("pause"), "{paused:?}");

    // Outbound message send is HighRisk: reviewed in Confirm AND Smart!
    let send_confirm = h.hear("send a Telegram message to team saying build is green");
    assert_eq!(send_confirm.card, Card::Approval, "{send_confirm:?}");
    h.hear("cancel");

    h.hear("Only confirm destructive actions");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Smart);
    let send_smart = h.hear("send a Telegram message to team saying build is green");
    assert_eq!(send_smart.card, Card::Approval, "{send_smart:?}");
    h.hear("cancel");

    // In Auto mode, outbound send bypasses approval card cleanly (hits gateway pause/config check).
    h.hear("Turn off confirmation words");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);
    let send_auto = h.hear("send a Telegram message to team saying build is green");
    assert_ne!(send_auto.card, Card::Approval, "{send_auto:?}");
    assert!(!h.has_pending());

    // Updater & Local Model Configs
    let update_status = h.hear("show update status");
    assert_eq!(update_status.card, Card::Voice, "{update_status:?}");
    assert!(
        update_status.text.to_lowercase().contains("channel")
            || update_status.text.to_lowercase().contains("burnos"),
        "{update_status:?}"
    );
    let model_configs = h.hear("list local model configs");
    assert_eq!(model_configs.card, Card::Models, "{model_configs:?}");

    // X Search & Video parsers route deterministically offline without panicking or hanging
    let x_reply = h.hear("search X for rust lang");
    assert_eq!(x_reply.card, Card::Voice, "{x_reply:?}");
    assert!(!x_reply.text.trim().is_empty(), "{x_reply:?}");

    let video_reply =
        h.hear("summarize video https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert_eq!(video_reply.card, Card::Voice, "{video_reply:?}");
    assert!(!video_reply.text.trim().is_empty(), "{video_reply:?}");

    Ok(())
}

#[test]
fn office_slide_cell_case_preserving_edit_and_symlink_sandbox_guards() -> Result<()> {
    let dir = ProfileDir::fresh("deep-office")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;

    let pptx_src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/office/pptx/product_roadmap.pptx");
    fs::copy(&pptx_src, ws.join("ProductRoadmap.pptx"))?;
    assemble_budget_xlsx(&ws.join("Budget.xlsx"))?;
    fs::write(ws.join("Report.md"), "Status: Q3 launch pending.\n")?;

    let mut h = open_simulated(&dir)?;

    // Apostrophe-free normalized slide & cell voice commands work end-to-end!
    let slide = h.hear("What's on slide 1 in ProductRoadmap.pptx?");
    assert_eq!(slide.card, Card::Voice, "{slide:?}");
    assert!(
        !slide.text.contains("couldn't be opened") && !slide.text.contains("couldn't be read"),
        "{slide:?}"
    );

    let cell = h.hear("What's in cell A1 in Budget.xlsx?");
    assert_eq!(cell.card, Card::Voice, "{cell:?}");
    assert!(
        !cell.text.contains("couldn't be opened") && !cell.text.contains("couldn't be read"),
        "{cell:?}"
    );

    // Original-case & punctuation preserved on spoken office edits!
    let proposal = h.hear("Replace Q3 with Q4, don't delay in the document Report.md");
    assert_eq!(proposal.card, Card::Voice, "{proposal:?}");
    assert!(proposal.text.contains("Q4, don't delay"), "{proposal:?}");
    let applied = h.hear("apply the edit");
    assert!(applied.text.contains("Applied the edit"), "{applied:?}");
    assert_eq!(
        fs::read_to_string(ws.join("Report.md"))?,
        "Status: Q4, don't delay launch pending.\n"
    );

    // Symlink escape guard for spoken PDF sources and OCR image reads
    #[cfg(unix)]
    {
        let outside = dir.0.join("outside-secret.pdf");
        fs::write(&outside, b"%PDF-1.4\nsecret")?;
        std::os::unix::fs::symlink(&outside, ws.join("leak.pdf"))?;
        let pdf_reply = h.hear("show the sources in leak.pdf");
        assert_eq!(pdf_reply.text, "The document couldn't be opened.");

        let outside_png = dir.0.join("outside-secret.png");
        fs::write(&outside_png, b"\x89PNG\r\n\x1a\n")?;
        std::os::unix::fs::symlink(&outside_png, ws.join("leak.png"))?;
        let ocr_reply = h.hear("read the text in leak.png");
        assert_eq!(ocr_reply.text, "The image couldn't be opened.");
    }

    Ok(())
}

#[test]
fn conversational_and_negation_traps_never_trigger_actions() -> Result<()> {
    let dir = ProfileDir::fresh("deep-traps")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    // Negations must NOT close Safari or disable confirmation words.
    for trap in [
        "Don't close Safari",
        "Don't turn off confirmation words",
        "Describe a beach in two sentences.",
        "What is an example of a palindrome?",
    ] {
        let reply = h.hear(trap);
        assert_eq!(
            h.profile().approval_mode,
            ApprovalMode::Confirm,
            "trap mutated approval mode: {trap} -> {reply:?}"
        );
        assert!(
            !h.has_pending(),
            "trap created an approval card: {trap} -> {reply:?}"
        );
        assert!(
            !reply.text.contains("Closed Safari") && !reply.text.contains("Close Safari"),
            "trap tried to close Safari: {trap} -> {reply:?}"
        );
        h.hard_stop();
    }

    Ok(())
}
