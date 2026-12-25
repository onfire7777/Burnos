use super::*;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "burnos-paperclip-test-{}-{}-{}",
            label,
            std::process::id(),
            seq
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// 1. Budget tests (per-agent + global, 80% soft warning, hard cap, voice raise)
// ---------------------------------------------------------------------------

#[test]
fn budget_soft_warning_at_exact_80_percent_and_hard_cap_at_100_percent() {
    let mut ledger = BudgetLedger::new(BudgetLimit::new(Some(10_000), Some(1_000)));
    ledger.ensure_agent("atlas", BudgetLimit::new(Some(1_000), Some(500)));

    // 799 / 1000 tokens = 79% -> Ok, no alerts.
    let r1 = ledger.record_spend("atlas", 799, 399).unwrap();
    assert_eq!(r1.agent_status, BudgetStatus::Ok);
    assert_eq!(r1.global_status, BudgetStatus::Ok);
    assert!(r1.alerts.is_empty());

    // +1 token, +1 cent -> 800 / 1000 (80%) and 400 / 500 (80%) -> SoftWarning on both metrics!
    let r2 = ledger.record_spend("atlas", 1, 1).unwrap();
    assert_eq!(r2.agent_status, BudgetStatus::SoftWarning);
    assert_eq!(r2.alerts.len(), 2);
    assert!(r2.alerts.iter().all(|a| !a.hard_capped && a.percent == 80));
    assert!(r2.alerts[0].spoken().contains("80%"));

    // Checkout is still permitted under soft warning, surfacing active alerts.
    let checkout_alerts = ledger.check_checkout("atlas").unwrap();
    assert_eq!(checkout_alerts.len(), 2);

    // Overshooting cap is rejected atomically without mutating agent OR global counters.
    let err = ledger.record_spend("atlas", 201, 0).unwrap_err();
    assert!(matches!(
        err,
        BudgetError::HardCapExceeded {
            scope: BudgetScope::Agent(ref a),
            metric: BudgetMetric::Tokens,
            used: 800,
            attempted: 201,
            limit: 1_000
        } if a == "atlas"
    ));
    assert_eq!(ledger.agent("atlas").unwrap().usage.tokens, 800);
    assert_eq!(ledger.global.usage.tokens, 800);

    // Reaching exact 100% succeeds and triggers hard_blocked.
    let r3 = ledger.record_spend("atlas", 200, 0).unwrap();
    assert_eq!(r3.agent_status, BudgetStatus::HardCapped);
    assert!(ledger.agent("atlas").unwrap().is_blocked());
    assert!(r3.alerts.iter().any(|a| a.hard_capped));

    // Any further checkout or spend is blocked until raised.
    assert!(matches!(
        ledger.check_checkout("atlas"),
        Err(BudgetError::AlreadyCapped {
            scope: BudgetScope::Agent(_),
            metric: BudgetMetric::Tokens,
            ..
        })
    ));
    assert!(matches!(
        ledger.record_spend("atlas", 1, 0),
        Err(BudgetError::AlreadyCapped { .. })
    ));

    // Raising token cap unblocks Atlas and drops token % below 80%, re-arming soft warning.
    let updated = ledger
        .raise_agent_limit("atlas", Some(1_000), None)
        .unwrap();
    assert_eq!(updated.max_tokens, Some(2_000));
    assert!(!ledger.agent("atlas").unwrap().is_blocked());
    assert!(ledger.check_checkout("atlas").is_ok());

    // Spending 600 more tokens reaches 1600 / 2000 = 80% and fires soft warning again.
    let r4 = ledger.record_spend("atlas", 600, 0).unwrap();
    assert!(
        r4.alerts
            .iter()
            .any(|a| a.metric == BudgetMetric::Tokens && !a.hard_capped && a.percent == 80)
    );
}

#[test]
fn global_hard_cap_blocks_all_agents_until_raised() {
    let mut ledger = BudgetLedger::new(BudgetLimit::usd_cents(500));
    ledger.ensure_agent("atlas", BudgetLimit::usd_cents(2_000));
    ledger.ensure_agent("nova", BudgetLimit::usd_cents(2_000));

    // Atlas consumes 400 cents -> global hits 80% soft warning.
    let r1 = ledger.record_spend("atlas", 100, 400).unwrap();
    assert_eq!(r1.global_status, BudgetStatus::SoftWarning);
    assert_eq!(r1.agent_status, BudgetStatus::Ok);
    assert!(
        r1.alerts
            .iter()
            .any(|a| a.scope == BudgetScope::Global && !a.hard_capped)
    );

    // Atlas consumes remaining 100 cents -> global hits 500/500 hard cap.
    let r2 = ledger.record_spend("atlas", 50, 100).unwrap();
    assert_eq!(r2.global_status, BudgetStatus::HardCapped);

    // Even Nova (with 0 spend!) is blocked from checking out until global cap is raised.
    assert!(matches!(
        ledger.check_checkout("nova"),
        Err(BudgetError::AlreadyCapped {
            scope: BudgetScope::Global,
            metric: BudgetMetric::UsdCents,
            used: 500,
            limit: 500
        })
    ));

    // Raising only Nova's cap does NOT bypass global hard cap.
    ledger.raise_agent_limit("nova", None, Some(500)).unwrap();
    assert!(ledger.check_checkout("nova").is_err());

    // Raising global cap unblocks both Atlas and Nova.
    ledger.raise_global_limit(None, Some(500)).unwrap();
    assert!(ledger.check_checkout("nova").is_ok());
    assert!(ledger.check_checkout("atlas").is_ok());
}

#[test]
fn dual_cap_requires_raising_blocked_dimension_and_metered_spend_locks_overshoot() {
    let mut ledger = BudgetLedger::new(BudgetLimit::unlimited());
    ledger.ensure_agent("atlas", BudgetLimit::new(Some(1_000), Some(100)));

    // Metered call overshoots USD cap (120 > 100) while tokens are only 200 / 1000.
    let receipt = ledger.record_metered_spend("atlas", 200, 120).unwrap();
    assert_eq!(receipt.agent_status, BudgetStatus::HardCapped);
    assert_eq!(ledger.agent("atlas").unwrap().usage.usd_cents, 120);

    // Raising only tokens leaves USD still capped -> still blocked.
    ledger.raise_agent_limit("atlas", Some(5_000), None).unwrap();
    assert!(ledger.check_checkout("atlas").is_err());

    // Raising USD by 10 cents (cap=110) is still <= 120 usage -> still blocked!
    ledger.raise_agent_limit("atlas", None, Some(10)).unwrap();
    assert!(ledger.check_checkout("atlas").is_err());

    // Raising USD by another 50 cents (cap=160 > 120) -> unblocked!
    ledger.raise_agent_limit("atlas", None, Some(50)).unwrap();
    assert!(ledger.check_checkout("atlas").is_ok());
}

