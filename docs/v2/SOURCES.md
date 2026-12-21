# BurnOS 2.0 · Feature inventory

[Build plan](PLAN.md) · [GitHub list](https://github.com/stars/onfire7777/lists/burnos-2-0)

The list contained **11 repositories** at the first read on 2026-12-21 UTC, with no next page. All 11 default branches were checked out at the revisions below. This is a feature-family review of each README and selected source and tests. It does not claim exhaustive line review, product testing or equivalent performance. Order follows the list. The two BurnOS baselines are additional. Each linked file is pinned to the reviewed revision.

**Core** means essential for the desktop assistant, **Next** means a specific expansion after its dependencies pass, and **Leave out** means the cost, permission or product surface does not earn a place by default. These are scope decisions. Implementation evidence is separate.

## The two baselines

- [Windows 0.27.0](https://github.com/onfire7777/Burnos/tree/fffce3370c91e6aef34798e32a56e3b0c794fd6d) is the GitHub source at review. Both main and dev pointed at this revision. The full download advertised there is older. Use the code contract when judging parity.
- The local macos-port branch of the same Git remote is at `ec6a94e939bdba4b0e6c35208b29529a8a20dcff`. Its CMake build number is **15**. The running-install baseline on the review machine is **0.27.0 build 12** per the installed plist. mac.15 source adds the paired Windows MCP handshake, memory binding and key sequencing fixes. A stale build manifest says mac.10. Neither source nor plist proves a live interaction.
- REA static desktop inspection `ev_18307ac55ee10e39e7b93c57893d1086d5bdc17e6a60ec7d0638240fc749f55c` covered 4,015 entries, probing 80 files. It found native executable headers and Qt markers, including a separate sherpa speech helper. It did not observe loaded libraries or audio. Installed main executable SHA-256 is `9fd3ca54923ab3f7f85e5b51fcb1cb5f5ed3b6b77cb72056f07550145b65cd10`.
- Both copies of [orbwidget.cpp](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L381-L558) hash to `89eecd53701b4c90c96dff62fe4e6fd1ddecb2df01f942af8f99ef63bf1217b7`. Use its actual paint path over the marketing movie.

| ID | Existing capability and evidence | Carry forward and improve |
|---|---|---|
| B01 | [Orb](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp) · transparent draggable topmost, size 140–320 default 210, position, five wisps, pulse, shimmer, voice rings, input warp, work arc, status and notices | Core. Render once in Rust with elapsed time. Keep click mute, double stop, right-click settings/exit. Distinguish listening, capturing, muted, waiting, thinking, preparing, talking, dictating, working, setup and stopped. |
| B02 | [Microphone and recognition](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/sttengine.cpp) · Parakeet TDT v3, Silero, thresholds, device, pause, pre-roll, interruption, model setup | Core. Keep local recognition and bounded buffers. Measure short phrases, long speech and route changes. Reject late hypotheses. |
| B03 | [Speech output](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/ttsengine.cpp) · Kokoro v0.19, eleven voices, volume and queued speech | Core. Play as soon as a sentence is ready. Keep voice quality and selection as release gates even if bootstrap voice differs. |
| B04 | [Keyword spotting](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/keywordspotter.cpp) and [owner voice](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/voicecheck.cpp) · Zipformer, custom wake name, enrollment and ERes2Net | Core wake controls. Next, validate noisy-room accuracy and impostor rejection. A transcript prefix is weaker than keyword spotting. No voice-only authority for sensitive actions. |
| B05 | [Local controls](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp) · conversational mute, unmute, wake, start/stop dictation, literal held dictation, read-back, preferences and hard stop | Core. Voice mute ends dictation. Click can pause it. Never treat dictated text as an instruction. Reject negated commands, a deliberate fix to the old matcher. Expose actual mic closure separately. |
| B06 | [Agent](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp) · foreground conversation, working model, concurrent jobs, progress, steering, cancellation, history, profiles, retrieval, forget, books and BurnSkills | Core. Explicit persistent facts with provenance, local private sessions, bounded jobs, recoverable output, budget and cancel. Next, Mnemosyne protocol compatibility and book ingestion. |
| B07 | [Providers](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/openrouter.cpp) · streaming, OpenRouter, ChatGPT, Claude and Codex subscriptions, per-role model and answer budget | Core compatible endpoint. Next, documented provider authorization and streaming adapters. Do not bundle CLIs or borrow sign-in credentials. |
| B08 | [Computer tools](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/computeruse.cpp) · app and window, pointer, text, shortcut, scrolling, screenshots, files, processes and commands. Mac also has a paired Windows bridge | Core. Local, semantic controls first. Require explicit target, stale-state checks and interruption. Next, scoped cross-machine requests with confirmed outcomes. |
| B09 | [Research](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/webbrowser.cpp) · isolated profile, search, open, navigate, links, PDF extraction | Core retrieval with citations. Next, browser sessions with isolation, separate host approval and Rust PDF extraction. No bundled browser or PDF.js. |
| B10 | [MCP](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mcp.cpp), OAuth and [Composio](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/composio.cpp) · discovery, tools, resources, prompts, questions, authorization, exporting skills | Private [Mnemosyne](MEMORY.md) over signed local stdio. Next, general transports, consent, scopes and integration-specific tests. A tool description has no authority. |
| B11 | [Settings](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/settingsdialog.cpp) · device, voices, shortcuts, wake, models, providers, storage, privacy, browser, monitoring and troubleshooting | Core. Private 2.0 profile, explicit migration, separate secrets, Rust packager, doctor and reproducible probes. Preserve rollback. |

## The eleven reference repositories

### 1. [walidboulanouar/freefall](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/README.md) · MIT

Voice or WAV, partial speech, instant local commands, push-to-talk, app-private or changed frames, multi-display transforms, planner and decision model, streaming commands, local or hosted speech, Live duplex, find/check/act, provider benchmarks, six timing stages, MCP and a separate brain server.

Core. Resolve the named control before pixels. Require a current target and apply one action at a time. Local stop and manual takeover outrank pending inference. Keep dry-run, foreground and app-specific background modes separate. Next, consent-bound Live and timing replay. Leave out the separate Python brain and automatic paid provider selection.

[instant.py](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/instant.py) · [resolve.py](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/live/resolve.py) · [gate.py](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/safety/gate.py) · [agent.py](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/live/agent.py)

### 2. [criptogus/HermesOffice](https://github.com/criptogus/HermesOffice/blob/3120f8ff0715d815214ffd1ac0e517f86dfb74dd/README.md) · Apache-2.0

Local DOCX, XLSX, PPTX, PDF and Markdown editing, document search, tool calls, snapshots, diffs and paragraph-level round trips.

Core. Preview proposed edits and keep the original. Next, per-format readers and round-trip fixtures that compare untouched entries. Leave out the full office UI, sharing service and enterprise modules. The Apache license excludes ee/.

[roundtrip.test.ts](https://github.com/criptogus/HermesOffice/blob/3120f8ff0715d815214ffd1ac0e517f86dfb74dd/packages/docx-engine/tests/roundtrip.test.ts) · [README.md](https://github.com/criptogus/HermesOffice/blob/3120f8ff0715d815214ffd1ac0e517f86dfb74dd/README.md) · [LICENSE](https://github.com/criptogus/HermesOffice/blob/3120f8ff0715d815214ffd1ac0e517f86dfb74dd/ee/LICENSE)

### 3. [yungSNAT/reformed-agent](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/README.md) · MIT

Rust host-supplied providers/tools, interrupts, steering, token and result budgets, model routing, isolation, workspaces, session forks, migrations, checkpoints, cron, gateway, skills, MCP, ACP, delegation and evaluation. Its parity benchmark is tied to an earlier upstream revision.

Core. Retain the narrow embedded-host pattern and bounded results. Own the stop generation and execution authority. Next, replay and checkpoint comparison. Leave out the complete distribution, dashboards and dependencies such as rusqlite. Never count the port as proof of current Hermes parity.

[embed.rs](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/src/embed.rs) · [interrupt.rs](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/src/interrupt.rs) · [budget.rs](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/src/budget.rs) · [Cargo.toml](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/Cargo.toml)

### 4. [NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/README.md) · MIT + notice

Conversation and session search, persistent preferences, learning, skill create/update/rollback, tools, web, browser, files, shell, code, vision/media, model choice, interruption, handoff, parallel agents, Kanban, scheduled work, messaging and voice gateways, MCP, remote environments and training trajectories.

Core. Carry context across tasks, delegate bounded work, propose reusable skills after a verified outcome and surface progress through the orb. Next, scheduling, integrations, sandboxed workspaces and multi-device handoff. Leave out training infrastructure, mobile clients, every chat connector and privileged shell access by default. MIT source with an additional credential notice.

[delegate_task_tool.py](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/delegate_task_tool.py) · [skill_ledger.py](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/skill_ledger.py) · [session_search_tool.py](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/session_search_tool.py) · [toolsets.py](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/toolsets.py) · [LICENSE](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/LICENSE)

### 5. [onfire7777/universal-ai-skills-library](https://github.com/onfire7777/universal-ai-skills-library/blob/1c3f8818eec34b79a44b1abb1cf261bd321ec4d8/README.md) · MIT

Automatic preflight, complementary workflows, source facets, full bundles and supporting files, readiness and authorization, skill search, external registry routing, receipts, evidence review and native tooling.

Core. Index local skill descriptions, load the selected bundle lazily, preserve source and distinguish matched, loaded, executed and verified. Next, multi-stage evidence and capability checks. Leave out the Go executable, its managed runtimes and importing an entire catalog by default.

[workflow_plan.go](https://github.com/onfire7777/universal-ai-skills-library/blob/1c3f8818eec34b79a44b1abb1cf261bd321ec4d8/skill-router-cli/internal/skillservice/workflow_plan.go) · [workflow_plan_load.go](https://github.com/onfire7777/universal-ai-skills-library/blob/1c3f8818eec34b79a44b1abb1cf261bd321ec4d8/skill-router-cli/internal/skillservice/workflow_plan_load.go) · [workflow_review.go](https://github.com/onfire7777/universal-ai-skills-library/blob/1c3f8818eec34b79a44b1abb1cf261bd321ec4d8/skill-router-cli/internal/skillservice/workflow_review.go)

### 6. [vercel-labs/skills](https://github.com/vercel-labs/skills/blob/fbf1a44bbc4ba991ba6efdba08580f82dbbb8c75/README.md) · MIT

Find, add, list, try, scaffold, synchronize, remove, check and update skills across agents. Content hashes, scopes, lockfiles and source handling.

Core. Detect drift and duplicate names, prefer reviewed local inputs and keep immutable hashes. Next, deliberate registry import with update preview. Leave out Node, background installs and telemetry. A BurnOS hash must not claim lockfile compatibility without fixtures.

[hash.ts](https://github.com/vercel-labs/skills/blob/fbf1a44bbc4ba991ba6efdba08580f82dbbb8c75/src/skills/hash.ts) · [local.ts](https://github.com/vercel-labs/skills/blob/fbf1a44bbc4ba991ba6efdba08580f82dbbb8c75/src/lock/local.ts) · [README.md](https://github.com/vercel-labs/skills/blob/fbf1a44bbc4ba991ba6efdba08580f82dbbb8c75/README.md)

### 7. [CursorTouch/Windows-MCP](https://github.com/CursorTouch/Windows-MCP/blob/b4733e65edf49b401cb3dd507e6a8ef1daa4284d/README.md) · MIT

UI Automation, bounded tree walks and text, app/window and display inventory, snapshots, screenshots, wait conditions, pointer, keyboard, multi-select and edit, clipboard, scrape, files, processes, notification, registry, PowerShell and desktop ownership.

Core. Use Win32/UIA directly with bounded walks, mark truncation, release on interruption, validate DPI and focus. Next, multi-edit preview and explicit wait predicates. Leave out registry writes, remote desktop takeover, PowerShell and background hooks that block the user.

[budget.py](https://github.com/CursorTouch/Windows-MCP/blob/b4733e65edf49b401cb3dd507e6a8ef1daa4284d/src/windows_mcp/tree/budget.py) · [control.py](https://github.com/CursorTouch/Windows-MCP/blob/b4733e65edf49b401cb3dd507e6a8ef1daa4284d/src/windows_mcp/desktop/control.py) · [service.py](https://github.com/CursorTouch/Windows-MCP/blob/b4733e65edf49b401cb3dd507e6a8ef1daa4284d/src/windows_mcp/desktop/service.py)

### 8. [iFurySt/open-computer-use](https://github.com/iFurySt/open-computer-use/blob/9cd68cdb86abdf65b547783f0c4255f154ea5d45/README.md) · MIT

App-specific observations, AX caching, window targeting, element indices across a sequence, direct actions, drag, value setting, secondary actions, permission diagnosis, smoke fixtures, MCP and locked sessions.

Core. Bind references to one observation and recheck action identity. Cache within a read, never across clicks. Require a new observation after change. Next, background accessibility actions where the OS guarantees targeting. Leave out locked-device operation and the script bridge.

[AXSnapshotReadCache.swift](https://github.com/iFurySt/open-computer-use/blob/9cd68cdb86abdf65b547783f0c4255f154ea5d45/packages/OpenComputerUseKit/Sources/OpenComputerUseKit/AXSnapshotReadCache.swift) · [main.go](https://github.com/iFurySt/open-computer-use/blob/9cd68cdb86abdf65b547783f0c4255f154ea5d45/apps/OpenComputerUseWindows/main.go) · [README.md](https://github.com/iFurySt/open-computer-use/blob/9cd68cdb86abdf65b547783f0c4255f154ea5d45/README.md)

### 9. [CrossPaste/crosspaste-desktop](https://github.com/CrossPaste/crosspaste-desktop/blob/ae605241d9f6b309fdf0ed0097e37c87efe28c0a/README.md) · AGPL-3.0

Clipboard types, history, tags, search, OCR, per-device pairing and LAN sync, retention and cleanup, CLI, MCP, plugins.

Next. Explicit one-shot read, paste preview and optional local OCR with sensitive-field exclusion. Leave out ambient clipboard logging, default replication and plugin execution. Study behavior only. Do not import the AGPL implementation into BurnOS.

[mod.rs](https://github.com/CrossPaste/crosspaste-desktop/blob/ae605241d9f6b309fdf0ed0097e37c87efe28c0a/crates/crosspaste-core/src/paste/mod.rs) · [README.md](https://github.com/CrossPaste/crosspaste-desktop/blob/ae605241d9f6b309fdf0ed0097e37c87efe28c0a/README.md) · [LICENSE](https://github.com/CrossPaste/crosspaste-desktop/blob/ae605241d9f6b309fdf0ed0097e37c87efe28c0a/LICENSE)

### 10. [stencil-hq/tern](https://github.com/stencil-hq/tern/blob/5803524438263d8d76024bfbcf373c4b27eaf4f1/README.md) · MIT

Restorable sessions, agents, detachable work, blocks, command lenses, embedded viewers, shell integration, Git, SSH, remote surfaces, plugin SDK and diagnostics.

Core. Preserve a durable job, progress and result even when the orb closes. Next, scoped terminal output and structured result cards on demand. Leave out the terminal desktop, full editor, secondary daemon, remote clients and plugin VM.

[FEATURES.md](https://github.com/stencil-hq/tern/blob/5803524438263d8d76024bfbcf373c4b27eaf4f1/FEATURES.md) · [lib.rs](https://github.com/stencil-hq/tern/blob/5803524438263d8d76024bfbcf373c4b27eaf4f1/lib/term/src/lib.rs) · [lib.rs](https://github.com/stencil-hq/tern/blob/5803524438263d8d76024bfbcf373c4b27eaf4f1/lib/trace/src/lib.rs)

### 11. [ghostty-org/ghostty](https://github.com/ghostty-org/ghostty/blob/5123a918e0fcac363bbeeb8fbb906a72eaa7a6d8/README.md) · MIT

Native platform shell, terminal emulator, PTY, Unicode, input protocols, splits, configuration, GPU drawing and renderer mailbox.

Core. Bound communication, coalesce obsolete frames and decouple input, inference and paint clocks. Next, parse terminal output only if workflows need it. Leave out a new terminal emulator and Zig dependency.

[Thread.zig](https://github.com/ghostty-org/ghostty/blob/5123a918e0fcac363bbeeb8fbb906a72eaa7a6d8/src/renderer/Thread.zig) · [stream.zig](https://github.com/ghostty-org/ghostty/blob/5123a918e0fcac363bbeeb8fbb906a72eaa7a6d8/src/terminal/stream.zig) · [README.md](https://github.com/ghostty-org/ghostty/blob/5123a918e0fcac363bbeeb8fbb906a72eaa7a6d8/README.md)

## Reuse boundaries

Use behavior, public formats and test cases as requirements. Reimplement in Rust. Do not copy foreign source, service identities, icons or secrets. Preserve notices for any actual dependencies and model assets. A repository-level license does not cover every model, font, plugin, dataset or linked service. Review those separately before redistribution.

## Additional GitHub references

The original list count stays at eleven. These later searches followed specific gaps in local audio, fast computer control and orchestration. The linked files and manifests were reviewed selectively. None of these full applications is shipped with BurnOS.

| Project | Findings and decision |
|---|---|
| [Kokoros](https://github.com/lucasjinreal/Kokoros/blob/dda39518d210ba48a63782e524eaee435eab17a7/kokoros/src/tts/koko.rs) | Useful clause streaming, alignment and cancellation ideas. The [inference module](https://github.com/lucasjinreal/Kokoros/blob/dda39518d210ba48a63782e524eaee435eab17a7/kokoros/src/onn/ort_koko.rs) uses ONNX Runtime. The [manifest](https://github.com/lucasjinreal/Kokoros/blob/dda39518d210ba48a63782e524eaee435eab17a7/kokoros/Cargo.toml) also includes eSpeak, Opus and LAME bindings. Its v1.0 download paths differ from BurnOS 0.27. Preserve v0.19 and port speech to Rust. |
| [Loqui G2P](https://github.com/Awakened-Labs/loqui/tree/717691aadf67408c85d87dc33e5d1d77b2ea4b4d/crates/loqui-g2p) | Reuse the Rust English front end and its embedded data only. Translate notation and test both dialects in [BurnOS](../../src/phonemes.rs). |
| [best-tts](https://github.com/studio-ransom/best-tts-rust/blob/5f9280c761a5c147bb682321f3f019482fab3e7b/src/threads.rs) | A CPU implementation with an embedded quantized model, kernels, thread pooling and [pronunciation](https://github.com/studio-ransom/best-tts-rust/blob/5f9280c761a5c147bb682321f3f019482fab3e7b/src/g2p.rs). Use the small resident-worker idea. Keep the original full-precision files for the first acoustic comparison. |
| [Parrot](https://github.com/aadiichau/parrot/blob/2c4fd3a854de0d9a09843d6843fb7644d26a8215/README.md) and [rs-kokoro-ja](https://github.com/aon-co-jp/rs-kokoro-ja/blob/4b06bd97eec685199c7db859f04a78dd0b4566b6/Cargo.toml) | Long-form playback and pronunciation by language are useful later. The first uses Candle, the second links ORT to run its model. Avoid introducing another execution stack. |
| [Sonora](https://github.com/dignifiedquire/sonora/blob/6f6aaa807d4f35a68ccee6e646254d2b85c11698/crates/sonora-aec3/Cargo.toml) and [AEC3](https://github.com/TanixLu/aec3_rs/blob/999ab0cf62fcff18c52938540cf25d8d13703a3c/README.md) | Both offer Rust echo processing. Sonora has a distinct AEC3 crate. The second pipeline is oriented to 48 kHz. Evaluate a reference-audio path against the existing 16 kHz near-speech checks before enabling it by default. |
| [Wavo](https://github.com/vladkens/wavo/blob/7305df3b53a8c2b9bea8e7e38fa5256e8d5b23c9/Cargo.toml) and [Parakeet on Candle](https://github.com/gpu-cli/parakeet-rs/blob/15c92193cdea43334241512b85e7888ea86db448/README.md) | GPU and device-specific alternatives. Retain the reviewed Telmo CPU recognizer and common model pack while cross-platform accuracy and tail latency are measured. |
| [OpenSkyDrive](https://github.com/OpenSkyDrive/openskydrive/tree/38b288596d3eacba7fa105005305950f8e4c4c9d) | The [short task HUD](https://github.com/OpenSkyDrive/openskydrive/blob/38b288596d3eacba7fa105005305950f8e4c4c9d/crates/osd-engine/src/task_hud.rs), [voice processing](https://github.com/OpenSkyDrive/openskydrive/blob/38b288596d3eacba7fa105005305950f8e4c4c9d/crates/osd-audio/src/voice_processing.rs) and [click-through overlay](https://github.com/OpenSkyDrive/openskydrive/blob/38b288596d3eacba7fa105005305950f8e4c4c9d/crates/osd-overlay/src/lib.rs) are useful references. Keep capture and account choice local by default. Stream display updates while requiring complete checked requests for actions. |
| [Agent Desktop](https://github.com/vercel-labs/agent-desktop/blob/433a9ca3624e44ebdd56827e9b5017fb19803a32/crates/core/src/actions/target_witness.rs) | Collect target state separately from window state. Revalidate the focused control and report actions whose outcomes could not be verified. |
| [Codex](https://github.com/openai/codex/blob/c97bbfb31ff9580524d3d2f6441fe7e51f94825f/codex-rs/core/src/agent/control/spawn_guard.rs) | Review provisional child ownership, cancellation and [interrupt handling](https://github.com/openai/codex/blob/c97bbfb31ff9580524d3d2f6441fe7e51f94825f/codex-rs/core/src/agent/control/interrupt.rs). Child work must remain reachable by voice through the parent task. |
| [Rust MCP SDK](https://github.com/modelcontextprotocol/rust-sdk/blob/e189bc69f46d30e2da20c863bfb3031f356d62fa/crates/rmcp/src/transport/child_process.rs) and [async-openai](https://github.com/64bit/async-openai/blob/3b4542d885269a0176ccad3283de35abf2a81949/async-openai/src/config.rs) | Use configuration and transport patterns as references. Provider selection is separate from secret storage and tool authority. |
