# Work in a project by voice

Say **“Browse Documents”** to see folders above the orb. Say **“Open folder one”** to look inside or **“Use folder one”** to review that folder. BurnOS reads the proposed location. Check the path, then repeat the two colors after “Confirm” or say “Cancel”. You can also say **“Use this folder”** while browsing.

<p align="center"><img src="../assets/projects.png" width="390" alt="Three sample folders in Documents above the BurnOS voice orb"></p>

## Find a folder

| Say | What happens |
|---|---|
| “Show project” · “Show project path” | Hear the active folder, see task counts or check the full path. |
| “Browse Home” · “Browse Desktop” · “Browse Downloads” | Start from the corresponding location on this computer. The OS may ask for access. |
| “Show project folders” | Browse inside the current workspace. |
| “More folders” · “Previous folders” · “Go up one folder” | Read the next or previous four names or go up one level within the starting location. |
| “Filter folders for demo” · “Clear folder filter” | Match part of a name at the current level. Spacing and punctuation can differ. |
| “Recent projects” · “Use project one” | Review a previously selected folder. “Use project Demo” also works for a unique recent name. |
| “Use private workspace” | Return to the app’s private folder after review. |
| “Recent projects” · “Forget project one” | Review the removal of an inactive entry and its local task and terminal history. Project files stay in place. |

Try **“Start an agent to count the files”** and then **“Open a terminal”** and **“List files”**. After switching away and back, “Read task one” still refers to the same result. Numbers are unique across the profile. The [task board](TASKS.md), [terminals](TERMINAL.md), unfinished tasks and working directories belong to the selected folder. An edit preview, approval or undo cannot be carried to another folder. Stop live tasks or let them finish before switching.

## What stays shared

[Conversations and Mnemosyne](MEMORY.md), preferences, model choices and saved skills follow the speaker. BurnOS does not import the contents of a project into memory on selection. If you already have a saved skill, review its instructions against the new project before running it. Say “New conversation” for a fresh chat window. Use separate profiles for a stronger separation between clients or people.

The profile saves paths, filesystem identities and local results for up to eight projects plus the private workspace. The 100-task limit applies across folders. “Clear history” reviews removal of local history and inactive project entries across the entire profile. It leaves Mnemosyne, project files and the current folder alone. By default the next launch starts in the private workspace. An explicit `BURNOS_WORKSPACE` launch override still selects a project. Older builds did not label past tasks by folder. Existing unlabelled jobs stay with the private workspace on upgrade.

## Access and limits

- Browsing lists names at one level on a worker. It examines at most 4,096 entries and shows up to 400 matching folders. A partial list is labelled. Hidden and special names, links, Windows reparse points and app data are filtered. Some folders are unavailable because of system permissions. Windows requires a local drive and file identity support.
- Numbers belong to the current page for 90 seconds. The app keeps open handles for the visible choices and rechecks directory identity on selection, confirmation and tool use. A model cannot choose a new root.
- Use trusted folders. These identity checks reduce mistakes when paths change. They do not isolate a malicious directory, protect every simultaneous filesystem change or sandbox a program. **Approved Cargo or Git operations can run project code with your account’s permissions.** Review each command.

## Implementation and checks

[Folder selection](../../src/harness/projects.rs), [enumeration](../../src/harness/projects/browse.rs), [native directory identity](../../src/platform/folders.rs) and [history switching](../../src/store/projects.rs) are Rust. The [project tests](../../tests/projects.rs) use temporary folders. They cover replacement of an approved path, cancellation, paging, project changes, reopening the app and removal without touching project files. Unit tests cover expiry, process cleanup, a failed profile save and capacity. The voice rehearsal uses Kokoro, Silero and Parakeet. Physical microphone and Windows checks remain separate.

Design references include [Hermes project selection](https://github.com/NousResearch/hermes-agent/blob/7911d1967194b2fa9bfb659c8576000d875231b2/hermes_cli/projects_cmd.py#L29-L55), [Codex project trust](https://github.com/openai/codex/blob/c97bbfb31ff9580524d3d2f6441fe7e51f94825f/codex-rs/config/src/project_trust.rs), [dirs-sys](https://github.com/dirs-dev/dirs-sys-rs/blob/8bcd4aa2c35990d57a2cff2953793525fc42709c/src/lib.rs#L150-L178), [same-file](https://github.com/BurntSushi/same-file/blob/01cad2988f17b0c0e133355f80cc62ebdf59c5c8/src/win.rs) and [cap-std](https://github.com/bytecodealliance/cap-std/blob/21eea9c475958918928160f51a979eab935ec53d/cap-primitives/src/fs/open_dir.rs). BurnOS keeps folder selection in the voice interface and reuses its existing Rust platform bindings.
