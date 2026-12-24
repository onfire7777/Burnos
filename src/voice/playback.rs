//! Latest-request mailbox feeding synthesis and a bounded output queue.
//! Dropping a generation interrupts both ongoing inference and audible speech.
use super::{Event, Levels, Speak, pending::Events};
use crate::{
    Result,
    platform::audio,
    speaker::{self, Delivery, Synth},
};
use flite_rs::Audio;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{
            AtomicU64,
            Ordering::{AcqRel, Acquire, Release},
        },
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

pub(super) struct Output {
    pub(super) lifetime: Arc<()>,
    pending: Arc<Mutex<VecDeque<Speak>>>,
    notify: SyncSender<()>,
}

struct Clip {
    lifetime: Arc<()>,
    id: u64,
    volume: u8,
    audio: Audio,
}

// Opening and completion share an interruptible generation only when the
// completion still begins with that opening clause. A later command, mute,
// stop or mismatched replacement invalidates the stale opening.
pub(super) fn generation(
    opening: &mut Option<(u64, u64, u64, String)>,
    delivery: Delivery,
    text: &str,
    epoch: &AtomicU64,
) -> Option<(u64, Delivery)> {
    if let Delivery::Finish(job, run) = delivery
        && let Some((id, attempt, version, clause)) = opening.as_ref()
        && (job, run) == (*id, *attempt)
    {
        let (version, matches) = (*version, text.starts_with(clause.as_str()));
        *opening = None;
        if version != epoch.load(Acquire) {
            return None;
        }
        return if matches {
            Some((version, delivery))
        } else {
            Some((epoch.fetch_add(1, AcqRel) + 1, Delivery::Whole))
        };
    }
    let version = epoch.fetch_add(1, AcqRel) + 1;
    if let Delivery::Opening(job, run) = delivery {
        *opening = Some((job, run, version, text.to_owned()));
    }
    Some((version, delivery))
}

fn enqueue(pending: &mut VecDeque<Speak>, request: Speak) {
    // At most the opening and its own continuation can wait together.
    if pending
        .front()
        .is_none_or(|r| r.id != request.id || !matches!(r.delivery, Delivery::Opening(..)))
    {
        pending.clear();
    }
    pending.truncate(1);
    pending.push_back(request);
}

