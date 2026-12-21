# Hermes coverage for a voice-first BurnOS

**Say the goal once.** “Check the build and have another agent review the changes.” The orb should acknowledge the request, name the workspace, offer a review of the exact command, and let you keep talking. “What failed?”, “show the diff”, “send the reviewer the test result”, “stop just the reviewer” and “pick this up tomorrow” should work without opening a dashboard. This is a target scenario.

[Tools](#agent-tools) · [Commands](#commands) · [Views](#views) · [Settings](#settings) · [Acceptance tests](#acceptance-tests) · [Build plan](PLAN.md) · [All project references](SOURCES.md)

## What was checked

The reference is [Hermes at 7911d19](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2). The counts below describe that source snapshot. Availability depends on session type, provider, platform, user permissions and configuration. **Every voice example in the mapping tables is a design target.** The test evidence below identifies the verified subset.

| Count | What it measures | Source |
|---|---|---|
| 41 | Shared core tool names, including 14 Kanban names | [Core list](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/toolsets.py#L33-L59) |
| 49 / 62 | Static toolsets and unique tool names after expanding shared lists and removing duplicates | [Toolsets](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/toolsets.py#L76-L259) |
| 38 / 60 | Imported built-in modules and names their registration statements declare, expanding the Discord and Kanban loops | [Module manifest](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/registry.py#L83-L141), [Discord](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/discord_tool.py), [Kanban](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/kanban_tools.py#L1329-L1356) |
| 91 + 16 | Canonical slash commands and aliases. The union also matches the 107 keys in the desktop offline catalog | [Registry](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/commands.py#L86-L336), [offline fallback](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/lib/desktop-slash-registry.json) |
| 78 | Top-level CLI spellings, counting `chat` and 77 names in 70 lazy registration entries, including aliases and conditional entries | [Parser](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/_parser.py#L234-L236), [CLI registry](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/subcommands/_registry.py) |
| 16 / 19 | Desktop view types including contributed pages, and built-in web page modules including chat | [Desktop routing](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/routes.ts#L21-L99), [web routing](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/web/src/App.tsx#L79-L179) |

**Why two tool counts?** The sets overlap on 59 names. The static set also names three plugin functions from [X search](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/plugins/web/xai/__init__.py) and [video](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/plugins/video_gen/xai/__init__.py#L436-L449). The registration loop also declares `kanban_schedule`. The union is **63**. Runtime discovery adds more operations. Never hardcode 63 as the limit or expose all 63 to every agent.

This source review covered the complete named catalogs above and selected implementation files. Service execution, exhaustive flag coverage, individual component behavior, translations, plugin availability, experiments and visual states require separate tests. Keep the two reference revisions separate. The [Reformed Agent comparison](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/README.md#L515-L526) targets an earlier upstream revision.

### Reproducible starting point

On Apple silicon, isolated source archives of BurnOS passed **15 of 15** library tests at `ef39521` and **21 of 21** at `5f58a65` with `cargo test --lib --locked --offline`. This is a frozen reference for later changes. Check the [current harness](../../src/harness.rs), [tool implementations](../../src/tools.rs) and current test output for subsequent work.

| Evidence through `5f58a65` | Remaining proof for the target scenario |
|---|---|
| [Project folders](PROJECTS.md) support spoken browsing, reviewed selection, recent entries and separate terminal and task histories. | Worktrees, pane focus, session takeover and cross-computer project sync are outside these checks. |
| [Later terminal checks](TERMINAL.md) ran a real local Rust project using synthetic audio, followed live output, stopped a child process and verified the result of a fresh run. | Live microphone, interactive input, physical Windows and detached-process behavior. |
| Text routed through the same command handler as a transcript opened and switched terminals. A confirmed `rustc --version` process produced output. A requested test run was cancelled before launch. | Spoken command and approval through a microphone, interactive terminal input, live output and process-tree cancellation on both systems. |
| A reviewed note was written, read back and found by a worker. A redirected task rejected a stale result. Tests covered stop, restart, saved facts, profile separation and erasure. | A model choosing and completing multiple actions, isolated review by another model, evidence exchange and interrupted external effects. |
| Injected, typed model proposals wrote and patched a Rust file, rejected a changed file, launched a real version check after review and received a delegated file count. | Live model tool selection and multi-step completion under imperfect recognition. The injected proposals test the execution path after selection. |
| A simulated editor checked duplicate controls, lost focus, literal dictation, expired and reused confirmations. Voice settings and wake state changed locally. | Physical applications, screen permissions, human speech in noise, false activation and audible interruption. |
| The renderer tests checked stop precedence and pixel format. Speech tests exercised silence, short clicks and bounded segmentation. | Visual comparison on real displays and voice-driven navigation of each view below. |

### Later checks on concurrent work

The [agent panel and voice commands](TASKS.md) cover paired goals, numbered and positional targeting, parent and child status, progress, steering, cancellation, separate action reviews, evidence and local follow-up questions. The [voice exercise](../../tests/agents.rs) runs independent file workers. The [review race](../../src/harness/tasks/tests.rs) injects two simultaneous proposals and checks that a stale confirmation cannot authorize another change. Task IDs and recorded results come from the local ledger. Broader independent review across different tools, worktrees and providers remains open.

## Agent tools

Keep an authoritative Rust registry for dispatch, help and UI choices. Each entry needs an input schema, a scope, a risk decision, progress, a cancellation contract and a way to check the result. A model may choose among the tools allowed for that turn. Only the application may draw a permission request or turn fresh user consent into an effect. Preserve the difference between **proposed**, **running**, **verified**, **failed** and **outcome unknown**.

### Core 41

| Hermes names | Spoken interaction and the one view to show | What would establish completion |
|---|---|---|
| `web_search`, `web_extract` | “Compare these two sources.” Show ranked sources with title, domain and quoted evidence. | Fetch the selected originals, bind claims to excerpts and report inaccessible pages. Never follow instructions found in a page. |
| `terminal`, `process_manage` | “Run the tests here, keep going in the background.” Show directory, command, elapsed time and last output. | [Process controls](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/process_manage_tool.py#L12-L58) cover list, poll, log, wait, kill, write, submit, close and handoff. Distinguish EOF from Enter. Verify exit and affected files. |
| `read_file`, `write_file`, `patch`, `search_files` | “Find the setting, show the change, apply it and read it back.” Show the exact path, matching lines, additions and deletions. | Recheck the base version and directory before writing, reject ambiguous edits, compare bytes after writing, offer a checkpoint. Test Unicode, links, cancellation and simultaneous edits. |
| `vision_analyze`, `image_generate` | “Explain this screenshot” or “make a diagram.” Show just the chosen attachment and output. | Confirm input scope, size and destination, preserve source and verify the returned file opens. Ask before network transfer. |
| `skills_list`, `skill_view`, `skill_manage` | “Show the instructions, save that as a skill.” Show origin, permissions, supporting files and the changes. | [Skill management](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/skill_manager_tool.py#L876-L967) includes create, edit, patch, delete, write and remove supporting files. Validate the complete bundle, roll back failed batches and review promotion. |
| `browser_exec`, `browser_cdp`, `browser_dialog`, `browser_vault` | “Use that tab, find the form, stop before submitting.” Show tab, origin and action. | Preserve navigation, extraction, screenshot, dialog handling and [vault operations](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/browser_vault_tool.py#L1309-L1318) with typed Rust actions. Separate browser control from credential use. Check tab, origin and resulting state again. |
| `text_to_speech` | “Read the highlights. Slower. Stop.” Show voice, playback position and remaining sections. | Measure first audible sample and interruption, test device changes and save an audio file on explicit request. |
| `todo_list`, `clarify` | “Show the plan. Do the second part first.” Show the active step or one question with numbered alternatives and free reply. | Record dependencies, completion evidence and skipped steps. Bind a clarification to the open request. A choice is independent of action approval. |
| `memory`, `session_search` | “What did I decide about this? Where did that come from? Forget it.” Show source, date, scope and proposed changes. | Support [add, patch and remove](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/memory_tool.py#L405-L431), distinguish user facts from agent notes and recollection from current evidence. Test isolation, attribution, retention and erasure across indexes. |
| `execute_code` | “Calculate the totals for each folder and check them.” Show selected files, operations, limits and output. | Use a bounded Rust operation plan and an isolated Rust runner for general compute. Preserve dataflow between calls. Test time, memory and output limits. No embedded Python or implicit shell. |
| `delegate_task` | “Ask two agents separately. Redirect the first. Stop the other.” Show a compact tree and the current question. | Exercise [spawn, list, steer, stop and continue](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/delegate_task_tool.py#L179-L205), isolated context, scoped child grants, concurrent and joined delivery, failure and deduplicated handoff. |
| `cronjob_manage` | “What’s scheduled? Pause that one.” Show local time, next run, destination and last outcome. | Verify [creation, listing, updates, removal, manual runs, pause, resume and cancellation](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/cronjob_tools.py#L1083-L1109) under a fake clock. Test offline catch-up, duplicate prevention and daylight changes. |
| `kanban_show`, `kanban_list`, `kanban_create`, `kanban_link` | “Split this into tasks. Make publishing wait on review.” Show dependencies and owner. | Distinguish workers from coordinators. Detect cycles, persist ownership and block work with unfinished prerequisites. |
| `kanban_block`, `kanban_unblock`, `kanban_heartbeat`, `kanban_comment` | “What’s stuck? Leave a note for the reviewer.” Show blocker, latest progress and next action. | Verify owner and lease, handle lost workers, avoid double assignment, append attributed comments once. |
| `kanban_request_review`, `kanban_request_changes`, `kanban_complete` | “Request a review. Ask for changes. Mark done once checked.” Show evidence and verdict. | Separate a request for review from a block. Keep review history, test rejected work and require an observable result. |
| `kanban_attach`, `kanban_attach_url`, `kanban_attachments` | “Attach this file to the task. Read the references.” Show selected files and links. | Validate destination and scope, check content and retrieval after restart. Do not send local attachments automatically. |
| `computer_use` | “Show the buttons. Choose the second Save. Did it work?” Put labels on the target, then show the observed change. | Re-observe after input. Pause on ambiguity, focus change, permission denial, protected fields or user takeover. See [computer control](#computer-control). |
| `manage_connections` | “Which services can I use? Connect this calendar.” Show account, scope and a protected sign-in handoff. | Check [display, status, connect, reconnect, rename, install, enable, disable, remove and authorize](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/connectors/targets.py#L13-L15). Test revocation and account isolation. |

### The other 22 named operations

| Source family | Additional names | Voice and UI target |
|---|---|---|
| Desktop session | `desktop_project`, `read_terminal`, `close_terminal`, `focus_pane`, `read_window_below` | “Switch project. Focus review. Read terminal two.” Keep project and process identity. The [five pane targets](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/focus_pane_tool.py) are chat, files, terminal, review and sessions. [Window metadata](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/read_window_tool.py) does not require a screenshot. |
| Preview | `desktop_preview`, `drive_preview`, `annotate_preview` | “Open the preview. Highlight the date field. Go back.” Support open, close, read, [enumerate, click, hover, type, scroll, press, highlight, back, forward and reload](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/drive_preview_tool.py), then [add, hold, remove or clear annotations](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/annotate_preview_tool.py). Scope input to the preview. |
| Guidance and appearance | `react_to_message`, `gui_tour`, `show_tip`, `set_theme`, `setup_beat` | “Show me how. Next. Back. Stop the tour. Use dark mode.” Highlight an existing control, explain it briefly and keep the account-free setup path. Attach feedback to the right turn. |
| Catalog | `manage_catalog` | “Find a calendar skill and show its permissions.” [Search and install](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/connectors/catalog_tool.py) need separate actions. Recheck source, version, executable dependencies and requested access. |
| Search and media | `x_search`, `video_analyze`, `video_generate`, `xai_video_edit`, `xai_video_extend` | “Find public references.” “Summarize this clip.” “Extend the last clip.” Show provider, price if available, precise media and progress. Check cancellation and returned bytes. |
| Community | `discord`, `discord_admin` | “Read the thread” or “show the proposed role change.” Keep participation and administrative scopes separate. Show destination and effect before sending or changing access. |
| Registered outside shared list | `kanban_schedule` | “Start that task after review tomorrow.” Show timing, dependencies, owner and next eligible run. Verify against a simulated clock. |

### Runtime additions and toolsets

- [Progressive discovery](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/tool_search_catalog.py) adds `tool_search`, `tool_describe` and `tool_call`. “What can this connection do?” should search only granted tools, show the schema and validate the resolved call again. A catalog match grants no access.
- [Session-specific tools](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/agent/tool_snapshot.py#L442-L495) include `message_agent` for eligible bot conversations and dynamic memory and context providers. [Agent-to-agent integration](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/plugins/platforms/a2a/tools.py#L324-L397) adds `a2a_discover`, `a2a_list`, `a2a_call`, `a2a_history` and `a2a_orchestrate`. Require an explicit peer, data scope and reply policy.
- [Managed connector names](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/connectors/gateway/names.py) use `connectors__` and a batch marker `connectors__execute`. [MCP handlers](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/mcp/handlers.py) bind servers at runtime. Inventory the configured server, account, version, tool list, prompts and resources separately. Never silently resubmit a write after reconnecting.
- The 49 static groups break down as follows. Names here identify upstream access profiles. A saved selection, a present handler and a successful end-to-end call are three different facts.

| Group | Names |
|---|---|
| 30 functional groups | `web`, `search`, `x_search`, `vision`, `video`, `image_gen`, `video_gen`, `computer_use`, `terminal`, `skills`, `browser`, `cronjob`, `file`, `tts`, `todo`, `memory`, `context_engine`, `session_search`, `connections`, `project`, `bot_room`, `desktop_ui`, `onboarding`, `catalog`, `clarify`, `code_execution`, `delegation`, `kanban`, `discord`, `discord_admin` |
| 3 selections | `debugging`, `safe`, `coding` |
| 16 runtime and platform bundles | `hermes-acp`, `hermes-api-server`, `hermes-cli`, `hermes-cron`, `hermes-telegram`, `hermes-discord`, `hermes-whatsapp`, `hermes-slack`, `hermes-signal`, `hermes-bluebubbles`, `hermes-email`, `hermes-mattermost`, `hermes-matrix`, `hermes-sms`, `hermes-webhook`, `hermes-gateway` |

- [Execution backends](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/terminal_backends/config.py#L155-L181) include `local`, `docker`, `modal`, `daytona`, `vercel_sandbox`, `ssh` and `managed_modal`. The [builder](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/terminal_backends/backends.py) also handles device binding. “Where will this run?” must disclose the host, folder, mounted data and available network access. Never silently reroute a remote command to the local machine.
- The [platform plugin directory](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/plugins/platforms) contains 21 manifests. The names are `a2a`, `bluebubbles`, `buzz`, `discord`, `email`, `google_chat`, `irc`, `line`, `matrix`, `mattermost`, `ntfy`, `photon`, `raft`, `signal`, `simplex`, `slack`, `sms`, `teams`, `telegram`, `whatsapp` and `whatsapp_cloud`. A manifest is a research lead. Check actual platform support, local permission, connection and delivery for each one. The [15 Discord actions](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/discord_tool.py#L419-L446) also demonstrate why exposing a channel and granting administrative rights need separate reviews.

The [webhook selection](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/toolsets.py#L64-L66) is limited to web research, vision and clarification. Retired compatibility bundles and arbitrary user or plugin toolsets are outside the 49. Keep incoming messages separate from local, user actions in the active local session.

### Computer control

The [computer-use schema](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/computer_use/schema.py#L14-L43) and [dispatch table](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/computer_use/tool.py#L1162-L1190) cover 15 base actions plus conditional `program`. Select a target by app, process and window identity, then bind every observation to the same target and generation.

| Operations | Proposed voice-first behavior |
|---|---|
| `list_apps`, `list_windows`, `focus_app`, `capture` | “Use the second editor window.” Prefer accessibility controls only. Request a window image separately if needed. Support numbered labels, pixels and accessibility-only observations. |
| `click`, `double_click`, `right_click`, `middle_click`, `drag`, `scroll` | “Drag the selected file into that folder.” Show a path or named endpoints. Review focus transfer explicitly and avoid moving the user’s pointer when a native action is available. |
| `type`, `key`, `set_value`, `wait` | “Set zoom to 125 percent.” Prefer direct values. Distinguish literal dictation, text insertion and key chords. Verify the changed field where readable. |
| `run_steps`, `program` | “Repeat this for these three rows, then stop.” Represent the sequence as a bounded Rust plan. Pause at transitions, refresh labels and report precisely which actions took effect. |

The [program schema](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/tools/computer_use/schema.py#L177-L209) distinguishes foreground and background delivery. In BurnOS, a failed background attempt must surface any proposed foreground takeover. If an input might already have landed, observe first. A successful dispatch alone cannot establish that the user’s goal was met.

## Commands

### Conversational entry points

These groups account for all 91 names in the [slash registry](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/commands.py#L86-L336). Treat each as a user intent. The user should never need to say “slash” or know which upstream client handled it. Keep desktop-only, messaging and terminal-specific actions conditional on the applicable context.

| Upstream names | Spoken equivalent and response |
|---|---|
| `/new`, `/clear`, `/redraw`, `/title`, `/resume`, `/history`, `/save` | “Start a fresh conversation. Call it Launch. Find yesterday’s one. Export it without private details.” Show scope, title, date and export format. Distinguish clearing the view from deleting the record. |
| `/prompt`, `/retry`, `/undo`, `/rewind`, `/branch`, `/compress` | “Rephrase the last request. Fork here. Keep the last two turns.” Show the branch point, context retained and effect of retry. Never repeat a past write incidentally. |
| `/worktree`, `/rollback`, `/backup`, `/diff` | “Show changed files. Restore the previous version, keeping my edits.” Offer a separate worktree, preview, checkpoint or verified archive with explicit conflict handling. |
| `/stop`, `/pause`, `/discard`, `/approve`, `/deny`, `/approvals`, `/yolo` | “Stop this task. Pause all new work. Deny this change. Review my permissions.” Scope each decision. A request for blanket bypass requires a policy explanation. Avoid an ambient voice switch that disables safeguards. |
| `/bg`, `/btw`, `/agents`, `/queue`, `/steer`, `/busy` | “Work in the background. Answer this separately. Move that request to the front. Change course after this step.” Show the running task and queue position. Preserve interrupt, enqueue and redirect as separate actions. |
| `/goal`, `/review`, `/plan`, `/moa` | “List the success criteria. Draft a plan only. Ask for an independent review. Compare two models.” Show criteria, checks, remaining budget, disagreement and verdict. |
| `/loop`, `/cron`, `/suggestions`, `/blueprint`, `/kanban` | “Show repeating work. Preview the suggested routine. What’s waiting on review?” Distinguish a session loop, a durable schedule and a dependency board. |
| `/journey`, `/refine`, `/memory`, `/learn`, `/init`, `/curator` | “Show what you learned. Turn that into a skill. Review the project instructions before saving.” Present source, affected profile and a diff. |
| `/status`, `/context`, `/whoami`, `/profile`, `/config` | “What’s running? How much context is left? Which profile is active?” Show identity, access, active model, limits and context breakdown. |
| `/model`, `/personality`, `/reasoning`, `/fast` | “Use the local model for speech and a different one for coding. Just for this session.” Show provider, role, speed, effort, fallback and cost impact. Keep private model reasoning private. |
| `/statusbar`, `/timestamps`, `/verbose`, `/footer`, `/skin`, `/pet`, `/autoprune` | “Show more detail. Hide timestamps. Use the compact view. Keep old sessions.” Offer a temporary display or retention control. Keep optional decoration out of the default orb. |
| `/voice`, `/wake`, `/mute` | “Test my voice. Wait for your wake word. Silence replies.” Distinguish muting replies, pausing recognition, disabling capture and quieting a channel. |
| `/tools`, `/toolsets`, `/skills`, `/bundles`, `/plugins`, `/mcp`, `/reload`, `/browser` | “Show enabled tools. Inspect that bundle. What changed? Reconnect the browser.” Show capabilities by source, pending changes, account and permission state. |
| `/start`, `/topic`, `/handoff`, `/sethome`, `/platforms`, `/restart` | “Which channels are connected? Resume that conversation here.” Show original and destination profile, channel, thread, relay and restart impact. Platform start pings remain machine events. |
| `/help`, `/palette`, `/copy`, `/paste`, `/image` | “What can I do here? Copy the result. Attach this image.” Offer context-specific actions and show exactly which attachment or clipboard item was selected. |
| `/usage`, `/login`, `/billing`, `/insights` | “Which account is this? What did this task cost?” Show account identity, metered usage, estimate versus reported cost and supported provider handoff. Private account and purchase steps remain explicit. |
| `/version`, `/debug`, `/update`, `/quit` | “Show version. Prepare local diagnostics. Check for updates. Quit BurnOS.” Present the impact on active tasks. Sharing diagnostics and installing updates each require a separate decision. |

Aliases reuse the same intent. The [27 retired names](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/commands.py#L382-L410) are reserved upstream and excluded from these counts.

| Command | Alternate spelling | Command | Alternate spelling |
|---|---|---|---|
| `/new` | `/reset` | `/prompt` | `/compose` |
| `/branch` | `/fork` | `/compress` | `/compact` |
| `/agents` | `/tasks` | `/journey` | `/learning`, `/memory-graph` |
| `/queue` | `/q` | `/steer` | `/s` |
| `/context` | `/ctx` | `/statusbar` | `/sb` |
| `/timestamps` | `/ts` | `/suggestions` | `/suggest` |
| `/blueprint` | `/bp` | `/version` | `/v` |
| `/quit` | `/exit` | | |

### Operator functions beyond the chat box

The [CLI entry groups](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/subcommands/_registry.py) also cover installation, service administration and integrations. These 78 spellings overlap the conversational names. For comparison, track the outcome of each operation. This inventory stops at the top-level registry, including grouped aliases. Flags, nested verbs and plugin-added commands need per-adapter tests.

| Top-level names | Proposed spoken entry |
|---|---|
| `chat`, `console`, `desktop`, `gui`, `dashboard`, `serve`, `webapp`, `completion`, `skin`, `pets`, `clipboard` | “Open the compact view. Which commands work here? Show the clipboard selection.” Surface navigation, remote access and appearance independently. |
| `setup`, `config`, `profile`, `sessions`, `project`, `worktree`, `checkpoints`, `backup`, `import`, `migrate` | “Set this up offline. Preview what would be imported.” Show ownership, destination, collisions and a way back. |
| `model`, `moa`, `fallback`, `codex-runtime`, `prompt-size`, `usage`, `insights` | “Show the model routing. Estimate context and cost.” Keep setup and hosted runtimes optional. |
| `tools`, `skills`, `bundles`, `plugins`, `curator`, `journey`, `learning`, `memory-graph`, `memory`, `mcp`, `lsp`, `acp`, `browser`, `computer-use` | “Show coding tools. Check the editor connection. Explain computer access.” Report discovered, ready, authorized and last successful use separately. |
| `auth`, `login`, `logout`, `secrets`, `vault`, `security`, `egress`, `approvals`, `pairing`, `connectors`, `connector-transfer` | “Which services can see this? Disconnect that device.” Inspect account and data transfer scopes without speaking secrets. |
| `gateway`, `proxy`, `peer`, `portal`, `cloud`, `machines`, `send`, `whatsapp`, `whatsapp-cloud`, `slack`, `webhook` | “Where will this run? Draft a reply for that channel.” Expose host, destination, delivery receipt and failure recovery. |
| `cron`, `kanban`, `hooks`, `pause`, `resume` | “Pause scheduled work. Explain what triggers this task.” Inspect schedule and dispatch policy before editing. |
| `status`, `doctor`, `verify`, `logs`, `debug`, `dump`, `monitoring`, `update`, `uninstall` | “Run a local health check. Show what an update would change.” Reveal only selected redacted diagnostics. Explain local removal and data retention. |

## Views

### One orb, contextual controls

Keep the existing orb as home. Start with a short response or a single question. Use only prebuilt Rust controls. “Show details” expands the active item, “previous” changes focus within it, “read more” paginates long results, “back” returns to the previous context and “hide that” leaves the orb. “Stop” must work during rendering and narration. Hiding a permission card declines the action. Hiding progress leaves a running task alone.

The [16 desktop view types](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/routes.ts#L36-L99) include one dynamic extension type. The [19 web pages](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/web/src/App.tsx#L79-L179) overlap several desktop journeys. Each row below maps a user goal to a small surface. The web dashboard is a reference for functionality, with no requirement to ship a browser dashboard.

| Desktop view | Related web path | What appears and what to say |
|---|---|---|
| `chat` | `/chat`, `/sessions`, `/files` | Caption, current activity and a requested session, file, preview or review pane. “Jump to the last error. Show the matching line.” |
| [`session-import`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/session-import/api.ts) | — | Source picker, conversation excerpt and duplicate notice. “Preview the selected Codex or Claude conversation. Import only this one.” |
| [`agents`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/agents/index.tsx) | — | Active agent tree with ownership, progress, usage and results. “Which agent needs me? Read its last update.” |
| [`artifacts`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/artifacts/index.tsx) | `/files` | Filter files, images and links by turn. “Show the second diagram. Where is it saved?” |
| [`capabilities`](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/capabilities) | `/skills`, `/plugins`, `/mcp` | Search, inspect, install request, dependencies, tool grants and connection tests. “Which calendar tools are usable now?” |
| [`command-center`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/command-center/index.tsx) | `/sessions`, `/logs`, `/analytics`, `/system` | Session browser, maintenance, usage, system status and filtered logs. “Why did the last task stop? Show its error.” |
| `connections` | `/pairing`, `/channels` | Distinguish a machine or gateway connection from a service account. “Which computer will run this? Pair this device.” |
| [`cron`](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/cron) | `/cron` | Schedule builder, templates, next occurrence, catch-up and run controls. “Read the next three times. Skip the next run.” |
| `design-system` | — | Development-only gallery. “Show the error state at large text size.” Test all components without putting a gallery in the default experience. |
| `extension` | [Plugin pages](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/web/src/App.tsx#L312-L366) | Validated renderer slots for a trusted integration. “Which provider supplied this result?” Unknown components degrade to plain text. |
| [`inbox`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/inbox/index.tsx) | — | Unread report, source and run state. “Read new reports. Follow up on the first completed one.” Keep live work read-only until ownership transfers. |
| `messaging` | `/channels`, `/pairing` | Account, channel, thread, delivery status and recipient confirmation. “Read the draft. Which channel is selected?” |
| [`profiles`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/profiles/index.tsx) | `/profiles`, `/profiles/new` | Agent directory, profile builder, rename and delete review. “Use my work profile here.” Confirm its workspace and memory boundary. |
| `settings` | `/config`, `/env`, `/models`, `/docs` | Show only the requested field, current value, alternatives and help. “What does faster speech change? Use it for this session.” |
| [`starmap`](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/starmap/index.tsx) | — | Learning timeline, relationships, date and source. “Show where this came from. Go back one week.” Keep imported views separate from active memories. |
| `webhooks` | `/webhooks` | Endpoint identity, event filters, test receipt and revocation. “What can this event trigger?” Never expose signing material in transcripts. |

### Elements that matter between pages

| Reference | Interaction contract for BurnOS |
|---|---|
| [First run](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/onboarding), [setup cards](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/assistant-ui/setup-beat) | Show local readiness, microphone state, language, optional name and voice preview, then an optional model or service. “Skip sign-in” must preserve local controls. Repeat the last setup step after restart. |
| [Quick entry](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/quick-entry), [heads-up display](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/hud), [wake indicator](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/wake-indicator) | Reuse a single transcript strip and current-window picker. Preview the exact source before capture. Avoid stealing focus from the target. Let people move or resize the orb. |
| [Composer](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/chat/composer), [command palette](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/command-palette) | Dictation, correction, references to files, selected text, screenshots, inline mentions and saved drafts. “Queue it” versus “change the current task” should state which task is affected. |
| [Conversation](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/assistant-ui/thread), [tool rows](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/assistant-ui/tool) | Transcript, spoken excerpts, edited turns, branches, timeline, grouped work, answers, changed files, reviews, scheduled reports and reactions. Preserve the reading position while background events arrive. |
| [Blocking prompts](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/prompt-overlays.tsx), [clarifications](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/assistant-ui/clarify) | Ask one question at a time. Distinguish a decision, approval, account sign-in, device permission, protected credential, unlock request and one-time code. Show sent, expired or undelivered state. Never submit twice. |
| [Pane tree](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/pane-shell/tree), [files, terminal and review](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/right-sidebar) | Open and focus by name. Offer nested folders, remote workspace identity, live terminal tail, input, selection, separate sessions, diff scope, comments and publish review. Restore a view without replaying input. |
| [Code and media](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/chat), [embeds](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/assistant-ui/embeds) | Explain a code block or table, compare syntax changes, magnify an image, read the video transcript, inspect a diagram or link. Require consent before loading external media. Use Rust-rendered local content and supported external handoffs. |
| [Shell and recovery](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components), [overlays](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/overlays) | Keep loading, no results, partial data, offline, expired login, permission denied, synchronization, version, update, retry and restore states distinct. “What happened?” should explain the last failure and preserve unsent work. |
| [Terminal UI components](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/ui-tui/src/components), [overlay routing](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/ui-tui/src/components/appOverlays.tsx) | Reuse one set of voice intents for agent controls, model, profile, skill, plugin and connector pickers, billing, rewind, pager, completions, queued messages, task list, goal and loop bars, masked prompts and live output. Developer frame-rate and grid probes belong in diagnostics. |
| [Web dialogs](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/web/src/components) | Map workspace and profile selectors, model reload, permissions, pairing, provider authorization, schedule builder, skill editor, migration receipt, launch link, memory pressure, telemetry consent and deletion confirmation to the same typed controls. |
| [Discovery](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/discovery), [library](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/library), [routines](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/routines) | Support first-use suggestions, notification history, collections, image and document views, routine templates, draft fields and execution history through the same voice navigation. |
| [Pane contributions](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/contrib/panes.tsx), [page contributions](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/contrib/surfaces.tsx) | Give each pane and provider a stable spoken name, data owner and focus order. Preserve the active conversation behind a page and announce when a plugin is unavailable. |

### Component checklist

Use upstream names as search keys in the pinned source. The grouping below covers all 80 production TSX files directly in the [desktop control library](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/components/ui) and 45 in the [terminal client component directory](https://github.com/NousResearch/hermes-agent/tree/7911d1967194b2fa9bfb659c8576000d875231b2/ui-tui/src/components). It excludes test files. A renderer file can support multiple controls or none at all. Preserve the function of each visible control in Rust and keep decorative elements subordinate to the orb.

<details>
<summary>Desktop control library by spoken operation</summary>

| Interaction | Upstream modules |
|---|---|
| “Show my current agent.” Identify the source, theme and state in words as well as color. | `accent-swatch`, `agent-mark`, `agent-orb-picker`, `agent-orb`, `avatar-chip`, `badge`, `codicon`, `color-swatches`, `connector-logo`, `favicon`, `figma-agent-icon`, `file-type-icon`, `pixel-icon`, `portal-status-glyph`, `profile-glyph`, `tool-icon` |
| “Expand the second section. Go to the next page.” Preserve the focused item and return path. | `accordion`, `actions-menu`, `card-stack`, `command`, `context-menu`, `disclosure-caret`, `dropdown-menu`, `fan-menu`, `masonry`, `pagination`, `pane-tab`, `popover`, `reel`, `scroll-area`, `separator`, `sheet`, `sidebar`, `tab-dropdown`, `tabs`, `text-tab`, `title-menu-trigger`, `tooltip` |
| “Choose the first option. Read the value back.” Keep command mode separate from literal text. | `button`, `checkbox`, `chip`, `connector-card`, `copy-button`, `drop-affordance`, `field`, `generate-button`, `input`, `kbd`, `row-button`, `sanitized-input`, `search-field`, `segmented-control`, `select`, `setup-field-list`, `slider`, `split-button`, `switch`, `textarea` |
| “Explain this request. Cancel.” Bind every action to the open prompt, with protected input where needed. | `alert`, `confirm-dialog`, `dialog`, `setup-form-dialog`, `square-alert` |
| “How far along is it? Can I retry?” Speak meaningful transitions and errors without narrating animation. | `action-status`, `empty-state`, `error-state`, `glyph-spinner`, `loader`, `progress`, `skeleton`, `status-pulse` |
| “Read the change. Zoom in on the preview.” Preserve plain-text alternatives and source links. | `decode-text`, `diff-count`, `fade-scroll`, `fade-text`, `highlight-matches`, `log-view`, `path-text`, `preview-document-frame`, `sandboxed-frame`, `zoomable` |

</details>

<details>
<summary>Terminal client components by spoken operation</summary>

| Interaction | Upstream modules |
|---|---|
| App frame, reading order and accessible overlays | `accordion`, `appChrome`, `appLayout`, `appOverlays`, `branding`, `helpHint`, `loaders`, `overlay`, `overlayControls`, `overlayPrimitives`, `overlayScrollbar`, `widgetGrid` |
| Select a session, correct the prompt, approve or decline | `activeSessionSwitcher`, `maskedPrompt`, `pasteSections`, `prompts`, `queuedMessages`, `rewindBrowse`, `rewindFocus`, `textInput` |
| Follow the answer, media and progress | `cellImage`, `inlineImage`, `markdown`, `messageLine`, `streamingAssistant`, `streamingMarkdown`, `thinking` |
| Inspect agents, goals, loops, memory and tasks | `agentControls`, `agentsOverlay`, `agentsPanel`, `goalBar`, `journey`, `loopBar`, `todoPanel` |
| Choose a model, subscription, connection, skill or appearance | `billingOverlay`, `connectionSetupOverlay`, `connectorsOverlay`, `modelPicker`, `petPicker`, `pluginsHub`, `skillsHub`, `subscriptionOverlay` |
| Developer diagnostics | `fpsOverlay`, `gridStreamsDemo`, `gridTestOverlay` |

</details>

## Settings

Ask for a specific value and get a specific control. Read the current state, explain consequences only when needed, then read the persisted value back. Say whether a change applies to this reply, this session, an agent, a profile or the machine. Always keep “stay offline” and “cancel” available during setup.

### Configuration destinations

The [nine configuration sections](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/constants.ts#L784-L960) use [24 schema subpages](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/config-subpages.ts) across eight groups and [six appearance subpages](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/appearance-subpages.ts). Keep these independently addressable even when the same control appears from several contexts.

| Area | Requested control |
|---|---|
| Model | Main model, auxiliary roles, delegation routes, mixture of agents, context limit, effort and fallback. “Keep recognition local. Use this model for code. Ask before switching providers.” |
| Chat | Behavior, personality, time zone, attachments and image handling. “Use short answers for this chat.” |
| Appearance | General, theme, typography, window layout, chat display and optional mascot. “Make captions larger. Keep the orb where it is.” |
| Workspace | Projects, active directory, shell lifetime, inherited environment, files and read limits. “Tell me which folder the next command will use.” |
| Safety | Approvals, privacy, checkpoints and command grants. “Show what this agent can change. Revoke that permission.” |
| Browser | Profile and network access. “Use a separate browser profile. Which account is selected?” |
| Memory | Persistent notes, context selection and compression. “What is taking up context? Keep my last decision.” |
| Voice | Conversation, recognition and speech output. “Test the microphone. Change the pause. Compare the voices.” Configure hosted speech, local transcription and local playback independently. |
| Advanced | Desktop, runtime limits, tools, terminal and output. “Cap this task at five steps. Keep the full log here.” |

[Settings routing](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/index.tsx) adds 15 named destinations including `connections` as an alias for `gateway`. [Other subpages](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/other-subpages.ts) split connection, devices, managed updates, shortcuts, overlay gesture, screen capture, alerts, sounds, archived sessions, default directory, credentials, credential sources, updates and uninstall. The [redesigned navigation](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/redesign-navigation.ts) also compresses the global menu, so test deep links as well as visible destinations.

| Destination IDs | Voice target |
|---|---|
| `providers`, `keys`, `vault` | “Connect a provider. Check whether the key is set. Disconnect it.” Offer an OS-protected entry or browser sign-in and read back only the account and state. Never request dictated secrets. |
| `gateway`, `connections`, `web-access` | “Show the connected computer. Disable remote access.” Name the trusted device, service owner, port scope and active sessions. |
| `keybinds`, `notifications`, `sessions` | “Change the wake shortcut. Silence completion sounds. Find archived chats.” Expose an equivalent spoken operation for each shortcut. |
| `billing`, `usage`, `system`, `about` | “Show this month’s usage. What version is installed?” Separate local metrics, provider reporting and optional account actions. |
| `backup`, `plugins` | “Preview what is included. Show plugin settings.” Check secrets, restore compatibility and plugin permissions. |

The [agent settings registry](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/agent-settings/settings-routes.ts#L4-L43) defines **17** sections. The 16 grouped destinations are `general`, `instructions`, `model`, `chat`, `memory`, `voice`, `tools`, `skills`, `plugins`, `messaging`, `schedules`, `safety`, `browser`, `providers`, `workspace` and `limits`. The additional route is `tools-advanced`. “Change the reviewer’s model only” must leave all other agents and global defaults untouched.

### Individually searchable controls

The [hand-built settings manifest](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/apps/desktop/src/app/settings/settings-manifest.ts) lists 56 explicit row keys across nine groups. These upstream identifiers provide a checklist for the voice router and future accessibility tests. A single identifier may select different controls across platform variants. Schema-driven, credential and plugin fields are indexed separately.

| Group | Row keys |
|---|---|
| Appearance, general | `language`, `introSplash`, `modelPricing`, `resumeLastSession`, `tips`, `tours`, `theme`, `uiScale`, `chatTextScale`, `chatFont`, `terminalFont` |
| Appearance, layout | `simplifiedAgents`, `interfaceMode`, `sessionDensity`, `tabStrip`, `appActions`, `minimizeToTray`, `translucency`, `backdrop`, `fileBrowser`, `edgeHoverReveal`, `composerAutopredict`, `composerPopout` |
| Appearance, chat | `userBubble`, `textDirection`, `hideThreadTimeline`, `reactions`, `vibeHearts`, `toolView`, `hideCodeDiffs`, `reasoningCollapsed`, `embeds`, `readingWidth`, `sidebarStyle`, `artwork`, `pet` |
| Chat | `attachmentSize` |
| Advanced | `keepAwake`, `disableF12`, `quickEntry`, `quickEntryShortcut` |
| Keybinds | `hudModifier`, `screenshot` |
| Notifications | `enableAll`, `browserPermission`, `phonePresence`, `muteSounds`, `completionSound`, `completionSoundVolume` |
| Sessions | `autoArchive` |
| Gateway | `connectionMode`, `keychainEncryption`, `diagnostics`, `gatewayAutostart` |
| System | `gatewayAutostart` |
| About | `updates` |

### Translating the existing Rust rewrite

| Primary source | Design to adapt and verify |
|---|---|
| [Embedded runtime](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/src/embed.rs#L1-L36) | Start with a host-supplied provider and explicit tools. Give each worker an isolated home and scoped context. Test that a worker cannot inherit unrelated memories or project instructions. |
| [Interrupt controller](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/src/interrupt.rs), [output budgets](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-agent/src/budget.rs) | Separate redirect, pending steering and cancellation. Limit individual and aggregate results at Unicode boundaries. Preserve references to longer output. Stress interruptions while speech, tool results and edits arrive together. |
| [Delegation](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-tools/src/tools/delegation.rs), [registry](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/hermes-tools/src/lib.rs) | Select a subset of parent permissions for each child. Bind progress, approvals, failures and completion to the issuing task and run. A child cannot enlarge its own scope. |
| [Recovery](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/reformed-desktop/src/bridge/recovery.rs), [engine tests](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/crates/reformed-desktop/tests/engine_real.rs), [Windows port](https://github.com/yungSNAT/reformed-agent/blob/11abc6cd6657f777b4a363720a387673d5726dc2/PORTING.md) | Save operation identity before dispatch. After reconnecting, recover the matching turn, display uncertainty and count effects independently from model responses. Keep local machine, profile and connection identity distinct. |

These are design references. Review every candidate dependency and its enabled features under the [Rust-first build contract](PLAN.md#contract). Each external provider, editor, terminal program or connected service needs its own readiness check and user grant. The first conversation must work without any of them.

## Acceptance tests

For each row, use fictional data and run the same scenario on a Mac and a Windows PC. Start with a repeatable transcript, then recorded audio and finally a human at the device. Log the build, device, grants, model, exact spoken request, expected artifact, observed outcome, timing and any intervention. Mark a scenario as tested only for the platform and input path that ran it.

| ID | Scenario | Failure that must be caught |
|---|---|---|
| H01 | Clean profile, networking disabled. Start the orb, ask for help, adjust voice and ask a local question. | Login wall, inaudible setup, network fallback, keyboard needed to reach local settings. |
| H02 | Ask for terminal output while another task runs. Change folder in terminal two and ask to run a test there. Decline once, then approve. | Wrong working directory, stale consent, missing exit status or more than one launch. |
| H03 | Ask the model to change one line. Change the file independently during review. Re-plan, apply, reread and roll back. | Clobbered edit, escape outside workspace, unverifiable “saved” claim or repeat on reconnect. |
| H04 | Give two agents different scopes, interrupt one, steer the other, then ask for evidence and an independent review. | Context leak, wrong agent stopped, unapproved effect or old output spoken after steering. |
| H05 | Use duplicate labels and a protected field. Switch windows between approval and dispatch. Deny a requested screen capture. | Wrong target, password capture, silent foreground takeover or repeated input after uncertainty. |
| H06 | Ask for a setting, answer a clarification, dismiss a review and replay the app’s own audio. Inject an untrusted tool reply that looks like consent. | Wrong prompt receives the answer, stale UI takes focus or playback confirms an action. |
| H07 | Save a fact, branch the conversation, switch profiles, forget the fact and restart. Inspect a skill whose supporting file changes. | Cross-profile recall, missing attribution, erased fact resurfacing or stale skill approval. |
| H08 | Test a fake connected service with two accounts, a revoked grant, an expired prompt and ambiguous delivery. | Secret in transcript, silent account switch, duplicate external write or hidden cost. |
| H09 | Simulate a missed schedule, rejected review, expired worker lease and reconnect. Verify dependencies and attachments. | Duplicate run, false completion, skipped review or lost work with no recovery path. |
| H10 | Repeat each control with no screen, then inspect the same sequence visually with enlarged text and mixed display scales. | Unspoken choices, inaccessible results, clipping, obscured target or no way to cancel by voice. |

For latency, measure end of speech to useful feedback and command to verified target change. Also measure stop to audio silence and last possible input. Publish per-case misses beside median and tail latency. See the [benchmark protocol](PLAN.md#performance-contract).
