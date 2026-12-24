# One build number for Mac and Windows

Say **“What build are you?”** to see the platform, build number and short source revision in the orb. The spoken answer omits file paths and the revision. BurnOS reads the identifier compiled into its own executable. The question works offline and makes no claim about the current GitHub branch. Unmarked development builds report that they have no embedded number.

## Prepare the source

Both desktop targets share the root Cargo workspace and lockfile. Keep separate directories for each numbered pair, for build caches and for the installed app. Leave earlier pairs intact for comparison. Share source through Git. Keep models, signed packages, profiles, credentials and machine-specific test evidence outside Git.

Use a clean checkout of the intended branch with its tests passing. For concurrent work, export the exact published commit into an isolated build directory. Use a fresh number for each pair. On an Apple silicon build host, set `BUILD_NUMBER` to that number and follow the [Mac setup](../GETTING_STARTED.md), [Windows linker setup](../WINDOWS_RELEASE.md) and [offline dependency audit](DEPENDENCIES.md) first. Check the local revision against the remote before staging.

```sh
set -eu
branch=$(git branch --show-current)
test -n "$branch"
test -z "$(git status --porcelain)"
revision=$(git rev-parse HEAD)
test "$revision" = "$(git ls-remote --exit-code origin "refs/heads/$branch" | cut -f1)"
export BURNOS_BUILD_ID="BurnOS2:${BUILD_NUMBER:?set a new build number}:${revision}"'!'
export MACOSX_DEPLOYMENT_TARGET=14.4
cargo build --offline --locked --release --bin burnos --bin package
cargo build --offline --locked --release --bin burnos --target x86_64-pc-windows-gnullvm
cargo run --offline --locked --bin audit -- --binary target/release/burnos --binary target/x86_64-pc-windows-gnullvm/release/burnos.exe --notices dist-licenses
```

The identifier contains a positive decimal number and the full lowercase Git commit ID. Cargo tracks changes to the compile-time variable. The packager checks the executable's target and embedded identifier against the one used to compile the package tool. It refuses to pair a marked executable with an unmarked tool. A normal local development build can still omit the variable.

## Stage and check the pair

Use the same [models and memory staging folder](../GETTING_STARTED.md) for both. For the optional interactive browser, set [BURNOS_BROWSER_STAGE](BROWSERS.md#package-the-live-browser) before assembling either package. Export notices into a new directory per build. The following example uses ad hoc signing for local testing.

```sh
out="dist/$BUILD_NUMBER"
mkdir -p dist
mkdir "$out"
target/release/package mac target/release/burnos models dist-licenses ../memory-stage "$out/BurnOS.app" "$BUILD_NUMBER"
target/release/package windows target/x86_64-pc-windows-gnullvm/release/burnos.exe models dist-licenses ../memory-stage "$out/BurnOS-Windows-x64" "$BUILD_NUMBER"
codesign --force --sign - "$out/BurnOS.app"
codesign --verify --deep --strict "$out/BurnOS.app"
target/release/package verify-pair "$out" "$BURNOS_BUILD_ID" > "$out/pair.tmp"
mv "$out/pair.tmp" "$out/pair.json"
```

`verify-pair` checks both linked executables, the generated Mac build number and both package metadata files. It emits a JSON record with post-signing SHA-256 hashes. A matching ID helps detect accidental version drift. It cannot authenticate the source, prove a clean build or validate the bundled services. Audit the final binaries and compare their resources with the reviewed staging inputs.

## Report what is actually running

Record the local commit and GitHub ref, CI status if available, staged pair, installed version and running process separately. A push or a package check does not change the installed app. An ad hoc rebuild can lose effective Accessibility authorization even when an older entry remains enabled. On macOS, run `packaging/install-mac.sh dist/$BUILD_NUMBER/BurnOS.app` to replace `~/Applications/BurnOS.app` cleanly, ad-hoc sign and verify it, reset stale Accessibility TCC state via `tccutil`, and refresh LaunchServices; then open `~/Applications/BurnOS.app` and say **“open accessibility settings”** to re-enable BurnOS once. Check the running process and test a disposable target with permission.

Keep the release check open until both native platforms demonstrate a spoken orb request, exact target preview, interruption before dispatch, fresh target evidence and new approval on resume, and a single verified effect. A cross-build can establish linkability. Interactive checks require the corresponding machine.