impl Output {
    pub fn start(
        root: PathBuf,
        levels: Arc<Levels>,
        events: Events,
        initial: usize,
        preload: bool,
    ) -> Self {
        let pending = Arc::new(Mutex::new(VecDeque::<Speak>::with_capacity(2)));
        let (notify, incoming) = mpsc::sync_channel(1);
        let (clips, ready) = mpsc::sync_channel(2);
        let (out, problems) = (levels.clone(), events.clone());
        thread::spawn(move || player(ready, out, problems));
        let queue = pending.clone();
        thread::spawn(move || {
            // Keep fixed first-run prompts playable while heavier assets load.
            let dir = root.join("kokoro");
            let path = dir.clone();
            let mut warming = preload.then(|| {
                thread::spawn(move || -> Result<Synth> {
                    let mut synth = Synth::new(&path, initial)?;
                    // Warm Accelerate/Rayon kernels and neural G2P before the first turn.
                    let _ = synth.render("Hi.", initial, 100);
                    Ok(synth)
                })
            });
            let mut engine: Option<Synth> = None;
            let mut load_error: Option<String> = None;
            let mut opening_cue: Option<(u64, u64, String)> = None;
            while incoming.recv().is_ok() {
                loop {
                    let Some(Speak {
                        lifetime,
                        delivery,
                        index,
                        id,
                        text,
                        volume,
                        speed,
                    }) = queue.lock().unwrap_or_else(|e| e.into_inner()).pop_front()
                    else {
                        break;
                    };
                    let cancelled = || id != levels.output_epoch.load(Acquire);
                    if cancelled() || volume == 0 {
                        continue;
                    }
                    let deliver = |audio| -> Result<()> {
                        if !cancelled() {
                            clips
                                .send(Clip {
                                    id,
                                    volume,
                                    audio,
                                    lifetime: lifetime.clone(),
                                })
                                .map_err(|_| "Audio output stopped")?;
                        }
                        Ok(())
                    };
                    let mut generate = || -> Result<()> {
                        if let Some(audio) = speaker::cue(&root, index, speed, &text) {
                            if let Delivery::Opening(job, run) = delivery {
                                opening_cue = Some((job, run, text.clone()));
                                if let Some(synth) = engine.as_mut() {
                                    synth.note_opening(job, run, &text);
                                }
                            } else {
                                opening_cue = None;
                            }
                            return deliver(audio);
                        }
                        if engine.is_none() {
                            if let Some(err) = load_error.as_deref() {
                                return Err(err.into());
                            }
                            let loaded = if let Some(task) = warming.take() {
                                task.join()
                                    .map_err(|_| "Voice model loader stopped".into())
                                    .and_then(|r| r)
                            } else {
                                Synth::new(&dir, index)
                            };
                            match loaded {
                                Ok(s) => engine = Some(s),
                                Err(e) => {
                                    let msg = e.to_string();
                                    load_error = Some(msg.clone());
                                    return Err(msg.into());
                                }
                            }
                        }
                        let synth = engine.as_mut().ok_or("Local speech is unavailable")?;
                        if let Some((job, run, cue_text)) = opening_cue.take() {
                            synth.note_opening(job, run, &cue_text);
                        }
                        synth.speak_part(delivery, &text, index, speed, cancelled, deliver)
                    };
                    if let Err(e) = generate()
                        && !cancelled()
                    {
                        let _ =
                            events.send(Event::Problem(format!("Could not speak locally. {e}")));
                    }
                }
            }
        });
        Self {
            pending,
            notify,
            lifetime: Arc::new(()),
        }
    }
    // A request owns this marker from enqueue to the end of playback.
    // Hold it through Kokoro inference and silent gaps between audio clips.
    pub(super) fn busy(&self) -> bool {
        Arc::strong_count(&self.lifetime) > 1
    }

    pub fn push(&self, request: Speak) {
        enqueue(
            &mut self.pending.lock().unwrap_or_else(|e| e.into_inner()),
            request,
        );
        // A queued signal already causes the newest request to be taken.
        let _ = self.notify.try_send(());
    }
}

