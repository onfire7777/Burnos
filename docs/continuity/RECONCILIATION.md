# BurnOS 2.0 Continuity Reconciliation Note (`t_3e460ed2` / `t_a72ed369`)

## 1. Read-Only Evidence Basis
All inspections stayed strictly read-only with respect to Codex's owned modules and never accessed private user memory stores or credentials:

- **Target BurnOS 2.0 isolated snapshot:** `./repo` based on `f50629f3a09ea53576fd42050ddc0f7a66eeecdb` (`burnos 2.0.0-alpha.1`).
- **Original read-only Codex audit anchor (`t_a72ed369`):** `codex/burnos-2-rust` @ `732170889ce0ed0fe490d6fb3292a7f679470ae4`.
- **Docs audited in `./repo`:** `docs/v2/PLAN.md`, `MEMORY.md`, `MODELS.md`, `HERMES.md`, `SOURCES.md`.
- **Source audited in `./repo`:** `src/lib.rs`, `src/privacy.rs`, `src/memory.rs`, `src/mcp.rs`, `src/store.rs`, `src/cloud/{mod,wire}.rs`, `src/harness/{conversation,providers,recall/delivery}.rs`, `src/bin/audit.rs`, `tests/memory.rs`.
- **Upstream Mnemosyne contract pin (zero user memory read):** `onfire7777/Mnemosyne@main` @ `89d3488b22d0da992f6bfe1bd6d0008e19b68592` (`mnemosyne-memory` `1.7.0+89d3488b`, MCP `2025-11-25`), matching `src/memory.rs::{REVISION, VERSION}`.

---

## 2. Reconciled Status in `f50629f3` (Deferred Codex Ownership)

Codex already covers the following areas in `f50629f3`; all remain untouched by `src/continuity/**`:

1. **Mnemosyne packaging, live subprocess launch, warm reuse & voice UX (`src/mcp.rs`, `src/memory.rs`, `src/memory/*`, `src/bin/memory_*.rs`, `src/harness/recall*`):**
   - Single-owner stdio MCP `2025-11-25` client with 2 MiB frame bound, narrowed child environment, 32-byte `getrandom` HMAC-SHA256 session tokens, and 15 `REQUIRED` tool check.
   - **Closed between `73217088` and `f50629f3`:** `Connection::reusable()` keeps the warm Mnemosyne session after ordinary JSON-RPC/tool rejections or local validation failures, only reconnecting on transport/framing/timeout faults.
2. **Unified Rust privacy detector (`src/privacy.rs`):**
   - **Closed between `73217088` and `f50629f3`:** Shared `crate::privacy::sensitive()` covers credential patterns, ANSI/C1 escape stripping, invisible/bidi control stripping, Basic-auth decoding, and spoken secret phrases.
3. **Model discovery, local Frink inference & OS HTTPS transports (`src/models.rs`, `src/brain/*`, `src/cloud/*`, `src/harness/{model_picker,providers}.rs`):**
   - Dense Qwen3 GGUF catalog + SHA-256 check, CPU-only Frink decoder, native `NSURLSession` / `WinHTTP` HTTPS transports, `Secret::drop` volatile zeroization, and session-only provider approvals.
4. **Monolithic profile persistence (`src/store.rs`):**
   - `profile.json` atomic writes with `active.lock`, `CHAT_HISTORY = 16`, `EXTENDED_HISTORY = 40`, and restart invalidation of live job grants.

---

## 3. Verified Gaps Addressed in `src/continuity/**`

1. **Bounded Local Context Lifecycle, Correction & Privacy Isolation (`src/continuity/context/`):**
   - Decoupled `ContextPersistence` and `TokenEstimator` seams testable without GGUF weights or concrete storage backends.
   - Structured `TurnStatus` (`Active`, `Amended`, `Tombstoned`), per-turn `PrivacyTag` / `ExportTarget` egress gates, `VoiceGuard` control/invisible-separator blocking, `paused_after` pause isolation, atomic `BURNOS-CORRECTION-PENDING v1\n` review fence, and cross-platform versioned `ContextSnapshot` v1 codec with FNV-1a checksums and macOS/Windows CRLF/LF parity.
2. **Decoupled Rust Mnemosyne Adapter & Synthetic Harness (`src/continuity/mnemosyne/`):**
   - `tests/memory.rs` in `f50629f3` still requires `#[ignore]` + an external `BURNOS_TEST_MEMORY` CPython bundle.
   - `BurnosMnemosyneAdapter<T>` + `SyntheticMnemosyneTransport` + `TransportFault` provide 100% offline, un-ignored, clock-driven verification of pinned `1.7.0+89d3488b` handshakes, bounded retrieval, pre-send + post-retrieval privacy isolation, `Supersede` / `Redact` / `ForgetOne` / `ForgetMatching` correction receipts, `[2, 5, 15, 45, 120]`s backoff, 24h expiry, and crash-idempotent `observation_id` replay.
3. **Model-Provider Continuity, Switching Handoff & Outage-Retry / Fallback (`src/continuity/provider/`):**
   - `src/cloud/wire.rs` and `src/cloud/mod.rs` in `f50629f3` still return untyped `&'static str` errors without retry/backoff, Retry-After parsing, circuit breaker, or explicit fallback policy, and `src/harness/providers.rs` still performs hard `new_conversation()` resets on cloud chat activation.
   - `ContinuityProviderRouter` + `ScriptedMockProvider` deliver typed HTTP / `NSURLSession` / `WinHTTP` failure classification, bounded retries, deterministic `Closed` / `Open` / `HalfOpen` circuit breaking, `FailClosed`-by-default opt-in fallback policies, and privacy-preserving `ContinuityHandoff` across provider switches.
4. **Cross-Platform End-to-End Orchestration (`src/continuity/orchestrator.rs`, `tests/continuity_e2e.rs`):**
   - Coordinates local context, Mnemosyne adapter, and provider router end-to-end across `PlatformProfile::MacOs` and `PlatformProfile::Windows` with 18 dual-platform E2E tests (72 integration tests + 2 BurnOS contract-parity unit tests total).
