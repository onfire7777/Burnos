//! The language encoder predicts timing. A separate convolutional encoder
//! produces the speech features. Both consume the same padded token sequence.
use super::math::{Conv, Frames, Linear, Style, product};
use super::weights::{Result, Weights};

struct Embedding {
    data: Vec<f32>,
    width: usize,
}

impl Embedding {
    fn load(w: &Weights, name: &str, width: usize) -> Result<Self> {
        Ok(Self {
            data: w.take(name, 178 * width)?,
            width,
        })
    }
    fn lookup(&self, tokens: &[u8]) -> Frames {
        let mut x = Vec::with_capacity(tokens.len() * self.width);
        for &id in tokens {
            let from = usize::from(id) * self.width;
            x.extend_from_slice(&self.data[from..from + self.width]);
        }
        Frames {
            x,
            width: self.width,
        }
    }
}

struct Norm {
    scale: Vec<f32>,
    bias: Vec<f32>,
}
impl Norm {
    fn load(w: &Weights, name: &str, width: usize) -> Result<Self> {
        Ok(Self {
            scale: w.take(&format!("{name}.weight"), width)?,
            bias: w.take(&format!("{name}.bias"), width)?,
        })
    }
    fn apply(&self, x: &mut Frames) {
        x.layer_norm(&self.scale, &self.bias, 1e-12);
    }
}

struct Albert {
    words: Embedding,
    positions: Vec<f32>,
    token_type: Vec<f32>,
    norm: Norm,
    project: Linear,
    query: Linear,
    key: Linear,
    value: Linear,
    dense: Linear,
    attention_norm: Norm,
    ffn: Linear,
    output: Linear,
    layer_norm: Norm,
    encode: Linear,
}

impl Albert {
    fn load(w: &Weights) -> Result<Self> {
        let layer = "bert.encoder.albert_layer_groups.0.albert_layers.0";
        let attention =
            |id, name| Linear::load(w, id, &format!("{layer}.attention.{name}"), 768, 768);
        Ok(Self {
            words: Embedding::load(w, "bert.embeddings.word_embeddings.weight", 128)?,
            positions: w.take("bert.embeddings.position_embeddings.weight", 512 * 128)?,
            token_type: w.take("bert.embeddings.token_type_embeddings.weight", 2 * 128)?,
            norm: Norm::load(w, "bert.embeddings.LayerNorm", 128)?,
            project: Linear::load(
                w,
                7089,
                "bert.encoder.embedding_hidden_mapping_in",
                128,
                768,
            )?,
            query: attention(7090, "query")?,
            key: attention(7093, "key")?,
            value: attention(7096, "value")?,
            dense: attention(7100, "dense")?,
            attention_norm: Norm::load(w, &format!("{layer}.attention.LayerNorm"), 768)?,
            ffn: Linear::load(w, 7101, &format!("{layer}.ffn"), 768, 2048)?,
            output: Linear::load(w, 7102, &format!("{layer}.ffn_output"), 2048, 768)?,
            layer_norm: Norm::load(w, &format!("{layer}.full_layer_layer_norm"), 768)?,
            encode: Linear::load(w, 7246, "bert_encoder", 768, 512)?,
        })
    }

    fn attention(&self, input: &Frames) -> Frames {
        let n = input.len();
        let q = self.query.apply(input);
        let k = self.key.apply(input);
        let v = self.value.apply(input);
        let mut joined = Frames::zeros(n, 768);
        let mut a = vec![0.; n * 64];
        let mut b = vec![0.; n * 64];
        let mut scores = vec![0.; n * n];
        for h in (0..768).step_by(64) {
            let gather = |x: &Frames, head: &mut [f32]| {
                for (row, part) in x.rows().zip(head.as_chunks_mut::<64>().0) {
                    part.copy_from_slice(&row[h..h + 64]);
                }
            };
            gather(&q, &mut a);
            gather(&k, &mut b);
            product(&a, &b, 64, true, &mut scores);
            for row in scores.chunks_exact_mut(n) {
                let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let mut sum = 0.;
                for s in &mut *row {
                    *s = ((*s - max) * 0.125).exp();
                    sum += *s;
                }
                for s in row {
                    *s /= sum;
                }
            }
            gather(&v, &mut b);
            product(&scores, &b, n, false, &mut a);
            for (row, head) in joined
                .x
                .as_chunks_mut::<768>()
                .0
                .iter_mut()
                .zip(a.as_chunks::<64>().0)
            {
                row[h..h + 64].copy_from_slice(head);
            }
        }
        self.dense.apply(&joined)
    }

    fn apply(&self, tokens: &[u8], stop: &dyn Fn() -> bool) -> Option<Frames> {
        let mut x = self.words.lookup(tokens);
        x.bias(&self.token_type[..128]);
        for (a, b) in x.x.iter_mut().zip(&self.positions) {
            *a += b;
        }
        self.norm.apply(&mut x);
        let mut x = self.project.apply(&x);
        for _ in 0..12 {
            if stop() {
                return None;
            }
            x.plus(&self.attention(&x));
            self.attention_norm.apply(&mut x);
            let mut ff = self.ffn.apply(&x);
            // The exported ALBERT uses the tanh approximation to GELU.
            for a in &mut ff.x {
                *a *= 0.5 * (1. + (0.797_884_6 * (*a + 0.044_715 * a.powi(3))).tanh());
            }
            x.plus(&self.output.apply(&ff));
            self.layer_norm.apply(&mut x);
        }
        Some(self.encode.apply(&x))
    }
}

