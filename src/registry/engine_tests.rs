use super::*;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

fn read_file_descriptor() -> Descriptor {
    let input = Schema::object()
        .required_property(
            "path",
            Schema::string()
                .with_spoken_prompt("Which file should I read?")
                .with_length_bounds(Some(1), Some(240)),
        )
        .property(
            "max_lines",
            Schema::integer().with_numeric_bounds(Some(1.0), Some(1000.0)),
        );
    let output = Schema::object()
        .required_property("content", Schema::string())
        .required_property("truncated", Schema::boolean());
    Descriptor::tool(
        EntryId::new("read_file").unwrap(),
        Version::new(1, 0, 0),
        "Read a text file in the active workspace.",
        ScopeRequirement::workspace_read(),
    )
    .with_toolset("file")
    .with_alias("cat_file")
    .with_input_schema(input)
    .with_output_schema(output)
    .with_execution_hints(ExecutionHints {
        idempotent: true,
        supports_progress: true,
        supports_cancellation: true,
        default_timeout_ms: Some(5_000),
        max_output_bytes: Some(4_096),
        max_steps: Some(8),
    })
}

fn write_file_descriptor() -> Descriptor {
    let input = Schema::object()
        .required_property(
            "path",
            Schema::string()
                .with_spoken_prompt("Which file should I write?")
                .with_length_bounds(Some(1), Some(240)),
        )
        .required_property("content", Schema::string());
    let output = Schema::object().required_property("bytes_written", Schema::integer());
    Descriptor::tool(
        EntryId::new("write_file").unwrap(),
        Version::new(1, 2, 0),
        "Write UTF-8 text into a workspace file.",
        ScopeRequirement::workspace_write(),
    )
    .with_toolset("file")
    .with_input_schema(input)
    .with_output_schema(output)
    .with_execution_hints(ExecutionHints {
        idempotent: false,
        supports_progress: true,
        supports_cancellation: true,
        default_timeout_ms: Some(5_000),
        max_output_bytes: Some(4_096),
        max_steps: Some(8),
    })
}

fn sample_skill_descriptor() -> Descriptor {
    let md = "---\n\
name: diff-review\n\
description: Summarize and verify local Rust diffs.\n\
version: 2.0.0\n\
aliases: [review-diff]\n\
tags:\n  - rust\n  - review\n\
---\n\
# Steps\n1. Inspect diff.\n";
    let files = [
        ("SKILL.md", md.as_bytes()),
        ("references/rules.md", b"- Check safety\n".as_slice()),
    ];
    Descriptor::from_skill_markdown(
        md,
        Some(&files),
        OriginSource::LocalWorkspace {
            relative_path: "skills/diff-review".into(),
        },
        ScopeRequirement::read_only(ScopeLevel::Workspace).with_capability(Capability::SkillRead),
    )
    .unwrap()
    .with_toolset("review")
    .with_input_schema(Schema::object().required_property("target", Schema::string()))
    .with_output_schema(Schema::object().required_property("summary", Schema::string()))
}

fn workspace_write_scope(grant: Option<ConsentGrant>) -> ScopeContext {
    let mut scope = ScopeContext::read_only_workspace("user-1", "ws-1")
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::LocalMutation);
    if let Some(g) = grant {
        scope = scope.with_consent(g);
    }
    scope
}

