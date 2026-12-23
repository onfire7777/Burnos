# Scope Boundary Checklist (`t_3e460ed2`)

| Boundary / Requirement | Disposition | Verification in `./repo` (`f50629f3`) |
|---|---|---|
| Rust-only BurnOS code & dependencies (Mnemosyne is the sole non-Rust exception) | **ENFORCED** | `Cargo.toml` and `Cargo.lock` are untouched (`cargo run --offline --locked --bin audit` passes); `src/continuity/**` uses zero external crates, zero build scripts, zero non-Rust files, and `#![forbid(unsafe_code)]`. |
| Active Codex checkout isolation | **ENFORCED** | Never opened, edited, built, tested, or touched. All work stays inside this scratch workspace with isolated `CARGO_TARGET_DIR` / `CARGO_HOME` / `HOME` / `TMPDIR`. |
| Private memory & live credentials isolation | **ENFORCED** | Zero access to `~/.mnemosyne`, `~/Library/Application Support/BurnOS*`, or credentials. Zero network access (`CARGO_NET_OFFLINE=true`). 100% synthetic fictional fixtures. |
| Codex overlap: Mnemosyne packaging, CPython runtime, stdio spawn, HMAC launcher, v0.27 importer (`src/mcp.rs`, `src/memory.rs`, `src/bin/memory_*.rs`) | **DEFERRED (Codex)** | Untouched in `./repo`. `src/continuity/mnemosyne/` provides the decoupled `MnemosyneTransport` adapter + synthetic fixture harness pinned to `1.7.0+89d3488b`. |
| Codex overlap: Local GGUF catalog, Frink decoder, OS HTTPS clients (`src/models.rs`, `src/cloud/*`, `src/harness/providers.rs`, `src/privacy.rs`) | **DEFERRED (Codex)** | Untouched in `./repo`. `src/continuity/provider/` provides continuity handoff, failure classification, retry/backoff, circuit breaker, explicit fallback policy, and mock providers. |
| Out-of-scope: Agent task scheduling / delegation / cron | **EXCLUDED** | Absent from `src/continuity/**` (`flush` is strictly host-driven). |
| Out-of-scope: Skills registry / Mnemosyne skill tools | **EXCLUDED** | `skill_*` and `framework_import` explicitly excluded from `MnemosyneAdapter`. |
| Out-of-scope: Concrete storage backend implementation | **EXCLUDED** | Only abstract `ContextPersistence` trait + in-memory test double live in `src/continuity/context/`. |
| Cross-platform parity (macOS + Windows) | **IN SCOPE** | Verified via dual-profile (`PlatformProfile::MacOs` + `PlatformProfile::Windows`) synthetic tests on `aarch64-apple-darwin` plus `x86_64-pc-windows-gnullvm` cross-check. |
