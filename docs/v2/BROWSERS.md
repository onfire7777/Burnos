# Live browser choice

**Use Obscura’s standard renderer for interactive sites.** It passed all ten local behaviors on every run, had the lowest startup time among the two configurations that passed them all, and exposes the same [stdio MCP interface](https://github.com/h4ckf0r0day/obscura/blob/8672589f0e34324ee82082978c8ba3c04275f1e8/docs/Use-the-MCP-server.md) on macOS and Windows. Keep the [Argus reader](DESKTOP.md#headless-web-reader) as the default for reading public documents without a JavaScript engine.

## Repeated local checks

Apple M1 Pro, Apple silicon macOS 26.6.2, 16 GB, 21 December 2026. Each observation starts a fresh CLI process, loads a self-contained HTML data URL, evaluates a fixed assertion and reads the result. The ten cases run eight times each per configuration in rotating order. Timings include failed assertions. The median uses both middle values and p95 uses the nearest rank.

| Release and mode | Passed | Median | p95 | Cases missed on every run |
|---|---:|---:|---:|---|
| [Obscura 0.2.9](https://github.com/h4ckf0r0day/obscura/releases/tag/v0.2.9), standard | 80/80 | 17.38 ms | 20.71 ms | None |
| Obscura 0.2.9, no renderer | 64/80 | 14.24 ms | 25.90 ms | CSS visibility and geometry |
| [Moli 1.1.33](https://github.com/lexmount/moli/releases/tag/v1.1.33), default | 72/80 | 32.85 ms | 42.10 ms | Geometry |
| Moli 1.1.33, lazy layout | 80/80 | 83.52 ms | 112.47 ms | None |

The [Rust runner](../../examples/browser_compare.rs) checks page text, a button, label-to-checkbox activation, disabled controls, field focus and input events, form data, promise updates, shadow DOM, stylesheet visibility and bounding boxes. Only the test data includes JavaScript expressions. [All 320 rows](measurements/browser-m1-pro.csv) record elapsed microseconds and individual outcomes. These checks isolate process and page work. Website compatibility, real network delay, continuous sessions, end-to-end voice response and Windows timings require separate measurements.

```sh
rustc --edition 2024 -O examples/browser_compare.rs -o /tmp/compare
/tmp/compare /path/to/obscura-no-render /path/to/moli /path/to/obscura > results.csv
```

Both candidates implement substantial browser logic in Rust and use native V8. [Moli](https://github.com/lexmount/moli/tree/b024e20fc3105e059990e00b6629d27037230771) supports CDP, WebDriver Classic and BiDi. Its [inherited CDP pipes](https://github.com/lexmount/moli/blob/8270738de36ec364d996e0378d476d46cae846c4/moli/src/cli.rs#L514-L521) are Unix-specific at the reviewed revision. [Obscura](https://github.com/h4ckf0r0day/obscura/tree/8672589f0e34324ee82082978c8ba3c04275f1e8) already validates a [control’s underlying document identity](https://github.com/h4ckf0r0day/obscura/blob/8672589f0e34324ee82082978c8ba3c04275f1e8/crates/obscura-mcp/src/lib.rs#L244-L266) during interaction. Moli remains a candidate if representative sites show material gaps. Shipping two runtimes would increase downloads and maintenance.

The comparison used the ordinary release archives. We checked the Apple silicon and Windows x64 archives against GitHub’s SHA-256 metadata. Only the Mac binaries ran. No personal browser profile or account was involved.

## Live browsing by voice

Use **“Read website example dot org”** for text. For a page that needs scripts, say **“Open this page live”** or **“Open live website www dot iana dot org.”** Review the address and listen for the two confirmation words. A separate [Obscura process](../../src/web/reader/live.rs) starts for this page. Existing browser profiles stay closed.

| Say | What happens |
| --- | --- |
| “Read page” or “Ask this page who coordinates DNS” | Read cached text or use a local, tool-free answer based on an excerpt. |
| “Find page controls for Search” | Show up to four matching controls. Ask for “More page controls” to move through the list. |
| “Read page control two” | Hear its name, state and available action. |
| “Fill page field Search with blue sky” or “Fill page control two with blue sky” | Review the text and site. Use only public, non-sensitive text. |
| “Click page button Next” or “Click page control three” | Review the exact choice. A click can submit a form. Following a normal link reviews a new reader address. |
| “Refresh live controls” | Read current state from the same page. Old numbers expire. This does not reload the site. |
| “Close page” | End the session and discard the reader history. |

An exact, unique label can go straight to review. A partial or ambiguous match opens a choice card. A task can request a live visit with the user's exact site, show the card, or propose the specific number the user chose. **“Start a local agent to open live website www dot iana dot org”** is one example. Field text comes only from a direct request. Control references, typed values and page text are excluded from the structured browser action result saved to tasks. Words in an agent goal can still be retained in task history.

### What the result means

A control number refers to a specific listing. [BurnOS checks](../../src/web/reader/live/guard.rs) the original handle, host, path, form attributes, visible button text, label changes and disabled or read-only state before requesting the action. The MCP server rechecks node identity. A check cannot make a live website atomic. Scripts can change behavior between checks. After acting, BurnOS reads a new snapshot. It reports a matching field value or a new checked, expanded or selected state when observable. A changed page alone cannot prove a purchase, upload or submission succeeded. BurnOS never retries an uncertain action automatically.

The [parser](../../src/web/reader/live/snapshot.rs) accepts up to 128 control rows, discards field values and restricts fills to ordinary single-line text or search inputs. It excludes password, file and common private fields. An 80-character value preview may be truncated, so it cannot confirm a match. These are best-effort filters. A site can display any information as plain page text, including text you just entered. Keep passwords, account details and private data out of this feature.

### Boundaries of the helper

- Only the explicit live path starts the pinned render-enabled binary. No open CDP port, generic MCP call, arbitrary script or caller-chosen selector is exposed to the language model. Browser MCP uses its own connection. Mnemosyne uses a separate process and protocol negotiation.
- The process starts in a new private scratch directory with a reduced environment. It closes after two minutes without a browser operation, on replacement, cancellation or error. A closed session may leave a read-only snapshot in the app until you close the reader. Scratch cleanup is best effort.
- Entry is limited to public HTTPS addresses accepted by the reader. Only a single tab on the reviewed host and a supported URL can continue. **Scripts, redirects and subresources can make network requests before those checks.** This process runs under the desktop account. It has no additional OS sandbox or network isolation. Use trusted sites only. For logins or unsupported pages, use “Open this page in my browser” and review the handoff.

## Package the live browser

Use the [standard release](https://github.com/h4ckf0r0day/obscura/releases/tag/v0.2.9) at commit [8672589](https://github.com/h4ckf0r0day/obscura/tree/8672589f0e34324ee82082978c8ba3c04275f1e8). The following values are SHA-256 digests of the entire archives.

| Archive | SHA-256 |
| --- | --- |
| [Apple silicon](https://github.com/h4ckf0r0day/obscura/releases/download/v0.2.9/obscura-aarch64-macos.tar.gz) | `4b3dbc9326c935954c6e7f7f119d5e0919b7e9c8647e713f415b87bd036813ca` |
| [Windows x64](https://github.com/h4ckf0r0day/obscura/releases/download/v0.2.9/obscura-x86_64-windows.zip) | `3f0b770e5eee4aa2f3de8c0fff871cab47f5ec3c315312f7659b420acc9554e9` |

Set `BURNOS_BROWSER_STAGE` to the parent of these two directories when invoking the [Rust packager](../../src/bin/package.rs). Leave it unset for a reader-only build.

- `mac/obscura/` contains just the executable `obscura`, with its executable bit.
- `windows/obscura/` contains `obscura.exe`, `vcruntime140.dll` and `vcruntime140_1.dll`.

The [runtime manifest](../../src/browser_runtime.rs) checks names, file types and per-file digests before copying, after copying and before launch. The helper is adjacent to the models directory. The [notices](../../packaging/source-licenses/Obscura.txt) cover the upstream project, selected code, fonts and V8. The [upstream lockfile](https://github.com/h4ckf0r0day/obscura/blob/v0.2.9/Cargo.lock) is outside BurnOS’s Cargo graph. Complete the native dependency, font, Windows runtime and distribution reviews before publishing binaries.

### Check the integration

```sh
BURNOS_TEST_BROWSER="$BURNOS_BROWSER_STAGE/mac/obscura" cargo test --locked --lib real_browser_rechecks_and_observes -- --ignored
```

The [test](../../src/web/reader/live/tests.rs) runs a local disposable form inside the actual browser. It exercises fill, checkbox state, a changed label during approval, stale handles, private and disabled fields, a no-op button and scratch cleanup. The test-only data URL is unavailable to the user and model.

On Apple silicon a separate command replay opened [IANA](https://www.iana.org/) and the [Selenium fixture](https://www.selenium.dev/selenium/web/web-form.html). A public field reflected “Blue Sky” and the checked box became unchecked. Both operations took about 22 ms each from confirmation to a fresh card on that run, excluding speech, review time and initial navigation. “Close page” stopped the helper. These are individual observations on macOS. They do not estimate live-site latency, microphone accuracy or Windows behavior.
