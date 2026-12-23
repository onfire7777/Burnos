//! Bounded environment construction and workspace-bound `CommandSpec` assembly.
//!
//! EXCLUSIVE OWNERSHIP: task `t_a98eecfb` (`burnos-impl`).

use super::identity::{has_unsafe_text_chars, verify_directory_identity};
use crate::{
    error::WorkspaceError,
    types::{
        CommandSpec, EnvPolicy, PathContainmentPolicy, ProjectWorkspace, WorkspaceCommandRequest,
    },
};
use std::{collections::BTreeMap, env, path::Path};

const NON_INTERACTIVE: [(&str, &str); 4] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_PAGER", "cat"),
    ("CARGO_TERM_COLOR", "never"),
    ("NO_COLOR", "1"),
];

fn invalid(key: &str, reason: &str) -> WorkspaceError {
    WorkspaceError::InvalidEnv {
        key: key.into(),
        reason: reason.into(),
    }
}

fn checked_key(key: &str) -> Result<String, WorkspaceError> {
    if key.trim().is_empty() || key.len() > 256 || key.contains('=') || has_unsafe_text_chars(key) {
        return Err(invalid("<invalid>", "invalid or oversized variable name"));
    }
    let upper = key.to_ascii_uppercase();
    let compact: String = upper.chars().filter(char::is_ascii_alphanumeric).collect();
    if [
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "APIKEY",
        "PRIVATEKEY",
    ]
    .iter()
    .any(|part| compact.contains(part))
    {
        return Err(invalid(key, "credential-like name"));
    }
    if upper.starts_with("LD_") || upper.starts_with("DYLD_") {
        return Err(invalid(key, "dynamic loader overrides are disallowed"));
    }
    // A process on Windows cannot distinguish Path from PATH. Use the
    // terminal manager's exact lookup spelling for PATH on every host.
    Ok(if cfg!(windows) || upper == "PATH" {
        upper
    } else {
        key.to_owned()
    })
}

fn clean_path(raw: &str, root: &Path) -> Result<String, WorkspaceError> {
    let dirs = env::split_paths(raw)
        .filter(|p| p.is_absolute() && !p.starts_with(root))
        .filter_map(|p| p.canonicalize().ok())
        .filter(|p| !p.starts_with(root) && p.is_dir());
    // Don't return an empty PATH (implicit cwd on Unix), or remove the key
    // and let executable resolution fall back to the unsanitized host PATH.
    env::join_paths(dirs)
        .ok()
        .and_then(|path| path.into_string().ok())
        .filter(|path| !path.is_empty())
        .ok_or_else(|| invalid("PATH", "no usable safe search path"))
}

/// Build a scrubbed environment without enumerating unrelated host variables.
/// Explicit overrides must be reviewed with the command; filtering sensitive
/// names is not a way of detecting credentials embedded in arbitrary values.
pub fn build_bounded_env(
    workspace: &ProjectWorkspace,
    extra_env: &BTreeMap<String, String>,
    env_policy: &EnvPolicy,
) -> Result<BTreeMap<String, String>, WorkspaceError> {
    let mut result = BTreeMap::new();
    let check_value = |key: &str, value: &str| {
        if value.len() > env_policy.max_value_bytes || value.contains('\0') {
            return Err(invalid(key, "invalid or oversized value"));
        }
        Ok(())
    };
    let mut insert = |key: String, value: &str| {
        check_value(&key, value)?;
        if result.len() >= env_policy.max_env_entries && !result.contains_key(&key) {
            return Err(invalid(&key, "environment entry limit reached"));
        }
        result.insert(key, value.to_owned());
        Ok(())
    };
    for key in &env_policy.allowed_inherited_vars {
        let checked = checked_key(key)?;
        if let Ok(value) = env::var(key) {
            insert(checked, &value)?;
        }
    }
    for (key, value) in extra_env {
        insert(checked_key(key)?, value)?;
    }
    if env_policy.non_interactive_defaults {
        for (key, value) in NON_INTERACTIVE {
            insert(key.into(), value)?;
        }
    }
    if env_policy.strip_workspace_from_path
        && let Some(path) = result.get_mut("PATH")
    {
        *path = clean_path(path, &workspace.canonical_root)?;
        check_value("PATH", path)?;
    }
    Ok(result)
}