#[test]
fn budget_zero_cap_freezes_and_overflow_is_rejected() {
    let mut ledger = BudgetLedger::new(BudgetLimit::unlimited());
    ledger.ensure_agent("frozen", BudgetLimit::usd_cents(0));
    assert!(ledger.agent("frozen").unwrap().is_blocked());
    assert!(ledger.check_checkout("frozen").is_err());

    ledger.ensure_agent("big", BudgetLimit::unlimited());
    ledger.record_spend("big", u64::MAX - 5, 0).unwrap();
    assert!(matches!(
        ledger.record_spend("big", 10, 0),
        Err(BudgetError::Overflow {
            metric: BudgetMetric::Tokens,
            ..
        })
    ));

    // Formatting helpers
    assert_eq!(format_usd_cents(0), "$0.00");
    assert_eq!(format_usd_cents(75), "$0.75");
    assert_eq!(format_usd_cents(1234), "$12.34");
    assert_eq!(spoken_usd_cents(0), "0 cents");
    assert_eq!(spoken_usd_cents(1), "1 cent");
    assert_eq!(spoken_usd_cents(100), "1 dollar");
    assert_eq!(spoken_usd_cents(250), "2 dollars 50 cents");
    assert_eq!(format_tokens(999), "999");
    assert_eq!(format_tokens(50_000), "50,000");
    assert_eq!(format_tokens(1_250_000), "1,250,000");
}

// ---------------------------------------------------------------------------
// 2. DAG & Leasing tests (cycles, diamond unlock, fencing, deterministic clock)
// ---------------------------------------------------------------------------

#[test]
fn dag_rejects_self_direct_and_multi_hop_cycles_without_corrupting_graph() {
    let mut dag = WorkDag::new(300);
    let t1 = dag.add_item(NewWorkItem::new("root"), 10).unwrap();
    let t2 = dag
        .add_item(NewWorkItem::new("mid").with_depends_on([t1.id]), 11)
        .unwrap();
    let t3 = dag
        .add_item(NewWorkItem::new("leaf").with_depends_on([t2.id]), 12)
        .unwrap();
    let t4 = dag
        .add_item(NewWorkItem::new("tail").with_depends_on([t3.id]), 13)
        .unwrap();

    // Self-dependency rejected
    assert_eq!(
        dag.add_dependency(t1.id, t1.id, 20),
        Err(DagError::SelfDependency(t1.id))
    );

    // Direct 2-cycle rejected: t2 -> t1 already exists, adding t1 -> t2 forms cycle
    assert!(matches!(
        dag.add_dependency(t1.id, t2.id, 20),
        Err(DagError::CycleDetected { from: 1, to: 2, .. })
    ));

    // Multi-hop 4-cycle rejected: t4 -> t3 -> t2 -> t1, adding t1 -> t4 forms cycle
    let err = dag.add_dependency(t1.id, t4.id, 20).unwrap_err();
    match err {
        DagError::CycleDetected { from, to, cycle } => {
            assert_eq!((from, to), (1, 4));
            assert_eq!(cycle, vec![1, 4, 3, 2, 1]);
        }
        other => panic!("expected CycleDetected, got {other:?}"),
    }

    // Graph remains valid and acyclic
    assert_eq!(dag.topological_order().unwrap(), vec![1, 2, 3, 4]);
    assert_eq!(dag.item(t1.id).unwrap().status, WorkStatus::Ready);
}

#[test]
fn dag_diamond_unlocking_and_priority_ready_queue() {
    let mut dag = WorkDag::new(300);
    let root = dag.add_item(NewWorkItem::new("design spec"), 100).unwrap();
    let left = dag
        .add_item(
            NewWorkItem::new("write backend")
                .with_priority(Priority::Low)
                .with_depends_on([root.id]),
            101,
        )
        .unwrap();
    let right = dag
        .add_item(
            NewWorkItem::new("write tests")
                .with_priority(Priority::Critical)
                .with_depends_on([root.id]),
            102,
        )
        .unwrap();
    let join = dag
        .add_item(
            NewWorkItem::new("release candidate").with_depends_on([left.id, right.id]),
            103,
        )
        .unwrap();

    // Only root is initially ready.
    let ready_ids: Vec<_> = dag.ready_queue().iter().map(|i| i.id).collect();
    assert_eq!(ready_ids, vec![root.id]);
    assert_eq!(dag.item(join.id).unwrap().status, WorkStatus::Blocked);

    // Complete root -> unlocks left and right, NOT join.
    let l1 = dag.checkout(root.id, "atlas", None, &[], None, 110).unwrap();
    let unlocked = dag.complete(root.id, "atlas", l1.lease_id, "spec done", 120).unwrap();
    assert_eq!(unlocked, vec![left.id, right.id]);
    assert_eq!(dag.item(join.id).unwrap().status, WorkStatus::Blocked);

    // Ready queue orders Critical (right) ahead of Low (left).
    let ready_ids: Vec<_> = dag.ready_queue().iter().map(|i| i.id).collect();
    assert_eq!(ready_ids, vec![right.id, left.id]);

    // Complete right -> join still blocked on left.
    let l2 = dag.checkout(right.id, "nova", None, &[], None, 130).unwrap();
    let u2 = dag.complete(right.id, "nova", l2.lease_id, "tests done", 140).unwrap();
    assert!(u2.is_empty());
    assert_eq!(dag.item(join.id).unwrap().status, WorkStatus::Blocked);

    // Complete left -> join unlocks!
    let l3 = dag.checkout(left.id, "atlas", None, &[], None, 150).unwrap();
    let u3 = dag.complete(left.id, "atlas", l3.lease_id, "backend done", 160).unwrap();
    assert_eq!(u3, vec![join.id]);
    assert_eq!(dag.item(join.id).unwrap().status, WorkStatus::Ready);

    // Adding a task whose dependency is ALREADY completed starts Ready immediately.
    let followup = dag
        .add_item(NewWorkItem::new("post-spec note").with_depends_on([root.id]), 170)
        .unwrap();
    assert_eq!(followup.status, WorkStatus::Ready);

    // Adding an unfinished dependency to a Ready task moves it back to Blocked; removing unlocks it.
    dag.add_dependency(followup.id, join.id, 175).unwrap();
    assert_eq!(dag.item(followup.id).unwrap().status, WorkStatus::Blocked);
    let unlocked_again = dag.remove_dependency(followup.id, join.id, 180).unwrap();
    assert!(unlocked_again);
    assert_eq!(dag.item(followup.id).unwrap().status, WorkStatus::Ready);
}

