use super::*;
use crate::registry::descriptor::{
    Descriptor, EntryId, EntryKind, OriginSource, Version,
};
use crate::registry::lifecycle::{
    CancellationReason, CancellationToken, ExecutionErrorCode, InvocationResult, ProgressPhase,
    ProgressSink, ProgressUpdate, SideEffectState, TerminalOutcome, VerificationStatus,
};
use crate::registry::router::{
    ExecutionContext, HandlerOutcome, InvocationRequest, PreflightOutcome, ResolveOutcome,
    RouterLimits, ToolHandler, ToolSkillRouter,
};
use crate::registry::schema::Schema;
use crate::registry::scope::{
    Capability, ConsentGrant, RiskLevel, ScopeContext, ScopeDecision, ScopeDenialReason,
    ScopeLevel, ScopeRequirement,
};
use crate::registry::store::{ListQuery, Registry};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Deterministic in-memory `ToolSkillRouter` harness used strictly by offline
/// unit tests to exercise the voice-first access layer against the real router trait.
struct VoiceTestRouter {
    registry: Registry,
    limits: RouterLimits,
    handlers: BTreeMap<EntryId, Arc<dyn ToolHandler>>,
    now_epoch_ms: u64,
}

impl VoiceTestRouter {
    fn new(now_epoch_ms: u64) -> Self {
        Self {
            registry: Registry::new(),
            limits: RouterLimits::default(),
            handlers: BTreeMap::new(),
            now_epoch_ms,
        }
    }

    fn register_with_handler(&mut self, desc: Descriptor, handler: Arc<dyn ToolHandler>) {
        let id = desc.id.clone();
        self.registry.register(desc).expect("valid descriptor");
        self.handlers.insert(id, handler);
    }

    fn register_only(&mut self, desc: Descriptor) {
        self.registry.register(desc).expect("valid descriptor");
    }
}

impl ToolSkillRouter for VoiceTestRouter {
    fn registry(&self) -> &Registry {
        &self.registry
    }

    fn limits(&self) -> &RouterLimits {
        &self.limits
    }

    fn resolve(&self, target: &str, scope: &ScopeContext) -> ResolveOutcome {
        let Some(desc) = self.registry.resolve(target) else {
            return ResolveOutcome::NotFound {
                requested: target.to_owned(),
            };
        };
        let toolsets = self.registry.effective_toolsets_for(desc);
        match scope.evaluate_discovery(desc, &toolsets) {
            ScopeDecision::Allowed {
                approval_required_for_execution,
                ..
            } => ResolveOutcome::Resolved {
                descriptor: desc.clone(),
                approval_required: approval_required_for_execution,
            },
            ScopeDecision::Denied(denial) => ResolveOutcome::ScopeDenied {
                descriptor: desc.clone(),
                denial,
            },
        }
    }

    fn preflight(&self, request: &InvocationRequest) -> PreflightOutcome {
        let Some(desc) = self.registry.resolve(&request.target) else {
            return PreflightOutcome::NotFound {
                requested: request.target.clone(),
            };
        };
        if let Some(expected) = &request.expected_version
            && *expected != desc.version
        {
            return PreflightOutcome::VersionMismatch {
                descriptor: desc.clone(),
                expected: expected.clone(),
                actual: desc.version.clone(),
            };
        }
        if let Some(expected_hash) = &request.expected_content_hash {
            let actual_hash = desc
                .skill
                .as_ref()
                .and_then(|s| s.content_hash.clone());
            if actual_hash.as_deref() != Some(expected_hash.as_str()) {
                return PreflightOutcome::ContentDrift {
                    descriptor: desc.clone(),
                    expected_hash: expected_hash.clone(),
                    actual_hash,
                };
            }
        }
        let toolsets = self.registry.effective_toolsets_for(desc);
        if let ScopeDecision::Denied(denial) = scope_check_discovery(&request.scope, desc, &toolsets)
        {
            return PreflightOutcome::ScopeDenied {
                descriptor: desc.clone(),
                denial,
            };
        }

        let missing = desc.input_schema.missing_required_fields(&request.input);
        let validation_errors = desc
            .input_schema
            .validate_value(&request.input)
            .err()
            .unwrap_or_default();
        if !missing.is_empty() || !validation_errors.is_empty() {
            return PreflightOutcome::NeedsInput {
                descriptor: desc.clone(),
                missing_required: missing,
                validation_errors,
            };
        }

        match request
            .scope
            .evaluate_invocation(desc, &toolsets, self.now_epoch_ms)
        {
            ScopeDecision::Allowed {
                matched_grant_id, ..
            } => PreflightOutcome::Ready {
                descriptor: desc.clone(),
                matched_grant_id,
            },
            ScopeDecision::Denied(denial) => {
                if is_consent_denial(&denial.reason) {
                    PreflightOutcome::NeedsApproval {
                        descriptor: desc.clone(),
                        denial,
                    }
                } else {
                    PreflightOutcome::ScopeDenied {
                        descriptor: desc.clone(),
                        denial,
                    }
                }
            }
        }
    }