#[test]
fn happy_path_tool_and_skill_routing_with_alias_progress_and_verification() {
    let clock = Arc::new(ManualRouterClock::new(10_000));
    let clock_for_handler = Arc::clone(&clock);

    let mut router = BoundedRouter::new(Registry::new()).with_clock(Arc::clone(&clock) as Arc<dyn RouterClock>);
    router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(move |input, ctx| {
                let path = input["path"].as_str().unwrap_or("");
                clock_for_handler.advance_ms(25);
                ctx.emit_progress(
                    ProgressPhase::Running,
                    Some(1),
                    Some(2),
                    format!("Opening {path}"),
                    0,
                );
                clock_for_handler.advance_ms(35);
                ctx.emit_progress(
                    ProgressPhase::Running,
                    Some(2),
                    Some(2),
                    format!("Read {path}"),
                    0,
                );
                HandlerOutcome::Success {
                    output: json!({ "content": "fn main() {}", "truncated": false }),
                    verification: VerificationStatus::Verified {
                        evidence: vec![format!("read 12 bytes from {path}")],
                    },
                    summary: format!("Read {path} successfully."),
                }
            }),
        )
        .unwrap();

    let skill = sample_skill_descriptor();
    let expected_hash = skill.skill.as_ref().unwrap().content_hash.clone().unwrap();
    router
        .register_with_handler(
            skill,
            FnToolHandler::arc(|input, _ctx| HandlerOutcome::Success {
                output: json!({ "summary": format!("Reviewed {}", input["target"].as_str().unwrap()) }),
                verification: VerificationStatus::Verified {
                    evidence: vec!["diff checked".into()],
                },
                summary: "Review completed.".into(),
            }),
        )
        .unwrap();

    let dyn_router: &dyn ToolSkillRouter = &router;
    let scope = ScopeContext::read_only_workspace("user-1", "ws-1");

    // 1. Alias resolution & preflight.
    assert!(matches!(
        dyn_router.resolve("CAT_FILE", &scope),
        ResolveOutcome::Resolved { ref descriptor, approval_required: false }
            if descriptor.id.as_str() == "read_file"
    ));

    let req = InvocationRequest::new(
        "inv-read-1",
        "cat_file",
        json!({ "path": "src/main.rs" }),
        scope.clone(),
    )
    .with_expected_version(Version::new(1, 0, 0));
    assert!(matches!(
        dyn_router.preflight(&req),
        PreflightOutcome::Ready { .. }
    ));

    // 2. Execute with structured progress collection.
    let sink = BoundedProgressBuffer::new(32);
    let result = dyn_router.invoke(req, CancellationToken::new(), &sink);
    assert!(result.is_success());
    assert!(result.is_verified());
    assert_eq!(result.status_label(), "verified");
    assert_eq!(result.entry_id.as_ref().map(EntryId::as_str), Some("read_file"));
    assert_eq!(result.requested_target, "cat_file");
    assert_eq!(result.entry_kind, Some(EntryKind::Tool));
    assert_eq!(result.elapsed_ms, 60);
    assert!(!result.output_truncated);

    let events = sink.snapshot();
    assert_eq!(result.progress_emitted as usize, events.len());
    let phases: Vec<ProgressPhase> = events.iter().map(|e| e.phase).collect();
    assert_eq!(
        phases,
        vec![
            ProgressPhase::Authorizing,
            ProgressPhase::Validating,
            ProgressPhase::Starting,
            ProgressPhase::Running,
            ProgressPhase::Running,
            ProgressPhase::Verifying,
            ProgressPhase::Finalizing,
        ]
    );
    // Monotonic sequences 1..=7.
    let seqs: Vec<u64> = events.iter().map(|e| e.sequence).collect();
    assert_eq!(seqs, vec![1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(events[3].percent, Some(50));
    assert_eq!(events[4].percent, Some(100));

    // 3. Skill invocation with version + content-hash pinning, plus drift rejection.
    let skill_req = InvocationRequest::new(
        "inv-skill-ok",
        "review-diff",
        json!({ "target": "src/registry/engine.rs" }),
        scope.clone(),
    )
    .with_expected_version(Version::new(2, 0, 0))
    .with_expected_content_hash(&expected_hash);
    assert!(matches!(
        dyn_router.preflight(&skill_req),
        PreflightOutcome::Ready { .. }
    ));
    let skill_res = dyn_router.invoke_quiet(skill_req, CancellationToken::new());
    assert!(skill_res.is_verified());
    assert_eq!(skill_res.entry_kind, Some(EntryKind::Skill));

    let drifted_req = InvocationRequest::new(
        "inv-skill-drift",
        "review-diff",
        json!({ "target": "src/registry/engine.rs" }),
        scope.clone(),
    )
    .with_expected_content_hash("0".repeat(64));
    assert!(matches!(
        dyn_router.preflight(&drifted_req),
        PreflightOutcome::ContentDrift { .. }
    ));
    let drift_res = dyn_router.invoke_quiet(drifted_req, CancellationToken::new());
    assert!(matches!(
        drift_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::ContentDrift,
            retryable: false,
            ..
        }
    ));

    let wrong_ver_req = InvocationRequest::new(
        "inv-skill-ver",
        "review-diff",
        json!({ "target": "src/registry/engine.rs" }),
        scope,
    )
    .with_expected_version(Version::new(9, 9, 9));
    assert!(matches!(
        dyn_router.preflight(&wrong_ver_req),
        PreflightOutcome::VersionMismatch { .. }
    ));
    let ver_res = dyn_router.invoke_quiet(wrong_ver_req, CancellationToken::new());
    assert!(matches!(
        ver_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::VersionMismatch,
            retryable: false,
            ..
        }
    ));

    // 4. Unknown target resolves cleanly to NotFound.
    let missing_res = dyn_router.invoke_quiet(
        InvocationRequest::new(
            "inv-missing",
            "does_not_exist",
            json!({}),
            ScopeContext::read_only_workspace("user-1", "ws-1"),
        ),
        CancellationToken::new(),
    );
    assert!(missing_res.is_not_found());
    assert_eq!(missing_res.status_label(), "not_found");
}

#[test]
fn input_schema_validation_blocks_dispatch_and_preserves_single_use_consent() {
    let clock = Arc::new(ManualRouterClock::new(2_000));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let mut router = BoundedRouter::new(Registry::new()).with_clock(clock);
    router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |input, _ctx| {
                calls_ref.fetch_add(1, Ordering::AcqRel);
                let len = input["content"].as_str().map(str::len).unwrap_or(0) as u64;
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": len }),
                    verification: VerificationStatus::Verified {
                        evidence: vec![format!("wrote {len} bytes")],
                    },
                    summary: "File written.".into(),
                }
            }),
        )
        .unwrap();

    let grant = ConsentGrant::new("grant-once-1", "write_file", 1_000, 5_000)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let scope = workspace_write_scope(Some(grant));

    // 1. Missing required field and unknown property fail BEFORE handler dispatch.
    let bad_req = InvocationRequest::new(
        "inv-bad-input",
        "write_file",
        json!({ "content": "hi", "extra": 123 }),
        scope.clone(),
    );
    assert!(matches!(
        router.preflight(&bad_req),
        PreflightOutcome::NeedsInput { ref missing_required, .. }
            if missing_required.len() == 1 && missing_required[0].name == "path"
    ));
    let bad_res = router.invoke_quiet(bad_req, CancellationToken::new());
    assert!(bad_res.is_invalid_input());
    assert_eq!(bad_res.status_label(), "invalid_input");
    assert_eq!(calls.load(Ordering::Acquire), 0);

    // 2. Because bad input never dispatched, the single-use grant was NOT consumed!
    let good_req = InvocationRequest::new(
        "inv-good-input",
        "write_file",
        json!({ "path": "notes.txt", "content": "hello" }),
        scope.clone(),
    );
    let good_res = router.invoke_quiet(good_req, CancellationToken::new());
    assert!(good_res.is_verified());
    assert_eq!(calls.load(Ordering::Acquire), 1);

    // 3. Replaying the same single-use consent grant MUST be denied!
    let replay_req = InvocationRequest::new(
        "inv-replay",
        "write_file",
        json!({ "path": "notes.txt", "content": "again" }),
        scope,
    );
    assert!(matches!(
        router.preflight(&replay_req),
        PreflightOutcome::ScopeDenied {
            denial: ScopeDenial {
                reason: ScopeDenialReason::ConsentExpired { ref grant_id },
                ..
            },
            ..
        } if grant_id == "grant-once-1"
    ));
    let replay_res = router.invoke_quiet(replay_req, CancellationToken::new());
    assert!(replay_res.is_scope_denied());
    assert_eq!(calls.load(Ordering::Acquire), 1);
}

