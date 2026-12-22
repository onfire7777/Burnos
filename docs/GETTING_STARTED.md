# Running BurnOS 2.0

This branch builds both desktop apps from the same Rust source. A previous Windows release cannot install this alpha. Use a packaged build or supply the model files below.

Say **“What build are you?”** to identify the running copy. A [paired build](v2/BUILDS.md) shows its number and the first ten characters of the source revision. A development binary without an embedded ID reports that limitation. This works offline.

## First conversation

1. Open BurnOS. Grant microphone permission in the operating system when you are ready. The orb can listen without signing into a provider.
2. Ask a question or describe a goal. Try “I need to adjust some preferences”, “Please talk a little louder” or “Would you mind pulling Discord up real quick?” See [how local intent prediction works](v2/INTENT.md).
3. Say “Open a terminal” and “List files”. A new profile starts with a private workspace. To test an agent, ask “Start an agent to count the files”. Ask “Show tasks” for progress. Review actions before approval.
4. Say “Memory status”, then “Remember that my notebook is blue”. Try “New conversation”, “What color is my notebook?” and “Show sources”. Say “Correct that to my notebook is green” to review a replacement. See [memory controls](v2/MEMORY.md) for the pause, save and forget choices.
5. While BurnOS speaks, try [“What is the capital of Japan?”](v2/LOCAL_VOICE.md#talk-over-a-reply) for a temporary local answer. Say “Stop talking” before asking about memory or giving a command. Say “Stop everything” to interrupt. Say “Turn off the microphone” to close input. Click the orb to reopen it.

After counting files, try **“Save that as a skill called inventory.”** Review the step. Say the confirmation words, then **“Run my inventory skill.”** [Reuse a task](v2/MEMORY.md#save-a-task-as-a-skill) explains how BurnOS asks for fresh inputs and permission.

For a safe first run, use fictional data and an empty workspace. See [privacy](PRIVACY.md) before granting additional permissions.

For a different model, say **“Show models”** to see [installed choices](v2/MODELS.md). Say **“Show providers”** to see [optional cloud models](v2/CLOUD.md). An API key belongs in the private field. Never say it aloud. Say **“Use local”** to return both roles to this computer and drop provider connections.

To try [desktop control](v2/DESKTOP.md), focus a disposable window and say **“Show controls.”** Say “More controls” to see another page or “Find controls for apply” to narrow it down. Say “Click control two”, verify the displayed match and say “Cancel” to practice without pressing it.

### If the microphone needs attention

- On Mac, answer the [microphone permission prompt](https://developer.apple.com/documentation/avfoundation/requesting-authorization-to-capture-and-save-media) whenever you're ready. BurnOS waits before opening the device. Click the orb during a pending request to keep input off even if permission arrives later. If access was denied, review System Settings → Privacy & Security → Microphone and click the orb to retry. A locally rebuilt app can prompt again because [macOS tracks privacy permissions using code identity](https://developer.apple.com/documentation/xcode/creating-distribution-signed-code-for-the-mac).
- On Windows, review Settings → Privacy & security → Microphone and check access for desktop apps.
- A startup stall gets one automatic retry. If your selected input disconnected, click the orb when prompted to use the system device. A retry preserves mute. Say “Unmute” or click once more to resume conversation. A previous dictation session stays stopped.

## Build and test without a microphone

Install Rust 1.100 or newer and the native platform SDK. The development build was checked with Rust 1.100.1 on Apple silicon. Run these commands from the repository root.

```sh
cargo test --locked
cargo build --release --locked --bin burnos
cargo run --release --locked --bin burnos -- cards previews
cargo run --release --locked --bin measure
```

The preview uses the system font and writes sample PNGs. The benchmark measures the orb with no audio input. To test the command loop with no microphone or desktop actions, pass a fresh profile path and a local dense Qwen3 model.

```sh
cargo run --release --locked --bin burnos -- replay test-profile models/qwen3.gguf "I am ready" "open settings" "open a terminal" "list files" "show tasks"
```

Say “Show my voice preferences” to see your [nickname and local answer length](v2/MEMORY.md#local-voice-preferences). Say “Always call me Captain” and ask “What is the capital of Japan?” Then try “Show sources”.

## Review and stop work by voice

Say “Start two local agents, one to count files and one to list files.” Try “Read the first agent”, “What did the other agent find?” and “Compare their results”. To see the active jobs and their delegated work, say [“Show tasks”](v2/TASKS.md). “More tasks” and “Previous tasks” move between pages.

“Show tasks” lists recent requests and their status. Follow with “Read task two” for the result, “Review task two” for evidence or “Tell task two to count files” to change an active worker's goal. “Stop task two” cancels that worker and its active delegation. “Stop everything” also interrupts voice output. A process might have changed files before it stopped.

- Say “Open Discord” or “Open Safari for me”. “Show apps” asks for a name. Only a short set of relevant matches can appear. “What app is frontmost?” checks the desktop. “Close it” can refer to that same app on your next turn. For a window control, say “Show controls”.
- When using another assistant nearby, say “Only respond when I say your name”. Start each request with “Hey BurnOS” or your own wake phrase, including replies to questions. “Hey BurnOS, listen normally” restores open conversation. This changes which turns get a response. To stop microphone capture, say “Turn off the microphone”.
- To work on an existing project, say “Browse Documents”, “Open folder one” to look inside a folder, then “Use this folder”. Check the location before confirming. [Switch projects](v2/PROJECTS.md) with “Recent projects” or “Use private workspace”.
- For a [live terminal](v2/TERMINAL.md), say “Open a terminal”, then “Show the Rust version”. Review the program and confirm. Say “Read the output”. For longer work use “Watch the terminal”, “Read the last lines” or “Stop terminal one”.
- On a review card, say “Read more”, “Previous page” or “Repeat that”. The current page stays visible when you say “Stop talking”. A confirmation phrase appears on the final page. An unrelated request, leaving a review or a mismatched confirmation closes it. Changing pages gives you 30 seconds to read the next page. Repeating a page leaves its deadline unchanged.
- Say “Cancel” to decline. To proceed, say the exact phrase after “Say” and before “or cancel”. Check the target first. The app rechecks the action against its captured state. A phrase cannot confirm a review that has closed.
- “Resume task two” can retry an interrupted model request. A running parent waits for its delegated job. A stopped terminal or an interruption during an approved action can leave the outcome unconfirmed. Check the files or desktop before starting new work. No command resumes automatically.

## Local model data

For optional local chat and agent choices, see [choosing models by voice](v2/MODELS.md). The following steps prepare the bundled defaults.

Keep downloaded models outside Git. Prepare [the English encoder and the bundled intent weights](v2/INTENT.md#local-data-and-reproduction) alongside the voice models. The [model checksums](../src/bin/package.rs), [speech source checks](../src/speech.rs) and [dependency and data notes](v2/DEPENDENCIES.md) define the inputs. To prepare the recognition pack from NVIDIA’s [pinned model revision](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/tree/541d1f99c6b0c3cd0b11a95167540bb8edefd82b), put `parakeet-tdt-0.6b-v3.q8_0.gguf` and `tokenizer.json` into `models`. Use a fresh output path.

```sh
cargo run --release --locked --bin burnos -- pack models models/parakeet.pack
cargo run --release --locked --bin burnos -- transcribe models/parakeet.pack sample.wav
```

The other files are `models/qwen3.gguf` for local reasoning, [`models/silero.bin`](https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v6.2.0.bin) for speech detection, and `models/kokoro/model.onnx` plus `models/kokoro/voices.bin` from the [original English v0.19 distribution](https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2). The model directory from a 0.27 installation also contains matching Kokoro and Silero files. Use only the verified weights. The old speech runtime and eSpeak data are unnecessary. See [local speech checks](v2/LOCAL_VOICE.md) for the expected folder layout and commands.

For a development launch point `BURNOS_MODELS` at a complete model directory. A packaged Mac app looks in `Contents/Resources/models`. Windows looks beside the EXE in `models`. `BURNOS_HOME` selects the profile and `BURNOS_WORKSPACE` selects the folder tools can work in. Defaults are `~/Library/Application Support/BurnOS 2` and `%LOCALAPPDATA%\BurnOS 2`, with a workspace below the profile. Only one process may open a profile.

```sh
BURNOS_MODELS="$PWD/models" cargo run --release --locked --bin burnos -- rehearse 6 sample.wav
```

A rehearsal takes recorded input, disables playback and live desktop actions and removes its temporary profile on normal exit. For the interactive app use a packaged build so the OS can associate permissions with its application identity.

## Building a local package

Use the [audit procedure](v2/DEPENDENCIES.md) to export notices. The [packager](../src/bin/package.rs) takes a platform, release executable, model directory, exported notices, [Mnemosyne staging directory](v2/MEMORY.md#build-the-private-service), new output and numeric build. For interactive websites set `BURNOS_BROWSER_STAGE` to the [verified Obscura staging tree](v2/BROWSERS.md#package-the-live-browser). Without it the public text reader remains available. macOS needs local signing after assembly. Keep generated binaries, keys and weights out of source control.

```sh
cargo run --release --locked --bin package -- mac target/release/burnos models dist-licenses ../memory-stage dist/BurnOS.app 20004
codesign --force --sign - dist/BurnOS.app
codesign --verify --strict dist/BurnOS.app
```

Local ad hoc signing is for development only. See [Windows checks](WINDOWS_RELEASE.md) for the other package.
