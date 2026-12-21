# Choose a desktop control by voice

Focus a window in another app. Say **“Show controls.”** BurnOS reads up to four names aloud and displays the same numbered choices above the orb. Say **“Click control two.”** Check the control, its occurrence and the destination in the review. Say the two-color confirmation as prompted or say **“Cancel.”**

<img src="../assets/desktop-controls.png" width="390" alt="BurnOS showing the first four of nine calendar controls above the voice orb">

| Say | What happens |
|---|---|
| “What can I click?” | Get the first page of controls in the front window. |
| “Find controls for apply” | Narrow the list to names containing the requested words. Numbers refer to this filtered list. |
| “Click Apply” | Review the exact name. If two names match, choose from a fresh list. Neither is pressed yet. |
| “More controls” · “Read more” · “Previous page” · “Repeat that” | Navigate without scanning another window. |
| “Click control five” | Choose a number shown on the current page. A new confirmation follows. |
| “Type Orbit café” | Review the literal text and field’s window. “Read more” reaches the end of a long review. |
| “Read the screen” | Hear the app’s accessible control names. This is a limited description of the front window. |

On macOS, allow BurnOS under System Settings → Privacy & Security → Accessibility if you want desktop actions. Windows uses UI Automation in the current interactive session. Apps may omit controls, run at a different privilege level or expose an incomplete tree. The orb cannot distinguish every element on a canvas or in an inaccessible web page.

## Boundaries

- The current list lasts 45 seconds. A different foreground target, a new list or another successful request invalidates it. Paging preserves the original discovery order. An index from a search maps back to a native reference, including when two titles are identical. A control name never becomes an instruction.
- A number initiates a single review, with a 30-second confirmation window. After approval BurnOS checks focus, the original window, the complete control order and native identities again. A changed or missing control stops the click. If the app cannot confirm an action, inspect it before asking again. BurnOS sends no automatic retry.
- A focused protected field blocks discovery and typing. The Mac reads a selected range in UTF-16 units and checks it again at dispatch. It requires the expected caret position after insertion. The Windows native edit path verifies its selection and replacement. A narrow Windows ValuePattern fallback requires a verified empty editor. Neither path uses the clipboard. Continuous dictation is a separate explicitly started mode.
- These voice requests stay local. They can display and speak private titles or labels near other people. The list and direct typing request stay out of normal chat history and Mnemosyne. A model can separately propose a named desktop action for review. It cannot choose an index from this voice list.
- Scroll, tab navigation and zoom commands act on the verified front target without a separate approval. Key presses, one-shot typing and clicks use a review. A submitted OS action does not establish that a form finished saving or a remote operation succeeded.

## Verification

```sh
cargo test --locked --test controls
BURNOS_MODELS=./models cargo test --locked --release --test controls -- --include-ignored --test-threads=1
cargo run --locked --bin burnos -- test-local-controls
```

The last command is a Mac debug build check. It opens a temporary native window belonging to the test process. The [fixture](../../src/platform/ax/fixture.rs) discovers two enabled Apply switches, a disabled switch and other buttons through AppKit. It checks the chosen switch’s actual state, hides a candidate by disabling it, changes the first responder to a secure input, changes a selection and verifies Unicode replacement. No Accessibility prompt or outside app is needed. This check passed on Apple silicon, including the case where the native press acknowledgment was false despite a state change.

The [synthetic speech exercise](../../tests/controls.rs) drove the production speech detector, recognizer and review logic against a disposable desktop provider on Mac. It selected the second Apply even when the recognizer transcribed “two” as “too”, and rejected a replayed confirmation. Separate tests cover a moved target, a protected field, an expired list, a hidden page number, stale identities and a long typed phrase. The [Windows test](../../src/platform/win_access/fixture.rs) uses a separate process and checks the button ID. Run it on an [interactive Windows desktop](../WINDOWS_RELEASE.md). Windows execution and the Mac cross-application Accessibility path still require live tests.

## Source decisions

We compared [Freefall’s ordinal resolution](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/live/resolve.py#L157-L194) and [AX attributes](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/app/Sources/FreefallClient/AX.swift#L11-L111) with [agent-desktop’s bounded native reads](https://github.com/vercel-labs/agent-desktop/blob/433a9ca3624e44ebdd56827e9b5017fb19803a32/crates/macos/src/tree/properties/ax_ipc.rs#L137-L155). BurnOS uses a [shared Rust voice list](../../src/desktop/controls.rs), a [Mac accessibility adapter](../../src/platform/ax.rs) and [Windows identity checks](../../src/platform/win_access/session.rs). It has no external desktop tool runtime.
