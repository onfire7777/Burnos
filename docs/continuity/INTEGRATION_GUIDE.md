# BurnOS 2.0 Continuity Integration Guide (`t_3e460ed2` / `t_ec8ae289`)

## 1. Purpose & Verified Snapshot Basis

This guide documents the isolated, pure-Rust `burnos::continuity` module tree (`src/continuity/**` and `tests/continuity_*.rs`) integrated inside the isolated `f50629f3` BurnOS snapshot without altering `Cargo.toml`, `Cargo.lock`, or any Codex-owned runtime, packaging, transport, or UI files.

| Item | Verified Basis |
|---|---|
| Target BurnOS 2.0 isolated snapshot base | `f50629f3a09ea53576fd42050ddc0f7a66eeecdb` (`burnos 2.0.0-alpha.1`) |
| Earlier read-only Codex audit anchor (`t_a72ed369`) | `codex/burnos-2-rust` @ `732170889ce0ed0fe490d6fb3292a7f679470ae4` (delta through `f50629f3` reconciled below; **final reconciliation against active HEAD remains a human pre-merge step**) |
| Upstream Mnemosyne contract pin | `onfire7777/Mnemosyne@main` @ `89d3488b22d0da992f6bfe1bd6d0008e19b68592` (`mnemosyne-memory` `1.7.0+89d3488b`, MCP `2025-11-25`) |
| BurnOS v0.27 baselines | Windows `fffce3370c91e6aef34798e32a56e3b0c794fd6d`, macOS `ec6a94e939bdba4b0e6c35208b29529a8a20dcff` |
| Toolchain & Rust-only compliance | Rust edition `2024`, **0** new external crates (`Cargo.toml` and `Cargo.lock` untouched; `audit` passes), `#![forbid(unsafe_code)]` on `src/continuity/**`, zero build scripts, zero non-Rust files |
| Target verification matrix | Full offline test suite + `clippy` + `rustfmt` + `audit` on `aarch64-apple-darwin`, plus `cargo check --target x86_64-pc-windows-gnullvm` cross-check |

---

## 2. Delta Reconciled Between `73217088` and `f50629f3`

Comparing `f50629f3` (read-only inside `./repo`) against the earlier `73217088` reconciliation note shows two gaps Codex has already closed upstream, while the core continuity seams remain open:

1. **Already closed in `f50629f3` (do not overwrite):**
   - **Shared Rust privacy gate (`src/privacy.rs`):** Codex unified credential/secret detection (including ANSI/C1 stripping, invisible/bidi control stripping, AWS/Google/GitHub/Slack/Stripe/JWT/URL-auth/Basic-auth patterns, and spoken phrases) into `src/privacy.rs::sensitive()`. `src/continuity/mod.rs` includes a contract-parity test verifying alignment between `StrictContextPrivacyGuard` and `crate::privacy::sensitive`.
   - **Warm MCP session reuse on ordinary rejections (`src/mcp.rs`, `src/memory.rs`):** Codex added `Connection::reusable()` so `Client` keeps the warm Mnemosyne subprocess after local validation errors or well-framed JSON-RPC/tool refusals, dropping the session only on timeouts, broken pipes, or framing/ID mismatches.
2. **Still open in `f50629f3` (addressed by `src/continuity/**`):**
   - Decoupled, zero-dependency `BoundedLocalContextWindow`, structured `TurnStatus` (`Active` / `Amended` / `Tombstoned`), per-turn `PrivacyTag`/`ExportTarget` gates, `VoiceGuard` control/invisible-separator rejection, `paused_after` pause isolation, atomic `BURNOS-CORRECTION-PENDING v1\n` review fence, and versioned cross-platform `ContextSnapshot` v1 codec (`src/continuity/context/`).
   - Decoupled `MnemosyneTransport` trait + `BurnosMnemosyneAdapter<T>` + pure-Rust `SyntheticMnemosyneTransport` fixture harness enabling deterministic, un-ignored offline tests of retrieval, corrections (`Supersede` / `Redact` / `ForgetOne` / `ForgetMatching`), clock-driven retry/backoff/expiry, and fault injection without CPython or live user memory (`src/continuity/mnemosyne/`).
   - Structured HTTP/OS-transport failure classification (`NSURLSession` / `WinHTTP`), bounded retry/backoff/Retry-After, deterministic per-provider circuit breaker (`Closed` / `Open` / `HalfOpen`), explicit opt-in `FallbackPolicy` (`FailClosed` default), and privacy-safe `ContinuityHandoff` across provider switches instead of hard `new_conversation()` resets (`src/continuity/provider/`).
   - End-to-end `ContinuityOrchestrator` coordinating local context, Mnemosyne, and provider switching across macOS and Windows profiles (`src/continuity/orchestrator.rs`).

