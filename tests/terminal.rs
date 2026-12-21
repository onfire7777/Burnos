//! Run a dependency-free Rust sample through an approved terminal in a
//! disposable workspace. No microphone, speaker, personal data or network.
mod common;
use burnos::{
    Result,
    desktop::{Desktop, Detached},
    harness::{Card, Harness, Reply, View},
    store::Status,
};
use common::{ProfileDir, approval};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn sample(root: &Path) -> Result<()> {
    fs::create_dir(root.join("src"))?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"voice_fixture\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
    )?;
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"voice_fixture\"\nversion = \"0.1.0\"\n",
    )?;
    fs::write(
        root.join("src/lib.rs"),
        r#"
        #[test]
        fn wait_for_release(){
            use std::{fs,thread,time::{Duration,Instant}};
            fs::write("started", "ready").unwrap();
            let t = Instant::now();
            while !std::path::Path::new("release").exists(){
                assert!(t.elapsed()<Duration::from_secs(32));
                thread::sleep(Duration::from_millis(5));
            }
            fs::write("completed","done").unwrap();
        }
    "#,
    )?;
    Ok(())
}

fn exercise(mut say: impl FnMut(&mut Harness, &str) -> Result<Reply>) -> Result<()> {
    let dir = ProfileDir::fresh("process")?;
    let mut h = Harness::open(
        &dir.0,
        dir.0.join("absent"),
        None,
        Desktop::new(Detached, true),
    )?;
    sample(&h.workspace)?;
    let root = h.workspace.clone();
    let mut speak = |h: &mut Harness, text: &str| -> Result<Reply> {
        let r = say(h, text)?;
        eprintln!("{text} → {}", r.text);
        Ok(r)
    };
    assert_eq!(speak(&mut h, "Open a terminal.")?.card, Card::Terminal);
    let review = speak(&mut h, "Run the tests.")?;
    assert!(review.text.contains("cargo test --locked"));
    assert!(!root.join("target").exists());
    let challenge = |r| format!("Confirm {}.", approval(r).strip_prefix("confirm ").unwrap());
    let mut watched = speak(&mut h, &challenge(&review))?;
    assert!(
        matches!(watched.view, View::Process { terminal: 1, .. }),
        "{watched:?}"
    );
    let start = Instant::now();
    while !root.join("started").exists() {
        if let Some(r) = h.poll() {
            panic!("test did not start: {r:?}")
        }
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(12));
    }
    loop {
        watched = h.hear("Watch task one");
        if matches!(&watched.view,View::Process{lines,..} if lines.iter().any(|l|l.contains("running 1 test")))
        {
            break;
        }
        if let Some(r) = h.poll() {
            panic!("completion arrived before release: {r:?}")
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{watched:?}");
        std::thread::sleep(Duration::from_millis(120));
    }
    let card = speak(&mut h, "Show terminal one.")?;
    assert!(matches!(card.view, View::Process { task: 1, .. }));
    let last = speak(&mut h, "Read the last lines.")?;
    assert!(last.text.contains("running 1 test"), "{last:?}");
    let stopped = speak(&mut h, "Stop terminal one.")?;
    assert!(stopped.text.contains("Stop requested"));
    assert_eq!(h.profile().jobs[0].status, Status::Unconfirmed);
    assert!(h.profile().history.is_empty() && !h.busy());
    std::thread::sleep(Duration::from_millis(250));
    fs::write(root.join("release"), "released")?;
    std::thread::sleep(Duration::from_millis(180));
    assert!(
        !root.join("completed").exists(),
        "cancelled descendant kept running"
    );
    assert!(h.poll().is_none());

    let review = speak(&mut h, "Run the tests.")?;
    let started = speak(&mut h, &challenge(&review))?;
    assert_eq!(started.card, Card::Terminal);
    let start = Instant::now();
    while h.busy() {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(h.profile().jobs[1].status, Status::Finished);
    assert!(root.join("completed").exists());
    let out = speak(&mut h, "Read terminal one output.")?;
    assert!(out.text.contains("1 passed"), "{out:?}");
    assert!(h.profile().history.is_empty() && !h.has_pending());
    Ok(())
}

#[test]
fn terminal_progress_stop_and_clean_rerun() -> Result<()> {
    exercise(|h, text| Ok(h.hear(text)))
}

#[test]
#[ignore = "requires BURNOS_MODELS"]
fn voice_operates_a_real_local_terminal() -> Result<()> {
    exercise(common::spoken(Harness::hear)?)
}

#[test]
fn questions_about_terminals_do_not_open_one() -> Result<()> {
    let dir = ProfileDir::fresh("questions")?;
    let mut h = Harness::open(
        &dir.0,
        dir.0.join("absent"),
        None,
        Desktop::new(Detached, true),
    )?;
    assert_eq!(h.hear("What is a terminal?").card, Card::Caption);
    assert!(h.profile().terminals.is_empty());
    for (request, program) in [
        ("Show the Rust version.", "rustc --version"),
        ("Show the Git version.", "git --version"),
        ("Show the cargo version.", "cargo --version"),
    ] {
        let r = h.hear(request);
        assert_eq!(r.card, Card::Approval);
        assert!(r.text.contains(program));
        h.hear("cancel");
    }
    Ok(())
}

#[test]
fn quit_while_project_is_running() -> Result<()> {
    const VARIABLE: &str = "BURNOS_QUIT_FIXTURE_DIR";
    if let Some(dir) = std::env::var_os(VARIABLE) {
        let mut h = Harness::open(
            Path::new(&dir),
            Path::new(&dir).join("absent"),
            None,
            Desktop::new(Detached, true),
        )?;
        sample(&h.workspace)?;
        h.hear("Open a terminal");
        let next = approval(&h.hear("run the tests"));
        assert!(matches!(h.hear(&next).view, View::Process { .. }));
        let start = Instant::now();
        while !h.workspace.join("started").exists() {
            if let Some(r) = h.poll() {
                panic!("Project did not start: {r:?}")
            }
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(8));
        }
        // Simulate an early return from the native event loop. No opportunity
        // to depend on a final poll or concurrent clean-up by unrelated jobs.
        drop(h);
        std::process::exit(0);
    }
    let dir = ProfileDir::fresh("quit-during-run")?;
    let workspace = burnos::store::Store::open(&dir.0)?.workspace();
    let result = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "quit_while_project_is_running", "--nocapture"])
        .env(VARIABLE, &dir.0)
        .status()?;
    assert!(result.success());
    assert!(workspace.join("started").exists());
    fs::write(workspace.join("release"), "released")?;
    std::thread::sleep(Duration::from_millis(350));
    assert!(
        !workspace.join("completed").exists(),
        "project outlived the app"
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires BURNOS_MODELS and the macOS cat program"]
fn voice_drives_an_interactive_program_and_reports_usage() -> Result<()> {
    let dir = ProfileDir::fresh("pipe-voice")?;
    let mut h = Harness::open(
        &dir.0,
        dir.0.join("absent"),
        None,
        Desktop::new(Detached, true),
    )?;
    let mut say = common::spoken(|h, transcript| {
        let r = h.hear(transcript);
        eprintln!("{transcript} → {}", r.text);
        r
    })?;
    let mut review = |h: &mut Harness, phrase: &str| -> Result<Reply> {
        let r = say(h, phrase)?;
        assert_eq!(r.card, Card::Approval, "{phrase} {r:?}");
        say(
            h,
            &format!(
                "Confirm {}.",
                approval(&r).strip_prefix("confirm ").unwrap()
            ),
        )
    };
    let r = review(&mut h, "Start interactive program cat.")?;
    assert_eq!(r.card, Card::Terminal, "{r:?}");
    let start = Instant::now();
    loop {
        h.poll();
        if matches!(
            h.hear("Watch terminal one").view,
            View::Process {
                accepts_input: true,
                ..
            }
        ) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        review(&mut h, "Send to terminal one blue sky.")?.card,
        Card::Terminal
    );
    let start = Instant::now();
    while h.profile().jobs[0].progress != "Input sent." {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(3));
    }
    assert_eq!(review(&mut h, "Close input.")?.card, Card::Terminal);
    let start = Instant::now();
    while h.busy() {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(4));
        std::thread::sleep(Duration::from_millis(3));
    }
    assert_eq!(h.profile().jobs[0].status, Status::Finished);
    assert!(
        h.profile().jobs[0]
            .result
            .to_lowercase()
            .contains("blue sky")
    );
    let usage = say(&mut h, "Show task one context.")?;
    assert!(usage.text.contains("without calling a model"));
    let review = say(&mut h, "Run program Rust C double dash version.")?;
    assert!(review.text.contains("rustc --version"), "{review:?}");
    h.hear("cancel");
    Ok(())
}

