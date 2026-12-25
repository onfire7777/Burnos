//! One-time, offline migration from a stopped, device-local BurnOS SQLite
//! store. Never opens the old databases with the new engine. An upgrade of
//! the copy can therefore be abandoned without touching the original.
use burnos::{Result, hash_file, memory, store::private_dir};
use std::{
    collections::BTreeMap,
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

type Files = BTreeMap<PathBuf, String>;

// Compare real locations. An ancestor may legitimately be a link (macOS /tmp and
// /var are), so links are resolved here rather than refused by name.
fn resolve_nonexistent_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()?.join(path)
    };
    let mut existing = abs.as_path();
    let mut tail = Vec::new();
    while !existing.exists() {
        let name = existing
            .file_name()
            .ok_or("Choose a staging directory below an existing root")?;
        tail.push(name.to_os_string());
        existing = existing
            .parent()
            .ok_or("Choose a staging directory below an existing root")?;
    }
    let mut resolved = fs::canonicalize(existing)?;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

// Returns the destination profile's lock, when it has one, so BurnOS cannot open
// that profile until the caller finishes staging.
fn validate_stage_isolation(source: &Path, dest: &Path) -> Result<Option<fs::File>> {
    if dest
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err("Give the staging directory without '..'".into());
    }
    if dest.try_exists()? || fs::symlink_metadata(dest).is_ok() {
        return Err("Choose a new staging directory. Never replace a live memory store.".into());
    }
    if dest
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("mnemosyne"))
    {
        return Err(
            "Stage into a dedicated temporary name (e.g. .memory-stage), never directly into the live 'mnemosyne' directory."
                .into(),
        );
    }
    let parent = dest
        .parent()
        .ok_or("Choose a staging directory below the private profile")?;
    if !fs::symlink_metadata(source)?.is_dir() {
        return Err("Expected a legacy profile directory".into());
    }
    let src_canon = fs::canonicalize(source)?;
    let dest_resolved = resolve_nonexistent_path(dest)?;
    if dest_resolved == src_canon
        || dest_resolved.starts_with(&src_canon)
        || src_canon.starts_with(&dest_resolved)
    {
        return Err(
            "Staging directory must be completely outside the legacy source tree (no nested, equal, or ancestor paths)."
                .into(),
        );
    }
    let lock_path = parent.join("active.lock");
    if !lock_path.exists() {
        return Ok(None);
    }
    let lock = fs::OpenOptions::new().write(true).open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Err(
            "Destination BurnOS 2.0 profile is currently active. Close BurnOS before staging."
                .into(),
        ),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn manifest(parent: &Path) -> Result<Files> {
    let mut out = Files::new();
    if fs::symlink_metadata(parent)?.file_type().is_symlink() {
        return Err("Legacy profile path must not be a symbolic link".into());
    }
    let root = parent.join("memory");
    if !fs::symlink_metadata(&root)?.is_dir() {
        return Err("Expected an offline BurnOS memory directory".into());
    }
    for linked in [
        "memory.runtime.json.learning.json",
        "skill-sources",
        "framework-cache",
        "frameworks.sqlite",
        "frameworks.sqlite-wal",
        "frameworks.sqlite-shm",
    ] {
        let candidate = parent.join(linked);
        if candidate.try_exists()? || fs::symlink_metadata(&candidate).is_ok() {
            return Err(format!(
                "This store has linked service state ({linked}) that cannot be safely copied in isolation. Use the full Mnemosyne backup migration."
            )
            .into());
        }
        let in_memory = root.join(linked);
        if in_memory.try_exists()? || fs::symlink_metadata(&in_memory).is_ok() {
            return Err(format!(
                "This store has linked service state (memory/{linked}) that cannot be safely copied in isolation. Use the full Mnemosyne backup migration."
            )
            .into());
        }
    }
    for entry in fs::read_dir(&root)? {
        let item = entry?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| "Invalid database path")?;
        if !item.file_type()?.is_file() {
            return Err("Unexpected directory or link in memory".into());
        }
        let base = name
            .strip_suffix("-wal")
            .or_else(|| name.strip_suffix("-shm"))
            .unwrap_or(&name);
        if !matches!(
            base,
            "burnos.db" | "system.db" | "skills.sqlite" | "t-4e24554aacc90086b7da75b409cfebc4.db"
        ) {
            return Err("Unexpected database or active journal. Use Mnemosyne to inspect this store before migrating.".into());
        }
        if !root.join(base).is_file() {
            return Err("Orphaned SQLite sidecar".into());
        }
        if name.ends_with("-shm") {
            continue;
        }
        if base == name {
            let mut magic = [0; 16];
            fs::File::open(item.path())?.read_exact(&mut magic)?;
            if &magic != b"SQLite format 3\0" {
                return Err("Expected a SQLite store".into());
            }
        }
        out.insert(Path::new("memory").join(name), hash_file(&item.path())?);
    }
    if !out.contains_key(Path::new("memory/burnos.db")) {
        return Err("Missing the original BurnOS database".into());
    }
    let runtime = parent.join("memory.runtime.json");
    match fs::symlink_metadata(&runtime) {
        Ok(s) if s.is_file() => {
            out.insert("memory.runtime.json".into(), hash_file(&runtime)?);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err("Unexpected runtime metadata".into()),
    }
    if parent.join("objects").try_exists()? || parent.join("backups").try_exists()? {
        return Err("This store has additional object or backup state. Use the full Mnemosyne backup migration.".into());
    }
    Ok(out)
}

