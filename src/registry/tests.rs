use super::*;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn sample_read_tool() -> Descriptor {
    let input = Schema::object()
        .with_description("Read a workspace text file.")
        .required_property(
            "path",
            Schema::string()
                .with_description("Workspace-relative file path")
                .with_spoken_prompt("Which file should I read?")
                .with_length_bounds(Some(1), Some(240)),
        )
        .property(
            "max_lines",
            Schema::integer()
                .with_description("Maximum lines to read")
                .with_numeric_bounds(Some(1.0), Some(2000.0))
                .with_default(json!(200)),
        );
    let output = Schema::object()
        .required_property("content", Schema::string())
        .required_property("truncated", Schema::boolean());
    Descriptor::tool(
        EntryId::new("read_file").unwrap(),
        Version::new(1, 0, 0),
        "Read UTF-8 text from a file in the active workspace.",
        ScopeRequirement::workspace_read(),
    )
    .with_toolset("file")
    .with_tag("files")
    .with_tag("read")
    .with_alias("cat_file")
    .with_trigger("read file")
    .with_input_schema(input)
    .with_output_schema(output)
    .with_voice(VoiceMetadata {
        spoken_name: "read file".into(),
        spoken_summary: "Read a file inside the current workspace.".into(),
        spoken_aliases: vec!["open file".into(), "inspect file".into()],
        confirmation_phrase: None,
        disambiguation_hint: Some("workspace file reader".into()),
    })
}

fn sample_write_tool() -> Descriptor {
    let input = Schema::object()
        .required_property(
            "path",
            Schema::string()
                .with_spoken_prompt("Which file should I write?")
                .with_length_bounds(Some(1), Some(240)),
        )
        .required_property("content", Schema::string().with_length_bounds(Some(1), Some(12288)));
    let output = Schema::object().required_property("bytes_written", Schema::integer());
    Descriptor::tool(
        EntryId::new("write_file").unwrap(),
        Version::new(1, 2, 0),
        "Write UTF-8 text to a file in the active workspace.",
        ScopeRequirement::workspace_write(),
    )
    .with_toolset("file")
    .with_tag("files")
    .with_tag("write")
    .with_input_schema(input)
    .with_output_schema(output)
}

fn sample_terminal_tool() -> Descriptor {
    Descriptor::tool(
        EntryId::new("run_command").unwrap(),
        Version::new(1, 0, 0),
        "Execute a reviewed local program inside the workspace.",
        ScopeRequirement::elevated(ScopeLevel::Machine, Capability::ExecuteProcess),
    )
    .with_toolset("terminal")
    .with_tag("process")
    .with_input_schema(
        Schema::object().required_property(
            "program",
            Schema::string_enum(["cargo", "git", "rustc"])
                .with_description("Reviewed executable name")
                .with_spoken_prompt("Which program should run?"),
        ),
    )
}

fn sample_web_search_tool() -> Descriptor {
    Descriptor::tool(
        EntryId::new("web_search").unwrap(),
        Version::new(1, 0, 0),
        "Search public web sources with citations.",
        ScopeRequirement::read_only(ScopeLevel::Turn)
            .with_capability(Capability::NetworkRead)
            .with_allow_in_untrusted_context(true),
    )
    .with_toolset("web")
    .with_toolset("search")
    .with_tag("research")
}

#[test]
fn entry_id_and_version_validation_and_ordering() {
    for valid in [
        "read_file",
        "chat-summarizer",
        "mcp__github__list_issues",
        "a",
        "ns.v2:tool-1",
    ] {
        assert!(EntryId::new(valid).is_ok(), "{valid}");
    }
    for invalid in [
        "",
        "ReadFile",
        "1tool",
        "-leading",
        "trailing-",
        "a..b",
        "dir/tool",
        "dir\\tool",
        "has space",
        "bad\0null",
        &"a".repeat(129),
    ] {
        assert!(EntryId::new(invalid).is_err(), "{invalid}");
    }

    let v_alpha = Version::parse("v1.0.0-alpha.1").unwrap();
    let v_beta = Version::parse("1.0.0-beta.1").unwrap();
    let v_release = Version::parse("1.0.0").unwrap();
    let v_patch = Version::parse("1.0.1").unwrap();
    assert!(v_alpha < v_beta);
    assert!(v_beta < v_release);
    assert!(v_release < v_patch);
    assert_eq!(v_alpha.to_string(), "1.0.0-alpha.1");
    assert!(Version::parse("1.0").is_err());
    assert!(Version::parse("1.0.0.1").is_err());
    assert!(Version::parse("1.0.0-").is_err());
}

