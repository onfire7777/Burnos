//! End-to-end integration tests for workspace resolution + bounded terminal
//! execution, output capture, cancellation, and path-escape rejection.
//!
//! EXCLUSIVE OWNERSHIP: task `t_891c2ee7` (`burnos-qa`).
//! Exercises the public `burnos_termws` API across `workspace` and `terminal`.

use burnos_termws::{
    CancelReason, CancellationMode, CancellationPolicy, CommandSpec, EnvPolicy,
    LocalTerminalManager, LocalTerminalSession, OutputLimits, OutputRead, SessionState,
    TermWsError, TerminalError, TerminalRunner, TerminalSessionHandle, WorkspaceCommandRequest,
    WorkspaceDiscoveryOptions, WorkspaceError, WorkspaceGuard, WorkspaceRegistry,
    WorkspaceResolver, spawn_in_spoken_workspace, spawn_in_workspace,
};
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const BOUND: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(5);
const HELPER_TEST: &str = "integration_child_fixture";
const ROLE_ENV: &str = "BURNOS_TERMWS_ITEST_ROLE";
const SENTINEL_ENV: &str = "BURNOS_TERMWS_ITEST_SENTINEL";
const EXPECTED_CWD_ENV: &str = "BURNOS_TERMWS_ITEST_EXPECTED_CWD";
const WORKSPACE_ROOT_ENV: &str = "BURNOS_TERMWS_ITEST_WORKSPACE_ROOT";

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

/// Pure-std RAII temporary directory isolated under `TMPDIR` / `temp_dir()`.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let base = env::temp_dir();
        let pid = process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for _ in 0..64 {
            let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("burnos-termws-it-{prefix}-{pid}-{nanos}-{seq}"));
            if fs::create_dir(&candidate).is_ok() {
                let canonical = fs::canonicalize(&candidate).unwrap_or(candidate);
                return Self { path: canonical };
            }
        }
        panic!(
            "failed to allocate unique temp dir under {}",
            base.display()
        );
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn current_exe_str() -> String {
    env::current_exe()
        .expect("current test executable path")
        .to_str()
        .expect("UTF-8 test executable path")
        .to_owned()
}

fn fixture_request(role: &str) -> WorkspaceCommandRequest {
    let mut req = WorkspaceCommandRequest::new(current_exe_str())
        .with_args(["--exact", HELPER_TEST, "--nocapture"])
        .with_timeout(BOUND);
    req.extra_env.insert(ROLE_ENV.into(), role.into());
    req
}

fn test_manager(max_sessions: usize) -> LocalTerminalManager {
    LocalTerminalManager::new(
        CancellationPolicy {
            grace_period: Duration::from_millis(60),
            ..CancellationPolicy::default()
        },
        max_sessions,
    )
}

fn wait_for_output(session: &LocalTerminalSession, needle: &str) -> OutputRead {
    let started = Instant::now();
    loop {
        let read = session.read_output(0);
        if read.chunks.iter().any(|chunk| chunk.text.contains(needle)) {
            return read;
        }
        assert!(
            !read.is_eof && started.elapsed() < BOUND,
            "timed out waiting for '{needle}'; state={:?}, stdout={:?}, stderr={:?}",
            session.state(),
            session.snapshot().stdout.text,
            session.snapshot().stderr.text,
        );
        thread::sleep(POLL);
    }
}

#[cfg(unix)]
fn assert_pid_gone(pid: i32, context: &str) {
    assert!(pid > 1, "expected valid child pid in {context}");
    let started = Instant::now();
    // SAFETY: signal 0 only probes whether the test descendant PID still exists.
    while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "descendant pid {pid} still alive after {context}"
        );
        thread::sleep(POLL);
    }
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "expected ESRCH for terminated descendant pid {pid} in {context}"
    );
}

