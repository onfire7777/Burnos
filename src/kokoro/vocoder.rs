//! Two stages of harmonic conditioning and dilated residual convolutions.
use super::math::{Conv, Frames, Style, Upsample};
use super::source::Source;
use super::weights::{Result, Weights};
use rayon::prelude::*;

// Only the square of the sine is used, so a period of π suffices. Split π
// into two parts to avoid cancellation near multiples. On [-π/2, π/2] the
// next sine series term is < 7e-10. The polynomial vectorizes across
// channels on both targets. Tests compare against the scalar sine.
fn sin_squared(x: f32) -> f32 {
    const HI: f32 = 804. / 256.;
    const LO: f32 = (std::f64::consts::PI - HI as f64) as f32;
    let periods = (x * std::f32::consts::FRAC_1_PI).round_ties_even();
    let r = (x - periods * HI) - periods * LO;
    let z = r * r;
    let p = 1. / 362_880. + z * (-1. / 39_916_800. + z / 6_227_020_800.);
    let p = 1. / 120. + z * (-1. / 5_040. + z * p);
    let s = r * (1. + z * (-1. / 6. + z * p));
    s * s
}

struct Snake {
    style: Style,
    alpha: Vec<f32>,
    conv: Conv,
    dilation: usize,
}
impl Snake {
    fn apply(&self, mut x: Frames, speaker: &[f32]) -> Frames {
        x.instance_norm(&self.style.params(speaker));
        x.x.par_chunks_mut(256 * x.width).for_each(|chunk| {
            for row in chunk.chunks_exact_mut(x.width) {
                for (v, &alpha) in row.iter_mut().zip(&self.alpha) {
                    *v += sin_squared(*v * alpha) / alpha;
                }
            }
        });
        self.conv.apply(&x, self.dilation)
    }
}

struct Residual(Vec<(Snake, Snake)>);

impl Residual {
    fn load(w: &Weights, name: &str, base: usize, width: usize, kernel: usize) -> Result<Self> {
        let mut layers = Vec::new();
        for (i, dilation) in [1, 3, 5].into_iter().enumerate() {
            let layer = |side: usize, dilation: usize| -> Result<Snake> {
                let id = base + (2 * i + side - 1) * 7;
                Ok(Snake {
                    style: Style::load(w, &format!("{name}.adain{side}.{i}"), width)?,
                    alpha: w.take(&format!("{name}.alpha{side}.{i}"), width)?,
                    conv: Conv::load(
                        w,
                        id,
                        &format!("{name}.convs{side}.{i}"),
                        width,
                        width,
                        kernel,
                    )?,
                    dilation,
                })
            };
            layers.push((layer(1, dilation)?, layer(2, 1)?));
        }
        Ok(Self(layers))
    }
    fn apply(
        &self,
        mut x: Frames,
        speaker: &[f32],
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Frames> {
        for (a, b) in &self.0 {
            if stop() {
                return None;
            }
            let y = a.apply(x.clone(), speaker);
            if stop() {
                return None;
            }
            x.plus(&b.apply(y, speaker));
        }
        Some(x)
    }
}

struct Stage {
    up: Upsample,
    source: Conv,
    filter: Residual,
    branches: Vec<Residual>,
}

impl Stage {
    fn load(w: &Weights, index: usize) -> Result<Self> {
        let (width, stride, noise, filter, residual, up) = if index == 0 {
            (256, 10, 12, 7764, 7809, 7802)
        } else {
            (128, 6, 1, 7935, 7985, 7973)
        };
        let name = "decoder.generator";
        let mut branches = Vec::new();
        for (j, kernel) in [3, 7, 11].into_iter().enumerate() {
            let block = format!("{name}.resblocks.{}", index * 3 + j);
            branches.push(Residual::load(w, &block, residual + 42 * j, width, kernel)?);
        }
        Ok(Self {
            up: Upsample::load(w, up, index, width * 2, stride)?,
            source: Conv::load(
                w,
                0,
                &format!("{name}.noise_convs.{index}"),
                22,
                width,
                noise,
            )?,
            filter: Residual::load(
                w,
                &format!("{name}.noise_res.{index}"),
                filter,
                width,
                if index == 0 { 7 } else { 11 },
            )?,
            branches,
        })
    }
    fn apply(
        &self,
        mut x: Frames,
        source: &Frames,
        speaker: &[f32],
        last: bool,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Frames> {
        x.leaky(0.1);
        let filtered = if last {
            self.source.apply(source, 1)
        } else {
            self.source.strided(source, 1, 6, 3)
        };
        let mut hidden = self.filter.apply(filtered, speaker, stop)?;
        hidden.plus(&self.up.apply(&x, last));
        drop(x);
        let branch = |i: usize| self.branches[i].apply(hidden.clone(), speaker, stop);
        // Retain the original summation order. Long phrases use row-level
        // parallelism only, to bound peak activation memory.
        let mut sum = if hidden.x.len() < 4_000_000 {
            let (a, (b, c)) = rayon::join(|| branch(0), || rayon::join(|| branch(1), || branch(2)));
            let mut sum = a?;
            sum.plus(&b?);
            sum.plus(&c?);
            sum
        } else {
            let mut sum = branch(0)?;
            sum.plus(&branch(1)?);
            sum.plus(&branch(2)?);
            sum
        };
        for v in &mut sum.x {
            *v /= 3.;
        }
        Some(sum)
    }
}

pub(super) struct Vocoder {
    source: Source,
    stages: [Stage; 2],
    post: Conv,
}

impl Vocoder {
    pub fn load(w: &Weights) -> Result<Self> {
        Ok(Self {
            source: Source::load(w)?,
            stages: [Stage::load(w, 0)?, Stage::load(w, 1)?],
            post: Conv::load(w, 8107, "decoder.generator.conv_post", 128, 22, 7)?,
        })
    }
    pub fn apply(
        &self,
        hidden: Frames,
        pitch: &[f32],
        speaker: &[f32],
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<f32>> {
        if stop() {
            return None;
        }
        let source = self.source.spectrum(pitch);
        let y = self.stages[0].apply(hidden, &source, speaker, false, stop)?;
        let mut y = self.stages[1].apply(y, &source, speaker, true, stop)?;
        if stop() {
            return None;
        }
        y.leaky(0.01);
        Some(self.source.waveform(self.post.apply(&y, 1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snake_matches_scalar_sine_over_periods() {
        for i in -200_000..=200_000 {
            let x = i as f32 / 100.;
            assert!((sin_squared(x) - x.sin().powi(2)).abs() < 5e-7, "x={x}");
        }
    }
}