fn stage(source: &Path, dest: &Path, runtime: &Path) -> Result<memory::Probe> {
    let _profile = validate_stage_isolation(source, dest)?;
    let before = manifest(source)?;
    let parent = dest
        .parent()
        .ok_or("Choose a staging directory below the private profile")?;
    private_dir(parent)?;
    let build = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut build = build;
        build.mode(0o700).create(dest)?;
    }
    #[cfg(not(unix))]
    build.create(dest)?;
    // Leave a unique, unactivated staging directory on failure for review.
    private_dir(&dest.join("memory"))?;
    for name in before.keys() {
        let file = source.join(name);
        if !fs::symlink_metadata(&file)?.is_file() {
            return Err("Source changed".into());
        }
        let mut input = fs::File::open(file)?;
        let mut open = fs::OpenOptions::new();
        open.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let mut output = open.open(dest.join(name))?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
    }
    if before != manifest(dest)? || before != manifest(source)? {
        return Err(
            "Memory changed while copying. Stop the legacy app and use a fresh staging path."
                .into(),
        );
    }
    let path = dest.join("memory");
    let first = memory::probe(runtime, &path)?;
    let second = memory::probe(runtime, &path)?;
    if before != manifest(source)? {
        return Err(
            "Original memory changed during verification. Stop the legacy app and use a fresh staging path."
                .into(),
        );
    }
    if first != second {
        return Err(
            "Migration content or attribution changed across reopening. The original has not been changed."
                .into(),
        );
    }
    Ok(first)
}
fn main() -> Result<()> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let [source, dest, runtime] = args.as_slice() else {
        return Err(
            "memory_import STOPPED_LEGACY_PROFILE NEW_PRIVATE_STAGE PACKAGED_RUNTIME".into(),
        );
    };
    let verified = stage(Path::new(source), Path::new(dest), Path::new(runtime))?;
    println!(
        "Verified a staged BurnOS memory store across two starts. {} records, {} authoritative profile entries. No contents printed. Activation is separate.",
        verified.records, verified.authoritative
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_case(tag: &str) -> Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("burnos-import-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn seed_legacy(parent: &Path) -> Result<()> {
        let root = parent.join("memory");
        fs::create_dir_all(&root)?;
        fs::write(root.join("burnos.db"), b"SQLite format 3\0")?;
        Ok(())
    }

    #[test]
    fn refuses_unknown_tenants_live_journal_links_and_overwrite() -> Result<()> {
        let parent = temp_case("layout")?;
        seed_legacy(&parent)?;
        let root = parent.join("memory");
        assert_eq!(manifest(&parent)?.len(), 1);
        for name in ["unrelated.db", "burnos.db-journal", "system.db-wal"] {
            fs::write(root.join(name), b"sample")?;
            assert!(manifest(&parent).is_err());
            fs::remove_file(root.join(name))?;
        }
        assert!(stage(&parent, &root, &parent).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("burnos.db"), root.join("system.db"))?;
            assert!(manifest(&parent).is_err())
        }
        fs::remove_dir_all(parent)?;
        Ok(())
    }

    #[test]
    fn refuses_nested_or_live_stage_without_creating_directories() -> Result<()> {
        let base = temp_case("isolation")?;
        let old = base.join("legacy");
        let v2 = base.join("v2");
        seed_legacy(&old)?;
        fs::create_dir_all(&v2)?;

        // Nested inside source tree must fail before creating anything.
        let nested = old.join("memory").join(".stage");
        assert!(stage(&old, &nested, &base).is_err());
        assert!(!nested.exists(), "nested stage must never be created");

        let nested_top = old.join(".stage");
        assert!(stage(&old, &nested_top, &base).is_err());
        assert!(
            !nested_top.exists(),
            "source-nested stage must never be created"
        );

        // Live destination name 'mnemosyne' must be refused before creation.
        let live_dest = v2.join("mnemosyne");
        assert!(stage(&old, &live_dest, &base).is_err());
        assert!(
            !live_dest.exists(),
            "live destination must never be created"
        );

        // Parent traversal must be refused.
        let traversal = v2.join("..").join("escaped-stage");
        assert!(stage(&old, &traversal, &base).is_err());

        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[test]
    fn refuses_active_destination_profile_lock() -> Result<()> {
        let base = temp_case("active-lock")?;
        let old = base.join("legacy");
        let v2 = base.join("v2");
        seed_legacy(&old)?;
        fs::create_dir_all(&v2)?;

        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(v2.join("active.lock"))?;
        lock.lock()?;

        let dest = v2.join(".memory-stage");
        let err = stage(&old, &dest, &base).unwrap_err().to_string();
        assert!(err.contains("active"), "unexpected error: {err}");
        assert!(
            !dest.exists(),
            "stage must not be created while destination profile is active"
        );

        lock.unlock()?;
        drop(lock);
        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[test]
    fn refuses_linked_learning_checkpoint_and_skill_framework_state() -> Result<()> {
        let base = temp_case("linked-state")?;
        seed_legacy(&base)?;
        assert_eq!(manifest(&base)?.len(), 1);

        // Learning checkpoint sidecar next to memory.runtime.json
        fs::write(base.join("memory.runtime.json"), b"{}")?;
        fs::write(base.join("memory.runtime.json.learning.json"), b"{}")?;
        let err = manifest(&base).unwrap_err().to_string();
        assert!(err.contains("learning.json"), "unexpected error: {err}");
        fs::remove_file(base.join("memory.runtime.json.learning.json"))?;
        assert_eq!(manifest(&base)?.len(), 2);

        // Linked skill-sources directory alongside skills.sqlite
        fs::write(base.join("memory/skills.sqlite"), b"SQLite format 3\0")?;
        fs::create_dir(base.join("skill-sources"))?;
        assert!(manifest(&base).is_err());
        fs::remove_dir(base.join("skill-sources"))?;

        // Linked framework-cache or frameworks.sqlite
        fs::create_dir(base.join("framework-cache"))?;
        assert!(manifest(&base).is_err());
        fs::remove_dir(base.join("framework-cache"))?;

        fs::write(base.join("frameworks.sqlite"), b"SQLite format 3\0")?;
        assert!(manifest(&base).is_err());
        fs::remove_file(base.join("frameworks.sqlite"))?;

        assert_eq!(manifest(&base)?.len(), 3);
        fs::remove_dir_all(base)?;
        Ok(())
    }

    // Without this, a check that refuses every path would satisfy the tests above.
    #[test]
    fn accepts_a_separate_stage_and_holds_the_profile_lock() -> Result<()> {
        let base = temp_case("accepts")?;
        let old = base.join("legacy");
        let v2 = base.join("v2");
        seed_legacy(&old)?;
        fs::create_dir_all(&v2)?;
        let dest = v2.join(".memory-stage");
        assert!(validate_stage_isolation(&old, &dest)?.is_none());

        fs::write(v2.join("active.lock"), b"")?;
        let held = validate_stage_isolation(&old, &dest)?;
        assert!(held.is_some());
        let rival = fs::OpenOptions::new()
            .write(true)
            .open(v2.join("active.lock"))?;
        assert!(rival.try_lock().is_err());
        drop(held);
        assert!(rival.try_lock().is_ok());
        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn accepts_a_linked_ancestor_outside_the_source() -> Result<()> {
        let base = temp_case("linked-ancestor")?;
        let real = base.join("real");
        seed_legacy(&real.join("legacy"))?;
        fs::create_dir_all(real.join("v2"))?;
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        assert!(
            validate_stage_isolation(&link.join("legacy"), &link.join("v2/.memory-stage")).is_ok()
        );
        // The same alias cannot hide a stage placed inside the source.
        assert!(
            validate_stage_isolation(&real.join("legacy"), &link.join("legacy/.stage")).is_err()
        );
        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_alias_in_source_or_dest_ancestor() -> Result<()> {
        let base = temp_case("symlink-alias")?;
        let old = base.join("legacy");
        seed_legacy(&old)?;
        let alias = base.join("legacy-link");
        std::os::unix::fs::symlink(&old, &alias)?;

        let dest_under_alias = alias.join(".stage");
        assert!(stage(&old, &dest_under_alias, &base).is_err());
        assert!(!old.join(".stage").exists());

        let dest_clean = base.join("clean-stage");
        assert!(stage(&alias, &dest_clean, &base).is_err());
        assert!(!dest_clean.exists());

        fs::remove_dir_all(base)?;
        Ok(())
    }

    #[cfg(unix)]
    mod fake_mcp {
        use super::*;
        use serde_json::{Value, json};
        use std::os::unix::fs::PermissionsExt;

        struct ScriptedRun {
            pages: Vec<(u64, Value)>,
            profile: Value,
        }

        struct FakeRuntime {
            runtime_dir: PathBuf,
            script_dir: PathBuf,
        }

        impl FakeRuntime {
            fn install(base: &Path, runs: &[ScriptedRun]) -> Result<Self> {
                let runtime_dir = base.join("fake-runtime");
                let bin_dir = runtime_dir.join("bin");
                let script_dir = base.join("fake-script-data");
                fs::create_dir_all(&bin_dir)?;
                fs::create_dir_all(&script_dir)?;
                let script_dir_canon = fs::canonicalize(&script_dir)?;

                for (idx, run) in runs.iter().enumerate() {
                    let n = idx + 1;
                    for (page_i, (offset, payload)) in run.pages.iter().enumerate() {
                        let mut page = payload.clone();
                        if let Some(obj) = page.as_object_mut()
                            && !obj.contains_key("next_cursor")
                        {
                            if let Some((next_offset, _)) = run.pages.get(page_i + 1) {
                                obj.insert(
                                    "next_cursor".into(),
                                    json!(format!("cursor_{next_offset}")),
                                );
                            } else {
                                obj.insert("next_cursor".into(), Value::Null);
                            }
                        }
                        fs::write(
                            script_dir_canon.join(format!("run{n}_list_{offset}.json")),
                            format!("{}\n", serde_json::to_string(&page)?),
                        )?;
                    }
                    fs::write(
                        script_dir_canon.join(format!("run{n}_profile.json")),
                        format!("{}\n", serde_json::to_string(&run.profile)?),
                    )?;
                }

                let quoted_dir = script_dir_canon
                    .to_str()
                    .ok_or("Non-UTF-8 test path")?
                    .replace('\'', "'\\''");
                // Uses pure POSIX /bin/sh builtins so it runs cleanly under env_clear().
                let script = format!(
                    r#"#!/bin/sh
set -eu
SCRIPT_DIR='{quoted_dir}'
if [ -z "${{MNEMOSYNE_MCP_SESSION_SECRET:-}}" ]; then
  exit 2
fi
STORE=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--store" ] && [ $# -ge 2 ]; then
    STORE="$2"
    shift 2
  else
    shift
  fi
done
RUN=1
if [ -f "$SCRIPT_DIR/runs" ]; then
  while IFS= read -r _line; do
    RUN=$((RUN + 1))
  done < "$SCRIPT_DIR/runs"
fi
printf 'run=%s store=%s\n' "$RUN" "$STORE" >> "$SCRIPT_DIR/runs"
while IFS= read -r LINE; do
  ID=""
  case "$LINE" in
    *'"id":'*)
      REST=${{LINE#*'"id":'}}
      ID=${{REST%%[!0-9]*}}
      ;;
  esac
  if [ -z "$ID" ]; then
    continue
  fi
  case "$LINE" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"mnemosyne-memory","version":"{version}"}}}}}}\n' "$ID"
      ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"capture"}},{{"name":"supersede"}},{{"name":"get"}},{{"name":"observe_turn"}},{{"name":"search"}},{{"name":"list_memories"}},{{"name":"forget_matching"}},{{"name":"forget"}},{{"name":"profile_context"}},{{"name":"profile_record_explicit"}},{{"name":"skill_search"}},{{"name":"skill_get"}},{{"name":"framework_import"}},{{"name":"skill_forget"}},{{"name":"skill_outcome"}}]}}}}\n' "$ID"
      ;;
    *'"method":"tools/call"'*)
      case "$LINE" in
        *'"tenant_id":"burnos"'*'"user_id":"owner"'*|*'"user_id":"owner"'*'"tenant_id":"burnos"'*) ;;
        *) exit 3 ;;
      esac
      case "$LINE" in
        *'"session_token":"'*) ;;
        *) exit 4 ;;
      esac
      case "$LINE" in
        *'"name":"list_memories"'*)
          case "$LINE" in
            *'"offset":'*)
              printf '{{"jsonrpc":"2.0","id":%s,"result":{{"isError":true,"content":[{{"text":"unexpected property: offset"}}]}}}}\n' "$ID"
              continue
              ;;
          esac
          OFFSET="0"
          case "$LINE" in
            *'"cursor":"cursor_'*)
              OREST=${{LINE#*'"cursor":"cursor_'}}
              OFFSET=${{OREST%%[!0-9]*}}
              ;;
          esac
          printf 'run=%s tool=list_memories offset=%s\n' "$RUN" "$OFFSET" >> "$SCRIPT_DIR/calls.log"
          FILE="$SCRIPT_DIR/run${{RUN}}_list_${{OFFSET}}.json"
          if [ ! -f "$FILE" ]; then
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"isError":true,"content":[{{"text":"missing page"}}]}}}}\n' "$ID"
          else
            BODY=""
            IFS= read -r BODY < "$FILE" || true
            printf '{{"jsonrpc":"2.0","id":%s,"result":{{"structuredContent":%s}}}}\n' "$ID" "$BODY"
          fi
          ;;
        *'"name":"profile_context"'*)
          printf 'run=%s tool=profile_context\n' "$RUN" >> "$SCRIPT_DIR/calls.log"
          FILE="$SCRIPT_DIR/run${{RUN}}_profile.json"
          BODY=""
          IFS= read -r BODY < "$FILE" || true
          printf '{{"jsonrpc":"2.0","id":%s,"result":{{"structuredContent":%s}}}}\n' "$ID" "$BODY"
          ;;
        *)
          printf '{{"jsonrpc":"2.0","id":%s,"result":{{"isError":true,"content":[{{"text":"unexpected tool"}}]}}}}\n' "$ID"
          ;;
      esac
      ;;
    *)
      printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32601,"message":"unknown method"}}}}\n' "$ID"
      ;;
  esac
