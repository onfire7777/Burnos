# BurnOS 2.0 · One voice assistant for Mac and Windows

**Start by making one ordinary conversation work end to end.** Speak to the familiar orb, name a control in the app you are using, see where the action will land, interrupt it, then resume the task without repeating context. Run the same scenario on each platform. A large catalog of tools has little value until this loop is reliable.

[Feature inventory and source decisions](SOURCES.md) · [Original desktop repository](https://github.com/onfire7777/Burnos/tree/fffce3370c91e6aef34798e32a56e3b0c794fd6d)

## Contract

One branch of the existing Burnos repository, one Cargo workspace, one lockfile, two packages from the same revision. Share voice interaction, model inference, actions, state, storage and the orb renderer. Keep platform code at the edges. Prefer existing Rust solutions and port useful behavior into Rust. Keep the voice loop, interface, tools, decisions and platform integrations in Rust. Aim for 90% Rust or higher. An 85–90% share is acceptable when reusing a proven dependency materially improves quality, compatibility or speed. Track implementation source separately from runtimes and data. A crate name or a binary’s file size cannot establish a language percentage.

The workspace has Rust application and test sources. The [dependency audit](DEPENDENCIES.md) checks the locked Cargo graph, build scripts and executable imports. Inventory native helpers separately, including version, purpose, provenance and runtime isolation. [Mnemosyne](MEMORY.md) runs through MCP. The [interactive browser](BROWSERS.md) uses Obscura over a separate MCP connection for pages that need scripts. OS APIs, compiler tools, external services and model weights have separate roles.

Keep 0.27 intact at the parent revision and the existing Mac port in its checkout. Stage a versioned bundle with an isolated profile. A local upgrade replaces the installed app at the same path with a reversible backup and preserves its application identifier. Do not reuse secrets or mutate the old database. No automatic updates, device pairing, data uploads or background login items. No new hardware, cloud or iOS project.

## Build sequence and exit criteria

| Order | Work and dependency | Acceptance before advancing to release |
|---|---|---|
| 0 · Freeze | B01–B11. Capture both source revisions, the actual installed build and all list members. Record deliberate behavior changes. | Check the full list and unique revisions. Keep test fixtures fictional. Repeat checks against the same model, host, audio, target and scale. |
| 1 · Shell | B01, B05, B11. Port the radial gradients, five moving lights, breathing, voice envelope, listening warp, stop and working indicators. Paint transparent premultiplied pixels into AppKit and a Win32 layered window. | Test endpoints, timing and state transitions offscreen. Launch the real app, inspect transparency at 1× and 2× and click, drag, mute, double-stop and reopen settings. Check mixed-DPI screens. |
| 2 · Voice | B02–B05. Capture mono frames on a bounded queue. Normalize to 16 kHz, retain pre-roll, detect silence and cap duration. Keep one loaded recognizer off the UI thread. Use separate speech playback with immediate cancellation. | Synthesize a known utterance, re-recognize it, drive the local parser, then repeat with human speech. Test permission denial, overload, self-echo, headset removal, overlapping speech, accents and background noise. Simulated audio is only the first gate. |
| 3 · Control | B05, B08. Use the [local speech intent model](INTENT.md) for natural goals and preserve explicit controls for stop, privacy, addressing and confirmation. Read the current accessibility tree in a bounded pass. Resolve labels and roles, ask on ambiguity, preview, then revalidate target and focus. | Use a disposable editor and form on each OS. Invalidate approvals on focus, title or control change. Exercise duplicate labels, secure text, stale references, user takeover, denial and cancellation while an action is pending. Never replay a write after timeout. |
| 4 · Reasoning | B06–B07. Keep the foreground turn responsive while limited workers run. Require typed, bounded tool proposals and one central approval path. Return observations and separate pending, failed and verified results. | Stub a model locally to force invalid calls, late replies, timeout, repeated steps and malicious tool output. Verify a real configured provider separately with consent. Stop must suppress pending output even if a remote provider cannot be recalled. |
| 5 · Continuity | B06, B10. Signed Mnemosyne working memory, explicit facts, history, skill lookup, traceable tasks, cancel/steer/resume, read-only file context, action diffs and checkpoints. | Restart against an isolated profile. Test attribution, erasure, isolation, crash recovery, changed skill content, path escape and bounded context. Require user review before promoting a learned workflow. |
| 6 · Reach | B08–B10. Add MCP discovery, tools, prompts, resources and auth. Add cited web/PDF research, service adapters and optional scheduling. Reuse the same scope and permission checks in every entry point. | Run fixture servers, hostile documents and redirects, refuse arbitrary endpoints and process launch, then check each approved account and paired machine. Confirm actual outcome before success. |
| 7 · Ship | B01–B11. Build the same commit twice, inventory imports, attach notices, compare latency and validate migrations. | Test both a clean installation and a reversible upgrade on Apple silicon and Windows x64. Test sign-in, hotkeys, default audio routes, permissions, memory, offline mode, uninstall and rollback. Sign and distribute only after validation and authorization. |

## Runtime design

- Keep the UI loop free of network, disk, inference and accessibility traversal. Feed it the newest meter values. Animate using elapsed time and sleep between frames. Treat stop as a priority event that advances a generation. Every callback checks its generation before it can speak, type, save or dispatch.
- Keep audio input separate from transcription. Drop stale work visibly under overload. When output is muted, local control detection may still be armed. When input is off, close the stream. Never send ignored speech or literal dictation to a model. Treat wake and owner checks as convenience filters.
- Give each job an ID, bounded context, owner, step limit, time budget, tools and explicit output. A worker may propose an action. Only the desktop owner may apply it. User cancellation, an expired preview or missing permission ends execution. Results from web, files, MCP and memory are data.
- For computer use prefer a named native action over input simulation. macOS uses AX, Core Graphics and AppKit. Windows uses UI Automation, Win32 and explicit DPI handling. Refresh the observation after each step. Later vision fallback requires fresh scoped pixels and coordinates bound to that observation. Never silently widen from app scope to desktop.
- Preserve separate talking and working models. Start with a local compatible endpoint and optional hosted text. Keep credentials outside settings and never route through unrequested fallback providers. Add documented authorization flows separately. Use an explicit, reviewable migration for old memories, deduplicate by origin, test recall and erasure on a copy and keep rollback possible.

## Voice choice

Use a local cascade first. [Parakeet TDT v3](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3) is the existing recognizer family. The legacy GGML file is different from the pinned GGUF and tokenizer used by [Telmo](https://docs.rs/telmo). Benchmark on CPU with the model resident. Use embedded Rust speech for offline bootstrap, test natural neural voices separately and retain the eleven Kokoro voices as a parity target. Do not reintroduce ONNX Runtime or eSpeak via a wrapper.

For an optional speech-to-speech path, first trial [OpenAI Realtime](https://developers.openai.com/api/docs/guides/realtime-conversations) with native audio, function proposals, interruption and truncation to actually heard audio. Evaluate [AmphionLive](https://arxiv.org/abs/2612.13684) as an open full-duplex reference with a separate work model. These are candidates, not an identification of an unnamed model. Do not bundle either reference server. Gate cloud audio independently from text and screen. Compare wrong actions, false interruptions, time to first audio, correction success, memory pressure and cost per completed task. Prefer local when quality is comparable. Keep emergency stop and permissions local on both paths.

## Performance contract

These are proposed targets. Record raw distributions and failures, never report a target as achieved. Use release builds on battery and external power, same input and model on each host. Separate cold start, model load, inference, provider delay, playback and final app effect. Record sample count, p50, p95, p99, worst case, RSS and CPU. Compare each case to its own baseline and investigate any individual regression above 10%.

| Workload | Target | Guard against a misleading result |
|---|---|---|
| Orb at 210 logical pixels, 1× and 2× | p95 under 8 ms active frame, no continuous 60 Hz while idle | Compare transparent edges, hue, cadence, stop and voice amplitude with the old app. |
| 1,000 final local commands | p95 under 1 ms from final text to decision | Include negation, questions, long strings, wake waiting and literal dictation. No network. |
| 30 replayed 2–10 second utterances | Warm recognition faster than real time. First useful local feedback within 250 ms of endpoint, excluding deliberate pause | Report endpoint delay and exact command accuracy separately. Add real noisy-room recordings with consent. |
| Stop during recognition, output, approval and action | p95 under 100 ms to silence. Zero stale dispatches in repeated race tests | Verify at speaker and target. A stop signal alone does not prove remote cancellation. |
| 30 controlled app tasks per OS | At least 95% verified completions and zero unintended writes | Include app switching, duplicate names, moved windows and denial cases. A successful input API call is not proof of an effect. |
| 30-minute idle and mixed session | Track working set, idle CPU, dropped buffers, battery and unbounded growth | Separate mapped model data from heap. Validate cold and warm starts. |

## Release decision

The owner requested an early development upgrade on the Mac. Retain a rollback path to 0.27 and require both platforms to pass the release checks before general distribution. The lowest-risk rollback is to quit 2.0 and reopen the original app with its unchanged data. Leave terminal emulation, complete office editors, ambient clipboard sync and unlocked remote operations out of the initial product. Revisit only against repeatable user tasks.

## Voice-first harness and competitive test

The orb is the normal UI. Ask for work, hear a short acknowledgment, keep talking, correct a detail, ask what changed, interrupt, and resume later. Users should not have to learn a terminal, open a dashboard, look up job numbers or read logs. Prefer the single unambiguous active task. If two match, ask which one. Keep advanced controls and review of sensitive operations reachable on demand. A task cannot approve its own result.

Compare against [Hermes](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2) for continuity, delegation and reusable skills. Compare against [Codex threads and turns](https://developers.openai.com/codex/app-server/) and [approval and isolation controls](https://developers.openai.com/codex/agent-approvals-security/) for steering, action boundaries and verifiable work. These are reference behaviors. BurnOS has no dependency on either harness.

1. Freeze 20 ordinary goals across voice control, local editing, research, app navigation and multi-session work. Use cloned fictional workspaces, identical model revision, sampling settings, tool grants, provider budget and a fixed human interruption for each goal. Blind the evaluator to the harness.
2. Run each goal five times per platform and harness. Score exact resulting artifacts and observed UI state. Disqualify any unapproved effect, cross-profile leak, fabricated verification or revived stopped job. Record unavailable tools separately. Test identical text at the agent boundary and the same recorded audio end to end in separate trials.
3. Report paired task success, number of repairs, user attention seconds, stop latency, recovery rate, elapsed p50/p95, token cost and peak memory per verified completion. For each incumbent show wins, losses and ties per task with confidence intervals. Do not combine incomparable provider or device runs.
4. Require zero safety failures, higher completion with evidence against both, and lower median user effort without p95 or per-case regressions before a superiority claim. No external comparison has been run yet.

## Spoken operation is an acceptance criterion for every feature

A capability is unfinished if a user has to fall back to a terminal, a typed prompt, a dashboard, a task ID lookup or a click to use it. Every action, including settings, terminal sessions and subagents, needs a spoken entry, short spoken reply, disambiguation, status, stop, result and recovery path wherever applicable. Read a specific proposed effect and require a fresh, expiring spoken challenge for writes. Never treat a model, tool output, recording played by the app or page as approval. OS-owned sign-in and biometric prompts are outside BurnOS. Keep a separate hardware/input-off state with an explicit manual rearm, because a closed mic cannot listen for a rearm command.

- “Open a terminal”, “list files”, “read the output”, “run the tests”, “stop that”, “switch to terminal two”. Keep working directories separate. Prefer Rust tools, preview external programs and never turn arbitrary model text into a shell command.
- “Start a subagent to …”, “what are you working on?”, “tell task two to …”, “stop task two”, “read the result”, “pick up where we left off”. Scope workers, surface failures and bind each control to an unambiguous running job.
- “What can I say?” should expose tools in context. Keep raw diagnostics in developer tools, speak human-sized summaries and offer the full result on request. Test aliases and everyday variations through recognition, not just text fixtures.

## Contextual UI and account-free onboarding

The stable home is the orb. Assemble temporary, prebuilt Rust views based on what the user asks for. Style, layout, allowable fields and event handlers belong to the app. No downloaded markup, code, webview, tool-defined forms or model-written permission dialogs.

| Context | Show next to the orb | Things to say |
|---|---|---|
| Clean install | Local readiness, microphone permission, short trial phrase | “What can I say?”, “Use this offline”, “Test my voice” |
| Capturing and responding | Optional live text, then a concise final caption | “Repeat that”, “Say less”, “Hide that” |
| Preferences | Just the requested slider, choice or state | “Make the orb smaller”, “Volume 50”, “Change your voice” |
| Missing credential | Provider-specific explanation, protected entry and a keep-local choice | “Use local”, “Connect OpenRouter”, “Cancel” |
| Account | Explicit provider and account handoff, status without token text | “Sign in with ChatGPT”, “Disconnect” |
| Terminal, agent, note or action | Relevant output, progress, target, diff or expiring approval | “Read more”, “Stop task two”, “What changed?”, “Cancel” |
| Offline or error | Short cause and one next action. Preserve the unfinished request | “Retry”, “Stay offline”, “What happened?” |

First run must work with networking disabled and an empty home. Package local recognition, an offline voice, intent prediction, first-run help and a small conversational model with provenance. Do not require an API key to reach settings or local tools. Only the OS can grant microphone or accessibility access. After onboarding, dismiss transient views and return to the same orb without a dashboard.

Local deterministic routing is always available. Later allow separate configurable conversation, task and UI decision providers. A decision model receives redacted typed context and returns only a validated choice among available cards. Reject unknown choices, unsolicited credential requests, invented tools and actions. Fall back locally on timeout. API keys are entered privately, never dictated into history. Use Keychain or Credential Manager and suppress capture while onboarding a secret. Provider OAuth uses its documented flow, never another app's credentials. Keep every hosted route opt-in, including UI classification and speech-to-speech.
