//! Synthetic chat paths through real context, memory adapter and provider router.
use std::sync::Arc;

use burnos::continuity::{
    context::{BoundedLocalContextWindow, InMemoryContextPersistence, StrictContextPrivacyGuard},
    mnemosyne::{BurnosMnemosyneAdapter, MnemosyneAdapterConfig, SyntheticMnemosyneTransport},
    orchestrator::ContinuityError,
    orchestrator::*,
    provider::*,
    *,
};

const PLATFORMS: [PlatformProfile; 2] = [PlatformProfile::MacOs, PlatformProfile::Windows];
type Engine = ContinuityOrchestrator<
    BoundedLocalContextWindow,
    BurnosMnemosyneAdapter<SyntheticMnemosyneTransport>,
    ContinuityProviderRouter,
    StrictContextPrivacyGuard,
    WhitespaceTokenEstimator,
>;

struct Rig {
    engine: Engine,
    store: InMemoryContextPersistence,
    clock: Arc<VirtualClock>,
    local: MockProviderHandle,
}

impl Rig {
    fn new(platform: PlatformProfile) -> Self {
        let clock = Arc::new(VirtualClock::from_secs(1_800_000_000));
        let mut router = ContinuityProviderRouter::default()
            .with_sleeper(Box::new(VirtualClockSleeper::new(clock.clone())));
        let (provider, local) = ScriptedMockProvider::with_handle(ProviderId::LocalBundled);
        router.register_provider(Box::new(provider.with_platforms(&[platform])));
        let engine = ContinuityOrchestrator::new(
            platform,
            BoundedLocalContextWindow::new(ConversationId::new(71).unwrap(), ContextMode::Standard),
            BurnosMnemosyneAdapter::with_config(
                SyntheticMnemosyneTransport::new(),
                MnemosyneAdapterConfig::for_platform(platform),
            ),
            router,
            StrictContextPrivacyGuard,
            WhitespaceTokenEstimator,
        );
        Self {
            engine,
            store: InMemoryContextPersistence::with_platform(platform),
            clock,
            local,
        }
    }

    fn route(&self, provider: ProviderId, grant: Option<SessionGrantId>) -> ProviderRoute {
        ProviderRoute {
            provider,
            grant,
            model_id: "fixture-chat".into(),
            role: ModelRole::Chat,
            platform: self.engine.platform,
        }
    }

    fn local_chat(&mut self, text: &str) -> ChatOutcome {
        self.engine
            .chat(
                self.route(ProviderId::LocalBundled, None),
                text,
                ChatScope::Local,
                self.clock.as_ref(),
                &mut self.store,
            )
            .unwrap()
    }
}

#[test]
fn compacted_history_and_memory_survive_a_fresh_engine() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let cid = rig
            .engine
            .memory
            .transport_mut()
            .seed_user_statement("My telescope is named Comet.", "2026-01-01T12:00:00Z");
        for i in 0..19 {
            rig.local_chat(&format!("My workshop shelf is number {i}."));
        }
        assert_eq!(rig.engine.context.all_turns().len(), 16);
        assert_eq!(rig.engine.context.evicted_archive_count(), 3);
        rig.engine
            .context
            .compact(Some("workshop"), &WhitespaceTokenEstimator)
            .unwrap();
        let answer = rig.local_chat("What is my telescope called?");
        assert_eq!(answer.recall, Recall::Hits(1));
        let calls = rig.local.calls();
        let last = calls.last().unwrap();
        assert_eq!(last.turn_ids, [TurnId(18), TurnId(19)]);
        assert!(last.recap_count > 0);
        assert_eq!(last.memory_cids, std::slice::from_ref(&cid));
        let snapshot = rig
            .store
            .load_snapshot(rig.engine.context.conversation_id())
            .unwrap()
            .unwrap();
        assert!(
            snapshot
                .payload
                .starts_with(format!("BURNOS-CTX-SNAPSHOT v1{}", os.line_ending()).as_bytes())
        );
        let mut fresh = Rig::new(os);
        fresh.engine.memory = rig.engine.memory;
        fresh.store = rig.store;
        assert!(fresh.engine.restore_chat(&fresh.store).unwrap());
        assert!(
            fresh
                .engine
                .context
                .all_turns()
                .iter()
                .all(|t| !t.this_launch)
        );
        assert_eq!(
            fresh
                .engine
                .context
                .get_turn(answer.turn)
                .unwrap()
                .source_cids,
            [cid]
        );
        assert_eq!(fresh.engine.context.focus_topic(), Some("workshop"));
        let next = fresh.local_chat("Continue from there.");
        assert_eq!(next.turn, TurnId(21));
        assert!(fresh.local.calls()[0].turn_ids.contains(&answer.turn));
    }
}

