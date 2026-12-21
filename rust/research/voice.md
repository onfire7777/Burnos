# M03 · Offline Kokoro speech

The v0.19 English package used by BurnOS already contains the float weights and all eleven styles. Keep that package as data. Implement only the fixed, batch-one inference path in Rust. The original [Kokoro v0.19 model release](https://huggingface.co/hexgrad/kLegacy/tree/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19) is licensed under Apache 2.0. Ship the model license alongside the files.

## Inputs

These are SHA-256 digests of the files in the original Mac bundle under `Contents/Resources/models/TTS/kokoro-en-v0_19/`. The graph metadata identifies this as the English v0.19 export maintained by k2-fsa. The export is specific to this release.

| File | Digest |
|---|---|
| model.onnx | `10ff414106a038ce7e9e0126c6461e4dc8a86efaa89dc91d2009d69fe635e339` |
| voices.bin | `a372c67b056ef0b695c375d39b99630d23fb07ad4c8d87aa32a19a62fca523ad` |
| tokens.txt | `4f31c71282d14af4e926cd12462078fe9d20d00c589e63fe2750a8f56d6d7f7b` |

## Inference details to preserve

* [The legacy model loader](https://github.com/k2-fsa/sherpa-onnx/blob/master/sherpa-onnx/csrc/offline-tts-kokoro-model.cc) selects a 256-float row from the specified speaker using the number of phonemes before padding. In the local export, each speaker has 511 rows. Speaker 0 is the default blend. The maximum length is 510, with two extra zero tokens for the encoder. [Kokoro v0.19](https://huggingface.co/hexgrad/kLegacy/blob/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19/kokoro.py) uses the second half of the row for prosody and the first for decoding.
* [The exported graph's initializer format](https://github.com/onnx/onnx/blob/main/onnx/onnx.proto) uses little-endian float tensors. The graph describes 12 passes through the same ALBERT layer. Each head has width 64. The [bidirectional LSTMs](https://onnx.ai/onnx/operators/onnx__LSTM.html) store input, output, forget and cell gates in that order, with separate input and recurrent biases. Round the duration sum to the nearest even integer, with a minimum of one frame per token. The [v0.19 text and duration model](https://huggingface.co/hexgrad/kLegacy/blob/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19/models.py) uses both normalization across features and normalization across time. Swapping these axes changes the learned voice.
* [The original vocoder](https://huggingface.co/hexgrad/kLegacy/blob/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19/istftnet.py) predicts fundamental frequency and noise, then combines a harmonic source with two learned upsampling stages. The [configuration](https://huggingface.co/hexgrad/kLegacy/blob/d0acca3b0748cae52e0a14a28ad03515002ff22f/v0.19/config.json) uses a 20-point transform with a five-sample hop. The export provides its own inverse basis and overlap normalization. One duration frame produces 600 mono samples at 24 kHz.
* The Rust inference module can run with [matrixmultiply](https://docs.rs/matrixmultiply/0.3.11/matrixmultiply/fn.sgemm.html). The Mac path uses the OS [Accelerate matrix product](https://developer.apple.com/documentation/accelerate/cblas_sgemm). The model graph is never executed by an ONNX runtime. The English pronunciation layer and playback are separate integration units.

## Runtime bounds and deliberate differences

The reader decodes one initializer at a time. It checks file sizes, hashes the exact byte streams, verifies the number of floats for each of the 429 tensors, and fails if any tensor is missing, duplicated or left unused. The runtime needs `model.onnx` and `voices.bin`. The original `tokens.txt` documents the ID mapping built into the English front end.

One model owns a reusable Rayon pool. The cap is four workers on the Accelerate path and six on the portable path. Where possible, the pool leaves two logical CPUs available to the desktop and recognition. Accelerate can also schedule its own work. The renderer accepts 1–510 IDs at speeds from 0.5× to 2× and rejects a predicted duration over 90 seconds before expanding the frame sequence. Callers split text into shorter phrases. Cancellation returns an empty buffer.

Each render restarts a deterministic Gaussian excitation source. Identical input can therefore be replayed locally. Floating-point kernels and the original model's random noise can produce sample differences. The [legacy renderer](https://github.com/k2-fsa/sherpa-onnx/blob/master/sherpa-onnx/csrc/offline-tts-kokoro-impl.h) scales long silences. BurnOS trims only quiet edges, retaining up to 60 ms before speech and 100 ms after it. Internal pauses remain intact. Peaks above 0.99 are scaled uniformly to limit clipping.

## Verification

Run the opt-in [speaker replay](../../src/kokoro/tests.rs) from the repository root with the model files available locally. The output directory is optional.

```sh
BURNOS_KOKORO=../models/kokoro \
BURNOS_PARAKEET=../models/parakeet.pack \
BURNOS_KOKORO_OUT=../work/voice-replay \
cargo test --offline --release --lib kokoro::tests::replay_original_speakers -- --ignored --nocapture
```

On a Mac, repeat the command with `BURNOS_KOKORO_PORTABLE=1` and a second output directory to exercise the portable kernels. The switch exists only in test builds.

Measured on an Apple M1 Pro with 16 GiB of memory under macOS 26.6.2. The isolated release build passed all 13 unit tests and the speaker replay on each path. All 14 WAVs per path produced the expected words after 16 kHz resampling and local Parakeet transcription. The replay uses fixed phoneme IDs, checks that the 11 voice samples differ, exercises cancellation, and compares words ignoring punctuation and case. A separate run of the original Mac helper also matched all 11 “Open settings” recordings and the two default-voice prompts “Stop transcription” and “I hear you. You’re ready to go.”

| Default voice, speed 1× | Audio | Accelerate render | Portable render on Mac |
|---|---:|---:|---:|
| Open settings | 1.007 s | 150 ms | 480 ms |
| Stop transcription | 1.312 s | 167 ms | 527 ms |
| I hear you. You’re ready to go. | 1.852 s | 206 ms | 673 ms |
| Say five soft words. | 1.562 s | 189 ms | 618 ms |

These are individual renders after model load, excluding English pronunciation, playback and recognition. The same run measured 265 ms and 249 ms respectively for model loading. Streaming the model reduced peak resident memory during a separate load-only comparison from 708,018,176 bytes to 391,151,616 bytes. Every replay WAV remained byte-identical to its counterpart before the loader change.

In a separate five-run check with six-thread Parakeet transcribing continuously, the 1.852 s prompt rendered in 229–252 ms with Accelerate and 710–754 ms with portable kernels. All concurrent transcripts matched the control. In eight timed interruption trials from 10–320 ms into a longer phrase, the longest observed return delay after cancellation was 8.1 ms and 14.1 ms respectively. These measurements vary with CPU load. During concurrent compilation the portable renderer sometimes took longer than the audio duration.

The isolated module passed Clippy on Apple silicon and the x86-64 Windows GNU LLVM target, plus a build check for Intel macOS. Windows execution, English text conversion, live playback, microphone behaviour and perceptual speaker similarity require separate checks.
