# BurnOS 2.0 notices

The [MIT license](LICENSE) covers original BurnOS code. Each distribution must include the licenses for its resolved dependencies, embedded speech data and model files. The [Rust audit tool](src/bin/audit.rs) generates a notices tree and a package index. Follow [the dependency review](docs/v2/DEPENDENCIES.md) to verify the build and export these files.

The desktop app calls OS facilities through Rust bindings. SDKs, system fonts and operating system components retain their own terms. Users supplying models or connecting services are responsible for the terms of those choices.

The [feature inventory](docs/v2/SOURCES.md) records design references. Reviewing a project does not imply bundling its code or receiving rights to distribute its assets. See [the previous release line](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/THIRD_PARTY_NOTICES.md) for the earlier desktop distribution.

## Reformed Agent

BurnOS adapts selected Rust code and algorithms from [Reformed Agent at 55c5449](https://github.com/yungSNAT/reformed-agent/tree/55c54496cd0cc8c1352593de6758a9d0cb9f23b0). See [the original MIT license and fork notices](packaging/source-licenses/Reformed-Agent.txt) and the [implementation map](docs/v2/REFORMED.md). The packager embeds these notices on macOS and Windows. The upstream runtime, provider accounts and private state are separate from BurnOS.

## OpenSkyDrive

The [screen guidance renderer](src/ui/overlay.rs) adapts the caption and annotation concepts from [OpenSkyDrive revision 4c9cf94](https://github.com/OpenSkyDrive/openskydrive/tree/4c9cf94161d269be00ad39b0f9fd826a53b798ab/crates/osd-overlay). Both platforms include the [MIT notice](packaging/source-licenses/OpenSkyDrive.txt).

## Memory service

The private [Mnemosyne service](docs/v2/MEMORY.md) includes [Mnemosyne and its Rust extension](https://github.com/onfire7777/Mnemosyne/tree/89d3488b22d0da992f6bfe1bd6d0008e19b68592) under Apache-2.0. It carries its own license, CPython license, Rust crate notices, platform-dependent runtime libraries and installed package licenses. See `Notices/MNEMOSYNE.txt` and the `mnemosyne` directory in the distribution. Verify redistribution terms for each platform and the model weights before any public release.