impl Rig {
    fn register(&mut self, id: ProviderId) -> MockProviderHandle {
        let (provider, handle) = ScriptedMockProvider::with_handle(id);
        self.engine
            .router
            .register_provider(Box::new(provider.with_platforms(&[self.engine.platform])));
        handle
    }
}

#[test]
fn a_local_request_cannot_be_upgraded_by_a_stale_fallback_chain() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let cloud = rig.register(ProviderId::HostedOpenAi);
        rig.local.set_default(MockBehavior::fail(
            ProviderErrorKind::HardOutage,
            "bad gateway",
        ));
        let old = rig.route(ProviderId::HostedOpenAi, Some(SessionGrantId(1)));
        rig.engine
            .router
            .set_fallback_policy(FallbackPolicy::ApprovedChain(vec![old]));
        let result = rig.engine.chat(
            rig.route(ProviderId::LocalBundled, None),
            "Local-only request",
            ChatScope::Local,
            rig.clock.as_ref(),
            &mut rig.store,
        );
        assert_eq!(cloud.call_count(), 0);
        assert!(result.is_err());
        assert_eq!(rig.engine.context.active_turn_count(), 0);
        assert_eq!(rig.store.save_count(), 0);
    }
}

impl Rig {
    fn ask(
        &mut self,
        route: ProviderRoute,
        text: &str,
        scope: ChatScope,
    ) -> Result<ChatOutcome, ContinuityError> {
        self.engine
            .chat(route, text, scope, self.clock.as_ref(), &mut self.store)
    }
}

#[test]
fn grant_is_bound_to_the_route_and_local_fallback_never_inherits_it() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let cloud = rig.register(ProviderId::HostedOpenAi);
        let other = rig.register(ProviderId::HostedOpenRouter);
        let local = rig.route(ProviderId::LocalBundled, None);
        let g = SessionGrantId(12);
        let route = rig.route(ProviderId::HostedOpenAi, Some(g));
        let id = rig
            .engine
            .memory
            .transport_mut()
            .seed_user_statement("My canoe is yellow.", "fixture");
        let turn = rig.local_chat("Describe my canoe");
        assert_eq!(
            rig.engine.context.get_turn(turn.turn).unwrap().source_cids,
            [id]
        );
        rig.engine.memory.transport_mut().clear_request_log();
        let private = rig
            .ask(
                local.clone(),
                "The workshop label is saffron",
                ChatScope::LocalOnly,
            )
            .unwrap();
        assert_eq!(private.recall, Recall::Skipped);
        assert_eq!(
            rig.engine
                .context
                .get_turn(private.turn)
                .unwrap()
                .privacy
                .level,
            PrivacyLevel::LocalOnly
        );
        assert!(
            rig.ask(route.clone(), "never send", ChatScope::LocalOnly)
                .is_err()
        );
        assert!(
            rig.ask(
                route.clone(),
                "never send",
                ChatScope::Hosted(SessionGrantId(4))
            )
            .is_err()
        );
        let first = rig
            .ask(route.clone(), "Public question", ChatScope::Hosted(g))
            .unwrap();
        let wrong = rig.route(ProviderId::HostedOpenRouter, Some(g));
        assert!(
            rig.ask(wrong, "wrong account", ChatScope::Hosted(g))
                .is_err()
        );
        assert_eq!(other.call_count(), 0);
        cloud.enqueue(MockBehavior::fail(ProviderErrorKind::HardOutage, "offline"));
        rig.engine
            .router
            .set_fallback_policy(FallbackPolicy::ExplicitLocalFallback { local_route: local });
        let fallback = rig
            .ask(route.clone(), "Try again locally", ChatScope::Hosted(g))
            .unwrap();
        assert_eq!(fallback.reply.provider, ProviderId::LocalBundled);
        assert_eq!(
            rig.engine
                .context
                .get_turn(fallback.turn)
                .unwrap()
                .hosted_grant,
            None
        );
        rig.ask(route.clone(), "Next public question", ChatScope::Hosted(g))
            .unwrap();
        let calls = cloud.calls();
        assert_eq!(calls.len(), 3);
        assert!(calls[0].turn_ids.is_empty());
        for call in &calls[1..] {
            assert_eq!(call.turn_ids, [first.turn]);
            assert!(call.memory_cids.is_empty());
            assert_eq!(call.recap_count, 0);
        }
        let g2 = SessionGrantId(13);
        rig.ask(
            rig.route(ProviderId::HostedOpenRouter, Some(g2)),
            "Another session",
            ChatScope::Hosted(g2),
        )
        .unwrap();
        assert!(other.calls()[0].turn_ids.is_empty());
        assert!(rig.ask(route, "replay", ChatScope::Hosted(g)).is_err());
        assert!(rig.engine.memory.transport().request_log().is_empty());
        rig.engine.restore_chat(&rig.store).unwrap();
        assert!(rig.engine.router.is_grant_revoked(g2));
        assert!(
            rig.engine
                .context
                .all_turns()
                .iter()
                .all(|t| t.hosted_grant.is_none())
        );
    }
}