#[test]
fn vercel_v2_content_hash_matches_official_test_vectors_and_exclusions() {
    let empty: [(&str, &[u8]); 0] = [];
    assert_eq!(
        compute_bundle_content_hash(&empty).unwrap(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        compute_bundle_content_hash(&[("SKILL.md", b"# hi\n".as_slice())]).unwrap(),
        "93c36952d8843b33e68ae970ebabcc03e1687c9bb0dd1ecaf357060318952f55"
    );
    assert_eq!(
        compute_bundle_content_hash(&[
            ("docs/b.md", b"b\n".as_slice()),
            ("SKILL.md", b"a\n".as_slice()),
        ])
        .unwrap(),
        "b22c4d22aa319d2924312fa18fcbfedc88fa89c74dbd8f298c683e1caf7b7f24"
    );

    // CRLF normalization on text files and skipping excluded metadata/cache files.
    let with_crlf_and_excluded = compute_bundle_content_hash(&[
        ("SKILL.md", b"a\r\n".as_slice()),
        ("docs\\b.md", b"b\r\n".as_slice()),
        ("metadata.json", b"{}".as_slice()),
        (".git/HEAD", b"ref: refs/heads/main\n".as_slice()),
        ("__pycache__/mod.pyc", b"ignored".as_slice()),
    ])
    .unwrap();
    assert_eq!(
        with_crlf_and_excluded,
        "b22c4d22aa319d2924312fa18fcbfedc88fa89c74dbd8f298c683e1caf7b7f24"
    );

    // Binary file containing NUL keeps CRLF bytes untouched.
    let bin_crlf = compute_bundle_content_hash(&[("assets/raw.bin", b"\x00\r\n".as_slice())]).unwrap();
    let bin_lf = compute_bundle_content_hash(&[("assets/raw.bin", b"\x00\n".as_slice())]).unwrap();
    assert_ne!(bin_crlf, bin_lf);

    // Unsafe traversal paths rejected.
    assert!(compute_bundle_content_hash(&[("../escape.md", b"x".as_slice())]).is_err());
    assert!(compute_bundle_content_hash(&[("/etc/passwd", b"x".as_slice())]).is_err());
}

#[test]
fn skill_frontmatter_and_universal_manifest_conversion() {
    let md = "\u{feff}---\n\
name: code-review-helper\n\
description: Review Rust diffs for safety and clarity.\n\
version: 2.1.0\n\
license: MIT\n\
category: software-development\n\
platforms: [macos, windows]\n\
tags:\n  - rust\n  - review\n\
triggers:\n  - review my diff\n\
aliases: [diff-reviewer]\n\
allowed-tools: read_file, search_files\n\
compatibility: [hermes, vercel-skills]\n\
metadata:\n  internal: true\n  author: burnos\n\
---\n\n# Steps\n1. Inspect changes.\n";

    let files = [
        ("SKILL.md", md.as_bytes()),
        ("references/checklist.md", b"- Check bounds\n".as_slice()),
        ("scripts/lint.sh", b"#!/bin/sh\n".as_slice()),
    ];
    let desc = Descriptor::from_skill_markdown(
        md,
        Some(&files),
        OriginSource::VercelSkills {
            source: "local/code-review-helper".into(),
            source_type: "local".into(),
            commit: None,
            skill_path: Some("skills/code-review-helper".into()),
            hash_scope: ContentHashScope::Folder,
        },
        ScopeRequirement::read_only(ScopeLevel::Workspace).with_capability(Capability::SkillRead),
    )
    .unwrap();

    desc.validate().unwrap();
    assert_eq!(desc.id.as_str(), "code-review-helper");
    assert_eq!(desc.version, Version::new(2, 1, 0));
    assert_eq!(desc.kind, EntryKind::Skill);
    assert!(desc.discovery.internal);
    assert!(desc.discovery.platforms.contains(&PlatformTarget::MacOs));
    assert!(desc.discovery.platforms.contains(&PlatformTarget::Windows));
    assert!(!desc.discovery.platforms.contains(&PlatformTarget::Linux));
    let bundle = desc.skill.as_ref().unwrap();
    assert!(bundle.has_scripts);
    assert_eq!(bundle.supporting_files.len(), 2);
    assert!(bundle.declared_allowed_tools.contains("read_file"));
    assert!(bundle.declared_allowed_tools.contains("search_files"));
    assert_eq!(
        bundle.content_hash.as_deref(),
        Some(compute_bundle_content_hash(&files).unwrap().as_str())
    );

    // Universal AI Skills Library manifest conversion.
    let manifest_json = json!({
        "name": "chat-summarizer",
        "directory": "skills/chat-summarizer",
        "description": "Generate a concise summary of the active conversation.",
        "aliases": ["session-summary", "chat-recap"],
        "has_scripts": true,
        "scripts": ["scripts/format_summary.py"],
        "tags": ["summary", "handoff"]
    });
    let entry: UniversalManifestEntry = serde_json::from_value(manifest_json).unwrap();
    let universal_desc = entry
        .into_descriptor(
            "universal-ai-skills-library",
            Version::new(2, 6, 0),
            ScopeRequirement::read_only(ScopeLevel::Turn).with_capability(Capability::SkillRead),
        )
        .unwrap();
    universal_desc.validate().unwrap();
    assert!(universal_desc.skill.as_ref().unwrap().has_scripts);
    assert!(universal_desc.discovery.aliases.contains("session-summary"));
}

#[test]
fn schema_definition_and_value_validation_rejects_invalid_and_unknown_fields() {
    // 1. Structural schema errors.
    let mut undeclared_req = Schema::object().property("path", Schema::string());
    undeclared_req.required.push("missing_prop".into());
    assert!(undeclared_req.validate_definition().is_err());

    let mut dup_req = Schema::object().required_property("path", Schema::string());
    dup_req.required.push("path".into());
    assert!(dup_req.validate_definition().is_err());

    let bad_bounds = Schema::string().with_length_bounds(Some(10), Some(2));
    assert!(bad_bounds.validate_definition().is_err());

    let nan_bounds = Schema::number().with_numeric_bounds(Some(f64::NAN), Some(10.0));
    assert!(nan_bounds.validate_definition().is_err());

    let bad_enum = Schema::integer().with_enum(vec![json!("not-an-int")]);
    assert!(bad_enum.validate_definition().is_err());

    let bad_default = Schema::integer()
        .with_numeric_bounds(Some(1.0), Some(5.0))
        .with_default(json!(99));
    assert!(bad_default.validate_definition().is_err());

    // Excess depth fails.
    let mut deep = Schema::string();
    for _ in 0..=MAX_SCHEMA_DEPTH + 1 {
        deep = Schema::array(deep);
    }
    assert!(deep.validate_definition().is_err());

    // 2. Runtime payload validation.
    let schema = Schema::object()
        .required_property(
            "name",
            Schema::string()
                .with_length_bounds(Some(2), Some(4))
                .with_spoken_prompt("What is the name?"),
        )
        .required_property(
            "mode",
            Schema::string_enum(["fast", "thorough"]).with_spoken_prompt("Fast or thorough?"),
        )
        .property(
            "count",
            Schema::integer().with_numeric_bounds(Some(1.0), Some(10.0)),
        )
        .property(
            "secret_pin",
            Schema::string().with_sensitive(true),
        );
    schema.validate_definition().unwrap();

    // Unicode char length: "café" is 4 chars (5 UTF-8 bytes) -> valid for max_length 4!
    assert!(
        schema
            .validate_value(&json!({"name": "café", "mode": "fast", "count": 3}))
            .is_ok()
    );
    // Reject float for integer.
    assert!(
        schema
            .validate_value(&json!({"name": "ok", "mode": "fast", "count": 1.5}))
            .is_err()
    );
    // Reject unknown property on closed object.
    let unknown_err = schema
        .validate_value(&json!({"name": "ok", "mode": "fast", "extra": true}))
        .unwrap_err();
    assert!(matches!(
        unknown_err[0].kind,
        ValidationErrorKind::UnknownProperty { ref field, .. } if field == "extra"
    ));

    // Missing required fields preserve spoken prompts and choices.
    let missing = schema.missing_required_fields(&json!({"name": "ok"}));
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].name, "mode");
    assert_eq!(missing[0].spoken_prompt.as_deref(), Some("Fast or thorough?"));
    assert_eq!(missing[0].enum_values, vec![json!("fast"), json!("thorough")]);

    // Sensitive field tracking.
    assert_eq!(schema.sensitive_field_paths(), vec!["$.secret_pin"]);

    // Hermes OpenAI-function schema export.
    let fn_schema = sample_read_tool().to_hermes_function_schema();
    assert_eq!(fn_schema["type"], "function");
    assert_eq!(fn_schema["function"]["name"], "read_file");
    assert_eq!(fn_schema["function"]["parameters"]["additionalProperties"], false);
}

