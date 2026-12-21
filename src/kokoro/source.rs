//! Harmonic excitation and the 20-point transforms of Kokoro v0.19.
use super::math::{Frames, product};
use super::weights::{Result, Weights};
use std::f32::consts::{PI, TAU};

const STEP: usize = 300;
const FFT: usize = 20;
const BINS: usize = 11;
const HOP: usize = 5;

pub(super) struct Source {
    mix: Vec<f32>,
    bias: f32,
    forward: Vec<f32>,
    inverse: Vec<f32>,
    window: Vec<f32>,
}

impl Source {
    pub fn load(w: &Weights) -> Result<Self> {
        // The exported STFT uses a periodic Hann window and centered,
        // reflected padding. Its 20-point basis is small enough to precompute.
        let mut forward = vec![0.; 2 * BINS * FFT];
        for k in 0..BINS {
            for n in 0..FFT {
                let angle = std::f64::consts::TAU * n as f64 / FFT as f64;
                let window = 0.5 - 0.5 * angle.cos();
                let (sin, cos) = (angle * k as f64).sin_cos();
                forward[k * FFT + n] = (window * cos) as f32;
                if k != 0 && k != BINS - 1 {
                    forward[(k + BINS) * FFT + n] = (-window * sin) as f32;
                }
            }
        }
        Ok(Self {
            mix: w.take("onnx::MatMul_7750", 9)?,
            bias: w.take("decoder.generator.m_source.l_linear.bias", 1)?[0],
            forward,
            inverse: w.take("decoder.generator.stft.stft.inverse_basis", 2 * BINS * FFT)?,
            window: w.take("decoder.generator.stft.stft.window_sum", FFT)?,
        })
    }

    fn excite(&self, pitch: &[f32]) -> Vec<f32> {
        // Interpolate the cumulative phase at half-pixel centers, as in the
        // model's linear resize. Padding in the model repeats endpoint values.
        let mut phases = Vec::with_capacity(pitch.len());
        let mut phase = [0f64; 9];
        for &f0 in pitch {
            for (k, value) in phase.iter_mut().enumerate() {
                let f = f0 as f64 * (k + 1) as f64 / super::RATE as f64;
                *value += (f - f.floor()) * std::f64::consts::TAU * STEP as f64;
            }
            phases.push(phase);
        }
        // A weighted sum of independent normal samples is normal with
        // variance equal to the sum of the squared mixing coefficients.
        let noise_gain = self.mix.iter().map(|x| x * x).sum::<f32>().sqrt();
        let mut noise = Noise::default();
        let mut audio = Vec::with_capacity(pitch.len() * STEP);
        for (frame, f0) in pitch.iter().enumerate() {
            let voiced = *f0 > 10.;
            let gain = noise_gain * if voiced { 0.003 } else { 0.1 / 3. };
            for i in 0..STEP {
                let mut sample = self.bias + gain * noise.next();
                if voiced {
                    let left = if i < STEP / 2 {
                        frame.saturating_sub(1)
                    } else {
                        frame
                    };
                    let right = if i < STEP / 2 {
                        frame
                    } else {
                        (frame + 1).min(pitch.len() - 1)
                    };
                    let ratio = (((i + STEP / 2) % STEP) as f64 + 0.5) / STEP as f64;
                    for (j, &mix) in self.mix.iter().enumerate() {
                        let a = phases[left][j];
                        let b = phases[right][j];
                        sample += 0.1 * mix * (a + ratio * (b - a)).sin() as f32;
                    }
                }
                audio.push(sample.tanh());
            }
        }
        audio
    }

    pub fn spectrum(&self, pitch: &[f32]) -> Frames {
        let signal = self.excite(pitch);
        let mut padded = Vec::with_capacity(signal.len() + FFT);
        padded.extend(signal[1..=FFT / 2].iter().rev());
        padded.extend(&signal);
        padded.extend(
            signal[signal.len() - FFT / 2 - 1..signal.len() - 1]
                .iter()
                .rev(),
        );
        let n = signal.len() / HOP + 1;
        let mut frames = Vec::with_capacity(n * FFT);
        for row in padded.windows(FFT).step_by(HOP) {
            frames.extend_from_slice(row);
        }
        let mut spec = Frames::zeros(n, 2 * BINS);
        product(&frames, &self.forward, FFT, true, &mut spec.x);
        for row in spec.x.as_chunks_mut::<{ 2 * BINS }>().0 {
            let (real, imag) = row.split_at_mut(BINS);
            for (r, i) in real.iter_mut().zip(imag) {
                let phase = if *i == 0. && *r < 0. {
                    -PI
                } else {
                    i.atan2(*r)
                };
                *r = (*r * *r + *i * *i).sqrt();
                *i = phase;
            }
        }
        spec
    }

    pub fn waveform(&self, mut prediction: Frames) -> Vec<f32> {
        for row in prediction.x.as_chunks_mut::<{ 2 * BINS }>().0 {
            let (magnitude, phase) = row.split_at_mut(BINS);
            for (m, p) in magnitude.iter_mut().zip(phase) {
                let (sin, cos) = p.sin().sin_cos();
                let level = m.exp();
                *m = level * cos;
                *p = level * sin;
            }
        }
        let mut frames = vec![0.; prediction.len() * FFT];
        product(&prediction.x, &self.inverse, 2 * BINS, false, &mut frames);
        let length = (prediction.len() - 1) * HOP;
        let mut output = vec![0.; length + FFT];
        for (n, frame) in frames.as_chunks::<FFT>().0.iter().enumerate() {
            for (value, sample) in output[n * HOP..].iter_mut().zip(frame) {
                *value += sample;
            }
        }
        // Apply the export's overlap normalization and crop centered padding.
        for t in 0..length {
            let i = t + FFT / 2;
            let window = self.window[i.min(FFT - 1)];
            output[t] = output[i] * (FFT / HOP) as f32 / window;
        }
        output.truncate(length);
        output
    }
}

// Reproducible Gaussian source noise. This seed is local to one utterance.
// It is deliberately unrelated to any authentication or security state.
struct Noise {
    state: u32,
    spare: Option<f32>,
}
impl Default for Noise {
    fn default() -> Self {
        Self {
            state: 0x6d2b_79f5,
            spare: None,
        }
    }
}
impl Noise {
    fn uniform(&mut self) -> f32 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 17;
        self.state ^= self.state << 5;
        self.state as f32 / u32::MAX as f32
    }
    fn next(&mut self) -> f32 {
        if let Some(x) = self.spare.take() {
            return x;
        }
        let r = (-2. * self.uniform().ln()).sqrt();
        let (sin, cos) = (TAU * self.uniform()).sin_cos();
        self.spare = Some(r * sin);
        r * cos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_noise_has_unit_variance_and_replays_locally() {
        let mut a = Noise::default();
        let mut b = Noise::default();
        let mut sum = 0.;
        let mut squares = 0.;
        for _ in 0..100_000 {
            let x = a.next();
            assert_eq!(x, b.next());
            sum += x;
            squares += x * x;
        }
        assert!((sum / 100_000.).abs() < 0.01);
        assert!((squares / 100_000. - 1.).abs() < 0.02);
    }
}
