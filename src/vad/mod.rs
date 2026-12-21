//! Streaming Silero speech detection for mono 16 kHz PCM.
//!
//! Keep one detector per input stream. Reset it on a device change, gap, mute
//! or cancellation. Ordinary phrase boundaries preserve recurrent history.
mod model;

use crate::Result;
use std::{collections::VecDeque, fs::File, io::Read, path::Path};

pub const MODEL_FILE: &str = "silero.bin";
pub const MODEL_SHA256: &str = "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987";
pub const MODEL_URL: &str = "https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v6.2.0.bin";
pub const MODEL_BYTES: u64 = 885_098;

const STEP: usize = 512;
const STEP_MS: usize = 32;
const PER_MS: usize = 16;
const PREROLL: usize = 320 * PER_MS;
const MAX_SAMPLES: usize = 30_000 * PER_MS;
const MIN_VOICED: usize = 250;
const FAR_SHARE: f32 = 0.40;
const NEAR_FLOOR: f32 = 0.012;
// The output worker marks the first 120 ms after playback as overlap.
// Five extra steps cover the measured ~270 ms speaker-to-mic delay.
const RESIDUAL_STEPS: usize = 5;

pub struct VoiceDetector {
    model: model::Model,
    state: model::State,
    frame: [f32; STEP],
    filled: usize,
    residual_steps: usize,
    score: f32,
    segment: Segment,
    ready: VecDeque<Vec<f32>>,
}

impl VoiceDetector {
    pub fn load(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let info = file.metadata()?;
        if !info.is_file() || info.len() != MODEL_BYTES {
            return Err("Wrong file size for the Silero 6.2.0 model".into());
        }
        let mut bytes = Vec::with_capacity(MODEL_BYTES as usize);
        file.take(MODEL_BYTES + 1).read_to_end(&mut bytes)?;
        Self::from_bytes(&bytes)
    }

    fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if crate::hash_bytes(bytes) != MODEL_SHA256 {
            return Err("Silero 6.2.0 model checksum mismatch".into());
        }
        Ok(Self {
            model: model::Model::read(bytes)?,
            state: model::State::default(),
            frame: [0.; STEP],
            filled: 0,
            residual_steps: 0,
            score: 0.,
            segment: Segment::default(),
            ready: VecDeque::new(),
        })
    }

    pub fn reset(&mut self) {
        self.state = model::State::default();
        self.frame.fill(0.);
        self.filled = 0;
        self.residual_steps = 0;
        self.score = 0.;
        self.segment = Segment::default();
        self.ready.clear();
    }

    /// A rejected speaker return invalidates the candidate and recurrent
    /// speech state. Keep the current room calibration for the next onset.
    pub(crate) fn reject_return(&mut self) {
        let echo = std::mem::take(&mut self.segment.echo);
        self.reset();
        self.segment.echo = echo;
    }

    /// Trailing quiet is already part of the user's pause at an endpoint.
    pub(crate) fn trailing_quiet(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.segment.quiet_ms as u64)
    }

    pub fn active(&self) -> bool {
        !self.segment.phrase.is_empty()
    }

    /// Score of the latest complete 32 ms step, or zero before the first.
    pub fn probability(&self) -> f32 {
        self.score
    }

    /// Set before push. The level is the normalized playback peak (0 to 1).
    /// Keep overlap true through the worker's 120 ms playback tail.
    pub fn playback(&mut self, overlap: bool, output_level: f32) {
        self.playback_reference(overlap, output_level, false);
    }

    pub(crate) fn playback_reference(&mut self, overlap: bool, output_level: f32, filtered: bool) {
        if overlap && filtered && !self.segment.echo.playing {
            self.segment.echo = Echo::default();
        }
        self.segment.echo.filtered = filtered;
        if overlap {
            self.residual_steps = 0;
        } else if self.segment.echo.playing && !self.active() {
            // Clear the speaker's recurrent state, never an interruption
            // already in progress. Keep the calibrated room echo level.
            self.state = model::State::default();
            self.filled = 0;
            self.score = 0.;
            self.segment.pre.clear();
            self.residual_steps = RESIDUAL_STEPS;
        }
        self.segment.playback(overlap, output_level);
    }

    /// A nearby voice interrupted playback. Consume once to stop the speaker
    /// promptly. Authorization of the decoded command remains a separate step.
    pub fn take_interruption(&mut self) -> bool {
        std::mem::take(&mut self.segment.interrupted)
    }

    /// Return at most one preview per pause for local recognition. This does
    /// not end a turn. Compare the entire final waveform before reusing it.
    pub fn take_preview(&mut self, pause_ms: u32) -> Option<Vec<f32>> {
        self.segment.preview(pause_ms.clamp(300, 3000) as usize)
    }

    /// Feed normalized PCM, typically 320 samples per callback. For recordings
    /// covering multiple utterances, drain further results by pushing &[].
    /// A legacy RMS setting is outside the probability range and uses 0.40.
    pub fn push(&mut self, mut samples: &[f32], threshold: f32, pause_ms: u32) -> Option<Vec<f32>> {
        if !samples.iter().all(|s| s.is_finite()) {
            self.reset();
            return None;
        }
        let open = if (0.35..=0.85).contains(&threshold) {
            threshold
        } else {
            0.40
        };
        let pause = pause_ms.clamp(300, 3000) as usize;
        while !samples.is_empty() {
            let n = (STEP - self.filled).min(samples.len());
            for (dst, src) in self.frame[self.filled..].iter_mut().zip(&samples[..n]) {
                *dst = src.clamp(-1., 1.);
            }
            self.filled += n;
            samples = &samples[n..];
            if self.filled == STEP {
                self.filled = 0;
                if self.residual_steps != 0 {
                    if level(&self.frame) < self.segment.echo.minimum() {
                        // Keep quiet consonants for a following word without
                        // treating residual playback as a new speech onset.
                        self.residual_steps -= 1;
                        self.segment.pre.extend(&self.frame);
                        continue;
                    }
                    self.residual_steps = 0;
                }
                self.score = self.model.predict(&self.frame, &mut self.state);
                if let Some(utterance) =
                    self.segment
                        .step(&self.frame, self.score, open, pause, |clip| {
                            confirm_quiet(&self.model, clip, open)
                        })
                {
                    self.ready.push_back(utterance);
                }
            }
        }
        self.ready.pop_front()
    }
}