#[test]
fn leasing_exclusivity_heartbeat_expiry_reclaim_and_fencing_tokens() {
    let mut dag = WorkDag::new(60);
    let task = dag
        .add_item(NewWorkItem::new("compile release").with_max_attempts(2), 1000)
        .unwrap();

    // Atlas checks out at t=1000 with TTL=60 -> expires at 1060.
    let lease1 = dag.checkout(task.id, "atlas", None, &[], None, 1000).unwrap();
    assert_eq!(lease1.lease_id, 1);
    assert_eq!(lease1.expires_at, 1060);

    // Atomic exclusivity: Nova cannot check out while Atlas holds it.
    assert!(matches!(
        dag.checkout(task.id, "nova", None, &[], None, 1010),
        Err(DagError::AlreadyLeased { id: 1, ref holder, expires_at: 1060 }) if holder == "atlas"
    ));

    // Heartbeat at t=1059 succeeds and extends expiry to 1059 + 60 = 1119.
    let renewed = dag
        .heartbeat(task.id, "atlas", lease1.lease_id, None, 1059)
        .unwrap();
    assert_eq!(renewed.expires_at, 1119);
    assert!(dag.reclaim_expired_leases(1118).is_empty());

    // Wrong agent or wrong fencing token cannot heartbeat.
    assert!(matches!(
        dag.heartbeat(task.id, "nova", lease1.lease_id, None, 1070),
        Err(DagError::LeaseMismatch { .. })
    ));
    assert!(matches!(
        dag.heartbeat(task.id, "atlas", 999, None, 1070),
        Err(DagError::StaleLeaseToken { .. })
    ));

    // At exact expiry timestamp t=1119, heartbeat and complete both fail with LeaseExpired.
    assert!(matches!(
        dag.heartbeat(task.id, "atlas", lease1.lease_id, None, 1119),
        Err(DagError::LeaseExpired {
            id: 1,
            expired_at: 1119,
            now: 1119
        })
    ));
    assert!(matches!(
        dag.complete(task.id, "atlas", lease1.lease_id, "late", 1119),
        Err(DagError::LeaseExpired { .. })
    ));

    // Reclaim at t=1119 returns task to Ready (attempts=1 < max_attempts=2).
    let reclaimed = dag.reclaim_expired_leases(1119);
    assert_eq!(reclaimed.len(), 1);
    assert_eq!(reclaimed[0].work_item_id, task.id);
    assert_eq!(reclaimed[0].lease_id, 1);
    assert_eq!(reclaimed[0].previous_agent_id, "atlas");
    assert!(reclaimed[0].requeued);
    assert_eq!(dag.item(task.id).unwrap().status, WorkStatus::Ready);

    // Atlas re-acquires task at t=1120 -> receives NEW fencing token lease_id=2!
    let lease2 = dag
        .checkout(task.id, "atlas", None, &[], Some(30), 1120)
        .unwrap();
    assert_eq!(lease2.lease_id, 2);
    assert_eq!(lease2.expires_at, 1150);

    // Zombie worker holding old lease_id=1 is fenced off even though agent_id is identical!
    assert!(matches!(
        dag.complete(task.id, "atlas", lease1.lease_id, "zombie output", 1130),
        Err(DagError::StaleLeaseToken {
            expected_lease_id: 2,
            actual_lease_id: 1,
            ..
        })
    ));

    // Second expiry at t=1150 exhausts max_attempts=2 -> transitions to Failed (requeued=false).
    let reclaimed2 = dag.reclaim_expired_leases(1150);
    assert_eq!(reclaimed2.len(), 1);
    assert!(!reclaimed2[0].requeued);
    assert_eq!(dag.item(task.id).unwrap().status, WorkStatus::Failed);

    // Reopening restores task to Ready with fresh retry headroom while keeping attempt history.
    assert_eq!(dag.reopen(task.id, 1200).unwrap(), WorkStatus::Ready);
    assert_eq!(dag.item(task.id).unwrap().attempts, 2);
    assert!(dag.item(task.id).unwrap().max_attempts > 2);
}