#[test]
fn pre_execution_scope_denial_and_approval_gates_block_dispatch() {
    let clock = Arc::new(ManualRouterClock::new(2_000));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);

    let mut router = BoundedRouter::new(Registry::new()).with_clock(clock);
    router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |_input, _ctx| {
                calls_ref.fetch_add(1, Ordering::AcqRel);
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": 1 }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "done".into(),
                }
            }),
        )
        .unwrap();

    // 1. Read-only scope fails risk/capability gates before schema check even with empty input.
    let ro_scope = ScopeContext::read_only_workspace("user-1", "ws-1");
    let denied_req = InvocationRequest::new("inv-ro", "write_file", json!({}), ro_scope);
    assert!(matches!(
        router.preflight(&denied_req),
        PreflightOutcome::ScopeDenied { .. }
    ));
    let denied_res = router.invoke_quiet(denied_req, CancellationToken::new());
    assert!(denied_res.is_scope_denied());
    assert_eq!(calls.load(Ordering::Acquire), 0);

    // 2. Write scope without consent grant -> NeedsApproval in preflight, ScopeDenied on invoke.
    let no_grant_scope = workspace_write_scope(None);
    let unapproved_req = InvocationRequest::new(
        "inv-no-grant",
        "write_file",
        json!({ "path": "a.txt", "content": "hi" }),
        no_grant_scope,
    );
    assert!(matches!(
        router.preflight(&unapproved_req),
        PreflightOutcome::NeedsApproval { .. }
    ));
    let unapproved_res = router.invoke_quiet(unapproved_req, CancellationToken::new());
    assert!(unapproved_res.is_scope_denied());
    assert_eq!(calls.load(Ordering::Acquire), 0);

    // 3. Reusable (single_use: false) grant works multiple times until revoked.
    let mut reusable = ConsentGrant::new("grant-multi", "write_file", 1_000, 5_000)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    reusable.single_use = false;
    let multi_scope = workspace_write_scope(Some(reusable));

    for i in 0..2 {
        let res = router.invoke_quiet(
            InvocationRequest::new(
                format!("inv-multi-{i}"),
                "write_file",
                json!({ "path": "a.txt", "content": "hi" }),
                multi_scope.clone(),
            ),
            CancellationToken::new(),
        );
        assert!(res.is_success());
    }
    assert_eq!(calls.load(Ordering::Acquire), 2);

    // Revoking the grant blocks subsequent calls immediately.
    router.revoke_grant("grant-multi").unwrap();
    let after_revoke = router.invoke_quiet(
        InvocationRequest::new(
            "inv-multi-revoked",
            "write_file",
            json!({ "path": "a.txt", "content": "hi" }),
            multi_scope,
        ),
        CancellationToken::new(),
    );
    assert!(after_revoke.is_scope_denied());
    assert_eq!(calls.load(Ordering::Acquire), 2);
}

#[test]
fn mid_execution_scope_revocation_and_consent_expiry_return_scope_denied() {
    // Part A: Live grant revocation from another thread interrupts running handler and returns ScopeDenied.
    let clock = Arc::new(ManualRouterClock::new(1_000));
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let saw_cancel = Arc::new(AtomicBool::new(false));

    let started_h = Arc::clone(&started);
    let release_h = Arc::clone(&release);
    let saw_cancel_h = Arc::clone(&saw_cancel);

    let mut router = BoundedRouter::new(Registry::new()).with_clock(Arc::clone(&clock) as Arc<dyn RouterClock>);
    router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |_input, ctx| {
                ctx.emit_progress(ProgressPhase::Running, Some(1), Some(3), "Step 1", 0);
                started_h.wait();
                release_h.wait();
                if ctx.is_cancelled() {
                    saw_cancel_h.store(true, Ordering::Release);
                    return HandlerOutcome::Cancelled {
                        reason: ctx
                            .cancel
                            .reason()
                            .unwrap_or(CancellationReason::ScopeRevoked),
                        partial_output: None,
                        side_effect_state: SideEffectState::ConfirmedReverted,
                    };
                }
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": 10 }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "should never commit".into(),
                }
            }),
        )
        .unwrap();
    let router = Arc::new(router);

    let grant = ConsentGrant::new("grant-live-revoke", "write_file", 500, 10_000)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let scope = workspace_write_scope(Some(grant));

    let router_t = Arc::clone(&router);
    let handle = thread::spawn(move || {
        router_t.invoke_quiet(
            InvocationRequest::new(
                "inv-live-revoke",
                "write_file",
                json!({ "path": "a.txt", "content": "data" }),
                scope,
            ),
            CancellationToken::new(),
        )
    });

    started.wait();
    assert_eq!(router.active_invocation_ids(), vec!["inv-live-revoke"]);
    let interrupted = router.revoke_grant("grant-live-revoke").unwrap();
    assert_eq!(interrupted, 1);
    release.wait();

    let res = handle.join().unwrap();
    assert!(saw_cancel.load(Ordering::Acquire));
    assert!(res.is_scope_denied());
    assert_eq!(router.active_invocation_count(), 0);

    // Part B: Mid-execution consent expiry detected during progress emission AND prevents Success commit.
    let exp_clock = Arc::new(ManualRouterClock::new(1_000));
    let exp_clock_h = Arc::clone(&exp_clock);
    let work_after_expiry = Arc::new(AtomicBool::new(false));
    let work_after_expiry_h = Arc::clone(&work_after_expiry);

    let mut exp_router =
        BoundedRouter::new(Registry::new()).with_clock(Arc::clone(&exp_clock) as Arc<dyn RouterClock>);
    exp_router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |_input, ctx| {
                ctx.emit_progress(ProgressPhase::Running, Some(1), Some(2), "Before expiry", 0);
                // Advance clock past grant expiry (1_500ms).
                exp_clock_h.advance_ms(600);
                ctx.emit_progress(ProgressPhase::Running, Some(2), Some(2), "After expiry", 0);
                if ctx.is_cancelled() {
                    return HandlerOutcome::Cancelled {
                        reason: CancellationReason::ScopeRevoked,
                        partial_output: None,
                        side_effect_state: SideEffectState::None,
                    };
                }
                work_after_expiry_h.store(true, Ordering::Release);
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": 5 }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "done".into(),
                }
            }),
        )
        .unwrap();

    let short_grant = ConsentGrant::new("grant-short", "write_file", 900, 1_500)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let exp_scope = workspace_write_scope(Some(short_grant));
    let exp_res = exp_router.invoke_quiet(
        InvocationRequest::new(
            "inv-expiring",
            "write_file",
            json!({ "path": "b.txt", "content": "hello" }),
            exp_scope,
        ),
        CancellationToken::new(),
    );
    assert!(!work_after_expiry.load(Ordering::Acquire));
    assert!(matches!(
        exp_res.outcome,
        TerminalOutcome::ScopeDenied {
            denial: ScopeDenial {
                reason: ScopeDenialReason::ConsentExpired { ref grant_id },
                ..
            }
        } if grant_id == "grant-short"
    ));

    // Part C: Live toolset and actor revocation also reflect in discover() and resolve().
    let mut ts_router = BoundedRouter::new(Registry::new());
    ts_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(|_, _| HandlerOutcome::Success {
                output: json!({ "content": "ok", "truncated": false }),
                verification: VerificationStatus::NotApplicable,
                summary: "ok".into(),
            }),
        )
        .unwrap();
    let ro = ScopeContext::read_only_workspace("actor-a", "ws-1");
    assert_eq!(ts_router.discover(&ro, &ListQuery::all()).entries.len(), 1);
    ts_router.revoke_toolset("file").unwrap();
    assert_eq!(ts_router.discover(&ro, &ListQuery::all()).entries.len(), 0);
    assert!(matches!(
        ts_router.resolve("read_file", &ro),
        ResolveOutcome::ScopeDenied {
            denial: ScopeDenial {
                reason: ScopeDenialReason::ToolsetDisabled { ref toolset },
                ..
            },
            ..
        } if toolset == "file"
    ));
    ts_router.clear_revocations();
    ts_router.revoke_actor("actor-a").unwrap();
    assert_eq!(ts_router.discover(&ro, &ListQuery::all()).entries.len(), 0);
    assert!(ts_router
        .invoke_quiet(
            InvocationRequest::new("inv-actor-rev", "read_file", json!({ "path": "x" }), ro),
            CancellationToken::new(),
        )
        .is_scope_denied());
}