fn sigmoid(x: f32) -> f32 {
    (1. + (-x).exp()).recip()
}

pub(super) struct BiLstm {
    input: Vec<f32>,
    recurrent: Vec<f32>,
    bias: Vec<f32>,
}
impl BiLstm {
    pub fn load(w: &Weights, base: usize, input: usize) -> Result<Self> {
        let read = |offset: usize, n| w.take(&format!("onnx::LSTM_{}", base + offset), n);
        let biases = read(0, 2 * 2048)?;
        let mut bias = Vec::with_capacity(2048);
        for pair in biases.as_chunks::<2048>().0 {
            bias.extend(pair.iter().zip(&pair[1024..]).map(|(a, b)| a + b));
        }
        Ok(Self {
            input: read(1, 2048 * input)?,
            recurrent: read(2, 2048 * 256)?,
            bias,
        })
    }

    pub fn apply(&self, x: &Frames, stop: &dyn Fn() -> bool) -> Option<Frames> {
        if stop() {
            return None;
        }
        let mut gates = Frames::zeros(x.len(), 2048);
        product(&x.x, &self.input, x.width, true, &mut gates.x);
        gates.bias(&self.bias);
        let mut y = Frames::zeros(x.len(), 512);
        for (dir, r) in self
            .recurrent
            .as_chunks::<{ 1024 * 256 }>()
            .0
            .iter()
            .enumerate()
        {
            let mut hidden = [0.; 256];
            let mut cell = [0.; 256];
            let mut g = [0.; 1024];
            for i in 0..x.len() {
                if i % 32 == 0 && stop() {
                    return None;
                }
                let t = if dir == 0 { i } else { x.len() - i - 1 };
                let row = t * 2048 + dir * 1024;
                product(&hidden, r, 256, true, &mut g);
                for (a, b) in g.iter_mut().zip(&gates.x[row..]) {
                    *a += b;
                }
                // ONNX gate order is input, output, forget, candidate.
                for j in 0..256 {
                    cell[j] = sigmoid(g[j + 512]) * cell[j] + sigmoid(g[j]) * g[j + 768].tanh();
                    hidden[j] = sigmoid(g[j + 256]) * cell[j].tanh();
                }
                let dst = t * 512 + dir * 256;
                y.x[dst..dst + 256].copy_from_slice(&hidden);
            }
        }
        Some(y)
    }
}

pub(super) struct Encoder {
    language: Albert,
    prosody: Vec<(BiLstm, Style)>,
    timing: BiLstm,
    duration: Linear,
    text: Embedding,
    convolutions: Vec<(Conv, Norm)>,
    acoustic: BiLstm,
}

impl Encoder {
    pub fn load(w: &Weights) -> Result<Self> {
        let mut prosody = Vec::new();
        let mut convolutions = Vec::new();
        for (i, base) in [7294, 7343, 7392].into_iter().enumerate() {
            let name = format!("predictor.text_encoder.lstms.{}", i * 2 + 1);
            prosody.push((BiLstm::load(w, base, 640)?, Style::load(w, &name, 512)?));
            let prefix = format!("text_encoder.cnn.{i}");
            let conv = Conv::load(w, 7593 + i * 3, &format!("{prefix}.0"), 512, 512, 5)?;
            let norm = Norm {
                scale: w.take(&format!("{prefix}.1.gamma"), 512)?,
                bias: w.take(&format!("{prefix}.1.beta"), 512)?,
            };
            convolutions.push((conv, norm));
        }
        Ok(Self {
            language: Albert::load(w)?,
            prosody,
            timing: BiLstm::load(w, 7441, 640)?,
            duration: Linear::load(w, 7444, "predictor.duration_proj.linear_layer", 512, 50)?,
            text: Embedding::load(w, "text_encoder.embedding.weight", 512)?,
            convolutions,
            acoustic: BiLstm::load(w, 7642, 512)?,
        })
    }

    pub fn timing(
        &self,
        tokens: &[u8],
        style: &[f32],
        speed: f32,
        stop: &dyn Fn() -> bool,
    ) -> Option<(Frames, Vec<usize>)> {
        let language = self.language.apply(tokens, stop)?;
        let speaker = Frames {
            x: style.repeat(tokens.len()),
            width: 128,
        };
        let mut encoded = Frames::join(&[&language, &speaker]);
        for (lstm, norm) in &self.prosody {
            let mut y = lstm.apply(&encoded, stop)?;
            let params = norm.params(style);
            y.layer_norm(&params[..512], &params[512..], 1e-5);
            encoded = Frames::join(&[&y, &speaker]);
        }
        let x = self.timing.apply(&encoded, stop)?;
        let scores = self.duration.apply(&x);
        let counts = scores
            .rows()
            .map(|row| {
                let frames = row.iter().copied().map(sigmoid).sum::<f32>() / speed;
                frames.round_ties_even().max(1.) as usize
            })
            .collect();
        Some((encoded, counts))
    }

    pub fn acoustic(&self, tokens: &[u8], stop: &dyn Fn() -> bool) -> Option<Frames> {
        let mut x = self.text.lookup(tokens);
        for (conv, norm) in &self.convolutions {
            if stop() {
                return None;
            }
            x = conv.apply(&x, 1);
            x.layer_norm(&norm.scale, &norm.bias, 1e-5);
            x.leaky(0.2);
        }
        self.acoustic.apply(&x, stop)
    }
}
