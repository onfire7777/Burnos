//! Offline fit of linear probes on MiniLM. Training uses only the
//! published synthetic corpus. The application never retrains on speech.
use super::*;
use std::{collections::HashSet, fs};

struct Ridge {
    gram: Vec<f64>,
    rhs: Vec<f64>,
}
impl Ridge {
    fn new(outputs: usize) -> Self {
        Self {
            gram: vec![0.; WIDTH * WIDTH],
            rhs: vec![0.; outputs * WIDTH],
        }
    }
    fn add(&mut self, v: &[f32], label: usize, weight: f64) {
        let x = v.iter().copied().map(f64::from).collect::<Vec<_>>();
        for (row, &a) in self.gram.as_chunks_mut::<WIDTH>().0.iter_mut().zip(&x) {
            let scale = a * weight;
            for (g, b) in row.iter_mut().zip(&x) {
                *g += scale * b;
            }
        }
        for (b, a) in self.rhs[label * WIDTH..][..WIDTH].iter_mut().zip(x) {
            *b += a * weight;
        }
    }
    fn solve(mut self, penalty: f64) -> Vec<f32> {
        // Solve (X'WX + lambda I)B = X'WY using a Cholesky factor.
        // The small positive penalty makes the matrix positive definite.
        let g = &mut self.gram;
        for i in 0..WIDTH {
            g[i * WIDTH + i] += penalty;
            for j in 0..=i {
                let mut x = g[i * WIDTH + j];
                for k in 0..j {
                    x -= g[i * WIDTH + k] * g[j * WIDTH + k];
                }
                g[i * WIDTH + j] = if i == j {
                    x.sqrt()
                } else {
                    x / g[j * WIDTH + j]
                };
            }
        }
        for row in self.rhs.as_chunks_mut::<WIDTH>().0 {
            for i in 0..WIDTH {
                let mut x = row[i];
                for j in 0..i {
                    x -= row[j] * g[i * WIDTH + j];
                }
                row[i] = x / g[i * WIDTH + i];
            }
            for i in (0..WIDTH).rev() {
                let mut x = row[i];
                for j in i + 1..WIDTH {
                    x -= row[j] * g[j * WIDTH + i];
                }
                row[i] = x / g[i * WIDTH + i];
            }
        }
        self.rhs.into_iter().map(|x| x as f32).collect()
    }
}
fn annotated(source: &str) -> Result<(String, Vec<usize>)> {
    let mut tag = 0;
    let mut text = Vec::new();
    let mut tags = Vec::new();
    for w in source.split_whitespace() {
        if w.starts_with(['[', '<']) {
            if tag != 0 {
                return Err("Nested span".into());
            }
            tag = if w.starts_with('[') { 1 } else { 2 };
        }
        let word = w
            .trim_start_matches(['[', '<'])
            .trim_end_matches([']', '>']);
        if word.is_empty() || word.contains(['[', '<', ']', '>']) {
            return Err(format!("Invalid span {w}").into());
        }
        tags.push(tag);
        text.push(word);
        if w.ends_with([']', '>']) {
            if (w.ends_with(']') && tag != 1) || (w.ends_with('>') && tag != 2) {
                return Err("Unmatched span".into());
            }
            tag = 0;
        }
    }
    if tag != 0 || text.is_empty() {
        return Err("Missing training text or incomplete span".into());
    }
    Ok((text.join(" "), tags))
}

pub fn fit(path: &Path, corpus: &str) -> Result<(Router, usize)> {
    let m = encoder(path)?;
    let mut classes = Ridge::new(GENERAL);
    let mut specialist = Ridge::new(INTENTS.len() - GENERAL + 1);
    let mut extra = false;
    let mut dialogue_only = false;
    let mut dialogue = Ridge::new(2);
    let mut slots = (0..BANKS).map(|_| Ridge::new(TAGS)).collect::<Vec<_>>();
    let mut used = HashSet::new();
    let mut counts = vec![0; INTENTS.len()];
    let mut vocabulary = std::collections::BTreeMap::new();
    for row in corpus
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (name, samples) = row.split_once(':').ok_or("Missing intent label")?;
        if name == "@dialogue" {
            dialogue_only = true;
            continue;
        }
        if name == "@console" {
            extra = true;
            continue;
        }
        if name.starts_with('@') {
            vocabulary.insert(name, samples.split('|').map(str::trim).collect::<Vec<_>>());
            continue;
        }
        let label = INTENTS
            .iter()
            .position(|i| format!("{i:?}") == name)
            .ok_or_else(|| format!("Unknown intent {name}"))?;
        // Counterbalance entity names across unrelated intents, so the
        // model learns the speaker's goal independently from the object.
        for sample in samples.split('|').map(str::trim).flat_map(|text| {
            if let Some((key, terms)) = vocabulary.iter().find(|(key, _)| text.contains(**key)) {
                return terms
                    .iter()
                    .map(|v| text.replace(key, v))
                    .collect::<Vec<_>>();
            }
            vec![text.to_string()]
        }) {
            let (line, tags) = annotated(&sample).map_err(|e| format!("{e} in {sample}"))?;
            if !used.insert(line.to_lowercase()) {
                return Err(format!("Duplicate training sentence {line}").into());
            }
            let f = features(&m, &line).map_err(|e| format!("{e} in {line}"))?;
            // Only the general classifier and actual console requests carry
            // speech-act labels. Extra console negatives may be other actions.
            if !extra || label >= GENERAL || dialogue_only {
                let chat = matches!(INTENTS[label], Intent::Talk | Intent::Discuss);
                dialogue.add(&f.sentence, usize::from(!chat), 1.);
            }
            if dialogue_only {
                continue;
            }
            // All general examples are negatives for the terminal expert.
            // Its extra negatives affect only its own fit.
            specialist.add(
                &f.sentence,
                label
                    .checked_sub(GENERAL)
                    .unwrap_or(INTENTS.len() - GENERAL),
                1.,
            );
            if label < GENERAL {
                if extra {
                    continue;
                }
                classes.add(&f.sentence, label, 1.);
            } else if !extra {
                return Err("Put terminal examples after @console".into());
            }
            counts[label] += 1;
            if let Some(i) = bank(INTENTS[label]) {
                for ((_, v), tag) in f.words.iter().zip(tags) {
                    slots[i].add(v, tag, if tag == 0 { 1. } else { 1.35 });
                }
            }
        }
    }
    for (i, n) in counts.iter().enumerate() {
        if *n < 3 {
            return Err(format!("Insufficient examples for {:?}", INTENTS[i]).into());
        }
    }
    let mut weights = classes.solve(0.23);
    let mut terminal = specialist.solve(0.23);
    terminal.truncate((INTENTS.len() - GENERAL) * WIDTH);
    weights.extend(terminal);
    for head in slots {
        weights.extend(head.solve(0.21));
    }
    weights.extend_from_slice(&dialogue.solve(0.35)[..WIDTH]);
    Ok((
        Router {
            encoder: m,
            weights,
        },
        used.len(),
    ))
}

pub fn export(model: &Router, output: &Path) -> Result<()> {
    let mut data = MAGIC.to_vec();
    data.extend_from_slice(KEYS.as_bytes());
    for w in &model.weights {
        data.extend_from_slice(&w.to_le_bytes());
    }
    if unpack(&data)? != model.weights {
        return Err("Inconsistent weight encoding".into());
    }
    fs::write(output, data)?;
    Ok(())
}
