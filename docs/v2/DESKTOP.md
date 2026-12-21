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
| “Type the word test in TextEdit” | Review just “test” in the focused editor. The foreground application, process and input field must still match at confirmation. Windows accepts Notepad. |
| “Type Orbit café” | Review the literal text and field’s window. “Read more” reaches the end of a long review. |
| “Use Calculator to enter 23 plus 19” | Start with the system Calculator in front, showing zero with no pending operation. Check the expression on the orb, then say the confirmation words. BurnOS checks the display between presses and reads back the verified result. Say “Stop” at any time. |
| “Open Calculator and click Clear” | Locate a single exact label in the new app. Approve the click separately. If the app uses other names, say “Show controls.” |
| “Start a local agent to open Discord and show controls” | Review the launch, then hear the numbered controls. Say “Read task one” using the assigned task number. |
| “Open Discord and show controls” | Wait for the launched app to come forward, then read its first page of controls. |
| “Click Save and tell me what changed” | Review one click and compare the window, focus and control names before and after. |
| “Click control two then check for Done” | Check for a matching control in the same app. The result stays available as a numbered choice. |
| “Read the screen” | Hear the app’s accessible control names. This is a limited description of the front window. |

Calculator accepts a single whole-number operation with a positive first number and an integer result, up to six digits. BurnOS uses the accessible buttons in the reviewed window. It never clears a previous calculation. An unidentified app host, unavailable control, localized or grouped number it can't interpret, ambiguous press or unexpected display stops the sequence. Check for partial input before starting over. The current checks cover simulated macOS controls and Windows display strings. Both systems still need a live test.

On macOS, allow BurnOS under System Settings → Privacy & Security → Accessibility if you want desktop actions. Windows uses UI Automation in the current interactive session. Apps may omit controls, run at a different privilege level or expose an incomplete tree. The orb cannot distinguish every element on a canvas or in an inaccessible web page.

Say **“Check Accessibility”** on macOS to check effective access for the running copy without opening a prompt. The card identifies a standard install or a numbered staging location when possible. A switch shown for a previous ad hoc build may disagree with the current process. Treat a denial as unresolved until this copy can actually focus a field, receive your approval and insert text.

## Choose a field

Say **“Show text fields”** or **“Where can I type?”** The orb reads up to four public, editable field labels. “More fields” and “Previous fields” navigate the list. Choose **“Focus field two”** or name a field directly with **“Focus the search field.”** A duplicate name gives you a filtered list. A field number cannot press a button, and a button number cannot choose an editor.

<img src="../assets/desktop-fields.png" width="390" alt="BurnOS showing Title, Location and Notes as numbered editable fields for a new event">

You can start with **“Open Discord and show fields”** or **“Start a local agent to open Discord and focus the search field.”** BurnOS waits for the requested process and asks for a separate focus review. Which fields appear depends on the app. After focus is confirmed, “Type blue sky” opens a new review. Nothing is submitted.