---

## 3. Architecture & Combined Module Map

All continuity sub-cards (`t_a72ed369`, `t_1869ca55`, `t_242ea898`, `t_d34bffe9`, `t_ec8ae289`) live cleanly under `src/continuity/` with `#![forbid(unsafe_code)]`:

| Module | Source Card | Key Exported Types | Target Seam in BurnOS 2.0 (`f50629f3`) |
|---|---|---|---|
| `src/continuity/{mod,types,privacy,traits}.rs` | `t_a72ed369` | Shared IDs, `Clock`/`VirtualClock`, `BaselinePrivacyGuard`, `LocalContextWindow`, `MnemosyneAdapter`, `ProviderContinuityRouter` | Exposed via `pub mod continuity;` in `src/lib.rs` |
| `src/continuity/context/{mod,policy,recap,snapshot}.rs` | `t_1869ca55` | `BoundedLocalContextWindow`, `StrictContextPrivacyGuard`, `InMemoryContextPersistence`, `ContextSnapshot` v1 codec | Wraps `src/store.rs::Store` (`ContextPersistence`), complements `src/privacy.rs`, and decouples `src/brain/{window,pressure}.rs` |
| `src/continuity/mnemosyne/{mod,adapter,filter,synthetic}.rs` | `t_242ea898` | `BurnosMnemosyneAdapter<T>`, `SyntheticMnemosyneTransport`, `TransportFault`, `SyntheticFixtures` | Wraps `src/mcp.rs::Connection` + `src/memory.rs::Server` HMAC signer (`MnemosyneTransport`) and replaces `Instant::now()` in `src/harness/recall/delivery.rs` |
| `src/continuity/provider/{mod,circuit,classify,handoff,mock,retry,router}.rs` | `t_d34bffe9` | `ContinuityProviderRouter`, `CircuitBreaker`, `classify_http_status`, `classify_platform_transport_error`, `ScriptedMockProvider` | Wraps `src/cloud::Route` (`NSURLSession`/`WinHTTP`) + `src/brain::Dispatcher` (`ModelProvider`) and replaces hard conversation reset in `src/harness/providers.rs` |
| `src/continuity/orchestrator.rs` | `t_ec8ae289` | `ContinuityOrchestrator`, `ChatScope`, `MemoryMode`, `Recall`, `ChatOutcome`, `DeliveryReport`, `ContinuityError` | Coordinates `src/harness/{conversation,providers,recall}.rs`, `src/memory.rs`, and `src/store.rs` |

---

## 4. Deferred Codex Ownership & Out-of-Scope Boundaries

1. **Deferred to Codex (kept untouched in `./repo`):**
   - Embedded CPython + SQLite Mnemosyne packaging (`src/bin/memory_pack.rs`, `src/bin/shared/memory_bundle.rs`) and v0.27 SQLite importer (`src/bin/memory_import.rs`).
   - Live stdio MCP subprocess launch, narrowed child environment, 32-byte `getrandom` HMAC-SHA256 session token signing, and 2 MiB framing (`src/mcp.rs`, `src/memory.rs::Server`).
   - Local dense Qwen3 GGUF catalog, SHA-256 verification, Frink CPU decoder / KV-cache (`src/models.rs`, `src/brain/{dispatch,runtime,hosted}.rs`).
   - Native OS HTTPS clients (`src/cloud/{mac,windows,wire}.rs`: `NSURLSession` / `WinHTTP`), OS protected API-key fields (AppKit / CredUI), `Secret::drop` zeroization, shared `src/privacy.rs`, and voice/orb confirmation UX (`src/harness/{model_picker,recall*,personal}.rs`).
2. **Explicitly Out of Scope (separate Kanban cards — verified absent from `src/continuity/**`):**
   - Agent task scheduling, cron, background worker pools, and task delegation (`ContinuityOrchestrator::flush` is strictly a synchronous host-driven pass).
   - Mnemosyne skills registry and the 5 skill tools (`skill_search`, `skill_get`, `framework_import`, `skill_forget`, `skill_outcome`).
   - Concrete durable storage backend (SQLite / encrypted DB / `profile.json` locking engine) — only the abstract `ContextPersistence` trait and synthetic in-memory test store live here.

---

