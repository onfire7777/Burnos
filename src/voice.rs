//! Bounded realtime pipeline. Neither recognition nor synthesis runs on the
//! window thread. Samples never enter the task store.
#[cfg(test)]
mod duplex_tests;
mod echo;
mod interruption;
pub use interruption::Interruption;
mod pending;
mod playback;
use crate::{speaker, speech, store::Profile, vad};
use pending::Pending;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{
            AtomicBool, AtomicU32, AtomicU64,
            Ordering::{AcqRel, Acquire, Release},
        },
        mpsc::{self, Sender, SyncSender, TrySendError},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum Event {
    Loaded(Duration),
    Ready(u64),
    Problem(String),
    StreamClosed(u64, capta::Error),
    AudioDrop,
    Interrupted {
        epoch: u64,
        action: Interruption,
    },
    Heard {
        epoch: u64,
        line: String,
        continuation: bool,
        started: Instant,
        ended: Instant,
        decode: Duration,
        reused: bool,
        decision: Option<Box<crate::intent::Prediction>>,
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
    reference: echo::Reference,
    pending: AtomicU32,
    listening: AtomicBool,
    input_id: AtomicU64,
    epoch: AtomicU64,
    output_epoch: AtomicU64,
    overrun: AtomicBool,
}
struct Speak {
    lifetime: Arc<()>,
    delivery: speaker::Delivery,
    index: usize,
    speed: u16,
    text: String,
    volume: u8,
    id: u64,
}
#[derive(Clone, PartialEq)]
struct Ears {
    threshold: f32,
    pause: u32,
    wake: Option<String>,
    require_name: bool,
    dictating: bool,
    muted: bool,
    awake: bool,
}
impl Ears {
    fn new(profile: &Profile, dictating: bool) -> Self {
        Self {
            threshold: profile.threshold,
            pause: profile.pause_ms,
            wake: profile.wake.clone(),
            require_name: profile.require_name,
            muted: profile.muted || profile.input_off,
            awake: profile.wake.is_none(),
            dictating,
        }
    }
}
enum Input {
    Enable(Source, u64),
    Close(Option<Sender<()>>),
    Configure(Ears),
    Quit,
}
struct Piece {
    samples: Vec<f32>,
    rate: u32,
    epoch: u64,
    overlap: bool,
    output_level: f32,
    render: u64,
    when: Instant,
}
struct Utterance {
    capture: crate::commands::Captured,
    samples: Vec<f32>,
    epoch: u64,
    overlap: bool,
    isolated: bool,
    options: Ears,
}
enum Decode {
    Preview(Utterance),
    Final(Utterance, Pending),
}

fn queue_final(queue: &SyncSender<Decode>, message: Decode, events: &pending::Events) -> bool {
    match queue.try_send(message) {
        Ok(()) => true,
        Err(
            TrySendError::Full(Decode::Final(_, ticket))
            | TrySendError::Disconnected(Decode::Final(_, ticket)),
        ) => {
            let _ = events.deliver(Event::AudioDrop, ticket);
            false
        }
        Err(_) => false,
    }
}

struct Prepared {
    audio: Utterance,
    text: String,
}
impl Prepared {
    fn matches(&self, other: &Utterance) -> bool {
        self.audio.epoch == other.epoch
            && self.audio.options == other.options
            && !other.overlap
            && !self.audio.overlap
            && self.audio.samples.len() == other.samples.len()
            && self
                .audio
                .samples
                .iter()
                .zip(&other.samples)
                .all(|(a, b)| a.to_bits() == b.to_bits())
    }
}

pub struct Voice {
    levels: Arc<Levels>,
    events: pending::Inbox,
    input: Sender<Input>,
    speech: playback::Output,
    opening: Option<(u64, u64, u64)>,
}
impl Voice {
    pub fn start(assets: PathBuf, profile: &Profile, preload: bool) -> Self {
        let pack = assets.join("parakeet.pack");
        let model_dir = assets.clone();
        let detector = assets.join(vad::MODEL_FILE);
        let (events, events_rx) = pending::channel();
        let (input, input_rx) = mpsc::channel();
        let (pieces, pieces_rx) = mpsc::sync_channel(36);
        // Two slots stay available to confirmed turns. Only one speculative
        // decode may be queued, and the audio callback never waits for either.
        let (utterances, utterances_rx) = mpsc::sync_channel::<Decode>(3);
        let preparing = Arc::new(AtomicBool::new(false));
        let preview_pending = preparing.clone();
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
            let router = crate::intent::Router::installed(&model_dir);
            let _ = tx.send(Event::Loaded(start.elapsed()));
            let mut prepared = None::<Prepared>;
            let mut name = crate::commands::NameWindow::default();
            loop {
                // Expire an abandoned preview even when the input device is closed.
                let message = if prepared.is_some() {
                    match utterances_rx.recv_timeout(Duration::from_millis(600)) {
                        Ok(d) => d,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            prepared = None;
                            continue;
                        }
                        Err(_) => break,
                    }
                } else if let Ok(d) = utterances_rx.recv() {
                    d
                } else {
                    break;
                };
                let (audio, ticket) = match message {
                    Decode::Preview(audio) => {
                        prepared = None;
                        if audio.epoch == meters.epoch.load(Acquire)
                            && !audio.overlap
                            && let Ok(text) = speech::recognize(
                                &model,
                                &audio.samples,
                                audio.options.wake.as_deref(),
                                audio.options.dictating,
                            )
                            && audio.epoch == meters.epoch.load(Acquire)
                        {
                            prepared = Some(Prepared { audio, text });
                        }
                        preview_pending.store(false, Release);
                        continue;
                    }
                    Decode::Final(audio, ticket) => (audio, ticket),
                };
                let epoch = audio.epoch;
                let candidate = prepared.take();
                if epoch != meters.epoch.load(Acquire) {
                    continue;
                }
                let start = Instant::now();
                let ready = candidate.filter(|p| p.matches(&audio));
                let reused = ready.is_some();
                let result = if let Some(p) = ready {
                    Ok(p.text)
                } else if audio.overlap && !audio.options.dictating {
                    speech::overlap(&model, &audio.samples)
                } else {
                    speech::recognize(
                        &model,
                        &audio.samples,
                        audio.options.wake.as_deref(),
                        audio.options.dictating,
                    )
                };
                if epoch != meters.epoch.load(Acquire) {
                    continue;
                }
                let continuation = if audio.options.require_name
                    && !audio.options.dictating
                    && !audio.options.muted
                    && !audio.overlap
                    && let Ok(line) = &result
                {
                    name.follows(
                        &crate::tools::normal(line),
                        audio.options.wake.as_deref(),
                        audio.capture,
                    )
                } else {
                    name.clear();
                    false
                };
                let event = match result {
                    Ok(line)
                        if !audio.options.dictating
                            && !continuation
                            && !crate::commands::accepts_turn(
                                &crate::tools::normal(&line),
                                audio.options.wake.as_deref(),
                                audio.options.require_name,
                            ) =>
                    {
                        continue;
                    }
                    Ok(line) if audio.overlap => {
                        let Some(action) = Interruption::parse_addressed(
                            &line,
                            audio.isolated && !audio.options.dictating,
                            audio.options.wake.as_deref(),
                        ) else {
                            continue;
                        };
                        Event::Interrupted { epoch, action }
                    }
                    Ok(line) if !line.trim().is_empty() => Event::Heard {
                        decision: router
                            .as_ref()
                            .filter(|_| !audio.options.dictating && !audio.options.muted)
                            .and_then(|m| {
                                m.speech(
                                    &line,
                                    audio.options.wake.as_deref(),
                                    continuation || audio.options.awake,
                                )
                            })
                            .map(Box::new),
                        epoch,
                        line,
                        continuation,
                        started: audio.capture.started,
                        ended: audio.capture.ended,
                        decode: start.elapsed(),
                        reused,
                    },
                    Ok(_) => continue,
                    Err(_) => Event::AudioDrop,
                };
                if tx.deliver(event, ticket).is_err() {
                    break;
                }
            }
        });
        let (tx, meters) = (events.clone(), levels.clone());
        thread::spawn(move || {
            let mut stream = None;
            let mut buffer = match vad::VoiceDetector::load(&detector) {
                Ok(vad) => Buffer::new(vad),
                Err(e) => {
                    let _ = tx.send(Event::Problem(format!(
                        "Local voice detection unavailable. {e}"
                    )));
                    return;
                }
            };
            loop {
                while let Ok(cmd) = input_rx.try_recv() {
                    match cmd {
                        Input::Configure(next) => options = next,
                        Input::Quit => return,
                        Input::Close(ack) => {
                            stream.take();
                            meters.mic.store(0, Release);
                            buffer.reset();
                            meters.listening.store(false, Release);
                            if let Some(ack) = ack {
                                let _ = ack.send(());
                            }
                        }
                        Input::Enable(source, input_id) => {
                            if input_id != meters.input_id.load(Acquire) {
                                continue;
                            }
                            stream.take();
                            buffer.reset();
                            meters.listening.store(false, Release);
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
                                        move |data, rate| push(&out, &m, input_id, data, rate),
                                        move |err| {
                                            let _ = errors.send(Event::StreamClosed(input_id, err));
                                        },
                                    ) {
                                        Ok(capture) => {
                                            let _ = tx.send(Event::Ready(input_id));
                                            stream = Some(capture);
                                        }
                                        Err(err) => {
                                            let _ = tx.send(Event::StreamClosed(input_id, err));
                                        }
                                    }
                                }
                                Source::Recording(path) => {
                                    let (out, m, tx) = (pieces.clone(), meters.clone(), tx.clone());
                                    thread::spawn(move || match speech::read(&path) {
                                        Ok(mut samples) => {
                                            let generation = m.epoch.load(Acquire);
                                            let _ = tx.send(Event::Ready(input_id));
                                            samples.resize(samples.len() + 16000 * 4, 0.);
                                            for frame in samples.as_chunks::<320>().0 {
                                                if generation != m.epoch.load(Acquire) {
                                                    break;
                                                }
                                                push(&out, &m, input_id, frame, 16000);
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
                    let ticket = Pending::new(&meters, meters.epoch.load(Acquire));
                    buffer.reset();
                    meters.listening.store(false, Release);
                    while pieces_rx.try_recv().is_ok() {}
                    let _ = tx.deliver(Event::AudioDrop, ticket);
                    continue;
                }
                if piece.epoch != meters.epoch.load(Acquire) {
                    continue;
                }
                let peak = speech::rms(&piece.samples);
                meters.mic.store(peak.to_bits(), Release);
                // Acquire before publishing the end of listening. Otherwise the UI
                // can advance a pending action while a stop is queued for ASR.
                let speech = buffer
                    .consume(piece, &options, &meters.reference)
                    .map(|audio| {
                        let ticket = Pending::new(&meters, audio.epoch);
                        Decode::Final(audio, ticket)
                    });
                meters.listening.store(buffer.vad.active(), Release);
                if buffer.interrupted {
                    meters.output_epoch.fetch_add(1, AcqRel);
                }
                if let Some(utterance) = speech {
                    if !queue_final(&utterances, utterance, &tx) {
                        buffer.reset();
                    }
                } else if !buffer.overlap
                    && !options.dictating
                    && !preparing.load(Acquire)
                    && !meters.decoding()
                    && let Some(samples) = buffer.vad.take_preview(options.pause)
                {
                    preparing.store(true, Release);
                    let preview = Utterance {
                        capture: buffer.capture(Instant::now()),
                        samples,
                        epoch: buffer.epoch,
                        overlap: false,
                        isolated: false,
                        options: options.clone(),
                    };
                    if utterances.try_send(Decode::Preview(preview)).is_err() {
                        preparing.store(false, Release);
                    }
                }
            }
        });
        let speak = playback::Output::start(
            assets,
            levels.clone(),
            events,
            speaker::voice_id(&profile.voice).unwrap_or(0),
            preload,
        );
        Self {
            levels,
            events: events_rx,
            input,
            speech: speak,
            opening: None,
        }
    }
    pub fn connect(&self, source: Source) {
        self.discard();
        let input_id = self.levels.input_id.fetch_add(1, AcqRel) + 1;
        let _ = self.input.send(Input::Enable(source, input_id));
    }
    pub fn close(&self) {
        self.levels.input_id.fetch_add(1, AcqRel);
        self.discard();
        let _ = self.input.send(Input::Close(None));
    }
    /// Discard queued recognition, then wait for the input worker to drop
    /// its capture stream before presenting a native protected field.
    pub(crate) fn suspend_for_key(&self) -> bool {
        self.stop();
        self.levels.input_id.fetch_add(1, AcqRel);
        self.discard();
        let (tx, rx) = mpsc::channel();
        self.input.send(Input::Close(Some(tx))).is_ok()
            && rx.recv_timeout(Duration::from_secs(2)).is_ok()
    }
    pub fn configure(&self, p: &Profile, dictating: bool, awake: bool) {
        let mut next = Ears::new(p, dictating);
        next.awake = awake;
        let _ = self.input.send(Input::Configure(next));
    }
    pub fn discard(&self) {
        self.levels.epoch.fetch_add(1, AcqRel);
    }
    pub fn stop(&self) {
        self.levels.output_epoch.fetch_add(1, AcqRel);
    }
    pub(crate) fn say(
        &mut self,
        p: &Profile,
        text: &str,
        preview: Option<usize>,
        delivery: speaker::Delivery,
    ) {
        let Some(id) = playback::generation(&mut self.opening, delivery, &self.levels.output_epoch)
        else {
            return;
        };
        if !text.is_empty() && p.volume > 0 {
            self.speech.push(Speak {
                lifetime: self.speech.lifetime.clone(),
                delivery,
                index: preview.or_else(|| speaker::voice_id(&p.voice)).unwrap_or(0),
                speed: p.speed,
                text: text.to_owned(),
                volume: p.volume,
                id,
            });
        }
    }
    pub fn poll(&self) -> Option<Event> {
        self.events.poll(&self.levels)
    }
    pub fn decoding(&self) -> bool {
        self.levels.decoding()
    }
    pub(crate) fn input_pending(&self) -> bool {
        self.listening() || self.decoding()
    }
    pub fn occupied(&self) -> bool {
        self.speech.busy() || self.input_pending()
    }
    pub fn speaking(&self) -> bool {
        self.levels.speaking.load(Acquire)
    }
    pub fn listening(&self) -> bool {
        self.levels.listening.load(Acquire)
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
fn push(out: &SyncSender<Piece>, m: &Levels, input_id: u64, data: &[f32], rate: u32) {
    let epoch = m.epoch.load(Acquire);
    if input_id != m.input_id.load(Acquire) {
        return;
    }
    let piece = Piece {
        epoch,
        output_level: f32::from_bits(m.output.load(Acquire)),
        render: m.reference.sequence(),
        overlap: m.echo.load(Acquire),
        samples: data.to_vec(),
        rate,
        when: Instant::now(),
    };
    if out.try_send(piece).is_err() {
        m.overrun.store(true, Release)
    }
}
struct Buffer {
    started: Instant,
    stream: u64,
    filter: echo::Canceller,
    interrupted: bool,
    isolated: bool,
    vad: vad::VoiceDetector,
    epoch: u64,
    overlap: bool,
}
impl Buffer {
    fn new(vad: vad::VoiceDetector) -> Self {
        Self {
            vad,
            started: Instant::now(),
            stream: 0,
            filter: echo::Canceller::default(),
            interrupted: false,
            isolated: false,
            epoch: 0,
            overlap: false,
        }
    }
    fn capture(&self, end: Instant) -> crate::commands::Captured {
        crate::commands::Captured {
            started: self.started,
            ended: end.checked_sub(self.vad.trailing_quiet()).unwrap_or(end),
            stream: self.stream,
        }
    }
    fn reset(&mut self) {
        self.stream = self.stream.wrapping_add(1);
        self.vad.reset();
        self.filter.reset();
        self.interrupted = false;
        self.isolated = false;
        self.overlap = false;
    }
    fn consume(
        &mut self,
        piece: Piece,
        options: &Ears,
        reference: &echo::Reference,
    ) -> Option<Utterance> {
        if self.epoch != piece.epoch {
            self.reset();
            self.epoch = piece.epoch;
        }
        self.interrupted = false;
        let mut frame = if piece.rate == 16000 {
            piece.samples
        } else {
            telmo::resample::resample(&piece.samples, piece.rate, 16000)
        };
        let filtered = self.filter.clean(&mut frame, piece.render, reference);
        let active = self.vad.active();
        if !active {
            self.started = piece.when;
            self.isolated = false;
            self.overlap = piece.overlap
        }
        self.overlap |= piece.overlap;
        self.vad
            .playback_reference(piece.overlap, piece.output_level, filtered);
        let samples = self.vad.push(&frame, options.threshold, options.pause);
        let interruption = self.vad.take_interruption();
        if !active && self.vad.active() && self.filter.returned_speech() {
            self.vad.reject_return();
            self.overlap = false;
            return None;
        }
        self.interrupted = interruption;
        if interruption && filtered {
            self.isolated = true;
        }
        let samples = samples?;
        Some(Utterance {
            capture: self.capture(piece.when),
            samples,
            epoch: piece.epoch,
            overlap: self.overlap,
            isolated: self.isolated,
            options: options.clone(),
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn full_or_closed_decoder_queue_holds_the_turn_until_audio_loss_arrives() {
        for disconnected in [false, true] {
            let levels = Arc::new(Levels::default());
            let (events, inbox) = pending::channel();
            let (queue, decoder) = mpsc::sync_channel(0);
            let decoder = (!disconnected).then_some(decoder);
            let at = Instant::now();
            let audio = Utterance {
                capture: crate::commands::Captured {
                    started: at,
                    ended: at,
                    stream: 0,
                },
                samples: vec![0.2; 320],
                epoch: 0,
                overlap: false,
                isolated: false,
                options: Ears::new(&Profile::default(), false),
            };
            let message = Decode::Final(audio, Pending::new(&levels, 0));
            assert!(!queue_final(&queue, message, &events));
            assert!(levels.decoding());
            assert!(matches!(inbox.poll(&levels), Some(Event::AudioDrop)));
            assert!(!levels.decoding());
            assert!(inbox.poll(&levels).is_none());
            drop(decoder);
        }
    }

    #[test]
    fn only_the_identical_final_utterance_can_reuse_a_preview() {
        let spoken = || Utterance {
            capture: crate::commands::Captured {
                started: Instant::now(),
                ended: Instant::now(),
                stream: 0,
            },
            samples: vec![0.0, 1., 0.02],
            epoch: 7,
            overlap: false,
            isolated: false,
            options: Ears::new(&Profile::default(), false),
        };
        let prepared = Prepared {
            audio: spoken(),
            text: "cancel".into(),
        };
        assert!(prepared.matches(&spoken()));
        let mut other = spoken();
        other.samples.push(0.);
        assert!(!prepared.matches(&other));
        other = spoken();
        other.samples[2] = f32::from_bits(0.02f32.to_bits() + 1);
        assert!(!prepared.matches(&other));
        other = spoken();
        other.epoch += 1;
        assert!(!prepared.matches(&other));
        other = spoken();
        other.overlap = true;
        assert!(!prepared.matches(&other));
        other = spoken();
        other.options.dictating = true;
        assert!(!prepared.matches(&other));
    }
    #[test]
    fn echoes_cannot_confirm_or_use_tools() {
        for s in [
            "confirm green amber",
            "run tests",
            "press enter",
            "start an agent to count files",
            "read that back",
        ] {
            assert!(Interruption::parse(s, true).is_none())
        }
        assert_eq!(
            Interruption::parse("Stop talking.", false),
            Some(Interruption::Quiet)
        );
    }
    #[test]
    #[ignore = "requires BURNOS_SILERO and BURNOS_LEGACY_FIXTURES"]
    fn partial_audio_does_not_cross_mute() -> crate::Result<()> {
        let mut b = Buffer::new(vad::VoiceDetector::load(&PathBuf::from(std::env::var(
            "BURNOS_SILERO",
        )?))?);
        let path = PathBuf::from(std::env::var("BURNOS_LEGACY_FIXTURES")?)
            .join("kokoro-blue-notebook.wav");
        let audio = speech::read(&path)?;
        let e = Ears::new(&Profile::default(), false);
        let reference = echo::Reference::default();
        let p = |epoch, samples: &[f32]| Piece {
            samples: samples.to_vec(),
            output_level: 0.,
            render: 0,
            epoch,
            rate: 16000,
            when: Instant::now(),
            overlap: false,
        };
        for frame in audio.chunks(320) {
            assert!(b.consume(p(1, frame), &e, &reference).is_none());
            if b.vad.active() {
                break;
            }
        }
        assert!(b.vad.active());
        for _ in 0..60 {
            assert!(b.consume(p(2, &[0.; 320]), &e, &reference).is_none());
        }
        assert!(!b.vad.active());
        Ok(())
    }
}
