//! Mono playback reference for the input worker. The microphone callback
//! only reads a counter. Each block of reference audio is consumed exactly
//! once on the capture clock, independent of the output meter's UI ticks.
use flite_rs::Audio;
use sonora_aec3::{block::Block, block_processor::BlockProcessor};
use std::sync::{
    Mutex,
    atomic::{
        AtomicU64,
        Ordering::{Acquire, Release},
    },
};

const FRAME: usize = 320; // 20 ms at 16 kHz
const BLOCK: usize = 64; // AEC3 consumes 4 ms at a time
const HISTORY: usize = 6 * FRAME;
const LAG: usize = 22 * FRAME;
const TAIL: usize = 20 * FRAME;
const CALIBRATION: usize = 35 * FRAME;
const QUIET: f32 = 0.002;

/// Only the player publishes a reference. The input worker takes ownership
/// at the start of a clip. A new clip can never reuse a stopped clip's PCM.
#[derive(Default)]
pub(super) struct Reference {
    sequence: AtomicU64,
    pending: Mutex<Option<Vec<f32>>>,
}

impl Reference {
    pub fn prepare(audio: &Audio) -> Vec<f32> {
        let samples: Vec<_> = audio.samples.iter().map(|&x| x as f32 / 32768.).collect();
        telmo::resample::resample(&samples, audio.sample_rate, 16000)
    }

    pub fn start(&self, samples: Vec<f32>) -> Playing<'_> {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        *pending = Some(samples);
        self.sequence.fetch_add(1, Release);
        Playing(self)
    }

    pub fn sequence(&self) -> u64 {
        self.sequence.load(Acquire)
    }

    fn take(&self, sequence: u64) -> Option<Vec<f32>> {
        let mut pending = self.pending.lock().ok()?;
        (sequence == self.sequence())
            .then(|| pending.take())
            .flatten()
    }
}

#[must_use]
pub(super) struct Playing<'a>(&'a Reference);
impl Drop for Playing<'_> {
    fn drop(&mut self) {
        self.0.sequence.fetch_add(1, Release);
        self.0
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
    }
}

#[derive(Default)]
pub(super) struct Canceller {
    sequence: u64,
    active: Option<Box<Stream>>,
}

impl Canceller {
    /// A gap or device change invalidates delay calibration. Fall back to
    /// the existing detector until another reference starts.
    pub fn reset(&mut self) {
        self.active = None;
    }

    pub fn clean(&mut self, frame: &mut [f32], sequence: u64, reference: &Reference) -> bool {
        if self.sequence != sequence {
            let prior_seq = self.sequence;
            self.sequence = sequence;
            if !sequence.is_multiple_of(2) {
                if let Some(playback) = reference.take(sequence) {
                    if sequence <= prior_seq.saturating_add(2)
                        && let Some(stream) = self.active.as_mut()
                    {
                        stream.continue_with(playback);
                    } else {
                        self.active = Some(Stream::new(playback));
                    }
                } else {
                    self.active = None;
                }
            } else if let Some(stream) = self.active.as_mut() {
                stream.playback.clear();
                stream.tail = TAIL;
            }
        }
        let Some(stream) = self.active.as_mut() else {
            return false;
        };
        if frame.len() != FRAME
            || !frame.iter().all(|s| s.is_finite())
            || (sequence.is_multiple_of(2) && stream.tail == 0)
        {
            self.reset();
            return false;
        }
        stream.step(frame);
        true
    }

    pub fn returned_speech(&self) -> bool {
        self.active.as_ref().is_some_and(|s| s.returned_speech())
    }
}

struct Stream {
    aec: BlockProcessor,
    near: Block,
    linear: Block,
    far: Block,
    playback: Vec<f32>,
    at: usize,
    calibrated: usize,
    tail: usize,
    loudest: f32,
    microphone: Box<[f32]>,
    rendered: Box<[f32]>,
}

impl Stream {
    fn new(playback: Vec<f32>) -> Box<Self> {
        Box::new(Self {
            aec: BlockProcessor::new(&Default::default(), 16000, 1, 1),
            near: Block::new(1, 1),
            linear: Block::new(1, 1),
            far: Block::new(1, 1),
            playback,
            at: 0,
            calibrated: 0,
            tail: 0,
            loudest: 0.,
            microphone: vec![0.; HISTORY].into_boxed_slice(),
            rendered: vec![0.; HISTORY + LAG].into_boxed_slice(),
        })
    }

    fn continue_with(&mut self, playback: Vec<f32>) {
        self.playback = playback;
        self.at = 0;
        self.tail = 0;
    }