#[test]
fn simultaneous_outage_retries_once_per_marker_even_if_ack_checkpoint_is_lost() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let standby_id = ProviderId::LocalCustom("backup".into());
        let standby = rig.register(standby_id.clone());
        rig.engine
            .router
            .set_fallback_policy(FallbackPolicy::ExplicitLocalFallback {
                local_route: rig.route(standby_id.clone(), None),
            });
        let first = rig.local_chat("My project is a sundial.");
        assert!(first.queued);
        assert_eq!(rig.flush().delivered, 1);
        rig.local.set_default(MockBehavior::fail(
            ProviderErrorKind::TransientTimeout,
            "provider unavailable",
        ));
        rig.engine
            .memory
            .transport_mut()
            .set_persistent_outage(Some(MemoryError::Unavailable("offline".into())));
        let before = rig.clock.now_millis();
        let turn = rig.local_chat("How do I check the sundial?");
        assert_eq!(turn.recall, Recall::Unavailable);
        assert!(
            matches!(turn.reply.degraded,DegradedState::FallenBack { ref to,.. } if to==&standby_id)
        );
        assert_eq!(rig.clock.now_millis() - before, 750);
        assert_eq!(rig.local.call_count(), 4);
        assert_eq!(standby.call_count(), 1);
        assert_eq!(standby.calls()[0].turn_ids, [first.turn]);
        assert!(matches!(
            rig.engine
                .router
                .circuit_state(&ProviderId::LocalBundled, rig.clock.as_ref()),
            CircuitState::Open { .. }
        ));
        assert_eq!(rig.flush().waiting, 1);
        let pending = rig.engine.context.pending_observations();
        assert_eq!(pending[0].1.attempts, 1);
        assert_eq!(pending[0].1.said_at_secs, before / 1_000);
        assert_eq!(rig.flush().attempted, 0);
        rig.engine.restore_chat(&rig.store).unwrap();
        assert_eq!(rig.engine.context.pending_observations(), pending);
        rig.clock.advance_secs(2);
        assert_eq!(rig.flush().waiting, 1);
        assert_eq!(rig.engine.context.pending_observations()[0].1.attempts, 2);
        rig.clock.advance_secs(5);
        rig.engine
            .memory
            .transport_mut()
            .set_persistent_outage(None);
        rig.store
            .fail_next_save("synthetic interrupted acknowledgment");
        assert_eq!(
            rig.engine.flush(rig.clock.as_ref(), &mut rig.store),
            Err(ContinuityError::Persistence)
        );
        rig.engine.restore_chat(&rig.store).unwrap();
        assert_eq!(rig.flush().delivered, 1);
        assert_eq!(rig.flush().waiting, 0);
        assert_eq!(rig.engine.memory.transport().observed_count(), 2);
        let sends: Vec<_> = rig
            .engine
            .memory
            .transport()
            .request_log()
            .iter()
            .filter_map(|req| match req {
                MnemosyneRequest::ObserveTurn {
                    observation_id,
                    mentioned_at_utc,
                    user_text,
                    ..
                } if user_text.contains("check") => Some((observation_id, mentioned_at_utc)),
                _ => None,
            })
            .collect();
        assert!(sends.len() >= 2 && sends.iter().all(|s| s == &sends[0]));
        assert_eq!(sends[0].0, &pending[0].1.observation_id);
        rig.clock.advance_secs(31);
        rig.local.set_default(MockBehavior::reply("Back online."));
        let recovered = rig.local_chat("Describe the sundial");
        assert!(matches!(recovered.recall, Recall::Hits(_)));
        assert_eq!(recovered.reply.degraded, DegradedState::Healthy);
        assert_eq!(
            rig.engine
                .router
                .circuit_state(&ProviderId::LocalBundled, rig.clock.as_ref()),
            CircuitState::Closed
        );
    }
}