    fn invoke(
        &self,
        request: InvocationRequest,
        cancel: CancellationToken,
        progress: &dyn ProgressSink,
    ) -> InvocationResult {
        match self.preflight(&request) {
            PreflightOutcome::NotFound { requested } => InvocationResult {
                invocation_id: request.invocation_id,
                entry_id: None,
                requested_target: requested.clone(),
                entry_version: None,
                entry_kind: None,
                outcome: TerminalOutcome::NotFound {
                    requested_id: requested,
                },
                progress_emitted: 0,
                elapsed_ms: 0,
                output_truncated: false,
            },
            PreflightOutcome::NeedsInput {
                descriptor,
                missing_required,
                validation_errors,
            } => InvocationResult {
                invocation_id: request.invocation_id,
                entry_id: Some(descriptor.id),
                requested_target: request.target,
                entry_version: Some(descriptor.version),
                entry_kind: Some(descriptor.kind),
                outcome: TerminalOutcome::InvalidInput {
                    errors: validation_errors,
                    missing_required,
                },
                progress_emitted: 0,
                elapsed_ms: 0,
                output_truncated: false,
            },
            PreflightOutcome::NeedsApproval { descriptor, denial }
            | PreflightOutcome::ScopeDenied { descriptor, denial } => InvocationResult {
                invocation_id: request.invocation_id,
                entry_id: Some(descriptor.id),
                requested_target: request.target,
                entry_version: Some(descriptor.version),
                entry_kind: Some(descriptor.kind),
                outcome: TerminalOutcome::ScopeDenied { denial },
                progress_emitted: 0,
                elapsed_ms: 0,
                output_truncated: false,
            },
            PreflightOutcome::VersionMismatch {
                descriptor,
                expected,
                actual,
            } => InvocationResult {
                invocation_id: request.invocation_id,
                entry_id: Some(descriptor.id),
                requested_target: request.target,
                entry_version: Some(descriptor.version),
                entry_kind: Some(descriptor.kind),
                outcome: TerminalOutcome::Error {
                    code: ExecutionErrorCode::VersionMismatch,
                    message: format!("expected {expected}, got {actual}"),
                    retryable: false,
                    details: None,
                },
                progress_emitted: 0,
                elapsed_ms: 0,
                output_truncated: false,
            },
            PreflightOutcome::ContentDrift { descriptor, .. } => InvocationResult {
                invocation_id: request.invocation_id,
                entry_id: Some(descriptor.id),
                requested_target: request.target,
                entry_version: Some(descriptor.version),
                entry_kind: Some(descriptor.kind),
                outcome: TerminalOutcome::Error {
                    code: ExecutionErrorCode::ContentDrift,
                    message: "skill content hash changed".to_owned(),
                    retryable: false,
                    details: None,
                },
                progress_emitted: 0,
                elapsed_ms: 0,
                output_truncated: false,
            },
            PreflightOutcome::Ready { descriptor, .. } => {
                if let Err(reason) = cancel.check() {
                    return InvocationResult {
                        invocation_id: request.invocation_id,
                        entry_id: Some(descriptor.id),
                        requested_target: request.target,
                        entry_version: Some(descriptor.version),
                        entry_kind: Some(descriptor.kind),
                        outcome: TerminalOutcome::Cancelled {
                            reason,
                            partial_output: None,
                            side_effect_state: SideEffectState::None,
                        },
                        progress_emitted: 0,
                        elapsed_ms: 0,
                        output_truncated: false,
                    };
                }
                let Some(handler) = self.handlers.get(&descriptor.id) else {
                    return InvocationResult {
                        invocation_id: request.invocation_id,
                        entry_id: Some(descriptor.id),
                        requested_target: request.target,
                        entry_version: Some(descriptor.version),
                        entry_kind: Some(descriptor.kind),
                        outcome: TerminalOutcome::Error {
                            code: ExecutionErrorCode::Unavailable,
                            message: "no handler bound".to_owned(),
                            retryable: false,
                            details: None,
                        },
                        progress_emitted: 0,
                        elapsed_ms: 0,
                        output_truncated: false,
                    };
                };
                let ctx = ExecutionContext::new(
                    &request.invocation_id,
                    &descriptor,
                    &request.scope,
                    &cancel,
                    progress,
                    self.limits.default_max_output_bytes,
                    self.limits.default_max_steps,
                );
                let raw = handler.execute(request.input, &ctx);
                let progress_emitted = ctx.progress_emitted();
                let outcome = match raw {
                    HandlerOutcome::Success {
                        output,
                        verification,
                        summary,
                    } => TerminalOutcome::Success {
                        output,
                        verification,
                        summary,
                    },
                    HandlerOutcome::Cancelled {
                        reason,
                        partial_output,
                        side_effect_state,
                    } => TerminalOutcome::Cancelled {
                        reason,
                        partial_output,
                        side_effect_state,
                    },
                    HandlerOutcome::Error {
                        code,
                        message,
                        retryable,
                        details,
                    } => TerminalOutcome::Error {
                        code,
                        message,
                        retryable,
                        details,
                    },
                    HandlerOutcome::OutcomeUnknown {
                        message,
                        possible_side_effect,
                        evidence,
                    } => TerminalOutcome::OutcomeUnknown {
                        message,
                        possible_side_effect,
                        evidence,
                    },
                };
                InvocationResult {
                    invocation_id: request.invocation_id,
                    entry_id: Some(descriptor.id),
                    requested_target: request.target,
                    entry_version: Some(descriptor.version),
                    entry_kind: Some(descriptor.kind),
                    outcome,
                    progress_emitted,
                    elapsed_ms: 12,
                    output_truncated: false,
                }
            }
        }
    }
}

fn scope_check_discovery(
    scope: &ScopeContext,
    desc: &Descriptor,
    toolsets: &std::collections::BTreeSet<String>,
) -> ScopeDecision {
    scope.evaluate_discovery(desc, toolsets)
}

fn is_consent_denial(reason: &ScopeDenialReason) -> bool {
    matches!(
        reason,
        ScopeDenialReason::ApprovalRequired { .. }
            | ScopeDenialReason::ElevatedConfirmationRequired
            | ScopeDenialReason::ConsentExpired { .. }
            | ScopeDenialReason::ConsentNotYetValid { .. }
            | ScopeDenialReason::ConsentVersionMismatch { .. }
            | ScopeDenialReason::ConsentHashMismatch { .. }
            | ScopeDenialReason::ConsentCapabilitiesInsufficient { .. }
    )
}

struct CountingHandler {
    calls: Arc<AtomicUsize>,
}