#[test]
fn swapping_nested_working_folder_needs_new_review() -> Result<()> {
    let dir = ProfileDir::fresh("changed-subfolder")?;
    let mut h = Harness::open(
        &dir.0,
        dir.0.join("absent"),
        None,
        Desktop::new(Detached, true),
    )?;
    let folder = h.workspace.join("tools");
    fs::create_dir(&folder)?;
    assert_eq!(h.hear("change folder to tools").card, Card::Terminal);
    let review = h.hear("show rust version");
    let code = approval(&review);
    fs::rename(&folder, h.workspace.join("old"))?;
    fs::create_dir(&folder)?;
    let rejected = h.hear(&code);
    assert_eq!(rejected.card, Card::Error, "{rejected:?}");
    assert!(h.profile().jobs.is_empty() && !h.busy());
    assert_eq!(h.hear("show rust version").card, Card::Approval);
    Ok(())
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires the local voice pack, router, chat model and macOS cat"]
fn spoken_terminal_prompt_and_private_answer() -> Result<()> {
    let dir = ProfileDir::fresh("spoken-prompt")?;
    let model = std::path::PathBuf::from(std::env::var("BURNOS_MODELS")?).join("qwen3.gguf");
    let mut h = Harness::open(&dir.0, model, None, Desktop::new(Detached, true))?;
    let mut say = common::spoken(|h, heard| {
        let r = h.hear(heard);
        eprintln!("{heard} → {:?} {}", r.card, r.text);
        r
    })?;
    let challenge =
        |r: &Reply| format!("Confirm {}.", approval(r).strip_prefix("confirm ").unwrap());
    let r = say(
        &mut h,
        "Can you get cat up in an interactive terminal for me?",
    )?;
    assert_eq!(r.card, Card::Approval, "{r:?}");
    assert!(r.text.contains("/bin/cat") && r.text.contains("console input"));
    assert!(matches!(
        say(&mut h, &challenge(&r))?.view,
        View::Process { .. }
    ));
    let wait_for = |h: &mut Harness, substring: &str| {
        let start = Instant::now();
        loop {
            h.poll();
            let w = h.hear("watch terminal one");
            if matches!(&w.view,View::Process{accepts_input:true,console:true,lines,..} if substring.is_empty() || lines.iter().any(|v|v.to_lowercase().contains(substring)))
            {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(8), "{w:?}");
            std::thread::sleep(Duration::from_millis(30));
        }
    };
    wait_for(&mut h, "");
    let r = say(&mut h, "Can you tell the program blue sky?")?;
    assert!(
        r.text.to_lowercase().contains("blue sky") && r.text.contains("press Return"),
        "{r:?}"
    );
    assert_eq!(say(&mut h, &challenge(&r))?.card, Card::Terminal);
    wait_for(&mut h, "blue sky");
    let r = say(&mut h, "Could you press down in that terminal?")?;
    assert!(
        r.card == Card::Approval && r.text.contains("down key"),
        "{r:?}"
    );
    say(&mut h, "Cancel.")?;
    let r = say(&mut h, "Can you explain the output in this terminal?")?;
    assert!(
        r.card == Card::Terminal && r.text.contains("Unsaved"),
        "{r:?}"
    );
    let start = Instant::now();
    loop {
        if let Some(r) = h.poll() {
            eprintln!("Local response → {}", r.text);
            assert!(
                r.text.starts_with("From terminal 1.") && r.text.to_lowercase().contains("blue"),
                "{r:?}"
            );
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(65));
        std::thread::sleep(Duration::from_millis(15));
    }
    let r = say(&mut h, "Can you close the input on that program?")?;
    assert!(r.text.contains("end-of-file"), "{r:?}");
    say(&mut h, &challenge(&r))?;
    let start = Instant::now();
    while h.busy() {
        h.poll();
        assert!(start.elapsed() < Duration::from_secs(6));
        std::thread::sleep(Duration::from_millis(4));
    }
    assert!(h.profile().history.is_empty() && h.profile().jobs.len() == 1 && !h.has_pending());
    let job = &h.profile().jobs[0];
    assert!(
        job.status == Status::Finished && job.result.to_lowercase().contains("blue sky"),
        "{job:?}"
    );
    Ok(())
}
