# Choosing local models by voice

Start with the included Qwen3 0.6B model for a quick local reply. If you already have a larger dense Qwen3 weight, try it for agents first. A bigger model can improve an answer and take much longer to respond. [Local timing examples](LATENCY.md) show both effects. The bundled local path needs no account, password, download, daemon or network request.

| Say | Result |
|---|---|
| “What model are you using?” | Check the configured chat and agent choices. |
| “Show models” | Check this computer for local candidates. The built-in model is number one. |
| “Next models” · “Previous models” | Page through groups of up to four. The visible numbers stay fixed for that scan. |
| “Use agent model two” | Check the selected file, run one test prediction, then remember that choice for agent work. |
| “Use chat model two” | Change the conversation model while retaining recent turns and Mnemosyne. |
| “Use model two” | Assign the selected model to both roles. |
| “Cancel” | During validation, keep the existing choices. |
| “Use the built-in model” | Reset both roles even if a selected weight has disappeared. |

Use the numbers on the current page. Repeat “Show models” if the list is older than three minutes. A new utterance supersedes a pending selection. The orb remains available during a scan or model check. BurnOS holds one local decoder at a time to keep memory use bounded. Switching between larger weights can add latency. An already submitted task keeps its selection. Commands such as “List files” can bypass generation entirely.

“Use agent model one” after “Show models” selects the built-in model for agent work. The card confirms that role even if it was already selected. A garbled response to the picker can leave the choices on screen and ask for the number again. It cannot supply a file choice on your behalf. Check the chat and agent labels separately when changing a single role.

## Bring a model

BurnOS recognizes trusted, single-file **dense Qwen3 GGUF** weights in the `models` folder inside your [private profile](../GETTING_STARTED.md#local-model-data). On macOS the default is `~/Library/Application Support/BurnOS 2/models`. On Windows use `%LOCALAPPDATA%\BurnOS 2\models`. Use a plain name like `Qwen3-1.7B.gguf` with an ASCII letter or digit first. Spaces, hyphens, underscores and single periods are supported. Finish copying before requesting a scan. Keep weights immutable while BurnOS is using them.

The [Rust catalog](../../src/models.rs) also recognizes local Qwen3 model layers under `$HOME/.ollama/models` or `%USERPROFILE%\.ollama\models`. An absolute `OLLAMA_MODELS` value in the app environment overrides that location. The implementation reads the [Ollama registry layouts](https://github.com/ollama/ollama/blob/660a5de9ac871df5414594320a133d21b101f6d6/manifest/paths.go) and the [model layer descriptor](https://github.com/ollama/ollama/blob/660a5de9ac871df5414594320a133d21b101f6d6/manifest/manifest.go). We also compared [LlamaStash's Rust discovery](https://github.com/llamastash/llamastash/blob/93a1b1ee27f5c2eae10337ef0328583f3cb8d10e/src/discovery/ollama.rs). BurnOS does not execute the registry, contact its server, evaluate templates or install another runtime.

- The catalog checks filenames and GGUF v2 or v3 headers. Discovery alone cannot establish compatibility. The picker checks weights up to 10 GiB, inspects up to 256 entries per directory and shows up to 32 choices. It ignores hidden names, linked weights and incompatible headers. A v2 manifest link must resolve to a verified manifest blob under the configured store.
- [Selection](../../src/harness/model_picker.rs) records a filename or registry tag and a SHA-256 digest in the private profile. The [decoder worker](../../src/brain/dispatch.rs) verifies selected data before a fresh load. Moved or modified weights require an explicit new choice. A hash records the selected bytes and cannot establish the publisher's identity. Only use models from trusted sources that fit available memory.
- The model receives the same Rust-generated role boundaries, tools and review rules as the bundled decoder. Changing models clears the previous conversation's decoder cache. [Conversation history and Mnemosyne](MEMORY.md) remain available. [Cloud connections](CLOUD.md) require a separate choice and start hosted chat with an empty window. Additional local model families, custom templates and GPU execution are separate work.

## Verify

```sh
cargo test --locked --release --lib models::tests
cargo test --locked --release --lib harness::model_picker -- --include-ignored --test-threads=1
```

The second command expects `BURNOS_QWEN` to point to a trusted dense Qwen3 GGUF. The test makes a temporary copy. It uses an intentionally absent bundled model to check that the two roles are actually routed separately. It never changes your installed profile.
