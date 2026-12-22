# Local voice in BurnOS 2.0

Say **“Show voice diagnostics”** to see the previous spoken request’s path to the orb. In name mode, start with “BurnOS.” The card shows the time from the estimated end of speech through the wait for quiet, the decoder queue, recognition or reuse of an exact preview, intent routing and delivery to the app. Delivery ends when the app receives the turn. A model response, first displayed frame, action and spoken reply can take longer. Preview work that overlapped the wait for quiet does not count twice.

The counters show how many turns lacked a required name, addressed another assistant, yielded no clear words, or hit an input or decoding error. They describe decisions on captured audio and cannot tell whether the microphone missed speech entirely. The diagnostic meter keeps counts and durations in memory for this session. It stores no audio, recognized words or device names. Say **“Clear voice diagnostics”** to reset it.

Say **“Restart setup”** to hear the opener. Say **“Show voices”**, **“Preview Bella”**, then **“Keep this voice”** or **“Cancel preview”**. Try **“Speak faster”**, **“Normal speed”**, **“Set pause to seven hundred milliseconds”** and **“Show microphones”**. An input device is selected from the last displayed list by number. Switch back with **“Use default microphone”**.

[Build](../GETTING_STARTED.md) · [Earlier behavior](LEGACY.md) · [VAD details](../../rust/research/vad.md) · [Kokoro implementation](../../rust/research/voice.md) · [Licenses](DEPENDENCIES.md)

## The path through the app

