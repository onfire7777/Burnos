//! Passive checks on the voice worker. Adapted from the isolated Silero
//! quality observer. Keep session warnings, never change PCM or endpointing.
use std::time::{Duration, Instant};

const STEP: usize = 512; // 32 ms at 16 kHz

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Warnings {
    pub noise: bool,
    pub clipped: bool,
}

impl Warnings {
    pub fn advice(self) -> Option<&'static str> {
        match (self.noise, self.clipped) {
            (false, false) => None,
            (true, false) => Some("High background noise. Try a quieter spot."),
            (false, true) => Some("Input clipped. Try lower microphone gain."),
            (true, true) => Some("Noise and clipping. Try lower input gain."),
        }
    }
}

#[derive(Default)]
struct Step {
    used: usize,
    power: f64,
    clipped: usize,
    speech: bool,
    playback: bool,
}

#[derive(Default)]
pub(super) struct Quality {
    last: Option<Instant>,
    partial: Step,
    playback_tail: u8,
    clipped: u32,
    idle: [f32; 25],
    len: usize,
    next: usize,
    floor: Option<f32>,
    loud: u8,
    pending: Warnings,
}

impl Quality {
    pub fn take(&mut self) -> Warnings {
        std::mem::take(&mut self.pending)
    }

    pub fn observe(&mut self, when: Instant, mut samples: &[f32], speech: bool, playback: bool) {
        if self.last.is_some_and(|last| {
            when.checked_duration_since(last)
                .is_none_or(|gap| gap > Duration::from_millis(120))
        }) {
            *self = Self::default();
        }
        self.last = Some(when);
        while !samples.is_empty() {
            let s = &mut self.partial;
            let (chunk, rest) = samples.split_at(samples.len().min(STEP - s.used));
            samples = rest;
            // Any speech or playback in a partial frame excludes the entire
            // frame from floor calibration, including across callback boundaries.
            s.speech |= speech;
            s.playback |= playback;
            for &sample in chunk {
                if !sample.is_finite() {
                    *self = Self::default();
                    return;
                }
                s.clipped += usize::from(sample.abs() >= 0.99);
                let x = f64::from(sample.clamp(-1., 1.));
                s.power += x * x;
            }
            s.used += chunk.len();
            if s.used == STEP {
                let step = std::mem::take(s);
                self.finish(step);
            }
        }
    }

    fn finish(&mut self, s: Step) {
        if s.playback {
            self.playback_tail = 5;
            return;
        }
        if self.playback_tail > 0 {
            self.playback_tail -= 1;
            return;
        }
        // Six consecutive clipped steps, or eight in the last 1.024 s.
        self.clipped = (self.clipped << 1) | u32::from(s.clipped >= 4);
        if self.clipped & 0x3f == 0x3f || self.clipped.count_ones() >= 8 {
            self.pending.clipped = true;
            self.clipped = 0;
        }
        if s.speech {
            return;
        }
        self.idle[self.next] = ((s.power / STEP as f64).sqrt() as f32).min(0.5);
        self.next = (self.next + 1) % self.idle.len();
        self.len = (self.len + 1).min(self.idle.len());
        if self.len < 12 {
            return;
        }
        // The 40th percentile resists occasional clicks and short spikes.
        let mut window = self.idle;
        let (_, level, _) =
            window[..self.len].select_nth_unstable_by(self.len * 2 / 5, f32::total_cmp);
        let floor = self.floor.map_or(*level, |f| {
            let alpha = if *level > f { 0.15 } else { 0.25 };
            f + (*level - f) * alpha
        });
        self.floor = Some(floor);
        self.loud = if floor >= 0.025 { self.loud + 1 } else { 0 };
        if self.loud == 16 {
            self.pending.noise = true;
            self.loud = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uneven_frames_and_spikes_do_not_change_samples_or_cause_false_warnings() {
        let t = Instant::now();
        let mut meter = Quality::default();
        let mut pcm = vec![0.002; STEP * 70];
        pcm[STEP * 3..STEP * 4].fill(1.);
        let before = pcm.clone();
        for part in pcm.chunks(179) {
            meter.observe(t, part, false, false);
        }
        assert_eq!(pcm, before);
        assert_eq!(meter.take(), Warnings::default());
        for part in vec![0.04; STEP * 70].chunks(320) {
            meter.observe(t, part, false, false);
        }
        meter.observe(t, &[1.; STEP * 6], true, false);
        assert_eq!(
            meter.take(),
            Warnings {
                noise: true,
                clipped: true
            }
        );
        assert_eq!(meter.take(), Warnings::default());
    }

    #[test]
    fn calibration_ignores_speech_playback_and_partly_overlapping_steps() {
        let mut meter = Quality::default();
        let t = Instant::now();
        for _ in 0..44 {
            meter.observe(t, &[0.08; 319], false, false);
            meter.observe(t, &[0.08; 193], true, false);
            meter.observe(t, &[1.; 192], false, true);
            meter.observe(t, &[1.; 320], false, false);
            meter.observe(t, &[1.; STEP * 5], false, false);
        }
        assert_eq!(meter.len, 0);
        assert_eq!(meter.take(), Warnings::default());
    }

    #[test]
    fn audio_gaps_and_invalid_values_cannot_join_separate_bursts() {
        let now = Instant::now();
        for invalid in [false, true] {
            let mut meter = Quality::default();
            meter.observe(now, &[1.; STEP * 5], true, false);
            if invalid {
                meter.observe(now, &[f32::NAN], false, false);
            }
            let end = if invalid {
                now
            } else {
                now + Duration::from_millis(125)
            };
            meter.observe(end, &[1.; STEP * 4], true, false);
            assert_eq!(meter.take(), Warnings::default());
        }
    }
}
