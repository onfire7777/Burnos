# BurnOS 2.0

**One voice assistant for macOS and Windows.** Talk to the floating orb to change a setting, check a task or ask for help with a project. The orb stays in place. BurnOS shows the controls for the current request and puts them away when you finish.

[Get started](docs/GETTING_STARTED.md) · [Local voice](docs/v2/LOCAL_VOICE.md) · [Local timings](docs/v2/LATENCY.md) · [Voice and agent roadmap](docs/v2/PLAN.md) · [Feature inventory](docs/v2/SOURCES.md) · [Hermes comparison](docs/v2/HERMES.md) · [Privacy](docs/PRIVACY.md)

<p align="center">
  <img src="docs/assets/local-voice.png" alt="BurnOS welcome prompt and listening orb" width="42%">
  <img src="docs/assets/voice-tasks.png" alt="Two agents and a delegated terminal above the working orb" width="42%">
</p>

These examples use the Rust renderer with fictional data. Regenerate them with `cargo run --locked -- cards previews`.

## Try it by voice

Allow microphone access and tell the orb what you want to do. [Local intent prediction](docs/v2/INTENT.md), speech and chat work offline without an account. You can interrupt at any time.

| Say | What happens |
|---|---|
| “Would you mind pulling Discord up real quick?” | Open a matching installed app. Ask how to open it for an explanation. |
| “Can you get another agent to list the files?” | Start a worker in the active workspace and hear its result. |
| “Let me know what branch we're currently on.” | Inspect the proposed Git operation and confirm it by voice. |
| “Stop talking” · “How far is the moon?” | [Interrupt a reply](docs/v2/LOCAL_VOICE.md#talk-over-a-reply). A general question asked over speech gets a temporary local answer. |
| “Show context” · “New conversation” | Check this chat’s window or start fresh. |
| “What did we talk about last time?” | Hear excerpts from your previous conversation without leaving this one. |
| “Recall telescope” · “Use that memory to write a note” | [Give a local agent one verified statement](docs/v2/MEMORY.md#give-a-local-agent-one-memory). Review the note separately. |
| “Show conversations” · “Resume conversation one” | Switch to an earlier retained chat. “What did I ask first?” repeats your own words. |
| “Show models” · “Use agent model two” | [Choose local models](docs/v2/MODELS.md) separately for chat and agent work. |
| “Show providers” · “Cloud status” · “Use local” | [Optional cloud chat or agents](docs/v2/CLOUD.md). Keep voice and memory on this device. |
| “Show voices” · “Preview Bella” · “Keep this voice” | Hear one of the eleven original neural voices before saving a change. |
| “Open settings” · “Set volume to fifty” | Change the local voice or orb and see the result. |
| “Show text fields” · “Focus field two” · “Type blue sky” | [Choose an editor by voice](docs/v2/DESKTOP.md#choose-a-field). Review the field and the text separately. |
| “Show controls” · “Click control two” | [Choose a button by voice](docs/v2/DESKTOP.md). Review the exact match in the current window. |
| “Open Safari for me” · “What app is frontmost?” · “Close it” | [Use an app by name](docs/v2/DESKTOP.md#open-an-app) and check which app is in front. |
| “Add to my plan count the files” · “Work on item one” | [Organize a project by voice](docs/v2/TASKS.md#make-a-plan-by-voice), review the local agent launch, then ask for the result. |
| “Open a new tab” · “Find on this page” | Use [browser shortcuts](docs/v2/DESKTOP.md#browser-shortcuts) in the foreground browser. |
| “Show page controls on www dot iana dot org” · “Read page control one” | [Inspect the static page](docs/v2/DESKTOP.md#page-controls) and follow an enabled link after reviewing the address. |
| “Open this page live” · “Find page controls for Search” | Use the [optional interactive browser](docs/v2/BROWSERS.md#live-browsing-by-voice). Review a click or public text entry and hear the observed result. |
| “Browse Documents” · “Use folder one” | [Choose a project](docs/v2/PROJECTS.md) by voice. Switch back with “Use private workspace”. |
| “Open a terminal” · “List files” | Start a workspace session. Review a supported process before launching it. |
| “Watch the terminal” · “Read the last lines” · “Stop terminal one” | [Follow live output](docs/v2/TERMINAL.md) from an approved command or interrupt it. |
| “Start two local agents, one to count files and one to list files” | [Track both workers](docs/v2/TASKS.md) by number. Try “Read the first agent” and “What did the other agent find?” |
| “Show token usage” · “Show task two context” | Hear [model usage](docs/v2/REFORMED.md#model-usage-by-voice) for the latest reply or a specific task. |
| “Show tasks” · “Explain task two” · “Review task three” | Ask a local agent about recorded output, then hear which task and attempt supplied it. |
| “Start an agent to answer this question. Why is the sky blue?” | Ask a background question without granting access to tools. Ask another question while it works. [See the timing checks](docs/v2/LATENCY.md#voice-priority-during-agent-work). |
| “Remember that the test color is blue” | Save an explicit fact in this profile. |
| “Always call me Captain” · “Keep your answers short” | [Set local voice preferences](docs/v2/MEMORY.md#local-voice-preferences). Say “Show my voice preferences” to see them. |
| “Show my preferences” · “Correct preference one to I prefer detailed answers” | Review the old and new wording and confirm or cancel by voice. |
| “Show memories” · “Forget memory two” | [Review one statement](docs/v2/MEMORY.md#forget-one-statement) without clearing a whole topic. |
| “Teach a skill called inventory to count files” · “Use saved skill one” | Save [reusable instructions](docs/v2/MEMORY.md#saved-skills) in Mnemosyne, review the skill and give it to a local agent. |
| “Save that as a skill” · “Call it inventory” | [Learn one completed task](docs/v2/MEMORY.md#save-a-task-as-a-skill). Say “Run my inventory skill” to review and reuse it. |
| “Read more” · “Previous page” · “Repeat that” | Navigate a long answer, terminal result or edit review. Confirmation appears on the last page of a review. |
| “Stop everything” | Stop speech, invalidate pending actions and cancel active work. |
| “Turn off the microphone” | Close audio input. Click the orb to resume. |

Click to mute, double-click to stop, or drag to move. Muting leaves a local listener available for resume. Turn off the microphone to end capture.

## Development status

This is an **alpha** in the existing Burnos repository. Both desktop targets use [one Cargo workspace](Cargo.toml). The native Mac app has run with microphone onboarding on Apple silicon. The Windows x64 app has been cross-compiled and inspected on a Mac. Physical Windows audio, input, DPI changes and installation still need a Windows run.

The offline loop supports local speech, dense Qwen3 GGUF models, workspace tools, [Mnemosyne memory](docs/v2/MEMORY.md) and task controls. A model can propose a change. The app owns the decision to apply it. Tool scope, provider support, voice fidelity and platform checks are still evolving. The [migration cases](docs/v2/LEGACY.md) and [research inventory](docs/v2/SOURCES.md) distinguish implemented behavior from planned work.

- [Using the voice controls](docs/GETTING_STARTED.md#review-and-stop-work-by-voice) · [Model picker example](docs/assets/local-models.png) · [Voice picker example](docs/assets/voice-picker.png)
- [Conversations, recall, sources and erasure](docs/v2/MEMORY.md) · The Rust app communicates with the packaged Mnemosyne service over MCP.
- [Architecture](docs/ARCHITECTURE.md) and [Rust dependency review](docs/v2/DEPENDENCIES.md) · [Moli and Obscura comparison](docs/v2/BROWSERS.md)
- [Windows build checks](docs/WINDOWS_RELEASE.md) and [contributing](CONTRIBUTING.md)
- [0.27 source and historical downloads](https://github.com/onfire7777/Burnos/tree/fffce3370c91e6aef34798e32a56e3b0c794fd6d)

The [MIT license](LICENSE) covers original BurnOS code. [Model data and dependencies](THIRD_PARTY_NOTICES.md) have separate terms.
