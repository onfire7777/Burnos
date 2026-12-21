# Rust desktop migration work map

[Decisions and terms](DECISIONS.md) · [Plan](../docs/v2/PLAN.md) · [Reference behaviors](../docs/v2/LEGACY.md) · [Hermes inventory](../docs/v2/HERMES.md)

Adapt the [Rust Anything migration method](https://github.com/erkamyaman/rust-anything/tree/8b704046dfdbdc4e989d02d94a73770cf33567af/skills/rust-anything) to a C++ GUI with no supported source adapter. Keep cases and independent checks in this Cargo workspace. No generated bindings or old runtime fallback. A passing source comparison or headless test has narrower scope than a native end-to-end result.

| Unit | Owner and scope as of 2026-12-21 07:14 UTC | Cases before integration |
|---|---|---|
| M01 | Desktop owner, shared state, speech routing, native windows and installer | Rehearse recorded settings, run native Mac onboarding, inspect Win32 import table, test OS-specific controls |
| M02 | VAD port, src/vad.rs, tests/vad.rs and research/vad.md | GGML Silero 6.2.0 weights, recurrent state, near voice, noise, clipping, configurable pause and false starts |
| M03 | Speech synthesis port, src/kokoro/ and research/voice.md | Original Kokoro data, pure Rust English output, pronunciation, intelligibility, first chunk timing, interruption |
| M04 | Desktop owner, provider selection and integration | No sign-in on first use, explicit consent to connect, secure credential handling, fake endpoint test |
| M05 | Independent Windows UI automation unit, src/platform/win_access.rs and research/windows.md | Stable target, protected fields, cancellation, action verification, linkage |

[Inventory](../docs/v2/SOURCES.md) and [expanded scope](../docs/v2/HERMES.md) also cover the remaining agent tools, UI, account, scheduling, memory and integration work.