| Stage | Implementation and evidence |
|---|---|
| Capture | [Capta and audio worker](../../src/voice.rs) request 20 ms of mono input at 16 kHz. Input and output have separate generations. Stale audio and device events are discarded. Muting allows local resume. Closing the microphone persists across launches. |
| Voice activity | [Silero 6.2](../../src/vad/mod.rs) uses the previous 885,098-byte model. Rust evaluates 32 ms steps with recurrent state, 320 ms pre-roll, 250 ms minimum voice and a 30 s maximum phrase. Default opening probability is 0.40. The pause is adjustable from 300 to 3,000 ms. |
| Recognition | [Parakeet TDT v3](../../src/speech.rs) runs on a worker. This uses the same model family as the original through a different CPU pack. A bounded second pass recovers an ambiguous dictation stop after a single pause. Literal dictation stays out of chat. |
| Routing | The [local English model](INTENT.md) runs on the recognizer worker. It predicts an intent, its arguments and up to two assignments. Explicit stop, mute, literal dictation and approval remain local controls. [Interruptions](#talk-over-a-reply) have their own shorter path. |
| Pronunciation | [English](../../src/phonemes.rs) selects American or British pronunciation from the voice. It converts the [Misaki symbols](https://github.com/hexgrad/misaki/blob/main/EN_PHONES.md) into the [older IPA vocabulary](https://huggingface.co/hexgrad/kLegacy/blob/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19/kokoro.py#L75). A flap, diphthong or affricate can change what a short command sounds like. |
| Speech | [The Rust decoder](../../src/kokoro/mod.rs) loads the original English v0.19 weights and all eleven styles. It parses the required tensors from the ONNX file. It does not execute an ONNX graph. [The speaker](../../src/speaker.rs) emits 24 kHz mono clauses. [Playback](../../src/voice/playback.rs) can start while the next clause is still rendering. |
| Startup | Packaging pre-renders fixed onboarding and voice selection phrases. A changed speed or mismatched prompt bypasses those clips. Personalized responses stay in memory. The model loads off the UI thread. |

Original speaker order is Original, Bella, Nicole, Sarah, Sky, Adam, Michael, Emma, Isabella, George and Lewis. “Use voice one” returns to the original default. The early development profile used a volume of 72 percent. The app retains it and existing volume choices. “Set volume to one hundred” matches the previous application’s default level.

## Why 700 ms

The first Rust build ended phrases after 300 ms of low amplitude. With Silero, 300 ms split both prior application recordings at all four callback phases. At 400 and 500 ms the detector still split seven of the eight cases. At 700 ms all 576 combinations of gain, alignment and recorded input survived. The old default was one second. These comparisons support a development default. They cannot establish a population-wide optimum or an end-to-end latency claim.

Simulated playback uncovered a second problem. An abrupt cutoff could reopen the detector on the speaker’s own tail. After a 120 ms playback guard, the detector now checks up to five additional 32 ms steps for residual echo. The test admitted 180 immediate replies and rejected 576 simulated cutoffs. In that first detector, loud echoes could obscure an interruption, especially at a return of 20% or more.

## Sharing the room

Open conversation is the default. Say **“Only respond when I say your name”** to require “BurnOS” or “Hey BurnOS” on each request. A chosen wake phrase replaces the default. Say **“BurnOS, listen normally”** to switch back. If speech recognition misses the name, Shift-click the orb. This keeps mute and microphone-off settings intact.

A name said on its own leaves room for one request. Start speaking within 2.75 seconds of the end of the name. Recognition can take longer without losing that pause. Say a confirmation and the name together in the same utterance. A split address never grants approval. Stop and mute remain available. Dictation still accepts literal words. BurnOS ignores speech addressed directly to another assistant such as “Hey Skydive” during normal conversation. Without an address it cannot reliably tell whom you intended to speak to.

“What time is it?” and simple whole-number arithmetic can be answered locally, even with background tasks running. “Remember the word maple for my next question” keeps one word in the current process for one accepted follow-up, for at most five minutes. Try “What was the word?” or “Spell it.” This ephemeral cue stays out of Mnemosyne and saved conversation history.

## Talk over a reply

While BurnOS is explaining something, say **“What is the capital of Japan?”** The speaker should stop and you should hear a new answer. The temporary answer uses your local chat model even if you selected cloud chat for ordinary turns. The indicator reads **Answering locally · Unsaved**. This is a single general question. For a follow-up about your conversation or memory, say **“Stop talking”**, wait for silence, then ask. This also works when checking a review card. **“Stop everything”** cancels work.

**“No, no, no, stop”** interrupts a question and cancels that review when recognized. Watch for the acknowledgment. Cutting the sound takes less evidence than cancelling the review. A restricted second decode can recover a stop from an ambiguous short overlap. An alternate decode can never approve, answer a question or start work.

[The player](../../src/voice/playback.rs) gives the input worker the actual volume-adjusted speaker samples. The callback only reads a generation number. [Rust echo cancellation](../../src/voice/echo.rs) runs [Sonora AEC3](https://github.com/dignifiedquire/sonora/tree/1632d47c1e77d0857f9145bd175134b348541e11/crates/sonora-aec3) on 4 ms blocks. It keeps the last 120 ms of raw input and searches up to 440 ms back in the render stream when the detector sees a possible interruption. A strong match on three of the four loudest frames suppresses the onset. When almost no speaker audio reaches the microphone, keep the original waveform after calibration. After the 120 ms playback guard, retain linear echo subtraction alone for up to 280 ms to avoid losing quiet words. With no reference the original detector and restricted stop vocabulary still work. Audio gaps and device changes discard the filter state.

A detected interruption can silence the player before transcription. Only a [recognized question](../../src/voice/interruption.rs) from a filtered interruption can open the [separate local answer path](../../src/harness/interruption.rs). Its single-use receiver has no tool handler, cloud connection, chat history or Mnemosyne access. There is no task or transcript entry. Dictation, approvals, memory changes and model connection steps take precedence. Give commands and confirmation phrases in a fresh turn. The model may mishear a question or give a wrong answer. Unknown phrases can interrupt speech without producing a reply.

Frames carry the ID of the reply playing when the input was captured, including the short echo tail. An automatic interruption can stop that same reply once. A late frame from a prior input or reply cannot stop a replacement. An explicit stop still works independently of the acoustic detector.

The recording input uses timestamps from the WAV sample clock. The [paused-address replay](../../src/voice/duplex_tests.rs) includes two seconds of inserted silence. Scheduling each frame independently used to stretch the measured gap from 2.404 to 3.032 seconds in a traced run, outside the 2.75-second window. Scheduling from a fixed origin restored the 2.404-second interval. Microphone input still uses the real capture callback clock.

### Simulated playback on an M1 Pro

[Tests](../../src/voice/duplex_tests.rs) compare the same synthesized voices, noise, reflected sound, timing and detector with and without the reference. The 144 near-voice trials combine two phrases, two onset times, three playback delays from 48 to 270 ms, four return levels up to 50% and three timing shifts. A match requires the full normalized word sequence after Silero segmentation and Parakeet transcription. The legacy path could recognize the words of a question internally but suppressed the question before routing.

| Measurement | Original | With reference |
|---|---:|---:|
| Interruptions detected | 36/144 | 144/144 |
| “Stop talking” exact | 18/72 | 69/72 |
| “What is the capital of Japan?” exact | 12/72 | 69/72 |
| Median detected cut from injected waveform start | 300 ms | 240 ms |
| p95 / worst detected cut | 310 / 310 ms | 360 / 880 ms |

The latency rows include only detected interruptions. The original missed 108 cases. The slowest cuts were late enough to lose words. These timings exclude physical sound output and browser or provider traffic.

A separate 24-case replay mixed “No, no, no, stop” over a spoken task question. The earlier path accepted 6/24. The updated path cut 23/24 and recognized 21/24 cancellations. The median detected cut was 260 ms and the worst was 1,560 ms. The misses all involved a 270 ms playback return. These timings measure audio offsets in a simulation. Recognition and UI acknowledgment take additional time.

Four synthetic voices reading command and confirmation text produced zero interruptions or fresh turns in 480 speaker-only trials with delays up to 400 ms, including distorted returns. A separate set of 576 abrupt clip cutoffs produced zero new turns. The first full filter dropped two of 180 quiet short replies just after playback. Switching to linear subtraction for the tail restored both. A separate end-to-end replay mixed the Japan question over a spoken review example. BurnOS transcribed it, answered “The capital of Japan is Tokyo.” and synthesized the response. The profile serialized identically before and after, and a dry-run check with Mnemosyne 1.7.0 found no matching memory. These are simulated rooms. Physical microphones, human voices, headphones, device drift, Bluetooth and Windows playback need separate runs.

## How to check speech quality

Run these in the repository root with the pinned models and the two original [fixture hashes](../../tests/vad.rs). The original Mac fixture checkout is separate. These tests use recorded and synthesized voices only. Stage the [private test service](MEMORY.md#build-the-private-service) for the question and memory check.

```sh
export BURNOS_MODELS="$PWD/models"
export BURNOS_TEST_PACK="$BURNOS_MODELS/parakeet.pack"
export BURNOS_QWEN="$BURNOS_MODELS/qwen3.gguf"
export BURNOS_PARAKEET="$BURNOS_TEST_PACK"
export BURNOS_KOKORO="$BURNOS_MODELS/kokoro"
export BURNOS_SILERO="$BURNOS_MODELS/silero.bin"
export BURNOS_LEGACY_FIXTURES=/path/to/BurnOS-Mac/tests/fixtures
export BURNOS_TEST_MEMORY="$PWD/../memory-stage/mac/mnemosyne"
cargo test --locked --release --lib voice::duplex_tests -- --ignored --test-threads=1 --nocapture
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

Parakeet can render spoken “blue green” as “blue-green”. The [approval parser](../../src/harness/reading.rs) accepts a space or a hyphen between the same two exact color words. The challenge changes between consecutive reviews. The previous 64 pairs produced 63 misses across 1,408 synthetic clips, including “silver” becoming “Silva”. The new 70 ordered pairs use distinct words selected from a 3,168-clip calibration set with eleven Kokoro voices, two deliveries, Silero and Parakeet. The selected pairs matched in all 1,540 of their calibration clips. These results describe the selection set. A live microphone and independent speakers can differ. Reversed colors, extra words and partial phrases are separate negative tests. Spoken challenges do not verify the speaker’s identity.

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