    fn step(&mut self, frame: &mut [f32]) {
        self.microphone.copy_within(FRAME.., 0);
        self.microphone[HISTORY - FRAME..].copy_from_slice(frame);
        self.rendered.copy_within(FRAME.., 0);
        let output = &mut self.rendered[HISTORY + LAG - FRAME..];
        let playback = self.playback.get(self.at..).unwrap_or_default();
        let count = playback.len().min(FRAME);
        output[..count].copy_from_slice(&playback[..count]);
        output[count..].fill(0.);
        let active_output = count > 0 && output[..count].iter().any(|&v| v.abs() > 1e-4);
        // On headphones or a very quiet return, nonlinear suppression can
        // erase the start of a nearby word. Keep the original samples then.
        // Only update loudest during calibration so user barge-in speech never
        // disables the headphones bypass or corrupts surge detection.
        let mic_rms = crate::speech::rms(frame);
        if self.calibrated < CALIBRATION {
            if active_output {
                self.loudest = self.loudest.max(mic_rms);
                self.calibrated += FRAME;
            } else if self.calibrated > 0 {
                self.loudest = self.loudest.max(mic_rms);
            }
        }
        let quiet = self.calibrated >= CALIBRATION && self.loudest < QUIET;
        // After the 120 ms playback guard, keep subtracting the reference
        // but let a quiet reply through without nonlinear suppression.
        let tail = self.tail != 0 && self.tail <= TAIL - 6 * FRAME;
        self.at += FRAME;
        self.tail = self.tail.saturating_sub(FRAME);
        if quiet {
            return;
        }
        for (mic, reference) in frame
            .as_chunks_mut::<BLOCK>()
            .0
            .iter_mut()
            .zip(output.as_chunks::<BLOCK>().0)
        {
            // Sonora operates on signed 16-bit magnitudes stored as floats.
            for (dst, src) in self.far.view_mut(0, 0).iter_mut().zip(reference) {
                *dst = src * 32768.;
            }
            for (dst, src) in self.near.view_mut(0, 0).iter_mut().zip(mic.iter()) {
                *dst = src.clamp(-1., 1.) * 32768.;
            }
            self.aec.buffer_render(&self.far);
            self.aec.process_capture(
                false,
                mic.iter().any(|v| v.abs() >= 0.98),
                tail.then_some(&mut self.linear),
                &mut self.near,
            );
            let clean = if tail { &self.linear } else { &self.near };
            for (dst, src) in mic.iter_mut().zip(clean.view(0, 0)) {
                *dst = (src / 32768.).clamp(-1., 1.);
            }
        }
    }

    /// Verify an apparent onset against *unfiltered* audio. AEC can leak
    /// speech while adapting to a shift in delay or speaker distortion.
    /// The four loudest frames in 120 ms may share a pitch by chance.
    /// Weak matches must agree on delay. Strong matches also protect
    /// against distortion and a changing playback clock.
    fn returned_speech(&self) -> bool {
        let mut order: [_; 6] = std::array::from_fn(|i| {
            let mic = &self.microphone[i * FRAME..(i + 1) * FRAME];
            (i, mic, energy(mic))
        });
        order.sort_unstable_by(|a, b| b.2.total_cmp(&a.2));
        let surge = crate::speech::rms(&self.microphone) > 1.2 * self.loudest;
        let minimum = if self.loudest < QUIET {
            0.85
        } else if surge {
            0.70
        } else {
            0.55
        };
        let (tolerance, strong_threshold) = if surge { (40, 0.94) } else { (8, 0.75) };
        let mut lags = [0; 4];
        let (mut matches, mut strong, mut coherent) = (0, 0, false);
        for (i, mic, power) in order.into_iter().take(4) {
            let start = i * FRAME;
            if let Some((lag, correlation)) = matches_output(
                mic,
                power,
                &self.rendered[start..start + FRAME + LAG],
                minimum,
            ) {
                coherent |= lags[..matches]
                    .iter()
                    .any(|previous| lag.abs_diff(*previous) <= tolerance);
                strong += usize::from(correlation > strong_threshold);
                lags[matches] = lag;
                matches += 1;
                if matches >= 3 && (coherent || strong >= 3) {
                    return true;
                }
            }
        }
        false
    }
}

fn energy(x: &[f32]) -> f32 {
    x.iter().map(|v| v * v).sum()
}

/// Absolute normalized cross-correlation allows phase inversion and volume
/// changes. Run this search only on a candidate onset, never in a callback.
fn matches_output(
    mic: &[f32],
    power: f32,
    reference: &[f32],
    minimum: f32,
) -> Option<(usize, f32)> {
    if power < 1e-8 {
        return None;
    }
    let mut match_at = None;
    let mut best = minimum * minimum;
    let mut level = energy(&reference[..FRAME]);
    for (i, window) in reference.windows(FRAME).enumerate() {
        if i > 0 {
            level += window[FRAME - 1] * window[FRAME - 1] - reference[i - 1] * reference[i - 1];
        }
        if level < power * 0.01 {
            continue;
        }
        let mut sums = [0.; 8];
        for (a, b) in mic.as_chunks::<8>().0.iter().zip(window.as_chunks::<8>().0) {
            for j in 0..8 {
                sums[j] += a[j] * b[j];
            }
        }
        let dot = sums.iter().sum::<f32>();
        if dot * dot >= best * power * level {
            best = dot * dot / (power * level);
            match_at = Some((LAG - i, best.sqrt()));
        }
    }
    match_at
}
