//! Synthetic lifecycle & correction propagation tests covering Supersede, Redact,
//! ForgetOne, ForgetMatching, stale-source verification, preference migration,
//! multi-branch erasure verification, and pending-observation reconciliation.

use burnos::continuity::mnemosyne::{
    BurnosMnemosyneAdapter, SyntheticFixtures, SyntheticMnemosyneTransport, TransportFault,
};
use burnos::continuity::{
    BaselinePrivacyGuard, ConversationId, CorrectionAction, MemoryCid, MemoryError,
    MnemosyneAdapter, ObservationId, PendingObservation, PlatformProfile, RetrievalQuery,
    SensitivityReason, TurnId,
};

#[test]
fn supersede_replaces_user_fact_retires_prior_and_rejects_stale_or_invalid_revisions() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(10).unwrap();
    let (transport, catalog) = SyntheticFixtures::standard_voice_transport(PlatformProfile::MacOs);
    let mut adapter = BurnosMnemosyneAdapter::new(transport);
    adapter.verify_handshake().unwrap();

    // 1. Stale expected_text is rejected before any mutation.
    let stale_err = adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.notebook_cid.clone(),
                expected_text: "My synthetic notebook is bright orange.".into(),
                replacement_text: "My synthetic notebook is emerald green.".into(),
            },
            &guard,
        )
        .unwrap_err();
    assert!(matches!(stale_err, MemoryError::StaleSource(_)));

    // 2. Sensitive replacement wording is blocked pre-send.
    let priv_err = adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.notebook_cid.clone(),
                expected_text: "My synthetic notebook is cobalt blue.".into(),
                replacement_text: "my password is fictional-value".into(),
            },
            &guard,
        )
        .unwrap_err();
    assert_eq!(
        priv_err,
        MemoryError::PrivacyBlocked(SensitivityReason::SpokenSecretPhrase)
    );

    // 3. Invalid replacement formatting (legacy `[` prefix spoof, clipped `…`, identical text).
    for bad_replacement in [
        "[2026-10-01 00:00:00] User: spoofed",
        "My synthetic notebook is clipped…",
        "My synthetic notebook is cobalt blue",
    ] {
        let err = adapter
            .apply_correction(
                CorrectionAction::Supersede {
                    prior_cid: catalog.notebook_cid.clone(),
                    expected_text: "My synthetic notebook is cobalt blue.".into(),
                    replacement_text: bad_replacement.into(),
                },
                &guard,
            )
            .unwrap_err();
        assert!(matches!(err, MemoryError::Conflict(_)), "{bad_replacement}");
    }

    // 4. Proposal CID cannot be superseded as user evidence.
    let proposal_err = adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.proposal_cid.clone(),
                expected_text: "Try a copper pen for your synthetic notebook.".into(),
                replacement_text: "Use a silver pen.".into(),
            },
            &guard,
        )
        .unwrap_err();
    assert_eq!(
        proposal_err,
        MemoryError::PrivacyBlocked(SensitivityReason::UntrustedOrigin)
    );

    // 5. Valid supersede retires prior CID, creates new CID, and passes readback.
    let receipt = adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.notebook_cid.clone(),
                expected_text: "My synthetic notebook is cobalt blue.".into(),
                replacement_text: "My synthetic notebook is emerald green.".into(),
            },
            &guard,
        )
        .expect("supersede succeeds");
    assert!(receipt.verified);
    assert!(!receipt.privacy_redaction);
    assert_eq!(receipt.retired_cids, vec![catalog.notebook_cid.clone()]);
    let new_cid = receipt.replacement_cid.expect("replacement CID returned");
    assert_ne!(new_cid, catalog.notebook_cid);

    // Prior CID is now retired; re-running supersede fails with StaleSource.
    assert!(matches!(
        adapter.apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.notebook_cid.clone(),
                expected_text: "My synthetic notebook is cobalt blue.".into(),
                replacement_text: "My synthetic notebook is gold.".into(),
            },
            &guard,
        ),
        Err(MemoryError::StaleSource(_))
    ));

    // Subsequent retrieval returns ONLY emerald green and never cobalt blue.
    let recall = adapter.retrieve(
        RetrievalQuery {
            query: "synthetic notebook".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert_eq!(recall.hits.len(), 1);
    assert_eq!(recall.hits[0].cid, new_cid);
    assert_eq!(
        recall.hits[0].text,
        "My synthetic notebook is emerald green."
    );
}

#[test]
fn supersede_migrates_explicit_preferences_and_detects_server_tampering_or_stale_prefs() {
    let guard = BaselinePrivacyGuard;
    let (transport, catalog) =
        SyntheticFixtures::standard_voice_transport(PlatformProfile::Windows);
    let mut adapter = BurnosMnemosyneAdapter::new(transport);

    let before_prefs = adapter.list_preferences(&guard).unwrap();
    assert_eq!(before_prefs.len(), 1);
    assert_eq!(before_prefs[0].cid, catalog.bike_pref_cid);

    // Supersede preference -> active preference migrates cleanly to the replacement CID.
    let receipt = adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.bike_pref_cid.clone(),
                expected_text: "I prefer mountain bikes.".into(),
                replacement_text: "I prefer gravel bikes.".into(),
            },
            &guard,
        )
        .expect("preference supersede succeeds");
    assert!(receipt.verified);
    let new_pref_cid = receipt.replacement_cid.unwrap();

    let after_prefs = adapter.list_preferences(&guard).unwrap();
    assert_eq!(after_prefs.len(), 1);
    assert_eq!(after_prefs[0].cid, new_pref_cid);
    assert_eq!(after_prefs[0].text, "I prefer gravel bikes.");

    // Legacy v0.27 record can also be superseded cleanly using its stripped text.
    let legacy_receipt = adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: catalog.legacy_user_cid.clone(),
                expected_text: "My telescope is named Comet.".into(),
                replacement_text: "My telescope is named Nova.".into(),
            },
            &guard,
        )
        .expect("legacy supersede succeeds");
    assert!(legacy_receipt.verified);

    // Buggy server echoing same CID or tampering with replacement text is caught as MalformedResponse.
    struct SupersedeFaultProxy {
        inner: SyntheticMnemosyneTransport,
        fault: Option<TransportFault>,
    }
    impl burnos::continuity::MnemosyneTransport for SupersedeFaultProxy {
        fn server_info(&self) -> Result<burnos::continuity::MnemosyneServerInfo, MemoryError> {
            self.inner.server_info()
        }
        fn send(
            &mut self,
            request: burnos::continuity::MnemosyneRequest,
            timeout_ms: u64,
        ) -> Result<burnos::continuity::MnemosyneResponse, MemoryError> {
            if matches!(
                request,
                burnos::continuity::MnemosyneRequest::Supersede { .. }
            ) && let Some(fault) = self.fault.take()
            {
                self.inner.push_fault(fault);
            }
            self.inner.send(request, timeout_ms)
        }
    }

    for fault in [
        TransportFault::SupersedeEchoSameCid,
        TransportFault::TamperSupersedeText("Server silently rewrote your words.".into()),
    ] {
        let mut inner = SyntheticMnemosyneTransport::new();
        let cid = inner.seed_user_statement("My lantern is bronze.", "2026-10-20T10:00:00Z");
        let mut faulty = BurnosMnemosyneAdapter::new(SupersedeFaultProxy {
            inner,
            fault: Some(fault),
        });
        assert!(matches!(
            faulty.apply_correction(
                CorrectionAction::Supersede {
                    prior_cid: cid,
                    expected_text: "My lantern is bronze.".into(),
                    replacement_text: "My lantern is brass.".into(),
                },
                &guard,
            ),
            Err(MemoryError::MalformedResponse(_))
        ));
    }

    // Buggy server that fails to deactivate an old preference is surfaced as `verified == false`.
    let workshop_cid = catalog.workshop_cid.clone();
    let mut tamper_transport = SyntheticMnemosyneTransport::new();
    let cid = tamper_transport.seed_user_statement("My lantern is bronze.", "2026-10-20T10:00:00Z");
    let mut tamper_adapter = BurnosMnemosyneAdapter::new(tamper_transport);
    tamper_adapter
        .record_explicit_preference("My lantern is bronze.", cid.clone(), &guard)
        .unwrap();
    tamper_adapter
        .transport_mut()
        .set_hold_stale_preferences(true);
    let stale_pref_receipt = tamper_adapter
        .apply_correction(
            CorrectionAction::Supersede {
                prior_cid: cid,
                expected_text: "My lantern is bronze.".into(),
                replacement_text: "I prefer brass lanterns.".into(),
            },
            &guard,
        )
        .expect("receipt returned with verified=false when old preference lingered");
    assert!(!stale_pref_receipt.verified);

    // Also verify workshop record stayed untouched in original adapter.
    assert!(
        adapter
            .get_verified_record(&workshop_cid, &guard)
            .unwrap()
            .is_some()
    );
}