impl Rig {
    fn flush(&mut self) -> DeliveryReport {
        self.engine
            .flush(self.clock.as_ref(), &mut self.store)
            .unwrap()
    }
}

impl Rig {
    fn correct(&mut self, action: CorrectionAction) -> Result<CorrectionReceipt, ContinuityError> {
        self.engine
            .correct(action, self.clock.as_ref(), &mut self.store)
    }
}

#[test]
fn approved_revision_and_system_redaction_retire_context_and_pending_evidence() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let old = "My compass is copper.";
        let new = "My compass is jade.";
        let keep = rig.local_chat("The workshop door is open.");
        let unlinked = rig.local_chat(old);
        let cid = rig
            .engine
            .memory
            .save_explicit(old, rig.engine.context.conversation_id(), &rig.engine.guard)
            .unwrap();
        rig.local.enqueue(MockBehavior::reply("Copper."));
        let answer = rig.local_chat("Describe the compass");
        rig.local.enqueue(MockBehavior::reply("It was copper."));
        let follow = rig.local_chat("Repeat that");
        rig.engine
            .context
            .compact(Some("compass"), &rig.engine.estimator)
            .unwrap();
        let action = CorrectionAction::Supersede {
            prior_cid: cid.clone(),
            expected_text: old.into(),
            replacement_text: new.into(),
        };
        let receipt = rig.correct(action).unwrap();
        let updated = receipt.replacement_cid.unwrap();
        assert!(receipt.verified && !rig.engine.memory.transport().has_active_cid(&cid));
        assert!(rig.engine.memory.transport().has_active_cid(&updated));
        for id in [unlinked.turn, answer.turn, follow.turn] {
            let turn = rig.engine.context.get_turn(id).unwrap();
            assert!(!turn.status.is_active(), "stale turn {id:?}");
            assert!(turn.pending_observation.is_none());
        }
        assert_eq!(rig.engine.context.pending_observations().len(), 1);
        assert_eq!(rig.engine.context.pending_observations()[0].0, keep.turn);
        rig.engine.restore_chat(&rig.store).unwrap();
        rig.local.enqueue(MockBehavior::reply("It is jade."));
        let current = rig.local_chat("What about my compass?");
        let calls = rig.local.calls();
        let last = calls.last().unwrap();
        assert_eq!(last.turn_ids, [keep.turn]);
        assert_eq!(last.memory_cids, std::slice::from_ref(&updated));
        assert_eq!(last.recap_count, 0);
        let receipt = rig
            .correct(CorrectionAction::Redact {
                cid: updated.clone(),
                reason: "privacy review".into(),
            })
            .unwrap();
        assert!(receipt.privacy_redaction && receipt.verified);
        assert!(!rig.engine.memory.transport().has_active_cid(&updated));
        rig.engine.restore_chat(&rig.store).unwrap();
        let redacted = rig.engine.context.get_turn(current.turn).unwrap();
        assert_eq!(redacted.privacy.level, PrivacyLevel::SensitiveBlocked);
        assert!(!redacted.assistant_text.contains("jade"));
        assert_eq!(rig.flush().delivered, 1);
        assert!(
            rig.engine
                .memory
                .transport()
                .request_log()
                .iter()
                .all(|r| match r {
                    MnemosyneRequest::ObserveTurn { user_text, .. } =>
                        user_text.contains("workshop"),
                    _ => true,
                })
        );
    }
}

#[test]
fn partial_forget_cannot_be_acknowledged_or_replayed_after_restart() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let value = "My kite has blue stripes.";
        let cid = rig
            .engine
            .memory
            .transport_mut()
            .seed_user_statement(value, "fixture");
        rig.local_chat("What about my kite?");
        rig.engine
            .memory
            .transport_mut()
            .seed_preference(value, cid.clone(), "fixture");
        rig.engine
            .memory
            .transport_mut()
            .set_hold_stale_preferences(true);
        let action = CorrectionAction::ForgetOne {
            cid: cid.clone(),
            expected_text: value.into(),
        };
        assert!(rig.correct(action).is_err());
        assert!(!rig.engine.memory.transport().has_active_cid(&cid));
        assert!(
            rig.engine
                .flush(rig.clock.as_ref(), &mut rig.store)
                .is_err()
        );
        let mut fresh = Rig::new(os);
        fresh.store = rig.store;
        assert!(fresh.engine.restore_chat(&fresh.store).is_err());
        assert!(
            fresh
                .ask(
                    fresh.route(ProviderId::LocalBundled, None),
                    "Repeat it",
                    ChatScope::Local
                )
                .is_err()
        );
        assert_eq!(fresh.local.call_count(), 0);
        assert_eq!(rig.engine.memory.transport().observed_count(), 0);
    }
}

