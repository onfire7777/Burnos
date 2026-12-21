# Voice terminals

[Ask an agent to explain the result](REFORMED.md) in the same request. Try **“Run the tests and explain what failed.”**

Say **“Open a terminal”** and **“Show the Rust version.”** Check the command on the orb, then say the confirmation phrase or “Cancel”. If Rust is installed, say **“Read the output”** to hear its version.

<p align="center"><img src="../assets/terminal-live.png" width="390" alt="A terminal above the orb shows a test run, workspace, elapsed time, output and spoken controls"></p>

The image uses a sample result from the Rust renderer. Run `cargo run --locked -- cards previews` to regenerate it.

## Check a project

Say **“Browse Documents”**, then **“Use folder one”** to [select a trusted project](PROJECTS.md). Check the location before confirming. A development launch can also set `BURNOS_WORKSPACE`. By default the app uses its own private workspace. A terminal remembers a working directory and the most recent output. “List files” and “Change folder” use built-in Rust tools. No interactive shell is running in the background.

| Say | Result |
|---|---|
| “Run the tests” or “Check the build” | Review `cargo test --locked` or `cargo check --locked`. The project needs a lockfile. |
| “Show terminal one” or “Watch task four” | Follow the running process, folder, elapsed time and five lines of output. |
| “Read the last lines” | Hear recent output starting with the last line. The app prioritizes the stream that produced the latest sampled output. |
| “Read terminal one output” | Page through the captured output. Say “Read more” or “Previous page”. |
| “Stop terminal one” | Request cancellation. If several commands share the terminal, use “Show tasks” and “Stop task four” to choose one. |
| “Review task four” | Inspect what ran. Check any files the command could have changed before you retry. |

The [command parser](../../src/tools.rs) accepts selected Cargo, Git and Rust version operations with a short list of argument forms. Each external program requires review. Projects can execute scripts, use the network and access files with your account's permissions. Choose trusted projects only. The workspace limits built-in file operations. It does **not** sandbox approved external programs. There is no shell interpolation, interactive stdin or password prompt.

## Execution and shutdown

The [terminal worker](../../src/tools/output.rs) reads both output streams with bounded work per pass. A live snapshot refreshes at most once per 120 ms and the panel samples it every 250 ms. Final output keeps the beginning and end of each stream within a shared 12 KiB budget, including a clipping marker when needed. The two streams are grouped, so interleaved lines may appear out of order. Live snapshots stay in memory. A completed result can remain in local terminal and task history. Output cannot confirm a pending action.

The [process owner](../../src/platform/process.rs) also manages the private Mnemosyne service. On macOS, it holds the child PID until it signals the process group. On Windows, it assigns a suspended child to a [job object](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects) before resuming its [main thread](https://doc.rust-lang.org/std/os/windows/process/trait.ChildExt.html). The design draws on the [process-wrap implementation](https://github.com/watchexec/process-wrap/tree/a74b27f4b3abde0a2c02734064cf7e4102872873/src/std). BurnOS has its own worker with a three-minute terminal limit and a two-second shutdown allowance. Normal child exit, stop and timeout also clean up ordinary descendants. Detached processes, forced OS termination and changes already made can lie outside these guarantees. A cancelled command stays unconfirmed.

## Reproduce the checks

```sh
cargo test --locked --lib tools::output::tests
cargo test --locked --test terminal
BURNOS_MODELS=/path/to/models cargo test --release --locked --test terminal -- --include-ignored --test-threads=1
```

The [integration test](../../tests/terminal.rs) creates a disposable Rust project, confirms the command, checks live output, cancels it and releases a waiting test. A write after cancellation fails the check. A second approved invocation must succeed and leave the expected file. The audio variant uses generated Kokoro speech, Silero VAD, Parakeet and synthesized replies. It uses no microphone or personal profile.

On Apple silicon the earlier worker spent 1.82 s waiting for a pipe left open after the root exited. The helper wrote after the root finished. With the same fixture the group closed in 94 ms including an 80 ms test delay, with no late write. An immediate app exit after dropping the session also left a child writing in the first test. The shutdown allowance passed 14 consecutive repetitions. These are local observations. Native Windows execution and live microphone testing remain open.