// A very quiet one-word request can cross the attack threshold only on its
// last syllable. Recheck at most 768 ms of an otherwise rejected candidate
// with a fresh state. Never boost the audio sent to recognition, the live
// recurrent state, or a candidate containing speaker playback.
fn confirm_quiet(model: &model::Model, clip: &[f32], open: f32) -> bool {
    let frames = clip.as_chunks::<STEP>().0;
    if frames.iter().any(|f| level(f) > 0.004) {
        return false;
    }
    let mut state = model::State::default();
    let mut consecutive = 0;
    for frame in frames.iter().take(24) {
        let boosted = frame.map(|s| (s * 8.).clamp(-1., 1.));
        if model.predict(&boosted, &mut state) >= open.max(0.65) {
            consecutive += STEP_MS;
            if consecutive >= MIN_VOICED {
                return true;
            }
        } else {
            consecutive = 0;
        }
    }
    false
}

#[derive(Default)]
struct Segment {
    pre: VecDeque<f32>,
    phrase: Vec<f32>,
    attack: usize,
    voiced_ms: usize,
    far_ms: usize,
    consecutive_far_ms: usize,
    far_tail_ms: usize,
    quiet_ms: usize,
    previewed: bool,
    near: f32,
    echo: Echo,
    interrupted: bool,
    playback_in_pre: usize,
}

impl Segment {
    fn preview(&mut self, pause: usize) -> Option<Vec<f32>> {
        // Wait for a real pause and leave time for ordinary 16 kHz commands.
        // Skip long dictation, likely playback and ambiguous short sounds.
        let remaining = pause.saturating_sub(self.quiet_ms).div_ceil(STEP_MS);
        if self.previewed
            || !(3..=7).contains(&remaining)
            || self.quiet_ms < 448
            || self.voiced_ms < MIN_VOICED
            || self.echo.playing
            || self.playback_in_pre > 0
            || self.phrase.is_empty()
            || self.phrase.len() > 8_000 * PER_MS
        {
            return None;
        }
        self.previewed = true;
        // Project only the trim point. Even one differing sample in the
        // eventual endpoint makes the decoder discard this result.
        let mut candidate = self.phrase.clone();
        candidate.resize(candidate.len() + remaining * STEP, 0.);
        Some(near_part(candidate, self.far_ms))
    }

