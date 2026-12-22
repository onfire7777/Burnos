# Contributing to BurnOS

Begin with the [setup guide](docs/GETTING_STARTED.md) and [migration cases](docs/v2/LEGACY.md). Use fictional data and a disposable workspace.

1. Describe the user-visible behavior and reproduce the issue before changing it.
2. Keep the shared implementation, tests and build tools in Rust. Audit dependency features and transitive build scripts on both desktop targets.
3. Run formatting, the relevant tests, a release build and the [dependency audit](docs/v2/DEPENDENCIES.md). Test the actual voice action or document the missing hardware check.
4. For speed changes, measure the same workload on the same hardware before and after. Keep correctness checks and show regressions alongside improvements.
5. Include the revision, platform, Rust version, model ID, test case and result in the review. Remove personal paths, accounts, keys, audio, transcripts and memory records.

For shared desktop builds, [verify the Mac and Windows pair](docs/v2/BUILDS.md) before announcing a build number. Keep weights, private configuration, binary builds and profiles out of Git. Contributions are licensed under this repository’s [MIT license](LICENSE). Preserve third-party notices.