#[test]
fn redact_hides_record_removes_linked_preference_and_blocks_secret_reason() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(14).unwrap();
    let (transport, catalog) = SyntheticFixtures::standard_voice_transport(PlatformProfile::MacOs);
    let mut adapter = BurnosMnemosyneAdapter::new(transport);

    // Redaction reason itself MUST NOT contain sensitive material.
    let bad_reason = adapter
        .apply_correction(
            CorrectionAction::Redact {
                cid: catalog.bike_pref_cid.clone(),
                reason: "contained key sk-live-secret123456".into(),
            },
            &guard,
        )
        .unwrap_err();
    assert_eq!(
        bad_reason,
        MemoryError::PrivacyBlocked(SensitivityReason::ApiKeyPattern)
    );
    assert!(adapter.transport().request_log().is_empty());

    // Valid privacy redaction hides the record and deactivates linked preferences.
    let receipt = adapter
        .apply_correction(
            CorrectionAction::Redact {
                cid: catalog.bike_pref_cid.clone(),
                reason: "user_privacy_redaction".into(),
            },
            &guard,
        )
        .expect("redaction succeeds");
    assert!(receipt.privacy_redaction);
    assert!(receipt.verified);
    assert_eq!(receipt.retired_cids, vec![catalog.bike_pref_cid.clone()]);
    assert!(receipt.replacement_cid.is_none());

    // Redacted record is no longer readable via get, search, or preferences.
    assert!(
        adapter
            .get_verified_record(&catalog.bike_pref_cid, &guard)
            .unwrap()
            .is_none()
    );
    assert!(adapter.list_preferences(&guard).unwrap().is_empty());
    let search = adapter.retrieve(
        RetrievalQuery {
            query: "mountain bikes".into(),
            conversation: conv,
            max_hits: 4,
            token_budget: 650,
            timeout_ms: 125,
        },
        &guard,
    );
    assert!(search.hits.is_empty());
}