#[test]
fn topic_review_is_private_change_bound_and_clears_already_superseded_text() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let old = "My cabin is near the ridge.";
        let cid = rig
            .engine
            .memory
            .transport_mut()
            .seed_user_statement(old, "fixture");
        let blocked = CorrectionAction::ForgetMatching {
            query: "my password is fictional".into(),
            confirm_token: "0".repeat(64),
            expected_count: 0,
        };
        assert_eq!(rig.correct(blocked), Err(ContinuityError::Policy));
        assert!(rig.engine.memory.transport().request_log().is_empty());
        rig.local_chat(old);
        rig.correct(CorrectionAction::Supersede {
            prior_cid: cid,
            expected_text: old.into(),
            replacement_text: "My cabin is by the stream.".into(),
        })
        .unwrap();
        rig.local_chat("Tell me about the cabin.");
        let preview = rig
            .engine
            .memory
            .preview_forget_matching("cabin", &rig.engine.guard)
            .unwrap();
        let approved = CorrectionAction::ForgetMatching {
            query: preview.query,
            confirm_token: preview.confirm_token,
            expected_count: preview.count,
        };
        let mut wrong = approved.clone();
        if let CorrectionAction::ForgetMatching { expected_count, .. } = &mut wrong {
            *expected_count += 1;
        }
        assert!(rig.correct(wrong).is_err());
        assert!(
            !rig.engine
                .memory
                .transport()
                .request_log()
                .iter()
                .any(|r| matches!(r, MnemosyneRequest::ForgetMatching { dry_run: false, .. }))
        );
        assert!(rig.correct(approved).unwrap().verified);
        rig.engine.restore_chat(&rig.store).unwrap();
        assert_eq!(rig.engine.context.active_turn_count(), 0);
        let snapshot = rig
            .store
            .load_snapshot(rig.engine.context.conversation_id())
            .unwrap()
            .unwrap();
        assert!(
            !String::from_utf8(snapshot.payload)
                .unwrap()
                .contains("cabin")
        );
        assert_eq!(rig.flush().attempted, 0);
    }
}

#[test]
fn hidden_sensitive_text_is_blocked_before_lookup_dispatch_or_capture() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let cloud = rig.register(ProviderId::HostedOpenAi);
        let local = rig.route(ProviderId::LocalBundled, None);
        let grant = SessionGrantId(53);
        let hosted = rig.route(ProviderId::HostedOpenAi, Some(grant));
        for text in [
            "Example\x1b]0;my password is fictional\x07",
            "my pass\u{200b}word is fictional",
        ] {
            assert_eq!(
                rig.ask(local.clone(), text, ChatScope::Local).unwrap_err(),
                ContinuityError::Policy
            );
            assert_eq!(
                rig.ask(hosted.clone(), text, ChatScope::Hosted(grant))
                    .unwrap_err(),
                ContinuityError::Policy
            );
        }
        assert_eq!(cloud.call_count(), 0);
        assert_eq!(rig.local.call_count(), 0);
        assert!(rig.engine.memory.transport().request_log().is_empty());
        rig.local.enqueue(MockBehavior::reply(
            "result\x1b]0;my password is fictional\x07",
        ));
        assert_eq!(
            rig.ask(local, "Public request", ChatScope::Local)
                .unwrap_err(),
            ContinuityError::Provider(ProviderErrorKind::PrivacyBlocked)
        );
        assert_eq!(rig.store.save_count(), 0);
        assert_eq!(rig.flush().attempted, 0);
        // Preserve benign Unicode and newline conventions rather than rejecting all formatting.
        assert!(
            rig.local_chat("The map\r\nshows a family 👩\u{200d}👧.")
                .queued
        );
    }
}