/// Bind a `WorkspaceCommandRequest` to a verified `ProjectWorkspace`, resolving
/// `relative_cwd` strictly inside `workspace.canonical_root` and constructing a
/// launch-ready `CommandSpec`.
pub fn build_command_spec(
    workspace: &ProjectWorkspace,
    request: WorkspaceCommandRequest,
    containment: &PathContainmentPolicy,
    env_policy: &EnvPolicy,
) -> Result<CommandSpec, WorkspaceError> {
    // Check the stored identity here too: callers can use this helper directly,
    // without passing through the registry or spawn_in_workspace.
    let root = &workspace.canonical_root;
    let directory = verify_directory_identity(root, workspace.identity)?;
    let env = build_bounded_env(workspace, &request.extra_env, env_policy)?;
    let requested = request.relative_cwd.as_deref().unwrap_or(Path::new(""));
    let working_dir = directory.resolve_dir(requested, containment)?;
    // Only expose the resolved suffix to session summaries, not input spelling.
    let relative_cwd = working_dir
        .strip_prefix(root)
        .map_err(|_| WorkspaceError::PathEscape {
            workspace_root: root.clone(),
            requested: requested.to_owned(),
            reason: "working directory outside project".into(),
        })?
        .to_owned();
    Ok(CommandSpec {
        program: request.program,
        args: request.args,
        working_dir,
        relative_cwd,
        workspace_id: Some(workspace.id.clone()),
        workspace_label: Some(workspace.label.clone()),
        workspace_root: Some(root.clone()),
        env,
        timeout: request.timeout,
        output_limits: request.output_limits,
        command_policy: request.command_policy,
        interactive_stdin: request.interactive_stdin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        PinnedWorkspace, WorkspaceGuard, WorkspaceRegistry, WorkspaceResolver,
        workspace::test_support::TempDir,
    };
    use std::fs;

    fn project() -> (TempDir, PinnedWorkspace) {
        let tmp = TempDir::new("context");
        let root = tmp.path().join("project");
        fs::create_dir_all(root.join("bin")).unwrap();
        let mut registry = WorkspaceRegistry::default();
        let workspace = registry
            .register(&root, Some("Voice Test".into()), vec![])
            .unwrap();
        (tmp, registry.get(&workspace.id).unwrap())
    }

    fn isolated_policy() -> EnvPolicy {
        EnvPolicy {
            allowed_inherited_vars: vec![],
            non_interactive_defaults: false,
            ..Default::default()
        }
    }

    #[test]
    fn only_allowlisted_host_entries_and_enforced_defaults_are_included() {
        let (_tmp, guard) = project();
        let mut policy = isolated_policy();
        let extra = BTreeMap::from([("GIT_PAGER".into(), "other".into())]);
        let build =
            |policy: &EnvPolicy| build_bounded_env(guard.workspace(), &extra, policy).unwrap();
        assert_eq!(build(&policy), extra);
        policy.allowed_inherited_vars = vec!["CARGO_PKG_NAME".into()];
        policy.non_interactive_defaults = true;
        let result = build(&policy);
        assert_eq!(result.len(), 5);
        assert_eq!(result["CARGO_PKG_NAME"], env!("CARGO_PKG_NAME"));
        assert_eq!(result["GIT_PAGER"], "cat");
        assert_eq!(result["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(result["NO_COLOR"], "1");
        assert_eq!(result["CARGO_TERM_COLOR"], "never");
        policy.max_env_entries = 4;
        assert!(matches!(
            build_bounded_env(guard.workspace(), &extra, &policy),
            Err(WorkspaceError::InvalidEnv { .. })
        ));
    }

    #[test]
    fn invalid_and_sensitive_overrides_are_rejected_without_echoing_values() {
        let (_tmp, guard) = project();
        for key in [
            "",
            "=bad",
            "bad=key",
            "nul\0",
            "line\n",
            "\u{202e}key",
            "aSecretB",
            "oauth_token",
            "password",
            "My_Api_Key",
            "private-key-file",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
        ] {
            let extra = BTreeMap::from([(key.to_owned(), "synthetic-marker".into())]);
            let err = build_bounded_env(guard.workspace(), &extra, &isolated_policy()).unwrap_err();
            assert!(matches!(err, WorkspaceError::InvalidEnv { .. }));
            assert!(!err.to_string().contains("synthetic-marker"));
        }
    }

    #[test]
    fn bounds_count_utf8_bytes_and_entries_including_overrides() {
        let (_tmp, guard) = project();
        let policy = EnvPolicy {
            max_env_entries: 1,
            max_value_bytes: 2,
            ..isolated_policy()
        };
        let build = |extra: &BTreeMap<_, _>| build_bounded_env(guard.workspace(), extra, &policy);
        for value in ["\0", "éé"] {
            assert!(matches!(
                build(&BTreeMap::from([("A".into(), value.into())])),
                Err(WorkspaceError::InvalidEnv { .. })
            ));
        }
        let mut extra = BTreeMap::from([("A".into(), "é".into())]);
        assert_eq!(build(&extra).unwrap(), extra);
        extra.insert("B".into(), "".into());
        assert!(matches!(
            build(&extra),
            Err(WorkspaceError::InvalidEnv { .. })
        ));
    }

    #[test]
    fn path_strips_relative_missing_and_workspace_segments_even_on_overrides() {
        let (tmp, guard) = project();
        let root = &guard.workspace().canonical_root;
        let safe = tmp.path().join("project-tools");
        fs::create_dir(&safe).unwrap();
        let link = tmp.path().join("linked-bin");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("bin"), &link).unwrap();
        let path = env::join_paths([
            Path::new(""),
            Path::new("."),
            Path::new("relative"),
            root,
            &root.join("bin"),
            &link,
            &safe,
            &tmp.path().join("absent"),
        ])
        .unwrap()
        .into_string()
        .unwrap();
        let extra = BTreeMap::from([("Path".into(), path)]);
        let result = build_bounded_env(guard.workspace(), &extra, &isolated_policy()).unwrap();
        assert_eq!(
            env::split_paths(&result["PATH"]).collect::<Vec<_>>(),
            [safe]
        );
        let unsafe_only = BTreeMap::from([("PATH".into(), root.display().to_string())]);
        assert!(matches!(
            build_bounded_env(guard.workspace(), &unsafe_only, &isolated_policy()),
            Err(WorkspaceError::InvalidEnv { .. })
        ));
        let relaxed = EnvPolicy {
            strip_workspace_from_path: false,
            ..isolated_policy()
        };
        assert_eq!(
            build_bounded_env(guard.workspace(), &unsafe_only, &relaxed).unwrap(),
            unsafe_only
        );
    }

    #[test]
    fn command_spec_binds_verified_project_and_preserves_argv_and_limits() {
        use std::time::Duration;
        let (_tmp, guard) = project();
        let ws = guard.workspace();
        let mut request = WorkspaceCommandRequest::new("cargo")
            .with_args(["test", "one argument"])
            .with_timeout(Duration::from_secs(9))
            .with_relative_cwd("./bin/.");
        request.command_policy.allow_interactive_stdin = true;
        request.output_limits.max_bytes_per_stream = 32;
        request.interactive_stdin = true;
        request.extra_env.insert("MODE".into(), "demo".into());
        let spec = guard
            .prepare_command(request.clone(), &isolated_policy())
            .unwrap();
        assert_eq!(spec.working_dir, ws.canonical_root.join("bin"));
        assert_eq!(spec.relative_cwd.as_os_str(), "bin");
        assert_eq!(spec.workspace_root.as_ref(), Some(&ws.canonical_root));
        assert_eq!(spec.workspace_label.as_ref(), Some(&ws.label));
        assert_eq!(spec.workspace_id.as_ref(), Some(&ws.id));
        assert_eq!(spec.program, request.program);
        assert_eq!(spec.args, request.args);
        assert_eq!(spec.timeout, request.timeout);
        assert_eq!(spec.output_limits, request.output_limits);
        assert_eq!(spec.command_policy, request.command_policy);
        assert_eq!(spec.env, request.extra_env);
        assert!(spec.interactive_stdin);

        let at_root = guard
            .prepare_command(WorkspaceCommandRequest::new("cargo"), &EnvPolicy::default())
            .unwrap();
        assert_eq!(at_root.working_dir, ws.canonical_root);
        assert!(at_root.relative_cwd.as_os_str().is_empty());
        assert_eq!(at_root.env["GIT_TERMINAL_PROMPT"], "0");
    }

    #[test]
    fn command_preparation_rejects_escape_non_directory_or_unsafe_override() {
        let (tmp, guard) = project();
        let root = &guard.workspace().canonical_root;
        fs::write(root.join("note"), "").unwrap();
        let prepare = |p: &Path| {
            guard.prepare_command(
                WorkspaceCommandRequest::new("cargo").with_relative_cwd(p),
                &isolated_policy(),
            )
        };
        assert!(matches!(
            prepare(Path::new("note")),
            Err(WorkspaceError::NotADirectory { .. })
        ));
        for path in [Path::new("bin/../../out"), tmp.path()] {
            assert!(matches!(
                prepare(path),
                Err(WorkspaceError::PathEscape { .. })
            ));
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(tmp.path(), root.join("linked")).unwrap();
            assert!(matches!(
                prepare(Path::new("linked")),
                Err(WorkspaceError::PathEscape { .. })
            ));
        }
        let mut request = WorkspaceCommandRequest::new("cargo");
        request
            .extra_env
            .insert("ACCESS_TOKEN".into(), "fixture".into());
        assert!(matches!(
            guard.prepare_command(request, &isolated_policy()),
            Err(WorkspaceError::InvalidEnv { .. })
        ));
    }

    #[test]
    fn direct_and_guarded_command_preparation_reject_a_swapped_root() {
        let (tmp, guard) = project();
        let ws = guard.workspace();
        fs::rename(&ws.canonical_root, tmp.path().join("old")).unwrap();
        fs::create_dir(&ws.canonical_root).unwrap();
        let request = WorkspaceCommandRequest::new("cargo");
        let err = WorkspaceError::DirectoryIdentityChanged {
            path: ws.canonical_root.clone(),
        };
        assert_eq!(
            build_command_spec(ws, request.clone(), guard.containment(), &isolated_policy())
                .unwrap_err(),
            err
        );
        assert_eq!(
            guard
                .prepare_command(request, &isolated_policy())
                .unwrap_err(),
            err
        );
    }
}