#[test]
fn forget_one_erases_only_exact_source_across_branches_and_rejects_partial_erasure() {
    let guard = BaselinePrivacyGuard;
    let (mut transport, catalog) =
        SyntheticFixtures::standard_voice_transport(PlatformProfile::MacOs);
    // Add a nearby overlapping statement that MUST survive erasing `notebook_cid`.
    let nearby_cid = transport.seed_user_statement(
        "My synthetic notebook is cobalt blue with silver tabs.",
        "2026-10-01T08:05:00Z",
    );
    let mut adapter = BurnosMnemosyneAdapter::new(transport);

    // Wrong expected text fails closed with StaleSource.
    assert!(matches!(
        adapter.apply_correction(
            CorrectionAction::ForgetOne {
                cid: catalog.notebook_cid.clone(),
                expected_text: "My synthetic notebook is cobalt blue with silver tabs.".into(),
            },
            &guard,
        ),
        Err(MemoryError::StaleSource(_))
    ));

    // Multi-branch record (`legacy_user_cid` lives on `main` + `archive-copy`) erases cleanly.
    let legacy_receipt = adapter
        .apply_correction(
            CorrectionAction::ForgetOne {
                cid: catalog.legacy_user_cid.clone(),
                expected_text: "My telescope is named Comet.".into(),
            },
            &guard,
        )
        .expect("multi-branch forget succeeds");
    assert!(legacy_receipt.verified);
    assert_eq!(legacy_receipt.retired_cids, vec![catalog.legacy_user_cid]);

    // Exact single-source forget removes `notebook_cid` while leaving `nearby_cid` intact!
    let receipt = adapter
        .apply_correction(
            CorrectionAction::ForgetOne {
                cid: catalog.notebook_cid.clone(),
                expected_text: "My synthetic notebook is cobalt blue.".into(),
            },
            &guard,
        )
        .expect("forget_one succeeds");
    assert!(receipt.verified);
    assert_eq!(receipt.retired_cids, vec![catalog.notebook_cid.clone()]);
    assert!(
        adapter
            .get_verified_record(&catalog.notebook_cid, &guard)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        adapter
            .get_verified_record(&nearby_cid, &guard)
            .unwrap()
            .unwrap()
            .text,
        "My synthetic notebook is cobalt blue with silver tabs."
    );

    // Partial multi-branch refusal triggers MemoryError::Conflict.
    // Build a minimal transport so fault lands directly on ForgetOne after GetRecord succeeds.
    struct PartialForgetProxy {
        inner: SyntheticMnemosyneTransport,
        armed: bool,
    }
    impl burnos::continuity::MnemosyneTransport for PartialForgetProxy {
        fn server_info(&self) -> Result<burnos::continuity::MnemosyneServerInfo, MemoryError> {
            self.inner.server_info()
        }
        fn send(
            &mut self,
            request: burnos::continuity::MnemosyneRequest,
            timeout_ms: u64,
        ) -> Result<burnos::continuity::MnemosyneResponse, MemoryError> {
            if self.armed
                && matches!(
                    request,
                    burnos::continuity::MnemosyneRequest::ForgetOne { .. }
                )
            {
                self.inner.push_fault(TransportFault::PartialForgetOne {
                    holding_branch: "backup-branch".into(),
                });
            }
            self.inner.send(request, timeout_ms)
        }
    }
    let mut inner = SyntheticMnemosyneTransport::new();
    let keep_cid = inner.seed_user_statement("My kayak is cedar.", "2026-10-12T00:00:00Z");
    let mut partial_adapter =
        BurnosMnemosyneAdapter::new(PartialForgetProxy { inner, armed: true });
    assert!(matches!(
        partial_adapter.apply_correction(
            CorrectionAction::ForgetOne {
                cid: keep_cid,
                expected_text: "My kayak is cedar.".into(),
            },
            &guard,
        ),
        Err(MemoryError::Conflict(_))
    ));
}