#[test]
fn cooperative_cancellation_pre_dispatch_mid_flight_targeted_and_late_handler() {
    // 1. Pre-dispatch cancellation stops immediately without invoking handler or consuming consent.
    let clock = Arc::new(ManualRouterClock::new(1_000));
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_h = Arc::clone(&calls);
    let mut router = BoundedRouter::new(Registry::new()).with_clock(clock);
    router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |_, _| {
                calls_h.fetch_add(1, Ordering::AcqRel);
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": 3 }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "ok".into(),
                }
            }),
        )
        .unwrap();

    let grant = ConsentGrant::new("grant-pre-cancel", "write_file", 500, 5_000)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let scope = workspace_write_scope(Some(grant));
    let pre_token = CancellationToken::new();
    pre_token.cancel(CancellationReason::VoiceStopInterrupt);
    let pre_res = router.invoke_quiet(
        InvocationRequest::new(
            "inv-pre-cancel",
            "write_file",
            json!({ "path": "a.txt", "content": "abc" }),
            scope.clone(),
        ),
        pre_token,
    );
    assert!(matches!(
        pre_res.outcome,
        TerminalOutcome::Cancelled {
            reason: CancellationReason::VoiceStopInterrupt,
            partial_output: None,
            side_effect_state: SideEffectState::None,
        }
    ));
    assert_eq!(calls.load(Ordering::Acquire), 0);

    // Grant is still unconsumed and works on a fresh token!
    let fresh_res = router.invoke_quiet(
        InvocationRequest::new(
            "inv-after-pre-cancel",
            "write_file",
            json!({ "path": "a.txt", "content": "abc" }),
            scope,
        ),
        CancellationToken::new(),
    );
    assert!(fresh_res.is_success());
    assert_eq!(calls.load(Ordering::Acquire), 1);

    // 2. Mid-flight VoiceStopInterrupt preserves exact reason and stops further work.
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let steps_done = Arc::new(AtomicUsize::new(0));
    let started_h = Arc::clone(&started);
    let release_h = Arc::clone(&release);
    let steps_done_h = Arc::clone(&steps_done);

    let mut mid_router = BoundedRouter::new(Registry::new());
    mid_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(move |_input, ctx| {
                steps_done_h.fetch_add(1, Ordering::AcqRel);
                ctx.emit_progress(ProgressPhase::Running, Some(1), Some(3), "Step 1", 10);
                started_h.wait();
                release_h.wait();
                if let Err(reason) = ctx.check_cancelled() {
                    return HandlerOutcome::Cancelled {
                        reason,
                        partial_output: Some(json!({ "partial_lines": 10 })),
                        side_effect_state: SideEffectState::None,
                    };
                }
                steps_done_h.fetch_add(1, Ordering::AcqRel);
                HandlerOutcome::Success {
                    output: json!({ "content": "full", "truncated": false }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "done".into(),
                }
            }),
        )
        .unwrap();
    let mid_router = Arc::new(mid_router);

    let token = CancellationToken::new();
    let token_t = token.clone();
    let mid_router_t = Arc::clone(&mid_router);
    let sink = Arc::new(BoundedProgressBuffer::new(32));
    let sink_t = Arc::clone(&sink);
    let t = thread::spawn(move || {
        mid_router_t.invoke(
            InvocationRequest::new(
                "inv-voice-stop",
                "read_file",
                json!({ "path": "big.log" }),
                ScopeContext::read_only_workspace("user-1", "ws-1"),
            ),
            token_t,
            sink_t.as_ref(),
        )
    });

    started.wait();
    token.cancel(CancellationReason::VoiceStopInterrupt);
    release.wait();

    let mid_res = t.join().unwrap();
    assert_eq!(steps_done.load(Ordering::Acquire), 1);
    assert!(matches!(
        mid_res.outcome,
        TerminalOutcome::Cancelled {
            reason: CancellationReason::VoiceStopInterrupt,
            partial_output: Some(ref val),
            side_effect_state: SideEffectState::None,
        } if val["partial_lines"] == 10
    ));
    assert!(
        sink.snapshot()
            .iter()
            .any(|e| e.phase == ProgressPhase::Cancelling)
    );

    // 3. Targeted cancellation ("stop just the reviewer") leaves sibling invocation succeeding.
    let both_started = Arc::new(Barrier::new(3));
    let both_release = Arc::new(Barrier::new(3));
    let bs = Arc::clone(&both_started);
    let br = Arc::clone(&both_release);

    let mut targeted_router = BoundedRouter::new(Registry::new());
    targeted_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(move |input, ctx| {
                bs.wait();
                br.wait();
                if let Err(reason) = ctx.check_cancelled() {
                    return HandlerOutcome::Cancelled {
                        reason,
                        partial_output: None,
                        side_effect_state: SideEffectState::None,
                    };
                }
                HandlerOutcome::Success {
                    output: json!({ "content": input["path"], "truncated": false }),
                    verification: VerificationStatus::Verified {
                        evidence: vec!["completed".into()],
                    },
                    summary: "done".into(),
                }
            }),
        )
        .unwrap();
    let targeted_router = Arc::new(targeted_router);

    let r1 = Arc::clone(&targeted_router);
    let reviewer = thread::spawn(move || {
        r1.invoke_quiet(
            InvocationRequest::new(
                "inv-reviewer",
                "read_file",
                json!({ "path": "review.rs" }),
                ScopeContext::read_only_workspace("reviewer", "ws-1"),
            ),
            CancellationToken::new(),
        )
    });
    let r2 = Arc::clone(&targeted_router);
    let builder = thread::spawn(move || {
        r2.invoke_quiet(
            InvocationRequest::new(
                "inv-builder",
                "read_file",
                json!({ "path": "build.rs" }),
                ScopeContext::read_only_workspace("builder", "ws-1"),
            ),
            CancellationToken::new(),
        )
    });

    both_started.wait();
    assert_eq!(
        targeted_router.active_invocation_ids(),
        vec!["inv-builder", "inv-reviewer"]
    );
    assert!(targeted_router.cancel_invocation("inv-reviewer", CancellationReason::UserRequested));
    both_release.wait();

    let reviewer_res = reviewer.join().unwrap();
    let builder_res = builder.join().unwrap();
    assert!(matches!(
        reviewer_res.outcome,
        TerminalOutcome::Cancelled {
            reason: CancellationReason::UserRequested,
            ..
        }
    ));
    assert!(builder_res.is_verified());

    // 4. Handler that ignores cancellation and returns Success still normalizes to Cancelled with honest SideEffectState.
    let mut ignore_router = BoundedRouter::new(Registry::new()).with_clock(Arc::new(ManualRouterClock::new(2_000)));
    let cancel_trigger = CancellationToken::new();
    let cancel_in_handler = cancel_trigger.clone();
    ignore_router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |_, _| {
                cancel_in_handler.cancel(CancellationReason::UserRequested);
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": 42 }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "ignored cancel".into(),
                }
            }),
        )
        .unwrap();
    let g = ConsentGrant::new("grant-late", "write_file", 1_000, 5_000)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let late_res = ignore_router.invoke_quiet(
        InvocationRequest::new(
            "inv-late",
            "write_file",
            json!({ "path": "late.txt", "content": "hi" }),
            workspace_write_scope(Some(g)),
        ),
        cancel_trigger,
    );
    assert!(matches!(
        late_res.outcome,
        TerminalOutcome::Cancelled {
            reason: CancellationReason::UserRequested,
            partial_output: Some(_),
            side_effect_state: SideEffectState::Applied,
        }
    ));
}

