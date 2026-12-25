//! Wave 4 TDD integration tests verifying core harness, AI routing, capabilities,
//! wake-word raw preservation, security boundaries, and StepQueue lifecycle fixes.
#[allow(dead_code)]
mod common;

use burnos::{
    Result,
    adapters::core::{
        AdapterError, CancelToken, HttpRequest, HttpResponse, HttpTransport, ProgressSink,
        TimeoutBudget,
    },
    desktop::{Backend, Command, Desktop, Detached, Proposal, Target, deep_use::KeyChord},
    harness::{Card, Harness, Reply},
    store::{ApprovalMode, Role},
    teams::TeamManager,
};
use common::ProfileDir;
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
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

fn poll_for_reply(h: &mut Harness, timeout: Duration) -> Option<Reply> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Some(reply) = h.poll() {
            return Some(reply);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

struct MockVideoAndXTransport {
    requests: AtomicUsize,
}

impl MockVideoAndXTransport {
    fn new() -> Self {
        Self {
            requests: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }
}

impl HttpTransport for MockVideoAndXTransport {
    fn execute(
        &self,
        req: &HttpRequest,
        _budget: &TimeoutBudget,
        _cancel: &CancelToken,
        _progress: Option<&dyn ProgressSink>,
    ) -> std::result::Result<HttpResponse, AdapterError> {
        self.requests.fetch_add(1, Ordering::AcqRel);
        let url = req.url.as_str();
        if url.contains("oembed") {
            let body = serde_json::json!({
                "title": "BurnOS Deployment Walkthrough",
                "author_name": "BurnOS Team",
                "description": "00:00 Intro\n01:30 Deployment Pipeline\n03:00 Rollback Safety",
                "width": 1920,
                "height": 1080
            })
            .to_string()
            .into_bytes();
            return Ok(HttpResponse {
                status: 200,
                final_url: req.url.clone(),
                headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
                body,
                truncated: false,
            });
        }
        if url.contains("watch?v=") {
            let html = r#"<!doctype html><html><head><title>BurnOS Deployment Walkthrough</title><meta name="description" content="00:00 Intro
01:30 Deployment Pipeline
03:00 Rollback Safety"></head><body>"captionTracks":[{"baseUrl":"https://www.youtube.com/api/timedtext?v=dQw4w9WgXcQ&lang=en","languageCode":"en"}]</body></html>"#;
            return Ok(HttpResponse {
                status: 200,
                final_url: req.url.clone(),
                headers: BTreeMap::from([("content-type".into(), "text/html".into())]),
                body: html.as_bytes().to_vec(),
                truncated: false,
            });
        }
        if url.contains("timedtext") {
            let xml = r#"<transcript><text start="0.0" dur="5.0">Welcome to the BurnOS deployment walkthrough.</text><text start="90.0" dur="8.0">The deployment pipeline verifies SHA-256 hashes before rollout.</text><text start="180.0" dur="6.0">Rollback safety restores the prior binary atomically.</text></transcript>"#;
            return Ok(HttpResponse {
                status: 200,
                final_url: req.url.clone(),
                headers: BTreeMap::from([("content-type".into(), "application/xml".into())]),
                body: xml.as_bytes().to_vec(),
                truncated: false,
            });
        }
        Ok(HttpResponse {
            status: 404,
            final_url: req.url.clone(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            truncated: false,
        })
    }
}

#[test]
fn wake_word_preserves_raw_urls_case_punctuation_and_live_video_transport() -> Result<()> {
    let dir = ProfileDir::fresh("w4-wake-raw")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("Report.md"), "Ship Q3 now.\n")?;

    let transport = Arc::new(MockVideoAndXTransport::new());
    let mut h = open_simulated(&dir)?.with_adapter_transport(Some(transport.clone()));

    let set_wake = h.hear("set wake word to hey burnos");
    assert_eq!(set_wake.card, Card::Settings, "{set_wake:?}");

    // 1. Wake-prefixed URL keeps mixed-case ID and query string intact and executes via live transport.
    let video = h.hear("Hey BurnOS, summarize https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert_eq!(video.card, Card::Voice, "{video:?}");
    assert!(
        video.text.contains("BurnOS Deployment Walkthrough"),
        "expected mock video title via live transport: {video:?}"
    );
    assert!(transport.count() >= 1);

    // 2. Wake-prefixed Office edit keeps raw case, apostrophe, comma, and eliminates double periods.
    let edit = h.hear("Hey BurnOS, replace Q3 with Q4, don't delay in Report.md please?");
    assert_eq!(edit.card, Card::Voice, "{edit:?}");
    assert!(
        edit.text.contains("Q4, don't delay"),
        "expected raw punctuation/case preserved: {edit:?}"
    );
    assert!(
        !edit.text.contains(".."),
        "expected no double period in spoken diff: {edit:?}"
    );
    let applied = h.hear("Hey BurnOS, apply the edit");
    assert!(applied.text.contains("Applied the edit"), "{applied:?}");
    assert_eq!(
        fs::read_to_string(ws.join("Report.md"))?,
        "Ship Q4, don't delay now.\n"
    );

    // 3. Wake-prefixed Paperclip possessive budget check preserves case.
    let created = h.hear("Hey BurnOS, create a persistent researcher agent with a 5 dollar budget");
    assert_eq!(created.card, Card::Task, "{created:?}");
    let budget = h.hear("Hey BurnOS, check Researcher's budget");
    assert_eq!(budget.card, Card::Task, "{budget:?}");
    assert!(budget.text.to_lowercase().contains("researcher"), "{budget:?}");
    Ok(())
}

#[test]
fn gateway_secrets_bare_target_and_high_risk_tier_in_smart_mode() -> Result<()> {
    let dir = ProfileDir::fresh("w4-risk-tiers")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    // Switch to Smart mode: Everyday runs immediately, HighRisk requires approval.
    let smart = h.hear("smart approvals");
    assert_eq!(smart.card, Card::Settings, "{smart:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Smart);

    // Everyday gateway status runs immediately.
    let gw_status = h.hear("show messaging gateways");
    assert_eq!(gw_status.card, Card::Voice, "{gw_status:?}");
    assert!(!h.has_pending());

    // Bare platform send must NOT fabricate target "default".
    let bare = h.hear("send a message on telegram saying hello team");
    assert!(
        !bare.text.to_lowercase().contains("to default"),
        "must not invent 'default' target: {bare:?}"
    );
    if h.has_pending() {
        h.hear("cancel");
    }

    // Secret in outbound message must be blocked even in Auto mode.
    h.hear("turn off confirmation words");
    let leak = h.hear("send telegram message to ops saying token sk-live-1234567890abcdef1234567890");
    assert!(
        leak.text.to_lowercase().contains("credential")
            || leak.text.to_lowercase().contains("secret"),
        "expected secret rejection: {leak:?}"
    );

    // Return to Smart mode and verify HighRisk gates on Schedule::Delete, Updater, Paperclip budget.
    h.hear("smart approvals");

    // Create scheduled job -> Everyday (immediate in Smart).
    let sched = h.hear("schedule check builds every morning at 8am");
    assert_eq!(sched.card, Card::Task, "{sched:?}");
    assert!(!h.has_pending());

    // Delete scheduled job -> HighRisk (must require Approval in Smart!).
    let del_sched = h.hear("delete scheduled job 1");
    assert_eq!(del_sched.card, Card::Approval, "{del_sched:?}");
    assert!(h.has_pending());
    h.hear("cancel");

    // Enable automatic updates -> HighRisk in Smart.
    let auto_upd = h.hear("turn on automatic updates");
    assert_eq!(auto_upd.card, Card::Approval, "{auto_upd:?}");
    assert!(h.has_pending());
    h.hear("cancel");

    // Create Paperclip agent -> Everyday; raising/setting budget -> HighRisk in Smart.
    let agent = h.hear("create a persistent agent named Scout with a 5 dollar budget");
    assert_eq!(agent.card, Card::Task, "{agent:?}");
    assert!(!h.has_pending());

    let set_budget = h.hear("set Scout's budget to 50 dollars");
    assert_eq!(set_budget.card, Card::Approval, "{set_budget:?}");
    assert!(h.has_pending());
    h.hear("cancel");

    Ok(())
}

#[test]
fn scheduler_reminders_continuity_fallthrough_and_due_run_queue() -> Result<()> {
    let dir = ProfileDir::fresh("w4-scheduler")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    // Plain to-do reminders stay with plan_command (preserving existing plan tests).
    let todo = h.hear("Remind me to buy milk tomorrow.");
    assert_eq!(todo.card, Card::Task, "{todo:?}");
    assert!(
        todo.text.contains("Project plan") && todo.text.to_lowercase().contains("buy milk"),
        "expected plan_command to own plain todo reminder: {todo:?}"
    );

    // Explicit timed reminder routes to Scheduler BEFORE plan_command.
    let timed = h.hear("remind me to stretch in 15 minutes");
    assert_eq!(timed.card, Card::Task, "{timed:?}");
    assert!(
        timed.text.to_lowercase().contains("scheduled")
            || timed.text.to_lowercase().contains("stretch"),
        "expected Scheduler to handle timed reminder: {timed:?}"
    );

    // Continuity yields "pause job 1" / "resume job 1" to Scheduler when durable job 1 does not exist.
    let paused = h.hear("pause job 1");
    assert_eq!(paused.card, Card::Task, "{paused:?}");
    assert!(paused.text.to_lowercase().contains("paused"), "{paused:?}");

    let resumed = h.hear("resume job 1");
    assert_eq!(resumed.card, Card::Task, "{resumed:?}");
    assert!(resumed.text.to_lowercase().contains("resumed"), "{resumed:?}");

    // Triggering a scheduled job via RunNow queues a DueRun and executes it on idle poll().
    fs::write(dir.0.join("workspace").join("hello.txt"), "hi")?;
    let job2 = h.hear("schedule list files every hour");
    assert_eq!(job2.card, Card::Task, "{job2:?}");
    let run_now = h.hear("run scheduled job 2 now");
    assert_eq!(run_now.card, Card::Task, "{run_now:?}");
    let due_reply = poll_for_reply(&mut h, Duration::from_secs(2))
        .expect("expected queued scheduled DueRun to execute on idle poll");
    assert!(
        due_reply.text.contains("hello.txt") || due_reply.text.contains("Scheduled"),
        "expected DueRun execution reply: {due_reply:?}"
    );
    Ok(())
}

#[test]
fn paperclip_tasks_fallthrough_and_corrupt_json_quarantine() -> Result<()> {
    let dir = ProfileDir::fresh("w4-paperclip-corrupt")?;
    fs::create_dir_all(dir.0.join("workspace"))?;

    // Seed corrupt JSON files for all 4 persisted capability stores before opening Harness.
    for file in [
        "paperclip_state.json",
        "schedules.json",
        "board_directors.json",
        "teams.json",
    ] {
        fs::write(dir.0.join(file), "{corrupt json not valid!!!")?;
    }

    let mut h = open_simulated(&dir)?;

    // All capabilities must recover cleanly by quarantining corrupt files instead of failing.
    let sched = h.hear("list my scheduled jobs");
    assert_ne!(sched.card, Card::Error, "{sched:?}");
    let board = h.hear("convene the board on release readiness");
    assert_ne!(board.card, Card::Error, "{board:?}");
    h.hear("adjourn the board");
    let teams = h.hear("what are my teams doing?");
    assert_ne!(teams.card, Card::Error, "{teams:?}");
    let pc = h.hear("show agent budgets");
    assert_ne!(pc.card, Card::Error, "{pc:?}");

    // Verify quarantine files were created for all 4 corrupt stores.
    let entries: Vec<String> = fs::read_dir(&dir.0)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for stem in [
        "paperclip_state.json.corrupt.",
        "schedules.json.corrupt.",
        "board_directors.json.corrupt.",
        "teams.json.corrupt.",
    ] {
        assert!(
            entries.iter().any(|n| n.starts_with(stem)),
            "expected quarantine file starting with {stem} in {entries:?}"
        );
    }

    // "what are my tasks" & "what tasks are running" route to tasks.rs.
    let my_tasks = h.hear("what are my tasks");
    assert_eq!(my_tasks.card, Card::Task, "{my_tasks:?}");
    let active_tasks = h.hear("what tasks are running");
    assert_eq!(active_tasks.card, Card::Task, "{active_tasks:?}");

    // Create a Paperclip task and verify "cancel task 1" falls through tasks.rs to Paperclip.
    let add = h.hear("add task ship release notes");
    assert_eq!(add.card, Card::Task, "{add:?}");
    let cancel = h.hear("cancel task 1");
    assert_eq!(cancel.card, Card::Task, "{cancel:?}");
    assert!(
        cancel.text.to_lowercase().contains("cancel"),
        "expected Paperclip task 1 cancellation: {cancel:?}"
    );
    Ok(())
}

#[test]
fn live_x_auth_message_video_subactions_and_office_relative_cwd() -> Result<()> {
    let dir = ProfileDir::fresh("w4-adapters-office")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(ws.join("docs"))?;
    fs::write(ws.join("docs").join("Brief.MD"), "Q3 roadmap targets.\n")?;

    let transport = Arc::new(MockVideoAndXTransport::new());
    let mut h = open_simulated(&dir)?.with_adapter_transport(Some(transport.clone()));

    // 1. Live X search without credentials returns properly capitalized auth prompt.
    let x = h.hear("search X for BurnOS release");
    assert!(
        x.text.contains("X authentication is required first."),
        "expected capitalized live X auth prompt: {x:?}"
    );

    // 2. Video sub-action with explicit URL auto-analyzes target before reading transcript / listing chapters.
    let transcript = h.hear("read the transcript of https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    assert_eq!(transcript.card, Card::Voice, "{transcript:?}");
    assert!(
        transcript.text.contains("deployment walkthrough")
            || transcript.text.contains("deployment pipeline")
            || transcript.text.contains("SHA-256"),
        "expected transcript extracted after auto-analyzing URL: {transcript:?}"
    );
    let chapters = h.hear("list chapters in https://vimeo.com/123456789");
    assert_eq!(chapters.card, Card::Voice, "{chapters:?}");
    assert!(
        chapters.text.contains("Deployment Pipeline") || chapters.text.contains("Intro"),
        "expected chapters extracted after auto-analyzing Vimeo URL: {chapters:?}"
    );

    // 3. Relative cwd subdir resolution + non-trailing mixed-case filename in Office search & edit.
    let cd = h.hear("change directory to docs");
    assert_eq!(cd.card, Card::Terminal, "{cd:?}");

    let found = h.hear("search document Brief.MD for Q3");
    assert_eq!(found.card, Card::Voice, "{found:?}");
    assert!(
        found.text.contains("Q3 roadmap targets"),
        "expected non-trailing mixed-case subdir Office search hit: {found:?}"
    );

    let edit = h.hear("replace Q3 with Q4 in Brief.MD please?");
    assert_eq!(edit.card, Card::Voice, "{edit:?}");
    assert!(edit.text.contains("Before: Q3 roadmap targets. After: Q4 roadmap targets."), "{edit:?}");
    let applied = h.hear("apply the edit");
    assert!(applied.text.contains("Applied the edit"), "{applied:?}");
    assert_eq!(
        fs::read_to_string(ws.join("docs").join("Brief.MD"))?,
        "Q4 roadmap targets.\n"
    );
    Ok(())
}

#[test]
fn local_models_routing_not_shadowed_by_providers_or_picker() -> Result<()> {
    let dir = ProfileDir::fresh("w4-local-models")?;
    fs::create_dir_all(dir.0.join("workspace"))?;
    let mut h = open_simulated(&dir)?;

    // "use local model ..." must reach Updater/LocalModelRegistry, not providers.rs.
    let use_local = h.hear("use local model llama3");
    assert!(
        !use_local.text.to_lowercase().contains("provider"),
        "providers.rs must not shadow 'use local model': {use_local:?}"
    );

    // "set chat model to ..." when picker list is closed must not be hijacked as a picker error.
    let set_chat = h.hear("set chat model to llama3");
    assert!(
        !set_chat.text.to_lowercase().contains("say show models first"),
        "model_picker must not shadow named local model switch: {set_chat:?}"
    );

    // Bare "redo" when local model registry has no redo stack must NOT claim local model redo.
    let redo = h.hear("redo");
    assert!(
        !redo.text.to_lowercase().contains("local model"),
        "bare 'redo' must not hijack when can_redo() is false: {redo:?}"
    );
    Ok(())
}

#[test]
fn step_queue_lifecycle_compound_routing_non_app_idioms_and_approval_help() -> Result<()> {
    let dir = ProfileDir::fresh("w4-step-queue")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;
    let mut h = open_simulated(&dir)?;

    // 1. Approval help question gives BurnOS instructions without mutating approval_mode.
    let help = h.hear("How do I turn off approval words?");
    assert_eq!(help.card, Card::Settings, "{help:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Confirm);
    assert!(
        help.text.to_lowercase().contains("turn off approval words"),
        "{help:?}"
    );

    // 2. Compound folder + list splits via StepQueue (not folder named "Drafts and list files").
    let step1 = h.hear("Create a folder called Drafts and list files");
    assert_eq!(step1.card, Card::Approval, "{step1:?}");
    assert!(step1.text.contains("Drafts"), "{step1:?}");
    assert!(!step1.text.contains("list files"), "{step1:?}");
    // Cancelling review MUST clear remaining StepQueue so Step 2 never fires on poll().
    let cancelled = h.hear("cancel");
    assert_eq!(cancelled.card, Card::Approval, "{cancelled:?}");
    assert!(
        poll_for_reply(&mut h, Duration::from_millis(80)).is_none(),
        "Step 2 must not fire after cancel!"
    );
    assert!(!ws.join("Drafts").exists());

    // 2b. "Open Safari and search for Rust async" resolves to browser search (verified in Confirm review).
    let search = h.hear("Open Safari and search for Rust async");
    assert_eq!(search.card, Card::Approval, "{search:?}");
    assert!(
        search.text.to_lowercase().contains("rust async")
            && (search.text.to_lowercase().contains("duckduckgo")
                || search.text.to_lowercase().contains("google")
                || search.text.to_lowercase().contains("search")),
        "expected browser search review for 'Rust async': {search:?}"
    );
    h.hear("cancel");

    // 3. Switching approval mode mid-review dismisses review AND clears StepQueue.
    let step1_b = h.hear("Create a folder called Drafts2 and list files");
    assert_eq!(step1_b.card, Card::Approval, "{step1_b:?}");
    let sw = h.hear("turn off confirmation words");
    assert_eq!(sw.card, Card::Settings, "{sw:?}");
    assert_eq!(h.profile().approval_mode, ApprovalMode::Auto);
    assert!(
        poll_for_reply(&mut h, Duration::from_millis(80)).is_none(),
        "Step 2 must not fire after mid-review mode switch!"
    );
    assert!(!ws.join("Drafts2").exists());

    // 4. In Auto mode, compound folder + list executes both steps cleanly.
    let both = hear_and_settle(&mut h, "Create a folder called Drafts3 and list files");
    assert!(ws.join("Drafts3").is_dir());
    assert!(both.text.contains("Drafts3"), "{both:?}");

    // 5. Same-turn deictic compound: "Open Calculator and close that" closes Calculator!
    let open_close = hear_and_settle(&mut h, "Open Calculator and close that");
    assert_eq!(open_close.card, Card::Desktop, "{open_close:?}");
    assert!(
        open_close.text.contains("Closed Calculator"),
        "expected same-turn deictic close: {open_close:?}"
    );

    // 6. "Open Notes and write a grocery list" opens Notes, then routes Step 2 to Role::Agent.
    let notes_and_write = h.hear("Open Notes and write a grocery list");
    assert_eq!(notes_and_write.card, Card::Desktop, "{notes_and_write:?}");
    // Drain until Notes finishes and Step 2 creates the Agent task.
    let start = Instant::now();
    let mut step2_reply = None;
    while start.elapsed() < Duration::from_secs(4) {
        if let Some(r) = h.poll()
            && r.card == Card::Task
        {
            step2_reply = Some(r);
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let step2 = step2_reply.expect("expected Step 2 'write a grocery list' to start an Agent task");
    assert!(
        step2.text.to_lowercase().contains("grocery list"),
        "{step2:?}"
    );
    assert_eq!(
        h.profile().jobs.last().map(|j| &j.role),
        Some(&Role::Agent),
        "expected Role::Agent for actionable Step 2"
    );
    h.hard_stop();

    // 8. Non-app switch targets & close idioms must NEVER hijack app open/close.
    for phrase in [
        "switch to dark mode",
        "switch to Google",
        "kill two birds with one stone means what?",
        "close call right?",
        "shut the front door",
    ] {
        let r = h.hear(phrase);
        assert_ne!(
            r.card, Card::Desktop,
            "non-app phrase '{phrase}' must not hijack desktop app lifecycle: {r:?}"
        );
        h.hard_stop();
    }

    // 9. Unsupported bare keys ("delete", "home", "end", "page up", "page down") do not fire fake desktop shortcuts.
    for bare_key in ["delete", "home", "end", "page up", "page down"] {
        let r = h.hear(bare_key);
        assert_ne!(
            r.card, Card::Desktop,
            "bare word '{bare_key}' must not trigger desktop shortcut: {r:?}"
        );
        h.hard_stop();
    }

    Ok(())
}

#[derive(Clone, Default)]
struct RecordingDesktopBackend {
    dispatched: Arc<Mutex<Vec<String>>>,
}

impl Backend for RecordingDesktopBackend {
    fn focus(&mut self) -> Result<Target> {
        Ok(Target {
            pid: 42,
            window: "Editor".into(),
            focus: "Document".into(),
            editable: true,
            secure: false,
        })
    }

    fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
        Ok(vec!["Save".into(), "Cancel".into()])
    }

    fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
        match &proposal.command {
            Command::KeyChord(chord) => {
                self.press_key_chord(chord)
                    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
                Ok(format!("Sent {}.", chord.display_label()))
            }
            Command::Press(key) => {
                self.dispatched
                    .lock()
                    .unwrap()
                    .push(format!("press:{key}"));
                Ok(format!("Pressed {key}."))
            }
            other => {
                self.dispatched
                    .lock()
                    .unwrap()
                    .push(format!("other:{other:?}"));
                Ok("Dispatched.".into())
            }
        }
    }

    fn press_key_chord(&mut self, chord: &KeyChord) -> std::result::Result<(), String> {
        self.dispatched
            .lock()
            .unwrap()
            .push(format!("chord:{}", chord.display_label()));
        Ok(())
    }
}

#[test]
fn w4b_key_chord_dispatch_and_clipboard_precedence() -> Result<()> {
    let dir = ProfileDir::fresh("w4b-key-chords")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;
    let backend = RecordingDesktopBackend::default();
    let log = backend.dispatched.clone();
    let mut h = Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        Some(&ws),
        Desktop::new(backend, false),
    )?;

    // In Confirm mode, "press command shift p" proposes KeyChord review with display label.
    let review = h.hear("press command shift p");
    assert_eq!(review.card, Card::Approval, "{review:?}");
    assert!(
        review.text.contains("Shift+P"),
        "expected KeyChord review label: {review:?}"
    );
    h.hear("cancel");

    // In Auto mode, KeyChords and extended single keys dispatch cleanly.
    h.hear("turn off approval words");
    let palette = h.hear("press command shift p");
    assert_eq!(palette.card, Card::Desktop, "{palette:?}");
    let select_all = h.hear("select all");
    assert_eq!(select_all.card, Card::Desktop, "{select_all:?}");
    let press_del = h.hear("press delete");
    assert_eq!(press_del.card, Card::Desktop, "{press_del:?}");

    let events = log.lock().unwrap().clone();
    assert!(
        events.iter().any(|e| e.starts_with("chord:") && e.ends_with("+Shift+P")),
        "expected Cmd/Ctrl+Shift+P chord dispatch: {events:?}"
    );
    assert!(
        events.iter().any(|e| e.starts_with("chord:") && e.ends_with("+A")),
        "expected select-all chord dispatch: {events:?}"
    );
    assert!(
        events.iter().any(|e| e == "press:delete"),
        "expected press:delete dispatch: {events:?}"
    );

    // "copy that" must stay on explicit_clipboard_command (NOT hijacked by KeyChord!).
    let before_len = log.lock().unwrap().len();
    let copy_that = h.hear("copy that");
    assert_eq!(copy_that.card, Card::Voice, "{copy_that:?}");
    assert_eq!(
        log.lock().unwrap().len(),
        before_len,
        "'copy that' must not dispatch a desktop key chord"
    );
    Ok(())
}

#[test]
fn w4b_teams_multi_item_delivery_non_ascii_and_board_non_hijack() -> Result<()> {
    let dir = ProfileDir::fresh("w4b-teams-board")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;

    // 1. Verify TeamManager multi-item delivery via poll_floor_for_delivery after user speech.
    {
        let mut mgr = TeamManager::open(&dir.0)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let t1 = mgr.create_team_at("alpha", "task one", Vec::new(), now)?;
        let t2 = mgr.create_team_at("beta", "task two", Vec::new(), now)?;
        let t3 = mgr.create_team_at("gamma", "task three", Vec::new(), now)?;
        let _ = mgr.on_user_speech_start_at(now);
        let _ = mgr.report_completion_at(t1.id, t1.generation, "Update one.", Vec::new(), now);
        let _ = mgr.report_completion_at(t2.id, t2.generation, "Update two.", Vec::new(), now + 1);
        let _ = mgr.report_completion_at(t3.id, t3.generation, "Update three.", Vec::new(), now + 2);
        // While user is speaking, floor holds cleanly.
        assert!(mgr.poll_floor_for_delivery(now + 2).is_none());
        // Releasing user speech via clear_user_speech lets all 3 deliver 1 -> 2 -> 3 without drops or wedging.
        mgr.clear_user_speech();
        let g1 = mgr.poll_floor_for_delivery(now + 3).expect("delivery 1");
        let g2 = mgr.poll_floor_for_delivery(now + 4).expect("delivery 2");
        let g3 = mgr.poll_floor_for_delivery(now + 5).expect("delivery 3");
        assert!(g1.attributed_text.contains("Update one."), "{g1:?}");
        assert!(g2.attributed_text.contains("Update two."), "{g2:?}");
        assert!(g3.attributed_text.contains("Update three."), "{g3:?}");
        assert!(mgr.poll_floor_for_delivery(now + 6).is_none());
    }

    // 2. Non-ASCII UTF-8 team creation via Harness::hear must never panic.
    let mut h = open_simulated(&dir)?;
    let _ = h.hear("create a research team to compare runtimes");
    let cafe = h.hear("create a café team to roast beans");
    assert_eq!(cafe.card, Card::Task, "{cafe:?}");
    assert!(cafe.text.to_lowercase().contains("café"), "{cafe:?}");

    // 3. Inactive Board must NOT hijack team directives or "next speaker".
    let team_dir = h.hear("ask the research team to fix tests");
    assert!(
        !team_dir.text.to_lowercase().contains("director")
            && !team_dir.text.to_lowercase().contains("board"),
        "inactive Board must not hijack team directive: {team_dir:?}"
    );
    let next_sp = h.hear("next speaker");
    assert_eq!(next_sp.card, Card::Task, "expected Teams to own 'next speaker' when Board inactive: {next_sp:?}");

    // 4. Active Board vote tally is concise (<= 300B) with clean punctuation.
    let convened = h.hear("convene the board on shipping 2.0");
    assert_eq!(convened.card, Card::Voice, "{convened:?}");
    let vote = h.hear("call a vote");
    assert_eq!(vote.card, Card::Voice, "{vote:?}");
    assert!(
        vote.text.len() <= 300 && !vote.text.contains(".."),
        "expected concise, clean vote tally (<= 300B): {vote:?}"
    );
    h.hear("adjourn the board");
    Ok(())
}

#[test]
fn w4b_paperclip_budgets_scheduler_dual_due_and_updater_policy_persistence() -> Result<()> {
    let dir = ProfileDir::fresh("w4b-pc-sched-upd")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;
    fs::write(ws.join("alpha.txt"), "a")?;

    let mut h = open_simulated(&dir)?;
    h.hear("turn off approval words");

    // 1. Paperclip per-agent spoken budgets & non-hijack on unregistered "give Bob $5".
    let c1 = h.hear("create a persistent researcher agent with a 5 dollar budget");
    assert_eq!(c1.card, Card::Task, "{c1:?}");
    let budgets = h.hear("show agent budgets");
    assert_eq!(budgets.card, Card::Task, "{budgets:?}");
    assert!(
        budgets.text.to_lowercase().contains("researcher"),
        "expected per-agent budget summary in spoken text: {budgets:?}"
    );
    let bob = h.hear("give Bob $5");
    assert!(
        !bob.text.to_lowercase().contains("paperclip")
            && !bob.text.to_lowercase().contains("budget")
            && bob.card != Card::Task,
        "unregistered 'give Bob $5' must not be hijacked by Paperclip: {bob:?}"
    );
    h.hard_stop();

    // 2. Scheduler: 2 simultaneous due jobs BOTH execute cleanly across consecutive idle poll() ticks.
    assert_eq!(h.hear("schedule list files every hour").card, Card::Task);
    assert_eq!(h.hear("schedule pwd every hour").card, Card::Task);
    assert_eq!(h.hear("run scheduled job 1 now").card, Card::Task);
    assert_eq!(h.hear("run scheduled job 2 now").card, Card::Task);
    let run1 = poll_for_reply(&mut h, Duration::from_secs(2))
        .expect("expected due job 1 to execute on poll 1");
    let run2 = poll_for_reply(&mut h, Duration::from_secs(2))
        .expect("expected due job 2 to execute on poll 2");
    assert!(
        run1.text.contains("alpha.txt") || run1.text.contains("Workspace root"),
        "{run1:?}"
    );
    assert!(
        run2.text.contains("alpha.txt") || run2.text.contains("Workspace root"),
        "{run2:?}"
    );
    assert_ne!(run1.text, run2.text, "both distinct scheduled jobs must execute");

    // 3. Updater: natural local server model add + undo + redo + policy persistence across reopen.
    let added = h.hear("add a local model called llama3 at http://127.0.0.1:11434/v1");
    assert_eq!(added.card, Card::Models, "{added:?}");
    let switched = h.hear("use local model llama3");
    assert_eq!(switched.card, Card::Models, "{switched:?}");
    let undone = h.hear("undo");
    assert_eq!(undone.card, Card::Models, "{undone:?}");
    let redone = h.hear("redo");
    assert_eq!(redone.card, Card::Models, "{redone:?}");
    assert!(redone.text.to_lowercase().contains("llama3"), "{redone:?}");

    let auto_on = h.hear("turn on automatic updates");
    assert_eq!(auto_on.card, Card::Voice, "{auto_on:?}");
    let no_staged = h.hear("install the update");
    assert_eq!(no_staged.card, Card::Voice, "{no_staged:?}");
    assert!(
        no_staged.text.to_lowercase().contains("no update is staged"),
        "{no_staged:?}"
    );
    drop(h);

    // Reopen Harness on the same profile directory and verify UpdatePolicy persisted.
    let mut h2 = open_simulated(&dir)?;
    let status = h2.hear("show update status");
    assert_eq!(status.card, Card::Voice, "{status:?}");
    assert!(
        status.text.to_lowercase().contains("automatic checks enabled"),
        "expected persisted UpdatePolicy across reopen: {status:?}"
    );
    Ok(())
}

#[test]
fn w5b_hotfixes_step1_error_clears_queue_appearance_and_search_engine_switch() -> Result<()> {
    let dir = ProfileDir::fresh("w5b-hotfixes")?;
    let ws = dir.0.join("workspace");
    fs::create_dir_all(&ws)?;

    // A07: Preview-only harness where Step 1 ("Open Notes") returns Err("Preview only. Nothing opened.")
    // MUST clear Step 2 ("write a grocery list") so poll() never fires Step 2!
    let mut preview_h = Harness::open(
        &dir.0,
        dir.0.join("absent-model"),
        Some(&ws),
        Desktop::new(Detached, true),
    )?;
    let err_reply = preview_h.hear("Open Notes and write a grocery list");
    assert_eq!(err_reply.card, Card::Error, "{err_reply:?}");
    assert!(
        err_reply.text.contains("Preview only"),
        "expected preview-only error on Step 1: {err_reply:?}"
    );
    assert!(
        poll_for_reply(&mut preview_h, Duration::from_millis(80)).is_none(),
        "Step 2 must NOT fire on poll() after Step 1 returned Err!"
    );
    assert!(
        preview_h.profile().jobs.is_empty(),
        "no Agent job may be spawned after Step 1 failed"
    );

    // A09/A10: "switch to dark mode" / "switch to light mode" return deterministic honest system appearance guidance.
    for phrase in [
        "switch to dark mode",
        "switch to light mode",
        "turn on dark mode",
        "enable light mode",
    ] {
        let r = preview_h.hear(phrase);
        assert_eq!(r.card, Card::Settings, "{phrase} -> {r:?}");
        assert!(
            r.text.contains("system appearance") && r.text.contains("System Settings"),
            "expected honest appearance reply for '{phrase}': {r:?}"
        );
    }

    // H06: "switch to Google" / "switch to Bing" switches default search engine cleanly.
    let to_google = preview_h.hear("switch to Google");
    assert_eq!(to_google.card, Card::Settings, "{to_google:?}");
    assert!(to_google.text.contains("Google"), "{to_google:?}");
    let to_bing = preview_h.hear("switch to Bing");
    assert_eq!(to_bing.card, Card::Settings, "{to_bing:?}");
    assert!(to_bing.text.contains("Bing"), "{to_bing:?}");

    Ok(())
}
