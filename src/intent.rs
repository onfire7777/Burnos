//! Joint intent and argument prediction. The same frozen sentence encoder
//! feeds both learned heads. Only spans of this turn can become arguments.
//! The model has no command, network, permission or profile interface.
use crate::Result;
use frink_inference::models::embedding_model::EmbeddingModel;
use std::{ops::Range, path::Path};

pub const MODEL: &str = "intent.gguf";
pub const MODEL_SHA256: &str = "263215c3cadd6e16740741a7624ab4cbb6c8e777688bd5331ecfbf5681c2f8ed";
pub const HEAD: &str = "intent.pack";
pub const HEAD_SHA256: &str = "f3d84ed510abdc38ba6ab5f48c71aaac2e3fac5d6f5736630b2dd1ab787cac1e";
const D: usize = 384;
const WIDTH: usize = D + 1;
const MAX_PIECES: usize = 96;
const MAGIC: &[u8] = b"BurnOS spoken intent\x02";
const BIAS: f32 = 0.15;
const TAGS: usize = 3;
const BANKS: usize = 7;

// A program name, a multi-word goal, a form value and a task number
// have very different boundaries in speech. Train them separately.
fn bank(intent: Intent) -> Option<usize> {
    use Intent::*;
    Some(match intent {
        Launch | Click | Read | Version | Visit => 0,
        Find | SearchWeb | Recall | Save | Todo => 1,
        Delegate | Pair => 4,
        RunConsole | RunProgram => 5,
        ConsoleKey | ConsoleType | ConsoleSend => 6,
        ConsoleAsk | ConsoleClose => 6,
        Fill => 2,
        Tasks | Result | Commits | Watch | Output | Explain | Usage => 3,
        _ => return None,
    })
}

macro_rules! intents {
    ($($key:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(usize)]
        pub enum Intent { $($key),* }
        pub const INTENTS: &[Intent] = &[$(Intent::$key),*];
        const KEYS: &str = concat!($(stringify!($key),"\n"),*);
    };
}

intents! {
    Talk, Discuss, Work, Delegate, Pair,
    Launch, Apps, Observe, Controls, Click, Fill, ReadSelection,
    ScrollDown, ScrollUp, Grid, SearchWeb, Visit, Page, PageControls,
    Terminal, Watch, Output, Files, Count, Read, Find,
    Version, Test, Build, Check, Changes, Branch, Commits, GitStatus,
    Tasks, Result, Explain, Usage, Plan, Todo, Save, Recall, Notes,
    Settings, Voice, Models, Skills, Help, Faster, Slower, Louder, Quieter,
    RunConsole, RunProgram, ConsoleKey, ConsoleType, ConsoleSend, ConsoleAsk, ConsoleClose,
}
// The original classifier and interactive terminal classifier share one
// encoder pass, but train and rank independently. Terminal vocabulary
// must not change the general agent's scores, margins or named slots.
const GENERAL: usize = Intent::RunConsole as usize;

#[derive(Clone, Debug)]
pub struct Prediction {
    pub intent: Intent,
    pub score: f32,
    /// Separate speech-act classifier. A high score favors conversation over a tool.
    pub conversation: f32,
    pub runner_up: Intent,
    pub margin: f32,
    pub target: Option<String>,
    pub value: Option<String>,
    pub console: Option<Box<Prediction>>,
    // A second pass over each original span runs on the speech worker.
    // Subgoals are never recursively expanded.
    pub(crate) workers: Vec<Prediction>,
}

impl Prediction {
    /// Both the precise intent path and the broad task fallback must
    /// agree that this turn is a request for an operation. These are
    /// fitted scores, not probabilities or permission to act.
    pub(crate) fn conversational(&self) -> bool {
        self.conversation >= 0.55
    }
}

fn normalize(v: &mut [f32]) {
    let norm = v
        .iter()
        .map(|x| x * x)
        .sum::<f32>()
        .sqrt()
        .max(f32::EPSILON);
    for x in v {
        *x /= norm;
    }
}

