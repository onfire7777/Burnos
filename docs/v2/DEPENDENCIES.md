# BurnOS 2.0 · Dependency and model review

**The two CPU builds use Rust crates for speech, inference, graphics, storage and tooling.** Both call operating system services through Rust bindings. There is no separate speech executable, GPU shader package, model server, Python environment, webview, C++ framework or third-party native engine in the reviewed dependency set.

This is a build boundary. The compiler, linker, SDKs and system frameworks still exist. Several dependencies use Rust’s `std::arch` intrinsics and inline `asm!` for CPU instructions, including [Telmo’s ARM conversions](https://github.com/mesa-hills-research/telmo/blob/28e62eff971563947bbe2e803061409de1ff84ce/src/kernels/neon.rs#L247-L281) and [Frink Quant’s ARM dot products](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-quant/src/repack/neon/mod.rs). No separate assembler, C compiler step or foreign object is supplied by those crates. A stricter requirement of zero inline assembly would require additional work.

[Architecture](PLAN.md) · [Pinned graph](../../Cargo.lock) · [Rust audit](../../src/bin/audit.rs) · [Build manifest](../../Cargo.toml)

## Reproduce the checks

Run in the repository root. Fetch the two targets once on a connected build machine. The audit itself runs Cargo offline. Use Rust 1.100.1 for the tested environment.

```sh
cargo fetch --locked --target aarch64-apple-darwin
cargo fetch --locked --target x86_64-pc-windows-gnullvm
cargo test --offline --locked --bin audit
cargo test --offline --locked -p frink-cuda -p frink-metal -p frink-vulkan --lib
cargo run --offline --locked --bin audit -- --list
```

After building the executables, pass the actual files about to ship. Substitute the relevant paths when using an explicit macOS target directory or packaged application. The output directory must be new. Put the generated notices in both distributions.

```sh
cargo run --offline --locked --bin audit -- --binary target/release/burnos --binary target/x86_64-pc-windows-gnullvm/release/burnos.exe --notices dist-licenses
```

The audit prints the hashes of each executable and its direct native imports. The optional `--list` prints each dependency’s full source-tree hash, features and repository by target. Save that output with release evidence. Graph approval and binary inspection are independent. Rebuild the same revision for both platforms before release.

## What was checked

The review on 2026-12-21 used an Apple Silicon host and cross-compiled Windows x64 with LLVM MinGW. It covered the defaults in the build manifest. The counts exclude BurnOS itself. Some libraries compile with separate sets of host and target features.

| Target | Distinct dependency versions | Build scripts | Procedural macro crates |
|---|---:|---:|---:|
| `aarch64-apple-darwin` | 88 | 19 | 4 |
| `x86_64-pc-windows-gnullvm` | 98 | 19 | 4 |

The union contains 102 dependency versions, including three local CPU adapters. Multiple versions of `syn`, `thiserror`, `fancy-regex` and `miniz_oxide` serve different parents. Cargo also locks `crunchy`, `dispatch2` and `zlib-rs`, which are absent from these two active trees. The review uses [Cargo’s normal and build edges](https://doc.rust-lang.org/cargo/commands/cargo-tree.html) together with [package metadata](https://doc.rust-lang.org/cargo/commands/cargo-metadata.html).

- **Build scripts.** Reviewed `anyhow`, `cpufeatures`, `crc32fast`, `crossbeam-deque`, `crossbeam-epoch`, `crossbeam-utils`, `libc`, `libm`, `proc-macro2`, `quote`, `rayon-core`, `serde`, `serde_core`, `serde_json`, `thiserror`, `zerocopy`, `zmij` and Mac-only `objc2` and Windows `matrixmultiply`. Both versions of `thiserror` use a Rust compiler probe. The matrix library uses `autocfg` for Rust feature checks. The active work covers Rust version or target detection, configuration and Rust source generation. Rust compiler probes are expected. FreeBSD and Emscripten probes in `libc` do not apply. [Rayon Core’s build script](https://github.com/rayon-rs/rayon/blob/7af20d7692d5decbcb4adcaa079cd607e3e50814/rayon-core/build.rs) uses Cargo’s `links` field to enforce a single runtime instance. It emits no native link directive. This exact name and version are the only accepted `links` declaration.
- **Macros.** `serde_derive`, `thiserror-impl` and `zerocopy-derive` generate Rust at build time. They run on the trusted build host.
- **Speech.** [Capta 0.2.0](https://github.com/mesa-hills-research/capta/blob/f444f1ae2cedceb9a47111cd663b38d80933d82d/src/lib.rs#L38-L51) calls [Core Audio and Audio Toolbox](https://github.com/mesa-hills-research/capta/blob/f444f1ae2cedceb9a47111cd663b38d80933d82d/src/coreaudio/ffi.rs) or [Windows audio through COM](https://github.com/mesa-hills-research/capta/blob/f444f1ae2cedceb9a47111cd663b38d80933d82d/src/wasapi/com.rs). [Telmo](https://github.com/mesa-hills-research/telmo/blob/28e62eff971563947bbe2e803061409de1ff84ce/Cargo.toml) has automatic downloading disabled. [Flite-rs](https://github.com/GabrielVicini/flite-rs/blob/fcfd19777936fc64ba13dab3060edcf77fc47c2f/src/lib.rs) has `kal16` and `clustergen` enabled. The CLI is excluded.
- **Neural voice.** [Kokoro](../../src/kokoro/) and [Silero](../../src/vad/) parse fixed model data in Rust. [Loqui G2P](https://github.com/Awakened-Labs/loqui/tree/717691aadf67408c85d87dc33e5d1d77b2ea4b4d/crates/loqui-g2p) embeds its English data, tagger and neural fallback. Its separate upstream audio server, eSpeak NG, ONNX Runtime, LAME and Python tooling are excluded. The shared kernels use Rust and Rayon. Matrix products use the system Accelerate framework on macOS and Rust `matrixmultiply` on Windows. Mac tests can also run the portable matrix implementation.
- **Inference.** [Frink 0.80.0](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-inference/src/lib.rs) has no execution backend features enabled. Its CPU code can call [Apple Accelerate](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-core/src/ggml_f32.rs#L239-L270), which ships with macOS. Memory mapping and thread controls also use system APIs. A separate [optional CPU cache budget path](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-core/src/weight_matrix/repack_cache.rs#L286-L310) can invoke [the Mac vm_stat utility](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-core/src/host_memory.rs#L15-L24). A controlled command lookup probe saw no such call for a short dense Qwen3 request using either tested model. Retest alternative model formats and cache policies.
- **Rendering and data.** `fontdue` uses `std` and `simd` with `ttf-parser`. PNG compression uses the Rust `flate2` backend and `miniz_oxide`. JSON, hashes and persistence use Rust libraries and the standard library. System fonts remain on the host. [objc2](https://github.com/madsmtm/objc2/blob/d7d2fa23ceaa5e6096c923b081040e5d81b3b9df/LICENSE.md) and [windows-sys](https://github.com/microsoft/windows-rs/tree/ac9f713f12ba61f08ad93636c7b5d602988b8320/crates/libs/sys) expose the platform APIs.
- **Mac geometry.** `objc2-foundation` uses its `objc2-core-foundation` feature for [NSPoint, NSSize and NSRect](https://github.com/madsmtm/objc2/blob/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b/framework-crates/objc2-foundation/src/geometry.rs#L1-L32). This adds `objc2-core-foundation` 0.3.2, a [Rust binding to the system CoreFoundation framework](https://github.com/madsmtm/objc2/blob/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b/framework-crates/objc2-core-foundation/src/lib.rs#L1-L12) with no build script. Its optional Dispatch integration stays off. The notice export selects [the MIT option](https://github.com/madsmtm/objc2/blob/7b1abfd750a2cacaea71d6a56ecfb83cb7de560b/LICENSE.md).
- **Windows capabilities.** The [windows-sys manifest](https://github.com/microsoft/windows-rs/blob/ac9f713f12ba61f08ad93636c7b5d602988b8320/crates/libs/sys/Cargo.toml) exposes `Win32_System_JobObjects`, `Win32_Security`, `Win32_Security_Credentials`, `Win32_System_Com` and `Win32_UI_Accessibility`. These activate additional Rust declarations for process groups, credentials, COM and accessible controls. The additional `windows` 0.101.0 projection provides typed COM interfaces for UI Automation. Its auxiliary Windows crates add Rust code and OS imports. On x64 the generated bool conversion uses [VariantToBoolean in Propsys.dll](https://learn.microsoft.com/en-us/windows/win32/api/propvarutil/nf-propvarutil-varianttoboolean) for VT_BOOL values. The binary audit also recognizes the system `oleacc`, `UIAutomationCore`, `combase` and `credui` DLLs. A declared API alone does not demonstrate an active import, granted permission or working interaction.
- **Unused sources.** The registry archives contain upstream development files, including C fixtures in `fancy-regex/tests/oniguruma`, C references in `flite-rs/tools/reference` and C++ viewers in `ttf-parser/testing-tools`. These paths are outside the compiled library targets. They do not ship with BurnOS.

## Why three local CPU adapters exist

The first release build retained 46 SPIR-V header matches and 11 CUDA kernel declaration markers with GPU execution disabled. [Vulkan’s tables](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-vulkan/src/shaders.rs) include compiled GLSL. [CUDA’s tables](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-cuda/src/lib.rs#L22-L70) include kernel source. [Metal also embeds source](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-metal/src/ternary.rs). Detection did not establish GPU execution.

[CUDA](../../cpu/cuda/src/lib.rs), [Metal](../../cpu/metal/src/lib.rs) and [Vulkan](../../cpu/vulkan/src/lib.rs) now expose only the capability queries needed by Frink’s CPU path. Each adapter reports that its GPU backend is unavailable. None can launch a kernel. Host RAM uses [sysctlbyname](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man3/sysctlbyname.3.html) and [GlobalMemoryStatusEx](https://learn.microsoft.com/en-us/windows/win32/api/sysinfoapi/nf-sysinfoapi-globalmemorystatusex). The original crates’ implementations, device code and shader data are absent from the graph. Cargo refuses a GPU feature request against these packages.

With the same Qwen3-0.6B weights and prompt, the standalone inference probe produced identical seven-token outputs in five paired trials. Its executable fell from 7,338,976 to 6,936,176 bytes. This measures the probe only. Elapsed times varied and do not establish a speedup. A patched Mac CLI build and a newly cross-linked Windows CLI build passed the binary checks. The original inference probe failed for retained SPIR-V. Separate isolated changes to one CPU source file, one Windows feature and the lockfile each failed the graph check. All three adapter tests and four audit tests passed on the Mac. Physical Windows behavior remains unverified.

## Data and notices

| Data | Provenance and attribution |
|---|---|
| Neural voice | [The v0.19 export](https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-en-v0_19.tar.bz2) includes the Apache-2.0 license. The app reads just the model and voice parameters. See also [the original version](https://huggingface.co/hexgrad/kLegacy/tree/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19) and [pronunciation data terms](https://github.com/Awakened-Labs/loqui/blob/717691aadf67408c85d87dc33e5d1d77b2ea4b4d/crates/loqui-g2p/NOTICE). |
| Detection | The [GGML Silero conversion](https://huggingface.co/ggml-org/whisper-vad/tree/9ffd54a1e1ee413ddf265af9913beaf518d1639b) is distributed with the [Silero notice](../../packaging/model-licenses/Silero-MIT.txt). |
| Comparison voice | [Flite-rs data terms](https://github.com/GabrielVicini/flite-rs/blob/fcfd19777936fc64ba13dab3060edcf77fc47c2f/THIRD-PARTY-LICENSES.md). The code is Apache-2.0. The CMU and Edinburgh data has separate terms. The export retains the original `LICENSE`, `NOTICE` and `THIRD-PARTY-LICENSES.md` with their conversion history. |
| Recognition | [NVIDIA Parakeet-TDT-0.6B-v3](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/blob/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/README.md) under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). [Telmo’s notice](https://github.com/mesa-hills-research/telmo/blob/28e62eff971563947bbe2e803061409de1ff84ce/NOTICE) describes converted packs. [The Rust importer](../../src/speech.rs) checks the original GGUF and tokenizer hashes. The tested repacked file’s SHA-256 was `a0deeb5ece236fda043fd669f8e1114832f7b0707f19041c85066bd5a51af848`. |
| Local reasoning | [Qwen3-0.6B](https://huggingface.co/Qwen/Qwen3-0.6B) and [Qwen3-1.7B](https://huggingface.co/Qwen/Qwen3-1.7B) list [Apache-2.0](https://www.apache.org/licenses/LICENSE-2.0). The local GGUF data matched the [0.6B](https://ollama.com/library/qwen3:0.6b) and [1.7B](https://ollama.com/library/qwen3:1.7b) package manifests by SHA-256. Both manifests supplied the same Apache-2.0 license layer. No external inference service was launched. |

The generated `PACKAGES.txt` index links each reviewed package to its license text. A common Apache license covers the registry Frink crates and a common MIT notice covers the objc2 family, whose registry archives omit individual license files. Review upstream SDK terms, additional model variants, branding and the actual contents of each distribution before public release.

## Upgrades and limits

1. Compare `--list` output against the previous reviewed build. Inspect every changed feature, manifest, build script, macro, foreign declaration, embedded object, dynamic loader and process invocation. Check both targets and the actual compiler host.
2. Recheck resources, notices and local CPU behavior. Update the reviewed SHA-256 constants in the Rust audit only after this review. The tool has no automatic baseline update.
3. Run tests and both builds again. Compare imports against the platform tools and repeat the audit against the packaged executable paths.

[Mach-O load commands](https://github.com/apple-oss-distributions/xnu/blob/main/EXTERNAL_HEADERS/mach-o/loader.h) and [PE imports](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format) are checked directly in Rust. The reader supports thin 64-bit Mac executables and PE32+ x64, and rejects unsupported delayed imports. A known shader signature or an unreviewed direct import fails the check.

The graph hash covers Cargo’s unpacked dependency source files except its generated `.cargo-ok` marker. Local adapter text and the lockfile normalize line endings. Use a clean cache. The check runs after compilation and relies on trusted source, toolchain and build configuration. It cannot sandbox a hostile build script, detect every dynamically loaded library, validate every instruction, prove a binary came from a given source tree, or attest all paths through an optional external tool. Executables the user deliberately runs from a terminal are outside the application dependency graph.
