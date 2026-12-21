//! Pitch/noise prediction and the adaptive residual decoder.
use super::encoder::BiLstm;
use super::math::{Conv, Frames, Style};
use super::weights::{Result, Weights};

struct Pool {
    taps: Vec<f32>,
    bias: Vec<f32>,
}

impl Pool {
    // Depthwise transposed convolution: stride 2, padding 1, output padding 1.
    fn apply(&self, input: &Frames) -> Frames {
        let d = input.width;
        let mut out = Frames::zeros(input.len() * 2, d);
        for (t, row) in input.rows().enumerate() {
            let next = &input.x[(t + 1) * d..];
            let (even, odd) = out.x[t * 2 * d..(t + 1) * 2 * d].split_at_mut(d);
            for (i, k) in self.taps.as_chunks::<3>().0.iter().enumerate() {
                even[i] = self.bias[i] + row[i] * k[1];
                odd[i] = self.bias[i] + row[i] * k[2] + next.get(i).copied().unwrap_or(0.) * k[0];
            }
        }
        out
    }
}

struct Block {
    first: (Style, Conv),
    second: (Style, Conv),
    shortcut: Option<Conv>,
    pool: Option<Pool>,
}
impl Block {
    fn load(
        w: &Weights,
        name: &str,
        input: usize,
        output: usize,
        [first, second, skip, pool]: [usize; 4],
    ) -> Result<Self> {
        let half = |n, id, width| -> Result<_> {
            let norm = Style::load(w, &format!("{name}.norm{n}"), width)?;
            let conv = Conv::load(w, id, &format!("{name}.conv{n}"), width, output, 3)?;
            Ok((norm, conv))
        };
        let pool = if pool == 0 {
            None
        } else {
            Some(Pool {
                taps: w.take(&format!("onnx::ConvTranspose_{pool}"), input * 3)?,
                bias: w.take(&format!("{name}.pool.bias"), input)?,
            })
        };
        let shortcut = if skip == 0 {
            None
        } else {
            Some(Conv::load(w, skip, "", input, output, 1)?)
        };
        Ok(Self {
            first: half(1, first, input)?,
            second: half(2, second, output)?,
            shortcut,
            pool,
        })
    }

    fn apply(&self, mut x: Frames, style: &[f32], stop: &dyn Fn() -> bool) -> Option<Frames> {
        if stop() {
            return None;
        }
        // A pointwise shortcut commutes with nearest-neighbor duplication.
        let skip = self
            .shortcut
            .as_ref()
            .map_or_else(|| x.clone(), |conv| conv.apply(&x, 1));
        x.instance_norm(&self.first.0.params(style));
        x.leaky(0.2);
        if let Some(pool) = &self.pool {
            x = pool.apply(&x);
        }
        let mut y = self.first.1.apply(&x, 1);
        if stop() {
            return None;
        }
        y.instance_norm(&self.second.0.params(style));
        y.leaky(0.2);
        let mut y = self.second.1.apply(&y, 1);
        let repeats = if self.pool.is_some() { 2 } else { 1 };
        for (row, shortcut) in y.x.chunks_exact_mut(skip.width * repeats).zip(skip.rows()) {
            for part in row.chunks_exact_mut(skip.width) {
                for (a, b) in part.iter_mut().zip(shortcut) {
                    *a = (*a + b) * std::f32::consts::FRAC_1_SQRT_2;
                }
            }
        }
        Some(y)
    }
}

struct Curve {
    blocks: [Block; 3],
    project: Conv,
    downsample: Conv,
}
impl Curve {
    fn load(w: &Weights, name: &str, offset: usize, down: usize) -> Result<Self> {
        let prefix = format!("predictor.{name}");
        let block = |n, input, output, ids: [usize; 4]| {
            Block::load(
                w,
                &format!("{prefix}.{n}"),
                input,
                output,
                ids.map(|id| if id == 0 { 0 } else { id + offset }),
            )
        };
        Ok(Self {
            blocks: [
                block(0, 512, 512, [7499, 7506, 0, 0])?,
                block(1, 512, 256, [7516, 7523, 7527, 7513])?,
                block(2, 256, 256, [7534, 7541, 0, 0])?,
            ],
            project: Conv::load(w, 0, &format!("{prefix}_proj"), 256, 1, 1)?,
            downsample: Conv::load(w, down, &format!("decoder.{name}_conv"), 1, 1, 3)?,
        })
    }
    fn apply(&self, mut x: Frames, style: &[f32], stop: &dyn Fn() -> bool) -> Option<Frames> {
        for block in &self.blocks {
            x = block.apply(x, style, stop)?;
        }
        Some(self.project.apply(&x, 1))
    }
}

pub(super) struct Decoder {
    shared: BiLstm,
    pitch: Curve,
    noise: Curve,
    encode: Block,
    project: Conv,
    decode: [Block; 4],
}
impl Decoder {
    pub fn load(w: &Weights) -> Result<Self> {
        Ok(Self {
            shared: BiLstm::load(w, 7490, 640)?,
            pitch: Curve::load(w, "F0", 0, 7651)?,
            noise: Curve::load(w, "N", 49, 7654)?,
            encode: Block::load(w, "decoder.encode", 514, 1024, [7661, 7668, 7671, 0])?,
            project: Conv::load(w, 7674, "decoder.asr_res.0", 512, 64, 1)?,
            decode: [
                Block::load(w, "decoder.decode.0", 1090, 1024, [7681, 7688, 7691, 0])?,
                Block::load(w, "decoder.decode.1", 1090, 1024, [7698, 7705, 7708, 0])?,
                Block::load(w, "decoder.decode.2", 1090, 1024, [7715, 7722, 7725, 0])?,
                Block::load(w, "decoder.decode.3", 1090, 512, [7735, 7742, 7746, 7732])?,
            ],
        })
    }

    pub fn apply(
        &self,
        timing: &Frames,
        acoustic: &Frames,
        style: &[f32],
        stop: &dyn Fn() -> bool,
    ) -> Option<(Frames, Vec<f32>)> {
        let (speaker, prosody) = style.split_at(128);
        let shared = self.shared.apply(timing, stop)?;
        let pitch = self.pitch.apply(shared.clone(), prosody, stop)?;
        let noise = self.noise.apply(shared, prosody, stop)?;
        let f = self.pitch.downsample.strided(&pitch, 1, 2, 1);
        let n = self.noise.downsample.strided(&noise, 1, 2, 1);
        let mut x = self
            .encode
            .apply(Frames::join(&[acoustic, &f, &n]), speaker, stop)?;
        let skip = self.project.apply(acoustic, 1);
        for block in &self.decode {
            x = block.apply(Frames::join(&[&x, &skip, &f, &n]), speaker, stop)?;
        }
        Some((x, pitch.x))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn depthwise_upsampling_does_not_mix_channels() {
        let pool = Pool {
            taps: vec![1., 2., 3., 4., 5., 6.],
            bias: vec![1., -1.],
        };
        let x = Frames {
            width: 2,
            x: vec![1., 10., 2., 20.],
        };
        assert_eq!(pool.apply(&x).x, [3., 49., 6., 139., 5., 99., 7., 119.]);
    }
}