struct Features {
    sentence: Vec<f32>,
    // Offsets are into the original text, including its case and punctuation.
    words: Vec<(Range<usize>, Vec<f32>)>,
}
fn features(m: &EmbeddingModel, line: &str) -> Result<Features> {
    if line.is_empty() || line.len() > 1024 {
        return Err("Outside short-turn budget".into());
    }
    let pieces = m.token_ids(line);
    if !(3..=MAX_PIECES).contains(&pieces.len()) {
        return Err("Outside short-turn budget".into());
    }
    let hidden = m.hidden_states(line)?;
    if hidden.len() != pieces.len() * D {
        return Err("Unexpected encoder shape".into());
    }
    let mut sentence = vec![0.; D];
    for row in hidden.as_chunks::<D>().0 {
        for (x, w) in sentence.iter_mut().zip(row) {
            *x += w;
        }
    }
    normalize(&mut sentence);
    sentence.push(BIAS);
    let mut words = Vec::new();
    let mut cursor = 1;
    for word in line.split_whitespace() {
        let ids = m.token_ids(word);
        let end = cursor + ids.len().saturating_sub(2);
        if end <= cursor || end >= pieces.len() || pieces[cursor..end] != ids[1..ids.len() - 1] {
            return Err("Unaligned speech tokens".into());
        }
        let offset = word.as_ptr() as usize - line.as_ptr() as usize;
        let mut v = vec![0.; D];
        for row in hidden[cursor * D..end * D].as_chunks::<D>().0 {
            for (x, w) in v.iter_mut().zip(row) {
                *x += w;
            }
        }
        normalize(&mut v);
        v.push(BIAS);
        words.push((offset..offset + word.len(), v));
        cursor = end;
    }
    if cursor + 1 != pieces.len() {
        return Err("Incomplete speech tokens".into());
    }
    Ok(Features { sentence, words })
}

pub struct Router {
    encoder: EmbeddingModel,
    weights: Vec<f32>,
}

fn encoder(path: &Path) -> Result<EmbeddingModel> {
    if crate::hash_file(path)? != MODEL_SHA256 {
        return Err("Unexpected intent model".into());
    }
    let m = EmbeddingModel::from_gguf_path(path)?;
    if m.n_embd() != D {
        return Err("Unexpected intent dimensions".into());
    }
    Ok(m)
}

fn weight_count() -> usize {
    WIDTH * (INTENTS.len() + BANKS * TAGS + 1)
}

fn unpack(bytes: &[u8]) -> Result<Vec<f32>> {
    let data = bytes
        .strip_prefix(MAGIC)
        .and_then(|s| s.strip_prefix(KEYS.as_bytes()))
        .filter(|s| s.len() == weight_count() * 4)
        .ok_or("Intent heads are incompatible")?;
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| {
            let x = f32::from_le_bytes(*chunk);
            if !x.is_finite() {
                return Err("Invalid intent parameters".into());
            }
            Ok(x)
        })
        .collect()
}

impl Router {
    pub fn load(folder: &Path) -> Result<Self> {
        let file = folder.join(HEAD);
        if std::fs::metadata(&file)?.len() > 512 * 1024 {
            return Err("Unexpected intent file size".into());
        }
        let bytes = std::fs::read(file)?;
        if crate::hash_bytes(&bytes) != HEAD_SHA256 {
            return Err("Unexpected intent parameters".into());
        }
        Ok(Self {
            encoder: encoder(&folder.join(MODEL))?,
            weights: unpack(&bytes)?,
        })
    }
    pub(crate) fn installed(dir: &Path) -> Option<Self> {
        if !dir.join(HEAD).is_file() {
            return None;
        }
        match Self::load(dir) {
            Ok(router) => {
                // Prepare the CPU kernels before the first spoken request.
                let _ = router.predict("ready");
                Some(router)
            }
            Err(e) => {
                eprintln!("Local intent model unavailable. {e}");
                None
            }
        }
    }

