# From speech to an action

Start talking as soon as the orb is listening. Local speech, intent prediction and the bundled conversation model work without an account. The examples below describe outcomes. They are meant to be paraphrased.

| What you might ask | What to look for |
|---|---|
| “Would you mind pulling Discord up real quick?” | The launcher resolves the name on this machine. An ambiguous name brings up the installed apps that match. |
| “Would you tell me how to open Discord?” | A conversational answer. No launch. |
| “My telescope is named Comet.” followed by “Suggest a case for the telescope.” | Stay in chat, without proposing a file task or a file picker. Ask “What is it called?” for the name and “Show sources” for the evidence. |
| “I need to adjust some preferences.” | The settings card above the orb. |
| “Let me know what branch we're currently on.” | A review of `git branch --show-current` with the project and terminal. |
| “Can you run through the tests to see if anything breaks?” | A project-specific command to review. In an empty or mixed folder BurnOS can ask which tools to use. Answer with a language or “the first one”. |
| “Search my files for TODO and count them” | A local worker counts case-insensitive, non-overlapping text matches and files in the selected folder. It skips hidden paths, links, binary files, `node_modules` and `target`. A depth, entry or byte limit produces a partial count. |
| “Look inside Cargo.toml and tell me the package version” | A local worker checks that file's own package version. It also understands `package.json` and `pyproject.toml`. It never follows an inherited version outside the selected manifest. |
| “Can you get another agent to list the files?” | A separate worker in the selected workspace. Its answer comes from the actual directory listing. |
| “Have one agent list the files and another count the files.” | Check both inferred assignments. Approval starts two local jobs. Each has its own result. |
| “Can you get cat up in an interactive terminal for me?” | On a Mac, review the resolved executable and folder. Ask what is on its screen or send a reviewed reply. |
| “Put Blue Sky in the Subject field.” | Check the target and text. A native edit must get back the same accessible editor after focusing. The edit does not press Return. |

## How a turn works

