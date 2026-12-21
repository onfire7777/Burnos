# BurnOS 2.0 notices

The [MIT license](LICENSE) covers original BurnOS code. Each distribution must include the licenses for its resolved dependencies, embedded speech data and model files. The [Rust audit tool](src/bin/audit.rs) generates a notices tree and a package index. Follow [the dependency review](docs/v2/DEPENDENCIES.md) to verify the build and export these files.

The desktop app calls OS facilities through Rust bindings. SDKs, system fonts and operating system components retain their own terms. Users supplying models or connecting services are responsible for the terms of those choices.

The [feature inventory](docs/v2/SOURCES.md) records design references. Reviewing a project does not imply bundling its code or receiving rights to distribute its assets. See [the previous release line](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/THIRD_PARTY_NOTICES.md) for the earlier desktop distribution.

## Memory service

The private [Mnemosyne service](docs/v2/MEMORY.md) includes [Mnemosyne and its Rust extension](https://github.com/onfire7777/Mnemosyne/tree/89d3488b22d0da992f6bfe1bd6d0008e19b68592) under Apache-2.0. It carries its own license, CPython license, Rust crate notices, platform-dependent runtime libraries and installed package licenses. See `Notices/MNEMOSYNE.txt` and the `mnemosyne` directory in the distribution. Verify redistribution terms for each platform and the model weights before any public release.