impl ToolHandler for CountingHandler {
    fn execute(&self, input: Value, ctx: &ExecutionContext<'_>) -> HandlerOutcome {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ctx.emit_progress(ProgressPhase::Validating, None, None, "validating", 10);
        ctx.emit_progress(ProgressPhase::Starting, None, None, "preparing workspace", 20);
        ctx.emit_progress(ProgressPhase::Running, Some(1), Some(4), "step one", 100);
        // Rapid noisy tick that should be coalesced by SpokenProgressAdapter.
        ctx.emit_progress(ProgressPhase::Running, Some(1), Some(4), "still working", 200);
        ctx.emit_progress(ProgressPhase::Running, Some(2), Some(4), "halfway done", 300);
        ctx.emit_progress(ProgressPhase::Verifying, None, None, "re-reading output", 1400);
        if let Err(reason) = ctx.check_cancelled() {
            return HandlerOutcome::Cancelled {
                reason,
                partial_output: Some(json!({"partial": true})),
                side_effect_state: SideEffectState::ConfirmedReverted,
            };
        }
        HandlerOutcome::Success {
            output: json!({"echo": input}),
            verification: VerificationStatus::Verified {
                evidence: vec!["output checksum matched".to_owned()],
            },
            summary: "Completed requested operation cleanly.".to_owned(),
        }
    }
}

fn build_sample_router() -> (VoiceTestRouter, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let handler: Arc<dyn ToolHandler> = Arc::new(CountingHandler {
        calls: Arc::clone(&calls),
    });
    let mut router = VoiceTestRouter::new(1_000);

    // 1. Read file (read-only workspace tool)
    let read_id = EntryId::new("read_file").unwrap();
    let read_voice = VoiceMetadataBuilder::for_entry(&read_id, "Read a file from the active workspace.")
        .spoken_name("Read file")
        .spoken_summary("Reads text from a file in the active workspace.")
        .aliases(["show file", "open file", "show me that file"])
        .disambiguation_hint("reads a workspace file")
        .build();
    let read_tool = Descriptor::tool(
        read_id,
        Version::new(1, 0, 0),
        "Read a file from the active workspace.",
        ScopeRequirement::workspace_read(),
    )
    .with_voice(read_voice)
    .with_alias("cat_file")
    .with_toolset("file")
    .with_tag("files")
    .with_trigger("read this file")
    .with_input_schema(
        Schema::object().required_property(
            "path",
            Schema::string()
                .with_description("Relative workspace file path")
                .with_spoken_prompt("Which file should I read?"),
        ),
    );
    router.register_with_handler(read_tool, Arc::clone(&handler));

    // 2. Check build (read-only coding tool)
    let build_id = EntryId::new("check_build").unwrap();
    let build_voice = VoiceMetadataBuilder::for_entry(&build_id, "Compile and check the Rust workspace.")
        .spoken_name("Check build")
        .spoken_summary("Checks whether the active Rust project compiles cleanly.")
        .aliases(["build check", "check compilation"])
        .disambiguation_hint("compiles the project without running tests")
        .build();
    let build_tool = Descriptor::tool(
        build_id,
        Version::new(1, 0, 0),
        "Compile and check the Rust workspace.",
        ScopeRequirement::workspace_read(),
    )
    .with_voice(build_voice)
    .with_toolset("coding")
    .with_tag("rust")
    .with_input_schema(Schema::object());
    router.register_with_handler(build_tool, Arc::clone(&handler));

    // 3. Check tests (read-only coding tool, ambiguous with check_build on "check")
    let tests_id = EntryId::new("check_tests").unwrap();
    let tests_voice = VoiceMetadataBuilder::for_entry(&tests_id, "Run unit tests in the active workspace.")
        .spoken_name("Check tests")
        .spoken_summary("Runs unit tests and reports passing and failing checks.")
        .aliases(["test check", "run unit tests"])
        .disambiguation_hint("runs the unit test suite")
        .build();
    let tests_tool = Descriptor::tool(
        tests_id,
        Version::new(1, 0, 0),
        "Run unit tests in the active workspace.",
        ScopeRequirement::workspace_read().with_allow_in_delegated_child(false),
    )
    .with_voice(tests_voice)
    .with_toolset("coding")
    .with_tag("rust")
    .with_input_schema(
        Schema::object().property(
            "mode",
            Schema::string_enum(["fast", "full", "quiet"]),
        ),
    );
    router.register_with_handler(tests_tool, Arc::clone(&handler));

    // 4. Git diff (supports slash-command utterance `/diff` naturally)
    let diff_id = EntryId::new("git_diff").unwrap();
    let diff_voice = VoiceMetadataBuilder::for_entry(&diff_id, "Show modified files and changes.")
        .spoken_name("Show diff")
        .spoken_summary("Summarizes uncommitted changes in the workspace.")
        .aliases(["diff", "show changes", "what changed"])
        .disambiguation_hint("shows uncommitted workspace changes")
        .build();
    let diff_tool = Descriptor::tool(
        diff_id,
        Version::new(1, 0, 0),
        "Show modified files and changes.",
        ScopeRequirement::workspace_read(),
    )
    .with_voice(diff_voice)
    .with_alias("diff")
    .with_toolset("coding")
    .with_tag("git")
    .with_input_schema(Schema::object());
    router.register_with_handler(diff_tool, Arc::clone(&handler));

    // 5. Write note (requires PerInvocation approval + has sensitive credential + enum param)
    let write_id = EntryId::new("write_note").unwrap();
    let write_voice = VoiceMetadataBuilder::for_entry(&write_id, "Write a note to the workspace.")
        .spoken_name("Write note")
        .spoken_summary("Creates or updates a note file in the active workspace.")
        .aliases(["save note"])
        .confirmation_phrase("Approve writing this note to your workspace")
        .disambiguation_hint("writes a workspace note")
        .build();
    let write_tool = Descriptor::tool(
        write_id,
        Version::new(1, 2, 0),
        "Write a note to the workspace.",
        ScopeRequirement::workspace_write(),
    )
    .with_voice(write_voice)
    .with_toolset("file")
    .with_input_schema(
        Schema::object()
            .required_property("title", Schema::string().with_description("Note title"))
            .required_property(
                "format",
                Schema::string_enum(["markdown", "plain", "summary"]),
            )
            .required_property(
                "signing_token",
                Schema::string()
                    .with_description("Protected signing secret")
                    .with_sensitive(true),
            ),
    );
    router.register_with_handler(write_tool, Arc::clone(&handler));

    // 6. Elevated external check (out of default read-only workspace scope!)
    let prod_id = EntryId::new("check_production").unwrap();
    let prod_voice = VoiceMetadataBuilder::for_entry(&prod_id, "Check production cluster state.")
        .spoken_name("Check production")
        .spoken_summary("Inspects remote production cluster health.")
        .aliases(["production check"])
        .disambiguation_hint("connects to remote production")
        .build();
    let prod_tool = Descriptor::tool(
        prod_id,
        Version::new(1, 0, 0),
        "Check production cluster state.",
        ScopeRequirement::elevated(ScopeLevel::External, Capability::NetworkWrite)
            .with_risk(RiskLevel::Privileged),
    )
    .with_voice(prod_voice)
    .with_toolset("ops")
    .with_input_schema(Schema::object());
    router.register_with_handler(prod_tool, Arc::clone(&handler));

    // 7. Skill bundle (from SKILL.md with Vercel v2 content hash)
    let skill_md = "---\nname: review-diff\ndescription: Review workspace changes for regressions.\nversion: 1.0.0\ntags:\n- review\n- git\n---\n# Review Diff\n";
    let mut skill = Descriptor::from_skill_markdown::<&str, &[u8]>(
        skill_md,
        None,
        OriginSource::LocalWorkspace {
            relative_path: "skills/review-diff".to_owned(),
        },
        ScopeRequirement::workspace_write().with_capability(Capability::SkillRead),
    )
    .unwrap();
    skill.voice = VoiceMetadataBuilder::for_entry(&skill.id, &skill.discovery.description)
        .spoken_name("Review diff")
        .spoken_summary("Reviews workspace changes and highlights potential bugs.")
        .aliases(["review my changes", "audit diff"])
        .disambiguation_hint("runs the diff review skill")
        .build();
    skill.discovery.toolsets.insert("coding".to_owned());
    router.register_with_handler(skill, Arc::clone(&handler));

    // 8. Internal skill (hidden unless allow_internal_skills == true)
    let internal_id = EntryId::new("internal_check_probe").unwrap();
    let internal_skill = Descriptor::skill(
        internal_id,
        Version::new(1, 0, 0),
        "Internal diagnostic check.",
        ScopeRequirement::read_only(ScopeLevel::Turn).with_capability(Capability::SkillRead),
    )
    .with_internal(true);
    router.register_only(internal_skill);

    (router, calls)
}

