# Windows computer use for an agent

[Adapter](../../src/platform/win_agent.rs) · [UI Automation side](../../src/platform/win_access/session/agent.rs) · [Window list](../../src/platform/win_access/win32/inventory.rs) · [Desktop guide](DESKTOP.md) · [Windows checks](../WINDOWS_RELEASE.md)

The adapter lets a BurnOS task list windows, read the controls in the front window, and focus, press or type into one of them after approval. It reuses the checked foreground worker behind voice control. It is not connected to the task tools yet, and **no part of it has run on Windows**.

## One action at a time

| Step | Call | What comes back |
|---|---|---|
| 1 | `Adapter::new(scope)` | One process or the desktop, never BurnOS itself. The desktop owner chooses, never a tool request. |
| 2 | `windows()` | Up to 32 numbered windows, front first, with title, process ID, scale and state. |
| 3 | `inspect(list, number, view)` | Up to 64 buttons or text fields in the front window: name, role, focus, state and the one operation available. |
| 4 | `propose(observation, number, action)` | A `Review` for the approval card. It has no wire format, so a model cannot forge one. |
| 5 | `perform_reviewed(review)` | One attempt. Convert the result to a `Report` for the agent. |

Every step uses up the one before it. After an action, start again at `windows()`. A list or observation lasts 45 seconds and a review 30 seconds. `review.stop_handle().cancel()` works until the single native call begins.

## What the agent is told

`Report` contains only fixed words: `delivery`, then an `effect` or an `error`, then `next`.

| Delivery | Meaning |
|---|---|
| `not_delivered` | No input was sent. |
| `delivered` | Focus, caret, value or state was read back and matched. For a plain press (`effect: delivered`), the app accepted it and the result is unverified. |
| `uncertain` | Input may have arrived. Never repeat it. Inspect first. |

Window lists and observations contain titles and labels. Keep them on this computer, as [task receipts](../../src/harness/computer.rs) already do. Only `Report` is free of screen text.

- Titles and labels are shown without invisible characters. Edge puts U+200B in every title, and other marks can carry text that only a model reads. Identity checks still use the original text.
- A title is counted in `withheld`, not listed, if it looks like a credential, contains a line break, is over 512 bytes or has only invisible characters. A label that looks like a credential, contains a line break or is over 768 bytes blocks the view.
- An invisible character cannot hide a credential by splitting it, blurring where it starts or ends, or standing in for a space. Each one is read both ways, as nothing and as a space. More than nine beside ASCII characters in one title or label is refused, and a view with many such labels returns `limit`.
- A window with no title at all is neither listed nor counted.
- `truncated` means more windows or controls exist than are listed. A window with over 512 elements returns `limit` instead of a partial list.
- Field contents are never returned. The entry method says whether typing will insert, replace the selection or append.

## Compared with the references

| Behavior | [Windows-MCP](https://github.com/CursorTouch/Windows-MCP/blob/b4733e65edf49b401cb3dd507e6a8ef1daa4284d/src/windows_mcp/desktop/service.py) | [open-computer-use](https://github.com/iFurySt/open-computer-use/blob/9cd68cdb86abdf65b547783f0c4255f154ea5d45/apps/OpenComputerUseWindows/runtime.ps1) | This adapter |
|---|---|---|---|
| Hidden windows | Skips other virtual desktops | Skips cloaked windows | Skips cloaked windows, which covers both |
| Large trees | Partial tree, marked truncated | Node and depth limits | Refuses over 512 elements, marks clipped output |
| Stale targets | Screen coordinates from a label | Runtime ID, type and name digest | Same UIA element, whole control order, process start time and title |
| Unconfirmed change | Reads typed text back | Polls up to 0.6 s, never resends | One immediate read, then `uncertain` |
| Window switching, pointer, clipboard, shell | Yes | Partly, some behind flags | No |

## Limits

- It cannot bring a window forward. A background window can be listed but not inspected. Use the existing app launcher or ask the user.
- Store apps hosted by ApplicationFrameHost may keep focus in another process. The shared worker refuses that and reports `unavailable`.
- Apps running as administrator may refuse UI Automation from a standard BurnOS process.
- An app that updates a checkbox late can report `uncertain` after a press that worked.
- Typing is one line, up to 1,024 bytes, without invisible characters. That excludes joined emoji and the joiners used in Persian and some Indic text. The mark that colors an emoji (U+FE0F) is allowed.
- A web page that puts more than nine soft hyphens in one button or field name blocks its whole view.
- An app that mislabels a secret field as public remains a risk.

## Test on Windows

Use a disposable, unlocked desktop. The test starts its own window and only sends input to that process.

```powershell
cargo test --locked --lib platform::win_access::fixture::agent::foreground_agent -- --ignored --exact --test-threads=1
cargo test --locked --lib platform::win_access::fixture::target_binding -- --ignored --exact --test-threads=1
```

The second command checks that sharing the worker did not change voice control. Then try, by hand, Edge, a page with a title over 512 characters, a Store app, a suspended app, a second virtual desktop, two display scales, an administrator window, a hung app, and a stop during a slow check.
