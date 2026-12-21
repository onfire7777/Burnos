# How a voice turn works

[Start](GETTING_STARTED.md) · [Evidence and limits](v2/LEGACY.md) · [Plan](v2/PLAN.md)

1. [The desktop loop](../src/app.rs) opens a transparent native window. [The orb](../src/orb.rs) uses the same time-based Rust renderer on both platforms. [Cards](../src/ui.rs) use [typed choices](../src/harness/views.rs) for voices, local models, memory, running terminals, [desktop controls](v2/DESKTOP.md) and settings. [Page navigation](../src/harness/reading.rs) uses the same font and wrapping limits as the renderer. The model cannot supply arbitrary views or mark an action approved.
2. [Audio workers](../src/voice.rs) capture mono input, bound the queue and separate phrase detection, transcription and playback. [Recognition](../src/speech.rs) runs locally. Source, mode and interruption changes invalidate old input. Overlapping speaker audio can only issue narrow stop controls.
3. [Command parsing](../src/commands.rs) and the [harness](../src/harness.rs) handle settings, wake state, literal dictation, emergency stop, task state and review. These paths can work without a language model. Voice confirmation is a convenience control. Anyone in earshot may speak.
4. [The local model](../src/brain.rs) runs on a worker. Agent tool requests are parsed as bounded data. [Workspace tools](../src/tools.rs) check paths and inputs. [Desktop proposals](../src/desktop.rs) retain a target for a second check before dispatch. Headless replays use a detached test backend.
5. [The store](../src/store.rs) locks a private profile and replaces saved state through a temporary file. Jobs interrupted at exit become paused or unconfirmed. [The task lifecycle](../src/harness/lifecycle.rs) separates a request for review from a confirmed action and from waiting on a child. A restarted app never silently repeats a command.
6. [Rust memory commands](../src/harness/recall.rs) manage one [private Mnemosyne worker](../src/memory.rs) through [bounded stdio](../src/mcp.rs). The Rust app owns conversation history and active jobs. Mnemosyne owns long-term memory. The [memory service](v2/MEMORY.md) and [browser engine](v2/BROWSERS.md) have separate runtime inventories.

## Platform boundary

[Platform adapters](../src/platform/) contain Rust declarations and calls for OS windows, audio and accessibility. Model data lives beside the executable on Windows and in the application resources on a Mac. [The packager](../src/bin/package.rs) verifies its model inputs. [The audit](../src/bin/audit.rs) checks the lockfile, both resolved release graphs, notices and native imports. Run [the documented checks](v2/DEPENDENCIES.md) after every dependency or feature change.

Machine-local behavior, a model replay and a native platform run answer different questions. Follow the [release checks](v2/PLAN.md) before treating a platform as ready.