#[test]
fn a_private_turn_cannot_flow_into_a_recordable_reply_or_recap() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let local = rig.route(ProviderId::LocalBundled, None);
        let private = rig
            .ask(
                local.clone(),
                "My workshop pass is violet.",
                ChatScope::LocalOnly,
            )
            .unwrap();
        assert!(!private.queued);
        rig.local_chat("Public question one");
        assert!(!rig.local.calls()[1].turn_ids.contains(&private.turn));
        rig.local_chat("Public question two");
        rig.engine
            .context
            .compact(Some("workshop"), &rig.engine.estimator)
            .unwrap();
        rig.local_chat("Any updates?");
        assert_eq!(rig.local.calls().last().unwrap().recap_count, 0);
        assert_eq!(rig.flush().delivered, 3);
        assert!(!format!("{:?}", rig.engine.memory.transport().request_log()).contains("violet"));
        let before = rig.engine.context.clone();
        let requests = rig.engine.memory.transport().request_log().len();
        let secret = "my password is fictional-only";
        assert_eq!(
            rig.ask(local.clone(), secret, ChatScope::Local)
                .unwrap_err(),
            ContinuityError::Policy
        );
        assert_eq!(rig.engine.memory.transport().request_log().len(), requests);
        rig.local.enqueue(MockBehavior::reply(secret));
        assert_eq!(
            rig.ask(local, "Please reply", ChatScope::Local)
                .unwrap_err(),
            ContinuityError::Provider(ProviderErrorKind::PrivacyBlocked)
        );
        assert_eq!(rig.engine.context, before);
        assert_eq!(rig.flush().attempted, 0);
    }
}

#[test]
fn recall_abstains_when_the_prompt_leaves_no_room_for_evidence() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        rig.engine.context.set_mode(ContextMode::Short);
        rig.engine
            .memory
            .transport_mut()
            .seed_user_statement("The harbor is west.", "fixture");
        let budget = rig.engine.context.budget();
        let query = format!(
            "harbor {}",
            "a ".repeat(budget.token_ceiling - budget.reserved_reply_tokens - 1)
        );
        let answer = rig.local_chat(&query);
        assert!(rig.local.calls()[0].memory_cids.is_empty());
        assert_eq!(answer.recall, Recall::Abstained);
        assert!(
            rig.engine
                .context
                .get_turn(answer.turn)
                .unwrap()
                .source_cids
                .is_empty()
        );
    }
}

#[test]
fn total_budget_counts_current_utterance_before_any_io() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        rig.engine.context.set_mode(ContextMode::Short);
        let local = rig.route(ProviderId::LocalBundled, None);
        let request = "fiction ".repeat(800);
        assert!(rig.ask(local, &request, ChatScope::Local).is_err());
        assert_eq!(rig.local.call_count(), 0);
        assert!(rig.engine.memory.transport().request_log().is_empty());
        rig.local_chat(&"map ".repeat(310));
        rig.local_chat(&"arc ".repeat(315));
        rig.local_chat(&"ray ".repeat(310));
        assert_eq!(rig.local.calls()[2].turn_ids, [TurnId(2)]);
    }
}

#[test]
fn pause_hides_already_delivered_evidence_but_allows_a_fresh_private_conversation() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        rig.engine
            .memory
            .transport_mut()
            .seed_user_statement("My kayak is green.", "fixture");
        let prior = rig.local_chat("Describe my kayak");
        assert_eq!(prior.recall, Recall::Hits(1));
        assert_eq!(rig.flush().delivered, 1);
        rig.engine
            .set_memory_mode(MemoryMode::Paused, &mut rig.store)
            .unwrap();
        rig.engine.memory.transport_mut().clear_request_log();
        let private = rig.local_chat("My offline topic is the garden.");
        assert!(rig.local.calls().last().unwrap().turn_ids.is_empty());
        let follow = rig.local_chat("What was the topic?");
        assert_eq!(rig.local.calls().last().unwrap().turn_ids, [private.turn]);
        assert!(!private.queued && !follow.queued);
        assert!(rig.engine.memory.transport().request_log().is_empty());
        rig.engine
            .set_memory_mode(MemoryMode::ExplicitOnly, &mut rig.store)
            .unwrap();
        rig.local_chat("New request");
        let calls = rig.local.calls();
        let last = calls.last().unwrap();
        assert!(!last.turn_ids.contains(&private.turn));
        assert!(!last.turn_ids.contains(&follow.turn));
    }
}

