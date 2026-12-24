//! Bounded realtime pipeline. Neither recognition nor synthesis runs on the
//! window thread. Samples never enter the task store.
#[cfg(test)]
mod duplex_tests;
mod echo;
pub(crate) mod health;
mod input_quality;
mod final_repair;
pub use health::Report as VoiceReport;
mod interruption;
#[cfg(test)]
mod session_tests;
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
    RepeatHint {
        epoch: u64,
    },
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
    health: health::Health,
    mic: AtomicU32,
    output: AtomicU32,
    speaking: AtomicBool,
    // Playback owns this ID through its short echo tail. Zero means quiet.
    playing: AtomicU64,
    reference: echo::Reference,
    pending: AtomicU32,
    listening: AtomicBool,
    input_id: AtomicU64,
    epoch: AtomicU64,
    output_epoch: AtomicU64,
    // A dropped frame from a disconnected microphone must not invalidate
    // an unrelated review on its successor.
    overrun: AtomicU64,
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
/// A microphone callback belongs to one input and the playback that was
/// audible at that instant. The UI can replace either while VAD runs.
#[derive(Clone, Copy)]
struct CaptureStamp {
    input: u64,
    epoch: u64,
    playing: u64,
}

impl CaptureStamp {
    fn current(self, levels: &Levels) -> bool {
        self.input == levels.input_id.load(Acquire) && self.epoch == levels.epoch.load(Acquire)
    }

    fn cut(self, levels: &Levels) -> bool {
        // Automatic cuts are conditional. Do not stop a replacement reply,
        // even if the previous clip's echo tail was still audible at capture.
        self.playing != 0
            && self.current(levels)
            && levels
                .output_epoch
                .compare_exchange(self.playing, self.playing.wrapping_add(1), AcqRel, Acquire)
                .is_ok()
    }
}