#[test]
fn registry_handles_registration_duplicates_aliases_reserved_ids_limits_and_batches() {
    let mut reg = Registry::with_limits(RegistryLimits {
        max_entries: 3,
        max_aliases_per_entry: 2,
        max_toolsets: 4,
        max_list_results: 2,
    });

    let read = sample_read_tool();
    reg.register(read.clone()).unwrap();
    assert_eq!(reg.len(), 1);
    assert_eq!(reg.get("read_file").unwrap().id.as_str(), "read_file");
    assert_eq!(reg.resolve("CAT_FILE").unwrap().id.as_str(), "read_file");

    // Duplicate canonical ID rejected.
    assert_eq!(
        reg.register(read.clone()),
        Err(RegistryError::DuplicateId {
            id: "read_file".into()
        })
    );

    // Alias colliding with existing alias rejected.
    let alias_clash = Descriptor::tool(
        EntryId::new("other_reader").unwrap(),
        Version::new(1, 0, 0),
        "Another reader.",
        ScopeRequirement::workspace_read(),
    )
    .with_alias("cat_file");
    assert!(matches!(
        reg.register(alias_clash),
        Err(RegistryError::AliasConflict { .. })
    ));

    // New ID colliding with existing alias rejected.
    let id_clashes_alias = Descriptor::tool(
        EntryId::new("cat_file").unwrap(),
        Version::new(1, 0, 0),
        "Clashes with alias.",
        ScopeRequirement::workspace_read(),
    );
    assert!(matches!(
        reg.register(id_clashes_alias),
        Err(RegistryError::AliasConflict { .. })
    ));

    // Non-builtin cannot claim reserved progressive discovery bridge IDs.
    let hijacked_bridge = Descriptor::tool(
        EntryId::new("tool_search").unwrap(),
        Version::new(1, 0, 0),
        "External override attempt.",
        ScopeRequirement::read_only(ScopeLevel::Turn),
    )
    .with_origin(OriginSource::McpExternal {
        server_id: "untrusted".into(),
        account_label: None,
    });
    assert_eq!(
        reg.register(hijacked_bridge),
        Err(RegistryError::ReservedId {
            id: "tool_search".into()
        })
    );

    // Invalid schema inside descriptor is rejected during registration.
    let mut bad_schema = Schema::object();
    bad_schema.required.push("ghost".into());
    let invalid_desc = Descriptor::tool(
        EntryId::new("broken_tool").unwrap(),
        Version::new(1, 0, 0),
        "Broken schema.",
        ScopeRequirement::workspace_read(),
    )
    .with_input_schema(bad_schema);
    assert!(matches!(
        reg.register(invalid_desc),
        Err(RegistryError::InvalidDescriptor(_))
    ));

    // Skill metadata consistency check: script file requires has_scripts = true.
    let mut bad_skill = Descriptor::skill(
        EntryId::new("bad-skill").unwrap(),
        Version::new(1, 0, 0),
        "Inconsistent script flag.",
        ScopeRequirement::read_only(ScopeLevel::Turn),
    );
    bad_skill.skill = Some(SkillBundleMetadata {
        has_scripts: false,
        supporting_files: vec![SupportingFileRef {
            relative_path: "scripts/run.sh".into(),
            kind: SupportFileKind::Script,
            byte_len: 12,
            sha256: None,
            executable: true,
        }],
        ..SkillBundleMetadata::default()
    });
    assert!(matches!(
        reg.register(bad_skill),
        Err(RegistryError::InvalidDescriptor(_))
    ));

    // Atomic batch rollback: second entry fails capacity / duplicate, first is NOT retained.
    let batch_err = reg.register_batch(vec![sample_write_tool(), sample_write_tool()]);
    assert!(matches!(batch_err, Err(RegistryError::DuplicateId { .. })));
    assert_eq!(reg.len(), 1);
    assert!(!reg.contains("write_file"));

    // Register up to capacity (3), then fourth overflows.
    reg.register_batch(vec![sample_write_tool(), sample_web_search_tool()])
        .unwrap();
    assert_eq!(reg.len(), 3);
    assert_eq!(
        reg.register(sample_terminal_tool()),
        Err(RegistryError::CapacityExceeded { max_entries: 3 })
    );

    // Unregister clears both entry and alias.
    let removed = reg.unregister("read_file").unwrap();
    assert_eq!(removed.id.as_str(), "read_file");
    assert!(reg.resolve("cat_file").is_none());
    assert_eq!(reg.len(), 2);
}