#[test]
fn dag_fail_retryable_vs_permanent_and_role_capability_gating() {
    let mut coord = Coordinator::in_memory();
    coord
        .register_agent(
            "Atlas",
            AgentRole::Engineer,
            vec!["rust".into()],
            BudgetLimit::unlimited(),
            100,
        )
        .unwrap();
    coord
        .register_agent(
            "Sage",
            AgentRole::Reviewer,
            vec!["security".into()],
            BudgetLimit::unlimited(),
            100,
        )
        .unwrap();

    // Task 1 requires Reviewer + security capability.
    let t1 = coord
        .add_task(
            NewWorkItem::new("security audit")
                .with_priority(Priority::Critical)
                .with_required_role(AgentRole::Reviewer)
                .with_required_capabilities(["security"]),
            101,
        )
        .unwrap();
    // Task 2 requires rust capability (pinned to none).
    let t2 = coord
        .add_task(
            NewWorkItem::new("implement parser").with_required_capabilities(["rust"]),
            102,
        )
        .unwrap();

    // Atlas cannot check out task 1 (wrong role), so checkout_next skips t1 and picks t2!
    assert!(matches!(
        coord.checkout("atlas", t1.id, None, 110),
        Err(CoordinatorError::Dag(DagError::RoleMismatch { .. }))
    ));
    let next = coord.checkout_next("atlas", None, 110).unwrap().unwrap();
    assert_eq!(next.lease.work_item_id, t2.id);

    // Retryable fail returns task 2 to Ready.
    let st = coord
        .fail("atlas", t2.id, next.lease.lease_id, "flaky test", true, 120)
        .unwrap();
    assert_eq!(st, WorkStatus::Ready);

    // Non-retryable fail marks task 2 permanently Failed.
    let re = coord.checkout("atlas", t2.id, None, 125).unwrap();
    let st2 = coord
        .fail("atlas", t2.id, re.lease.lease_id, "bad spec", false, 130)
        .unwrap();
    assert_eq!(st2, WorkStatus::Failed);

    // Sage matches task 1 role + capability.
    let sage_out = coord.checkout_next("sage", None, 135).unwrap().unwrap();
    assert_eq!(sage_out.lease.work_item_id, t1.id);

    // Pausing Sage releases task 1 back to Ready cleanly.
    let released = coord.pause_agent("sage", 140).unwrap();
    assert_eq!(released, vec![t1.id]);
    assert_eq!(coord.dag().item(t1.id).unwrap().status, WorkStatus::Ready);
    assert!(matches!(
        coord.checkout("sage", t1.id, None, 145),
        Err(CoordinatorError::AgentNotActive {
            state: AgentState::Paused,
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// 3. Persistence & JSON recovery tests
// ---------------------------------------------------------------------------

#[test]
fn coordinator_persists_full_state_atomically_and_recovers_cleanly() {
    let dir = TempDir::new("persist");
    {
        let mut coord = Coordinator::open_with_defaults(
            dir.path(),
            BudgetLimit::new(Some(100_000), Some(2_000)),
            180,
        )
        .unwrap();
        coord
            .register_agent(
                "Atlas",
                AgentRole::Engineer,
                vec!["rust".into()],
                BudgetLimit::new(Some(20_000), Some(500)),
                1000,
            )
            .unwrap();
        coord
            .register_agent(
                "Nova",
                AgentRole::Researcher,
                vec![],
                BudgetLimit::usd_cents(300),
                1001,
            )
            .unwrap();
        let t1 = coord.add_task(NewWorkItem::new("parse spec"), 1002).unwrap();
        let t2 = coord
            .add_task(
                NewWorkItem::new("build module")
                    .with_depends_on([t1.id])
                    .with_assigned_agent("atlas"),
                1003,
            )
            .unwrap();
        let out = coord.checkout("atlas", t1.id, None, 1010).unwrap();
        assert_eq!(out.lease.lease_id, 1);
        coord.record_spend("atlas", 16_000, 400).unwrap();
        assert_eq!(t2.status, WorkStatus::Blocked);
    }

    // Verify no leftover .partial files in directory.
    let entries: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["paperclip_state.json".to_owned()]);

    // Reopen fresh from disk and assert every single field survived intact.
    let mut reopened = Coordinator::open(dir.path()).unwrap();
    assert_eq!(reopened.agents().len(), 2);
    let atlas = reopened.agent("atlas").unwrap();
    assert_eq!(atlas.name, "Atlas");
    assert_eq!(atlas.role, AgentRole::Engineer);
    assert!(atlas.has_capability("rust"));
    assert!(atlas.has_capability("code")); // default Engineer capability

    let acct = reopened.budgets().agent("atlas").unwrap();
    assert_eq!(acct.usage.tokens, 16_000);
    assert_eq!(acct.usage.usd_cents, 400);
    assert_eq!(acct.status(), BudgetStatus::SoftWarning);
    assert_eq!(reopened.budgets().global.usage.usd_cents, 400);

    let item1 = reopened.dag().item(1).unwrap();
    assert_eq!(item1.status, WorkStatus::Leased);
    let lease = item1.lease.as_ref().unwrap().clone();
    assert_eq!(lease.lease_id, 1);
    assert_eq!(lease.expires_at, 1190);

    // Completing task 1 after restart unlocks task 2 and persists completion counters.
    let unlocked = reopened
        .complete("atlas", 1, lease.lease_id, "done after restart", 1050)
        .unwrap();
    assert_eq!(unlocked, vec![2]);
    assert_eq!(reopened.agent("atlas").unwrap().completed_tasks, 1);
    assert_eq!(reopened.dag().item(2).unwrap().status, WorkStatus::Ready);
}

#[test]
fn coordinator_rejects_corrupt_schema_or_cyclic_json_on_open() {
    let dir = TempDir::new("corrupt");
    let state_file = dir.path().join("paperclip_state.json");

    // 1. Invalid JSON
    fs::write(&state_file, "{not valid json").unwrap();
    assert!(matches!(
        Coordinator::open(dir.path()),
        Err(CoordinatorError::Storage(_))
    ));

    // 2. Unsupported schema version
    fs::write(
        &state_file,
        r#"{"schema_version":99,"agents":{},"budgets":{"global":{"limit":{},"usage":{"tokens":0,"usd_cents":0,"calls":0}},"agents":{}},"dag":{"next_item_id":1,"next_lease_id":1,"default_lease_ttl_secs":300,"items":{}}}"#,
    )
    .unwrap();
    assert!(matches!(
        Coordinator::open(dir.path()),
        Err(CoordinatorError::UnsupportedSchemaVersion {
            found: 99,
            expected: 1
        })
    ));

    // 3. Tampered cyclic DAG JSON rejected on load
    fs::write(
        &state_file,
        r#"{
          "schema_version": 1,
          "agents": {},
          "budgets": {"global":{"limit":{},"usage":{"tokens":0,"usd_cents":0,"calls":0}},"agents":{}},
          "dag": {
            "next_item_id": 3,
            "next_lease_id": 1,
            "default_lease_ttl_secs": 300,
            "items": {
              "1": {"id":1,"title":"a","depends_on":[2],"status":"blocked","attempts":0,"max_attempts":3,"created_at":1,"updated_at":1},
              "2": {"id":2,"title":"b","depends_on":[1],"status":"blocked","attempts":0,"max_attempts":3,"created_at":1,"updated_at":1}
            }
          }
        }"#,
    )
    .unwrap();
    assert!(matches!(
        Coordinator::open(dir.path()),
        Err(CoordinatorError::Dag(DagError::CycleDetected { .. }))
    ));
}

// ---------------------------------------------------------------------------
// 4. Voice command parsing tests (natural phrasings + negative/safety cases)
// ---------------------------------------------------------------------------

#[test]
fn parse_voice_agent_and_budget_commands() {
    assert_eq!(
        parse_voice_command("Hey BurnOS, hire agent Atlas as engineer with budget $5 and 50k tokens."),
        Some(PaperclipCommand::CreateAgent {
            name: "atlas".into(),
            role: AgentRole::Engineer,
            capabilities: vec![],
            max_tokens: Some(50_000),
            max_usd_cents: Some(500),
        })
    );

    assert_eq!(
        parse_voice_command("Create a researcher agent named Nova with capabilities rust, search, and synthesis"),
        Some(PaperclipCommand::CreateAgent {
            name: "nova".into(),
            role: AgentRole::Researcher,
            capabilities: vec!["rust".into(), "search".into(), "synthesis".into()],
            max_tokens: None,
            max_usd_cents: None,
        })
    );

    assert_eq!(
        parse_voice_command("Please raise Atlas's budget by two dollars and fifty cents"),
        Some(PaperclipCommand::RaiseBudget {
            agent: Some("atlas".into()),
            add_tokens: None,
            add_usd_cents: Some(250),
        })
    );

    assert_eq!(
        parse_voice_command("add 1.5m tokens to global budget"),
        Some(PaperclipCommand::RaiseBudget {
            agent: None,
            add_tokens: Some(1_500_000),
            add_usd_cents: None,
        })
    );

    assert_eq!(
        parse_voice_command("give agent nova 5 more dollars"),
        Some(PaperclipCommand::RaiseBudget {
            agent: Some("nova".into()),
            add_tokens: None,
            add_usd_cents: Some(500),
        })
    );
    assert_eq!(
        parse_voice_command_with_agents("give nova 5 more dollars", &["nova"]),
        Some(PaperclipCommand::RaiseBudget {
            agent: Some("nova".into()),
            add_tokens: None,
            add_usd_cents: Some(500),
        })
    );

    assert_eq!(
        parse_voice_command("set global budget to $12.50 and 200 thousand tokens"),
        Some(PaperclipCommand::SetBudget {
            agent: None,
            max_tokens: Some(200_000),
            max_usd_cents: Some(1_250),
        })
    );

    assert_eq!(
        parse_voice_command("set atlas token budget to 75,000"),
        Some(PaperclipCommand::SetBudget {
            agent: Some("atlas".into()),
            max_tokens: Some(75_000),
            max_usd_cents: None,
        })
    );

    assert_eq!(
        parse_voice_command("how much budget does Atlas have left?"),
        Some(PaperclipCommand::BudgetStatus {
            agent: Some("atlas".into()),
        })
    );

    assert_eq!(
        parse_voice_command("show budgets"),
        Some(PaperclipCommand::BudgetStatus { agent: None })
    );

    assert_eq!(
        parse_voice_command("pause agent atlas"),
        Some(PaperclipCommand::PauseAgent {
            agent: "atlas".into(),
        })
    );
    assert_eq!(
        parse_voice_command("resume agent atlas"),
        Some(PaperclipCommand::ResumeAgent {
            agent: "atlas".into(),
        })
    );
    assert_eq!(
        parse_voice_command("retire agent nova"),
        Some(PaperclipCommand::RetireAgent {
            agent: "nova".into(),
        })
    );
    assert_eq!(
        parse_voice_command("how is agent atlas doing?"),
        Some(PaperclipCommand::AgentStatus {
            agent: "atlas".into(),
        })
    );
    assert_eq!(
        parse_voice_command("list active agents"),
        Some(PaperclipCommand::ListAgents { active_only: true })
    );
}

#[test]
fn parse_voice_dag_and_lease_commands() {
    assert_eq!(
        parse_voice_command("add high priority task build parser for atlas after task 1 and task 2"),
        Some(PaperclipCommand::AddTask {
            title: "build parser".into(),
            depends_on: vec![1, 2],
            assigned_agent: Some("atlas".into()),
            required_role: None,
            priority: Priority::High,
        })
    );

    assert_eq!(
        parse_voice_command("create critical work item audit auth depending on 1, 2, and 3 for reviewer"),
        Some(PaperclipCommand::AddTask {
            title: "audit auth".into(),
            depends_on: vec![1, 2, 3],
            assigned_agent: None,
            required_role: Some(AgentRole::Reviewer),
            priority: Priority::Critical,
        })
    );

    assert_eq!(
        parse_voice_command("task three depends on task one"),
        Some(PaperclipCommand::AddDependency {
            task_id: 3,
            depends_on: 1,
        })
    );

    assert_eq!(
        parse_voice_command("have Atlas check out task two"),
        Some(PaperclipCommand::CheckoutTask {
            agent: "atlas".into(),
            task_id: Some(2),
        })
    );

    assert_eq!(
        parse_voice_command("let nova claim the next ready task"),
        Some(PaperclipCommand::CheckoutTask {
            agent: "nova".into(),
            task_id: None,
        })
    );

    assert_eq!(
        parse_voice_command("extend Atlas's lease on task 2 by 5 minutes"),
        Some(PaperclipCommand::HeartbeatLease {
            agent: "atlas".into(),
            task_id: 2,
            extend_ttl_secs: Some(300),
        })
    );

    assert_eq!(
        parse_voice_command("Atlas finished task 2 with all tests green"),
        Some(PaperclipCommand::CompleteTask {
            task_id: 2,
            agent: Some("atlas".into()),
            output: Some("all tests green".into()),
        })
    );

    assert_eq!(
        parse_voice_command("mark task 3 failed permanently because upstream check failed"),
        Some(PaperclipCommand::FailTask {
            task_id: 3,
            agent: None,
            reason: "upstream check failed".into(),
            retryable: false,
        })
    );

    assert_eq!(
        parse_voice_command("reclaim expired leases"),
        Some(PaperclipCommand::ReclaimLeases)
    );
    assert_eq!(
        parse_voice_command("what tasks are ready?"),
        Some(PaperclipCommand::ListTasks {
            filter: TaskFilter::Ready,
        })
    );
    assert_eq!(
        parse_voice_command("show active leases"),
        Some(PaperclipCommand::ListTasks {
            filter: TaskFilter::Active,
        })
    );
    assert_eq!(
        parse_voice_command("reopen task 3"),
        Some(PaperclipCommand::ReopenTask { task_id: 3 })
    );
    assert_eq!(
        parse_voice_command("cancel work item 4"),
        Some(PaperclipCommand::CancelTask { task_id: 4 })
    );
    assert_eq!(
        parse_voice_command("paperclip status"),
        Some(PaperclipCommand::Overview)
    );
    assert_eq!(
        parse_voice_command("assign task 2 to nova"),
        Some(PaperclipCommand::AssignTask {
            task_id: 2,
            agent: Some("nova".into()),
        })
    );
    assert_eq!(
        parse_voice_command("unassign task 2"),
        Some(PaperclipCommand::AssignTask {
            task_id: 2,
            agent: None,
        })
    );
    assert_eq!(
        parse_voice_command("unblock task 3 from task 1"),
        Some(PaperclipCommand::RemoveDependency {
            task_id: 3,
            depends_on: 1,
        })
    );
    assert_eq!(
        parse_voice_command("inspect task 2"),
        Some(PaperclipCommand::TaskStatus { task_id: 2 })
    );
    assert_eq!(
        parse_voice_command("set atlas budget to $5, 50k tokens"),
        Some(PaperclipCommand::SetBudget {
            agent: Some("atlas".into()),
            max_tokens: Some(50_000),
            max_usd_cents: Some(500),
        })
    );
}

#[test]
fn voice_assign_unblock_inspect_and_retire_release_leases() {
    let mut coord = Coordinator::in_memory();
    coord
        .handle_voice("hire agent atlas as engineer", 100)
        .unwrap();
    coord
        .handle_voice("hire agent nova as engineer", 101)
        .unwrap();
    coord.handle_voice("add task write docs", 102).unwrap();
    coord
        .handle_voice("add task publish docs after task 1", 103)
        .unwrap();

    // Assign task 1 to atlas; nova cannot claim it.
    let assign_reply = coord.handle_voice("assign task 1 to atlas", 104).unwrap();
    assert!(assign_reply.ok);
    let denied = coord
        .handle_voice("have nova check out task 1", 105)
        .unwrap();
    assert!(!denied.ok);

    // Unblock task 2 from task 1 via voice -> task 2 becomes Ready immediately!
    let unblock = coord
        .handle_voice("unblock task 2 from task 1", 106)
        .unwrap();
    assert!(unblock.ok && unblock.spoken.contains("now ready"));

    // Inspect task 2 via voice.
    let inspect = coord.handle_voice("inspect task 2", 107).unwrap();
    assert!(inspect.ok && inspect.spoken.contains("ready") && inspect.card.is_some());

    // Atlas checks out task 1, then gets retired -> task 1 returns to ready!
    assert!(
        coord
            .handle_voice("have atlas check out task 1", 108)
            .unwrap()
            .ok
    );
    let retired = coord.handle_voice("retire agent atlas", 109).unwrap();
    assert!(retired.ok && retired.spoken.contains("released task 1"));
    assert_eq!(coord.dag().item(1).unwrap().status, WorkStatus::Ready);

    // Unassign task 1 so nova can take it over.
    assert!(coord.handle_voice("unassign task 1", 110).unwrap().ok);
    let nova_co = coord
        .handle_voice("have nova check out task 1", 111)
        .unwrap();
    assert!(nova_co.ok);
}

#[test]
fn coordinator_rejects_corrupt_next_item_id_on_open() {
    let dir = TempDir::new("corrupt-next-id");
    let state_file = dir.path().join("paperclip_state.json");
    fs::write(
        &state_file,
        r#"{
          "schema_version": 1,
          "agents": {},
          "budgets": {"global":{"limit":{},"usage":{"tokens":0,"usd_cents":0,"calls":0}},"agents":{}},
          "dag": {
            "next_item_id": 1,
            "next_lease_id": 1,
            "default_lease_ttl_secs": 300,
            "items": {
              "1": {"id":1,"title":"existing","depends_on":[],"status":"ready","attempts":0,"max_attempts":3,"created_at":1,"updated_at":1}
            }
          }
        }"#,
    )
    .unwrap();
    assert!(matches!(
        Coordinator::open(dir.path()),
        Err(CoordinatorError::Dag(DagError::CorruptState(_)))
    ));
}

#[test]
fn parse_voice_rejects_negations_and_ordinary_speech() {
    let non_commands = [
        "",
        "   ",
        "don't retire agent atlas",
        "do not cancel task 1",
        "never mind",
        "what is the weather today",
        "open safari",
        "set volume to 50",
        "pause music",
        "add milk to my grocery list",
        "give me a second",
        "what is a paperclip",
        "please explain how dependency graphs work",
    ];
    for phrase in non_commands {
        assert_eq!(
            parse_voice_command(phrase),
            None,
            "unexpected match for: {phrase:?}"
        );
    }

    // Long dictation strings must also return None quickly.
    let dictation = "hello world ".repeat(80);
    assert_eq!(parse_voice_command(&dictation), None);
}

// ---------------------------------------------------------------------------
// 5. End-to-end voice coordination workflow integration test
// ---------------------------------------------------------------------------

#[test]
fn end_to_end_voice_coordination_lifecycle_with_persistence() {
    let dir = TempDir::new("e2e-voice");
    let mut coord = Coordinator::open(dir.path()).unwrap();

    // 1. Set global budget and hire two persistent agents by voice.
    let r = coord
        .handle_voice("set global budget to 10 dollars and 200k tokens", 1000)
        .unwrap();
    assert!(r.ok);

    let r = coord
        .handle_voice("hire agent Atlas as engineer with budget 2 dollars", 1001)
        .unwrap();
    assert!(r.ok);
    assert!(r.spoken.contains("Atlas"));
    assert!(r.card.is_some());

    let r = coord
        .handle_voice("hire agent Nova as reviewer with budget 5 dollars", 1002)
        .unwrap();
    assert!(r.ok);

    // 2. Build a 3-task DAG by voice: 1 -> 2 -> 3.
    let r = coord.handle_voice("add task design api", 1010).unwrap();
    assert!(r.ok && r.spoken.contains("task 1"));

    let r = coord
        .handle_voice("add high priority task implement api after task 1", 1011)
        .unwrap();
    assert!(r.ok && r.spoken.contains("task 2") && r.spoken.contains("waiting on task 1"));

    let r = coord
        .handle_voice("add task review api for reviewer depending on task 2", 1012)
        .unwrap();
    assert!(r.ok && r.spoken.contains("task 3"));

    // 3. Cycle rejection by voice.
    let cycle = coord.handle_voice("task 1 depends on task 3", 1013).unwrap();
    assert!(!cycle.ok);
    assert!(cycle.spoken.contains("cycle"));

    // 4. Atlas checks out task 1 by voice, spends 80% (soft warning), then hits 100% hard cap.
    let co1 = coord
        .handle_voice("have atlas check out task 1", 1020)
        .unwrap();
    assert!(co1.ok);
    assert!(co1.spoken.contains("task 1"));

    let s1 = coord.record_spend("atlas", 10_000, 160).unwrap();
    assert_eq!(s1.agent_status, BudgetStatus::SoftWarning);
    assert_eq!(s1.alerts.len(), 1);

    let done1 = coord
        .handle_voice("atlas finished task 1 with api spec ready", 1040)
        .unwrap();
    assert!(done1.ok);
    assert!(done1.spoken.contains("Unlocked task 2"));

    // Atlas hits 100% of its $2.00 cap.
    let s2 = coord.record_spend("atlas", 5_000, 40).unwrap();
    assert_eq!(s2.agent_status, BudgetStatus::HardCapped);

    // Next checkout for Atlas is blocked by budget hard cap!
    let blocked = coord
        .handle_voice("have atlas check out task 2", 1050)
        .unwrap();
    assert!(!blocked.ok);
    assert!(blocked.spoken.contains("hard cap"));

    // 5. User raises Atlas's budget by voice -> checkout immediately unblocked!
    let raised = coord
        .handle_voice("raise atlas's budget by 3 dollars", 1055)
        .unwrap();
    assert!(raised.ok);
    assert!(raised.spoken.contains("5 dollars"));

    let co2 = coord
        .handle_voice("have atlas check out task 2", 1060)
        .unwrap();
    assert!(co2.ok);

    // 6. Heartbeat by voice extends lease, then let it expire and reclaim by voice.
    let hb = coord
        .handle_voice("extend atlas's lease on task 2 by 2 minutes", 1100)
        .unwrap();
    assert!(hb.ok);
    assert!(hb.spoken.contains("120 seconds"));

    // Expire at 1100 + 120 = 1220.
    let reclaimed = coord.handle_voice("reclaim expired leases", 1220).unwrap();
    assert!(reclaimed.ok);
    assert!(reclaimed.spoken.contains("task 2"));

    // Atlas re-claims next task and completes it -> unlocks task 3 for Nova!
    let co2_again = coord
        .handle_voice("have atlas claim the next ready task", 1230)
        .unwrap();
    assert!(co2_again.ok && co2_again.spoken.contains("task 2"));

    let done2 = coord.handle_voice("complete task 2", 1260).unwrap();
    assert!(done2.ok && done2.spoken.contains("Unlocked task 3"));

    // Nova checks out task 3 (role-gated for Reviewer) and finishes it.
    let co3 = coord.handle_voice("let nova claim next task", 1270).unwrap();
    assert!(co3.ok && co3.spoken.contains("task 3"));

    let done3 = coord.handle_voice("mark task 3 done", 1300).unwrap();
    assert!(done3.ok);

    // 7. Reopen persisted coordinator from disk and verify spoken overview!
    drop(coord);
    let mut reloaded = Coordinator::open(dir.path()).unwrap();
    let overview = reloaded.handle_voice("paperclip status", 1310).unwrap();
    assert!(overview.ok);
    assert!(overview.spoken.contains("2 of 2 agents active"));
    assert!(overview.spoken.contains("3 completed"));
}

#[test]
fn voice_parser_handles_1000_mixed_utterances_cleanly() {
    let samples = [
        "hire agent atlas as engineer with budget $5",
        "raise atlas's budget by 3 dollars",
        "add high priority task run build after task 1",
        "have atlas check out the next ready task",
        "reclaim expired leases",
        "don't retire agent atlas",
        "what is the weather in san francisco",
        "paperclip status",
    ];
    let mut matched = 0usize;
    for i in 0..1000 {
        if parse_voice_command(samples[i % samples.len()]).is_some() {
            matched += 1;
        }
    }
    // 6 of 8 samples are valid commands -> 750 matches out of 1000.
    assert_eq!(matched, 750);
}

#[test]
fn paperclip_hijack_guards_reject_ordinary_english_and_team_status() {
    for ignored in [
        "team status",
        "how is the team doing",
        "I take two",
        "you take one",
        "let me take two",
        "they claim 5",
        "give Bob $5",
        "add $5 to my cart",
        "cap rent at $2000",
        "monthly budget",
    ] {
        assert_eq!(
            parse_voice_command(ignored),
            None,
            "paperclip must not hijack '{ignored}'"
        );
    }

    // "show the budget" resolves to global (None), NOT agent "the".
    assert_eq!(
        parse_voice_command("show the budget"),
        Some(PaperclipCommand::BudgetStatus { agent: None })
    );
}

#[test]
fn paperclip_natural_phrasing_agent_suffix_fillers_and_spoken_agent_budgets() {
    // assign/spin up/set up <role> agent with budget + trailing "and capabilities"
    assert_eq!(
        parse_voice_command("assign a researcher agent with a $5 budget"),
        Some(PaperclipCommand::CreateAgent {
            name: "researcher".into(),
            role: AgentRole::Researcher,
            capabilities: vec![],
            max_tokens: None,
            max_usd_cents: Some(500),
        })
    );
    assert_eq!(
        parse_voice_command(
            "spin up a researcher agent with a $5 budget and capabilities rust, search"
        ),
        Some(PaperclipCommand::CreateAgent {
            name: "researcher".into(),
            role: AgentRole::Researcher,
            capabilities: vec!["rust".into(), "search".into()],
            max_tokens: None,
            max_usd_cents: Some(500),
        })
    );
    // Do NOT steal "spin up a coding team" from Teams!
    assert_eq!(parse_voice_command("spin up a coding team"), None);

    // Comma-after-filler + check/tell me/see + "which tasks are blocked"
    assert_eq!(
        parse_voice_command("Okay, what tasks are blocked?"),
        Some(PaperclipCommand::ListTasks {
            filter: TaskFilter::Blocked,
        })
    );
    assert_eq!(
        parse_voice_command("Hey, show agent budgets"),
        Some(PaperclipCommand::BudgetStatus { agent: None })
    );
    assert_eq!(
        parse_voice_command("could you check what tasks are blocked"),
        Some(PaperclipCommand::ListTasks {
            filter: TaskFilter::Blocked,
        })
    );
    assert_eq!(
        parse_voice_command("tell me which tasks are blocked"),
        Some(PaperclipCommand::ListTasks {
            filter: TaskFilter::Blocked,
        })
    );

    // Trailing " agent" stripped across budget/checkout/assign/lifecycle
    assert_eq!(
        parse_voice_command("check budget for the researcher agent"),
        Some(PaperclipCommand::BudgetStatus {
            agent: Some("researcher".into()),
        })
    );
    assert_eq!(
        parse_voice_command("have the researcher agent check out the next task"),
        Some(PaperclipCommand::CheckoutTask {
            agent: "researcher".into(),
            task_id: None,
        })
    );
    assert_eq!(
        parse_voice_command("assign task 1 to the researcher agent"),
        Some(PaperclipCommand::AssignTask {
            task_id: 1,
            agent: Some("researcher".into()),
        })
    );
    assert_eq!(
        parse_voice_command("pause the researcher agent"),
        Some(PaperclipCommand::PauseAgent {
            agent: "researcher".into(),
        })
    );
    assert_eq!(
        parse_voice_command("resume the researcher agent"),
        Some(PaperclipCommand::ResumeAgent {
            agent: "researcher".into(),
        })
    );
    assert_eq!(
        parse_voice_command("retire the researcher agent"),
        Some(PaperclipCommand::RetireAgent {
            agent: "researcher".into(),
        })
    );

    // Bare "check out the next task" resolves to sole active agent, or prompts if ambiguous.
    let mut coord = Coordinator::in_memory();
    let r = coord
        .handle_voice("create a persistent researcher agent with a 5 dollar budget", 10)
        .unwrap();
    assert!(r.ok);

    // Spoken global budget status MUST include configured agent budgets!
    let budgets = coord.handle_voice("show agent budgets", 11).unwrap();
    assert!(budgets.ok);
    assert!(
        budgets.spoken.contains("Researcher") && budgets.spoken.contains("5 dollars"),
        "expected spoken budget summary to include Researcher's $5 budget, got: {}",
        budgets.spoken
    );

    coord.handle_voice("add task review crates", 12).unwrap();
    let co = coord
        .handle_voice("check out the next task for me", 13)
        .unwrap();
    assert!(
        co.ok && co.spoken.contains("Researcher") && co.spoken.contains("task 1"),
        "sole active agent checkout failed: {}",
        co.spoken
    );

    // With 2 active agents, bare checkout prompts cleanly.
    coord
        .handle_voice("create an engineer agent", 14)
        .unwrap();
    coord.handle_voice("add task write tests", 15).unwrap();
    let ambig = coord.handle_voice("check out the next task", 16).unwrap();
    assert!(!ambig.ok && ambig.spoken.contains("Which agent"));
}

#[test]
fn paperclip_secrets_empty_file_symlinks_and_zero_dag_ids() {
    let dir = TempDir::new("hardening");
    let state_file = dir.path().join("paperclip_state.json");

    // 0-byte file opens cleanly as default.
    fs::write(&state_file, b"").unwrap();
    let mut coord = Coordinator::open(dir.path()).unwrap();

    // Sensitive credentials rejected in register_agent / add_task and redacted in complete / fail.
    let secret = "sk-1234567890abcdef123456";
    assert!(
        coord
            .register_agent(
                &format!("bot api_key={secret}"),
                AgentRole::Engineer,
                vec![],
                BudgetLimit::unlimited(),
                10
            )
            .is_err()
    );
    coord
        .register_agent("atlas", AgentRole::Engineer, vec![], BudgetLimit::unlimited(), 11)
        .unwrap();
    assert!(
        coord
            .add_task(NewWorkItem::new(format!("deploy with api_key={secret}")), 12)
            .is_err()
    );
    let t1 = coord.add_task(NewWorkItem::new("safe task 1"), 13).unwrap();
    let co1 = coord.checkout("atlas", t1.id, None, 14).unwrap();
    coord
        .complete("atlas", t1.id, co1.lease.lease_id, format!("token={secret}"), 15)
        .unwrap();
    let t2 = coord.add_task(NewWorkItem::new("safe task 2"), 16).unwrap();
    let co2 = coord.checkout("atlas", t2.id, None, 17).unwrap();
    coord
        .fail("atlas", t2.id, co2.lease.lease_id, format!("bearer {secret}"), false, 18)
        .unwrap();
    let disk = fs::read_to_string(&state_file).unwrap();
    assert!(!disk.contains(secret));

    // WorkDag::validate rejects next_item_id == 0 and next_lease_id == 0 even when empty.
    fs::write(
        &state_file,
        r#"{"schema_version":1,"agents":{},"budgets":{"global":{"limit":{},"usage":{"tokens":0,"usd_cents":0,"calls":0}},"agents":{}},"dag":{"next_item_id":0,"next_lease_id":1,"default_lease_ttl_secs":300,"items":{}}}"#,
    )
    .unwrap();
    assert!(matches!(
        Coordinator::open(dir.path()),
        Err(CoordinatorError::Dag(DagError::CorruptState(_)))
    ));
    fs::write(
        &state_file,
        r#"{"schema_version":1,"agents":{},"budgets":{"global":{"limit":{},"usage":{"tokens":0,"usd_cents":0,"calls":0}},"agents":{}},"dag":{"next_item_id":1,"next_lease_id":0,"default_lease_ttl_secs":300,"items":{}}}"#,
    )
    .unwrap();
    assert!(matches!(
        Coordinator::open(dir.path()),
        Err(CoordinatorError::Dag(DagError::CorruptState(_)))
    ));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_dir = TempDir::new("symlink");
        let target = sym_dir.path().join("other.json");
        fs::write(&target, b"{}").unwrap();
        let link = sym_dir.path().join("paperclip_state.json");
        symlink(&target, &link).unwrap();
        assert!(Coordinator::open(sym_dir.path()).is_err());
        fs::remove_file(&link).unwrap();
        let c = Coordinator::open(sym_dir.path()).unwrap();
        symlink(&target, &link).unwrap();
        assert!(c.save().is_err());
    }
}