/// Self-invoked pure-Rust child fixture used by the integration tests.
/// No shell interpreter is ever spawned.
#[test]
fn integration_child_fixture() {
    let Ok(role) = env::var(ROLE_ENV) else {
        return;
    };

    match role.as_str() {
        "verify-env-and-cwd" => {
            let actual_cwd = env::current_dir().unwrap().canonicalize().unwrap();
            let expected_cwd = PathBuf::from(env::var(EXPECTED_CWD_ENV).unwrap())
                .canonicalize()
                .unwrap();
            assert_eq!(actual_cwd, expected_cwd, "unexpected child working dir");

            // Non-interactive defaults must be enforced; unrelated host vars must not leak.
            assert_eq!(env::var("GIT_TERMINAL_PROMPT").as_deref(), Ok("0"));
            assert_eq!(env::var("GIT_PAGER").as_deref(), Ok("cat"));
            assert_eq!(env::var("CARGO_TERM_COLOR").as_deref(), Ok("never"));
            assert_eq!(env::var("NO_COLOR").as_deref(), Ok("1"));
            assert!(
                env::var_os("CARGO_MANIFEST_DIR").is_none(),
                "unlisted host env leaked"
            );

            // Workspace root must never remain on PATH when stripped.
            if let (Ok(ws_root), Some(path_val)) =
                (env::var(WORKSPACE_ROOT_ENV), env::var_os("PATH"))
            {
                let ws_root = PathBuf::from(ws_root).canonicalize().unwrap();
                for dir in env::split_paths(&path_val) {
                    assert!(dir.is_absolute(), "relative PATH entry leaked: {dir:?}");
                    if let Ok(canon) = dir.canonicalize() {
                        assert!(
                            !canon.starts_with(&ws_root),
                            "workspace dir leaked in PATH: {canon:?}"
                        );
                    }
                }
            }

            println!("workspace-cwd={}", actual_cwd.display());
            io::stdout().flush().unwrap();
            eprintln!("workspace-stderr=ok");
        }
        "bounded-and-nonzero" => {
            println!("\x1b[32mHEAD-OK\x1b[0m\u{202e}clean");
            println!("API_KEY=itest_synthetic_secret_999");
            println!("Authorization: Bearer itest_synthetic_bearer_999");
            println!("{}", "L".repeat(256));
            let unit = "é".repeat(48);
            for i in 0..40 {
                println!("out-line-{i} {unit}");
                eprintln!("err-line-{i} {unit}");
            }
            println!("TAIL-STDOUT-FINAL");
            io::stdout().flush().unwrap();
            eprintln!("TAIL-STDERR-FINAL");
            io::stderr().flush().unwrap();
            process::exit(42);
        }
        "echo-stdin" => {
            println!("stdin-ready");
            io::stdout().flush().unwrap();
            let mut input = String::new();
            io::stdin().read_to_string(&mut input).unwrap();
            eprintln!("echoed={input}");
        }
        "sentinel-if-spawned" => {
            if let Ok(path) = env::var(SENTINEL_ENV) {
                let _ = fs::write(path, "unexpectedly spawned");
            }
        }
        "sleep-and-write-sentinel" => {
            #[cfg(unix)]
            {
                // SAFETY: only this dedicated test descendant ignores SIGTERM to
                // verify cooperative-to-forced escalation and process-group kill.
                unsafe {
                    libc::signal(libc::SIGTERM, libc::SIG_IGN);
                }
            }
            println!("descendant-ready");
            io::stdout().flush().unwrap();
            thread::sleep(Duration::from_millis(300));
            if let Ok(path) = env::var(SENTINEL_ENV) {
                let _ = fs::write(path, "orphan-wrote");
            }
            thread::sleep(Duration::from_secs(2));
        }
        "spawn-descendant-and-wait" => {
            let sentinel = env::var(SENTINEL_ENV).unwrap();
            let mut child = process::Command::new(env::current_exe().unwrap())
                .args(["--exact", HELPER_TEST, "--nocapture"])
                .env_clear()
                .env(ROLE_ENV, "sleep-and-write-sentinel")
                .env(SENTINEL_ENV, &sentinel)
                .stdout(process::Stdio::piped())
                .spawn()
                .unwrap();

            use io::BufRead;
            let mut reader = io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            while !line.contains("descendant-ready") {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            }
            eprintln!("descendant-pid={}", child.id());
            io::stderr().flush().unwrap();
            thread::sleep(Duration::from_secs(3));
            // If not cancelled, also write sentinel.
            let _ = fs::write(sentinel, "leader-wrote");
            let _ = child.kill();
            let _ = child.wait();
        }
        other => panic!("unexpected integration fixture role: {other}"),
    }
}

