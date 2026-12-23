# BurnOS 2.0 Mnemosyne Adapter Alignment Notes (`t_242ea898` / `t_3e460ed2`)

## 1. Snapshot Basis & Isolation
- **Target BurnOS snapshot:** `./repo` @ `f50629f3a09ea53576fd42050ddc0f7a66eeecdb` (`src/memory.rs::{REVISION, VERSION}` = `89d3488b22d0da992f6bfe1bd6d0008e19b68592` / `1.7.0+89d3488b`).
- **Rust-only & zero-dependency compliance:** `src/continuity/mnemosyne/**` is pure `std` Rust with `#![forbid(unsafe_code)]`, zero third-party crates, and zero live memory or credential access.
- **Deferred Codex ownership:** Embedded CPython/SQLite packaging (`memory_pack.rs`), v0.27 SQLite importer (`memory_import.rs`), live stdio subprocess launch + HMAC-SHA256 signer (`src/mcp.rs`, `src/memory.rs`), and voice confirmation UI (`src/harness/recall*.rs`) remain Codex-owned and untouched.
- **Out of scope:** Mnemosyne skill tools (`skill_search`, `skill_get`, `framework_import`, `skill_forget`, `skill_outcome`), agent task scheduling, and concrete storage backends.

## 2. Live `MnemosyneTransport` RPC Mapping (`src/mcp.rs` + `src/memory.rs`)

| `MnemosyneRequest` Variant | Codex MCP Tool (`tools/call`) | Signed Role / Trust Tier | `MnemosyneResponse` Mapping |
|---|---|---|---|
| `HealthCheck` | `list_memories` (`{"limit": 1}`) | `reader` / `1` | `Healthy { total_records: data["total"] }` |
| `Capture` | `capture` (`actor`, `fresh_user_statement`, `source_type: "conversation"`, `source_identity: "burnos"`) | `agent` / `0` (user fresh) or `2` (proposal) | `Captured { cid, idempotent }` (`created == true \|\| idempotent == true`) |
| `ObserveTurn` | `observe_turn` (`session_id`, `observation_id`, `mentioned_at`, `user_text`, `assistant_text`, `source_trust_tier: 1`) | `agent` / `1` | `Observed { episode_id, working_items }` |
| `Search` | `search` (`query`, `lean: true`, `token_budget`, `max_trust_tier: 1`, `max_sensitivity: 0`, optional `session_id`) | `reader` / `1` | `SearchHits { hits, abstained }` |
| `GetRecord` | `get` (`id: cid`, `branch: "main"`, `max_sensitivity: 0`) | `reader` / `1` | `Record(Some(rec))` when `kind == "evidence" && !erased`; else `Record(None)` |
| `ProfileContext` | `profile_context` (`{}`) | `reader` / `1` | `Preferences(authoritative)` mapping active `explicit_preference` with `source_evidence_cids` |
| `ProfileRecordExplicit` | `profile_record_explicit` (`statement`, `source_evidence_cids: [source_cid]`) | `agent` / `0` | `PreferenceRecorded { active }` |
| `Supersede` | `supersede` (`id: prior_cid`, `content: replacement`, `actor: "user"`, `branch: "main"`) | `agent` / `0` | `Superseded { prior_cid: receipt["supersedes"], new_cid: receipt["id"] }` |
| `ForgetOne` | `forget` (`cid`, `branch: "main"`, `all_branches: true`) | `consolidator` / `0` | `ForgotOne { cid, branches_erased, branches_still_holding }` (reject if `resolved_from` present) |
| `ForgetMatching` | `forget_matching` (`query`, `dry_run`, optional `confirm_token`) | `consolidator` / `0` | `ForgetPreview { count, confirm_token, snippets }` or `ForgotMatching { erased_cids, refused_count, branches_still_holding }` |
| `Redact` | Lowered to `forget(cid, branch="main", all_branches=true)` until upstream adds a dedicated `redact` RPC | `consolidator` / `0` | `Redacted { cid }` only when `branches_erased` contains `"main"` and `branches_still_holding` is empty |

## 3. `f50629f3` Alignment Notes
- `src/mcp.rs::Connection::reusable()` already preserves the warm Mnemosyne subprocess across ordinary tool/RPC refusals; `LiveMcpTransport` should preserve that behavior while exposing per-request `timeout_ms` (`125` ms background retrieval vs `12_000` ms explicit mutations) through `Connection::rpc`.
- `src/privacy.rs::sensitive()` is already unified across `f50629f3`; `BurnosMnemosyneAdapter` enforces pre-send and post-retrieval privacy checks independently via `PrivacyGuard` so synthetic tests remain zero-dependency and offline.
- `src/harness/recall/delivery.rs` should inject `&dyn Clock` in place of `Instant::now()` / `store::now()` and drive `ContinuityOrchestrator::flush` on the host turn loop.
