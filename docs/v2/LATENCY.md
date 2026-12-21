# Local response measurements

The measurements below use one M1 Pro Mac with 16 GB of memory. Timings depend on the model, host load and available memory. Each section measures one part of the interaction. An agent proposal stops at a review card. Nothing was approved, launched, typed or spoken during the text replay.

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
