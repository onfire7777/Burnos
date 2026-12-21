# Local voice in BurnOS 2.0

Say **“Restart setup”** to hear the opener. Say **“Show voices”**, **“Preview Bella”**, then **“Keep this voice”** or **“Cancel preview”**. Try **“Speak faster”**, **“Normal speed”**, **“Set pause to seven hundred milliseconds”** and **“Show microphones”**. An input device is selected from the last displayed list by number. Switch back with **“Use default microphone”**.

[Build](../GETTING_STARTED.md) · [Earlier behavior](LEGACY.md) · [VAD details](../../rust/research/vad.md) · [Kokoro implementation](../../rust/research/voice.md) · [Licenses](DEPENDENCIES.md)

## The path through the app

| Stage | Implementation and evidence |
|---|---|
| Capture | [Capta and audio worker](../../src/voice.rs) request 20 ms of mono input at 16 kHz. Input and output have separate generations. Stale audio and device events are discarded. Muting allows local resume. Closing the microphone persists across launches. |
| Voice activity | [Silero 6.2](../../src/vad/mod.rs) uses the previous 885,098-byte model. Rust evaluates 32 ms steps with recurrent state, 320 ms pre-roll, 250 ms minimum voice and a 30 s maximum phrase. Default opening probability is 0.40. The pause is adjustable from 300 to 3,000 ms. |
| Recognition | [Parakeet TDT v3](../../src/speech.rs) runs on a worker. This uses the same model family as the original through a different CPU pack. A bounded second pass recovers an ambiguous dictation stop after a single pause. Literal dictation stays out of chat. |
| Routing | [The harness](../../src/harness.rs) handles ordinary controls locally before model calls. While speech playback overlaps input, the decoder permits only a short stop or mute list. A model reply cannot confirm an action. |
| Pronunciation | [English](../../src/phonemes.rs) selects American or British pronunciation from the voice. It converts the [Misaki symbols](https://github.com/hexgrad/misaki/blob/main/EN_PHONES.md) into the [older IPA vocabulary](https://huggingface.co/hexgrad/kLegacy/blob/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19/kokoro.py#L75). A flap, diphthong or affricate can change what a short command sounds like. |
| Speech | [The Rust decoder](../../src/kokoro/mod.rs) loads the original English v0.19 weights and all eleven styles. It parses the required tensors from the ONNX file. It does not execute an ONNX graph. [The speaker](../../src/speaker.rs) emits 24 kHz mono clauses. [Playback](../../src/voice/playback.rs) can start while the next clause is still rendering. |
| Startup | Packaging pre-renders fixed onboarding and voice selection phrases. A changed speed or mismatched prompt bypasses those clips. Personalized responses stay in memory. The model loads off the UI thread. |

Original speaker order is Original, Bella, Nicole, Sarah, Sky, Adam, Michael, Emma, Isabella, George and Lewis. “Use voice one” returns to the original default. The early development profile used a volume of 72 percent. The app retains it and existing volume choices. “Set volume to one hundred” matches the previous application’s default level.

## Why 700 ms

The first Rust build ended phrases after 300 ms of low amplitude. With Silero, 300 ms split both prior application recordings at all four callback phases. At 400 and 500 ms the detector still split seven of the eight cases. At 700 ms all 576 combinations of gain, alignment and recorded input survived. The old default was one second. These comparisons support a development default. They cannot establish a population-wide optimum or an end-to-end latency claim.

Simulated playback uncovered a second problem. An abrupt cutoff could reopen the detector on the speaker’s own tail. After a 120 ms playback guard, the detector now checks up to five additional 32 ms steps for residual echo. The test admitted 180 immediate replies and rejected 576 simulated cutoffs. Loud echoes can still obscure someone trying to interrupt, especially when the acoustic return reaches 20% or higher in these simulations. Recheck with real microphones, headphones and rooms.

## How to check speech quality

Run these in the repository root with the pinned models and the two original [fixture hashes](../../tests/vad.rs). The original Mac fixture checkout is separate. These tests use recordings only.

```sh
export BURNOS_MODELS="$PWD/models"
export BURNOS_TEST_PACK="$BURNOS_MODELS/parakeet.pack"
export BURNOS_QWEN="$BURNOS_MODELS/qwen3.gguf"
export BURNOS_PARAKEET="$BURNOS_TEST_PACK"
export BURNOS_KOKORO="$BURNOS_MODELS/kokoro"
export BURNOS_SILERO="$BURNOS_MODELS/silero.bin"
export BURNOS_LEGACY_FIXTURES=/path/to/BurnOS-Mac/tests/fixtures
cargo test --locked --release --lib --test legacy --test vad -- --include-ignored --test-threads=1
cargo run --release --locked --bin burnos -- voice af sample.wav "I hear you. You’re ready to go."
cargo run --release --locked --bin burnos -- transcribe "$BURNOS_TEST_PACK" sample.wav
cargo run --release --locked --bin burnos -- rehearse 6 sample.wav
cargo run --release --locked --bin voice_check -- "$BURNOS_MODELS" > voice-results.tsv
cargo run --release --locked --bin voice_check -- "$BURNOS_MODELS" --replay sample.wav
```

The decoder tests use fixed IDs. The [full-text test](../../src/speaker.rs) goes through the dictionary and neural front end, waveform generation and Parakeet. This distinction caught “Open sangs” in Michael’s voice. The newer [pronunciation library](https://github.com/Awakened-Labs/loqui/blob/717691aadf67408c85d87dc33e5d1d77b2ea4b4d/crates/loqui-g2p/src/en.rs#L1190-L1191) used an uppercase T for the flap. Restoring the IPA tap recovered the words with and without punctuation. Expanding the two affricates fixed “Check the battery” across all voices.

On the M1 Pro, a development comparison of 12 phrases across 11 speakers moved from 102 to 111 exact normalized matches out of 132, with no loss on previously matched cases. An expanded sample of 19 phrases across the same voices reached 182 of 209. Most errors were extra words at the end. The British voices were more affected. Appending half a second of digital silence before recognition raised the result to 203 but also introduced two new errors. That padding was diagnostic only. A transcript cannot establish perceived naturalness or speaker identity.

The shared [voice check](../../src/bin/voice_check.rs) reproduced both totals, then replayed every clip through Silero at the default 700 ms pause. It rendered signed 16-bit PCM at 24 kHz, resampled to 16 kHz and fed 20 ms frames with room for the detector to open and release. All 209 clips produced one segment each. Of these, 206 matched after ignoring punctuation, case and the distinction between fifty and 50. Emma's “Start a task” was heard as “Started asking”. Isabella's “Open settings.” gave an empty transcript and George's “Join the call” became “Join the coal”. The seven American voices and Lewis matched all 19 prompts each. Median recognition was 111 ms, p95 was 142 ms and the slowest was 173 ms on this run. Recognition excludes voice synthesis and the time to capture each phrase. This is a fixed synthetic corpus. It does not test physical microphones, accents, room noise, or user preference.

Parakeet can render spoken “blue green” as “blue-green”. The [approval parser](../../src/harness/reading.rs) accepts a space or a hyphen between the same two exact color words. The challenge changes between consecutive reviews. All 64 ordered pairs passed a synthetic Kokoro, Silero and Parakeet replay in the default voice. Reversed colors, extra words and partial phrases are separate negative tests. Spoken challenges do not verify the speaker’s identity.

The first-run greeting, preview and selected-voice confirmation each recovered the intended words across the eleven voices in separate development replays. Timing measurements in [the speech notes](../../rust/research/voice.md) exclude real speaker buffering. A physical Windows run and a blinded listening comparison remain open.

## Agent commands and pronunciation

Run `cargo run --release --locked --bin voice_check -- "$BURNOS_MODELS" --agents` for nine phrases with each of the eleven voices. This includes “Read the first agent”, “Redirect the first agent to find Canary”, “Read task twenty three”, “I read the letter yesterday” and ordinary speech. The [Rust pronunciation layer](../../src/phonemes.rs) keeps American long vowels before a voiced d, gives the first syllable of “redirect” its full length and reduces stress on Michael’s opening “read”. Past-tense “read” keeps the short vowel. No second decoder pass is needed.

| Same synthetic clips on the M1 Pro | Raw | Trailing silence | Production speech detector |
|---|---:|---:|---:|
| 99 agent and control phrases before | 75 | 87 | 83 |
| 99 after | 86 | 96 | 99 |
| Original 209 phrases before | 182 | 203 | 206 |
| Original 209 after | 182 | 203 | 206 |

The score requires the complete normalized transcript. The production column also requires exactly one utterance. The same three original clips still missed. “Twenty three”, “twenty-three” and “23” count as the same number. These results measure synthetic intelligibility through local recognition. They do not establish accuracy with a room microphone or human listening preference. The [voice task exercise](../../tests/agents.rs) separately checks what those recognized words do.