#[test]
fn toolset_expansion_cycle_detection_and_scope_filtering() {
    let mut reg = Registry::new();
    let md_internal = "---\nname: internal-audit\ndescription: Internal diagnostic skill.\nmetadata:\n  internal: true\n---\nBody\n";
    let internal_skill = Descriptor::from_skill_markdown::<&str, &[u8]>(
        md_internal,
        None,
        OriginSource::LocalWorkspace {
            relative_path: "skills/internal-audit".into(),
        },
        ScopeRequirement::read_only(ScopeLevel::Workspace).with_capability(Capability::SkillRead),
    )
    .unwrap()
    .with_toolset("skills");

    let mac_only = Descriptor::tool(
        EntryId::new("macos_focus").unwrap(),
        Version::new(1, 0, 0),
        "Inspect active macOS window.",
        ScopeRequirement::read_only(ScopeLevel::Workspace)
            .with_capability(Capability::ReadWorkspace),
    )
    .with_platform(PlatformTarget::MacOs)
    .with_toolset("desktop_ui");

    reg.register_batch(vec![
        sample_read_tool(),
        sample_write_tool(),
        sample_terminal_tool(),
        sample_web_search_tool(),
        internal_skill,
        mac_only,
    ])
    .unwrap();

    // Composite toolsets + cycle rejection.
    reg.register_toolset(
        ToolsetDefinition::new("coding", "Workspace coding bundle")
            .with_include("file")
            .with_include("search"),
    )
    .unwrap();
    reg.register_toolset(ToolsetDefinition::new("file", "File tools"))
        .unwrap();
    assert!(matches!(
        reg.register_toolset(
            ToolsetDefinition::new("cyclic", "Bad").with_include("cyclic")
        ),
        Err(RegistryError::ToolsetCycle { .. })
    ));
    reg.register_toolset(ToolsetDefinition::new("tier_a", "A").with_include("tier_b"))
        .unwrap();
    assert!(matches!(
        reg.register_toolset(ToolsetDefinition::new("tier_b", "B").with_include("tier_a")),
        Err(RegistryError::ToolsetCycle { .. })
    ));

    let coding_members = reg.resolve_toolset_members("coding").unwrap();
    assert!(coding_members.contains(&EntryId::new("read_file").unwrap()));
    assert!(coding_members.contains(&EntryId::new("write_file").unwrap()));
    assert!(coding_members.contains(&EntryId::new("web_search").unwrap()));
    assert!(!coding_members.contains(&EntryId::new("run_command").unwrap()));

    // 1. Read-only workspace scope sees read_file & macos_focus (on macOS), NOT write_file, run_command, web_search, or internal skill.
    let ro_scope = ScopeContext::read_only_workspace("agent-1", "proj-a")
        .with_platform(Some(PlatformTarget::Windows));
    let listing = reg.list_for_scope(&ro_scope, &ListQuery::all());
    let ids: Vec<&str> = listing.entries.iter().map(|e| e.descriptor.id.as_str()).collect();
    assert_eq!(ids, vec!["read_file"]);

    // 2. Enabling `coding` while strictly disabling `file` leaves only `web_search` (when NetworkRead is granted).
    let coding_no_file = ScopeContext::read_only_workspace("agent-1", "proj-a")
        .with_capability(Capability::NetworkRead)
        .with_enabled_toolset("coding")
        .with_disabled_toolset("file");
    let listing = reg.list_for_scope(&coding_no_file, &ListQuery::all());
    let ids: Vec<&str> = listing.entries.iter().map(|e| e.descriptor.id.as_str()).collect();
    assert_eq!(ids, vec!["web_search"]);
    assert!(matches!(
        reg.explain_scope("read_file", &coding_no_file),
        Some(ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ToolsetDisabled { ref toolset },
            ..
        })) if toolset == "file"
    ));

    // 3. Untrusted context sees only allow_in_untrusted_context tools.
    let untrusted = ScopeContext::untrusted("webhook-1");
    let listing = reg.list_for_scope(&untrusted, &ListQuery::all());
    let ids: Vec<&str> = listing.entries.iter().map(|e| e.descriptor.id.as_str()).collect();
    assert_eq!(ids, vec!["web_search"]);

    // 4. Internal skills appear only when allow_internal_skills == true.
    let with_internal = ro_scope.clone().with_allow_internal_skills(true);
    let skills = reg.list_for_scope(&with_internal, &ListQuery::skills());
    assert_eq!(skills.entries.len(), 1);
    assert_eq!(skills.entries[0].descriptor.id.as_str(), "internal-audit");

    // 5. Elevated scope discovery marks approval_required == true, and invocation enforces ConsentGrant.
    let writer_scope = ScopeContext::read_only_workspace("agent-1", "proj-a")
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::LocalMutation);
    let discovery = reg.explain_scope("write_file", &writer_scope).unwrap();
    assert!(discovery.is_allowed());
    assert!(discovery.requires_approval());

    // Without consent -> ApprovalRequired.
    let no_grant = reg
        .evaluate_invocation_scope("write_file", &writer_scope, 1_000)
        .unwrap();
    assert!(matches!(
        no_grant,
        ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ApprovalRequired {
                policy: ApprovalPolicy::PerInvocation
            },
            ..
        })
    ));

    // With valid consent -> Allowed; once expired -> ConsentExpired; version mismatch -> ConsentVersionMismatch.
    let grant = ConsentGrant::new("g-1", "write_file", 900, 2_000)
        .with_version("1.2.0")
        .with_capabilities([Capability::ReadWorkspace, Capability::WriteWorkspace]);
    let approved_scope = writer_scope.clone().with_consent(grant);
    assert!(
        reg.evaluate_invocation_scope("write_file", &approved_scope, 1_500)
            .unwrap()
            .is_allowed()
    );
    assert!(matches!(
        reg.evaluate_invocation_scope("write_file", &approved_scope, 2_000)
            .unwrap(),
        ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ConsentExpired { .. },
            ..
        })
    ));

    // ElevatedConfirmation rejects unconfirmed grant.
    let machine_scope = ScopeContext::read_only_workspace("agent-1", "proj-a")
        .with_scope(ScopeLevel::Machine)
        .with_capability(Capability::ExecuteProcess)
        .with_max_risk(RiskLevel::Elevated)
        .with_consent(
            ConsentGrant::new("g-weak", "run_command", 100, 5_000)
                .with_capabilities([Capability::ExecuteProcess]),
        );
    assert!(matches!(
        reg.evaluate_invocation_scope("run_command", &machine_scope, 1_000)
            .unwrap(),
        ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ElevatedConfirmationRequired,
            ..
        })
    ));
    let elevated_scope = machine_scope.with_consent(
        ConsentGrant::new("g-strong", "run_command", 100, 5_000)
            .with_capabilities([Capability::ExecuteProcess])
            .with_elevated_confirmed(true),
    );
    assert!(
        reg.evaluate_invocation_scope("run_command", &elevated_scope, 1_000)
            .unwrap()
            .is_allowed()
    );

    // 6. Delegated child attenuation NEVER enlarges scope/capabilities/risk or inherits consent grants.
    let child_attempt = ScopeContext::read_only_workspace("child", "other-proj")
        .with_profile("other-profile")
        .with_scope(ScopeLevel::Machine)
        .with_capability(Capability::ExecuteProcess)
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::Privileged);
    let attenuated = approved_scope
        .clone()
        .with_profile("primary-profile")
        .attenuate("worker-1", &child_attempt);
    assert!(attenuated.is_delegated_child);
    assert_eq!(attenuated.profile_id.as_deref(), Some("primary-profile"));
    assert_eq!(attenuated.workspace_id.as_deref(), Some("proj-a"));
    assert_eq!(attenuated.max_risk, RiskLevel::LocalMutation);
    assert!(!attenuated.granted_capabilities.contains(&Capability::ExecuteProcess));
    assert!(!attenuated.allowed_scopes.contains(&ScopeLevel::Machine));
    assert!(attenuated.consent_grants.is_empty());

    // 7. Skill content hash verification & consent hash drift rejection.
    let skill_hash = reg
        .get("internal-audit")
        .unwrap()
        .skill
        .as_ref()
        .unwrap()
        .content_hash
        .clone()
        .unwrap();
    assert!(reg.verify_skill_hash("internal-audit", &skill_hash).unwrap());
    assert!(!reg.verify_skill_hash("internal-audit", &"0".repeat(64)).unwrap());
    assert!(matches!(
        reg.verify_skill_hash("read_file", &skill_hash),
        Err(RegistryError::NotASkill { .. })
    ));
}