#[test]
fn bounded_limits_concurrency_steps_timeout_progress_and_utf8_output_truncation() {
    // 1. Hard clamping prevents unbounded or zero router limits.
    let clamped_hi = clamp_router_limits(RouterLimits {
        max_concurrent_invocations: usize::MAX,
        default_timeout_ms: u64::MAX,
        default_max_output_bytes: usize::MAX,
        default_max_steps: u32::MAX,
        max_progress_events: usize::MAX,
    });
    assert_eq!(clamped_hi.max_concurrent_invocations, HARD_MAX_CONCURRENT_INVOCATIONS);
    assert_eq!(clamped_hi.default_timeout_ms, HARD_MAX_TIMEOUT_MS);
    assert_eq!(clamped_hi.default_max_output_bytes, HARD_MAX_OUTPUT_BYTES);
    assert_eq!(clamped_hi.default_max_steps, HARD_MAX_STEPS);
    assert_eq!(clamped_hi.max_progress_events, HARD_MAX_PROGRESS_EVENTS);

    let clamped_lo = clamp_router_limits(RouterLimits {
        max_concurrent_invocations: 0,
        default_timeout_ms: 0,
        default_max_output_bytes: 0,
        default_max_steps: 0,
        max_progress_events: 0,
    });
    assert_eq!(clamped_lo.max_concurrent_invocations, 1);
    assert_eq!(clamped_lo.default_timeout_ms, 1);
    assert_eq!(clamped_lo.default_max_output_bytes, MIN_OUTPUT_BYTES);
    assert_eq!(clamped_lo.default_max_steps, 1);
    assert_eq!(clamped_lo.max_progress_events, 1);

    // 2. Concurrency limit enforcement + RAII slot release.
    let started = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let s_h = Arc::clone(&started);
    let r_h = Arc::clone(&release);
    let mut conc_router = BoundedRouter::with_limits(
        Registry::new(),
        RouterLimits {
            max_concurrent_invocations: 1,
            ..RouterLimits::default()
        },
    );
    conc_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(move |_, _| {
                s_h.wait();
                r_h.wait();
                HandlerOutcome::Success {
                    output: json!({ "content": "ok", "truncated": false }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "ok".into(),
                }
            }),
        )
        .unwrap();
    let conc_router = Arc::new(conc_router);
    let conc_t = Arc::clone(&conc_router);
    let holder = thread::spawn(move || {
        conc_t.invoke_quiet(
            InvocationRequest::new(
                "inv-slot-1",
                "read_file",
                json!({ "path": "a.rs" }),
                ScopeContext::read_only_workspace("u1", "w1"),
            ),
            CancellationToken::new(),
        )
    });

    started.wait();
    // Duplicate active invocation ID rejected.
    let dup = conc_router.invoke_quiet(
        InvocationRequest::new(
            "inv-slot-1",
            "read_file",
            json!({ "path": "a.rs" }),
            ScopeContext::read_only_workspace("u1", "w1"),
        ),
        CancellationToken::new(),
    );
    assert!(matches!(
        dup.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::LimitExceeded,
            retryable: false,
            ..
        }
    ));

    // Second distinct invocation exceeds max_concurrent_invocations = 1 (retryable: true).
    let overflow = conc_router.invoke_quiet(
        InvocationRequest::new(
            "inv-slot-2",
            "read_file",
            json!({ "path": "b.rs" }),
            ScopeContext::read_only_workspace("u1", "w1"),
        ),
        CancellationToken::new(),
    );
    assert!(matches!(
        overflow.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::LimitExceeded,
            retryable: true,
            ..
        }
    ));

    release.wait();
    assert!(holder.join().unwrap().is_success());
    assert_eq!(conc_router.active_invocation_count(), 0);

    // 3. Step limit enforcement + progress event cap (guards still run even after progress cap!).
    let mut step_router = BoundedRouter::with_limits(
        Registry::new(),
        RouterLimits {
            default_max_steps: 3,
            max_progress_events: 4,
            ..RouterLimits::default()
        },
    );
    step_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(|_, ctx| {
                // Emit 5 valid steps (progress sink caps at 4 total including Authorizing/Validating/Starting),
                // then report completed_steps = 4 > max_steps (3) -> must still trigger step guard!
                ctx.emit_progress(ProgressPhase::Running, Some(1), Some(3), "step 1", 1);
                ctx.emit_progress(ProgressPhase::Running, Some(2), Some(3), "step 2", 2);
                ctx.emit_progress(ProgressPhase::Running, Some(4), Some(4), "too many steps", 3);
                assert!(ctx.is_cancelled());
                HandlerOutcome::Cancelled {
                    reason: CancellationReason::Custom("stopped".into()),
                    partial_output: None,
                    side_effect_state: SideEffectState::None,
                }
            }),
        )
        .unwrap();
    let step_sink = BoundedProgressBuffer::new(32);
    let step_res = step_router.invoke(
        InvocationRequest::new(
            "inv-steps",
            "read_file",
            json!({ "path": "a.rs" }),
            ScopeContext::read_only_workspace("u1", "w1"),
        ),
        CancellationToken::new(),
        &step_sink,
    );
    assert!(matches!(
        step_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::LimitExceeded,
            retryable: false,
            ..
        }
    ));
    assert_eq!(step_res.progress_emitted, 4);
    assert_eq!(step_sink.len(), 4);

    // 4. Timeout enforcement via ManualRouterClock (idempotent read -> retryable: true, write -> retryable: false).
    let to_clock = Arc::new(ManualRouterClock::new(1_000));
    let to_clock_h = Arc::clone(&to_clock);
    let mut to_router = BoundedRouter::new(Registry::new())
        .with_clock(Arc::clone(&to_clock) as Arc<dyn RouterClock>);
    to_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(move |_, ctx| {
                to_clock_h.advance_ms(600);
                ctx.emit_progress(ProgressPhase::Running, Some(1), Some(2), "slow", 0);
                if ctx.is_cancelled() {
                    return HandlerOutcome::Cancelled {
                        reason: CancellationReason::Timeout,
                        partial_output: None,
                        side_effect_state: SideEffectState::None,
                    };
                }
                HandlerOutcome::Success {
                    output: json!({ "content": "late", "truncated": false }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "late".into(),
                }
            }),
        )
        .unwrap();
    let to_res = to_router.invoke_quiet(
        InvocationRequest::new(
            "inv-timeout",
            "read_file",
            json!({ "path": "slow.rs" }),
            ScopeContext::read_only_workspace("u1", "w1"),
        )
        .with_timeout_ms(500),
        CancellationToken::new(),
    );
    assert!(matches!(
        to_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::TimedOut,
            retryable: true,
            ..
        }
    ));

    // 5. UTF-8-safe output byte budgeting & truncation.
    let mut out_router = BoundedRouter::new(Registry::new());
    out_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(|_, _| HandlerOutcome::Success {
                output: json!({
                    "content": "café🚀".repeat(80),
                    "truncated": false
                }),
                verification: VerificationStatus::Verified {
                    evidence: vec!["read file".into()],
                },
                summary: "x".repeat(800),
            }),
        )
        .unwrap();
    let out_res = out_router.invoke_quiet(
        InvocationRequest::new(
            "inv-trunc",
            "read_file",
            json!({ "path": "unicode.txt" }),
            ScopeContext::read_only_workspace("u1", "w1"),
        )
        .with_max_output_bytes(96),
        CancellationToken::new(),
    );
    assert!(out_res.is_success());
    assert!(out_res.output_truncated);
    match out_res.outcome {
        TerminalOutcome::Success {
            output, summary, ..
        } => {
            let bytes = serde_json::to_vec(&output).unwrap();
            assert!(bytes.len() <= 96, "serialized bytes {} > 96", bytes.len());
            assert!(output["content"].as_str().unwrap().ends_with('…'));
            assert!(summary.len() <= MAX_RESULT_SUMMARY_LEN);
            assert!(summary.ends_with('…'));
        }
        other => panic!("expected Success, got {other:?}"),
    }

    // Non-truncatable oversized object keys fail cleanly with LimitExceeded.
    let mut big_obj_tool = Descriptor::tool(
        EntryId::new("big_obj").unwrap(),
        Version::new(1, 0, 0),
        "Returns a wide object.",
        ScopeRequirement::workspace_read(),
    )
    .with_output_schema(Schema::open_object());
    big_obj_tool.execution_hints.max_output_bytes = Some(64);
    out_router
        .register_with_handler(
            big_obj_tool,
            FnToolHandler::arc(|_, _| {
                let mut map = serde_json::Map::new();
                for i in 0..30 {
                    map.insert(format!("very_long_key_name_{i:02}"), Value::Bool(true));
                }
                HandlerOutcome::Success {
                    output: Value::Object(map),
                    verification: VerificationStatus::NotApplicable,
                    summary: "wide".into(),
                }
            }),
        )
        .unwrap();
    let wide_res = out_router.invoke_quiet(
        InvocationRequest::new(
            "inv-wide",
            "big_obj",
            json!({}),
            ScopeContext::read_only_workspace("u1", "w1"),
        ),
        CancellationToken::new(),
    );
    assert!(matches!(
        wide_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::LimitExceeded,
            retryable: false,
            ..
        }
    ));
}

