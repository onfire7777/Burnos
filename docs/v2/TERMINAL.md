# Voice terminals

[Ask an agent to explain the result](REFORMED.md) in the same request. Try **“Run the tests and explain what failed.”**

Say **“Open a terminal”** and **“Show the Rust version.”** Check the command on the orb, then say the confirmation phrase or “Cancel”. If Rust is installed, say **“Read the output”** to hear its version.

<p align="center"><img src="../assets/terminal-live.png" width="390" alt="A terminal above the orb shows a test run, workspace, elapsed time, output and spoken controls"></p>

The image uses a sample result from the Rust renderer. Run `cargo run --locked -- cards previews` to regenerate it.

## Check a project

[Ask in your own words](INTENT.md). “Can you run through the tests to see if anything breaks?” uses the named toolchain or looks for a manifest in the current folder. If the choice is unclear, answer the question on the orb by name or position. Check the exact program and folder before confirming. An inferred test, check or build asks the local model to explain failures.


Say **“Browse Documents”**, then **“Use folder one”** to [select a trusted project](PROJECTS.md). Check the location before confirming. A development launch can also set `BURNOS_WORKSPACE`. By default the app uses its own private workspace. A terminal remembers a working directory and the most recent output. “List files” and “Change folder” use built-in Rust tools. No interactive shell is running in the background.

| Say | Result |
|---|---|
| “Run the tests” or “Check the build” | Review `cargo test --locked` or `cargo check --locked`. The project needs a lockfile. |
| “Show terminal one” or “Watch task four” | Follow the running process, folder, elapsed time and five lines of output. |
| “Read the last lines” | Hear recent output starting with the last line. The app prioritizes the stream that produced the latest sampled output. |
| “Read terminal one output” | Page through the captured output. Say “Read more” or “Previous page”. |
| “Stop terminal one” | Request cancellation. If several commands share the terminal, use “Show tasks” and “Stop task four” to choose one. |
| “Review task four” | Inspect what ran. Check any files the command could have changed before you retry. |

The [program validator](../../src/tools/program.rs) accepts a bounded set of reviews from agents and saved skills. It supports Cargo checks, builds and tests, Git inspection, version checks and selected Python, JavaScript, Go and .NET project tools. The tool must be installed as an executable on the machine. For instance a Windows installation that provides only an npm batch script needs a separate executable. Each launch requires a review. Project scripts and programs run with your account's permissions and can access files and the network outside the project.

## Work with a running program

You can name a program and arguments directly when a project tool cannot do the job. The orb shows the resolved executable and arguments. BurnOS launches it with a separate argument vector. Quoted phrases stay together. Shell expressions and common shell wrappers are rejected. Review the complete request. A program can still execute other code.

On Mac, ask **“Can you get cat up in an interactive terminal for me?”** Review the launch. Then try **“Can you tell the program blue sky?”** Check the exact words and whether Return will be pressed. When you finish, ask BurnOS to close the program’s input. A console receives an end-of-file key. Some applications treat that key differently. You can always request a stop.

BurnOS uses the [Alacritty terminal engine](https://docs.rs/alacritty_terminal/0.26.0/alacritty_terminal/) for a 96-column, 24-row [interactive screen](../../src/tools/output/screen.rs). The orb shows up to five lines around highlighted content. You can ask about the screen, send public text, move through a menu with arrows or request an individual key such as Tab, Return or Escape. Screen questions get one isolated reply from the local model. If the reply misses the displayed text or introduces new numbers, BurnOS reads a line from the screen. This check can still miss mistakes. No terminal content goes to a hosted model or Mnemosyne through that route. Program output can be misleading. Review every input.

Each input targets one live attempt and one observed screen. BurnOS checks both the displayed contents and the cursor and key mode. A later change can still race the write. The fixed-size console has no scrollback, mouse protocol, clipboard access or terminal query replies. It displays the current screen, including alternate screens, and reports the final screen on exit. A program may echo public text. Never speak a password or key. If a program works best with ordinary standard input, “Start piped program” followed by its name keeps a pipe open instead.

A [stream filter](../../src/tools/output/scrub.rs) strips terminal control sequences and suppresses common credential patterns before displaying or retaining output. Treat all results as private. Filtering is best effort. Pipe views wait for complete lines while the command is running. Oversized records are omitted. Consoles can show prompts without a newline. A detected credential, an input record longer than 16 KiB or more than 4 MiB of console traffic hides the screen and disables text and navigation for that session.

## Execution and shutdown

The working directory is opened for review, verified again on confirmation and checked in the worker. Mac children use the same open directory handle at launch. Windows checks the directory identity before handing the path to the OS. A concurrent path change on Windows can still race process creation.

The [terminal worker](../../src/tools/output.rs) reads both output streams with bounded work per pass. A pipe snapshot refreshes at most once per 120 ms. The console can refresh every 40 ms. The panel samples the current state every 250 ms. Final output keeps the beginning and end of each stream within a shared 12 KiB budget, including a clipping marker when needed. The two streams are grouped, so interleaved lines may appear out of order. Live snapshots stay in memory. A completed result can remain in local terminal and task history. Output cannot confirm a pending action.

The [process owner](../../src/platform/process.rs) also manages the private Mnemosyne service. On macOS, it holds the child PID until it signals the process group. On Windows, it assigns a suspended child to a [job object](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects) before resuming its [main thread](https://doc.rust-lang.org/std/os/windows/process/trait.ChildExt.html). The design draws on the [process-wrap implementation](https://github.com/watchexec/process-wrap/tree/a74b27f4b3abde0a2c02734064cf7e4102872873/src/std). BurnOS has its own worker with a default three-minute terminal limit, 15 minutes for a direct interactive launch and a two-second shutdown allowance. A reviewed agent tool can request a limit of 1–3600 seconds. Normal child exit, stop and timeout also clean up ordinary descendants. Detached processes, forced OS termination and changes already made can lie outside these guarantees. A cancelled command stays unconfirmed.

## Reproduce the checks

```sh
cargo test --locked --lib tools::output::tests
cargo test --locked --test terminal
BURNOS_MODELS=/path/to/models cargo test --release --locked --test terminal -- --include-ignored --test-threads=1
```

The [integration test](../../tests/terminal.rs) creates a disposable Rust project, confirms the command, checks live output, cancels it and releases a waiting test. A write after cancellation fails the check. A second approved invocation must succeed and leave the expected file. The audio variant uses generated Kokoro speech, Silero VAD, Parakeet and synthesized replies. It uses no microphone or personal profile. A Mac replay sends a line to a real interactive program, checks the output and closes input. A separate menu fixture requires real terminal descriptors and rewrites the highlighted row. The working-directory check replaces a nested folder between proposal and approval.

On Apple silicon the earlier worker spent 1.82 s waiting for a pipe left open after the root exited. The helper wrote after the root finished. With the same fixture the group closed in 94 ms including an 80 ms test delay, with no late write. An immediate app exit after dropping the session also left a child writing in the first test. The shutdown allowance passed 14 consecutive repetitions. These are local observations. Native Windows execution and live microphone testing remain open.
