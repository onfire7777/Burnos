//! Fixed-shape CPU inference for the GGML Silero 6.2.0 16 kHz model.
//! Transpose weights only at load time. Each inner loop then visits contiguous
//! output channels, so LLVM can vectorize without reordering any reduction.
use super::STEP;
use crate::Result;

const CONTEXT: usize = 64;
const HIDDEN: usize = 128;
const GATES: usize = HIDDEN * 4;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        self.0
            .split_off(..size)
            .ok_or_else(|| "Truncated Silero model".into())
    }

    fn words(&mut self, expected: &[usize]) -> Result<()> {
        for &n in expected {
            if self.take(4)? != (n as u32).to_le_bytes() {
                return Err("Unexpected Silero version, dimensions or precision".into());
            }
        }
        Ok(())
    }

    // Never allocate from file-provided dimensions. The digest pins tensor
    // order and the shape checks also distinguish e.g. a scalar from a vector.
    fn tensor(&mut self, name: &str, dims: &[usize], half: bool) -> Result<Vec<f32>> {
        self.words(&[dims.len(), name.len(), usize::from(half)])?;
        self.words(dims)?;
        if self.take(name.len())? != name.as_bytes() {
            return Err(format!("Missing Silero tensor {name}").into());
        }
        let n = dims.iter().product::<usize>();
        let floats: Vec<f32> = if half {
            self.take(2 * n)?
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&b| binary16(u16::from_le_bytes(b)))
                .collect()
        } else {
            self.take(4 * n)?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&b| f32::from_le_bytes(b))
                .collect()
        };
        if floats.iter().any(|v| !v.is_finite()) {
            return Err(format!("Nonfinite Silero tensor {name}").into());
        }
        Ok(floats)
    }

    fn vector<const N: usize>(&mut self, name: &str, half: bool) -> Result<[f32; N]> {
        self.tensor(name, &[N], half)?
            .try_into()
            .map_err(|_| "Invalid Silero vector".into())
    }

    fn layer<const OUT: usize>(&mut self, layer: usize, input: usize) -> Result<Conv<OUT>> {
        let prefix = format!("_model.encoder.{layer}.reparam_conv");
        let weights = self.tensor(&format!("{prefix}.weight"), &[3, input, OUT], true)?;
        let bias = self.vector(&format!("{prefix}.bias"), false)?;
        Ok(Conv {
            weights: transpose(weights),
            bias,
        })
    }
}

// IEEE binary16 subnormals are exact integer multiples of 2^-24.
fn binary16(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let magnitude = u32::from(bits & 0x7fff);
    let value = match magnitude >> 10 {
        0 => (magnitude as f32 / 16_777_216.0).to_bits(),
        31 => 0x7f80_0000 | ((magnitude & 1023) << 13),
        _ => (magnitude << 13) + (112 << 23),
    };
    f32::from_bits(sign | value)
}

fn transpose<const N: usize>(matrix: Vec<f32>) -> Vec<[f32; N]> {
    let width = matrix.len() / N;
    (0..width)
        .map(|i| std::array::from_fn(|j| matrix[j * width + i]))
        .collect()
}

struct Conv<const OUT: usize> {
    weights: Vec<[f32; OUT]>,
    bias: [f32; OUT],
}

impl<const OUT: usize> Conv<OUT> {
    fn apply<const IN: usize, const TIME: usize>(
        &self,
        src: &[[f32; IN]],
        stride: usize,
    ) -> [[f32; OUT]; TIME] {
        debug_assert_eq!(src.len().div_ceil(stride), TIME);
        let mut result = [self.bias; TIME];
        for (t, dst) in result.iter_mut().enumerate() {
            for (i, kernel) in self.weights.as_chunks::<3>().0.iter().enumerate() {
                for (k, weights) in kernel.iter().enumerate() {
                    // Zero padding of one on both ends.
                    let at = t * stride + k;
                    if at == 0 || at > src.len() {
                        continue;
                    }
                    let x = src[at - 1][i];
                    for (y, w) in dst.iter_mut().zip(weights) {
                        *y += x * w;
                    }
                }
            }
            for x in dst {
                *x = x.max(0.0);
            }
        }
        result
    }
}

pub(super) struct Model {
    basis: Vec<[f32; 258]>,
    layers: (Conv<128>, Conv<64>, Conv<64>, Conv<128>),
    input: Vec<[f32; GATES]>,
    recurrent: Vec<[f32; GATES]>,
    bias: [f32; GATES],
    projection: [f32; HIDDEN],
    offset: f32,
}

pub(super) struct State {
    context: [f32; CONTEXT],
    hidden: [f32; HIDDEN],
    cell: [f32; HIDDEN],
}

impl Default for State {
    fn default() -> Self {
        Self {
            context: [0.; CONTEXT],
            hidden: [0.; HIDDEN],
            cell: [0.; HIDDEN],
        }
    }
}

