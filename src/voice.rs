//! Bounded realtime pipeline. Neither recognition nor synthesis runs on the
//! window thread. Samples never enter the task store.
use crate::{Result, platform::audio, speech, store::Profile, tools::normal};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU32, AtomicU64,
            Ordering::{AcqRel, Acquire, Release},
        },
        mpsc::{self, Receiver, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum Event {
    Loaded(Duration),
    Ready(String),
    Problem(String),
    StreamClosed(String),
    AudioDrop,
    Heard {
        epoch: u64,
        line: String,
        overlap: bool,
        decode: Duration,
    },
}
#[derive(Clone, Debug)]
pub enum Source {
    Mic(Option<String>),
    Recording(PathBuf),
}
#[derive(Default)]
struct Levels {
    mic: AtomicU32,
    output: AtomicU32,
    speaking: AtomicBool,
    echo: AtomicBool,
    decoding: AtomicBool,
    epoch: AtomicU64,
    output_epoch: AtomicU64,
    overrun: AtomicBool,
}
struct Speak {
    name: String,
    text: String,
    volume: u8,
    id: u64,
}
#[derive(Clone)]
struct Ears {
    threshold: f32,
    pause: u32,
    wake: Option<String>,
    dictating: bool,
}
impl Ears {
    fn new(profile: &Profile, dictating: bool) -> Self {
        Self {
            threshold: profile.threshold,
            pause: profile.pause_ms,
            wake: profile.wake.clone(),
            dictating,
        }
    }
}
enum Input {
    Enable(Source),
    Close,
    Configure(Ears),
    Quit,
}
struct Piece {
    samples: Vec<f32>,
    rate: u32,
    epoch: u64,
    overlap: bool,
    when: Instant,
}
struct Utterance {
    samples: Vec<f32>,
    epoch: u64,
    overlap: bool,
    options: Ears,
}
pub struct Voice {
    levels: Arc<Levels>,
    events: Receiver<Event>,
    input: Sender<Input>,
    speech: SyncSender<Speak>,
}
impl Voice {
    pub fn start(pack: PathBuf, profile: &Profile) -> Self {
        let (events, events_rx) = mpsc::channel();
        let (speak, speak_rx) = mpsc::sync_channel(8);
        let (input, input_rx) = mpsc::channel();
        let (pieces, pieces_rx) = mpsc::sync_channel(36);
        let (utterances, utterances_rx) = mpsc::sync_channel(2);
        let levels = Arc::new(Levels::default());
        let mut options = Ears::new(profile, false);
        let (tx, meters) = (events.clone(), levels.clone());
        thread::spawn(move || {
            let start = Instant::now();
            let model = match speech::load(&pack) {
                Ok(model) => model,
                Err(e) => {
                    let _ = tx.send(Event::Problem(format!("Voice model unavailable. {e}")));
                    return;
                }
            };
            let _ = tx.send(Event::Loaded(start.elapsed()));
            while let Ok(Utterance {
                samples,
                epoch,
                overlap,
                options,
            }) = utterances_rx.recv()
            {
                if epoch != meters.epoch.load(Acquire) {
                    continue;
                }
                let start = Instant::now();
                meters.decoding.store(true, Release);
                let result =
                    speech::recognize(&model, &samples, options.wake.as_deref(), options.dictating);
                meters.decoding.store(false, Release);
                if epoch != meters.epoch.load(Acquire) {
                    continue;
                }
                let event = match result {
                    Ok(line) if !line.trim().is_empty() => Event::Heard {
                        epoch,
                        line,
                        overlap,
                        decode: start.elapsed(),
                    },
                    Ok(_) => continue,
                    Err(e) => Event::Problem(format!("Could not recognize speech. {e}")),
                };
                if tx.send(event).is_err() {
                    break;
                }
            }
        });
        let (tx, meters) = (events.clone(), levels.clone());
        thread::spawn(move || {
            let mut stream = None;
            let mut buffer = Buffer::default();
            loop {
                while let Ok(cmd) = input_rx.try_recv() {
                    match cmd {
                        Input::Configure(next) => options = next,
                        Input::Quit => return,
                        Input::Close => {
                            stream.take();
                            meters.mic.store(0, Release);
                            buffer = Buffer::default();
                        }
                        Input::Enable(source) => {
                            stream.take();
                            buffer = Buffer::default();
                            match source {
                                Source::Mic(device) => {
                                    let (out, errors, m) =
                                        (pieces.clone(), tx.clone(), meters.clone());
                                    let cfg = capta::Options {
                                        device,
                                        app_name: "BurnOS".into(),
                                        ..Default::default()
                                    };
                                    match capta::open(
                                        &cfg,
                                        move |data, rate| push(&out, &m, data, rate),
                                        move |err| {
                                            let _ =
                                                errors.send(Event::StreamClosed(err.to_string()));
                                        },
                                    ) {
                                        Ok(capture) => {
                                            let _ = tx
                                                .send(Event::Ready(capture.device().name.clone()));
                                            stream = Some(capture);
                                        }
                                        Err(err) => {
                                            let _ = tx.send(Event::StreamClosed(err.to_string()));
                                        }
                                    }
                                }
                                Source::Recording(path) => {
                                    let (out, m, tx) = (pieces.clone(), meters.clone(), tx.clone());
                                    thread::spawn(move || match speech::read(&path) {
                                        Ok(mut samples) => {
                                            let generation = m.epoch.load(Acquire);
                                            let _ = tx.send(Event::Ready("Rehearsal".into()));
                                            samples.resize(samples.len() + 16000 * 4, 0.);
                                            for frame in samples.chunks_exact(320) {
                                                if generation != m.epoch.load(Acquire) {
                                                    break;
                                                }
                                                push(&out, &m, frame, 16000);
                                                thread::sleep(Duration::from_millis(20));
                                            }
                                        }
                                        Err(e) => {
                                            let _ = tx.send(Event::Problem(e.to_string()));
                                        }
                                    });
                                }
                            }
                        }
                    }
                }
                let Ok(piece) = pieces_rx.recv_timeout(Duration::from_millis(20)) else {
                    continue;
                };
                if meters.overrun.swap(false, AcqRel)
                    || piece.when.elapsed() > Duration::from_millis(600)
                {
                    buffer = Buffer::default();
                    while pieces_rx.try_recv().is_ok() {}
                    let _ = tx.send(Event::AudioDrop);
                    continue;
                }
                if piece.epoch != meters.epoch.load(Acquire) {
                    continue;
                }
                let peak = speech::rms(&piece.samples);
                meters.mic.store(peak.to_bits(), Release);
                if let Some(utterance) = buffer.consume(piece, &options)
                    && utterances.try_send(utterance).is_err()
                {
                    let _ = tx.send(Event::AudioDrop);
                }
            }
        });
        let out = levels.clone();
        thread::spawn(move || {
            let mut synth = None;
            let mut current = String::new();
            while let Ok(Speak {
                name,
                text,
                volume,
                id,
            }) = speak_rx.recv()
            {
                if id != out.output_epoch.load(Acquire) || volume == 0 {
                    continue;
                }
                if name != current || synth.is_none() {
                    synth = speech::voice(&name).ok();
                    current = name;
                }
                let Some(engine) = synth.as_ref() else {
                    let _ = events.send(Event::Problem("Voice unavailable".into()));
                    continue;
                };
                let speak = || -> Result<()> {
                    let mut wave = engine.synthesize(&speakable(&text));
                    if id != out.output_epoch.load(Acquire) || wave.samples.is_empty() {
                        return Ok(());
                    }
                    for sample in &mut wave.samples {
                        *sample = (*sample as i32 * volume as i32 / 100) as i16
                    }
                    let rate = wave.sample_rate as usize;
                    let mut bytes = Vec::with_capacity(64 + wave.samples.len() * 2);
                    flite_rs::write_wav(&wave, &mut bytes)?;
                    let length = Duration::from_secs_f64(wave.samples.len() as f64 / rate as f64);
                    out.speaking.store(true, Release);
                    out.echo.store(true, Release);
                    let result = audio::play(&bytes, length, |offset| {
                        if id != out.output_epoch.load(Acquire) {
                            return false;
                        }
                        let at = (offset.as_secs_f32() * rate as f32) as usize;
                        let peak = wave
                            .samples
                            .get(at..)
                            .unwrap_or_default()
                            .iter()
                            .take(rate / 45)
                            .map(|s| s.unsigned_abs())
                            .max()
                            .unwrap_or(0);
                        out.output.store((peak as f32 / 32768.).to_bits(), Release);
                        true
                    });
                    out.speaking.store(false, Release);
                    out.output.store(0, Release);
                    thread::sleep(Duration::from_millis(120));
                    out.echo.store(false, Release);
                    result
                };
                if let Err(e) = speak() {
                    let _ = events.send(Event::Problem(e.to_string()));
                }
            }
        });
        Self {
            levels,
            events: events_rx,
            input,
            speech: speak,
        }
    }
    pub fn connect(&self, source: Source) {
        self.discard();
        let _ = self.input.send(Input::Enable(source));
    }
    pub fn close(&self) {
        self.discard();
        let _ = self.input.send(Input::Close);
    }
    pub fn configure(&self, p: &Profile, dictating: bool) {
        let _ = self.input.send(Input::Configure(Ears::new(p, dictating)));
    }
    pub fn discard(&self) {
        self.levels.epoch.fetch_add(1, AcqRel);
    }
    pub fn stop(&self) {
        self.levels.output_epoch.fetch_add(1, AcqRel);
    }
    pub fn say(&self, p: &Profile, text: &str) {
        let id = self.levels.output_epoch.fetch_add(1, AcqRel) + 1;
        if !text.is_empty() && p.volume > 0 {
            let _ = self.speech.try_send(Speak {
                name: p.voice.clone(),
                text: text.to_owned(),
                volume: p.volume,
                id,
            });
        }
    }
    pub fn poll(&self) -> Option<Event> {
        loop {
            let event = self.events.try_recv().ok()?;
            if let Event::Heard {
                epoch,
                overlap,
                ref line,
                ..
            } = event
                && (epoch != self.levels.epoch.load(Acquire) || (overlap && !interrupt(line)))
            {
                continue;
            }
            return Some(event);
        }
    }
    pub fn decoding(&self) -> bool {
        self.levels.decoding.load(Acquire)
    }
    pub fn speaking(&self) -> bool {
        self.levels.speaking.load(Acquire)
    }
    pub fn mic(&self) -> f32 {
        f32::from_bits(self.levels.mic.load(Acquire))
    }
    pub fn output(&self) -> f32 {
        f32::from_bits(self.levels.output.load(Acquire))
    }
}
impl Drop for Voice {
    fn drop(&mut self) {
        self.stop();
        self.discard();
        let _ = self.input.send(Input::Quit);
    }
}
fn push(out: &SyncSender<Piece>, m: &Levels, data: &[f32], rate: u32) {
    let piece = Piece {
        epoch: m.epoch.load(Acquire),
        overlap: m.echo.load(Acquire),
        samples: data.to_vec(),
        rate,
        when: Instant::now(),
    };
    if out.try_send(piece).is_err() {
        m.overrun.store(true, Release)
    }
}
#[derive(Default)]
struct Buffer {
    vad: speech::Segmenter,
    epoch: u64,
    overlap: bool,
}
impl Buffer {
    fn consume(&mut self, piece: Piece, options: &Ears) -> Option<Utterance> {
        if self.epoch != piece.epoch {
            *self = Self {
                epoch: piece.epoch,
                ..Self::default()
            }
        }
        let frame = if piece.rate == 16000 {
            piece.samples
        } else {
            telmo::resample::resample(&piece.samples, piece.rate, 16000)
        };
        if !self.vad.active() {
            self.overlap = piece.overlap
        }
        self.overlap |= piece.overlap;
        let samples = self.vad.push(&frame, options.threshold, options.pause)?;
        Some(Utterance {
            samples,
            epoch: piece.epoch,
            overlap: self.overlap,
            options: options.clone(),
        })
    }
}
fn interrupt(s: &str) -> bool {
    matches!(
        normal(s).as_str(),
        "stop talking"
            | "stop"
            | "be quiet"
            | "mute"
            | "stop everything"
            | "emergency stop"
            | "force stop"
    )
}
fn speakable(text: &str) -> String {
    text.replace("BurnOS", "Burn O S")
        .replace("--locked", "dash dash locked")
        .replace("API", "A P I")
        .replace("GGUF", "G G U F")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn echoes_cannot_confirm_or_use_tools() {
        for s in [
            "confirm green amber",
            "run tests",
            "press enter",
            "start an agent to count files",
            "read that back",
        ] {
            assert!(!interrupt(s))
        }
        assert!(interrupt("Stop talking."));
    }
    #[test]
    fn partial_audio_does_not_cross_mute() {
        let mut b = Buffer::default();
        let e = Ears::new(&Profile::default(), false);
        let p = |epoch, loud| Piece {
            samples: vec![loud; 320],
            epoch,
            rate: 16000,
            when: Instant::now(),
            overlap: false,
        };
        for _ in 0..15 {
            assert!(b.consume(p(1, 0.2), &e).is_none());
        }
        for _ in 0..40 {
            assert!(b.consume(p(2, 0.), &e).is_none());
        }
    }
}