## 5. Exact Step-by-Step Integration Procedure

Execute these steps on a clean integration branch after confirming Codex's latest commits on `Burnos` have landed and passed `cargo test`:

### Step 1 — Pre-Merge Re-Verification Against Live HEAD
1. Inspect `git log f50629f3a09ea53576fd42050ddc0f7a66eeecdb..HEAD --stat` on `Burnos` to check whether Codex changed:
   - `src/memory.rs` (`REVISION`, `VERSION`, required tools list, or `Server::invoke` payload shapes),
   - `src/mcp.rs` (timeout signatures, `reusable()`, or error mapping),
   - `src/cloud/{mod,wire,protocol}.rs` (HTTP/transport error types or `Route`),
   - `src/store.rs` (`CHAT_HISTORY`, `EXTENDED_HISTORY`, `Profile.history`, `Dialogue`, `active.lock`),
   - `src/harness/{conversation,providers,recall/delivery}.rs` and `src/privacy.rs`.
2. Confirm `Cargo.toml` / `Cargo.lock` remain unchanged and `cargo run --offline --locked --bin audit` continues to pass.

### Step 2 — Apply the Patch (`src/continuity/**`, `tests/continuity_*.rs`, `src/lib.rs`)
1. Apply the unified patch (`t_3e460ed2-continuity.patch`) cleanly on top of `f50629f3` (or rebase if `src/lib.rs` moved).
2. Keep `#![forbid(unsafe_code)]` enabled in `src/continuity/mod.rs`.
3. Keep all 9 synthetic integration test suites (`tests/continuity_*.rs`, 72 tests) plus the unit parity tests in `src/continuity/mod.rs` running unconditionally on every `cargo test` run without `#[ignore]` or live `BURNOS_TEST_MEMORY` bundles.

### Step 3 — Wire `ContextPersistence` and `TokenEstimator` (`src/store.rs`, `src/brain/`)
1. Implement `ContextPersistence` on a thin adapter over Codex's `src/store.rs::Store` (using `active.lock` + atomic temp-file rename):
   - Persist `ContextSnapshot` (`schema_version`, `platform`, `payload`, `checksum_fnv64`) in the same atomic slot as the conversation record so the `BURNOS-CORRECTION-PENDING v1\n` fence is durable across crashes/restarts.
   - Never persist ephemeral session grants (`hosted_grant`, `privacy.allowed_hosted_grant`) or `this_launch` flags (already stripped by `BoundedLocalContextWindow::snapshot`).
2. Implement `TokenEstimator` over Frink's `GgufBpeTokenizer` for production chat, while retaining `WhitespaceTokenEstimator` for offline synthetic tests.
3. Keep `src/privacy.rs::sensitive` as the primary regex-backed detector in production and layer `StrictContextPrivacyGuard` + `VoiceGuard`'s per-turn `ExportTarget` / `PrivacyTag` / control-character / invisible-separator policy around continuity boundaries.

### Step 4 — Wire `MnemosyneTransport` Over Codex's Live MCP Client (`src/mcp.rs`, `src/memory.rs`)
Follow the full RPC mapping table in [MNEMOSYNE_ALIGNMENT.md](MNEMOSYNE_ALIGNMENT.md):
1. Implement `MnemosyneTransport` on `LiveMcpTransport` wrapping `src/mcp.rs::Connection` (preserving `Connection::reusable()`) and `src/memory.rs::Server`'s per-process HMAC-SHA256 session signer (`tenant = "burnos"`, `user = "owner"`, `branch = "main"`).
2. Pass per-request `timeout_ms` (`125` ms background retrieval vs `12_000` ms explicit mutations) through `Connection::rpc` instead of the hardcoded `12s` in `Connection::call`.
3. Map transport errors into typed `MemoryError` variants (`Timeout`, `Unavailable`, `MalformedResponse`) and tear down/restart the child CPython process **only** when `!connection.reusable()` — never on policy rejections (`PrivacyBlocked`, `StaleSource`, `Conflict`, `Paused`).
4. Lower `MnemosyneRequest::Redact { cid, .. }` to `forget(cid, branch="main", all_branches=true)` until upstream `onfire7777/Mnemosyne` adds a dedicated `redact` tool, verifying `branches_erased` contains `"main"` and `branches_still_holding` is empty before returning `MnemosyneResponse::Redacted { cid }`.
5. Inject `SystemClock` (`impl Clock`) into `src/harness/recall/delivery.rs` and drive retries through `ContinuityOrchestrator::flush` on the host turn loop.