    fn playback(&mut self, on: bool, level: f32) {
        if self.echo.playing != on {
            self.echo.playing = on;
            self.echo.elapsed = 0;
            self.attack = 0;
        }
        self.echo.output = level.clamp(0., 1.);
    }

    fn step(
        &mut self,
        frame: &[f32; STEP],
        score: f32,
        open: f32,
        pause: usize,
        verify_quiet: impl FnOnce(&[f32]) -> bool,
    ) -> Option<Vec<f32>> {
        let close = (open - 0.15).max(0.15);
        let rms = level(frame);
        if self.echo.playing {
            self.playback_in_pre = PREROLL;
        } else if self.phrase.is_empty() {
            self.playback_in_pre = self.playback_in_pre.saturating_sub(STEP);
        }
        if self.phrase.is_empty() {
            if self.pre.len() == PREROLL {
                self.pre.drain(..STEP);
            }
            self.pre.extend(frame);
            let over_voice = self.echo.playing;
            // A distant voice which just ended the turn can otherwise open
            // another one two steps later. Keep the same distance test only
            // while that speech continues. A pause or nearby onset clears it.
            if self.far_tail_ms != 0 {
                if !over_voice && score >= close && rms < self.near * FAR_SHARE {
                    self.far_tail_ms = self.far_tail_ms.saturating_sub(STEP_MS);
                    return None;
                }
                self.far_tail_ms = 0;
            }
            let positive = if over_voice {
                self.echo.near(score, rms, open, close)
            } else {
                score >= open
            };
            if !positive {
                self.attack = 0;
                return None;
            }
            self.attack += 1;
            let required = if over_voice { 3 } else { 2 };
            if self.attack < required {
                return None;
            }
            self.interrupted |= over_voice;
            self.phrase.extend(self.pre.drain(..));
            self.voiced_ms = self.attack * STEP_MS;
            self.attack = 0;
            self.near = rms;
            self.far_ms = 0;
            self.consecutive_far_ms = 0;
            self.quiet_ms = 0;
            self.previewed = false;
            return None;
        }

        self.phrase.extend_from_slice(frame);
        if score >= close {
            self.voiced_ms += STEP_MS;
            if rms >= FAR_SHARE * self.near {
                self.near += (rms - self.near) * 0.05;
                self.quiet_ms = 0;
                self.previewed = false;
                self.consecutive_far_ms = 0;
            } else {
                // A quieter voice (e.g. television) cannot extend this turn.
                self.far_ms += STEP_MS;
                self.consecutive_far_ms += STEP_MS;
                self.quiet_ms += STEP_MS;
            }
        } else {
            self.quiet_ms += STEP_MS;
            self.consecutive_far_ms = 0;
        }

        // End on the last complete frame within 30 seconds, without dropping
        // the next partial step or resetting the recurrent state.
        if self.quiet_ms < pause && self.phrase.len() + STEP <= MAX_SAMPLES {
            return None;
        }
        let phrase = std::mem::take(&mut self.phrase);
        if self.near >= NEAR_FLOOR && self.far_ms >= 1000 && self.consecutive_far_ms >= 500 {
            self.far_tail_ms = 1000;
        }
        let accepted =
            self.voiced_ms >= MIN_VOICED || (self.playback_in_pre == 0 && verify_quiet(&phrase));
        accepted.then(|| near_part(phrase, self.far_ms))
    }
}

#[derive(Default)]
struct Echo {
    playing: bool,
    filtered: bool,
    output: f32,
    elapsed: usize,
    learned: usize,
    peak: f32,
}

impl Echo {
    fn minimum(&self) -> f32 {
        let limit = (self.peak * 8.).max(NEAR_FLOOR);
        // With a synchronized raw playback check, a transient AEC leak
        // during calibration must not gate out the user's entire phrase.
        if self.filtered {
            limit.min(0.015)
        } else {
            limit
        }
    }

