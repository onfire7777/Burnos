//! All activations are contiguous, time-major rows. Kernels use channels as
//! the innermost axis so an entire tap can be copied at once.
use super::weights::{Result, Weights};
use rayon::prelude::*;

#[cfg(target_os = "macos")]
#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn cblas_sgemm(
        order: i32,
        ta: i32,
        tb: i32,
        m: i32,
        n: i32,
        k: i32,
        alpha: f32,
        a: *const f32,
        lda: i32,
        b: *const f32,
        ldb: i32,
        beta: f32,
        c: *mut f32,
        ldc: i32,
    );
    fn cblas_sgemv(
        order: i32,
        ta: i32,
        m: i32,
        n: i32,
        alpha: f32,
        a: *const f32,
        lda: i32,
        x: *const f32,
        incx: i32,
        beta: f32,
        y: *mut f32,
        incy: i32,
    );
}

pub(super) fn portable_backend() -> bool {
    #[cfg(all(test, target_os = "macos"))]
    {
        static PORTABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *PORTABLE.get_or_init(|| std::env::var_os("BURNOS_KOKORO_PORTABLE").is_some())
    }
    #[cfg(not(all(test, target_os = "macos")))]
    {
        !cfg!(target_os = "macos")
    }
}

/// Write A × B, where B is stored as output rows if `transposed` is true.
pub(super) fn product(a: &[f32], b: &[f32], k: usize, transposed: bool, out: &mut [f32]) {
    let (m, n) = (a.len() / k, b.len() / k);
    assert!(m > 0 && n > 0 && m.max(n).max(k) <= i32::MAX as usize);
    assert_eq!(m * k, a.len());
    assert_eq!(n * k, b.len());
    assert_eq!(m * n, out.len());
    #[cfg(target_os = "macos")]
    {
        #[cfg(test)]
        if portable_backend() {
            return portable(a, b, k, transposed, out);
        }
        let (m, n, k) = (m as i32, n as i32, k as i32);
        const ROW_MAJOR: i32 = 101;
        const NORMAL: i32 = 111;
        const TRANSPOSE: i32 = 112;
        // SAFETY: lengths and integer widths are checked above. All matrices
        // are contiguous and Rust's mutable borrow excludes output aliasing.
        unsafe {
            if m == 1 && transposed {
                cblas_sgemv(
                    ROW_MAJOR,
                    NORMAL,
                    n,
                    k,
                    1.,
                    b.as_ptr(),
                    k,
                    a.as_ptr(),
                    1,
                    0.,
                    out.as_mut_ptr(),
                    1,
                );
            } else {
                cblas_sgemm(
                    ROW_MAJOR,
                    NORMAL,
                    if transposed { TRANSPOSE } else { NORMAL },
                    m,
                    n,
                    k,
                    1.,
                    a.as_ptr(),
                    k,
                    b.as_ptr(),
                    if transposed { k } else { n },
                    0.,
                    out.as_mut_ptr(),
                    n,
                );
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    portable(a, b, k, transposed, out);
}

#[cfg(any(test, not(target_os = "macos")))]
fn portable(a: &[f32], b: &[f32], k: usize, transposed: bool, out: &mut [f32]) {
    let (m, n) = (a.len() / k, b.len() / k);
    // Recurrent and style projections have one input row. Avoid packing a
    // large weight matrix for every single step of the recurrent state.
    if m == 1 && transposed && k.is_multiple_of(8) {
        for (row, out) in b.chunks_exact(k).zip(out) {
            let mut sums = [0.; 8];
            for (x, y) in a.as_chunks::<8>().0.iter().zip(row.as_chunks::<8>().0) {
                for i in 0..8 {
                    sums[i] += x[i] * y[i];
                }
            }
            *out = sums.into_iter().sum();
        }
        return;
    }
    let (rsb, csb) = if transposed {
        (1, k as isize)
    } else {
        (n as isize, 1)
    };
    // SAFETY: product validates A[M,K], B[K,N] (or B[N,K]) and C[M,N].
    // Unit strides follow contiguous rows and C cannot alias either input.
    unsafe {
        matrixmultiply::sgemm(
            m,
            k,
            n,
            1.,
            a.as_ptr(),
            k as isize,
            1,
            b.as_ptr(),
            rsb,
            csb,
            0.,
            out.as_mut_ptr(),
            n as isize,
            1,
        );
    }
}

#[derive(Clone)]
pub(super) struct Frames {
    pub x: Vec<f32>,
    pub width: usize,
}

impl Frames {
    pub fn zeros(len: usize, width: usize) -> Self {
        Self {
            x: vec![0.; len * width],
            width,
        }
    }
    pub fn len(&self) -> usize {
        self.x.len() / self.width
    }
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[f32]> {
        self.x.chunks_exact(self.width)
    }
    pub fn plus(&mut self, other: &Self) {
        assert_eq!(self.x.len(), other.x.len());
        for (a, b) in self.x.iter_mut().zip(&other.x) {
            *a += b;
        }
    }
    pub fn bias(&mut self, bias: &[f32]) {
        for row in self.x.chunks_exact_mut(self.width) {
            for (a, b) in row.iter_mut().zip(bias) {
                *a += b;
            }
        }
    }
    pub fn leaky(&mut self, slope: f32) {
        for a in &mut self.x {
            *a = a.max(*a * slope);
        }
    }
    pub fn join(inputs: &[&Self]) -> Self {
        let len = inputs[0].len();
        let width: usize = inputs.iter().map(|a| a.width).sum();
        let mut x = Vec::with_capacity(len * width);
        for i in 0..len {
            for a in inputs {
                x.extend_from_slice(&a.x[i * a.width..(i + 1) * a.width]);
            }
        }
        Self { x, width }
    }
    pub fn repeat(&self, counts: &[usize]) -> Self {
        let mut x = Vec::with_capacity(counts.iter().sum::<usize>() * self.width);
        for (row, &n) in self.rows().zip(counts) {
            for _ in 0..n {
                x.extend_from_slice(row);
            }
        }
        Self {
            x,
            width: self.width,
        }
    }
    pub fn layer_norm(&mut self, scale: &[f32], bias: &[f32], epsilon: f32) {
        let inv_width = 1. / self.width as f32;
        for row in self.x.chunks_exact_mut(self.width) {
            let mean = row.iter().sum::<f32>() * inv_width;
            let var = row.iter().map(|x| (x - mean).powi(2)).sum::<f32>() * inv_width;
            let inv = (var + epsilon).sqrt().recip();
            for ((x, gamma), beta) in row.iter_mut().zip(scale).zip(bias) {
                *x = (*x - mean) * inv * gamma + beta;
            }
        }
    }
    pub fn instance_norm(&mut self, params: &[f32]) {
        let w = self.width;
        let inv_len = 1. / self.len() as f32;
        let mut mean = vec![0.; w];
        for row in self.rows() {
            for (m, value) in mean.iter_mut().zip(row) {
                *m += value;
            }
        }
        for m in &mut mean {
            *m *= inv_len;
        }
        let mut scale = vec![0.; w];
        for row in self.rows() {
            for ((sum, x), m) in scale.iter_mut().zip(row).zip(&mean) {
                *sum += (x - m).powi(2);
            }
        }
        let (gain, bias) = params.split_at(w);
        for (s, g) in scale.iter_mut().zip(gain) {
            *s = g / (*s * inv_len + 1e-5).sqrt();
        }
        for row in self.x.chunks_exact_mut(w) {
            for (((x, m), s), b) in row.iter_mut().zip(&mean).zip(&scale).zip(bias) {
                *x = (*x - m) * s + b;
            }
        }
    }
}

pub(super) struct Linear {
    weight: Vec<f32>,
    bias: Vec<f32>,
}

impl Linear {
    pub fn load(w: &Weights, id: usize, name: &str, input: usize, output: usize) -> Result<Self> {
        Ok(Self {
            weight: w.take(&format!("onnx::MatMul_{id}"), input * output)?,
            bias: w.take(&format!("{name}.bias"), output)?,
        })
    }
    pub fn apply(&self, input: &Frames) -> Frames {
        let mut y = Frames::zeros(input.len(), self.bias.len());
        product(&input.x, &self.weight, input.width, false, &mut y.x);
        y.bias(&self.bias);
        y
    }
}

/// Adaptive normalization predicts a per-channel gain and offset from a
/// speaker style. Fold the residual +1 into the first half of the bias.
pub(super) struct Style(Linear);

impl Style {
    pub fn load(w: &Weights, name: &str, width: usize) -> Result<Self> {
        let mut bias = w.take(&format!("{name}.fc.bias"), width * 2)?;
        for b in &mut bias[..width] {
            *b += 1.;
        }
        let weight = w.take(&format!("{name}.fc.weight"), 128 * 2 * width)?;
        Ok(Self(Linear { weight, bias }))
    }
    pub fn params(&self, style: &[f32]) -> Vec<f32> {
        let mut out = vec![0.; self.0.bias.len()];
        product(style, &self.0.weight, 128, true, &mut out);
        for (o, b) in out.iter_mut().zip(&self.0.bias) {
            *o += b;
        }
        out
    }
}

/// ONNX stores taps last. Move them before the input (or output for a
/// transposed convolution) channel axis just once, at model load.
fn taps_first(raw: Vec<f32>, channels: usize, kernel: usize) -> Vec<f32> {
    if kernel == 1 || channels == 1 {
        return raw;
    }
    let mut packed = vec![0.; raw.len()];
    for (src, dst) in raw
        .chunks_exact(channels * kernel)
        .zip(packed.chunks_exact_mut(channels * kernel))
    {
        for (tap, row) in dst.chunks_exact_mut(channels).enumerate() {
            for (x, values) in row.iter_mut().zip(src.chunks_exact(kernel)) {
                *x = values[tap];
            }
        }
    }
    packed
}

pub(super) struct Conv {
    weight: Vec<f32>,
    bias: Vec<f32>,
    kernel: usize,
}

impl Conv {
    pub fn load(
        w: &Weights,
        id: usize,
        name: &str,
        input: usize,
        output: usize,
        kernel: usize,
    ) -> Result<Self> {
        let key = if id == 0 {
            format!("{name}.weight")
        } else {
            format!("onnx::Conv_{id}")
        };
        let bias = if name.is_empty() {
            vec![0.; output]
        } else {
            w.take(&format!("{name}.bias"), output)?
        };
        let raw = w.take(&key, input * output * kernel)?;
        Ok(Self {
            weight: taps_first(raw, input, kernel),
            bias,
            kernel,
        })
    }

    pub fn apply(&self, x: &Frames, dilation: usize) -> Frames {
        self.strided(x, dilation, 1, self.kernel / 2 * dilation)
    }

    pub fn strided(&self, x: &Frames, dilation: usize, stride: usize, pad: usize) -> Frames {
        let k = self.kernel;
        let n = (x.len() + 2 * pad - dilation * (k - 1) - 1) / stride + 1;
        let width = self.bias.len();
        let mut y = Frames::zeros(n, width);
        let d = x.width;
        if k == 1 && stride == 1 {
            product(&x.x, &self.weight, d, true, &mut y.x);
        } else {
            // Limit the scratch space even when a long phrase expands to
            // tens of thousands of intermediate vocoder frames.
            let chunk = n.min(256);
            let run = |scratch: &mut Vec<f32>, (i, output): (usize, &mut [f32])| {
                let rows = &mut scratch[..output.len() / width * d * k];
                for (j, row) in rows.chunks_exact_mut(d * k).enumerate() {
                    let start = (i * chunk + j) * stride;
                    if dilation == 1 && start >= pad && start - pad + k <= x.len() {
                        let from = (start - pad) * d;
                        row.copy_from_slice(&x.x[from..from + k * d]);
                    } else {
                        for (tap, dst) in row.chunks_exact_mut(d).enumerate() {
                            let from = (start + tap * dilation).wrapping_sub(pad);
                            if from < x.len() {
                                dst.copy_from_slice(&x.x[from * d..(from + 1) * d]);
                            } else {
                                dst.fill(0.);
                            }
                        }
                    }
                }
                product(rows, &self.weight, d * k, true, output);
            };
            let scratch = || vec![0.; chunk * d * k];
            if n == chunk {
                run(&mut scratch(), (0, &mut y.x));
            } else {
                y.x.par_chunks_mut(chunk * width)
                    .enumerate()
                    .for_each_init(scratch, run);
            }
        }
        y.bias(&self.bias);
        y
    }
}

pub(super) struct Upsample {
    weight: Vec<f32>,
    bias: Vec<f32>,
    stride: usize,
}

impl Upsample {
    pub fn load(w: &Weights, id: usize, stage: usize, input: usize, stride: usize) -> Result<Self> {
        let output = input / 2;
        let raw = w.take(
            &format!("onnx::ConvTranspose_{id}"),
            input * output * stride * 2,
        )?;
        let bias = w.take(&format!("decoder.generator.ups.{stage}.bias"), output)?;
        Ok(Self {
            weight: taps_first(raw, output, 2 * stride),
            bias,
            stride,
        })
    }
    pub fn apply(&self, x: &Frames, reflect: bool) -> Frames {
        let width = self.bias.len();
        let step = width * self.stride;
        let mut out = Frames::zeros(x.len() * self.stride + usize::from(reflect), width);
        let mut scratch = vec![0.; x.len().min(128) * 2 * step];
        let pad = step / 2;
        let offset = usize::from(reflect) * width;
        for (base, rows) in x.x.chunks(128 * x.width).enumerate() {
            let tmp = &mut scratch[..rows.len() / x.width * 2 * step];
            product(rows, &self.weight, x.width, false, tmp);
            for (j, row) in tmp.chunks_exact(2 * step).enumerate() {
                let t = (base * 128 + j) * step;
                let from = pad.saturating_sub(t);
                let start = t.saturating_sub(pad) + offset;
                for (a, b) in out.x[start..].iter_mut().zip(&row[from..]) {
                    *a += b;
                }
            }
        }
        if reflect {
            out.x.copy_within(2 * width..3 * width, 0);
        }
        out.bias(&self.bias);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_layout_and_portable_projection() {
        let a = [1., 2., 3., 4., 5., 6.];
        let mut output = [0.; 4];
        let expected = [14., 32., 32., 77.];
        product(&a, &a, 3, true, &mut output);
        assert_eq!(output, expected);
        product(&a, &[1., 4., 2., 5., 3., 6.], 3, false, &mut output);
        assert_eq!(output, expected);
        let row = [1., 2., 3., 4., 5., 6., 7., 8.];
        let mut scalar = [0.];
        portable(&row, &row, row.len(), true, &mut scalar);
        assert_eq!(scalar, [204.]);
    }

    #[test]
    fn dilated_convolution_keeps_tap_channel_order_across_tiles() {
        let input = Frames {
            x: (0..1032).map(|i| (i % 13) as f32).collect(),
            width: 2,
        };
        let kernel = vec![1., 2., 3., 4., 5., 6.];
        let conv = Conv {
            weight: taps_first(kernel.clone(), 2, 3),
            bias: vec![-2.],
            kernel: 3,
        };
        for dilation in [1, 3, 5] {
            let output = conv.apply(&input, dilation);
            for (t, &value) in output.x.iter().enumerate() {
                let mut expected = -2.;
                for c in 0..2 {
                    for k in 0..3 {
                        if let Some(pos) = (t + k * dilation).checked_sub(dilation)
                            && pos < input.len()
                        {
                            expected += input.x[pos * 2 + c] * kernel[c * 3 + k];
                        }
                    }
                }
                assert_eq!(value, expected);
            }
        }
    }

    #[test]
    fn upsample_overlap_and_reflection() {
        let layer = Upsample {
            weight: vec![1., 2., 3., 4.],
            bias: vec![5.],
            stride: 2,
        };
        let input = Frames {
            x: vec![1., 10.],
            width: 1,
        };
        assert_eq!(layer.apply(&input, false).x, [7., 18., 29., 35.]);
        assert_eq!(layer.apply(&input, true).x, [18., 7., 18., 29., 35.]);
    }

    #[test]
    fn adaptive_normalization_reduces_over_time() {
        let mut x = Frames {
            x: vec![1., 100., 3., 100.],
            width: 2,
        };
        x.instance_norm(&[2., 3., 4., 5.]);
        for (v, truth) in x.x.into_iter().zip([2., 5., 6., 5.]) {
            assert!((v - truth).abs() < 2e-5);
        }
    }
}