### Step 5 — Wire `ModelProvider` Over Codex's Local & Cloud Backends (`src/brain/`, `src/cloud/`)
1. Implement `ModelProvider` for:
   - `ProviderId::LocalBundled` / `ProviderId::LocalCustom(_)` over Codex's resident Frink `brain::Dispatcher`.
   - `ProviderId::HostedOpenAi` and `ProviderId::HostedOpenRouter` over Codex's `src/cloud::Route` (`NSURLSession` on macOS, `WinHTTP` on Windows), keeping `store: false`, redirect refusal, cookie stripping, and fixed hosts intact.
2. Map HTTP status codes and OS transport faults through `continuity::provider::classify::{classify_http_status, classify_platform_transport_error, parse_retry_after_ms}` instead of untyped `&'static str` errors in `src/cloud/wire.rs` and `src/cloud/mod.rs`.
3. Replace the hard `new_conversation()` reset in `src/harness/providers.rs` and silent drop in `src/harness/conversation.rs` with `ContinuityOrchestrator::chat(...)` so:
   - Switching to a hosted route preserves only turns authorized for that exact `SessionGrantId` and strips all `LocalOnly` turns, `memory_bindings`, and `recap_excerpts`.
   - Switching back to or falling back to an explicitly approved local route retains eligible local context and never leaks a hosted grant onto a local turn or a different hosted provider.
   - `FallbackPolicy` defaults to `FailClosed` and only allows explicitly approved local fallback routes (`ExplicitLocalFallback` or local-only `ApprovedChain`).

### Step 6 — Wire Voice-Driven Mode Changes, Corrections & Review Fence Recovery
1. Route voice pause / resume / explicit-only / automatic toggles to `ContinuityOrchestrator::set_memory_mode`, which persists cancellation of pending observations before admitting new turns and isolates paused private chat behind `paused_after`.
2. Route voice-approved `Supersede`, `Redact`, `ForgetOne`, and `ForgetMatching` commands to `ContinuityOrchestrator::correct` (handling `ContinuityError::ReviewRequired` by prompting the owner to reconcile any interrupted `BURNOS-CORRECTION-PENDING v1\n` fence).
3. On application startup, restore active conversations through `ContinuityOrchestrator::restore_chat`, which validates snapshot checksum/schema/conversation ID/pending observation bindings and revokes prior-launch session grants.

### Step 7 — Post-Integration Verification Checklist
1. Run `cargo test --offline --locked` on macOS (`aarch64-apple-darwin`) and verify all 72 continuity integration tests + 2 contract-parity unit tests pass alongside BurnOS's existing tests.
2. Run `cargo fmt --check`, `cargo clippy`, and `cargo run --offline --locked --bin audit`.
3. Run `cargo check --offline --locked --target x86_64-pc-windows-gnullvm --lib` (and native `cargo test` on a Windows host/CI runner when available).
4. Run Codex's opt-in `#[ignore]` live Mnemosyne bundle tests (`BURNOS_TEST_MEMORY`) in an isolated test directory with disposable synthetic data to verify `LiveMcpTransport` end-to-end against `mnemosyne-memory 1.7.0+89d3488b`.

---

## 6. Cross-Platform Parity Notes (macOS vs. Windows)

Verified deterministically across `PlatformProfile::MacOs` and `PlatformProfile::Windows` in all 18 E2E tests and 54 module/contract tests (72 integration tests total + 2 BurnOS contract-parity unit tests):
- **Line endings & snapshots:** `ContextSnapshot` v1 encodes `\n` on macOS and `\r\n` on Windows, verifies FNV-1a checksums and schema versions identically, and round-trips snapshots written on one platform into the other without data loss or grant leakage.
- **Control & invisible-character filtering:** `VoiceGuard` blocks non-`\r`/`\n`/`\t` control bytes (including OSC/CSI escape sequences) and inspects stripped copies of zero-width/bidi separators while preserving `\r\n` and benign Unicode ZWJ sequences.
- **Transport fault classification:** `classify_platform_transport_error` normalizes macOS `NSURLSession` error codes and Windows `WinHTTP` error codes into identical `ProviderErrorKind` retryability, circuit-breaker, and fallback outcomes.
- **Limitation:** Windows runtime execution was not performed on physical Windows hardware in this scratch workspace; Windows verification rests on `x86_64-pc-windows-gnullvm` cross-compilation plus dual-profile synthetic test execution on Apple Silicon (`aarch64-apple-darwin`).