#[test]
fn result_normalization_errors_invalid_output_unknown_and_panic_isolation() {
    let mut reg = Registry::new();
    reg.register(read_file_descriptor()).unwrap();
    let mut router = BoundedRouter::with_limits(
        reg,
        RouterLimits {
            max_concurrent_invocations: 1,
            ..RouterLimits::default()
        },
    );
    let scope = ScopeContext::read_only_workspace("u1", "w1");

    // 1. Unbound handler -> Unavailable.
    assert!(!router.has_handler("read_file"));
    let unavail = router.invoke_quiet(
        InvocationRequest::new("inv-unavail", "read_file", json!({ "path": "a.rs" }), scope.clone()),
        CancellationToken::new(),
    );
    assert!(matches!(
        unavail.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::Unavailable,
            retryable: false,
            ..
        }
    ));

    // 2. Empty invocation_id -> Internal error.
    let empty_id = router.invoke_quiet(
        InvocationRequest::new("   ", "read_file", json!({ "path": "a.rs" }), scope.clone()),
        CancellationToken::new(),
    );
    assert!(matches!(
        empty_id.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::Internal,
            ..
        }
    ));

    // 3. Handler returning schema-invalid output -> InvalidOutput.
    router
        .bind_handler(
            "read_file",
            FnToolHandler::arc(|_, _| HandlerOutcome::Success {
                output: json!({ "content": 12345 }), // missing `truncated`, wrong type for `content`
                verification: VerificationStatus::NotApplicable,
                summary: "bad output".into(),
            }),
        )
        .unwrap();
    assert!(router.has_handler("cat_file"));
    let bad_out = router.invoke_quiet(
        InvocationRequest::new("inv-bad-out", "read_file", json!({ "path": "a.rs" }), scope.clone()),
        CancellationToken::new(),
    );
    assert!(matches!(
        bad_out.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::InvalidOutput,
            retryable: false,
            details: Some(_),
            ..
        }
    ));

    // 4. Handler error normalization & OutcomeUnknown preservation (even if cancel token also fires!).
    let mode = Arc::new(Mutex::new("error"));
    let mode_h = Arc::clone(&mode);
    router
        .replace_handler(
            "read_file",
            FnToolHandler::arc(move |_, ctx| {
                let current = *mode_h.lock().unwrap();
                match current {
                    "error" => HandlerOutcome::Error {
                        code: ExecutionErrorCode::HandlerFailed,
                        message: "disk read failed".into(),
                        retryable: true,
                        details: Some(json!({ "errno": 5 })),
                    },
                    "unknown" => {
                        ctx.cancel.cancel(CancellationReason::UserRequested);
                        HandlerOutcome::OutcomeUnknown {
                            message: "Connection dropped after dispatch.".into(),
                            possible_side_effect: true,
                            evidence: (0..40).map(|i| format!("ev-{i}")).collect(),
                        }
                    }
                    "panic" => panic!("simulated handler crash"),
                    _ => HandlerOutcome::Success {
                        output: json!({ "content": "recovered", "truncated": false }),
                        verification: VerificationStatus::Verified {
                            evidence: vec!["ok".into()],
                        },
                        summary: "recovered".into(),
                    },
                }
            }),
        )
        .unwrap();

    let err_res = router.invoke_quiet(
        InvocationRequest::new("inv-err", "read_file", json!({ "path": "a.rs" }), scope.clone()),
        CancellationToken::new(),
    );
    assert!(matches!(
        err_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::HandlerFailed,
            retryable: true,
            ..
        }
    ));

    *mode.lock().unwrap() = "unknown";
    let unk_res = router.invoke_quiet(
        InvocationRequest::new("inv-unk", "read_file", json!({ "path": "a.rs" }), scope.clone()),
        CancellationToken::new(),
    );
    assert!(unk_res.is_outcome_unknown());
    assert_eq!(unk_res.status_label(), "outcome_unknown");
    if let TerminalOutcome::OutcomeUnknown {
        possible_side_effect,
        evidence,
        ..
    } = unk_res.outcome
    {
        assert!(possible_side_effect);
        assert_eq!(evidence.len(), MAX_EVIDENCE_ITEMS);
    } else {
        panic!("expected OutcomeUnknown");
    }

    // 5. Panicking handler is caught and releases concurrency slot (max_concurrent_invocations == 1).
    *mode.lock().unwrap() = "panic";
    let panic_res = router.invoke_quiet(
        InvocationRequest::new("inv-panic", "read_file", json!({ "path": "a.rs" }), scope.clone()),
        CancellationToken::new(),
    );
    assert!(matches!(
        panic_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::Internal,
            ref message,
            retryable: false,
            ..
        } if message.contains("simulated handler crash")
    ));
    assert_eq!(router.active_invocation_count(), 0);

    // Next invocation succeeds immediately, proving no poisoned locks or leaked slots.
    *mode.lock().unwrap() = "ok";
    let recovered = router.invoke_quiet(
        InvocationRequest::new("inv-ok", "read_file", json!({ "path": "a.rs" }), scope),
        CancellationToken::new(),
    );
    assert!(recovered.is_verified());
}