#[test]
fn pausing_and_opt_out_revoke_queued_delivery_without_backfill() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let waiting = rig.local_chat("A waiting phrase.");
        assert!(waiting.queued);
        rig.engine
            .set_memory_mode(MemoryMode::Paused, &mut rig.store)
            .unwrap();
        rig.engine.memory.transport_mut().clear_request_log();
        let held = rig.local_chat("Private while paused");
        assert_eq!(held.recall, Recall::Skipped);
        assert!(!held.queued);
        rig.engine.restore_chat(&rig.store).unwrap();
        assert_eq!(rig.flush().attempted, 0);
        assert!(rig.engine.memory.transport().request_log().is_empty());
        rig.engine
            .set_memory_mode(MemoryMode::ExplicitOnly, &mut rig.store)
            .unwrap();
        let explicit = rig.local_chat("No automatic recording please");
        assert!(!explicit.queued);
        assert_eq!(explicit.recall, Recall::Abstained);
        assert!(
            !rig.local
                .calls()
                .last()
                .unwrap()
                .turn_ids
                .contains(&held.turn)
        );
        rig.engine
            .set_memory_mode(MemoryMode::Automatic, &mut rig.store)
            .unwrap();
        assert_eq!(rig.flush().attempted, 0);
        let fresh = rig.local_chat("New statement");
        assert!(fresh.queued);
        let ids = &rig.local.calls().last().unwrap().turn_ids.clone();
        assert!(
            !ids.contains(&explicit.turn)
                && !ids.contains(&held.turn)
                && !ids.contains(&waiting.turn)
        );
        assert_eq!(rig.flush().delivered, 1);
        assert_eq!(rig.engine.memory.transport().observed_count(), 1);
    }
}

#[test]
fn corrupt_miskeyed_or_rebound_snapshot_never_replaces_the_window() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let saved = rig.local_chat("Test the window");
        let before = rig.engine.context.clone();
        let id = before.conversation_id();
        assert!(rig.store.corrupt_stored_payload_byte(id, 1));
        assert!(rig.engine.restore_chat(&rig.store).is_err());
        let other = ConversationId::new(72).unwrap();
        let wrong = BoundedLocalContextWindow::new(other, ContextMode::Standard);
        rig.store
            .save_snapshot(id, &wrong.snapshot(os).unwrap())
            .unwrap();
        assert_eq!(
            rig.engine.restore_chat(&rig.store),
            Err(ContinuityError::Policy)
        );
        let mut foreign = before.clone();
        let mut pending = foreign.pending_observations().remove(0).1;
        pending.observation_id = ObservationId::for_turn(other, saved.turn, 1);
        foreign
            .set_pending_observation(saved.turn, Some(pending))
            .unwrap();
        foreign.persist_to(&mut rig.store, os).unwrap();
        assert_eq!(
            rig.engine.restore_chat(&rig.store),
            Err(ContinuityError::Policy)
        );
        assert_eq!(rig.engine.context, before);
        assert_eq!(rig.engine.memory.transport().observed_count(), 0);
    }
}

#[test]
fn offline_local_fallback_keeps_context_without_backfilling_it_after_reconnect() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        rig.engine
            .memory
            .transport_mut()
            .set_handshake_error(Some(MemoryError::Unavailable(
                "synthetic cold start".into(),
            )));
        let first = rig.local_chat("My project is a sundial.");
        assert_eq!(first.recall, Recall::Unavailable);
        assert!(!first.queued);
        let mut fresh = Rig::new(os);
        fresh.store = rig.store;
        fresh.engine.memory = rig.engine.memory;
        assert!(fresh.engine.restore_chat(&fresh.store).unwrap());
        let backup = ProviderId::LocalCustom("standby".into());
        let standby = fresh.register(backup.clone());
        fresh
            .engine
            .router
            .set_fallback_policy(FallbackPolicy::ExplicitLocalFallback {
                local_route: fresh.route(backup, None),
            });
        fresh
            .local
            .enqueue(MockBehavior::fail(ProviderErrorKind::HardOutage, "offline"));
        let second = fresh.local_chat("What was my project?");
        assert!(!second.queued);
        assert_eq!(standby.calls()[0].turn_ids, [first.turn]);
        assert!(fresh.engine.memory.transport().request_log().is_empty());
        fresh
            .engine
            .memory
            .transport_mut()
            .set_handshake_error(None);
        assert_eq!(fresh.flush().attempted, 0);
        let third = fresh.local_chat("Start the public part");
        assert!(third.queued);
        assert!(fresh.local.calls().last().unwrap().turn_ids.is_empty());
        assert!(
            standby
                .calls()
                .iter()
                .skip(1)
                .all(|c| c.turn_ids.is_empty())
        );
        assert_eq!(fresh.flush().delivered, 1);
        assert_eq!(fresh.engine.memory.transport().observed_count(), 1);
    }
}