    fn near(&mut self, score: f32, rms: f32, open: f32, close: f32) -> bool {
        self.elapsed = self.elapsed.saturating_add(STEP_MS);
        let warm = self.elapsed > if self.filtered { 100 } else { 250 };
        let calibrated = self.learned == 10;
        if warm && calibrated && score >= open && rms >= self.minimum() {
            return true;
        }

        // On headphones the microphone can hear almost nothing. During the
        // initial calibration also use the actual playing waveform as a cue.
        // With a synchronized reference, even a quiet speaker has a known
        // signal. Calibrate the residual before the user's first loud word.
        if score >= close || (!calibrated && warm && (self.filtered || self.output >= 0.25)) {
            let heard = if calibrated {
                // Allow ~2x growth per second. A rapid rise is the user's
                // onset and must not immediately raise the interruption bar.
                rms.min(self.peak * 1.02243)
            } else {
                self.learned += 1;
                rms
            };
            self.peak = (self.peak * 0.995).max(heard).max(0.0005);
        } else {
            self.peak = (self.peak * 0.9995).max(0.0005);
        }
        false
    }
}

fn level(samples: &[f32]) -> f32 {
    let square = samples.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
    (square / samples.len() as f64).sqrt() as f32
}

/// Locate the louder speaker without removing pauses or joining words.
/// For short commands in sustained background speech, fade the far voice to
/// zero over whole 32 ms steps. Leave longer dictation intact.
fn near_part(mut samples: Vec<f32>, far_ms: usize) -> Vec<f32> {
    const SPREAD: usize = 4;
    let levels: Vec<_> = samples
        .as_chunks::<STEP>()
        .0
        .iter()
        .map(|f| level(f))
        .collect();
    let top = levels
        .windows(5)
        .map(|w| w.iter().sum::<f32>() / 5.)
        .fold(0., f32::max);
    let span = (top * if far_ms >= 500 { 0.30 } else { 0.12 }).max(0.0005);
    let Some(first) = levels.iter().position(|&v| v >= span) else {
        return samples;
    };
    let last = levels.iter().rposition(|&v| v >= span).unwrap_or(first);
    if far_ms >= 1000 {
        let mut keep = vec![false; levels.len()];
        for (i, &v) in levels.iter().enumerate() {
            if v >= span {
                keep[i.saturating_sub(SPREAD)..(i + SPREAD + 1).min(levels.len())].fill(true);
            }
        }
        if keep.iter().filter(|&&yes| yes).count() * STEP_MS < 1200 {
            let mut gain = if keep[0] { 1. } else { 0. };
            for (frame, audible) in samples.as_chunks_mut::<STEP>().0.iter_mut().zip(keep) {
                let target = if audible { 1. } else { 0. };
                for (i, s) in frame.iter_mut().enumerate() {
                    *s *= gain + (target - gain) * (i + 1) as f32 / STEP as f32;
                }
                gain = target;
            }
        }
    }
    let from = (first.saturating_sub(SPREAD) * STEP).saturating_sub(200 * PER_MS);
    let to = ((last + 1 + SPREAD) * STEP + 300 * PER_MS).min(samples.len());
    if from + samples.len() - to >= 300 * PER_MS {
        samples.truncate(to);
        samples.drain(..from);
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(s: &mut Segment, score: f32, amplitude: f32) -> Option<Vec<f32>> {
        s.step(&[amplitude; STEP], score, 0.4, 300, |_| false)
    }

    #[test]
    fn equal_length_corruption_is_rejected_before_inference() {
        let bytes = vec![0u8; MODEL_BYTES as usize];
        let Err(error) = VoiceDetector::from_bytes(&bytes) else {
            panic!("invalid weights enabled capture");
        };
        assert!(error.to_string().contains("checksum"));
    }

    #[test]
    #[ignore = "requires BURNOS_SILERO"]
    fn direct_quiet_retry_rejects_noise_and_clicks() -> Result<()> {
        let path = std::env::var_os("BURNOS_SILERO").ok_or("Set BURNOS_SILERO")?;
        let detector = VoiceDetector::load(Path::new(&path))?;
        let mut audio = vec![0.; 24 * STEP];
        assert!(!confirm_quiet(&detector.model, &audio, 0.4));
        let mut seed = 42_u32;
        for n in 0..16 {
            for (i, x) in audio.iter_mut().enumerate() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let white = (seed as f32 / u32::MAX as f32) - 0.5;
                let hum = (i as f32 * std::f32::consts::TAU * 60. / 16_000.).sin();
                let click = if (i + n * 17) % 2129 == 0 { 0.05 } else { 0. };
                *x = white * 0.003 + hum * 0.002 + click;
            }
            assert!(audio.as_chunks::<STEP>().0.iter().all(|f| level(f) < 0.004));
            assert!(!confirm_quiet(&detector.model, &audio, 0.4));
        }
        Ok(())
    }

    #[test]
    fn two_consecutive_steps_to_open_hysteresis_and_preroll() {
        let mut s = Segment::default();
        for _ in 0..30 {
            tick(&mut s, 0.1, 0.);
        }
        tick(&mut s, 0.95, 0.2);
        tick(&mut s, 0.39, 0.);
        tick(&mut s, 0.40, 0.2);
        assert!(s.phrase.is_empty());
        tick(&mut s, 0.40, 0.2);
        assert_eq!(s.phrase.len(), PREROLL);
        assert_eq!(s.phrase[PREROLL - 4 * STEP], 0.2);
        assert_eq!(s.voiced_ms, 64);
        for _ in 0..6 {
            tick(&mut s, 0.25, 0.2);
        }
        assert_eq!(s.voiced_ms, 256);
        for _ in 0..9 {
            assert!(tick(&mut s, 0.24, 0.2).is_none());
        }
        let said = tick(&mut s, 0.24, 0.2).unwrap();
        assert_eq!(said.len(), PREROLL + 16 * STEP);
        assert!(s.phrase.is_empty());
    }

    #[test]
    fn false_start_is_not_part_of_the_next_phrase() {
        let mut s = Segment::default();
        for _ in 0..7 {
            tick(&mut s, 0.9, 0.7);
        }
        for _ in 0..10 {
            assert!(tick(&mut s, 0., 0.).is_none());
        }
        assert!(s.phrase.is_empty());
        for _ in 0..8 {
            tick(&mut s, 0.9, 0.1);
        }
        let next = (0..10).find_map(|_| tick(&mut s, 0., 0.)).unwrap();
        assert!(next.iter().all(|&x| x <= 0.1));
    }

    #[test]
    fn playback_excludes_quiet_retry_even_after_the_speaker_stops() {
        let mut s = Segment::default();
        s.playback(true, 0.8);
        tick(&mut s, 0.9, 0.001);
        s.playback(false, 0.);
        for _ in 0..4 {
            tick(&mut s, 0.9, 0.001);
        }
        for _ in 0..10 {
            assert!(
                s.step(&[0.; STEP], 0., 0.4, 300, |_| panic!(
                    "replayed speaker audio"
                ))
                .is_none()
            );
        }
        assert!(s.phrase.is_empty());
    }

    #[test]
    fn speech_in_the_distance_cannot_extend_the_near_turn() {
        let mut s = Segment::default();
        for _ in 0..10 {
            tick(&mut s, 0.95, 0.1);
        }
        for _ in 0..9 {
            assert!(tick(&mut s, 0.95, 0.02).is_none());
        }
        assert_eq!(s.near, 0.1);
        tick(&mut s, 0.95, 0.06);
        assert_eq!(s.quiet_ms, 0);
        for _ in 0..9 {
            assert!(tick(&mut s, 0.95, 0.02).is_none());
        }
        assert!(tick(&mut s, 0.95, 0.02).is_some());
        assert_eq!(s.far_ms, 19 * STEP_MS);
    }

    #[test]
    fn sustained_distant_tail_releases_on_near_speech_silence_or_timeout() {
        let mixed = || {
            let mut s = Segment::default();
            for _ in 0..12 {
                s.step(&[0.15; STEP], 0.95, 0.4, 1000, |_| false);
            }
            let out = (0..32).find_map(|_| s.step(&[0.01; STEP], 0.95, 0.4, 1000, |_| false));
            assert!(out.is_some());
            assert!(s.phrase.is_empty());
            s
        };
        for (silence, delay, amplitude) in [(false, 5, 0.10), (true, 5, 0.01), (false, 32, 0.01)] {
            let mut s = mixed();
            for _ in 0..delay {
                tick(&mut s, 0.95, 0.01);
                assert!(s.phrase.is_empty());
            }
            if silence {
                tick(&mut s, 0.01, 0.);
            }
            tick(&mut s, 0.95, amplitude);
            tick(&mut s, 0.95, amplitude);
            assert!(!s.phrase.is_empty());
        }
    }

    #[test]
    fn stuck_input_is_bounded_and_the_next_frame_starts_fresh() {
        let mut s = Segment::default();
        let full = (0..1000).find_map(|_| tick(&mut s, 0.99, 0.1)).unwrap();
        assert_eq!(full.len(), MAX_SAMPLES / STEP * STEP);
        assert!(s.phrase.is_empty());
        tick(&mut s, 0.99, 0.1);
        assert_eq!(s.pre.len(), STEP);
    }

    #[test]
    fn crowded_short_command_fades_the_far_voice_without_collapsing_pauses() {
        let mut pcm = vec![0.01; 50 * STEP];
        pcm[6 * STEP..12 * STEP].fill(0.1);
        pcm[29 * STEP..36 * STEP].fill(0.1);
        assert_eq!(near_part(pcm.clone(), 999), pcm);
        let cleaned = near_part(pcm.clone(), 1024);
        assert_eq!(pcm.len(), cleaned.len());
        assert_eq!(cleaned[8 * STEP], 0.1);
        assert_eq!(cleaned[30 * STEP], 0.1);
        assert_eq!(cleaned[19 * STEP], 0.);
        assert!(cleaned[16 * STEP] > cleaned[17 * STEP - 1]);
        assert!(cleaned[25 * STEP] < cleaned[26 * STEP - 1]);
        pcm[..20 * STEP].fill(0.1);
        assert_eq!(near_part(pcm.clone(), 1024), pcm);
    }

    #[test]
    fn quiet_speaker_echo_then_three_near_steps_interrupt() {
        let mut s = Segment::default();
        s.playback(true, 0.);
        for _ in 0..32 {
            tick(&mut s, 0.01, 0.0008);
        }
        assert_eq!(s.echo.learned, 0);
        s.playback(true, 0.6);
        for _ in 0..16 {
            tick(&mut s, 0.01, 0.001);
        }
        assert_eq!(s.echo.learned, 10);
        tick(&mut s, 0.02, 0.05);
        for _ in 0..2 {
            tick(&mut s, 0.90, 0.019);
            assert!(!s.interrupted);
        }
        tick(&mut s, 0.90, 0.019);
        assert!(s.interrupted);
        assert_eq!(s.voiced_ms, 96);
        assert_eq!(s.phrase.len(), PREROLL);
    }

    #[test]
    fn loud_return_and_single_click_do_not_interrupt() {
        let mut s = Segment::default();
        s.playback(true, 0.8);
        for _ in 0..24 {
            tick(&mut s, 0.7, 0.018);
        }
        for _ in 0..24 {
            tick(&mut s, 0.9, 0.04);
        }
        tick(&mut s, 0.01, 0.8);
        assert_eq!(s.echo.learned, 10);
        assert!(!s.interrupted);
        assert!(s.phrase.is_empty());
    }

    #[test]
    fn rising_onset_is_not_learned_as_echo() {
        // Measured onset in the mac.15 lifecycle regression case.
        let mut s = Segment::default();
        s.playback(true, 0.6);
        for _ in 0..32 {
            tick(&mut s, 0.01, 0.00157);
        }
        for (p, rms) in [
            (0.5783, 0.00639),
            (0.2375, 0.00331),
            (0.1235, 0.00170),
            (0.0823, 0.00171),
            (0.0281, 0.00152),
            (0.0251, 0.00257),
            (0.0182, 0.00184),
            (0.0175, 0.00165),
            (0.0176, 0.00146),
            (0.0877, 0.00501),
            (0.2993, 0.01086),
            (0.2697, 0.00552),
            (0.9453, 0.02975),
            (0.9934, 0.02372),
            (0.9925, 0.01970),
        ] {
            assert!(!s.interrupted);
            tick(&mut s, p, rms);
        }
        assert!(s.interrupted);
    }
}