struct Piece {
    samples: Vec<f32>,
    rate: u32,
    stamp: CaptureStamp,
    output_level: f32,
    render: u64,
    when: Instant,
}
struct Utterance {
    sealed: Instant,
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
    opening: Option<(u64, u64, u64, String)>,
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
            let mut repair = final_repair::FinalRepair::new(0);
            let mut repair_utterance = 0u64;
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
                let (audio, mut ticket) = match message {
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
                let recognized = Instant::now();
                let wake = audio.options.wake.as_deref();
                let normalized = result.as_ref().ok().map(|line| crate::tools::normal(line));
                let count = !audio.options.muted && !audio.options.dictating && !audio.overlap;
                let blank_final = result.as_ref().is_ok_and(|raw| raw.trim().is_empty());
                let continuation = if audio.options.require_name
                    && count
                    && !blank_final
                    && let Some(line) = normalized.as_deref()
                {
                    name.follows(line, wake, audio.capture)
                } else {
                    if !blank_final {
                        name.clear();
                    }
                    false
                };
                if let Ok(raw) = result.as_ref() {
                    if repair.active_generation() != epoch {
                        let _ = repair.reset(epoch);
                    }
                    repair_utterance = repair_utterance.wrapping_add(1);
                    let addressed = !audio.options.require_name
                        && (wake.is_none() || audio.options.awake)
                        || continuation;
                    let outcome = repair.evaluate(
                        final_repair::TurnKey::new(epoch, repair_utterance),
                        if reused {
                            final_repair::DecodeStage::FINAL_REUSED
                        } else {
                            final_repair::DecodeStage::FINAL_FRESH
                        },
                        final_repair::TurnContext {
                            turn_open: true,
                            awake: audio.options.awake || continuation || !audio.options.require_name,
                            addressing: if addressed {
                                final_repair::Addressing::Satisfied
                            } else {
                                final_repair::Addressing::Unmet
                            },
                            muted: audio.options.muted,
                            input_off: false,
                            overlap: audio.overlap,
                            dictating: audio.options.dictating,
                            review_active: false,
                            protected_flow: false,
                        },
                        raw.clone(),
                    );
                    if count && blank_final {
                        meters.health.missed(health::Miss::Blank);
                        if outcome.hint().is_some()
                            && tx
                                .deliver(Event::RepeatHint { epoch }, ticket)
                                .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                }
                if audio.overlap && !audio.options.dictating {
                    if let Ok(line) = result {
                        let Some(action) = Interruption::parse_addressed(
                            &line,
                            audio.isolated,
                            audio.options.wake.as_deref(),
                        ) else {
                            continue;
                        };
                        if matches!(action, Interruption::LocalQuestion(_)) && !continuation {
                            let repaired = crate::speech::repair_default_address(line, wake);
                            let norm = crate::tools::normal(&repaired);
                            if !crate::commands::accepts_turn(
                                &norm,
                                wake,
                                audio.options.require_name,
                            ) {
                                continue;
                            }
                        }
                        if tx
                            .deliver(Event::Interrupted { epoch, action }, ticket)
                            .is_err()
                        {
                            break;
                        }
                    }
                    continue;
                }
                if let Some(line) = normalized.as_deref()
                    && !audio.options.dictating
                    && !continuation
                    && !crate::commands::accepts_turn(line, wake, audio.options.require_name)
                {
                    if count {
                        let direct = crate::commands::address(line, wake).unwrap_or(line);
                        meters.health.missed(
                            if crate::commands::addressed_elsewhere(direct, wake) {
                                health::Miss::Elsewhere
                            } else {
                                health::Miss::Name
                            },
                        );
                    }
                    continue;
                }
                let event = match result {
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
                // Querying the meter should report the previous input. A
                // lone address and protected or discarded turns never replace it.
                if count
                    && normalized.as_deref().is_some_and(|line| {
                        let command = crate::commands::address(line, wake).unwrap_or(line);
                        !command.is_empty() && !health::requested(command)
                    })
                {
                    ticket.timing = Some(health::Timing {
                        end: audio.capture.ended,
                        sealed: audio.sealed,
                        start,
                        recognized,
                        routed: Instant::now(),
                        reused,
                    });
                }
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
                                            // Use the WAV sample clock. Sleeping once per
                                            // frame otherwise adds every scheduling delay to
                                            // pauses and can expire a valid wake address.
                                            let origin = Instant::now();
                                            for (n, frame) in
                                                samples.as_chunks::<320>().0.iter().enumerate()
                                            {
                                                let when =
                                                    origin + Duration::from_millis(n as u64 * 20);
                                                if let Some(wait) =
                                                    when.checked_duration_since(Instant::now())
                                                {
                                                    thread::sleep(wait);
                                                }
                                                if generation != m.epoch.load(Acquire) {
                                                    break;
                                                }
                                                push_at(&out, &m, input_id, frame, 16000, when);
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
                let stamp = piece.stamp;
                if !stamp.current(&meters) {
                    continue;
                }
                if meters.overrun.swap(0, AcqRel) == stamp.epoch.wrapping_add(1)
                    || piece.when.elapsed() > Duration::from_millis(600)
                {
                    let ticket = Pending::new(&meters, stamp.epoch);
                    buffer.reset();
                    meters.listening.store(false, Release);
                    while pieces_rx.try_recv().is_ok() {}
                    let _ = tx.deliver(Event::AudioDrop, ticket);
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
                    stamp.cut(&meters);
                }
                let warning = buffer.quality.take();
                if warning != input_quality::Warnings::default()
                    && stamp.epoch == meters.epoch.load(Acquire)
                {
                    meters.health.observed(warning);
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
                        sealed: Instant::now(),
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
    pub(crate) fn health(&self) -> health::Health {
        self.levels.health.clone()
    }
    pub fn connect(&self, source: Source) {
        let input_id = self.levels.input_id.fetch_add(1, AcqRel) + 1;
        self.discard();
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
        let Some((id, delivery)) =
            playback::generation(&mut self.opening, delivery, text, &self.levels.output_epoch)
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
        self.speech.busy()
            || self.levels.playing.load(Acquire) != 0
            || self.input_pending()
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
    push_at(out, m, input_id, data, rate, Instant::now())
}
fn push_at(
    out: &SyncSender<Piece>,
    m: &Levels,
    input_id: u64,
    data: &[f32],
    rate: u32,
    when: Instant,
) {
    let epoch = m.epoch.load(Acquire);
    if input_id != m.input_id.load(Acquire) {
        return;
    }
    let piece = Piece {
        stamp: CaptureStamp {
            input: input_id,
            epoch,
            playing: m.playing.load(Acquire),
        },
        output_level: f32::from_bits(m.output.load(Acquire)),
        render: m.reference.sequence(),
        samples: data.to_vec(),
        rate,
        when,
    };
    if out.try_send(piece).is_err() && epoch == m.epoch.load(Acquire) {
        m.overrun.store(epoch.wrapping_add(1), Release)
    }
}
struct Buffer {
    started: Instant,
    stream: u64,
    filter: echo::Canceller,
    quality: input_quality::Quality,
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
            quality: Default::default(),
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
        self.quality = Default::default();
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
        if self.epoch != piece.stamp.epoch {
            self.reset();
            self.epoch = piece.stamp.epoch;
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
            self.overlap = piece.stamp.playing != 0
        }
        self.overlap |= piece.stamp.playing != 0;
        self.vad
            .playback_reference(piece.stamp.playing != 0, piece.output_level, filtered);
        let samples = self.vad.push(&frame, options.threshold, options.pause);
        if options.muted || options.dictating {
            self.quality = Default::default();
        } else {
            self.quality.observe(
                piece.when,
                &frame,
                active || self.vad.active() || !self.vad.probability().is_finite() || self.vad.probability() >= 0.25,
                piece.stamp.playing != 0 || filtered,
            );
        }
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
            sealed: Instant::now(),
            capture: self.capture(piece.when),
            samples,
            epoch: piece.stamp.epoch,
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
    fn a_late_acoustic_cut_cannot_silence_the_replacement_reply() {
        let levels = Levels::default();
        levels.playing.store(1, Release);
        levels.output_epoch.store(1, Release);
        let (tx, rx) = mpsc::sync_channel(1);
        push(&tx, &levels, 0, &[0.2; 320], 16000);
        let captured = rx.recv().unwrap().stamp;
        // A new reply is waiting while the previous clip's echo tail is
        // still audible. Future samples belong to that tail, too.
        levels.output_epoch.store(2, Release);
        push(&tx, &levels, 0, &[0.2; 320], 16000);
        let tail = rx.recv().unwrap().stamp;
        levels.playing.store(2, Release);
        assert!(!captured.cut(&levels));
        assert!(!tail.cut(&levels));
        assert_eq!(levels.output_epoch.load(Acquire), 2);
        push(&tx, &levels, 0, &[0.2; 320], 16000);
        let current = rx.recv().unwrap().stamp;
        assert!(current.cut(&levels));
        assert!(!current.cut(&levels));
        assert_eq!(levels.output_epoch.load(Acquire), 3);
    }

    #[test]
    fn a_quiet_frame_or_old_microphone_cannot_interrupt_new_speech() {
        let levels = Levels::default();
        let (tx, rx) = mpsc::sync_channel(1);
        push(&tx, &levels, 0, &[0.0; 320], 16000);
        assert!(!rx.recv().unwrap().stamp.cut(&levels));
        levels.output_epoch.store(1, Release);
        levels.playing.store(1, Release);
        push(&tx, &levels, 0, &[0.2; 320], 16000);
        levels.epoch.fetch_add(1, AcqRel);
        assert!(!rx.recv().unwrap().stamp.cut(&levels));
        push(&tx, &levels, 0, &[0.2; 320], 16000);
        levels.input_id.fetch_add(1, AcqRel);
        assert!(!rx.recv().unwrap().stamp.cut(&levels));
        assert_eq!(levels.output_epoch.load(Acquire), 1);
    }

    #[test]
    fn full_or_closed_decoder_queue_holds_the_turn_until_audio_loss_arrives() {
        for disconnected in [false, true] {
            let levels = Arc::new(Levels::default());
            let (events, inbox) = pending::channel();
            let (queue, decoder) = mpsc::sync_channel(0);
            let decoder = (!disconnected).then_some(decoder);
            let at = Instant::now();
            let audio = Utterance {
                sealed: Instant::now(),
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
            sealed: Instant::now(),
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
            stamp: CaptureStamp {
                input: 0,
                epoch,
                playing: 0,
            },
            rate: 16000,
            when: Instant::now(),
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