#[test]
fn invalid_handshake_and_hostile_or_abstained_results_are_not_evidence() {
    use burnos::continuity::mnemosyne::TransportFault;
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let transport = rig.engine.memory.transport_mut();
        transport.set_handshake_error(Some(MemoryError::VersionMismatch {
            expected: "pinned".into(),
            actual: "unknown".into(),
        }));
        let offline = rig.local_chat("Where is the harbor?");
        assert_eq!(offline.recall, Recall::Unavailable);
        assert!(!offline.queued);
        assert!(rig.engine.memory.transport().request_log().is_empty());
        let transport = rig.engine.memory.transport_mut();
        transport.set_handshake_error(None);
        let cid = SyntheticMnemosyneTransport::deterministic_cid("adversarial row");
        let mut row = MemoryRecord {
            cid: cid.clone(),
            text: "private neighbor".into(),
            created_at: "fixture".into(),
            origin: MemoryOrigin::UserStatement,
            trust_tier: 0,
            sensitivity: 0,
            tenant_id: "burnos".into(),
            user_id: "other".into(),
            branch: "main".into(),
            provenance: vec![cid],
        };
        let neighbor = row.clone();
        row.user_id = "owner".into();
        row.text = "my password is synthetic".into();
        transport.push_fault(TransportFault::InjectSearchRecords(vec![neighbor, row]));
        assert_eq!(rig.local_chat("Find the harbor").recall, Recall::Abstained);
        let transport = rig.engine.memory.transport_mut();
        transport.seed_user_statement("The harbor is west.", "fixture");
        transport.push_fault(TransportFault::AbstainedWithCandidateHits);
        assert_eq!(rig.local_chat("Which harbor?").recall, Recall::Abstained);
        assert!(rig.local.calls().iter().all(|c| c.memory_cids.is_empty()));
        assert!(
            rig.engine
                .context
                .all_turns()
                .iter()
                .all(|t| t.source_cids.is_empty())
        );
    }
}

#[test]
fn no_phantom_observation_after_store_failure_provider_failure_or_expiry() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let local = rig.route(ProviderId::LocalBundled, None);
        rig.store.fail_next_save("synthetic no space");
        assert_eq!(
            rig.ask(local.clone(), "First", ChatScope::Local)
                .unwrap_err(),
            ContinuityError::Persistence
        );
        rig.engine
            .memory
            .transport_mut()
            .set_persistent_outage(Some(MemoryError::QueueFull));
        rig.local
            .enqueue(MockBehavior::fail(ProviderErrorKind::HardOutage, "offline"));
        assert_eq!(
            rig.ask(local, "Second", ChatScope::Local).unwrap_err(),
            ContinuityError::Provider(ProviderErrorKind::HardOutage)
        );
        assert_eq!(rig.engine.context.active_turn_count(), 0);
        assert_eq!(rig.flush().attempted, 0);
        let third = rig.local_chat("Third");
        assert!(third.queued);
        rig.clock.advance_secs(86_401);
        rig.engine
            .memory
            .transport_mut()
            .set_persistent_outage(None);
        let report = rig.flush();
        assert_eq!(
            (report.attempted, report.delivered, report.waiting),
            (1, 0, 0)
        );
        rig.engine.restore_chat(&rig.store).unwrap();
        assert_eq!(rig.flush().attempted, 0);
        assert!(
            !rig.engine
                .memory
                .transport()
                .request_log()
                .iter()
                .any(|r| matches!(r, MnemosyneRequest::ObserveTurn { .. }))
        );
    }
}

#[test]
fn forget_one_removes_transcript_variants_but_never_writes_after_failed_checkpoint() {
    for os in PLATFORMS {
        let mut rig = Rig::new(os);
        let keep = rig.local_chat("That garden is blue.");
        let copy = rig.local_chat("My garden is Blue!");
        let selected = "my garden is blue";
        let cid = rig
            .engine
            .memory
            .transport_mut()
            .seed_user_statement(selected, "fixture");
        let action = CorrectionAction::ForgetOne {
            cid: cid.clone(),
            expected_text: selected.into(),
        };
        rig.store.fail_next_save("synthetic fence failure");
        assert_eq!(
            rig.correct(action.clone()),
            Err(ContinuityError::Persistence)
        );
        assert!(rig.engine.memory.transport().has_active_cid(&cid));
        assert!(rig.correct(action).unwrap().verified);
        assert!(!rig.engine.memory.transport().has_active_cid(&cid));
        rig.engine.restore_chat(&rig.store).unwrap();
        let removed = rig.engine.context.get_turn(copy.turn).unwrap();
        assert!(!removed.user_text.contains("garden"));
        assert!(removed.pending_observation.is_none());
        assert!(
            rig.engine
                .context
                .get_turn(keep.turn)
                .unwrap()
                .status
                .is_active()
        );
        assert_eq!(rig.flush().delivered, 1);
    }
}
