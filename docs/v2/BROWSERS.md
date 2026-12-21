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