#[test]
fn voice_metadata_builder_cards_and_catalog_pagination() {
    let id = EntryId::new("kanban_request_review").unwrap();
    assert_eq!(humanize_identifier("/kanban_request_review"), "kanban request review");

    let long_utf8 = format!("{} — summary", "é".repeat(140));
    let mut builder = VoiceMetadataBuilder::for_entry(&id, &long_utf8)
        .spoken_name("Request\treview\x07")
        .spoken_summary(&long_utf8)
        .alias("ask for review")
        .alias("ASK FOR REVIEW") // case-insensitive duplicate ignored
        .alias("Request review") // matches spoken_name, ignored
        .disambiguation_hint("moves a card to review");
    for i in 0..25 {
        builder = builder.alias(format!("extra alias {i}"));
    }
    let meta = builder.build();
    assert_eq!(meta.spoken_name, "Request review");
    assert!(meta.spoken_summary.len() <= crate::registry::descriptor::MAX_SPOKEN_SUMMARY_LEN);
    assert_eq!(meta.spoken_aliases.len(), crate::registry::descriptor::MAX_ALIASES);
    assert_eq!(meta.spoken_aliases[0], "ask for review");

    let desc = Descriptor::tool(
        id,
        Version::new(1, 0, 0),
        "Move card into review.",
        ScopeRequirement::workspace_write(),
    )
    .with_voice(meta);
    desc.validate().expect("built VoiceMetadata must validate");

    let (router, _) = build_sample_router();
    let layer = VoiceAccessLayer::new(&router);
    let read_scope = ScopeContext::read_only_workspace("u1", "w1");

    // In read-only scope: read_file, check_build, check_tests, git_diff are visible (4 items);
    // write_note, review-diff, check_production, internal_check_probe are excluded.
    let page1 = layer.catalog_page(&read_scope, &ListQuery::all(), 1, 2);
    assert_eq!(page1.total_matched, 4);
    assert_eq!(page1.items.len(), 2);
    assert!(page1.has_more);
    assert!(page1.spoken_summary.contains("Showing 1 to 2 of 4"));
    assert!(page1.spoken_summary.contains("read more"));

    let page2 = layer.catalog_page(&read_scope, &ListQuery::all(), 2, 2);
    assert_eq!(page2.items.len(), 2);
    assert!(!page2.has_more);
    assert!(!page2.spoken_summary.contains("read more"));

    let page3 = layer.catalog_page(&read_scope, &ListQuery::all(), 3, 2);
    assert!(page3.items.is_empty());
    assert!(page3.spoken_summary.contains("no more"));

    // Sensitive-parameter and approval visibility on VoiceEntryCard.
    let write_scope = read_scope
        .clone()
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::LocalMutation);
    let write_card = layer.describe("write_note", &write_scope).unwrap();
    assert!(write_card.approval_required);
    assert!(write_card.has_sensitive_parameters);
    assert!(write_card.spoken_details.contains("not spoken"));
    // Out-of-scope describe returns None.
    assert!(layer.describe("check_production", &write_scope).is_none());
    assert!(layer.describe("internal_check_probe", &write_scope).is_none());
}

