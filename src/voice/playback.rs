//! Latest-request mailbox feeding synthesis and a bounded output queue.
//! Dropping a generation interrupts both ongoing inference and audible speech.
use super::{Event, Levels, Speak};
use crate::{
    Result,
    platform::audio,
    speaker::{self, Synth},
};
use flite_rs::Audio;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::Ordering::{Acquire, Release},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    },
    thread,
    time::{Duration, Instant},
};

pub(super) struct Output {
    pending: Arc<Mutex<Option<Speak>>>,
    notify: SyncSender<()>,
}

struct Clip {
    id: u64,
    volume: u8,
    audio: Audio,
}

impl Output {
    pub fn start(
        root: PathBuf,
        levels: Arc<Levels>,
        events: Sender<Event>,
        initial: usize,
        preload: bool,
    ) -> Self {
        let pending = Arc::new(Mutex::new(None::<Speak>));
        let (notify, incoming) = mpsc::sync_channel(1);
        let (clips, ready) = mpsc::sync_channel(2);
        let (out, problems) = (levels.clone(), events.clone());
        thread::spawn(move || player(ready, out, problems));
        let queue = pending.clone();
        thread::spawn(move || {
            // Keep fixed first-run prompts playable while heavier assets load.
            let dir = root.join("kokoro");
            let path = dir.clone();
            let mut warming = preload.then(|| thread::spawn(move || Synth::new(&path, initial)));
            let mut engine = None;
            while incoming.recv().is_ok() {
                let Some(Speak {
                    index,
                    id,
                    text,
                    volume,
                    speed,
                }) = queue.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    continue;
                };
                let cancelled = || id != levels.output_epoch.load(Acquire);
                if cancelled() || volume == 0 {
                    continue;
                }
                let deliver = |audio| -> Result<()> {
                    if !cancelled() {
                        clips
                            .send(Clip { id, volume, audio })
                            .map_err(|_| "Audio output stopped")?;
                    }
                    Ok(())
                };
                let mut generate = || -> Result<()> {
                    if let Some(audio) = speaker::cue(&root, index, speed, &text) {
                        return deliver(audio);
                    }
                    if engine.is_none() {
                        engine = Some(if let Some(task) = warming.take() {
                            task.join().map_err(|_| "Voice model loader stopped")??
                        } else {
                            Synth::new(&dir, index)?
                        });
                    }
                    let synth = engine.as_mut().ok_or("Local speech is unavailable")?;
                    synth.speak(&text, index, speed, cancelled, deliver)
                };
                if let Err(e) = generate()
                    && !cancelled()
                {
                    let _ = events.send(Event::Problem(format!("Could not speak locally. {e}")));
                }
            }
        });
        Self { pending, notify }
    }

    pub fn push(&self, request: Speak) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(request);
        // A queued signal already causes the newest request to be taken.
        let _ = self.notify.try_send(());
    }
}

fn player(rx: Receiver<Clip>, levels: Arc<Levels>, events: Sender<Event>) {
    let mut tail = None::<Instant>;
    loop {
        let clip = if let Some(end) = tail {
            match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(clip) => clip,
                Err(RecvTimeoutError::Timeout) => {
                    levels.echo.store(false, Release);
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
    levels.echo.store(false, Release);
}

fn play(
    Clip {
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
    if id != levels.output_epoch.load(Acquire) {
        return Ok(());
    }
    levels.echo.store(true, Release);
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
    fn stale_pcm_never_opens_output() {
        let levels = Levels::default();
        play(
            Clip {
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
        assert!(!levels.echo.load(Acquire) && !levels.speaking.load(Acquire));
    }
}
