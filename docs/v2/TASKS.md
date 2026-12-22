# Voice control for agents

Say **“Start two local agents, one to count the files and one to list files.”** You can use this in the private BurnOS workspace with the network off. You’ll hear two task numbers. “Read the first agent” gives you the count. “What did the other agent find?” gives you the names. “Compare their results” reads the two recorded outcomes together. A folder counts as an entry in the listing, but only visible regular files contribute to the count.

<p align="center"><img width="388" src="../assets/voice-tasks.png" alt="Two agent tasks and a terminal running under the first agent, above the BurnOS orb"></p>

### What did the task do?

A task starts with its goal. A question shows which task and goal need your answer. A result shows the outcome, and the voice reads the result without reciting the entire request. “Review task two” reads the evidence. When a failure is still the current result, “Why did it fail?” asks the local model about that attempt. A new attempt invalidates the old reference. “Stop” cancels the current question. “Stop talking” only silences speech.

<p align="center"><img width="240" src="../assets/task-question.png" alt="A question tied to a task and its goal"> <img width="240" src="../assets/task-result.png" alt="Successful task with its result"> <img width="240" src="../assets/task-failed.png" alt="Failed task with the cause"></p>

“Can you do that for me?” with no clear objective asks for detail. Old interrupted jobs whose goals are ambiguous or use an unsupported recognition script stay in history. Give the intended request again to start afresh.

### When speech interrupts a review

Finish reading a long preview before saying its confirmation words. Only speech that starts after the final preview can approve it. If another utterance is already being captured or decoded, BurnOS closes the interrupted review. Ask again or resume the task for a new preview. Dropped audio closes a review and stops further Calculator input. Check the display for any keys already entered.

## Make a plan by voice

**“Add to my plan count the files.”** BurnOS adds a line to the current project's plan without starting a task. Say **“Work on item one”** and confirm the title and project. A local agent gets just that title. Say **“Read the result for item one”** when it finishes. You decide when to say **“Complete item one.”**

<p align="center"><img width="388" src="../assets/project-plan.png" alt="Voice checklist with priorities, item numbers and a linked agent task above the orb"></p>

| Say | What happens |
|---|---|
| “Add reviewing the release notes to my checklist” | Review the proposed title and confirm to add it. |
| “Show my plan” · “Next plan items” · “Previous page” | Hear four entries at a time. Item numbers stay the same as you sort or page. |
| “Read item two” · “Rename item two to Review the notes” | Inspect or change a title. “Set description for item two to Check the totals” adds a note. |
| “Make item two high priority” · “Work on the next item” | Review the highest-priority pending item. Each action that normally needs approval still gets its own review. |
| “Mark item two in progress” · “Reopen item one” | Change the checklist status. Running workers have their own controls. |
| “Show pending items” · “Show items in progress” · “Show completed items” | Filter the plan. |
| “Remove item two” | Review removal. Its linked task stays in task history. |

Each project keeps up to 64 items. Switching folders also switches the checklist. “Forget project” and “Clear history” include the affected plans in the review. Plan items stay out of automatic chat recording. Agents can propose an individual change for your review. Adding an item never runs its contents.

## Speak to one worker

