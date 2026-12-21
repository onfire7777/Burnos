# Conversations and memory

BurnOS keeps the active conversation in Rust and uses [Mnemosyne](https://github.com/onfire7777/Mnemosyne/tree/89d3488b22d0da992f6bfe1bd6d0008e19b68592) for long-term memory on this device. Installed builds start locally without an account or open network port. The two desktop packages have separate stores. There is no memory sync to another computer, Codex or an online service. [Optional cloud models](CLOUD.md) start with a separate chat. BurnOS keeps Mnemosyne recall local. Eligible completed hosted conversations follow the same local recording setting.

## Try it by voice

| Say | What happens |
|---|---|
| “Memory status” · “Check my memory connection” | Ask the local Mnemosyne MCP server for a signed read. See the version, tool count and recording mode. |
| “Remember that my notebook is blue” | Save your words. “What color is my notebook?” asks for the original statement. |
| “What do you remember about my notebook?” | Look up matching statements. “Show sources” gives dates and short evidence identifiers. |
| “Always call me Captain” · “Keep your answers short” | [Personalize local chat](#local-voice-preferences). Say “Show my voice preferences” to see the settings. |
| “Remember that I prefer short summaries” | Save the statement and link an explicit profile preference to its evidence. “Show my preferences” reads active, sourced preferences. |
| “Correct that to my notebook is green” | After saving or hearing one statement, review its exact replacement. Say the full confirmation shown, or “Cancel”. |
| “Show my preferences” · “Correct preference one to I prefer detailed answers” | Select the numbered item. “Show memories” and “Correct memory two to …” also work. |
| “Show saved suggestions” | Review recent suggestions the assistant proposed and you approved. They stay separate from your statements. |
| “Use memory one to write a note” | After a recall, give one verified statement to a [local agent](#give-a-local-agent-one-memory). |
| “What did we talk about last time?” | Quote up to three of your recent turns in the previous retained conversation without switching to it. “Where did we leave off?” also works. |
| “What was the last thing I told you?” | Look for your statement in this chat, then check the latest eligible saved statement. |
| “New conversation” | Start a fresh conversation window. Older history and saved memories stay on disk. |
| “Show context” | Review the local prompt’s token count, reserved reply space, reused prompt tokens and older excerpts. Before the first local answer, check available turns and memory mode. |
| “Compress context around the workshop” | Start with two recent exchanges, prioritizing earlier user statements that mention that topic. |
| “Read context summary” · “Clear context summary” | Review the temporary recap or discard it and restore the selected window. |
| “Show conversations” · “Resume conversation two” · “Resume previous conversation” | Review recent chats or switch windows. The orb shows where you left off. |
| “What did you tell me about penguins?” | [Quote a previous answer](#what-burnos-said) in BurnOS’s voice. “Show sources” identifies the transcript. |
| “What was my last question?” · “Repeat your last answer” | Hear the original line with the speaker named. “What did I say about the garden?” checks this conversation first, then saved statements if memory is on. |
| “Short context” · “Standard context” · “Extended context” | Choose up to 3, 16 or 40 turns. Extended mode increases local transcript retention. |
| “Only remember what I ask” | Stop sending ordinary completed chats to memory. Explicit saves and reads still work. “Remember conversations” enables automatic recording again. |
| “Pause memory” | Close the active conversation and pause long-term reads and captures. “Resume memory” restores the prior mode. Rust chat history can still record subsequent turns. |
| “Forget that” · “Forget memory two” · “Forget preference one” | [Review one selected statement](#forget-one-statement) and its linked chat turns. |
| “What temporary label did I give you in our last conversation?” | [Quote a retained statement](#recall-across-launches) with a time reference, even after reopening. |
| “Forget about my notebook” | Preview matching records, including assistant restatements. Say the two-word confirmation shown after “confirm”, or “cancel”. BurnOS checks the scope again, removes matching local chat turns and starts a fresh conversation. |
| “Clear history” | Review a separate request to clear this profile’s chat, terminal and task history. This leaves Mnemosyne and files alone. |

An eligible completed chat goes to Mnemosyne by default. The app excludes literal dictation, raw microphone audio, settings, terminal output and jobs from automatic chat capture. Secret detection is a guard against common patterns. Never dictate a password, key or other sensitive material. See [local data and controls](../PRIVACY.md). Topic removal covers the active store and matching local chat turns. Copies in the former app, independent backups, files, other user profiles or separate devices are outside that operation.

## Forget one statement

Say **“Show memories”** and **“Forget memory two.”** The review quotes the selected statement. Confirm with the words on the card or say “Cancel”. After hearing just one memory, **“Forget that”** also works. “Show sources” and “Read more” keep the selection available for 90 seconds. Several possible sources require a number. A user statement, an active preference and a saved assistant suggestion have different attribution. Only a complete statement you made can be removed this way.

For [the original app’s single-record behavior](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L3278-L3309), the [Rust selection handler](../../src/harness/recall/remove.rs) checks the last displayed list. The [memory worker](../../src/memory/remove.rs) verifies the full ID, author, trust, scope and text again after approval. It uses [Mnemosyne’s owner-scoped forget](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L2934-L2971) for copies of that source in the private profile and checks that no matching source or active preference still cites it. Decoded conversation turns retain the full evidence IDs locally, outside prompt text. Local turns linked to the source or repeating its exact statement are removed and a new conversation starts.

Other saved statements, including a separate restatement, may still exist. **“Forget about my notebook”** offers a broader topic review. Task results, created files and the original pre-migration copy remain separate. “Cancel” outside a review dismisses the current answer without saving a new chat turn. Use “Stop everything” to interrupt active work too.

The Apple silicon test saved two overlapping statements, removed one, reopened the private store and verified the other. Another test ran the local speech chain, declined a first review and then removed the selected statement by voice. The tests use temporary profiles.

## What BurnOS said

**“What did you say about penguins?”** checks retained local replies first. If the topic is missing and long-term memory is enabled, the [Rust reader](../../src/memory/answers.rs) checks up to 128 recent records with at most eight matching candidates. For a new answer, it verifies both sides of [Mnemosyne’s recorded turn](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/experience/runtime.py#L1879-L1891). That permits a match by question even if the answer only says “They can swim.” For an older 0.27 assistant entry it requires the stored actor, assistant role and exact dated Burnos prefix. Those entries have no reliable pairing and require an answer-side match.

Say **“What did you say about penguins in this chat?”** or **“What did you tell me about penguins last time?”** to restrict the lookup to identifiable local turns. No model reconstructs missing dialogue. The quotation is a record of what BurnOS said. It can contain a mistake. The reader never turns a previous reply into a preference, personal fact, agent instruction or permission.

Older replies that only copied the request stay in the archive and are excluded from model context. If the local model echoes a new request, BurnOS allows one fresh answer without the previous model outputs. The final speech check rejects a remaining copy. Hosted replies use the same check without sending another request.

## Recall across launches

Say “My temporary label was amber 7319”, then **“What temporary label did I just give you?”** Reopen BurnOS and ask **“What temporary label did I give you in our last conversation?”** Try asking for a barcode you never supplied.

[Time-specific questions](../../src/harness/recall/when.rs) consult your retained turns. The app tracks which turns were added since launch without relying on the wall clock. A previous conversation may be a different chat or an earlier stretch of the same chat before the app reopened. A missing, retired or protected statement cannot supply a value. “Show sources” gives the local conversation number. Older records imported without chat boundaries cannot establish what happened in a particular chat.

The original Mac probe at `ec6a94e` checked these cases in `tests/mac_agent_probe.cpp` and `tests/mac_agent_fixture.py`. Before this change, replay with the bundled model returned “BurnOS” for the label and lost it on restart. The revised replay quoted “amber 7319” correctly both times and declined to supply a barcode. The first lookup after reopening took 12.23 ms in one text replay on Apple silicon. This excludes recognition and speech playback. A separate test distinguished a newer purple label from the old amber one.

## Local voice preferences

<p align="center"><img src="../assets/voice-preferences.png" width="375" alt="The Memory card shows Captain, every local answer, and short answers above the orb"></p>

Say **“Call me Alex”** to hear the name in the first local model answer of a fresh chat. **“Always call me Captain”** uses it in every local model answer. Try **“What do you call me?”** or **“How should you address me?”** to hear the current setting. A nickname is separate from a fact about your name. Use one or two short words. The assistant rejects ambiguous requests such as “Call me tomorrow” as nickname settings.

Say **“Keep your answers short”**, **“Give me detailed answers”** or **“Use normal answers”**. A fixed local instruction asks for one sentence, three or four sentences with a reason, or the default one or two. These are model preferences. Actual lengths vary. A specific request for a short or more detailed answer can override the default for that turn.

A change to an existing choice shows a review. Say the confirmation phrase or “Cancel”. **“Stop using my nickname”** changes how BurnOS addresses you. To remove matching evidence instead, use **“Forget about Captain”** and check the proposed matches. “Show sources” after a local answer identifies preferences used to deliver it. Changing the nickname preserves unrelated conversation context.

The [original profile code](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L3082-L3136) prioritized standing instructions. The [old write path](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L3188-L3221) linked each instruction to the speaker. The [Rust adapter](../../src/memory/voice.rs) recognizes the old label only for supported choices and checks that a single readable user source says the same thing. A mismatched source, another profile or a model suggestion cannot set these options.

[Presentation](../../src/brain/style.rs) happens locally. BurnOS keeps the added nickname out of model prompts, turn history, automatic captures, agent goals and provider requests. A cold service may miss the 125 ms lookup window. While the decoder works, BurnOS can still use a verified name received before the first spoken phrase. It never delays speech for a late name or changes the answer style halfway through. A late fact or length preference waits for another lookup.

The [voice test](../../tests/memory.rs) runs on a disposable profile with generated speech, the local recognizer and real memory service. It exercises cancellation, correction, isolation, pause, erasure and restart. The separate old-format test uses a timestamped user statement, a mismatched source and an unsupported standing instruction.

## Give a local agent one memory

1. Say **“Remember that my telescope is named Comet.”** Then say **“Recall telescope.”** Say “Show sources” to check where the statement came from.
2. Say **“Use that memory to write its name in a new file called scope.txt.”** With several results, choose a number. “Use memory one to …” and “Use preference one to …” work with the latest list. The selection expires after 90 seconds. Only a complete statement attributed to you is eligible.
3. Review the quote and the exact task. Approval starts one local task after BurnOS reads [the currently valid source](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L2560-L2608) again. A changed owner, retired source or inactive preference stops the handoff. Selecting a hosted agent does not change this route. Changing or retrying a task needs a fresh selection.
4. Review any separate action request. In the synthetic test the agent proposed a new file containing “Comet”. Say “Cancel” to leave the file untouched or use the new confirmation phrase to apply that edit. “Review task one” shows the source reference. Actual proposals depend on your model and goal.

“Pause memory” stops active generation using a reviewed statement. Already approved actions can have lasting effects. The goal, source identifier and result can remain in local task history. Generated results can contain the fact. Clearing task history and managing files are separate from forgetting a Mnemosyne record.

## Saved skills

A saved skill is a short, reusable set of instructions. [See the saved skills card](../assets/saved-skills.png). Try this in a test folder. Listen to each review before confirming. Say “read more” for a long review. The final page contains the confirmation words.

1. Say **“Teach a skill called inventory to count files.”** Confirm to store the text. The first save never launches a task.
2. Say “Find a skill for inventory” or “Show saved skills.” Say “Next skills” for more results. “Read saved skill one” reads the instructions and version. Numbers refer to the list you just heard and expire after three minutes.
3. Say **“Use saved skill one.”** Review what it will do. After confirmation, the agent counts visible files in the workspace. “Review task one” reads the skill revision and what the tool observed. You can also say “Use saved skill inventory to …” and give it a new goal.
4. Say “That skill worked” or “That skill didn’t work” to review one rating for the last completed skill task. A model’s own response cannot mark the skill successful. The service gets your verdict and a task number. It receives no file contents from this rating.
5. Say “Update saved skill one to list files.” Review and confirm. The next use reads back the new revision. “Forget saved skill one” reviews removal of all revisions of that skill and its ratings. Tasks keep their own goals and results. Use “Clear history” to remove that separate history.

The [voice controls](../../src/harness/recall/skills.rs) and [skill adapter](../../src/memory/skills.rs) are Rust. The original BurnOS agent consulted Mnemosyne for a shortlist, read skill documents and reported outcomes. This build searches [the same local catalog](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/skills.py#L2450-L2520) on request. The [optional shortlist](#find-a-skill-for-a-local-task) also checks single local agent goals. Selection is explicit. A spoken lesson becomes a single text file staged under a random private name. The service imports it as plain text and BurnOS verifies the saved document before reporting success. It never launches a converter or uploads the lesson. The app sends a separate reviewed [outcome](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L5039-L5063) only on direct feedback.

The agent can use a complete text skill with up to 2,300 bytes of instructions. BurnOS rechecks its catalog identity, revision, effect flags and content digest after approval. The host only reads Markdown supporting files. A partial result, a missing dependency or an attached script prevents use. Skills do not grant extra permissions. Edits, commands and other actions keep their own reviews. The separate `skills/` folder in a developer profile still supports local file bundles through “List skills”. Removing a saved skill leaves independent files in that folder alone.

## Save a task as a skill

Say **“Start a local agent to count the files.”** When you hear the result, say **“Save that as a skill.”** You can say “Call it inventory” before confirming. The new name gets a fresh confirmation phrase. After you save it, say **“Run my inventory skill.”** BurnOS checks the current folder again. “That skill worked” records feedback after a separate review.

When several tasks are on screen, say “Save task twelve as a skill” or “Save the first agent as a skill called reader”. A position refers to the recent task list. A changed attempt requires a fresh review.

<p align="center"><img width="388" src="../assets/skill-input.png" alt="The orb asks for a file name for the first revision of the reader skill"></p>

| Successful local task | What the skill keeps | Next time |
|---|---|---|
| Count or list files | The operation | BurnOS checks the current workspace. |
| Read a workspace file | A request for a file name | Say “Use file report dot text” when prompted. You can also say “Use saved skill reader for report.txt”. |
| Search workspace files | A request for search words | Say “Use search words comet” when prompted. |
| Run a supported terminal command | The exact program and arguments | Review the skill, then confirm the command and current terminal folder separately. Cancel either review to stop. |

Answer the input prompt on your next turn within 90 seconds. BurnOS reads back your choice before it acts. A late answer using either input phrase stays out of chat. “Read saved skill one” lets you inspect what was saved.

The [old task handoff](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L3332-L3336) gave a new worker the full trace. The [Rust handler](../../src/harness/recall/skills/learning.rs) requires one matching tool receipt for the completed attempt. Only the reviewed name and instruction go into the lesson. File names, search words, tool output and project paths stay in task history. Your own chosen name can still reveal information. A chat reply, failed task, cloud task, reviewed memory, previous skill or explanation of other results cannot teach the app automatically.

[Hermes](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/docs/content/en/guides/work-with-skills.md#L246) can save procedures from solved tasks. The [Rust reference](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-skills/src/proposals_review.rs#L259-L291) checks a proposal’s exact revision at approval. BurnOS currently learns a single verified step. It checks the revision and full document again before use, including after the second terminal review. [Disposable profile tests](../../tests/memory.rs) cover restart, new input, cancellation, ratings and reuse through the local voice stack and packaged Mnemosyne service.

## Find a skill for a local task

When you have saved “inventory” as a file count, say **“Start a local agent to check inventory.”** If BurnOS finds a match, it shows up to three numbered skills. No job starts while you choose.

- Say **“Review skill one.”** BurnOS reads the current revision and shows what you would be approving. A reusable file operation asks for new input. General text guidance includes your original goal.
- Say **“Skip skills”** to start the original local agent without skill instructions. **“Cancel”** dismisses the choice. Respond on your next turn within 90 seconds.
- Say **“Turn off skill suggestions”** or **“Turn on skill suggestions.”** The choice survives relaunch. Explicit requests such as “Run my inventory skill” still work while suggestions are off. “Pause memory” suspends both.

The [previous agent](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L1540-L1564) waited up to 1.5 seconds for a shortlist. The [Rust voice handler](../../src/harness/recall/skills/suggest.rs) gives discovery a 100 ms budget and keeps the app responsive. It asks [the private service](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/skills.py#L2450-L2593) to rank an eligible task of up to 500 bytes. BurnOS requires a name match or at least two specific words in the skill description. Scripted results are excluded. The query alone creates no conversation entry. A late, failed or empty search lets the original task start. A new voice turn during the initial check dismisses the request.

Ordinary chat, paired launches, direct file commands, question-only agents, cloud requests and existing jobs bypass discovery. A direct request like “Start an agent to run my inventory skill” stays local even with a cloud agent selected. If a cold service misses the deadline, ask for the skill by name.

The [integration tests](../../tests/memory.rs) use fresh local profiles. With one file present, the synthetic speaker requested inventory, reviewed the match, confirmed it and heard a count of one. A [loopback provider test](../../src/harness/providers.rs) checks that a hosted agent selection cannot take over the saved skill. The tests require no hosted account.

## What fits in the conversation

The [Rust window](../../src/store.rs) keeps 16 completed chat turns across conversations by default. Commands, dictated words, terminal output, and worker reports stay out of that window. Extended mode allows the archive to grow to 40 turns. Shortening the model window leaves existing history available until newer entries replace it or you clear history. Selecting an earlier chat moves its turns to the end of the list. Its signed conversation ID stays the same. Older builds recorded only the current chat boundary, so their ungrouped archive is searchable through “Show history” but cannot be resumed as a separate conversation.

The [local context manager](../../src/brain/pressure.rs) measures the fully formatted prompt with the active GGUF tokenizer and reserves space for the reply. Its short, standard and extended voice targets are 1,024, 2,048 and 4,096 tokens. The actual ceiling is the smaller of 4,096 and the model’s declared context length when available. A large current question may use the remaining model capacity. Context pressure above 80% prompts a reduction toward 70%, subject to Reformed’s [rapid refill guard](../../src/brain/reformed/refill_watch.rs). BurnOS keeps complete recent exchanges where they fit. It prefers a topic-specific excerpt over replaying old questions and assistant replies.

The [conversation cache](../../src/brain/window.rs) stays in RAM. A standard or extended window still rolls back to four recent turns at the turn limit for prefix reuse. The decoder can consult older eligible statements from this chat. During an uninterrupted local chat the recap can also carry up to five short user statements past transcript rollover, retaining the first and favoring the selected topic. A prompt receives at most three selected excerpts. The recap has no independent file, cannot authorize actions and never goes to a hosted provider or long-term memory. Closing input, muting, clearing history, switching conversations and forgetting a memory discard the cached rows and carried statements. “Compress context” and “Compress context around…” are one-time compactions. “Compact context” keeps its older meaning of selecting the three-turn short window.

A short question such as “What did I call it?” can refer to a name the speaker supplied in the last four usable turns of the current window. The most recent request must mention the subject. Two relevant names for different subjects prompt a question. A fresh citation can also identify a subject for a new scoped read through Mnemosyne. BurnOS keeps a local-only statement on this device and excludes superseded turns, private text and names proposed by the assistant from this lookup.

## Private turns and connection recovery

The [shared Rust check](../../src/privacy.rs) inspects the full text before clipping a model prompt, rolling over a conversation, sending a queued observation or showing a memory example. It covers common credential shapes and checks both the original and a copy without terminal escapes, invisible formatting and directional controls. BurnOS uses the same check on user and model text. “Show history” leaves a placeholder for a private turn. An older record can remain on disk. This check cannot identify every secret. Keep keys in the private provider field.

Only one app instance can own an open profile. BurnOS explicitly unlocks it on close so a process starting at the same time cannot hold it open after the owner exits.

The [MCP client](../../src/mcp.rs) keeps an initialized service after a local refusal, an ordinary [tool error](https://modelcontextprotocol.io/specification/2025-11-25/server/tools) or a matching [JSON-RPC error](https://modelcontextprotocol.io/specification/2025-11-25/basic). A timeout, broken pipe, wrong response ID or malformed envelope makes that connection unusable. The next request opens a new session. A previous save or removal could already have reached the service, so the transport does not replay it. Completed chat observations have their own bounded queue and stable IDs.

“Forget about” uses the [service’s all-branch dry run](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L3108-L3153). A source on several branches counts once. An inconsistent owner cancels the preview. Examples show only eligible main-branch snippets, so there can be fewer examples than records. Approval must still match the complete set. The bundled MCP surface supports correction and erasure. BurnOS does not expose an independent server-side redaction command.

## How this follows the original app

The original [C++ agent](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp) and local Mac port (`ec6a94e`, `agent.cpp` and `mcp.cpp`) distinguished the speaker from assistant answers, signed a voice session, consulted profile and working memory and ranked relevant history. The Mac port used a local SQLite service. [BurnOS 2's Rust client](../../src/memory.rs) keeps the original `burnos` tenant, `owner` user and `burnos` agent. A separate session ID follows each conversation. An isolated service on each platform receives signed, expiring calls over [standard I/O](../../src/mcp.rs). The key is fresh for each process. The child receives a narrow environment and an absolute private store directory.

- [Old explicit voice phrases](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L615-L639) include “please remember”, “do not forget that” and “keep in mind that”. Rust recognizes these before cloud or local model dispatch.
- Both previous clients [stored a timestamp and speaker label inside each conversation record](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L3549-L3576). The Rust reader checks authorship and trust using the service metadata, then removes a matching user label for recall. A prefix in the content cannot authenticate a speaker. The underlying evidence and citation stay unchanged.
- [The command router](../../src/harness/recall.rs) owns user requests, pause, recording, approval and cancellation. Speech and model output have separate channels. The Rust client exposes a fixed set of typed requests. A service listing is a compatibility check, never an automatic grant to the model.
- The desktop owner can explicitly request a save. Only a direct user request can record an explicit preference. [Signed completed turns](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L4549-L4610) let Mnemosyne attribute each side, link the user's evidence to working memory and preserve expiry. Approved model suggestions retain assistant attribution.
- [Conversation inference](../../src/brain.rs) uses actual role boundaries. Automatic search starts in parallel with the job and has a 125 ms wait budget once the decoder is ready. Explicit memory requests wait for the service. User evidence needs a matching source, an allowed trust tier and no sensitive flag. [The previous app](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/agent.cpp#L2953-L2969) used shared words when a full-question search abstained. The Rust path never promotes an abstained result to evidence. For local chat it can make one narrower request on a shared subject, within the same wait budget. Only a positive result with matching provenance can supply that record. Explicit searches retain the original service decision. Active preferences need source IDs. Statements are quoted data with no ability to authorize work.
- A completed conversation can outlive an unavailable service. [The Rust delivery worker](../../src/harness/recall/delivery.rs) puts a retry marker on the existing local transcript, then sends one original turn at a time to the same signed session. It preserves when you spoke and reuses the same [observation ID](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/experience/runtime.py#L1690-L1701) after a crash. It waits progressively longer between failed attempts, up to two minutes. There is no second archive. The marker expires after 24 hours or when that local turn leaves history. Existing transcripts without a marker are never backfilled. “Memory status” reports waiting saves when the service responds.
- “Pause memory”, “Only remember what I ask” and “Clear history” cancel waiting automatic saves. A write already in the service may finish. A confirmed correction retires the related marker. A topic removal can also review and clear matching chat entries when nothing has reached the service. BurnOS verifies even an empty service selection before clearing those entries. Independent backups remain separate.
- [Topic matching](../../src/memory/context.rs) checks whole words and common English plurals across user evidence and active profile entries. It ranks relevant statements before including up to two in local model context. A short follow-up can include words from your last eligible question. This can miss synonyms, and shared words can still connect unrelated topics. “Show my preferences” reads active preferences directly.
- [Earlier conversations](../../src/harness/recall/past.rs) use the speaker’s words. A recap skips superseded statements and private credential patterns. An imported 0.27 store has no separate chat boundaries. When the earlier chat is unavailable BurnOS labels the newest eligible statement it can verify among the latest 64 records. A topic query filters neighbouring search results by whole words and common plurals, so a narrower or synonymous query may miss a fact. A topic search never silently replays an old command.
- [Personal recall](../../src/harness/personal.rs) covers a limited set of direct questions about names, colors, preferences and similar facts. Try “What kind of bike do I like?” after saving “I prefer mountain bikes.” It uses supported first-person wording, can fall back to the current conversation and admits uncertainty. Open-ended model answers can still be wrong. “Show sources” identifies supplied records and does not guarantee that every word in a generated answer is correct.
- [Rust corrections](../../src/memory/revision.rs) bind the choice to a full source ID, the original words and a 90-second selection. Asking for sources or reading more keeps the selection. The usual approval timeout still applies. BurnOS checks the current record, speaker, identity, branch and profile links, then uses [Mnemosyne’s evidence revision](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L2795-L2850). It reads back the replacement and verifies any active preference against the new evidence. A correction keeps the old wording in history. Related transcript turns are excluded from future prompts and marked as corrected on playback. “Forget” can remove both versions. A new save by itself never guesses which other preference it should retire.
- [Removal](https://github.com/onfire7777/Mnemosyne/blob/89d3488b22d0da992f6bfe1bd6d0008e19b68592/src/mnemosyne/mcp_tools.py#L3108-L3176) uses Mnemosyne's dry run and change-bound confirmation token. BurnOS also requires a fresh local approval. Refused matches, a changed selection, remaining branches or an active preference still citing an erased record prevent a full success report. Check the remaining records if a save or removal was interrupted.

## Build the private service

The Rust desktop process uses the separate Mnemosyne service over MCP. Its interpreter and storage dependencies are inventoried with the service. The [Rust stager](../../src/bin/memory_pack.rs) checks out tracked inputs at the pinned revision, checks the upstream Rust and Python dependency locks and installs hashed wheel dependencies. It builds [mnemosyne-native](https://github.com/onfire7777/Mnemosyne/tree/89d3488b22d0da992f6bfe1bd6d0008e19b68592/rust/mnemosyne-native) in Rust for both platforms. The optional SDK extras, pip, application installers, personal configuration and developer paths stay out of the package. The embedded CPython distribution includes native libraries such as SQLite. Only the memory service uses them. The [package inventory](../../src/bin/shared/memory_bundle.rs) checks file hashes and rejects links or live database files during assembly. Code signing and release validation remain separate.

Run on an Apple Silicon build host with Rust, Git, [uv](https://github.com/astral-sh/uv) and the [Windows cross-linker](../WINDOWS_RELEASE.md). The tested uv version is 0.12.18 with the 20260901 CPython 3.14.7 builds. Use a new staging path outside this repository. Only `mac/mnemosyne` and `windows/mnemosyne` in that output are distributable service folders. Never publish the build area.

```sh
export CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER=x86_64-w64-mingw32-clang
cargo run --locked --bin memory_pack -- ../Mnemosyne ../memory-stage
export BURNOS_TEST_MEMORY="$PWD/../memory-stage/mac/mnemosyne"
export BURNOS_MODELS="$PWD/models"
export BURNOS_QWEN="$BURNOS_MODELS/qwen3.gguf"
cargo test --locked --release --lib memory:: -- --include-ignored --test-threads=1
cargo test --locked --release --test memory -- --include-ignored --test-threads=1
cargo run --release --locked --bin burnos -- replay-memory ../fictional-profile "$BURNOS_QWEN" "$BURNOS_TEST_MEMORY" "memory status" "remember that my notebook is cobalt" "new conversation" "what color is my notebook" "show sources"
```

All durable memory operations use the [Rust MCP client](../../src/mcp.rs). BurnOS starts the [packaged server](../../src/memory.rs) over private standard input and output, checks its identity and required tools, then signs each request. The tool count in “Memory status” is the number the server advertises. The app only calls the operations its integration supports.

When the server is missing, including in the developer `replay` command, chat and task history still work. BurnOS reports unavailable memory and never acknowledges a save through a second fact store. Early preview records in profile.json are preserved for erasure. They stay out of new prompts and personal answers. Use `replay-memory` or the full bundle to test Mnemosyne. [The integration tests](../../tests/memory.rs) create temporary stores and fictional conversations. The synthetic voice test uses Kokoro, Silero and Parakeet without microphone or speaker access. Spoken recognition and playback on a physical Windows device require a separate check.

## Bring forward a stopped BurnOS database

The active directory is `mnemosyne/memory` inside the [private 2.0 profile](../GETTING_STARTED.md). Its sibling `memory.runtime.json` holds service state. The optional [Rust offline importer](../../src/bin/memory_import.rs) accepts the legacy BurnOS SQLite layout only. It copies the database files, their write-ahead logs and runtime state from the stopped app. It compares the copied bytes with the original, opens only the staged copy twice and reports counts. It refuses existing destinations, extra tenants, live rollback journals, object stores or backup registries. For other layouts use Mnemosyne’s full migration workflow.

Quit both versions and ensure no process has the legacy store open. Supply the directory containing the old `memory` folder. On Mac it is usually `~/Library/Application Support/BurnOS/BurnOS`. On Windows check `%LOCALAPPDATA%\BurnOS`. Never use a different client's memory directory. For a fresh Mac installation with no existing 2.0 memory, stage the copy before the first launch.

```sh
new="$HOME/Library/Application Support/BurnOS 2"
old="$HOME/Library/Application Support/BurnOS/BurnOS"
runtime="$HOME/Applications/BurnOS.app/Contents/Resources/mnemosyne"
cargo run --locked --bin memory_import -- "$old" "$new/.memory-stage" "$runtime"
```

Verify the reported scope and database integrity. With both apps closed, rename the completed `.memory-stage` folder to `mnemosyne` only when that destination is absent. Retain the original as a separate rollback point. If a 2.0 store already exists, keep both stores separate until you have reviewed a merge and erasure history. No old credentials are copied.
