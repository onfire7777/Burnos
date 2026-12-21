# BurnOS 0.27 behavior checks

[Feature map](SOURCES.md) · [Plan](PLAN.md) · [Rust regression cases](../../tests/legacy.rs)

The first migration checks cover the original orb, spoken controls, a disposable text field and two synthetic speech recordings. They run through the Rust router, renderer and recognizer. No live microphone, production account, saved credentials or user window is involved.

## Reference versions

The [Windows source](https://github.com/onfire7777/Burnos/tree/fffce3370c91e6aef34798e32a56e3b0c794fd6d) is pinned to `fffce3370c91e6aef34798e32a56e3b0c794fd6d`. The separate **mac.15 source** is pinned to the local `macos-port` commit `ec6a94e939bdba4b0e6c35208b29529a8a20dcff`. GitHub did not resolve that commit on review. Mac line numbers below refer to that object. In a checkout containing the Mac commit, inspect a range with e.g. `git show ec6a94e939bdba4b0e6c35208b29529a8a20dcff:tests/mac_command_tests.cpp | nl -ba | sed -n '501,518p'`. The recorded install was mac.12. The tests here do not launch either old installation.

The two `orbwidget.cpp` files are identical (SHA-256 `89eecd53701b4c90c96dff62fe4e6fd1ddecb2df01f942af8f99ef63bf1217b7`), as are their headers. Other paths diverge. For dictation stops, follow the Mac parser's complete-request rule. The Windows stem matcher can stop on a mere mention.

The [Rust Anything migration guide](https://github.com/erkamyaman/rust-anything/blob/8b704046dfdbdc4e989d02d94a73770cf33567af/skills/rust-anything/whole-app.md#3-record-the-whole-app) informed this split between frozen inputs, observable outputs and unresolved behaviors. Its [support table](https://github.com/erkamyaman/rust-anything/blob/8b704046dfdbdc4e989d02d94a73770cf33567af/docs/STATUS.md#L207-L224) covers process-level recording for C++ without a C++ function adapter. A command's exit status cannot tell whether a spoken stop typed into an editor. These checks use Rust integration tests with an observed output buffer. No CLI bridge, language parser, legacy application library or automatic equivalence certificate is part of the build.

## Run the checks

```sh
cargo test --locked --test legacy
```

Two additional tests require a local Parakeet TDT v3 pack and the tracked synthetic Kokoro recordings from `tests/fixtures` in the pinned Mac source. With those paths set, include them explicitly.

```sh
BURNOS_SILERO=/path/to/silero.bin \
BURNOS_TEST_PACK=/path/to/parakeet.pack \
BURNOS_LEGACY_FIXTURES=/path/to/BurnOS-Mac/tests/fixtures \
cargo test --locked --test legacy -- --include-ignored --nocapture
```

At the first Apple Silicon checkpoint, all 16 cases passed with the optional fixtures enabled. The initial 14 also passed in the optimized build before the two caption and hint cases were added. The Windows x64 target passed a compile check only.

The tests verify both files' SHA-256 before using them. The waveform data and models stay outside this repository. Tests create isolated temporary profiles and direct typing to an in-memory editor.

### Why both recording paths matter

The original Mac test `tests/mac_command_tests.cpp:1109–1136` expects a recording beginning with the configured name to stop dictation without inserting any text. A full-file decode initially produced “Silver Carmet, STARP Transcription.” The exact words are diagnostic. Success means dictation ended, the editor contains only the previous sentence and neither phrase went to chat. The first test replays the pair twice, including the blue notebook sentence. It also rejects empty and nonfinite audio.

A full-file pass missed a second failure. The 300 ms endpoint clipped the original 2.83 s waveform to 43,200 samples at 16 kHz. One of four offsets yielded “Stop transcription and” on the isolated second decode. The control checker correctly rejected the extra word, so the malformed primary text reached the editor. Replaying through [the Silero speech segmenter](../../src/vad/mod.rs) tests the complete sample at 0, 5, 10 and 15 ms offsets within a 20 ms frame. The retry now appends 1,600 digital zeros, with no extra wait for microphone input. Only an unambiguous matching command may replace the primary result. This preserves the Mac guard in `mainwindow.cpp:271–344` and single-pause check in `sttengine.cpp:1846–1918`.

This is a synthetic two-recording sample on one machine. It does not measure general speech accuracy, echo rejection, room noise or the time to hear an answer.

## What the cases check

| Reference | Checked outcome |
|---|---|
| [Palette and clock](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L29-L190), [live paint path](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L381-L557) | Independently sample the outer atmosphere at ticks 25, 53 and 90 in six states. The calculation includes the 1.18 bleed, two halos, five moving lights, pulse, shimmer and glow. Each premultiplied channel must be within five byte levels of the floating-point reference in the tested annulus. The allowance covers eight rounded additive layers and radial lookup quantization. The center, path edges and native compositing still need a visual comparison. |
| [Speech ring](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L475-L488), [work indicators](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L870-L919) | A playback level makes a narrow peak around the entire ring. Microphone input alone does not. Two opposing 50° arcs rotate on a faint track, remain visible after 20 idle ticks and clear by 34. Background work leaves the center free for foreground status. |
| [Full frame clear](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L386-L400) | A short caption following a longer one must look exactly like a freshly rendered short caption at 1×, 1.25× and 2×. The old UI used the orb alone. This extends its clean-frame property to contextual cards. |
| [Preferences](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/settings.cpp#L257-L311), Mac `tests/mac_settings_tests.cpp:69–133` | Default 210, clamp to 140–320, initial pin, no saved position, valid origin (0, 0), pin toggle, volume endpoints, long pause and restart persistence. |
| [Local commands](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L40-L214), [commands while muted](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L1299-L1422), Mac `tests/mac_command_tests.cpp:501–527,648–680,715–734` | Polite mute and unmute requests, settings and recognizer variants work without a chat model. Mute preserves silence for room speech. Opening preferences preserves mute or wake wait. A replacement wake name excludes the old one. Explicit read-back speaks only the latest dictation. |
| [Literal typing](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L1705-L1779), Mac `tests/mac_command_tests.cpp:604–647` | Requests and completion phrases end typing. Questions, negations, quotes, app names, punctuation, case, accents and emoji survive. The editor receives one trailing space per utterance. Voice mute ends typing. A click can pause and resume it. Stop during that pause still ends typing. |

## Remaining desktop checks

These are independent test obligations. A passing headless suite does not establish any of these user actions on a physical device.

| Surface | Reference behavior and next check |
|---|---|
| Position and pointer | [Windows hit testing](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L1566-L1621), [click and drag](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L696-L775), Mac `mainwindow.cpp:46–64,646–655,1159–1208,1797–1818`. Keep the center fixed during odd/even resizes, clamp at available right and bottom edges and retrieve the orb when a monitor disappears. Verify transparent corners pass through at mixed DPI, dragging never toggles mute and right click exposes settings and exit. Mac also exposes paired Windows connection. |
| Interruptions | [Click and barge-in](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L558-L606), [double-stop](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L1424-L1471). First release toggles immediately. Second press restores the prior mute state, interrupts all pending audio and jobs, and shows red for two seconds. Verify actual playback silence, late callbacks and no stale input in a disposable editor. A click to resume must never replay previously muted room audio. See Mac `sttengine.cpp:1821–1844`. |
| Foreground status | [Hints and setup](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/orbwidget.cpp#L599-L694). Verify setup progress or indeterminate arc, error, listening, preparing, thinking or typing and muted in turn. Check fades, legibility over light and dark apps and the absence of idle text. Check the green dictation, amber waiting and two-second stop states at all supported sizes. |
| Voice detection and identity | [Input thresholds and guard times](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/sttengine.cpp#L39-L150), [wake window](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L216-L229), [sleep conditions](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L896-L928). The original uses 320 ms pre-roll, 250 ms minimum speech, 30 s cap, Silero, Zipformer, optional speaker enrollment, an 8 s follow-up window and a 35% relative loudness floor. Exercise soft and overlapping human voices, playback echo, permission denial, unplug and reconnect. Transcript matching and RMS cannot establish identity. |
| Hold to dictate | [Shortcut watcher](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/mainwindow.cpp#L526-L550), Mac `tests/mac_command_tests.cpp:735–751,931–1110`. Verify platform-specific modifiers, registration conflicts, a 300 ms minimum hold, releasing any modifier, a missed release, repeated press, settings interruption and stale write cancellation. The held path types literally, including words that would be commands in continuous dictation. |
| Output and accounts | [Original settings rows](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/settingsdialog.cpp#L762-L911), [provider choices and limits](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/settings.cpp#L50-L77), Mac `tests/mac_command_tests.cpp:681–714,835–888`. Verify protected entry, sign-in refresh, provider failure, independently selected talking and working models, answer budget (previously 256–4,000, default 1,200), browser choice and integrations. Exercise all voices before claiming equivalence to the eleven original Kokoro options. |
| Developer controls | [Original diagnostic options](https://github.com/onfire7777/Burnos/blob/fffce3370c91e6aef34798e32a56e3b0c794fd6d/main.cpp#L28-L101), Mac `main.cpp:55–149`. Model preparation, icon export, voice and VAD probes, talk/context/web inspection, window capture and timed shutdown are separate from spoken commands. Rust uses isolated profiles, replay, pack, synthesize, transcribe and preview. Old CLI flags and environment variables have no compatibility guarantee. |

### Defaults that change the experience

[Local voice](LOCAL_VOICE.md) documents the integrated detector and eleven neural voices. The current 700 ms endpoint keeps the older 300–3,000 ms adjustment range. The regression set now includes preview, saving a voice, speech rate, input closure and migrating the first alpha profile.

At the initial Rust replay, the local profile used a 300 ms endpoint (range 140–3,000), 200 ms pre-roll, 80 ms minimum loud audio and a 25 s cap. The previous default endpoint was 1,000 ms (range 300–3,000). The local default speech volume was 72% with three embedded voice choices. The previous volume was 100%. Test interrupted sentences, natural pauses, rapid “mute” and false activation rates before deciding which defaults to ship. Startup uses an isolated local profile, with no dependency on old provider credentials.
