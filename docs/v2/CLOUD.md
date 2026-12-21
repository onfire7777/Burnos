# Optional cloud models

Start locally with no account. Speech recognition, voice activity detection, speech output and [Mnemosyne](MEMORY.md) run on this computer. You can choose a hosted text model for conversation or for new agent requests. Each role has its own approval. A small label stays on the orb while either role uses the cloud.

<p align="center">
  <img src="../assets/providers.png" width="42%" alt="Private provider setup choices">
  <img src="../assets/cloud-status.png" width="42%" alt="Example showing hosted chat and local agents">
</p>

The illustrations use fictional settings. “Cloud status” shows your actual choices.

## Voice setup

1. Say **“Show providers”**. Choose **“Connect OpenAI”** or **“Connect OpenRouter”**. The microphone pauses while the operating system shows a protected field. Type or paste that provider’s API key in the field marked **Provider API key** on Mac or **Password** on Windows. Do not read it out loud. Cancel to return to voice. Submitting it loads the account’s model list. An [OpenAI API key](https://developers.openai.com/api/docs/quickstart) is separate from [ChatGPT sign-in](https://developers.openai.com/codex/auth/). BurnOS does not reuse another app’s credentials.
2. Say **“Show OpenAI models”** or **“Show OpenRouter models”**. Say “Next cloud models”, “Previous cloud models” or “Search cloud models for” followed by a name. You can shorten long names. Use the displayed number within three minutes. A catalog entry is a candidate. The account, available credit and chosen model must support text streaming through the Responses API.
3. Say **“Use cloud chat model one”** for conversation or **“Use cloud agent model two”** for new agent requests. Review the provider, model and scope. Say “Read more” if needed. Say the exact confirmation on the last page or “Cancel”. Charges may apply. Merely connecting never changes either model.
4. For chat, try **“What makes a rainbow?”** then **“Why do I sometimes see two?”** For an agent, try **“Start an agent to prepare a note.”** Check proposed actions and decline any you don’t intend. Results can be wrong. Inspect changes before relying on them.
5. Say **“Use local chat”** or **“Use local agents”** to bring one role back to its saved [local model](MODELS.md) without dropping the connection. Say **“Disconnect OpenRouter”** to remove one provider, or **“Use local”** to remove both. Quitting also ends the session. The next launch starts local.

## What a request contains

| Action | Sent to the provider |
|---|---|
| Load models | Authorization and a model list request. OpenRouter first receives a key verification request. |
| Hosted chat | Model, fixed BurnOS instructions, the new transcript and bounded recent turns in this conversation since the same approval. A new approval opens a new chat. Resuming a conversation from a different approval switches chat to local. |
| Hosted agent | Model, fixed tool instructions and the new goal. A response can propose a typed operation for the local harness. |
| Local controls, memory, [tasks using a reviewed memory](MEMORY.md#give-a-local-agent-one-memory), saved skills, explicit workspace reads, terminal output, tool results | No provider request for these operations. The application never automatically attaches a memory, transcript from a local chat, file, raw audio, screenshot, API credential for another service or tool result to a hosted request. Words you say during hosted chat can themselves include private information. |

BurnOS retains its usual local job and chat history. “Only remember what I ask” disables automatic Mnemosyne recording. “Pause memory” also suspends retrieval. Both leave ordinary local history intact. Review [local data controls](../PRIVACY.md) before enabling hosted chat.

The app requests `store: false`. [OpenAI data controls](https://developers.openai.com/api/docs/guides/your-data) and [OpenRouter routing and logging](https://openrouter.ai/docs/guides/privacy/data-collection) still apply. OpenRouter can route to another model provider. Disconnecting cancels local work and releases the key when outstanding workers finish. It cannot reverse transmission, billing or a previous local action. Keep pasted keys out of clipboard history and other applications.

## Implementation and validation

The [voice controller](../../src/harness/providers.rs), [agent adapter](../../src/brain/hosted.rs) and [stream parser](../../src/cloud/protocol.rs) use Rust. Fixed HTTPS destinations, OS certificate checks, response limits, no redirect following and no automatic provider fallback keep requests bounded. Replies can begin speaking on a complete phrase. A failed or incomplete stream cannot become a successful turn or authorize an action. A chat reply cannot invoke tools. An agent’s read result stays on this device. Writes, desktop operations, saved suggestions and delegation use local reviews. An expired approval cannot replay a task even if another account chooses the same model.

We compared the [OpenAI streaming format](https://developers.openai.com/api/docs/guides/streaming-responses), [OpenRouter Responses interface](https://openrouter.ai/docs/api/reference/responses/overview), [Nyquest’s Rust WinHTTP client](https://github.com/bdbai/nyquest/blob/b7d4528bcf843732b45c9f2bcbd3f60b263841c8/backends/winhttp/src/handle/request.rs), [its URLSession delegate](https://github.com/bdbai/nyquest/blob/b7d4528bcf843732b45c9f2bcbd3f60b263841c8/backends/nsurlsession/src/datatask/delegate.rs) and [Frakt’s data delegate](https://github.com/necessary-nu/frakt/blob/09efa067356cf02855aa80f541d33996536afc2f/src/backend/foundation/delegate/data_task.rs). The clients here use the existing Rust platform bindings.

```sh
cargo test --locked --lib -- cloud:: harness::providers
cargo run --locked --bin burnos -- test-key-field
```

The first command uses disposable profiles and loopback servers with fictional text. The debug-only second command opens the operating system field with no microphone, provider connection or profile. Use fictional text only. On the Mac the field masked the value visually and in accessibility output, accepted a test submission and returned no value after cancel. Live provider behavior, costs and Windows operation require separate validation. No live account, metered request or subscription login was used in these tests.