fn player(rx: Receiver<Clip>, levels: Arc<Levels>, events: Events) {
    let mut tail = None::<Instant>;
    loop {
        let clip = if let Some(end) = tail {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(clip) => clip,
                Err(RecvTimeoutError::Timeout) => {
                    levels.playing.store(0, Release);
                    tail = None;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else if let Ok(clip) = rx.recv() {
            clip
        } else {
            break;
        };
        if clip.id != levels.output_epoch.load(Acquire) {
            continue;
        }
        let result = play(clip, &levels);
        levels.speaking.store(false, Release);
        levels.output.store(0, Release);
        tail = Some(Instant::now() + Duration::from_millis(120));
        if let Err(e) = result {
            let _ = events.send(Event::Problem(e.to_string()));
        }
    }
    levels.playing.store(0, Release);
}

fn play(
    Clip {
        lifetime: _lifetime,
        id,
        volume,
        mut audio,
    }: Clip,
    levels: &Levels,
) -> Result<()> {
    if volume != 100 {
        for sample in &mut audio.samples {
            *sample = (*sample as i32 * i32::from(volume) / 100) as i16;
        }
    }
    let rate = audio.sample_rate as usize;
    let mut bytes = Vec::with_capacity(64 + audio.samples.len() * 2);
    flite_rs::write_wav(&audio, &mut bytes)?;
    let length = Duration::from_secs_f64(audio.samples.len() as f64 / rate as f64);
    let reference = super::echo::Reference::prepare(&audio);
    if id != levels.output_epoch.load(Acquire) {
        return Ok(());
    }
    levels.playing.store(id, Release);
    let _playing = levels.reference.start(reference);
    levels.speaking.store(true, Release);
    audio::play(&bytes, length, |offset| {
        if id != levels.output_epoch.load(Acquire) {
            return false;
        }
        let pos = (offset.as_secs_f32() * rate as f32) as usize;
        let peak = audio
            .samples
            .get(pos..)
            .unwrap_or_default()
            .iter()
            .take(rate / 45)
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0);
        levels
            .output
            .store((peak as f32 / 32768.).to_bits(), Release);
        true
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completion_shares_an_epoch_but_never_restarts_stopped_audio() {
        let mut opening = None;
        let epoch = AtomicU64::new(0);
        let mut next = |part| generation(&mut opening, part, "", &epoch).map(|(id, _)| id);
        assert_eq!(next(Delivery::Opening(2, 1)), Some(1));
        assert_eq!(next(Delivery::Finish(2, 1)), Some(1));
        assert_eq!(next(Delivery::Opening(3, 1)), Some(2));
        epoch.fetch_add(1, AcqRel);
        assert_eq!(next(Delivery::Finish(3, 1)), None);
        assert_eq!(next(Delivery::Opening(4, 1)), Some(4));
        assert_eq!(next(Delivery::Whole), Some(5));
        assert_eq!(next(Delivery::Finish(4, 1)), None);
        assert_eq!(next(Delivery::Finish(5, 1)), Some(6));
    }

    #[test]
    fn mismatched_finish_starts_a_new_whole_delivery() {
        let mut opening = None;
        let epoch = AtomicU64::new(0);
        assert_eq!(
            generation(&mut opening, Delivery::Opening(2, 1), "First clause.", &epoch),
            Some((1, Delivery::Opening(2, 1)))
        );
        assert_eq!(
            generation(
                &mut opening,
                Delivery::Finish(2, 1),
                "Unrelated replacement answer.",
                &epoch
            ),
            Some((2, Delivery::Whole))
        );
        assert!(opening.is_none());
        assert_eq!(
            generation(&mut opening, Delivery::Opening(3, 1), "Same start.", &epoch),
            Some((3, Delivery::Opening(3, 1)))
        );
        assert_eq!(
            generation(
                &mut opening,
                Delivery::Finish(3, 1),
                "Same start. And the rest.",
                &epoch
            ),
            Some((3, Delivery::Finish(3, 1)))
        );
    }

    #[test]
    fn immediate_completion_cannot_evict_a_matching_opening() {
        let mut q = VecDeque::new();
        let request = |id, delivery| Speak {
            lifetime: Arc::new(()),
            index: 0,
            id,
            delivery,
            text: String::new(),
            speed: 100,
            volume: 50,
        };
        let first = Delivery::Opening(5, 1);
        let rest = Delivery::Finish(5, 1);
        enqueue(&mut q, request(10, first));
        enqueue(&mut q, request(10, rest));
        assert_eq!(q.len(), 2);
        assert_eq!(q[0].delivery, first);
        assert_eq!(q[1].delivery, rest);
        enqueue(&mut q, request(11, Delivery::Whole));
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id, 11);
    }

    #[test]
    fn occupied_during_synthesis_backpressure_and_silent_gaps() {
        let (notify, _rx) = mpsc::sync_channel(1);
        let output = Output {
            pending: Arc::default(),
            notify,
            lifetime: Arc::new(()),
        };
        assert!(!output.busy());
        output.push(Speak {
            lifetime: output.lifetime.clone(),
            delivery: Delivery::Whole,
            index: 0,
            speed: 100,
            text: "A test".into(),
            id: 1,
            volume: 100,
        });
        assert!(output.busy());
        let synthesizing = output.pending.lock().unwrap().pop_front().unwrap();
        let first = synthesizing.lifetime.clone();
        let second = synthesizing.lifetime.clone();
        drop(synthesizing);
        drop(first);
        assert!(output.busy());
        drop(second);
        assert!(!output.busy());
    }

    #[test]
    fn stale_pcm_never_opens_output() {
        let levels = Levels::default();
        play(
            Clip {
                lifetime: Arc::new(()),
                id: 1,
                volume: 100,
                audio: Audio {
                    sample_rate: 24000,
                    samples: vec![0; 24000],
                },
            },
            &levels,
        )
        .unwrap();
        assert!(levels.playing.load(Acquire) == 0 && !levels.speaking.load(Acquire));
    }
}