    pub(crate) fn speech(&self, raw: &str, wake: Option<&str>, awake: bool) -> Option<Prediction> {
        use crate::commands;
        let normalized = crate::tools::normal(raw);
        let bare = commands::name_prefix(&normalized, wake.unwrap_or("hey burnos")).or_else(|| {
            (wake.is_none() || wake == Some("hey burnos"))
                .then(|| commands::name_prefix(&normalized, "hey burn os"))
                .flatten()
        });
        let line = bare.unwrap_or(&normalized);
        if line.is_empty()
            || !awake && wake.is_some() && bare.is_none()
            || commands::mute(line)
            || commands::unmute(line)
            || matches!(
                line,
                "stop"
                    | "stop everything"
                    | "emergency stop"
                    | "force stop"
                    | "cancel"
                    | "stop talking"
                    | "stop speaking"
                    | "stop that"
            )
            || line.starts_with("confirm ")
            || crate::harness::sensitive(raw)
        {
            return None;
        }
        let mut p = self.predict(bare.unwrap_or(raw.trim()))?;
        if !p.conversational()
            && matches!(p.intent, Intent::Delegate | Intent::Pair)
            && p.score >= 0.32
            && p.margin >= 0.07
        {
            for goal in [p.target.as_deref(), p.value.as_deref()]
                .into_iter()
                .flatten()
            {
                let Some(child) = self.predict(goal) else {
                    p.workers.clear();
                    break;
                };
                p.workers.push(child);
            }
        }
        Some(p)
    }
    pub fn predict(&self, line: &str) -> Option<Prediction> {
        self.infer(line).ok()
    }
    fn infer(&self, line: &str) -> Result<Prediction> {
        let Features { sentence, words } = features(&self.encoder, line)?;
        let (heads, rest) = self.weights.split_at(INTENTS.len() * WIDTH);
        let (tags, dialogue) = rest.split_at(BANKS * TAGS * WIDTH);
        let dot = |v: &[f32], w: &[f32]| v.iter().zip(w).map(|(x, y)| x * y).sum::<f32>();
        let conversation = dot(&sentence, dialogue);
        let mut scores = INTENTS
            .iter()
            .copied()
            .zip(heads.as_chunks::<WIDTH>().0)
            .map(|(kind, w)| (kind, dot(&sentence, w)))
            .collect::<Vec<_>>();
        let prediction = |scores: &mut [(Intent, f32)]| {
            scores.sort_unstable_by(|(_, a), (_, b)| b.total_cmp(a));
            let (intent, score) = scores[0];
            let (runner_up, next) = scores[1];
            // Decode a single contiguous span. A gap can never concatenate
            // two unrelated pieces of speech into a new argument.
            let field = |tag: usize| {
                let offset = bank(intent)? * TAGS * WIDTH;
                let w = |t: usize| &tags[offset + t * WIDTH..][..WIDTH];
                let (mut best, mut total, mut left, mut span) = (0.07, 0., 0, None);
                for (right, (_, v)) in words.iter().enumerate() {
                    let other = if tag == 1 { 2 } else { 1 };
                    total += dot(v, w(tag)) - dot(v, w(0)).max(dot(v, w(other)));
                    if total > best {
                        best = total;
                        span = Some(words[left].0.start..words[right].0.end);
                    }
                    if total <= 0. {
                        total = 0.;
                        left = right + 1;
                    }
                }
                let arg = line[span?].trim_end_matches(['.', ',', '?', '!']);
                (!arg.is_empty()).then(|| arg.to_string())
            };
            Prediction {
                intent,
                score,
                runner_up,
                conversation,
                margin: score - next,
                target: field(1),
                value: field(2),
                workers: Vec::new(),
                console: None,
            }
        };
        let (ordinary, terminal) = scores.split_at_mut(GENERAL);
        let mut primary = prediction(ordinary);
        let specialist = prediction(terminal);
        primary.console = Some(Box::new(specialist));
        Ok(primary)
    }
}

#[doc(hidden)]
pub mod train;
