# Vendored Rust components

## Argus headless components

[Argus at ceb72be](https://github.com/KarpelesLab/argus/tree/ceb72beaba1c2f4b24d237b271fedac956752bb7/crates) supplies the browser tokenizer, entity handling, tree builder, DOM arena and serializer. The Rust files in [argus-dom](argus-dom/src) and [argus-html](argus-html/src) match the corresponding source directories at that revision. Their local manifests supply the upstream workspace metadata and restrict dependencies to these two crates. Each package includes the original MIT license.

Refresh both directories together. Compare the source bytes to the pinned commit and verify both license files. Run the [dependency checks](../docs/v2/DEPENDENCIES.md) and the voice navigation tests before changing the pin. Browser content never supplies code to the app or credentials to a request. The desktop application supplies native HTTPS and a bounded reader. It does not include the Argus GUI, media pipeline or script execution.

## Alacritty terminal screen model

[Alacritty Terminal 0.26.0](https://github.com/alacritty/alacritty/tree/94e7c8874e526b1e67b349d9ba30ddf81669119e/alacritty_terminal) (commit `94e7c8874e526b1e67b349d9ba30ddf81669119e`) supplies the VT screen model, grid, selection and search logic used by `src/tools/output/screen.rs`. The vendored package in [alacritty-terminal](alacritty-terminal) retains the upstream [Apache-2.0 license](alacritty-terminal/LICENSE-APACHE).

Modifications from upstream `alacritty_terminal` 0.26.0 (Apache-2.0 section 4):

- Replaced `Cargo.toml` with a package-local manifest (`publish = false`, `default = []`) that removes the unused PTY, event-loop, polling, signal-handling and Windows helper dependencies (`home`, `libc`, `miow`, `piper`, `polling`, `rustix`, `rustix-openpty`, `signal-hook`, `windows-sys`).
- Deleted `src/event_loop.rs`, `src/thread.rs` and `src/tty/`, along with upstream integration tests and non-crate files (`tests/`, `CHANGELOG.md`, `README.md`, `Cargo.lock`).
- Removed the three corresponding `pub mod event_loop;`, `pub mod thread;` and `pub mod tty;` lines from [alacritty-terminal/src/lib.rs](alacritty-terminal/src/lib.rs).
- Kept all remaining Rust source files under [alacritty-terminal/src](alacritty-terminal/src) byte-for-byte unchanged from upstream `alacritty_terminal` 0.26.0. Do not reformat upstream source files.

BurnOS opens its own PTYs directly (`src/platform/process/unix.rs` and `src/platform/process/win_console.rs`), so removing those modules drops `concurrent-queue`, `signal-hook` and the transitive `windows_x86_64_gnullvm` prebuilt import archive from the dependency graphs. When refreshing, diff the retained files against the upstream release, keep `LICENSE-APACHE`, and run the [dependency checks](../docs/v2/DEPENDENCIES.md) and terminal tests before updating the pin.