impl Model {
    pub(super) fn read(bytes: &[u8]) -> Result<Self> {
        let mut data = Reader(bytes);
        data.words(&[0x67676d6c, 10])?;
        if data.take(10)? != b"silero-16k" {
            return Err("Expected the 16 kHz Silero model".into());
        }
        data.words(&[6, 2, 0, STEP, CONTEXT, 4])?;
        data.words(&[129, 128, 3, 128, 64, 3, 64, 64, 3, 64, 128, 3])?;
        data.words(&[HIDDEN, HIDDEN, HIDDEN, 1])?;

        let layers = (
            data.layer(0, 129)?,
            data.layer(1, 128)?,
            data.layer(2, 64)?,
            data.layer(3, 64)?,
        );
        let shape = &[HIDDEN, GATES];
        let input = transpose(data.tensor("_model.decoder.rnn.weight_ih", shape, false)?);
        let recurrent = transpose(data.tensor("_model.decoder.rnn.weight_hh", shape, false)?);
        let mut bias = data.vector("_model.decoder.rnn.bias_ih", false)?;
        let hidden_bias = data.vector::<GATES>("_model.decoder.rnn.bias_hh", false)?;
        for (a, b) in bias.iter_mut().zip(hidden_bias) {
            *a += b;
        }
        let projection = data.vector("_model.decoder.decoder.2.weight", true)?;
        let offset = data.tensor("_model.decoder.decoder.2.bias", &[], false)?[0];
        let basis =
            transpose(data.tensor("_model.stft.forward_basis_buffer", &[256, 1, 258], true)?);
        if !data.0.is_empty() {
            return Err("Trailing bytes in Silero model".into());
        }
        Ok(Self {
            basis,
            layers,
            input,
            recurrent,
            bias,
            projection,
            offset,
        })
    }

    pub(super) fn predict(&self, frame: &[f32; STEP], state: &mut State) -> f32 {
        let mut audio = [0.; STEP + CONTEXT * 2];
        audio[..CONTEXT].copy_from_slice(&state.context);
        audio[CONTEXT..CONTEXT + STEP].copy_from_slice(frame);
        state.context.copy_from_slice(&frame[STEP - CONTEXT..]);
        for j in 0..CONTEXT {
            audio[CONTEXT + STEP + j] = frame[STEP - 2 - j];
        }

        // Four 256-sample windows, hop 128. Real rows precede imaginary rows.
        let mut spectrum = [[0.; 129]; 4];
        for (t, bins) in spectrum.iter_mut().enumerate() {
            let mut components = [0.; 258];
            for (x, weights) in audio[t * 128..].iter().zip(&self.basis) {
                for (out, w) in components.iter_mut().zip(weights) {
                    *out += w * x;
                }
            }
            for (i, bin) in bins.iter_mut().enumerate() {
                let (re, im) = (components[i], components[i + 129]);
                *bin = (re * re + im * im).sqrt();
            }
        }
        let a = self.layers.0.apply::<129, 4>(&spectrum, 1);
        let b = self.layers.1.apply::<128, 2>(&a, 2);
        let c = self.layers.2.apply::<64, 1>(&b, 2);
        let [features] = self.layers.3.apply::<64, 1>(&c, 1);

        // All LSTM gates read the same previous hidden state.
        let mut gates = self.bias;
        for (i, &x) in features.iter().enumerate() {
            let (wi, wh, h) = (&self.input[i], &self.recurrent[i], state.hidden[i]);
            for j in 0..GATES {
                gates[j] += wi[j] * x + wh[j] * h;
            }
        }
        let mut logit = self.offset;
        for i in 0..HIDDEN {
            let input = sigmoid(gates[i]);
            let forget = sigmoid(gates[i + HIDDEN]);
            let cell = gates[i + 2 * HIDDEN].tanh();
            let output = sigmoid(gates[i + 3 * HIDDEN]);
            state.cell[i] = forget * state.cell[i] + input * cell;
            state.hidden[i] = output * state.cell[i].tanh();
            logit += self.projection[i] * state.hidden[i].max(0.);
        }
        sigmoid(logit)
    }
}

fn sigmoid(x: f32) -> f32 {
    1. / (1. + (-x).exp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_precision_including_subnormals_and_special_values() {
        assert_eq!(binary16(0x8000).to_bits(), (-0.0f32).to_bits());
        assert_eq!(binary16(1), 2f32.powi(-24));
        assert_eq!(binary16(0x0400), 2f32.powi(-14));
        assert_eq!(binary16(0xbc00), -1.);
        assert_eq!(binary16(0x7bff), 65504.);
        assert_eq!(binary16(0x7c00), f32::INFINITY);
        assert!(binary16(0xffff).is_nan());
    }

    #[test]
    fn reader_rejects_wrong_versions_truncation_and_nonfinite_values() {
        let mut bad = b"lmgg\x0a\0\0\0silero-16k".to_vec();
        for n in [5u32, 2, 0, 512, 64, 4] {
            bad.extend(n.to_le_bytes());
        }
        for end in 0..=bad.len() {
            assert!(Model::read(&bad[..end]).is_err());
        }
        let bytes = b"\0\0\0\0\x01\0\0\0\x01\0\0\0x\0\x7c";
        assert!(Reader(bytes).tensor("x", &[], true).is_err());
    }

    #[test]
    fn convolution_uses_zero_padding_and_kernel_order() {
        let c = Conv {
            weights: vec![[1.], [2.], [3.]],
            bias: [-1.],
        };
        let x = [[1.], [2.], [-3.], [4.]];
        assert_eq!(c.apply::<1, 4>(&x, 1), [[7.], [0.], [7.], [4.]]);
        assert_eq!(c.apply::<1, 2>(&x, 2), [[7.], [7.]]);
    }
}