The [Mac backend](../../src/platform/ax.rs) looks for a title, placeholder or description and checks [accessibility focus](https://developer.apple.com/documentation/applicationservices/kaxfocusedattribute). The [Windows backend](../../src/platform/win_access/session.rs) requires explicit non-password status, looks for a separate [text label](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomationelement-get_currentlabeledby) and verifies [keyboard focus](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomationelement-setfocus). Unnamed fields get the label “Text field.” The picker never requests the text inside the editor for its label. Apps can expose sensitive labels. Avoid dictating secrets.

## Work with selected text

Highlight a short passage in the focused app. Say **“Read my selection”**, **“Summarize what I selected”** or **“According to the selected text, when does the team meet?”**. Each request checks the current window and selection. The [Mac adapter](../../src/platform/ax.rs) reads AXSelectedText and verifies the selected range. [Windows](../../src/platform/win_access/session.rs) uses [UI Automation GetSelection](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomationtextpattern-getselection) and [GetText](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomationtextrange-gettext). The app must expose a single range of up to 2,048 UTF-16 units. Protected fields and recognized credential patterns are refused. Select only what you want spoken aloud.

Selection questions use a temporary local model request with no tools, camera, clipboard, browser session, conversation history, Mnemosyne or hosted route. “Read more” continues the response. Mute or stop clears that desktop readback. A local model may misinterpret a passage. “Read my selection” reads the source directly.

## Check a result

Add “and show controls”, “then look for Save” or “and tell me what changed” to a click or navigation command. BurnOS can wait up to 4.5 seconds for a launch or 1.8 seconds after input, with at most five reads of the intended window’s controls. It sends input once. A new voice turn, mute or stop cancels the pending read. If the app delegates to a different process, Windows supplies no process handle or the user switches windows, BurnOS can report that the window was unverified. Bring the intended app forward and ask again. Protected fields block reading.

A change report describes what the accessibility API exposed. A “Save” button disappearing by itself cannot prove a file reached disk. Only named or numbered clicks retain a before-list for comparing controls. Other inputs compare the window title and focus. The comparison stays in RAM and doesn't enter conversation history or Mnemosyne.

## Open an app

Try **“Open Safari for me”**, **“Can you open Discord?”** or **“Switch to Discord”**. The [local application handler](../../src/harness/applications.rs) indexes names in the background at startup. The index lives in memory. It helps resolve names before a chat model answers. The launcher checks the current OS inventory before acting. “Show apps” asks which app you mean and keeps the inventory private. “Find apps for disc” can show up to four candidates. A broad match asks for more detail. Say “Open app one” for a visible choice. Choices expire after 90 seconds. “Cancel” can dismiss a pending lookup, but cannot undo a launch.

**“What app is open?”** and **“What app is frontmost?”** read the foreground application identity without inspecting the accessibility tree, window text or clipboard. For controls inside the window, use “Show controls”. The latter can require separate permissions.

**“Close Activity Monitor”** checks the foreground app. **“Close it”** on the next turn uses the identity from a recent verified launch or foreground check, for up to 90 seconds. If the target changed, ask again by name. On macOS quitting can close several windows. BurnOS requests review except for the system copies of Calculator and Activity Monitor at their exact protected locations. On Windows it asks before requesting closure of the foreground window. A request goes out once. BurnOS checks for exit or window closure for up to five seconds. A pending save prompt can prevent confirmation. It never force-quits the app.

- The [Mac launcher](../../src/platform/applications/mac.rs) looks in Applications and Utilities under the system, local and home locations, plus Finder and the protected Safari location under Apple’s system Cryptex. It asks [NSWorkspace](https://developer.apple.com/documentation/appkit/nsworkspace/openapplication%28at%3Aconfiguration%3Acompletionhandler%3A%29) to open or activate the bundle. In a local Mac rehearsal, the native launcher brought an already running Discord to the foreground and verified its bundle ID. The rehearsal used the command handler directly. A separate [generated voice rehearsal](../../examples/voice_apps.rs) launched Safari, checked its foreground identity and left it open. Another launched Calculator, checked its identity, requested closure and verified exit. The example refuses to close an already running utility.
- The [Windows launcher](../../src/platform/applications/windows.rs) follows the [old AppsFolder lookup](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/computeruse.cpp#L493-L571). It passes the selected [Shell item](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nn-shobjidl_core-ishellitem) to [ShellExecuteExW](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shellexecuteexw). An app name never becomes a command, executable path or launch argument. A successful Windows dispatch does not establish foreground focus. Native Windows verification is pending.

## Open a site or search in your browser

**“Open YouTube”** visits the home page. **“Open YouTube and search for voice design”** shows the destination and search terms. Confirm to send the query to your default browser. Try **“Search GitHub for Rust audio”**, **“Find cafes on Google Maps”**, **“Search the web for local events”** or **“Go to example dot com”**. A spoken domain uses HTTPS and requires a review. BurnOS rejects credentials in addresses, IP literals, custom ports and paths.

**“Show search settings”** reads your defaults. Choose **“Use Bing for web searches”** or pick Google, DuckDuckGo (initial default) or Brave Search. You can also name an individual provider, including YouTube, Google Maps, GitHub, Reddit and Wikipedia. To skip search reviews for one service, say **“Enable quick searches on YouTube”** and confirm once. Say **“Turn off quick searches”** to restore a review for every query. Changing the default keeps this permission tied to the original service.

The [voice parser](../../src/harness/browser.rs) and [destination builder](../../src/web.rs) run locally. Their output goes to the operating system’s browser handler. Your browser and the site can log visits and search terms. BurnOS reports when the OS accepts the visit. It cannot infer a loaded page or a search answer from that acknowledgment. The routing check substitutes a local receiver and sends no queries.

## Browser shortcuts

With a recognized browser in front, say **“Open a new tab”** or **“Open the find bar.”** To navigate, say “Go back,” “Go forward” or “Reload this page” and review the destination window. “Go back a page” stays with BurnOS’s readback controls. “Undo typing” requires a review and an editable field. Agent requests always require review, including new tabs and Find.

The [shortcut parser](../../src/desktop/shortcut.rs) follows the browser-specific commands in [Freefall](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/instant.py#L76-L100). BurnOS rechecks the foreground target and browser identity at dispatch. macOS addresses the shortcut to the target process. Windows uses [application commands](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-appcommand), a uniquely named new-tab button in browser chrome and native edit controls for undo. A browser can ignore a shortcut or expose no matching button. Dispatch alone does not verify the resulting page.

## Screen guidance and quiet answers

Say **“Number the buttons”**, **“Highlight Save”** or **“Point to the search button”**. Where the app provides bounds, BurnOS draws the matching numbers on the controls for eight seconds. **“Clear highlights”** dismisses them. A missing rectangle skips its tag and leaves the other numbers intact. The outlines pass mouse input through to the app. They are a snapshot, so a moving control can leave an outline behind. A click still uses a fresh identity check.

**“Show subtitles”** puts conversational replies near the bottom of the main display and keeps speech on. **“Switch to written replies”** turns off spoken output while retaining voice input and explicit voice previews. **“Speak again”** restores the default orb and voice. The setting is separate from microphone mute and output volume. Review details and task controls stay in their specialized panels. The [shared drawing code](../../src/ui/overlay.rs) adapts [OpenSkyDrive’s captions](https://github.com/OpenSkyDrive/openskydrive/blob/4c9cf94161d269be00ad39b0f9fd826a53b798ab/crates/osd-overlay/src/caption.rs) to measured system fonts. Native layers refresh on a content change. No screenshot or account is required.

## Boundaries

- The current list lasts 45 seconds. A different foreground target, a new list or another successful request invalidates it. Paging preserves the original discovery order. An index from a search maps back to a native reference, including when two titles are identical. A control name never becomes an instruction.
- A number initiates a single review, with a 30-second confirmation window. After approval BurnOS checks focus, the original window, the complete control order and native identities again. A changed or missing control stops the click. If the app cannot confirm an action, inspect it before asking again. BurnOS sends no automatic retry.
- A focused protected field blocks discovery and typing. The Mac reads a selected range in UTF-16 units and checks it again at dispatch. It requires the expected caret position after insertion. The Windows native edit path verifies its selection and replacement. A narrow Windows ValuePattern fallback requires a verified empty editor. Neither path uses the clipboard. Continuous dictation is a separate explicitly started mode.
- These voice requests stay local. They can display and speak private titles or labels near other people. The list and direct typing request stay out of normal chat history and Mnemosyne. A model can separately propose a named desktop action for review. It cannot choose an index from this voice list.
- Scroll, tab navigation and zoom commands act on the verified front target without a separate approval. Key presses, one-shot typing and clicks use a review. A submitted OS action does not establish that a form finished saving or a remote operation succeeded.

## Pointing at a canvas

Say “Show grid” to place a three by three guide over the front window. Say “Zoom into five” to subdivide its center, “Grid back” to go up one level or “Hide grid” to dismiss it. Say “Click square seven”, “Double click square seven” or “Right click square seven” and review the action. Each cell targets its midpoint. BurnOS rechecks the window, bounds and target before dispatch. Moving to a different window, resizing it or leaving the grid idle for 25 seconds invalidates the selection. Prefer a named control when it is available. A canvas can redraw within the same bounds.

The [OpenSkyDrive grid](https://github.com/OpenSkyDrive/openskydrive/tree/4c9cf94161d269be00ad39b0f9fd826a53b798ab) informed the voice interaction. BurnOS divides the window in [Rust](../../src/desktop/grid.rs) without capturing or uploading its pixels.

## Verification

```sh
cargo test --locked --test controls
BURNOS_MODELS=./models cargo test --locked --release --test controls -- --include-ignored --test-threads=1
cargo run --locked --bin burnos -- test-local-controls
```

The last command is a Mac debug build check. It opens a temporary native window belonging to the test process. The [fixture](../../src/platform/ax/fixture.rs) discovers two enabled Apply switches, a disabled switch and other buttons through AppKit. It checks the chosen switch’s actual state, hides a candidate by disabling it, moves between two public fields without altering the existing value, checks that a secure input blocks discovery, changes a selection and verifies Unicode replacement. No Accessibility prompt or outside app is needed. This check passed on Apple silicon, including the case where the native press acknowledgment was false despite a state change.

The [synthetic speech exercise](../../tests/controls.rs) drove the production speech detector, recognizer and review logic against a disposable desktop provider on Mac. It selected the second Apply even when the recognizer transcribed “two” as “too”, and rejected a replayed confirmation. A second exercise used “Open a new tab”, “Show text fields”, “Focus field two” and “Type blue sky”, with a new voice confirmation before each change to the editor. Separate tests cover a moved target, a protected field, an expired list, a hidden page number, stale identities and a long typed phrase. The [Windows test](../../src/platform/win_access/fixture.rs) uses a separate process and checks the button ID. Run it on an [interactive Windows desktop](../WINDOWS_RELEASE.md). Windows execution and the Mac cross-application Accessibility path still require live tests.

## Source decisions

We compared [Freefall’s ordinal resolution](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/src/freefall/live/resolve.py#L157-L194) and [AX attributes](https://github.com/walidboulanouar/freefall/blob/67d375713405aab12cea4bc5eadab121d822af71/app/Sources/FreefallClient/AX.swift#L11-L111) with [agent-desktop’s bounded native reads](https://github.com/vercel-labs/agent-desktop/blob/433a9ca3624e44ebdd56827e9b5017fb19803a32/crates/macos/src/tree/properties/ax_ipc.rs#L137-L155). BurnOS uses a [shared Rust voice list](../../src/desktop/controls.rs), a [Mac accessibility adapter](../../src/platform/ax.rs) and [Windows identity checks](../../src/platform/win_access/session.rs). It has no external desktop tool runtime.
## Headless web reader

Say **“Read website www dot iana dot org.”** Confirm the address on the orb. BurnOS fetches and parses one public HTTPS page on a worker. Then try the following.

| Say | Result |
| --- | --- |
| “Show page headings”, “Read section two” | A numbered outline, then the selected text. |
| “Find on page protocol”, “Next match” | Matching lines with the source domain and match count. |
| “Show page links”, “More links”, “Find links for root” | A short, filterable list. Lists expire after 90 seconds. |
| “Follow link one” | A fresh review showing the resolved URL. |
| “Show page controls” · “Find page controls for search” | List labeled links, buttons, fields, choices and checkboxes in the static page. |
| “Read page control three” · “More page controls” | Hear its label and state, or move through the list. Use the actual number on the card. |
| “Follow page control three” | For an enabled link, review its exact HTTPS destination. |
| “Open this page in my browser” | Review the page address before handing it to your normal browser, which may be signed in. |
| “Read this page”, “Read more”, “Previous page” | Speak a screenful at a time. |
| “Previous website”, “Close reader” | Revisit the cached page, or discard the session. |

[Argus](../../vendor/README.md) supplies the HTML tokenizer and DOM. [The reader](../../src/web/reader.rs) resolves links with iri-string and extracts text, headings and up to 400 distinct links. [Reformed Agent's scan](https://github.com/yungSNAT/reformed-agent/blob/55c54496cd0cc8c1352593de6758a9d0cb9f23b0/crates/hermes-tools/src/tools/web.rs#L377-L459) flags suspicious text. The scanner is a warning mechanism. Page text never owns the command loop.

The [network client](../../src/cloud/wire.rs) makes credential-free requests with URLSession or WinHTTP. A site sees the request, including your IP address. Each destination requires approval. No automatic redirects, query strings, custom ports, cookie jar, browser credentials, forms, script execution, stylesheet evaluation or image loads. A DNS preflight rejects private and special addresses. The OS can resolve a hostname again, so this is not DNS pinning. Limits include 1 MiB UTF-8 HTML per request, 16,000 tag delimiters, bounded DOM traversal and four pages in RAM. Muting, a hard stop or starting a fresh conversation drops those pages. For interactive sites use “Open website” with the regular browser and the desktop controls.

The [upstream browser trait](https://github.com/yungSNAT/reformed-agent/blob/55c54496cd0cc8c1352593de6758a9d0cb9f23b0/crates/hermes-tools/src/tools/browser.rs) separates navigation and observation. We chose just the Rust parsing components after reviewing [Argus](https://github.com/KarpelesLab/argus), [OxiBrowser](https://github.com/project-oxi/oxibrowser), [Browser Oxide](https://github.com/yfedoseev/browser_oxide), [Obscura](https://github.com/h4ckf0r0day/obscura) and [Korvus](https://github.com/KorvusBrowser/korvus-browser). We prioritized keeping the audited Rust dependency graph small and avoiding a new native TLS or JavaScript engine. This initial comparison covered implementation fit. See the subsequent [Moli and Obscura measurements](BROWSERS.md) for JavaScript workloads.
**“Summarize this page”** and **“Ask this page who coordinates the DNS root?”** use a disposable turn on the selected local model. “Read the passage” reads the source excerpt used for the answer. The model sees only that excerpt and question. It has no access to tools, conversation history, Mnemosyne, projects or hosted providers. Pages flagged by the Reformed scanner are excluded from model questions. Source selection favors words in the question and longer lines of prose, with a small excerpt budget. A model summary can miss details. Check the original with “Read the passage” or “Read section two”.

## Page controls

Say **“Show page controls on www dot iana dot org.”** Review the address. BurnOS reads up to four controls at a time. “Show controls” on its own always means the foreground desktop window. “Show page controls” means the current document in the reader.

<img src="../assets/page-controls.png" width="388" alt="Page controls showing a link, search field, checked checkbox and disabled button in a sample document">

**“Follow the link called Domain Names”** reviews the exact address when one link matches on the open page. Partial or ambiguous names bring up a list to choose from. Controls only receive numbers when you reach their card.

The [Obscura snapshot](https://github.com/h4ckf0r0day/obscura/blob/0f9348591242e319a7c08f20ac55f96d58a403dc/crates/obscura-mcp/src/lib.rs#L1092-L1126) and [its stale reference tests](https://github.com/h4ckf0r0day/obscura/blob/0f9348591242e319a7c08f20ac55f96d58a403dc/crates/obscura-mcp/src/lib.rs#L2872-L2889) informed the [BurnOS controller](../../src/harness/reader/snapshot.rs). Each new control list gets fresh numbers. A number must be on the current card, within 90 seconds, and still point to the same page when you confirm. Opening a new page, going back or closing the reader invalidates the list. Only the reviewed address goes to the network worker.

The [Rust index](../../src/web/reader/controls.rs) uses at most 256 candidates per page, prefers accessible labels and reports checked, selected, expanded, read-only and disabled states. It skips explicitly hidden elements and common inline hiding rules. It excludes password, file and one-time-code controls, editable contents and form values. This is a static HTML view. It cannot determine visibility from external stylesheets, run scripts or submit forms. For scripts, say **“Open this page live”** to review a [fresh Obscura session](BROWSERS.md#live-browsing-by-voice). For your existing signed-in account use the regular browser and fresh desktop controls. Never dictate private information.

**“Start a local agent to show page controls”** uses the current reader page. “Start a local agent to follow page control five” uses the reference you chose. BurnOS accepts [Reformed Agent's snapshot and click calls](https://github.com/yungSNAT/reformed-agent/blob/55c54496cd0cc8c1352593de6758a9d0cb9f23b0/crates/hermes-tools/src/tools/browser.rs#L331-L397) with a restricted reference such as `e5`. The task retains a count. Page labels and form contents stay out of task history.

We reviewed Obscura at [0f93485](https://github.com/h4ckf0r0day/obscura/tree/0f9348591242e319a7c08f20ac55f96d58a403dc). Its [browser](https://github.com/h4ckf0r0day/obscura/blob/0f9348591242e319a7c08f20ac55f96d58a403dc/crates/obscura-browser/Cargo.toml#L13-L19) requires a [JavaScript engine using Deno Core](https://github.com/h4ckf0r0day/obscura/blob/0f9348591242e319a7c08f20ac55f96d58a403dc/crates/obscura-js/Cargo.toml#L19-L27). The static reader uses the existing Rust Argus tree. The optional live path uses the pinned [standard 0.2.9 release](BROWSERS.md#package-the-live-browser) and accounts for the native V8 dependency separately.
