# Local response measurements

The measurements below use one M1 Pro Mac with 16 GB of memory. Timings depend on the model, host load and available memory. Each section measures one part of the interaction. An agent proposal stops at a review card. Nothing was approved, launched, typed or spoken during the text replay.

## December 22 · Voice decisions

An already supported, complete clock question, integer calculation, one-question word, settings request or model choice can skip the intent encoder. [The same local parsers](../../src/harness/answers.rs) still have to handle the request. The harness checks the current conversation, review, and privacy settings before acting.

[The benchmark](../../src/intent/speech_tests.rs) rotated nine fixed transcripts for 21 rounds after warmup, on this Mac with the packaged intent weights. The baseline used [9748f55](https://github.com/onfire7777/Burnos/commit/9748f55) plus the benchmark. Both versions used the release profile and the same test inputs.

| Request | Prior median | New median |
|---|---:|---:|
| Local time | 4.613 ms | 4.46 µs |
| Five plus three | 5.626 ms | 3.42 µs |
| Keep maple for one question | 6.827 ms | 2.13 µs |
| Open settings | 3.760 ms | 0.71 µs |
| Use agent model one | 5.679 ms | 0.88 µs |

[All measurements](measurements/voice-decision-m1-pro.csv) include the controls and slow samples. The app, task and conversation examples continued through the encoder. Their median times were similar or lower, but p95 increased on this run, from about 5.61 to 7.58 ms for opening an app, 13.61 to 27.54 ms for delegation and 9.52 to 13.78 ms for conversation. Other builds ran during measurement. These figures measure the routing decision alone. They exclude microphone capture, endpoint detection, recognition, task execution, chat and speech playback.

To reproduce, set `BURNOS_MODELS` to the packaged model directory and run `cargo test --release --locked --offline --lib warmed_voice_decisions_by_request -- --ignored --nocapture --test-threads=1`.

## December 21 · Reuse fixed model instructions

BurnOS used to process every token of its system instructions on each request. The Rust decoder now preserves the complete 32-token blocks common to the built-in header and the actual prompt. The talking and working models each have an independent prefix per loaded decoder. Check for the same token IDs before continuing. A request gets a private copy. No user messages, facts, tool results, audio or generated answers are part of this cache. Loading another model disposes of it.

The comparison isolates this change from subsequent chat formatting changes. Build 20002 at [5cf555f](https://github.com/onfire7777/Burnos/commit/5cf555f3f8ebf1c567a6813a12e59d48781cdf79) was the baseline. Both builds used the packaged Qwen3 0.6B file, the same CPU decoder and separate empty profiles. Run an optimized binary three times per variant, alternating the order within each pair. Median elapsed time from the start of each request to the final reply or review card in seconds follows.

| Request | Before | Cached |
|---|---:|---:|
| First agent proposal, Cargo test | 3.87 | 3.56 |
| Write sample.md | 4.31 | 0.88 |
| Delegate file counting | 3.78 | 0.60 |
| Repeat Cargo test | 3.76 | 0.62 |
| Repeat Cargo test | 3.85 | 0.61 |
| First chat question | 1.55 | 1.31 |
| Second arithmetic question | 1.95 | 1.24 |
| Explain a compiler | 2.58 | 2.15 |
| Ask about language | 2.56 | 2.38 |
| Agent after conversation | 3.14 | 0.62 |

Complete replay wall times were 32.18, 28.67 and 36.08 seconds before, and 18.00, 13.07 and 13.74 seconds after. The three-run median fell 57%. One paired run regressed on the compiler and language questions by 0.29 and 0.27 seconds. Both improved in the other two pairs. Cold calls still have to evaluate the header. The first exploratory run had a slower cold chat request as well. Repeated timings are useful here because decoded output alone cannot predict latency.

All proposals and visible answers matched across these six runs. Approval challenge words vary by design. One answer was wrong in both builds. The small model repeated its compiler definition on the language question. This prompted a separate change to use the model's actual conversation template. Do not interpret token equivalence as an answer quality measure.

```sh
cargo build --release --locked --bin burnos
target/release/burnos replay NEW_PROFILE_DIR MODELS/qwen3.gguf \
  'start an agent to run cargo test' cancel \
  'start an agent to write a file called sample.md with the text welcome' cancel \
  'start an agent to delegate counting the files' cancel \
  'start an agent to run cargo test' cancel 'start an agent to run cargo test' cancel \
  'What is two plus two?' 'What is three plus two?' \
  'What is a compiler? Answer in one sentence.' 'What language are we using?' \
  'start an agent to run cargo test' cancel
BURNOS_QWEN=MODELS/qwen3.gguf cargo test --release --locked --lib shared_prefix -- --ignored
```

Use a new temporary directory for every run. The ignored test compares all final prompt logits from a cold pass with those from a separate prior request and a cached pass, including leading whitespace and escaped special tokens. Keep the CPU cache specific to this backend. See [Frink's host and device cache rules](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-models/src/decoder/metal_kv.rs) and [Qwen's tokenizer configuration](https://huggingface.co/Qwen/Qwen3-0.6B/blob/main/tokenizer_config.json).

## December 21 · Local speech recognition during a pause

At the default 700 ms pause, the detector can provide one provisional waveform after at least 448 ms of quiet. Recognition runs locally. No provisional text reaches chat, speech, approvals, dictation or tools. The real detector still decides when the turn ends. The worker uses the provisional result only if the entire final waveform is bit-identical, input generation and voice settings match, and there was no playback overlap. A miss uses the ordinary final decode. Disable speculation during dictation and long or ambiguous utterances. Unused results expire.

The [voice check](../../src/bin/voice_check.rs) replayed five short recorded commands at capture speed in three alternating pairs of release runs. “Open settings”, “Start dictation”, “Read that back”, “Choose a voice” and “Just a moment” all gave the same text. All 15 matched previews. The median paired improvement from recording start to transcript was **122 ms**, with a range of 65 to 173 ms. The 20 ms pacing loop includes scheduling jitter. This does not measure microphone hardware, model generation or speaker latency.

Across the wider 209-clip synthetic test, 202 final waveforms were exact preview matches. The full detector still gave 206 correct word sequences. In the original eight gain and phase trials with the two longer Mac recordings only five previews matched. All eight final waveforms and endpoint times remained unchanged.

Run `cargo run --release --locked --bin voice_check -- MODELS --replay WAV1 WAV2` to exercise real capture pacing without opening the microphone. The column `post_endpoint_us` measures the decoder's processing after it receives a final segment. A prepared result still cost a full transcription during the pause.

## December 21 · Conversation length and local model comparison

These are release `replay` measurements with a fresh profile, the same CPU decoder and fictional text. They cover routing, model inference and saving the turn. They exclude live audio, synthesis, Mnemosyne and provider traffic. Both voice and agent instructions are still cached separately. [The Rust conversation cache](../../src/brain/window.rs) reuses only exact 32-token blocks within the same conversation and decoder. The model-backed test compared every vocabulary logit after a warm conversation prefix against recomputation and verified identical results. It also checked that oversized history drops whole turns.

The 12-question baseline at [fe23692](https://github.com/onfire7777/Burnos/commit/fe23692ce5c6d4ca02d3358620c2a27c796304af) took 26.57, 25.54 and 26.72 seconds. The seventh question referred to a turn outside its three-turn prompt. A first pass with expanded history and reusable attention took 14.83 and 13.29 seconds. It recovered the numbers but reversed the speaker. A longer 24-question replay exposed the sliding-window cost at question 18. Recomputing every row after the oldest turn fell out cost 6.77 to 7.97 seconds on each remaining question.

| 24-question replay | Wall time | Median turn | Slowest turn | Peak process RSS |
|---|---:|---:|---:|---:|
| 0.6B, expanded history before rollover | 70.62 s | 1.29 s | 7.97 s | 851 MiB |
| 0.6B, rollover and transcript lookup, run 1 | 25.67 s | 1.04 s | 2.15 s | 887 MiB |
| 0.6B, rollover and transcript lookup, run 2 | 26.26 s | 1.08 s | 2.08 s | 806 MiB |
| 1.7B, rollover and transcript lookup | 67.63 s | 2.79 s | 6.47 s | 1,640 MiB |

These pathways do different work. Two direct transcript queries now bypass inference. They quoted the original arithmetic request and Rome answer, with the correct speakers. The remaining requests can use fewer turns after rollover. On questions 12 and 16 the revised 0.6B replay was 0.34 to 0.56 seconds slower. Several other short questions varied between runs. Repetitions produced different wording on the mammal question. The smaller model incorrectly classified eagles as flightless on both revised runs. The larger model named penguins and ostriches, but answered “Rust” on the language question in an English conversation. Neither model should be treated as a factual reference. This sample does not establish broad accuracy or a comparison with another app.

Run the same input after building. Use a new test directory each time and substitute the model path. The transcript is safe to use without action permissions.

```sh
target/release/burnos replay NEW_PROFILE_DIR MODELS/qwen3.gguf \
  "What is two plus two?" \
  "What is three plus two?" \
  "What is a compiler? Answer in one sentence." \
  "What language are we using?" \
  "What's the difference between Rust and Python?" \
  "What language did I mention first in my last question?" \
  "Give me the first two numbers I asked you to add." \
  "What is the capital of Sweden?" \
  "What country is that city in?" \
  "What is the opposite of hot?" \
  "What is the largest planet?" \
  "Which ocean lies between America and Europe?" \
  "Which planet is closest to the sun?" \
  "Describe a common sunflower in a short sentence." \
  "What does DNA stand for?" \
  "Give me an example of a mammal." \
  "What's the capital of Spain?" \
  "What is the capital of Italy?" \
  "Which city was your last answer?" \
  "What currency does Japan use?" \
  "What is the largest continent?" \
  "How many legs does a spider have?" \
  "What is a good name for a pet dog?" \
  "Name two birds that cannot fly."
```

## December 21 · Keep static cards out of the Mac animation loop

A four-second process sample while waiting for permission showed repeated Core Animation image preparation and color conversion. [The shared painter](../../src/ui.rs) now changes the card pixels only when its content or geometry changes. [The Mac panel](../../src/platform/mac.rs) uses [separate Core Animation layers](https://developer.apple.com/library/archive/documentation/Cocoa/Conceptual/CoreAnimation_guide/SettingUpLayerObjects/SettingUpLayerObjects.html) for the card and the animated square. The Win32 layered window still receives a single combined image. The same Rust source pixels reconstructed exactly in tests, including odd widths and shifts between 1×, 1.25×, 1.5× and 2×. All ten PNG examples from the two Rust painters compared byte for byte.

We compared [the combined renderer](https://github.com/onfire7777/Burnos/tree/a719072b9dd05600b1313f434f2e5b0be1bdb446) and the two-layer renderer with the same release flags and model files. Each run launched an isolated native window and processed the same recording of “Open settings”. Time includes speech startup, recognition, UI and shutdown. The player and live microphone were disabled. After a first run on each binary the four paired recordings took 12.04–12.06 seconds of elapsed time each. A lower CPU time does not measure end-to-end voice latency or battery life.

| Order | Renderer | User + system CPU seconds | Instructions, billions | First frame, ms |
|---:|---|---:|---:|---:|
| Warmup 1 | Combined | 2.02 | 22.66 | 391 |
| Warmup 2 | Two layers | 1.80 | 14.30 | 164 |
| 1 | Two layers | 2.12 | 13.78 | 107 |
| 2 | Combined | 2.60 | 22.25 | 161 |
| 3 | Combined | 2.92 | 22.27 | 107 |
| 4 | Two layers | 1.94 | 13.83 | 117 |

Mean process CPU time across the two measured runs per version fell from 2.76 to 2.03 seconds, about 26%. Mean instructions fell about 38%. Startup varied with other activity and the second pair showed a 10 ms increase. The first pair showed a 54 ms reduction. Repeat on other displays and Windows before generalizing.

```sh
BURNOS_MODELS="$PWD/models" /usr/bin/time -lp target/release/burnos rehearse 12 open-settings.wav
```
## December 21 · First local speech

The [dialogue benchmark](../../src/bin/voice_check/dialogue.rs) times 12 fixed questions, each in a fresh conversation with no personal history, provider or microphone. The clock starts when the harness receives the final text. It stops when Kokoro produces the first PCM clip. This excludes recognition, silence detection and device playback. The benchmark also hashes the complete PCM for each reply. It reports a failed answer separately and exits unsuccessfully if any question fails.

```sh
cargo build --offline --locked --release --bin voice_check
target/release/voice_check ../models --dialogue
target/release/voice_check ../models --dialogue --prime
target/release/voice_check ../models --dialogue --prime --whole
```

These are representative measurements in milliseconds from the same M1 Pro, model files and default voice. The first two columns use [the prior runtime](https://github.com/onfire7777/Burnos/commit/772c943f6cc02d6879161f381ea8102ccbb1a789) with the same timed questions. “Cold” loads the decoder on question one. “Ready” prepares the built-in chat model’s fixed instructions before the first question, as the desktop can now do after microphone startup and unmuting. “Whole” uses the prepared decoder and waits for the complete answer before starting speech. Preparation took 1.10, 1.00 and 0.99 seconds on those three runs.

| Question | Prior A | Prior B | Cold | Ready A | Ready B | Whole |
|---|---:|---:|---:|---:|---:|---:|
| Paris (first) | 2264 | 1748 | 1925 | 699 | 789 | 657 |
| Sky color | failed | failed | 1650 | 1621 | 1989 | 1575 |
| Compiler | 1278 | 1271 | 891 | 1088 | 839 | 881 |
| Multiplication | 1052 | 1053 | 752 | 859 | 699 | 659 |
| Dog story | 1858 | 1703 | 1004 | 989 | 1054 | 1605 |
| Study | 1322 | 1301 | 1056 | 990 | 909 | 1027 |
| Sun and Moon | 1131 | 1132 | 788 | 784 | 721 | 801 |
| Beach | 1501 | 1303 | 1259 | 998 | 899 | 886 |
| Seeds | 1687 | 1810 | 1015 | 1042 | 949 | 1240 |
| Palindrome | 1687 | 1522 | 752 | 805 | 715 | 1122 |
| RAM | 1592 | 1470 | 1098 | 997 | 1217 | 1390 |
| Planets | 1171 | 1367 | 844 | 842 | 806 | 1168 |
| Median of 11 common successes | 1501 | 1367 | 1004 | 989 | 839 | 1027 |

All eleven common answers and their complete PCM hashes agreed across the runs. The two prior runs stopped on a repeating token in the second answer. The new decoder detects shorter cycles and makes at most one bounded sampling retry, before any opening has been released. It follows [Qwen’s non-thinking recommendations](https://huggingface.co/Qwen/Qwen3-0.6B#best-practices) for temperature, top-p and top-k on that retry. The repeated case produced speech on all four new runs. The small model’s explanation overemphasized water vapor and missed the physical mechanism. Answer quality remains an open issue. A slow retry, host scheduling and startup can still dominate an individual result.

[Fixed instruction reuse](../../src/brain.rs) now stops before the final token that can merge with incoming text. A cold pass splits at the identical point and resumes aligned blocks. [Opening detection](../../src/brain/opening.rs) waits for punctuation and lookahead. [Playback](../../src/voice/playback.rs) keeps both parts under the same stop signal. Only complete answers enter history. The first-phrase design draws on [pi-speak’s chunking strategy](https://github.com/benjaminjamesxyz/pi-speak/blob/9fdf1baf142c1eec00235611c899b9fedbbd0492/src/text/chunker.rs). BurnOS uses its own Rust decoder, phoneme pipeline and synthesis. The large differences on multi-clause answers reflect overlap. Many short answers cannot start earlier through splitting alone. No Skydive, live microphone or physical Windows timing was measured here.

## Voice priority during agent work

Say “Start an agent to answer this question. What is the capital of France?” and then ask BurnOS another question. “Answer this question”, “answer the question”, “just explain” and “without tools” keep the background request in text mode. The reply cannot become a file search or a tool proposal. For a task that should take an action, name that action instead.

[The local worker](../../src/brain/dispatch.rs) reserves one voice turn alongside four background slots. An agent running the same model yields between tokens and after small batches of input. The answer gets its own generation state, with no agent history or observations. The suspended agent keeps its place and can still be stopped. Switching between different models requires the active inference to finish first. The voice turn then goes ahead of queued tasks. Local file reads, model loading and OS calls have separate latency.

[The voice controller](../../src/harness/foreground.rs) records completed work even while answering. Reviews wait for a pause in speech, including the wait for Kokoro to prepare audio. Only then does BurnOS resolve the proposed action and create a confirmation phrase. Stale reviews pause after 30 seconds. Say “Show tasks” to check a result that was silent or interrupted.

### Matched test on Apple silicon, December 21

From the same final transcript to the first prepared audio for “What is two plus two?” with a resident built-in model and Kokoro. The [probe](../../src/bin/measure/overlap.rs) ran on an M1 Pro. Each trial started a new conversation. With background questions about France and the length of a week, it waited 120 ms after the first agent reported thinking before submitting the voice question. Each build ran twice in opposite order with five trials per load per run. The earlier build used the same probe on [837547e](https://github.com/onfire7777/Burnos/commit/837547e3c0430d589c584e0cc935727bb3a65d58). All tasks finished. All 60 spoken answers yielded identical audio samples. Each corresponding agent result had the same digest.

| Background questions | Earlier median audio | New median audio | Earlier worst | New worst | Median wall time for all work, earlier → new |
|---|---:|---:|---:|---:|---:|
| 0 | 640.5 ms | 618 ms | 732 ms | 768 ms | 643.5 → 621 ms |
| 1 | 1,006 ms | 690.5 ms | 1,190 ms | 848 ms | 1,152.5 → 1,050.5 ms |
| 2 | 1,515.5 ms | 700 ms | 1,743 ms | 742 ms | 1,671.5 → 1,738 ms |

In all 20 loaded trials, the new worker delivered the answer text while the requested agents were still running. The earlier serial worker delivered it after all agents. With two agents, first audio improved by 54% at the median, while median total work took 4% longer. Two individual trials took 14–16% longer overall. Two idle pairs also varied by more than 10% despite having no background work. Peak resident size rose from 1,294 to 1,338 MB across runs. These are small CPU trials of a short local answer. They exclude speech detection, transcription, Mnemosyne, speakers, other models and physical Windows. They measure no competitor.

```sh
cargo run --locked --release --bin measure -- --overlap models/qwen3.gguf 5 --audio
```

### Color conversion on Mac

A second sample of the idle app still showed Core Graphics converting moving pixels for Core Animation. [The Mac renderer](../../src/platform/mac.rs) now tags the panel backing store and both images with the same sRGB color space. The drawing code, transparency, sizes and refresh rates stayed the same. In an initial four-way trial, changing only the image saved much less work than matching the panel and image. Specifying sRGB on both also avoids caching a particular display’s profile when the window moves.

The [previous build](https://github.com/onfire7777/Burnos/commit/a9542ce0171672a84c226b41a1d68a3d552562cf) and the updated release binary ran the same 16-second “Open settings” rehearsal on the same M1 Pro in alternating order. Each launch used a fresh profile with the same recorded input, models, silent output and visible window. Times from `/usr/bin/time -lp` include startup, recognition, drawing and shutdown.

| Order | Image and panel | User + system CPU seconds | Instructions, billions | First frame, ms |
|---|---|---:|---:|---:|
| 1 | Device RGB and default | 2.24 | 15.77 | 140.87 |
| 2 | Both sRGB | 1.97 | 10.74 | 124.49 |
| 3 | Both sRGB | 2.23 | 10.66 | 109.77 |
| 4 | Device RGB and default | 2.76 | 15.33 | 109.10 |

Mean process CPU time fell from 2.50 to 2.10 seconds, 16%. Instructions dropped about 31%. The second pair differed by less than a millisecond at startup. The 16 exported PNG cards matched byte for byte. In a separate native window check both treatments displayed the same Settings values and orb design. That visual check applies to one screen. Check different display profiles and moving between monitors separately. Windows rendering is unchanged.

### Long local prompts

A prompt above the previous cache cutoff discarded the conversation prefix for the next turn. The [window](../../src/brain/window.rs) now keeps the largest matching group of complete 32-token blocks up to 1,024 tokens and 192 MiB, including allocated space in the key and value buffers. It shrinks oversized buffers before putting them in the cache. “Read context summary” can report the actual quoted statements used under token pressure. A decoding retry stays within the same window.

The release test `long_prompt_reuses_a_bounded_prefix_with_identical_logits` used the bundled Qwen3 0.6B decoder on Apple silicon. A second 1,220-token input reused 864 rows and had bit-identical final logits across the vocabulary. During simultaneous speech tests, prompt processing took 8.23 s with those rows and 33.11 s with only shared instructions. This single timing under contention excludes speech and decoding. The test asserts reuse and prediction equality. To compare on your machine set `BURNOS_QWEN` to the local GGUF and run `cargo test --locked --release --lib long_prompt_reuses -- --ignored --nocapture`.

### Local model startup and warm replies

We compared two builds on the same M1 Pro, using the [12 dialogue questions](../../src/bin/voice_check/dialogue.rs), the included Qwen3 0.6B, the same Kokoro voice and `voice_check ../models --dialogue --prime`. The first used [the prior decoder](https://github.com/onfire7777/Burnos/commit/2057348) with floating-point activations. The second used Frink's integer CPU kernels and performance-core pool, with a 512 MiB ceiling for repacked weights. We ran the builds in opposite order twice. Each question started a fresh conversation. Time starts at the final transcript, excluding priming, endpoint detection, transcription, long-term recall and output-device latency.

| 24 warm requests per build | Earlier median | New median | Earlier worst | New worst |
|---|---:|---:|---:|---:|
| First text | 813 ms | 314 ms | 1,461 ms | 501 ms |
| First prepared audio | 1,178 ms | 649 ms | 1,833 ms | 910 ms |
| Whole reply prepared | 1,847 ms | 1,195 ms | 2,365 ms | 1,524 ms |

First audio was earlier on every matched request. The median improved by 45%. Peak process footprint rose from 1.37 GB to 1.52 GB. Different arithmetic changed the answer or audio on nine of the twelve questions. Both runs of the faster build produced matching audio hashes. Some answers were still imprecise, especially on a longer conversation. In a separate single run, the installed 1.7B model with a 1,536 MiB ceiling reached median first audio of 904 ms, worst 1,658 ms, and a 1.96 GB peak footprint. These measurements cover Apple silicon. They give no Windows or competitor timing.

**Why a budget matters.** The [Frink cache](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-core/src/weight_matrix/repack_cache.rs#L273-L310) retains a second, kernel-ready view of matrices. A profile of the slow case showed repeated packing and copies. A controlled replay with the integer kernels, including launch and three short questions, took 11.00 seconds with zero retained bytes and 1.37 and 1.38 seconds with a 512 MiB ceiling. The text was identical. [Frink's host probe](https://github.com/antonellof/frink/blob/0efa9a530661eb4b53c597ea07726e970e254987/crates/frink-core/src/host_memory.rs#L15-L36) can return unknown on Windows. Its default memory allowance can also fall short of a full model on an active Mac.

The [Rust startup check](../../src/brain/runtime.rs) uses native available physical memory on Windows and free plus inactive pages on macOS. Below 2.5 GiB or when detection fails, it leaves the reference path on. Otherwise the process-wide ceiling is 512 MiB, rising to 1.5, 3 and 5 GiB at 4, 7 and 10 GiB available. Space is used on demand. An optional model larger than this budget may spend extra time repacking. Developers can compare with `FRINK_CPU_INT_DOT=0` or set `FRINK_REPACK_CACHE_BYTES` before launch. A new process is required to change either setting.