#[test]
fn voice_discovery_utterances_aliases_slash_commands_and_negation() {
    let (router, _) = build_sample_router();
    let layer = VoiceAccessLayer::new(&router);
    let scope = ScopeContext::read_only_workspace("u1", "w1");

    // Conversational utterance matching spoken alias.
    let alias_hit = layer.discover_utterance("Hey please can you show me that file", &scope);
    match alias_hit {
        DiscoveryOutcome::ClearMatch { candidate, .. } => {
            assert_eq!(candidate.descriptor.id.as_str(), "read_file");
            assert!(candidate.exact_match);
        }
        other => panic!("expected ClearMatch for spoken alias, got {other:?}"),
    }

    // Slash command form works seamlessly without requiring users to say "slash".
    let slash_hit = layer.discover_utterance("/diff", &scope);
    match slash_hit {
        DiscoveryOutcome::ClearMatch { candidate, .. } => {
            assert_eq!(candidate.descriptor.id.as_str(), "git_diff");
        }
        other => panic!("expected ClearMatch for /diff, got {other:?}"),
    }

    // Negated utterances are strictly rejected before candidate selection.
    for negated in [
        "don't run read file",
        "Please do not show diff",
        "never run check tests",
        "wait don’t check build",
        "stop before check tests",
    ] {
        let out = layer.discover_utterance(negated, &scope);
        assert!(
            matches!(out, DiscoveryOutcome::Negated { .. }),
            "expected Negated for `{negated}`, got {out:?}"
        );
    }

    // Out-of-scope entry ("check production") cannot be discovered in read-only workspace scope.
    let blocked_hit = layer.discover_utterance("check production", &scope);
    match blocked_hit {
        DiscoveryOutcome::NoMatch { .. } => {}
        DiscoveryOutcome::Ambiguous { candidates, .. } => {
            assert!(
                candidates
                    .iter()
                    .all(|c| c.descriptor.id.as_str() != "check_production"),
                "out-of-scope entry leaked into candidates"
            );
        }
        DiscoveryOutcome::ClearMatch { candidate, .. } => {
            assert_ne!(candidate.descriptor.id.as_str(), "check_production");
        }
        DiscoveryOutcome::Negated { .. } => panic!("unexpected negation"),
    }

    // Exact spoken name resolves unambiguously even when another tool shares a keyword ("check").
    let exact_build = layer.discover_utterance("check build", &scope);
    match exact_build {
        DiscoveryOutcome::ClearMatch { candidate, .. } => {
            assert_eq!(candidate.descriptor.id.as_str(), "check_build");
            assert!(candidate.exact_match);
        }
        other => panic!("expected ClearMatch for `check build`, got {other:?}"),
    }

    // Disabled toolsets and untrusted contexts strictly hide entries from discovery & catalog.
    let no_coding_scope = scope.clone().with_disabled_toolset("coding");
    assert!(matches!(
        layer.discover_utterance("/diff", &no_coding_scope),
        DiscoveryOutcome::NoMatch { .. }
    ));
    let untrusted = ScopeContext::untrusted("webhook-1");
    let untrusted_page = layer.catalog_page(&untrusted, &ListQuery::all(), 1, 4);
    assert_eq!(untrusted_page.total_matched, 0);

    // Structural tag/toolset filtering narrows lookup cleanly.
    let filtered = layer.discover(
        &VoiceLookupRequest::new("changes")
            .with_toolset("coding")
            .with_tag("git"),
        &scope,
    );
    match filtered {
        DiscoveryOutcome::ClearMatch { candidate, .. } => {
            assert_eq!(candidate.descriptor.id.as_str(), "git_diff");
        }
        other => panic!("expected filtered ClearMatch for git_diff, got {other:?}"),
    }
}

#[test]
fn scope_aware_disambiguation_and_follow_up_selection() {
    let (router, _) = build_sample_router();
    let layer = VoiceAccessLayer::new(&router);
    let parent_scope = ScopeContext::read_only_workspace("u1", "w1");

    // Utterance "check" matches both `check_build` and `check_tests` equally in scope,
    // while `check_production` and `internal_check_probe` are excluded by scope.
    let outcome = layer.discover_utterance("check", &parent_scope);
    let prompt = match outcome {
        DiscoveryOutcome::Ambiguous { candidates, prompt } => {
            let ids: Vec<&str> = candidates.iter().map(|c| c.descriptor.id.as_str()).collect();
            assert_eq!(ids, vec!["check_build", "check_tests"]);
            assert_eq!(prompt.options.len(), 2);
            assert!(prompt.spoken_prompt.contains("1, Check build"));
            assert!(prompt.spoken_prompt.contains("2, Check tests"));
            assert!(prompt.spoken_prompt.contains("compiles the project"));
            assert!(!prompt.spoken_prompt.contains("production"));
            prompt
        }
        other => panic!("expected Ambiguous for `check`, got {other:?}"),
    };

    // Ordinal & numeric replies.
    assert_eq!(
        prompt.select_by_reply("the first one"),
        SelectionOutcome::Selected {
            position: 1,
            entry_id: EntryId::new("check_build").unwrap(),
            spoken_name: "Check build".to_owned(),
        }
    );
    assert_eq!(
        prompt.select_by_reply("number two"),
        SelectionOutcome::Selected {
            position: 2,
            entry_id: EntryId::new("check_tests").unwrap(),
            spoken_name: "Check tests".to_owned(),
        }
    );
    assert_eq!(
        prompt.select_by_reply("last"),
        SelectionOutcome::Selected {
            position: 2,
            entry_id: EntryId::new("check_tests").unwrap(),
            spoken_name: "Check tests".to_owned(),
        }
    );

    // Name/keyword reply.
    assert_eq!(
        prompt.select_by_reply("check build"),
        SelectionOutcome::Selected {
            position: 1,
            entry_id: EntryId::new("check_build").unwrap(),
            spoken_name: "Check build".to_owned(),
        }
    );

    // Out-of-range and unclear replies reprompt without guessing.
    assert!(matches!(
        prompt.select_by_reply("option 5"),
        SelectionOutcome::Unrecognized { .. }
    ));
    assert!(matches!(
        prompt.select_by_reply("maybe something else"),
        SelectionOutcome::Unrecognized { .. }
    ));

    // Explicit cancel or hide declines selection cleanly.
    for cancel_reply in ["cancel", "never mind", "hide that", "don't run either"] {
        assert!(
            matches!(
                prompt.select_by_reply(cancel_reply),
                SelectionOutcome::Cancelled { .. }
            ),
            "expected Cancelled for `{cancel_reply}`"
        );
    }

    // Attenuated delegated child scope excludes `check_tests` (`allow_in_delegated_child = false`),
    // so "check build" / "check" only sees `check_build`!
    let child_scope = parent_scope.attenuate("child-1", &parent_scope);
    let child_outcome = layer.discover_utterance("check", &child_scope);
    match child_outcome {
        DiscoveryOutcome::Ambiguous { candidates, .. } => {
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].descriptor.id.as_str(), "check_build");
        }
        DiscoveryOutcome::ClearMatch { candidate, .. } => {
            assert_eq!(candidate.descriptor.id.as_str(), "check_build");
        }
        other => panic!("expected only check_build in child scope, got {other:?}"),
    }
}

