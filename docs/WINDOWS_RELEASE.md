# Windows x64 checks

Follow the [paired build procedure](v2/BUILDS.md) to keep this executable and the Mac bundle on the same Git revision.

Both builds come from the root [Cargo workspace](../Cargo.toml). Use the reviewed `x86_64-pc-windows-gnullvm` target and an LLVM MinGW toolchain with `x86_64-w64-mingw32-clang` available. From a development Mac with that toolchain on PATH, run the following commands.

```sh
rustup target add x86_64-pc-windows-gnullvm
export CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER=x86_64-w64-mingw32-clang
cargo test --locked --target x86_64-pc-windows-gnullvm --no-run
cargo build --locked --release --target x86_64-pc-windows-gnullvm --bin burnos
```

Run [the audit](v2/DEPENDENCIES.md) on the x64 executable and the Mac binary built from the same revision. Export notices into a new directory. Supply the same model set and [two-platform memory stage](v2/MEMORY.md#build-the-private-service) used on the Mac.

```sh
cargo run --release --locked --bin package -- windows target/x86_64-pc-windows-gnullvm/release/burnos.exe models dist-licenses ../memory-stage dist/BurnOS-Windows-x64 20004
```

Before using a provider, test protected entry and cancel with fictional data in a debug build (`burnos.exe test-key-field`). Run `cargo test --locked --lib -- cloud:: harness::providers` on Windows to exercise WinHTTP against loopback fixtures. Then verify that input resumes, role approval remains separate, and “Use local” ends access before considering any account-backed test.

Keep the EXE, notices, models and private `mnemosyne` folder together. Test “Memory status”, save a fictional fact, restart, check its source and confirm its removal. Verify the service loads its Rust extension on Windows. A cross-link validates the build, imports and packaging. On a Windows machine, verify startup from a clean standard account with networking disabled. Test microphone refusal, retry, speech playback, interruption, device changes, two display scales, dragging and reopening. Check task review against a disposable editor, then change focus and confirm that a stale target is refused. Verify shutdown, process cleanup, profile isolation, upgrade and rollback before signing a public build.

Run the interactive [UI Automation fixture](../rust/research/windows.md) on a dedicated Windows desktop. It creates and interacts with its own test window.

```sh
cargo test --locked --lib platform::win_access::fixture::target_binding -- --ignored --exact --test-threads=1
```

[Older Windows distribution](https://github.com/onfire7777/Burnos/tree/fffce3370c91e6aef34798e32a56e3b0c794fd6d/packaging) · [Setup](GETTING_STARTED.md)