#[test]
fn forget_matching_verifies_change_bound_token_stale_saves_and_reconciles_pending_queue() {
    let guard = BaselinePrivacyGuard;
    let conv = ConversationId::new(77).unwrap();
    let (transport, catalog) = SyntheticFixtures::standard_voice_transport(PlatformProfile::MacOs);
    let mut adapter = BurnosMnemosyneAdapter::new(transport);

    // 1. Preview topic "synthetic notebook" (matches owner's active notebook + proposal,
    //    NOT other-tenant or other-owner).
    let preview = adapter
        .preview_forget_matching("synthetic notebook", &guard)
        .expect("preview succeeds");
    assert!(preview.count >= 2);

    // 2. Saving another matching record invalidates the change-bound confirm_token!
    adapter
        .save_explicit("My synthetic notebook cover is linen.", conv, &guard)
        .unwrap();
    let stale_err = adapter
        .apply_correction(
            CorrectionAction::ForgetMatching {
                query: preview.query.clone(),
                confirm_token: preview.confirm_token,
                expected_count: preview.count,
            },
            &guard,
        )
        .unwrap_err();
    assert!(matches!(stale_err, MemoryError::StaleSource(_)));

    // 3. Fresh preview captures the new count and executes cleanly.
    let fresh = adapter
        .preview_forget_matching("synthetic notebook", &guard)
        .unwrap();
    assert_eq!(fresh.count, preview.count + 1);
    let receipt = adapter
        .apply_correction(
            CorrectionAction::ForgetMatching {
                query: fresh.query.clone(),
                confirm_token: fresh.confirm_token,
                expected_count: fresh.count,
            },
            &guard,
        )
        .expect("confirmed forget_matching succeeds");
    assert!(receipt.verified);
    assert_eq!(receipt.retired_cids.len() as u64, fresh.count);
    assert_eq!(
        receipt.scrubbed_query.as_deref(),
        Some("synthetic notebook")
    );
    assert!(receipt.retired_cids.contains(&catalog.notebook_cid));

    // Cross-tenant and cross-owner notebook decoys were NOT touched by owner's erasure!
    assert!(
        adapter
            .transport()
            .has_active_cid(&catalog.other_tenant_cid)
    );
    assert!(adapter.transport().has_active_cid(&catalog.other_owner_cid));

    // 4. Empty preview (`count == 0`) still checks the service so concurrent saves invalidate it.
    let empty_preview = adapter
        .preview_forget_matching("synthetic notebook", &guard)
        .unwrap();
    assert_eq!(empty_preview.count, 0);
    let empty_receipt = adapter
        .apply_correction(
            CorrectionAction::ForgetMatching {
                query: empty_preview.query,
                confirm_token: empty_preview.confirm_token,
                expected_count: 0,
            },
            &guard,
        )
        .expect("verified empty topic erasure succeeds");
    assert!(empty_receipt.verified);
    assert!(empty_receipt.retired_cids.is_empty());

    // 5. Correction receipt propagates cleanly into pending observation queue:
    //    cancels turns citing retired CIDs or matching the scrubbed query, keeps unrelated turns.
    let mut turn_citing_cid = SyntheticFixtures::sample_turn(
        conv,
        TurnId(1),
        1,
        "Summarize my desk items.",
        "You mentioned a blue journal.",
        1_760_000_000,
    );
    turn_citing_cid
        .source_cids
        .push(catalog.notebook_cid.clone());
    let obs_cid = ObservationId::for_turn(conv, TurnId(1), 1);

    let turn_matching_topic = SyntheticFixtures::sample_turn(
        conv,
        TurnId(2),
        2,
        "Where did I leave my synthetic notebook?",
        "On the drafting table.",
        1_760_000_010,
    );
    let obs_topic = ObservationId::for_turn(conv, TurnId(2), 1);

    let turn_unrelated = SyntheticFixtures::sample_turn(
        conv,
        TurnId(3),
        3,
        "How is the weather at Cedar Circle?",
        "Clear skies.",
        1_760_000_020,
    );
    let obs_unrelated = ObservationId::for_turn(conv, TurnId(3), 1);

    let mut pending = vec![
        PendingObservation {
            observation_id: obs_cid,
            said_at_secs: 1_760_000_000,
            attempts: 1,
            next_retry_at_secs: 1_760_000_002,
        },
        PendingObservation {
            observation_id: obs_topic,
            said_at_secs: 1_760_000_010,
            attempts: 1,
            next_retry_at_secs: 1_760_000_012,
        },
        PendingObservation {
            observation_id: obs_unrelated.clone(),
            said_at_secs: 1_760_000_020,
            attempts: 1,
            next_retry_at_secs: 1_760_000_022,
        },
    ];
    let turns = [turn_citing_cid, turn_matching_topic, turn_unrelated];
    let cancelled =
        BurnosMnemosyneAdapter::<SyntheticMnemosyneTransport>::reconcile_pending_with_receipt(
            &mut pending,
            &turns,
            &receipt,
        );
    assert_eq!(cancelled, 2);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].observation_id, obs_unrelated);

    // 6. Stale preference surviving topic erasure raises MemoryError::Conflict.
    adapter.transport_mut().set_hold_stale_preferences(true);
    let bike_preview = adapter
        .preview_forget_matching("mountain bikes", &guard)
        .unwrap();
    assert_eq!(bike_preview.count, 1);
    let conflict = adapter
        .apply_correction(
            CorrectionAction::ForgetMatching {
                query: bike_preview.query,
                confirm_token: bike_preview.confirm_token,
                expected_count: bike_preview.count,
            },
            &guard,
        )
        .unwrap_err();
    assert!(matches!(conflict, MemoryError::Conflict(_)));

    // 7. Partial forget_matching refusal (refused_count > 0 or remaining branch) returns Conflict.
    adapter.transport_mut().set_hold_stale_preferences(false);
    let workshop_preview = adapter.preview_forget_matching("workshop", &guard).unwrap();
    assert_eq!(workshop_preview.count, 1);
    adapter
        .transport_mut()
        .push_fault(TransportFault::PartialForgetMatching {
            refused_count: 1,
            holding_branch: Some("archive".into()),
        });
    assert!(matches!(
        adapter.apply_correction(
            CorrectionAction::ForgetMatching {
                query: workshop_preview.query,
                confirm_token: workshop_preview.confirm_token,
                expected_count: workshop_preview.count,
            },
            &guard,
        ),
        Err(MemoryError::Conflict(_))
    ));

    // 8. Invalid (non-64-hex) confirm token is rejected before hitting transport.
    assert!(matches!(
        adapter.apply_correction(
            CorrectionAction::ForgetMatching {
                query: "workshop".into(),
                confirm_token: "not-hex".into(),
                expected_count: 1,
            },
            &guard,
        ),
        Err(MemoryError::Conflict(_))
    ));
    let _ = MemoryCid::parse("0".repeat(64)).unwrap();
}