done
"#,
                    version = memory::VERSION
                );

                let exe = bin_dir.join("python3.14");
                fs::write(&exe, script)?;
                let mut perms = fs::metadata(&exe)?.permissions();
                perms.set_mode(0o700);
                fs::set_permissions(&exe, perms)?;

                Ok(Self {
                    runtime_dir,
                    script_dir: script_dir_canon,
                })
            }

            fn runs_log(&self) -> Result<String> {
                Ok(fs::read_to_string(self.script_dir.join("runs"))?)
            }

            fn calls_log(&self) -> Result<String> {
                Ok(fs::read_to_string(self.script_dir.join("calls.log"))?)
            }
        }

        fn cid(ch: char) -> String {
            ch.to_string().repeat(64)
        }

        fn record(ch: char, text: &str, actor: &str, source_type: &str, trust_tier: u64) -> Value {
            json!({
                "cid": cid(ch),
                "text": text,
                "actor": actor,
                "source_type": source_type,
                "trust_tier": trust_tier,
                "source_identity": "burnos",
                "session_id": "voice",
                "branch": "main",
                "created_at": "2026-09-30T15:53:11Z"
            })
        }

        fn profile_entry(statement: &str, evidence_cid: &str) -> Value {
            json!({
                "id": "pref-1",
                "tenant_id": "burnos",
                "user_id": "owner",
                "kind": "explicit_preference",
                "status": "active",
                "statement": statement,
                "valid_from": "2026-09-30T15:53:11Z",
                "valid_to": null,
                "source_evidence_cids": [evidence_cid]
            })
        }

        fn seed_synthetic_legacy(parent: &Path) -> Result<(Vec<u8>, Vec<u8>, Files)> {
            let root = parent.join("memory");
            fs::create_dir_all(&root)?;
            let db_bytes = b"SQLite format 3\0synthetic-legacy-bytes-do-not-modify".to_vec();
            let runtime_bytes = b"{\"mode\":\"synthetic\"}\n".to_vec();
            fs::write(root.join("burnos.db"), &db_bytes)?;
            fs::write(parent.join("memory.runtime.json"), &runtime_bytes)?;
            let snap = manifest(parent)?;
            Ok((db_bytes, runtime_bytes, snap))
        }

        fn assert_source_unchanged(
            old: &Path,
            db_bytes: &[u8],
            runtime_bytes: &[u8],
            before: &Files,
        ) -> Result<()> {
            assert_eq!(manifest(old)?, *before);
            assert_eq!(fs::read(old.join("memory/burnos.db"))?, db_bytes);
            assert_eq!(fs::read(old.join("memory.runtime.json"))?, runtime_bytes);
            Ok(())
        }

        fn baseline_run() -> ScriptedRun {
            let shared = "canary-shared-text-cobalt-telescope";
            let pref = "canary-pref-short-cobalt-summaries";
            ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', shared, "user", "conversation", 0),
                                record('2', shared, "assistant", "burnos_approved_proposal", 2),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 3,
                            "items": [
                                record('3', pref, "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({
                    "authoritative": [profile_entry(pref, &cid('3'))]
                }),
            }
        }

        #[test]
        fn accepts_identical_store_across_multiple_pages_without_touching_source() -> Result<()> {
            let base = temp_case("mcp-identical")?;
            let old = base.join("legacy");
            let v2 = base.join("v2");
            let (db_bytes, runtime_bytes, before) = seed_synthetic_legacy(&old)?;
            fs::create_dir_all(&v2)?;

            let shared = "canary-shared-text-cobalt-telescope";
            let pref = "canary-pref-short-cobalt-summaries";
            // Start 2 returns the same 3 records across 2 pages in reversed order.
            let run2 = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('3', pref, "user", "conversation", 0),
                                record('2', shared, "assistant", "burnos_approved_proposal", 2),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', shared, "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({
                    "authoritative": [profile_entry(pref, &cid('3'))]
                }),
            };

            let fake = FakeRuntime::install(&base, &[baseline_run(), run2])?;
            let dest = v2.join(".memory-stage");
            let verified = stage(&old, &dest, &fake.runtime_dir)?;
            assert_eq!(verified.records, 3);
            assert_eq!(verified.authoritative, 1);

            let debug = format!("{verified:?}");
            assert!(!debug.contains("canary-shared-text"));
            assert!(!debug.contains("canary-pref-short"));

            // Confirm the fake server ran twice against dest/memory and never source/memory.
            let expected_store = fs::canonicalize(dest.join("memory"))?;
            let source_store = fs::canonicalize(old.join("memory"))?;
            let runs = fake.runs_log()?;
            let run_lines: Vec<_> = runs.lines().collect();
            assert_eq!(run_lines.len(), 2, "expected 2 starts: {runs}");
            for line in run_lines {
                assert!(line.contains(&expected_store.to_string_lossy().to_string()));
                assert!(!line.contains(&source_store.to_string_lossy().to_string()));
            }

            // Confirm both starts paged through offset=0 and offset=2 and read profile_context.
            let calls = fake.calls_log()?;
            assert!(calls.contains("run=1 tool=list_memories offset=0"));
            assert!(calls.contains("run=1 tool=list_memories offset=2"));
            assert!(calls.contains("run=1 tool=profile_context"));
            assert!(calls.contains("run=2 tool=list_memories offset=0"));
            assert!(calls.contains("run=2 tool=list_memories offset=2"));
            assert!(calls.contains("run=2 tool=profile_context"));

            assert_source_unchanged(&old, &db_bytes, &runtime_bytes, &before)?;
            fs::remove_dir_all(base)?;
            Ok(())
        }

        #[test]
        fn rejects_same_count_text_change_across_reopen() -> Result<()> {
            let base = temp_case("mcp-text-change")?;
            let old = base.join("legacy");
            let v2 = base.join("v2");
            let (db_bytes, runtime_bytes, before) = seed_synthetic_legacy(&old)?;
            fs::create_dir_all(&v2)?;

            let shared = "canary-shared-text-cobalt-telescope";
            let pref = "canary-pref-short-cobalt-summaries";
            let tampered = "canary-tampered-text-crimson-submarine";
            // Same count (3 records across 2 pages, 1 authoritative), same CIDs and origins,
            // only text on page 2 changes.
            let run2 = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', shared, "user", "conversation", 0),
                                record('2', shared, "assistant", "burnos_approved_proposal", 2),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 3,
                            "items": [
                                record('3', tampered, "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({
                    "authoritative": [profile_entry(pref, &cid('3'))]
                }),
            };

            let fake = FakeRuntime::install(&base, &[baseline_run(), run2])?;
            let dest = v2.join(".memory-stage");
            let err = stage(&old, &dest, &fake.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("canary-"));
            assert_source_unchanged(&old, &db_bytes, &runtime_bytes, &before)?;
            fs::remove_dir_all(base)?;
            Ok(())
        }

        #[test]
        fn rejects_same_count_origin_change_across_reopen() -> Result<()> {
            let base = temp_case("mcp-origin-change")?;
            let old = base.join("legacy");
            let v2 = base.join("v2");
            let (db_bytes, runtime_bytes, before) = seed_synthetic_legacy(&old)?;
            fs::create_dir_all(&v2)?;

            let shared = "canary-shared-text-cobalt-telescope";
            let pref = "canary-pref-short-cobalt-summaries";
            // Same count (3), same CIDs, same text, but record '2' changed origin from
            // assistant proposal (tier 2) to user conversation (tier 0).
            let run2 = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', shared, "user", "conversation", 0),
                                record('2', shared, "user", "conversation", 0),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 3,
                            "items": [
                                record('3', pref, "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({
                    "authoritative": [profile_entry(pref, &cid('3'))]
                }),
            };

            let fake = FakeRuntime::install(&base, &[baseline_run(), run2])?;
            let dest = v2.join(".memory-stage");
            let err = stage(&old, &dest, &fake.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("canary-"));
            assert_source_unchanged(&old, &db_bytes, &runtime_bytes, &before)?;
            fs::remove_dir_all(base)?;
            Ok(())
        }

        #[test]
        fn rejects_reappearing_deleted_record_across_reopen() -> Result<()> {
            let base = temp_case("mcp-deleted-reappear")?;
            let old = base.join("legacy");
            let v2 = base.join("v2");
            let (db_bytes, runtime_bytes, before) = seed_synthetic_legacy(&old)?;
            fs::create_dir_all(&v2)?;

            let shared = "canary-shared-text-cobalt-telescope";
            let pref = "canary-pref-short-cobalt-summaries";
            let deleted = "canary-deleted-record-must-stay-gone";

            // Case 1: same-count swap where a deleted record reappears in place of record '3'.
            let swap_run2 = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', shared, "user", "conversation", 0),
                                record('2', shared, "assistant", "burnos_approved_proposal", 2),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 3,
                            "items": [
                                record('d', deleted, "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({
                    "authoritative": [profile_entry(pref, &cid('3'))]
                }),
            };
            let fake1 = FakeRuntime::install(&base.join("case-swap"), &[baseline_run(), swap_run2])?;
            let err1 = stage(&old, &v2.join(".stage-swap"), &fake1.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err1.contains("canary-"));

            // Case 2: deleted record reappears as an extra 4th record on start 2.
            let extra_run2 = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 4,
                            "items": [
                                record('1', shared, "user", "conversation", 0),
                                record('2', shared, "assistant", "burnos_approved_proposal", 2),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 4,
                            "items": [
                                record('3', pref, "user", "conversation", 0),
                                record('d', deleted, "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({
                    "authoritative": [profile_entry(pref, &cid('3'))]
                }),
            };
            let fake2 =
                FakeRuntime::install(&base.join("case-extra"), &[baseline_run(), extra_run2])?;
            let err2 = stage(&old, &v2.join(".stage-extra"), &fake2.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err2.contains("canary-"));

            // Case 3: an item explicitly marked erased: true is rejected even on start 1.
            let mut erased_item = record('d', deleted, "user", "conversation", 0);
            erased_item["erased"] = json!(true);
            let erased_run = ScriptedRun {
                pages: vec![(0, json!({"total": 1, "items": [erased_item]}))],
                profile: json!({"authoritative": []}),
            };
            let fake3 = FakeRuntime::install(&base.join("case-erased"), &[erased_run])?;
            let err3 = stage(&old, &v2.join(".stage-erased"), &fake3.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err3.contains("canary-"));

            assert_source_unchanged(&old, &db_bytes, &runtime_bytes, &before)?;
            fs::remove_dir_all(base)?;
            Ok(())
        }

        #[test]
        fn rejects_same_count_authoritative_profile_change_and_broken_paging() -> Result<()> {
            let base = temp_case("mcp-profile-and-paging")?;
            let old = base.join("legacy");
            let v2 = base.join("v2");
            let (db_bytes, runtime_bytes, before) = seed_synthetic_legacy(&old)?;
            fs::create_dir_all(&v2)?;

            // Same-count authoritative profile mutation across reopen.
            let mut mutated_profile = baseline_run();
            mutated_profile.profile = json!({
                "authoritative": [profile_entry("canary-pref-mutated-crimson", &cid('3'))]
            });
            let fake1 = FakeRuntime::install(
                &base.join("case-profile"),
                &[baseline_run(), mutated_profile],
            )?;
            let err1 = stage(&old, &v2.join(".stage-profile"), &fake1.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err1.contains("canary-"));

            // Server ignores offset and repeats page 0 at offset=2.
            let dup_page = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', "canary-a", "user", "conversation", 0),
                                record('2', "canary-b", "user", "conversation", 0),
                            ]
                        }),
                    ),
                    (
                        2,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', "canary-a", "user", "conversation", 0),
                            ]
                        }),
                    ),
                ],
                profile: json!({"authoritative": []}),
            };
            let fake2 = FakeRuntime::install(&base.join("case-dup"), &[dup_page])?;
            assert!(stage(&old, &v2.join(".stage-dup"), &fake2.runtime_dir).is_err());

            // Server stops early before total.
            let short_page = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 3,
                            "items": [
                                record('1', "canary-a", "user", "conversation", 0),
                                record('2', "canary-b", "user", "conversation", 0),
                            ]
                        }),
                    ),
                    (2, json!({"total": 3, "items": []})),
                ],
                profile: json!({"authoritative": []}),
            };
            let fake3 = FakeRuntime::install(&base.join("case-short"), &[short_page])?;
            assert!(stage(&old, &v2.join(".stage-short"), &fake3.runtime_dir).is_err());

            assert_source_unchanged(&old, &db_bytes, &runtime_bytes, &before)?;
            fs::remove_dir_all(base)?;
            Ok(())
        }

        #[test]
        fn rejects_top_level_owner_mismatch_case_variant_duplicates_and_privacy_drift()
        -> Result<()> {
            let base = temp_case("mcp-qa-regressions")?;
            let old = base.join("legacy");
            let v2 = base.join("v2");
            let (db_bytes, runtime_bytes, before) = seed_synthetic_legacy(&old)?;
            fs::create_dir_all(&v2)?;

            let shared = "canary-shared-text-cobalt-telescope";
            let pref = "canary-pref-short-cobalt-summaries";

            // 1. Top-level owner mismatch on list_memories (page 0 and page 2).
            let wrong_owner_page0 = ScriptedRun {
                pages: vec![(
                    0,
                    json!({
                        "tenant_id": "other-tenant",
                        "user_id": "owner",
                        "total": 1,
                        "items": [record('1', shared, "user", "conversation", 0)]
                    }),
                )],
                profile: json!({"authoritative": []}),
            };
            let fake1 =
                FakeRuntime::install(&base.join("case-owner-p0"), &[wrong_owner_page0])?;
            let err1 = stage(&old, &v2.join(".stage-owner-p0"), &fake1.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err1.contains("canary-"));

            let wrong_owner_page2 = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "tenant_id": "burnos",
                            "user_id": "owner",
                            "total": 2,
                            "items": [record('1', shared, "user", "conversation", 0)]
                        }),
                    ),
                    (
                        1,
                        json!({
                            "tenant_id": "burnos",
                            "user_id": "someone-else",
                            "total": 2,
                            "items": [record('2', pref, "user", "conversation", 0)]
                        }),
                    ),
                ],
                profile: json!({"authoritative": []}),
            };
            let fake2 =
                FakeRuntime::install(&base.join("case-owner-p2"), &[wrong_owner_page2])?;
            let err2 = stage(&old, &v2.join(".stage-owner-p2"), &fake2.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err2.contains("canary-"));

            // 2. Case-variant duplicate CID across pages ("a"*64 vs "A"*64).
            let case_dup = ScriptedRun {
                pages: vec![
                    (
                        0,
                        json!({
                            "total": 2,
                            "items": [record('a', shared, "user", "conversation", 0)]
                        }),
                    ),
                    (
                        1,
                        json!({
                            "total": 2,
                            "items": [record('A', shared, "user", "conversation", 0)]
                        }),
                    ),
                ],
                profile: json!({"authoritative": []}),
            };
            let fake3 = FakeRuntime::install(&base.join("case-cid-dup"), &[case_dup])?;
            let err3 = stage(&old, &v2.join(".stage-cid-dup"), &fake3.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err3.contains("canary-"));

            // 3. Same-count privacy mutation across starts.
            let mut rec_allowed = record('1', shared, "user", "conversation", 0);
            rec_allowed["privacy"] = json!({"redacted": false, "access_decision": "allowed"});
            let mut rec_denied = record('1', shared, "user", "conversation", 0);
            rec_denied["privacy"] = json!({"redacted": true, "access_decision": "denied"});
            let run_allowed = ScriptedRun {
                pages: vec![(0, json!({"total": 1, "items": [rec_allowed]}))],
                profile: json!({"authoritative": []}),
            };
            let run_denied = ScriptedRun {
                pages: vec![(0, json!({"total": 1, "items": [rec_denied]}))],
                profile: json!({"authoritative": []}),
            };
            let fake4 = FakeRuntime::install(
                &base.join("case-privacy-drift"),
                &[run_allowed, run_denied],
            )?;
            let err4 = stage(&old, &v2.join(".stage-privacy"), &fake4.runtime_dir)
                .unwrap_err()
                .to_string();
            assert!(!err4.contains("canary-"));

            // 4. Authoritative entry with erased: true or retracted status or wrong metadata owner.
            for (tag, mutate) in [
                (
                    "auth-erased",
                    Box::new(|e: &mut Value| e["erased"] = json!(true)) as Box<dyn Fn(&mut Value)>,
                ),
                (
                    "auth-retracted",
                    Box::new(|e: &mut Value| e["status"] = json!("retracted")),
                ),
                (
                    "auth-meta-owner",
                    Box::new(|e: &mut Value| {
                        e["metadata"] = json!({"tenant_id": "other", "user_id": "someone-else"})
                    }),
                ),
            ] {
                let mut entry = profile_entry(pref, &cid('1'));
                mutate(&mut entry);
                let bad_run = ScriptedRun {
                    pages: vec![(
                        0,
                        json!({
                            "total": 1,
                            "items": [record('1', pref, "user", "conversation", 0)]
                        }),
                    )],
                    profile: json!({"authoritative": [entry]}),
                };
                let fake = FakeRuntime::install(&base.join(tag), &[bad_run])?;
                let err = stage(&old, &v2.join(format!(".stage-{tag}")), &fake.runtime_dir)
                    .unwrap_err()
                    .to_string();
                assert!(!err.contains("canary-"));
            }

            assert_source_unchanged(&old, &db_bytes, &runtime_bytes, &before)?;
            fs::remove_dir_all(base)?;
            Ok(())
        }
    }
}