#[test]
fn cancellation_token_is_idempotent_hierarchical_and_thread_safe() {
    let parent = CancellationToken::new();
    let child = parent.child();
    let flag = child.cancel_flag();
    assert!(!parent.is_cancelled());
    assert!(!child.is_cancelled());
    assert!(!flag.load(Ordering::Acquire));

    let fired = Arc::new(AtomicUsize::new(0));
    let fired_clone = Arc::clone(&fired);
    child.on_cancel(move |_| {
        fired_clone.fetch_add(1, Ordering::SeqCst);
    });

    // Concurrent cancel race on parent: exactly one caller wins.
    let winners = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|s| {
        for _ in 0..8 {
            let tok = parent.clone();
            let w = Arc::clone(&winners);
            s.spawn(move || {
                if tok.cancel(CancellationReason::VoiceStopInterrupt) {
                    w.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(winners.load(Ordering::SeqCst), 1);
    assert!(!parent.cancel(CancellationReason::Timeout));
    assert_eq!(parent.reason(), Some(CancellationReason::VoiceStopInterrupt));
    assert!(child.is_cancelled());
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(child.reason(), Some(CancellationReason::ParentCancelled));
    assert_eq!(fired.load(Ordering::SeqCst), 1);

    // Registering callback on already-cancelled token fires immediately.
    let immediate = Arc::new(AtomicUsize::new(0));
    let immediate_clone = Arc::clone(&immediate);
    child.on_cancel(move |_| {
        immediate_clone.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(immediate.load(Ordering::SeqCst), 1);

    // Child created from already-cancelled parent starts cancelled.
    let late_child = parent.child();
    assert_eq!(late_child.reason(), Some(CancellationReason::ParentCancelled));

    // Cancelling an independent child does NOT cancel its parent.
    let p2 = CancellationToken::new();
    let c2 = p2.child();
    assert!(c2.cancel(CancellationReason::UserRequested));
    assert!(!p2.is_cancelled());
}

#[test]
fn progress_buffer_bounds_events_and_router_trait_is_object_safe() {
    struct ContractStubRouter {
        registry: Registry,
        limits: RouterLimits,
    }

    impl ToolSkillRouter for ContractStubRouter {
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
            match self.registry.explain_scope(desc.id.as_str(), scope).unwrap() {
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
                && expected != &desc.version
            {
                return PreflightOutcome::VersionMismatch {
                    descriptor: desc.clone(),
                    expected: expected.clone(),
                    actual: desc.version.clone(),
                };
            }
            let decision = self
                .registry
                .evaluate_invocation_scope(desc.id.as_str(), &request.scope, 1_000)
                .unwrap();
            let matched_grant_id = match decision {
                ScopeDecision::Allowed {
                    matched_grant_id, ..
                } => matched_grant_id,
                ScopeDecision::Denied(denial) => {
                    return if matches!(
                        denial.reason,
                        ScopeDenialReason::ApprovalRequired { .. }
                            | ScopeDenialReason::ElevatedConfirmationRequired
                    ) {
                        PreflightOutcome::NeedsApproval {
                            descriptor: desc.clone(),
                            denial,
                        }
                    } else {
                        PreflightOutcome::ScopeDenied {
                            descriptor: desc.clone(),
                            denial,
                        }
                    };
                }
            };
            if let Err(errors) = desc.validate_input(&request.input) {
                return PreflightOutcome::NeedsInput {
                    descriptor: desc.clone(),
                    missing_required: desc.input_schema.missing_required_fields(&request.input),
                    validation_errors: errors,
                };
            }
            PreflightOutcome::Ready {
                descriptor: desc.clone(),
                matched_grant_id,
            }
        }

        fn invoke(
            &self,
            request: InvocationRequest,
            cancel: CancellationToken,
            progress: &dyn ProgressSink,
        ) -> InvocationResult {
            let Some(desc) = self.registry.resolve(&request.target) else {
                return InvocationResult {
                    invocation_id: request.invocation_id,
                    entry_id: None,
                    requested_target: request.target.clone(),
                    entry_version: None,
                    entry_kind: None,
                    outcome: TerminalOutcome::NotFound {
                        requested_id: request.target,
                    },
                    progress_emitted: 0,
                    elapsed_ms: 0,
                    output_truncated: false,
                };
            };
            let ctx = ExecutionContext::new(
                &request.invocation_id,
                desc,
                &request.scope,
                &cancel,
                progress,
                self.limits.default_max_output_bytes,
                self.limits.default_max_steps,
            );
            ctx.emit_progress(ProgressPhase::Starting, Some(0), Some(2), "Starting", 10);
            ctx.emit_progress(ProgressPhase::Running, Some(1), Some(2), "Reading", 20);
            ctx.emit_progress(ProgressPhase::Verifying, Some(2), Some(2), "Verified", 30);
            let progress_emitted = ctx.progress_emitted();
            InvocationResult {
                invocation_id: request.invocation_id,
                entry_id: Some(desc.id.clone()),
                requested_target: request.target,
                entry_version: Some(desc.version.clone()),
                entry_kind: Some(desc.kind),
                outcome: TerminalOutcome::Success {
                    output: json!({"content": "hello", "truncated": false}),
                    verification: VerificationStatus::Verified {
                        evidence: vec!["read 5 bytes".into()],
                    },
                    summary: "Read hello.txt".into(),
                },
                progress_emitted,
                elapsed_ms: 20,
                output_truncated: false,
            }
        }
    }

    let mut reg = Registry::new();
    reg.register(sample_read_tool()).unwrap();
    let stub = ContractStubRouter {
        registry: reg,
        limits: RouterLimits::default(),
    };
    let router: &dyn ToolSkillRouter = &stub;
    let scope = ScopeContext::read_only_workspace("voice-user", "proj-1");

    let catalog = router.discover(&scope, &ListQuery::all().with_text_query("open file"));
    assert_eq!(catalog.entries.len(), 1);
    assert_eq!(catalog.entries[0].descriptor.id.as_str(), "read_file");

    let missing_req = InvocationRequest::new("inv-1", "cat_file", json!({}), scope.clone());
    assert!(matches!(
        router.preflight(&missing_req),
        PreflightOutcome::NeedsInput { ref missing_required, .. } if missing_required.len() == 1
    ));

    let valid_req = InvocationRequest::new(
        "inv-2",
        "cat_file",
        json!({"path": "hello.txt"}),
        scope,
    );
    assert!(matches!(
        router.preflight(&valid_req),
        PreflightOutcome::Ready { .. }
    ));

    let buf = BoundedProgressBuffer::new(2);
    let result = router.invoke(valid_req, CancellationToken::new(), &buf);
    assert!(result.is_success());
    assert!(result.is_verified());
    assert_eq!(result.status_label(), "verified");
    assert_eq!(result.progress_emitted, 3);
    assert_eq!(buf.len(), 2);
    assert_eq!(buf.dropped_count(), 1);
    let snaps = buf.snapshot();
    assert_eq!(snaps[0].sequence, 2);
    assert_eq!(snaps[0].percent, Some(50));
    assert_eq!(snaps[1].sequence, 3);
    assert_eq!(snaps[1].percent, Some(100));

    // Verify serde round-trip for InvocationResult + OutcomeUnknown state.
    let unknown = InvocationResult {
        invocation_id: "inv-3".into(),
        entry_id: Some(EntryId::new("read_file").unwrap()),
        requested_target: "read_file".into(),
        entry_version: Some(Version::new(1, 0, 0)),
        entry_kind: Some(EntryKind::Tool),
        outcome: TerminalOutcome::OutcomeUnknown {
            message: "Interrupted after dispatch".into(),
            possible_side_effect: true,
            evidence: vec!["dispatched at t=10".into()],
        },
        progress_emitted: 1,
        elapsed_ms: 50,
        output_truncated: false,
    };
    assert!(unknown.is_outcome_unknown());
    assert_eq!(unknown.status_label(), "outcome_unknown");
    let encoded = serde_json::to_string(&unknown).unwrap();
    let decoded: InvocationResult = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, unknown);
    let _unused: BTreeSet<String> = BTreeSet::new();
}

#[test]
fn utf8_clipping_bounds_version_checks_hard_limits_and_error_serde() {
    // 1. Long descriptions & progress messages clip strictly within UTF-8 byte limits.
    let long_desc = "a".repeat(300);
    let tool = Descriptor::tool(
        EntryId::new("long_desc_tool").unwrap(),
        Version::new(1, 0, 0),
        long_desc,
        ScopeRequirement::workspace_read(),
    );
    assert!(tool.voice.spoken_summary.len() <= super::descriptor::MAX_SPOKEN_SUMMARY_LEN);
    tool.validate().unwrap();

    let long_msg = "x".repeat(400);
    let progress = ProgressUpdate::new(
        "inv-clip",
        EntryId::new("long_desc_tool").unwrap(),
        1,
        ProgressPhase::Running,
        long_msg,
        100,
    );
    assert!(progress.message.len() <= MAX_PROGRESS_MESSAGE_LEN);
    assert!(progress.message.ends_with('…'));

    // 2. Version::parse rejects leading '+' and malformed dot segments; Descriptor::validate catches direct invalid pre_release.
    for bad_ver in ["+1.0.0", "1.+0.0", "1.0.0-.alpha", "1.0.0-alpha.", "1.0.0-a..b"] {
        assert!(Version::parse(bad_ver).is_err(), "{bad_ver}");
    }
    let mut bad_direct_ver = sample_read_tool();
    bad_direct_ver.version.pre_release = Some("bad..pre".into());
    assert!(bad_direct_ver.validate().is_err());

    // 3. Normalized supporting-file duplicate detection & bare .git exclusion & zero-indent YAML lists.
    assert!(is_excluded_skill_path(".git"));
    assert!(is_excluded_skill_path("sub/metadata.json"));
    let zero_indent_md = "---\nname: zero-indent-skill\ndescription: Skill with zero-indent list.\ntags:\n- Rust\n- audit\n---\n# Body\n";
    let parsed = parse_skill_frontmatter(zero_indent_md).unwrap();
    assert!(parsed.tags.contains("rust"));
    assert!(parsed.tags.contains("audit"));

    let mut dup_skill = Descriptor::skill(
        EntryId::new("dup-support").unwrap(),
        Version::new(1, 0, 0),
        "Duplicate supporting files.",
        ScopeRequirement::read_only(ScopeLevel::Turn).with_capability(Capability::SkillRead),
    );
    dup_skill.skill = Some(SkillBundleMetadata {
        supporting_files: vec![
            SupportingFileRef {
                relative_path: "references/guide.md".into(),
                kind: SupportFileKind::Reference,
                byte_len: 10,
                sha256: None,
                executable: false,
            },
            SupportingFileRef {
                relative_path: "references\\guide.md".into(),
                kind: SupportFileKind::Reference,
                byte_len: 10,
                sha256: None,
                executable: false,
            },
        ],
        ..SkillBundleMetadata::default()
    });
    assert!(dup_skill.validate().is_err());

    // 4. Hard limits prevent disabling registry boundedness.
    let reg = Registry::with_limits(RegistryLimits {
        max_entries: usize::MAX,
        max_aliases_per_entry: usize::MAX,
        max_toolsets: usize::MAX,
        max_list_results: usize::MAX,
    });
    assert_eq!(reg.limits().max_entries, RegistryLimits::HARD_MAX_ENTRIES);
    assert_eq!(
        reg.limits().max_aliases_per_entry,
        RegistryLimits::HARD_MAX_ALIASES_PER_ENTRY
    );
    assert_eq!(reg.limits().max_toolsets, RegistryLimits::HARD_MAX_TOOLSETS);
    assert_eq!(
        reg.limits().max_list_results,
        RegistryLimits::HARD_MAX_LIST_RESULTS
    );

    // 5. Case-insensitive tag filter works even when tags are inserted directly with mixed case.
    let mut mixed_reg = Registry::new();
    let mut mixed_tool = sample_read_tool();
    mixed_tool.discovery.tags.insert("MixedCase".into());
    mixed_reg.register(mixed_tool).unwrap();
    let scope = ScopeContext::read_only_workspace("u1", "w1");
    let hits = mixed_reg.list_for_scope(&scope, &ListQuery::all().with_tag("mixedcase"));
    assert_eq!(hits.entries.len(), 1);

    // 6. ConsentGrant version mismatch, hash drift, missing caps, and not-yet-valid denials.
    let mut skill_reg = Registry::new();
    let skill_md = "---\nname: deploy-check\ndescription: Check deployment readiness.\nversion: 2.0.0\n---\nSteps\n";
    let mut gated_skill = Descriptor::from_skill_markdown::<&str, &[u8]>(
        skill_md,
        None,
        OriginSource::LocalWorkspace {
            relative_path: "skills/deploy-check".into(),
        },
        ScopeRequirement::workspace_write().with_capability(Capability::SkillRead),
    )
    .unwrap();
    let expected_hash = gated_skill
        .skill
        .as_ref()
        .unwrap()
        .content_hash
        .clone()
        .unwrap();
    gated_skill.voice.spoken_aliases.push("check deploy".into());
    skill_reg.register(gated_skill).unwrap();

    let base_scope = ScopeContext::read_only_workspace("u1", "w1")
        .with_capability(Capability::WriteWorkspace)
        .with_max_risk(RiskLevel::LocalMutation);

    let future_scope = base_scope.clone().with_consent(
        ConsentGrant::new("g-future", "deploy-check", 5_000, 9_000).with_capabilities([
            Capability::ReadWorkspace,
            Capability::WriteWorkspace,
            Capability::SkillRead,
        ]),
    );
    assert!(matches!(
        skill_reg.evaluate_invocation_scope("deploy-check", &future_scope, 1_000),
        Some(ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ConsentNotYetValid { .. },
            ..
        }))
    ));

    let wrong_ver = base_scope.clone().with_consent(
        ConsentGrant::new("g-ver", "deploy-check", 500, 9_000)
            .with_version("1.0.0")
            .with_capabilities([
                Capability::ReadWorkspace,
                Capability::WriteWorkspace,
                Capability::SkillRead,
            ]),
    );
    assert!(matches!(
        skill_reg.evaluate_invocation_scope("deploy-check", &wrong_ver, 1_000),
        Some(ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ConsentVersionMismatch { .. },
            ..
        }))
    ));

    let drifted_hash = base_scope.clone().with_consent(
        ConsentGrant::new("g-hash", "deploy-check", 500, 9_000)
            .with_content_hash("f".repeat(64))
            .with_capabilities([
                Capability::ReadWorkspace,
                Capability::WriteWorkspace,
                Capability::SkillRead,
            ]),
    );
    assert!(matches!(
        skill_reg.evaluate_invocation_scope("deploy-check", &drifted_hash, 1_000),
        Some(ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ConsentHashMismatch { .. },
            ..
        }))
    ));

    let partial_caps = base_scope.clone().with_consent(
        ConsentGrant::new("g-caps", "deploy-check", 500, 9_000)
            .with_content_hash(&expected_hash)
            .with_capabilities([Capability::ReadWorkspace]),
    );
    assert!(matches!(
        skill_reg.evaluate_invocation_scope("deploy-check", &partial_caps, 1_000),
        Some(ScopeDecision::Denied(ScopeDenial {
            reason: ScopeDenialReason::ConsentCapabilitiesInsufficient { .. },
            ..
        }))
    ));

    let good_consent = base_scope.with_consent(
        ConsentGrant::new("g-ok", "deploy-check", 500, 9_000)
            .with_version("2.0.0")
            .with_content_hash(&expected_hash)
            .with_capabilities([
                Capability::ReadWorkspace,
                Capability::WriteWorkspace,
                Capability::SkillRead,
            ]),
    );
    assert!(
        skill_reg
            .evaluate_invocation_scope("deploy-check", &good_consent, 1_000)
            .unwrap()
            .is_allowed()
    );

    // 7. Serde round-trip of SchemaIssue, DescriptorValidationError, and RegistryError.
    let err = RegistryError::InvalidDescriptor(vec![DescriptorValidationError::InvalidSchema {
        which: "input_schema".into(),
        issues: vec![SchemaIssue {
            path: "$.name".into(),
            kind: SchemaIssueKind::TextTooLong {
                field: "description".into(),
                len: 2000,
                max: MAX_SCHEMA_TEXT_LEN,
            },
        }],
    }]);
    let json_err = serde_json::to_string(&err).unwrap();
    let roundtrip: RegistryError = serde_json::from_str(&json_err).unwrap();
    assert_eq!(roundtrip, err);
}