#[test]
fn preflight_parameter_prompting_sensitive_protection_and_confirmations() {
    let (router, calls) = build_sample_router();
    let layer = VoiceAccessLayer::new(&router);
    let write_scope = ScopeContext::read_only_workspace("u1", "w1")
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::LocalMutation);

    // 1. Missing required parameters asks ONE question at a time.
    let missing_all = InvocationRequest::new("inv-1", "write_note", json!({}), write_scope.clone());
    match layer.preflight(&missing_all) {
        VoicePreflightOutcome::NeedsParameter {
            prompt,
            missing_count,
            ..
        } => {
            assert_eq!(missing_count, 3);
            assert_eq!(prompt.field_name, "title");
            assert_eq!(prompt.remaining_missing_count, 2);
            assert!(!prompt.protected_input);
            assert!(prompt.allow_voice_dictation);
        }
        other => panic!("expected NeedsParameter for title, got {other:?}"),
    }

    // 2. Enum missing field speaks allowed choices concisely.
    let missing_enum = InvocationRequest::new(
        "inv-2",
        "write_note",
        json!({"title": "Launch plan"}),
        write_scope.clone(),
    );
    match layer.preflight(&missing_enum) {
        VoicePreflightOutcome::NeedsParameter { prompt, .. } => {
            assert_eq!(prompt.field_name, "format");
            assert_eq!(prompt.choices, vec!["markdown", "plain", "summary"]);
            assert!(prompt.spoken_prompt.contains("markdown, plain, and summary"));
        }
        other => panic!("expected NeedsParameter for format, got {other:?}"),
    }

    // 3. Sensitive required field disables voice dictation (`HERMES.md`: never dictate secrets).
    let missing_secret = InvocationRequest::new(
        "inv-3",
        "write_note",
        json!({"title": "Launch plan", "format": "markdown"}),
        write_scope.clone(),
    );
    match layer.preflight(&missing_secret) {
        VoicePreflightOutcome::NeedsParameter { prompt, .. } => {
            assert_eq!(prompt.field_name, "signing_token");
            assert!(prompt.protected_input);
            assert!(!prompt.allow_voice_dictation);
            assert!(prompt.spoken_prompt.contains("secure field"));
            assert!(prompt.spoken_prompt.contains("instead of saying it aloud"));
        }
        other => panic!("expected protected NeedsParameter, got {other:?}"),
    }

    // 4. Invalid enum value / unknown field produces concise NeedsInputCorrection.
    let bad_enum = InvocationRequest::new(
        "inv-4",
        "write_note",
        json!({"title": "Launch", "format": "pdf", "signing_token": "super-secret-xyz"}),
        write_scope.clone(),
    );
    match layer.preflight(&bad_enum) {
        VoicePreflightOutcome::NeedsInputCorrection { spoken_prompt, .. } => {
            assert!(spoken_prompt.contains("markdown, plain, and summary"));
            assert!(!spoken_prompt.contains("super-secret-xyz"));
        }
        other => panic!("expected NeedsInputCorrection, got {other:?}"),
    }

    // 5. All inputs valid, no ConsentGrant -> NeedsConfirmation with redacted secret preview!
    let secret_value = "tok_live_never_speak_this_999";
    let needs_approval = InvocationRequest::new(
        "inv-5",
        "write_note",
        json!({"title": "Launch plan", "format": "markdown", "signing_token": secret_value}),
        write_scope.clone(),
    );
    match layer.preflight(&needs_approval) {
        VoicePreflightOutcome::NeedsConfirmation { prompt, .. } => {
            assert_eq!(prompt.level, ConfirmationLevel::Standard);
            assert!(prompt.dismiss_declines);
            assert!(prompt.spoken_prompt.contains("Approve writing this note"));
            assert!(
                !prompt.spoken_prompt.contains(secret_value),
                "secret leaked into spoken confirmation prompt"
            );
            let token_preview = prompt
                .parameter_preview
                .iter()
                .find(|p| p.name == "signing_token")
                .unwrap();
            assert!(token_preview.redacted);
            assert_eq!(token_preview.value_preview, "[protected]");
        }
        other => panic!("expected NeedsConfirmation, got {other:?}"),
    }

    // 6. Expired consent triggers ReapproveExpired; elevated scope triggers Elevated.
    let expired_scope = write_scope.clone().with_consent(
        ConsentGrant::new("g-old", "write_note", 100, 500).with_capabilities([
            Capability::ReadWorkspace,
            Capability::WriteWorkspace,
        ]),
    );
    let expired_req = InvocationRequest::new(
        "inv-6",
        "write_note",
        json!({"title": "Launch plan", "format": "markdown", "signing_token": secret_value}),
        expired_scope,
    );
    assert!(matches!(
        layer.preflight(&expired_req),
        VoicePreflightOutcome::NeedsConfirmation {
            prompt: SpokenConfirmationPrompt {
                level: ConfirmationLevel::ReapproveExpired,
                ..
            },
            ..
        }
    ));

    let elevated_scope = ScopeContext::read_only_workspace("u1", "w1")
        .with_scope(ScopeLevel::External)
        .with_capability(Capability::NetworkWrite)
        .with_max_risk(RiskLevel::Privileged);
    let elevated_req =
        InvocationRequest::new("inv-7", "check_production", json!({}), elevated_scope);
    assert!(matches!(
        layer.preflight(&elevated_req),
        VoicePreflightOutcome::NeedsConfirmation {
            prompt: SpokenConfirmationPrompt {
                level: ConfirmationLevel::Elevated,
                ..
            },
            ..
        }
    ));

    // 7. Content drift denial is surfaced clearly.
    let drift_req = InvocationRequest::new("inv-8", "review-diff", json!({}), write_scope.clone())
        .with_expected_content_hash("0".repeat(64));
    match layer.preflight(&drift_req) {
        VoicePreflightOutcome::Denied { notice } => {
            assert_eq!(notice.reason_code, "content_drift");
            assert!(notice.spoken_message.contains("changed"));
        }
        other => panic!("expected Denied(content_drift), got {other:?}"),
    }

    // Dispatching while missing consent must NEVER invoke the underlying handler.
    let dispatch = layer.dispatch_target(
        needs_approval,
        CancellationToken::new(),
        &NoopSpokenProgressSink,
    );
    assert!(matches!(dispatch, VoiceDispatchResult::NeedsConfirmation { .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn spoken_progress_coalescing_cancellation_and_terminal_rendering() {
    let entry_id = EntryId::new("check_build").unwrap();
    let buffer = SpokenProgressBuffer::new(4);
    let adapter = SpokenProgressAdapter::new("Check build", SpokenProgressPolicy::default(), &buffer);

    // Queued & Validating suppressed by default.
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 1, ProgressPhase::Queued, "queued", 0));
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 2, ProgressPhase::Validating, "checking", 5));
    // Starting emits.
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 3, ProgressPhase::Starting, "building crate", 10));
    // Running step 1/4 (25%) emits on phase change.
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 4, ProgressPhase::Running, "compiling", 50).with_steps(1, 4));
    // Rapid noisy Running tick (< 1000ms and < 25% jump) is suppressed.
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 5, ProgressPhase::Running, "still compiling", 200).with_percent(30));
    // Jump to 60% (>= 25% delta) emits!
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 6, ProgressPhase::Running, "linking", 300).with_percent(60));
    // Duplicate identical spoken line is suppressed even after interval.
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 7, ProgressPhase::Running, "linking", 2000).with_percent(60));
    // Cancelling always emits immediately.
    adapter.emit(ProgressUpdate::new("inv-p", entry_id.clone(), 8, ProgressPhase::Cancelling, "stopping", 2050));

    let events = buffer.snapshot();
    assert_eq!(adapter.received_count(), 8);
    assert_eq!(adapter.suppressed_count(), 4);
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].phase, ProgressPhase::Starting);
    assert_eq!(events[1].phase, ProgressPhase::Running);
    assert!(events[1].spoken_text.contains("step 1 of 4"));
    assert_eq!(events[2].phase, ProgressPhase::Running);
    assert!(events[2].spoken_text.contains("60 percent"));
    assert_eq!(events[3].phase, ProgressPhase::Cancelling);
    assert!(events[3].spoken_text.contains("Stopping Check build"));

    // Cancellation feedback across all SideEffectStates.
    let c_none = format_cancellation("Check build", &CancellationReason::VoiceStopInterrupt, SideEffectState::None, false);
    assert!(!c_none.needs_inspection);
    assert!(c_none.spoken_text.contains("Nothing was changed"));

    let c_reverted = format_cancellation("Write note", &CancellationReason::UserRequested, SideEffectState::ConfirmedReverted, true);
    assert!(!c_reverted.needs_inspection);
    assert!(c_reverted.spoken_text.contains("reverted"));
    assert!(c_reverted.spoken_text.contains("Partial output is available"));

    let c_unknown = format_cancellation("Write note", &CancellationReason::Timeout, SideEffectState::Unknown, false);
    assert!(c_unknown.needs_inspection);
    assert!(c_unknown.spoken_text.contains("timed out"));
    assert!(c_unknown.spoken_text.contains("check before retrying"));

    // Terminal outcome rendering preserves Verified vs Unverified vs Failed vs OutcomeUnknown.
    let base_result = |outcome: TerminalOutcome, truncated: bool| InvocationResult {
        invocation_id: "inv-t".to_owned(),
        entry_id: Some(entry_id.clone()),
        requested_target: "check_build".to_owned(),
        entry_version: Some(Version::new(1, 0, 0)),
        entry_kind: Some(EntryKind::Tool),
        outcome,
        progress_emitted: 2,
        elapsed_ms: 42,
        output_truncated: truncated,
    };

    let verified = format_invocation_result(
        &base_result(
            TerminalOutcome::Success {
                output: json!({"ok": true}),
                verification: VerificationStatus::Verified {
                    evidence: vec!["0 errors reported".to_owned()],
                },
                summary: "Build passed".to_owned(),
            },
            true,
        ),
        None,
    );
    assert_eq!(verified.kind, SpokenOutcomeKind::Verified);
    assert!(!verified.needs_inspection);
    assert!(verified.spoken_text.contains("verified"));
    assert!(verified.spoken_text.contains("0 errors reported"));
    assert!(verified.spoken_text.contains("read more"));

    let unverified = format_invocation_result(
        &base_result(
            TerminalOutcome::Success {
                output: json!({"ok": true}),
                verification: VerificationStatus::Unverified {
                    note: "Could not reread output file".to_owned(),
                },
                summary: "Command finished".to_owned(),
            },
            false,
        ),
        None,
    );
    assert_eq!(unverified.kind, SpokenOutcomeKind::SucceededUnverified);
    assert!(unverified.needs_inspection);
    assert!(unverified.spoken_text.contains("unverified"));

    let failed = format_invocation_result(
        &base_result(
            TerminalOutcome::Error {
                code: ExecutionErrorCode::TimedOut,
                message: "exceeded 30 seconds".to_owned(),
                retryable: true,
                details: None,
            },
            false,
        ),
        None,
    );
    assert_eq!(failed.kind, SpokenOutcomeKind::Failed);
    assert!(failed.retryable);
    assert!(failed.spoken_text.contains("timed out"));
    assert!(failed.spoken_text.contains("try again"));

    let unknown = format_invocation_result(
        &base_result(
            TerminalOutcome::OutcomeUnknown {
                message: "Interrupted right after dispatch".to_owned(),
                possible_side_effect: true,
                evidence: vec!["sent request at t=10".to_owned()],
            },
            false,
        ),
        None,
    );
    assert_eq!(unknown.kind, SpokenOutcomeKind::OutcomeUnknown);
    assert!(unknown.needs_inspection);
    assert!(!unknown.retryable);
    assert!(unknown.spoken_text.contains("Outcome unknown"));
    assert!(unknown.spoken_text.contains("check before retrying"));
}

