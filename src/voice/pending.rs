//! Keep the foreground occupied from the last VAD frame through delivery to
//! the app. A discarded turn drops its ticket on every path, including stale
//! epochs, a closed channel and a transcript filtered by the wake policy.
use super::{
    Event, Levels,
    health::{Miss, Timing},
};
use std::sync::{
    Arc,
    atomic::Ordering::{AcqRel, Acquire},
    mpsc::{self, Receiver, Sender},
};

pub(super) struct Pending {
    levels: Arc<Levels>,
    epoch: u64,
    pub(super) timing: Option<Timing>,
}

impl Pending {
    pub(super) fn new(levels: &Arc<Levels>, epoch: u64) -> Self {
        levels.pending.fetch_add(1, AcqRel);
        Self {
            levels: levels.clone(),
            epoch,
            timing: None,
        }
    }
}
impl Levels {
    pub(super) fn decoding(&self) -> bool {
        self.pending.load(Acquire) != 0
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.levels.pending.fetch_sub(1, AcqRel);
    }
}

struct Delivery {
    event: Event,
    turn: Option<Pending>,
}

#[derive(Clone)]
pub(super) struct Events(Sender<Delivery>);
pub(super) struct Inbox(Receiver<Delivery>);

pub(super) fn channel() -> (Events, Inbox) {
    let (tx, rx) = mpsc::channel();
    (Events(tx), Inbox(rx))
}
impl Events {
    pub(super) fn send(&self, event: Event) -> Result<(), ()> {
        self.0.send(Delivery { event, turn: None }).map_err(|_| ())
    }
    pub(super) fn deliver(&self, event: Event, turn: Pending) -> Result<(), ()> {
        self.0
            .send(Delivery {
                event,
                turn: Some(turn),
            })
            .map_err(|_| ())
    }
}
impl Inbox {
    pub(super) fn poll(&self, levels: &Levels) -> Option<Event> {
        loop {
            let Delivery { event, turn } = self.0.try_recv().ok()?;
            if let Event::Ready(id) | Event::StreamClosed(id, _) = &event
                && *id != levels.input_id.load(Acquire)
            {
                continue;
            }
            if matches!(event, Event::StreamClosed(..)) {
                levels.health.missed(Miss::Lost);
            }
            if let Some(mut ticket) = turn {
                if ticket.epoch != levels.epoch.load(Acquire) {
                    continue;
                }
                if let Some(sample) = ticket.timing.take() {
                    levels.health.delivered(sample, std::time::Instant::now());
                } else if matches!(event, Event::AudioDrop) {
                    levels.health.missed(Miss::Lost);
                }
            }
            return Some(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::Interruption;
    use std::sync::atomic::Ordering::Release;

    #[test]
    fn queued_stop_holds_the_foreground_until_the_app_receives_it() {
        let levels = Arc::new(Levels::default());
        let (tx, rx) = channel();
        let (queue, decode) = mpsc::sync_channel(1);
        levels.listening.store(true, Release);
        let pending = Pending::new(&levels, 0);
        levels.listening.store(false, Release);
        queue.try_send(pending).unwrap();
        assert!(levels.decoding()); // behind speculative recognition
        let turn = decode.recv().unwrap();
        assert!(levels.decoding()); // including routing
        tx.send(Event::Ready(0)).unwrap();
        tx.deliver(
            Event::Interrupted {
                epoch: 0,
                action: Interruption::Stop,
            },
            turn,
        )
        .unwrap();
        assert!(levels.decoding()); // sent but still behind a different event
        assert!(matches!(rx.poll(&levels), Some(Event::Ready(0))));
        assert!(levels.decoding());
        assert!(matches!(
            rx.poll(&levels),
            Some(Event::Interrupted {
                action: Interruption::Stop,
                ..
            })
        ));
        assert!(!levels.decoding());
    }

    #[test]
    fn discard_never_releases_a_newer_turn_or_delivers_old_audio_loss() {
        let levels = Arc::new(Levels::default());
        let (tx, rx) = channel();
        let old = Pending::new(&levels, 0);
        levels.epoch.store(1, Release);
        let new = Pending::new(&levels, 1);
        tx.deliver(Event::AudioDrop, old).unwrap();
        assert!(rx.poll(&levels).is_none());
        assert!(levels.decoding());
        let summary = || {
            levels
                .health
                .reply("show voice timing", false)
                .unwrap()
                .text
        };
        assert!(summary().contains("Audio errors 0"));
        tx.deliver(Event::AudioDrop, Pending::new(&levels, 1))
            .unwrap();
        assert!(matches!(rx.poll(&levels), Some(Event::AudioDrop)));
        assert!(summary().contains("Audio errors 1"));
        drop(new); // filtered by wake policy
        assert!(!levels.decoding());
    }

    #[test]
    fn dropped_events_and_shutdown_release_all_tickets() {
        let levels = Arc::new(Levels::default());
        let (tx, rx) = channel();
        tx.deliver(Event::AudioDrop, Pending::new(&levels, 0))
            .unwrap();
        let second = Pending::new(&levels, 0);
        drop(rx);
        assert!(levels.decoding());
        assert!(tx.deliver(Event::AudioDrop, second).is_err());
        assert!(!levels.decoding());
    }
}