#[test]
fn discover_resolve_spoken_and_run_bounded_session_in_subdir() {
    let tmp = TempDir::new("discover-run");
    let browse_root = tmp.path().join("Projects");
    let alpha = browse_root.join("BurnOS-Alpha");
    let alpha_sub = alpha.join("crates").join("demo");
    let beta = browse_root.join("Other-App");
    fs::create_dir_all(&alpha_sub).unwrap();
    fs::create_dir_all(&beta).unwrap();
    fs::create_dir_all(browse_root.join(".hidden-proj")).unwrap();
    fs::write(alpha.join("Cargo.toml"), "[package]\nname = \"alpha\"\n").unwrap();
    fs::write(alpha.join("README.md"), "# alpha\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&alpha, browse_root.join("BurnOS-Link")).unwrap();

    let mut registry = WorkspaceRegistry::default();

    // 1. Discover project folders with voice-normalized filter; hidden/symlink excluded.
    let page = registry
        .discover_under(
            &browse_root,
            &WorkspaceDiscoveryOptions {
                filter: Some("burn os".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(page.total_matched, 1);
    assert!(!page.truncated);
    assert_eq!(page.items.len(), 1);
    let discovered = &page.items[0];
    assert_eq!(discovered.ordinal, 1);
    assert_eq!(discovered.label, "BurnOS-Alpha");
    assert!(discovered.metadata.has_cargo_toml);
    assert_eq!(
        discovered.metadata.project_kind_hint.as_deref(),
        Some("rust")
    );

    // 2. Register discovered project with spoken alias and verify ambiguity checks.
    let ws = registry
        .register(
            &discovered.canonical_path,
            Some(discovered.label.clone()),
            vec!["alpha workspace".into(), "shared alias".into()],
        )
        .unwrap();
    assert_eq!(ws.identity, discovered.identity);
    assert_eq!(ws.id.as_str(), "burnos-alpha");

    registry
        .register(&beta, None, vec!["Shared-Alias".into()])
        .unwrap();
    assert!(matches!(
        registry.resolve_spoken("shared alias"),
        Err(WorkspaceError::AmbiguousAlias { candidates, .. })
            if candidates == ["BurnOS-Alpha", "Other-App"]
    ));
    assert!(matches!(
        registry.resolve_spoken("nonexistent project"),
        Err(WorkspaceError::NotFound { .. })
    ));

    // 3. Resolve by spoken alias and spawn bounded session in nested subdirectory.
    let runner = test_manager(4);
    let mut request = fixture_request("verify-env-and-cwd").with_relative_cwd("crates/./demo");
    request.extra_env.insert(
        EXPECTED_CWD_ENV.into(),
        alpha_sub.to_string_lossy().into_owned(),
    );
    request.extra_env.insert(
        WORKSPACE_ROOT_ENV.into(),
        alpha.to_string_lossy().into_owned(),
    );

    let session = spawn_in_spoken_workspace(
        &runner,
        &registry,
        "Alpha_Workspace!",
        request,
        &EnvPolicy::default(),
    )
    .unwrap();

    let state = session.wait(Some(BOUND)).unwrap();
    assert_eq!(
        state.exit_code(),
        Some(0),
        "unexpected exit state: {state:?}"
    );
    assert!(matches!(
        state,
        SessionState::Exited { outcome, .. } if outcome.success && outcome.code == Some(0)
    ));

    let snap = session.snapshot();
    assert!(
        snap.stdout
            .text
            .contains(&format!("workspace-cwd={}", alpha_sub.display())),
        "stdout was: {:?}",
        snap.stdout.text
    );
    assert_eq!(snap.stderr.text, "workspace-stderr=ok\n");

    let summary = session.summary();
    assert_eq!(summary.workspace_id.as_ref(), Some(&ws.id));
    assert_eq!(summary.workspace_label.as_deref(), Some("BurnOS-Alpha"));
    assert_eq!(summary.relative_cwd, PathBuf::from("crates").join("demo"));
    assert!(summary.spoken_status.contains("finished successfully"));

    let read = session.read_output(0);
    assert!(read.is_eof);
    assert!(
        read.chunks
            .iter()
            .any(|chunk| chunk.text.contains("workspace-stderr=ok"))
    );
    assert!(session.read_output(read.next_cursor).chunks.is_empty());

    assert_eq!(runner.reap_finished(), 1);
    assert_eq!(runner.reap_finished(), 0);
}

#[cfg(unix)]
#[test]
fn bare_installed_program_executes_in_resolved_workspace() {
    let tmp = TempDir::new("bare-program");
    let ws_root = tmp.path().join("VoiceProject");
    let sub = ws_root.join("pkg");
    fs::create_dir_all(&sub).unwrap();

    let mut registry = WorkspaceRegistry::default();
    registry
        .register(&ws_root, None, vec!["voice project".into()])
        .unwrap();

    let runner = test_manager(2);
    let req = WorkspaceCommandRequest::new("pwd")
        .with_relative_cwd("pkg")
        .with_timeout(BOUND);
    let session = spawn_in_spoken_workspace(
        &runner,
        &registry,
        "voice project",
        req,
        &EnvPolicy::default(),
    )
    .unwrap();

    let state = session.wait(Some(BOUND)).unwrap();
    assert_eq!(state.exit_code(), Some(0), "{state:?}");
    let reported = PathBuf::from(session.snapshot().stdout.text.trim());
    assert_eq!(reported.canonicalize().unwrap(), sub);
    assert_eq!(runner.reap_finished(), 1);
}

#[test]
fn bounded_output_sanitization_clipping_and_nonzero_exit() {
    let tmp = TempDir::new("bounded-output");
    let ws_root = tmp.path().join("ClipDemo");
    fs::create_dir(&ws_root).unwrap();

    let mut registry = WorkspaceRegistry::default();
    let ws = registry.register(&ws_root, None, vec![]).unwrap();
    let guard = registry.get(&ws.id).unwrap();

    let limits = OutputLimits {
        max_bytes_per_stream: 512,
        head_bytes_per_stream: 96,
        max_line_bytes: 128,
        max_chunk_history: 8,
        summary_tail_lines: 4,
        ..OutputLimits::default()
    };
    let req = fixture_request("bounded-and-nonzero").with_output_limits(limits.clone());

    let runner = test_manager(2);
    let session = spawn_in_workspace(&runner, &guard, req, &EnvPolicy::default()).unwrap();
    let state = session.wait(Some(BOUND)).unwrap();

    assert!(matches!(
        state,
        SessionState::Exited { outcome, .. } if outcome.code == Some(42) && !outcome.success
    ));

    let snap = session.snapshot();
    for stream in [&snap.stdout, &snap.stderr] {
        assert!(stream.clipped);
        assert!(stream.omitted_bytes > 0);
        assert!(stream.retained_bytes <= limits.max_bytes_per_stream);
        assert_eq!(stream.retained_bytes, stream.text.len());
    }
    assert!(snap.stdout.text.contains("TAIL-STDOUT-FINAL"));
    assert!(snap.stderr.text.contains("TAIL-STDERR-FINAL"));
    assert!(snap.stdout.redacted_lines >= 2);
    assert!(!snap.combined.contains("itest_synthetic_secret_999"));
    assert!(!snap.combined.contains("itest_synthetic_bearer_999"));
    assert!(!snap.combined.contains('\x1b'));
    assert!(!snap.combined.contains('\u{202e}'));

    let read = session.read_output(0);
    assert!(read.is_eof);
    assert_eq!(read.dropped_before_cursor, snap.dropped_chunks);
    assert!(read.chunks.len() <= limits.max_chunk_history);
    assert!(read.chunks.iter().all(|c| {
        !c.text.contains("itest_synthetic_secret_999")
            && !c.text.contains("itest_synthetic_bearer_999")
            && !c.text.contains('\x1b')
            && !c.text.contains('\u{202e}')
    }));

    let summary = session.summary();
    assert!(summary.truncated);
    assert!(summary.spoken_status.contains("42"));
    assert!(summary.last_lines.len() <= limits.summary_tail_lines);
}

#[test]
fn workspace_session_interactive_stdin_and_eof() {
    let tmp = TempDir::new("interactive-stdin");
    let ws_root = tmp.path().join("InputDemo");
    fs::create_dir(&ws_root).unwrap();

    let mut registry = WorkspaceRegistry::default();
    let ws = registry.register(&ws_root, None, vec![]).unwrap();
    let guard = registry.get(&ws.id).unwrap();
    let runner = test_manager(2);

    // Interactive stdin must be rejected unless explicitly enabled by command policy.
    let mut denied = fixture_request("echo-stdin");
    denied.interactive_stdin = true;
    assert!(matches!(
        spawn_in_workspace(&runner, &guard, denied, &EnvPolicy::default()),
        Err(TermWsError::Terminal(TerminalError::InvalidCommand { .. }))
    ));
    assert!(runner.list_summaries().is_empty());

    // With explicit approval in command_policy, writes flush in order before EOF.
    let mut allowed = fixture_request("echo-stdin");
    allowed.interactive_stdin = true;
    allowed.command_policy.allow_interactive_stdin = true;
    let session = spawn_in_workspace(&runner, &guard, allowed, &EnvPolicy::default()).unwrap();
    let first = wait_for_output(&session, "stdin-ready");

    session.write_stdin(b"hello ").unwrap();
    session.write_stdin(b"burnos").unwrap();
    session.close_stdin().unwrap();
    assert!(matches!(
        session.write_stdin(b"after-eof"),
        Err(TerminalError::InputUnavailable { .. })
    ));

    let state = session.wait(Some(BOUND)).unwrap();
    assert_eq!(state.exit_code(), Some(0), "{state:?}");
    let tail = session.read_output(first.next_cursor);
    assert!(tail.is_eof);
    assert_eq!(session.snapshot().stderr.text, "echoed=hello burnos\n");
}

#[test]
fn cancel_active_workspace_session_leaves_no_orphan_or_late_write() {
    let tmp = TempDir::new("cancel-tree");
    let ws_root = tmp.path().join("CancelDemo");
    fs::create_dir(&ws_root).unwrap();

    let mut registry = WorkspaceRegistry::default();
    registry
        .register(&ws_root, Some("Cancel Demo".into()), vec!["cancel".into()])
        .unwrap();

    for (label, mode) in [
        ("cooperative", CancellationMode::Cooperative),
        ("forced", CancellationMode::Forced),
    ] {
        let runner = test_manager(2);
        let sentinel = ws_root.join(format!("late-write-{label}.txt"));
        let mut req = fixture_request("spawn-descendant-and-wait");
        req.extra_env
            .insert(SENTINEL_ENV.into(), sentinel.to_string_lossy().into_owned());

        let session =
            spawn_in_spoken_workspace(&runner, &registry, "cancel", req, &EnvPolicy::default())
                .unwrap();

        wait_for_output(&session, "descendant-pid=");
        assert!(matches!(
            session.state(),
            SessionState::Running { pid, .. } if pid > 1
        ));

        runner.cancel_session(session.id(), mode).unwrap();
        let state = session.wait(Some(BOUND)).unwrap();
        assert!(
            matches!(
                state,
                SessionState::Cancelled {
                    reason: CancelReason::UserRequested,
                    ..
                }
            ),
            "expected UserRequested cancellation for {label}, got {state:?}"
        );
        assert!(session.read_output(0).is_eof);
        assert!(session.summary().spoken_status.contains("cancelled"));

        #[cfg(unix)]
        {
            let stderr = session.snapshot().stderr.text;
            let pid_line = stderr
                .lines()
                .find_map(|line| line.strip_prefix("descendant-pid="))
                .expect("descendant-pid reported on stderr");
            let descendant_pid: i32 = pid_line.trim().parse().unwrap();
            assert_pid_gone(descendant_pid, label);
        }

        // Wait past the descendant's 300ms write timer to verify no late write occurs.
        thread::sleep(Duration::from_millis(350));
        assert!(
            !sentinel.exists(),
            "orphaned process wrote sentinel after {label} cancel"
        );
        assert_eq!(runner.reap_finished(), 1);
    }

    // Timeout cancellation on an active workspace session also cleans up cleanly.
    let timeout_runner = LocalTerminalManager::new(
        CancellationPolicy {
            default_timeout: Duration::from_millis(120),
            grace_period: Duration::from_millis(40),
            ..CancellationPolicy::default()
        },
        2,
    );
    let sentinel = ws_root.join("late-write-timeout.txt");
    let mut req =
        fixture_request("spawn-descendant-and-wait").with_timeout(Duration::from_millis(120));
    req.extra_env
        .insert(SENTINEL_ENV.into(), sentinel.to_string_lossy().into_owned());
    let session = spawn_in_spoken_workspace(
        &timeout_runner,
        &registry,
        "cancel",
        req,
        &EnvPolicy::default(),
    )
    .unwrap();
    let state = session.wait(Some(BOUND)).unwrap();
    assert!(
        matches!(
            state,
            SessionState::Cancelled {
                reason: CancelReason::TimedOut { .. },
                ..
            }
        ),
        "expected TimedOut state, got {state:?}"
    );
    thread::sleep(Duration::from_millis(350));
    assert!(
        !sentinel.exists(),
        "descendant wrote sentinel after timeout cancellation"
    );
}

#[test]
fn rejects_workspace_escaping_paths_and_unsafe_launches_before_spawn() {
    let tmp = TempDir::new("escape-reject");
    let ws_root = tmp.path().join("SafeProject");
    let sub = ws_root.join("sub");
    let outside = tmp.path().join("OutsideSecret");
    let hidden = ws_root.join(".hidden");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(&hidden).unwrap();
    fs::write(ws_root.join("Cargo.toml"), "").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(&outside, ws_root.join("escape_link")).unwrap();
        symlink(&sub, ws_root.join("internal_link")).unwrap();
    }

    let sentinel = tmp.path().join("must-never-exist.txt");
    let make_req = || {
        let mut req = fixture_request("sentinel-if-spawned");
        req.extra_env
            .insert(SENTINEL_ENV.into(), sentinel.to_string_lossy().into_owned());
        req
    };

    let mut registry = WorkspaceRegistry::default();
    let ws = registry
        .register(&ws_root, Some("Safe Project".into()), vec!["safe".into()])
        .unwrap();
    let guard = registry.get(&ws.id).unwrap();
    let runner = test_manager(4);

    // 1. Escaping relative_cwd variants must fail before spawn.
    let escape_paths: Vec<PathBuf> = vec![
        PathBuf::from(".."),
        PathBuf::from("sub/../../OutsideSecret"),
        PathBuf::from("missing/../../OutsideSecret"),
        outside.clone(),
        #[cfg(unix)]
        PathBuf::from("escape_link"),
        #[cfg(unix)]
        PathBuf::from("internal_link"),
    ];
    for bad_cwd in escape_paths {
        let req = make_req().with_relative_cwd(&bad_cwd);
        let err = spawn_in_workspace(&runner, &guard, req, &EnvPolicy::default()).unwrap_err();
        assert!(
            matches!(
                err,
                TermWsError::Workspace(WorkspaceError::PathEscape { .. })
            ),
            "expected PathEscape for {:?}, got {err:?}",
            bad_cwd
        );
    }

    // 2. Hidden directory and non-directory targets must fail before spawn.
    assert!(matches!(
        spawn_in_workspace(
            &runner,
            &guard,
            make_req().with_relative_cwd(".hidden"),
            &EnvPolicy::default()
        ),
        Err(TermWsError::Workspace(
            WorkspaceError::DisallowedComponent { .. }
        ))
    ));
    assert!(matches!(
        spawn_in_workspace(
            &runner,
            &guard,
            make_req().with_relative_cwd("Cargo.toml"),
            &EnvPolicy::default()
        ),
        Err(TermWsError::Workspace(WorkspaceError::NotADirectory { .. }))
    ));

    // 3. Direct CommandSpec bypassing WorkspaceGuard is still rejected by terminal layer.
    let mut direct_escape = CommandSpec::new(current_exe_str(), outside.clone()).with_args([
        "--exact",
        HELPER_TEST,
        "--nocapture",
    ]);
    direct_escape.workspace_root = Some(ws_root.clone());
    direct_escape
        .env
        .insert(ROLE_ENV.into(), "sentinel-if-spawned".into());
    direct_escape
        .env
        .insert(SENTINEL_ENV.into(), sentinel.to_string_lossy().into_owned());
    assert!(matches!(
        runner.spawn(direct_escape),
        Err(TerminalError::InvalidWorkingDirectory { .. })
    ));

    #[cfg(unix)]
    {
        let mut symlink_escape = CommandSpec::new(current_exe_str(), ws_root.join("escape_link"))
            .with_args(["--exact", HELPER_TEST, "--nocapture"]);
        symlink_escape.workspace_root = Some(ws_root.clone());
        symlink_escape
            .env
            .insert(ROLE_ENV.into(), "sentinel-if-spawned".into());
        symlink_escape
            .env
            .insert(SENTINEL_ENV.into(), sentinel.to_string_lossy().into_owned());
        assert!(matches!(
            runner.spawn(symlink_escape),
            Err(TerminalError::InvalidWorkingDirectory { .. })
        ));
    }

    // 4. Shell wrappers, unsafe argv tokens, and sensitive env overrides fail before spawn.
    for shell in ["sh", "/bin/sh", "bash", "cmd.exe", "powershell"] {
        let req = WorkspaceCommandRequest::new(shell).with_args(["-c", "echo nope"]);
        assert!(
            matches!(
                spawn_in_workspace(&runner, &guard, req, &EnvPolicy::default()),
                Err(TermWsError::Terminal(TerminalError::InvalidCommand { .. }))
            ),
            "expected InvalidCommand for shell {shell:?}"
        );
    }
    let bad_arg_req = make_req().with_args(["--exact", "bad;arg"]);
    assert!(matches!(
        spawn_in_workspace(&runner, &guard, bad_arg_req, &EnvPolicy::default()),
        Err(TermWsError::Terminal(TerminalError::InvalidCommand { .. }))
    ));
    for bad_env in ["MY_API_TOKEN", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES"] {
        let mut req = make_req();
        req.extra_env.insert(bad_env.into(), "blocked".into());
        assert!(
            matches!(
                spawn_in_workspace(&runner, &guard, req, &EnvPolicy::default()),
                Err(TermWsError::Workspace(WorkspaceError::InvalidEnv { .. }))
            ),
            "expected InvalidEnv for {bad_env}"
        );
    }

    // 5. Project-local executable placed inside workspace is rejected before spawn.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let local_bin = ws_root.join("local-tool");
        fs::write(&local_bin, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&local_bin).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&local_bin, perms).unwrap();

        let local_req = WorkspaceCommandRequest::new(local_bin.to_string_lossy().into_owned());
        assert!(matches!(
            spawn_in_workspace(&runner, &guard, local_req, &EnvPolicy::default()),
            Err(TermWsError::Terminal(TerminalError::InvalidCommand { .. }))
        ));
    }

    // None of the rejected attempts should have created a session.
    assert!(runner.list_summaries().is_empty());

    // 6. TOCTOU directory replacement: prepare a pending session, swap workspace on disk,
    //    and confirm both `start_session` and fresh `spawn_in_workspace` reject before spawn.
    let pending_spec = guard
        .prepare_command(make_req(), &EnvPolicy::default())
        .unwrap();
    let pending_id = runner.create_session(pending_spec).unwrap();

    let parked = tmp.path().join("SafeProject-Parked");
    fs::rename(&ws_root, &parked).unwrap();
    fs::create_dir(&ws_root).unwrap();

    assert!(matches!(
        runner.start_session(pending_id),
        Err(TerminalError::InvalidWorkingDirectory { .. })
    ));
    assert!(matches!(
        spawn_in_workspace(&runner, &guard, make_req(), &EnvPolicy::default()),
        Err(TermWsError::Workspace(
            WorkspaceError::DirectoryIdentityChanged { .. }
        ))
    ));
    assert!(matches!(
        spawn_in_spoken_workspace(
            &runner,
            &registry,
            "safe",
            make_req(),
            &EnvPolicy::default()
        ),
        Err(TermWsError::Workspace(
            WorkspaceError::DirectoryIdentityChanged { .. }
        ))
    ));

    // Confirm zero processes ever ran and the failed pending session is reapable.
    assert!(!sentinel.exists(), "a rejected launch executed the child");
    assert_eq!(runner.reap_finished(), 1);
    assert!(runner.list_summaries().is_empty());
}