#[test]
fn end_to_end_voice_dispatch_with_consent_cancellation_and_serde() {
    let (router, calls) = build_sample_router();
    let layer = VoiceAccessLayer::new(&router);
    let base_write_scope = ScopeContext::read_only_workspace("u1", "w1")
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::LocalMutation);

    let skill_hash = router
        .registry()
        .get("review-diff")
        .unwrap()
        .skill
        .as_ref()
        .unwrap()
        .content_hash
        .clone()
        .unwrap();

    // 1. Utterance resolves skill clearly, stops at NeedsConfirmation before any execution.
    let progress_buf = SpokenProgressBuffer::new(8);
    let step1 = layer.dispatch_utterance(
        "inv-e2e-1",
        &VoiceLookupRequest::new("please review my changes"),
        json!({}),
        base_write_scope.clone(),
        CancellationToken::new(),
        &progress_buf,
    );
    assert!(matches!(step1, VoiceDispatchResult::NeedsConfirmation { .. }));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // 2. Host attaches fresh, version+hash-pinned ConsentGrant -> executes via router & emits coalesced progress.
    let consented_scope = base_write_scope.with_consent(
        ConsentGrant::new("grant-e2e", "review-diff", 500, 5_000)
            .with_version("1.0.0")
            .with_content_hash(&skill_hash)
            .with_capabilities([
                Capability::ReadWorkspace,
                Capability::WriteWorkspace,
                Capability::SkillRead,
            ]),
    );
    let step2 = layer.dispatch_utterance(
        "inv-e2e-2",
        &VoiceLookupRequest::new("please review my changes"),
        json!({}),
        consented_scope.clone(),
        CancellationToken::new(),
        &progress_buf,
    );
    match &step2 {
        VoiceDispatchResult::Completed { candidate, response } => {
            assert_eq!(candidate.id.as_str(), "review-diff");
            assert!(response.result.is_verified());
            assert_eq!(response.spoken.kind, SpokenOutcomeKind::Verified);
            assert!(response.spoken.spoken_text.contains("Review diff verified"));
            // Handler emitted 6 raw updates; Validating + rapid noisy tick suppressed.
            assert_eq!(response.progress_received, 6);
            assert_eq!(response.progress_suppressed, 2);
            assert_eq!(progress_buf.len(), 4);
        }
        other => panic!("expected Completed after host consent, got {other:?}"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 3. Pre-cancelled token via voice stop interrupt returns Cancelled cleanly without invoking handler.
    let cancel = CancellationToken::new();
    cancel.cancel(CancellationReason::VoiceStopInterrupt);
    let step3 = layer.dispatch_utterance(
        "inv-e2e-3",
        &VoiceLookupRequest::new("please review my changes"),
        json!({}),
        consented_scope,
        cancel,
        &NoopSpokenProgressSink,
    );
    match &step3 {
        VoiceDispatchResult::Completed { response, .. } => {
            assert!(response.result.is_cancelled());
            assert_eq!(response.spoken.kind, SpokenOutcomeKind::Cancelled);
            assert!(response.spoken.spoken_text.contains("Stopped Review diff"));
            assert!(response.spoken.spoken_text.contains("Nothing was changed"));
        }
        other => panic!("expected Completed(Cancelled), got {other:?}"),
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 4. Selecting an option from disambiguation does NOT grant approval (`HERMES.md`: choice != approval).
    let choice_dispatch = layer.dispatch_selected(
        "inv-e2e-4",
        &EntryId::new("review-diff").unwrap(),
        json!({}),
        ScopeContext::read_only_workspace("u1", "w1")
            .with_capability(Capability::WriteWorkspace)
            .with_max_risk(RiskLevel::LocalMutation),
        CancellationToken::new(),
        &NoopSpokenProgressSink,
    );
    assert!(matches!(
        choice_dispatch,
        VoiceDispatchResult::NeedsConfirmation { .. }
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 5. Serde round-trip check for top-level VoiceDispatchResult envelope.
    let encoded = serde_json::to_string(&step2).expect("serialize VoiceDispatchResult");
    let decoded: VoiceDispatchResult =
        serde_json::from_str(&encoded).expect("deserialize VoiceDispatchResult");
    assert_eq!(decoded, step2);
}