#[test]
fn silent_handler_post_execution_expiry_timeout_live_entry_revoke_and_cancel_all() {
    // 1. Silent handler (zero progress emitted) whose consent expires before return -> ScopeDenied.
    let clock = Arc::new(ManualRouterClock::new(1_000));
    let clock_h = Arc::clone(&clock);
    let mut router = BoundedRouter::new(Registry::new())
        .with_clock(Arc::clone(&clock) as Arc<dyn RouterClock>);
    router
        .register_with_handler(
            write_file_descriptor(),
            FnToolHandler::arc(move |_, _| {
                clock_h.advance_ms(600);
                HandlerOutcome::Success {
                    output: json!({ "bytes_written": 8 }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "done".into(),
                }
            }),
        )
        .unwrap();

    let expiring = ConsentGrant::new("grant-silent-exp", "write_file", 900, 1_500)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let exp_res = router.invoke_quiet(
        InvocationRequest::new(
            "inv-silent-exp",
            "write_file",
            json!({ "path": "a.txt", "content": "hello" }),
            workspace_write_scope(Some(expiring)),
        ),
        CancellationToken::new(),
    );
    assert!(matches!(
        exp_res.outcome,
        TerminalOutcome::ScopeDenied {
            denial: ScopeDenial {
                reason: ScopeDenialReason::ConsentExpired { ref grant_id },
                ..
            }
        } if grant_id == "grant-silent-exp"
    ));

    // 2. Silent non-idempotent handler exceeding timeout_ms -> TimedOut (retryable: false).
    let long_grant = ConsentGrant::new("grant-silent-to", "write_file", 1_000, 20_000)
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let to_res = router.invoke_quiet(
        InvocationRequest::new(
            "inv-silent-to",
            "write_file",
            json!({ "path": "a.txt", "content": "hello" }),
            workspace_write_scope(Some(long_grant)),
        )
        .with_timeout_ms(500),
        CancellationToken::new(),
    );
    assert!(matches!(
        to_res.outcome,
        TerminalOutcome::Error {
            code: ExecutionErrorCode::TimedOut,
            retryable: false,
            ..
        }
    ));

    // 3. Live revoke_entry interrupts only matching entry while another entry succeeds,
    //    and cancel_all interrupts all remaining active invocations cleanly.
    let started = Arc::new(Barrier::new(3));
    let release = Arc::new(Barrier::new(3));
    let s1 = Arc::clone(&started);
    let r1 = Arc::clone(&release);
    let s2 = Arc::clone(&started);
    let r2 = Arc::clone(&release);

    let mut multi_router = BoundedRouter::new(Registry::new());
    multi_router
        .register_with_handler(
            read_file_descriptor(),
            FnToolHandler::arc(move |_, ctx| {
                s1.wait();
                r1.wait();
                if let Err(reason) = ctx.check_cancelled() {
                    return HandlerOutcome::Cancelled {
                        reason,
                        partial_output: None,
                        side_effect_state: SideEffectState::None,
                    };
                }
                HandlerOutcome::Success {
                    output: json!({ "content": "read ok", "truncated": false }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "ok".into(),
                }
            }),
        )
        .unwrap();
    multi_router
        .register_with_handler(
            sample_skill_descriptor(),
            FnToolHandler::arc(move |_, ctx| {
                s2.wait();
                r2.wait();
                if let Err(reason) = ctx.check_cancelled() {
                    return HandlerOutcome::Cancelled {
                        reason,
                        partial_output: None,
                        side_effect_state: SideEffectState::None,
                    };
                }
                HandlerOutcome::Success {
                    output: json!({ "summary": "skill ok" }),
                    verification: VerificationStatus::NotApplicable,
                    summary: "ok".into(),
                }
            }),
        )
        .unwrap();
    let multi_router = Arc::new(multi_router);

    let mr1 = Arc::clone(&multi_router);
    let t_read = thread::spawn(move || {
        mr1.invoke_quiet(
            InvocationRequest::new(
                "inv-entry-rev",
                "read_file",
                json!({ "path": "a.rs" }),
                ScopeContext::read_only_workspace("u1", "w1"),
            ),
            CancellationToken::new(),
        )
    });
    let mr2 = Arc::clone(&multi_router);
    let t_skill = thread::spawn(move || {
        mr2.invoke_quiet(
            InvocationRequest::new(
                "inv-skill-keep",
                "diff-review",
                json!({ "target": "a.rs" }),
                ScopeContext::read_only_workspace("u1", "w1"),
            ),
            CancellationToken::new(),
        )
    });

    started.wait();
    assert_eq!(multi_router.revoke_entry("cat_file").unwrap(), 1);
    assert_eq!(multi_router.cancel_all(CancellationReason::SystemShutdown), 1);
    release.wait();

    assert!(t_read.join().unwrap().is_scope_denied());
    assert!(matches!(
        t_skill.join().unwrap().outcome,
        TerminalOutcome::Cancelled {
            reason: CancellationReason::SystemShutdown,
            ..
        }
    ));
    assert_eq!(multi_router.active_invocation_count(), 0);
}