1. [Parakeet](LOCAL_VOICE.md) finishes a speech segment. The [recognition worker](../../src/voice.rs) also runs an English language model for intent and argument spans. This keeps inference off the window thread. Muted input, dictation, interruptions and turns without the required wake phrase skip this extra inference.
2. The [harness](../../src/harness.rs) owns active reviews, literal content, device state and session references. It checks those bindings before applying a prediction. This protects things like a file name that happens to contain an action, a pending confirmation or a user-selected provider. A voice approval must match a live challenge exactly.
3. The [model](../../src/intent.rs) scores conversation, 52 general intents and seven terminal intents separately from one encoder pass. A conversation score at or above 0.55 prevents the inferred action and the broader work fallback. This includes requests for advice that the general classifier might assign to a tool. Explicitly addressed controls retain their own checks. The terminal path requires a reference to a program or console, or a recognized navigation key with live interactive input. Seven sets of word classifiers locate a target and optional second value, each a single span of the original speech. A split assignment gets one additional pass per goal. No child assignment recurses. Scores are raw regression outputs. The initial thresholds of 0.32 for the best score and 0.075 over the runner-up come from development examples. Native gestures and team creation have tighter checks. Some requests have more specific policies, including explicit invocations, lower-confidence open work and the existing offline fallback.
4. A [typed capability](../../src/harness/decision.rs) binds the selected action to the current device, app, folder, browser session, project or worker. An inferred public web search is reviewed even if quick search is enabled. Project actions use a checked executable and arguments. A typed request for the list or count is a local read. File contents, model output, web pages and answers to a task question cannot approve a command.
5. For open work the [local worker](../../src/brain.rs) can plan, request clarification, inspect local evidence and propose a tool. Its first operational step uses the built-in [Frink grammar engine](../../src/brain/choice.rs) with a [GBNF grammar](https://github.com/ggml-org/llama.cpp/blob/master/grammars/README.md). Subsequent JSON calls have access to earlier observations. The model selects a tool and supplies arguments. Deserialization, policy, review, execution and the resulting receipt remain separate checks. [Reformed Agent](REFORMED.md) contributed argument handling, budget management, observation recovery and failure limits. A hosted model goes through the same Rust tool validation, with local data kept out of the hosted inference loop.
6. A job can return a result, ask a specific question or leave a proposal on the orb. A local question accepts a natural answer. A hosted follow-up accepts a displayed option or explicitly directed answer. The response becomes data for that job. A fresh challenge is required before a proposed change. [Mnemosyne](MEMORY.md) remains a separate service accessed over MCP. The classifier has no access to memory, chat history, provider credentials or user recordings.

## Local data and reproduction

The [encoder](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2) uses [Second State’s Q8_0 conversion](https://huggingface.co/second-state/All-MiniLM-L6-v2-Embedding-GGUF/blob/544f204f2eaa2d71361ffc74d6df7170285b286a/all-MiniLM-L6-v2-Q8_0.gguf), distributed under Apache 2.0. The [Rust fit](../../src/intent/train.rs) uses the normalized sentence and word representations and a regularized linear solve on 3,479 [synthetic examples](../../src/intent/english.txt). The original 1,343 examples train the general model. The terminal classifier also sees the original examples as counterexamples. The last 1,342 examples teach the distinction between discussion and action. The distinction uses one extra vector of 385 single-precision weights. The stored weights for intent, argument spans and the terminal remain byte-identical to build 20030. Only the frozen encoder and [small weight file](../../assets/english-intent.bin) are required at runtime. Training is an explicit developer operation. BurnOS never learns these weights from a user's conversation.

```sh
mkdir -p models
curl --fail --location 'https://huggingface.co/second-state/All-MiniLM-L6-v2-Embedding-GGUF/resolve/544f204f2eaa2d71361ffc74d6df7170285b286a/all-MiniLM-L6-v2-Q8_0.gguf' -o models/intent.gguf
cp assets/english-intent.bin models/intent.pack
FRINK_CPU_INT_DOT=1 FRINK_REPACK_CACHE_BYTES=1610612736 cargo run --locked --release --bin intent_train -- models src/intent/english.txt target/new-intent.pack < /dev/null
```

Adding console actions to the shared classifier changed existing predictions. With the separate console classifier, the general intent, runner-up, both argument fields and scores and margins rounded to three decimals matched the prior model on 114 development prompts. These prompts guided tuning and do not estimate accuracy on new requests.

The trainer requires an unused output path. Feed it one sentence per line on standard input to see the leading category, score, margin, runner-up, extracted words, optional value, inference microseconds and input text. Set `BURNOS_CONSOLE_PROBES` to a new output path to compare terminal scores on the same sentences. Set `BURNOS_DIALOGUE_PROBES` to a separate new path to inspect the conversation score. A high score favors chat. Rebuilding on a different CPU may change low-order floating-point bits. The packager and runtime check the reviewed files by SHA-256. Use the checked-in head to reproduce a release.

| File | Bytes | SHA-256 |
|---|---:|---|
| `intent.gguf` | 25,008,064 | `263215c3cadd6e16740741a7624ab4cbb6c8e777688bd5331ecfbf5681c2f8ed` |
| `intent.pack` | 125,207 | `f3d84ed510abdc38ba6ab5f48c71aaac2e3fac5d6f5736630b2dd1ab787cac1e` |

## Verification and limits

Run from the repository with a complete [local model directory](../GETTING_STARTED.md#local-model-data).

```sh
export BURNOS_MODELS="$PWD/models"
cargo test --locked --release --lib -- learned_goals_reach discussion_does_not_invite --ignored
cargo test --locked --release --test agents natural_requests -- --ignored --nocapture
```

The [first check](../../src/harness/applications.rs) uses a controlled app inventory, real files and two workers. The [second check](../../tests/agents.rs) synthesizes speech with Kokoro, runs Silero and Parakeet, routes each turn and synthesizes the reply. Its desktop is in preview mode. A separate opt-in test, `BURNOS_TEST_OPEN_DISCORD=1 cargo test --locked --release --test agents spoken_request_launches -- --ignored --nocapture`, actually opens Discord.

The examples are development checks. They do not measure accuracy on unseen speakers, microphones or languages. Names can be misheard or only partly extracted. Weak predictions can fall through to a narrower control or to chat. A model can still choose the wrong tool or misunderstand a multi-step request. The guard against unverified claims covers common wording. Rely on actual tool results and the task card for state.