| Say | What to expect |
|---|---|
| “Show agents” or “Show subagents” | Open the list of agents, including workers you launched directly. “Show running agents” filters for active work. |
| “Show tasks” | Include terminal commands. A delegated job appears under its parent. The list can show four tasks at a time. Say “More tasks” or “Previous tasks” to move between pages. |
| “Read task twelve” | Read the status, original goal and result. “Read more” continues a long answer. |
| “Review task twelve” | Read its evidence, such as the file it read or command it ran. |
| “Save task twelve as a skill” | [Review a reusable step](MEMORY.md#save-a-task-as-a-skill) in Mnemosyne. Say “Call it inventory” to rename it before saving. |
| “Redirect the first agent to find Canary” | Replace that worker’s active goal. A result already on its way from the previous attempt cannot answer for the new one. |
| “Stop the other agent” | With exactly two agents on the page, select the one you didn't just address. Say the task number if the choice is unclear. |
| “Pause the agent working on Venus” | Match a phrase in one task goal. If several goals match, BurnOS asks for a number. Results and chat text cannot select a worker. |
| “Pause the task” during a review | Pause the task that asked for approval. Its confirmation words expire. Other workers continue. |
| “Pause task twelve” then “Resume task twelve” | Start the agent again with a fresh attempt. This reruns its goal. Any proposed action still needs review. |
| “Stop everything” | Cancel active jobs, abandon pending reviews and stop speech. Check any previously approved external work for changes. |

When several tasks could resume, say the task number. A completed task keeps its result. Ask for a new task if you want to repeat it. If BurnOS cannot confirm whether an action happened, check the target before making a new request.

A number always means the task ID. There may be gaps because local chat also uses numbered work internally. Chat replies are never selectable as agent jobs. An ordinal like “first agent” refers to the displayed agents in order. The selection expires after 90 seconds and is lost after switching chats, muting or quitting. Reopen the list for a fresh selection. Changes in progress don't reorder an open page.

## Ask about a result

After a task finishes, say “Explain task one” or “Ask the first agent to explain why the build failed.” For two agents, “Summarize both results” uses the outputs on the current page. BurnOS starts a separate [local explanation](../../src/harness/tasks/results.rs) and announces its task number. Say “Review task” followed by that new number to hear the original task and attempt. The explanation is generated text and may be wrong. Say “Read task” with the original number to check the source.

The worker receives only your question and the selected outputs. Long results contribute their final 1,700 bytes for one task or 800 bytes each for two. It cannot run tools or send these excerpts to a provider. The task log keeps the new question, answer and source references. Nothing enters ordinary chat or Mnemosyne. A task that used a reviewed memory or a saved skill cannot supply that context again.

## What runs

Say **“Show project”** to check where tasks will run. Each [project folder](PROJECTS.md) has its own task results, working directories and terminals. A folder change closes the current task selection.

When a single agent request matches a saved skill, say **“Review skill one”** to inspect it or **“Skip skills”** to continue with your original request. [Skill discovery](MEMORY.md#find-a-skill-for-a-local-task) runs only for eligible local tasks.

- **Two independent goals.** “Start two agents, one to … and one to …” follows the selected agent route. Include “local” to keep both on the device. Direct workspace reads always run locally. Each worker receives only its own goal. Independent file reads can run at the same time. A shared local language model processes one request at a time, giving foreground conversation [priority](LATENCY.md#voice-priority-during-agent-work).
- **Delegation.** A model can propose a subagent. Review the goal and confirm it separately. The parent waits for the delegated result. Stopping either side closes the active chain. Two workers you launched together can be stopped independently.
- **Reviews.** When an agent proposes a change while you're speaking or reviewing another change, BurnOS holds the request for up to 30 seconds. It checks the target and creates a fresh confirmation phrase when the request reaches you. Expired requests pause. The app never supplies a previous approval to the next worker.
- **Interrupted writes.** BurnOS records approval before applying a task’s action. If the final file write or its durability check fails after a file became visible, the task says “Outcome unconfirmed” and won’t resume. Inspect the file first. If BurnOS cannot verify the profile after replacing it, the orb stops accepting actions and closes the microphone. Right-click to quit and reopen the app to reconcile saved state. A pending approval never survives restart. The directory flush check currently runs on macOS.
- **Local scope.** Use [one Mnemosyne source](MEMORY.md#give-a-local-agent-one-memory) or a reviewed saved skill for a specific local task. To change that goal, choose the source again. Terminal tasks need a fresh command review. A cloud task cannot resume after its approved connection ends.
- **Limits.** Four background workers and one foreground voice reply can be active together. The app retains up to 100 jobs including internal chat work. Say the two goals explicitly. BurnOS does not attempt to split arbitrary sentences into plans. The local language model can make mistakes. Check the evidence before acting on its answer.

## Implementation and verification

The [Rust command handler](../../src/harness/tasks.rs) checks the [selected page](../../src/harness/tasks/board.rs) against the current attempt before dispatch. The [Hermes batch runner](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/agent/subagents/batch.py#L162-L231), [Reformed Agent tree](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/ui-tui/src/lib/subagentTree.ts#L17-L57) and [Codex agent targeting](https://github.com/openai/codex/blob/c97bbfb31ff9580524d3d2f6441fe7e51f94825f/codex-rs/core/src/tools/handlers/multi_agents/send_input.rs#L50-L93) informed the design. All command handling, rendering and worker coordination here are Rust.

[Focused tests](../../src/harness/tasks/tests.rs) check stale results, overloaded queues, task numbers that belong to chat, independent confirmations and cancellation. [Voice tests](../../tests/agents.rs) use a temporary profile, a real note, the packaged voices and recognizer, two file workers and a restart. They hold back delivery to reproduce a redirect race. These checks do not exercise human speech or a physical Windows machine.

```sh
cargo test --locked --lib harness::tasks
cargo test --locked --release --test agents -- --include-ignored --test-threads=1
cargo run --locked --release --bin voice_check -- "$BURNOS_MODELS" --agents
```
