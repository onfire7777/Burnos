//! Session-only voice diagnostics. The callback never locks this meter.
//! Only counters, input warnings and the latest durations reach the orb.
use super::input_quality::Warnings;
use crate::harness::{Card, Reply, View};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub(crate) struct Health(Arc<Mutex<Report>>);

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Report {
    pub(crate) no_name: u32,
    pub(crate) elsewhere: u32,
    pub(crate) blank: u32,
    pub(crate) lost: u32,
    pub(crate) warnings: Warnings,
    pub(crate) latest: Option<Latency>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Latency {
    pub(crate) total: Duration,
    pub(crate) endpoint: Duration,
    pub(crate) queue: Duration,
    pub(crate) recognition: Duration,
    pub(crate) routing: Duration,
    pub(crate) handoff: Duration,
    pub(crate) reused: bool,
}

pub(super) struct Timing {
    pub end: Instant,
    pub sealed: Instant,
    pub start: Instant,
    pub recognized: Instant,
    pub routed: Instant,
    pub reused: bool,
}

#[derive(Clone, Copy)]
pub(super) enum Miss {
    Name,
    Elsewhere,
    Blank,
    Lost,
}

pub(crate) fn requested(line: &str) -> bool {
    matches!(
        crate::commands::polite(line),
        "show voice diagnostics"
            | "voice diagnostics"
            | "check voice diagnostics"
            | "show voice timing"
            | "check my microphone"
            | "check my mic"
            | "check microphone quality"
            | "clear voice diagnostics"
            | "reset voice diagnostics"
    )
}

impl Health {
    pub(super) fn observed(&self, warning: Warnings) {
        let mut report = self.0.lock().unwrap_or_else(|e| e.into_inner());
        report.warnings.noise |= warning.noise;
        report.warnings.clipped |= warning.clipped;
    }

    pub(super) fn missed(&self, reason: Miss) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let count = match reason {
            Miss::Name => &mut s.no_name,
            Miss::Elsewhere => &mut s.elsewhere,
            Miss::Blank => &mut s.blank,
            Miss::Lost => &mut s.lost,
        };
        *count = count.saturating_add(1);
    }

    pub(super) fn delivered(&self, t: Timing, now: Instant) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).latest = Some(Latency {
            total: now.saturating_duration_since(t.end),
            endpoint: t.sealed.saturating_duration_since(t.end),
            queue: t.start.saturating_duration_since(t.sealed),
            recognition: t.recognized.saturating_duration_since(t.start),
            routing: t.routed.saturating_duration_since(t.recognized),
            handoff: now.saturating_duration_since(t.routed),
            reused: t.reused,
        });
    }

    pub(crate) fn reply(&self, line: &str, name_required: bool) -> Option<Reply> {
        if !requested(line) {
            return None;
        }
        let request = crate::commands::polite(line);
        if matches!(
            request,
            "clear voice diagnostics" | "reset voice diagnostics"
        ) {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Report::default();
            return Some(Reply::new(Card::Voice, "Voice diagnostics cleared."));
        }
        let data = *self.0.lock().unwrap_or_else(|e| e.into_inner());
        let gate = if name_required {
            "Name required"
        } else {
            "Name optional"
        };
        let summary = format!(
            "{gate} · This session\nSkipped without name {} · Other addressee {}\nNo words {} · Audio errors {}",
            data.no_name, data.elsewhere, data.blank, data.lost
        );
        let (details, mut speech) = if let Some(t) = data.latest {
            let total = t.total.as_millis();
            let mode = if t.reused { "preview" } else { "full" };
            (
                format!(
                    "Last input to orb {total} ms\nEnd of speech {} · Queue {}\nRecognition {} ({mode}) · Routing {} · Delivery {} ms",
                    t.endpoint.as_millis(),
                    t.queue.as_millis(),
                    t.recognition.as_millis(),
                    t.routing.as_millis(),
                    t.handoff.as_millis()
                ),
                format!("Your last request reached the orb in {total} milliseconds."),
            )
        } else {
            (
                "No previous voice timing.".into(),
                "I don't have a previous voice timing yet.".into(),
            )
        };
        if data.lost > 0 {
            speech.push_str(" There were audio errors this session.");
        }
        if data.blank > 0 {
            speech.push_str(" Some audio had no clear words.");
        }
        if name_required && data.no_name > 0 {
            speech.push_str(&format!(" I skipped {} without my name.", data.no_name));
        }
        if data.elsewhere > 0 {
            speech.push_str(" I skipped speech addressed elsewhere.");
        }
        let mut r = Reply::new(Card::Voice, format!("{summary}\n{details}"));
        if let Some(advice) = data.warnings.advice() {
            r.text.push('\n');
            r.text.push_str(advice);
            speech.push(' ');
            speech.push_str(advice);
        }
        r.view = View::VoiceReport {
            report: data,
            name_required,
        };
        r.spoken = speech;
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reports_session_warnings_without_claiming_they_caused_a_skip() {
        let health = Health::default();
        health.observed(Warnings {
            noise: true,
            clipped: false,
        });
        health.observed(Warnings {
            noise: false,
            clipped: true,
        });
        let r = health.reply("check my mic", false).unwrap();
        assert!(r.spoken.contains("Noise and clipping"));
        assert!(r.text.contains("Audio errors 0"));
        health.reply("clear voice diagnostics", false).unwrap();
        assert!(
            !health
                .reply("check my microphone", false)
                .unwrap()
                .spoken
                .contains("clipping")
        );
    }

    #[test]
    fn show_reports_only_the_previous_turn_and_clears_session_counts() {
        let stats = Health::default();
        let audio = stats.clone();
        assert!(stats.reply("what is my microphone called", false).is_none());
        assert!(
            stats
                .reply("voice diagnostics", false)
                .unwrap()
                .text
                .contains("No previous")
        );
        let end = Instant::now();
        let at = |ms| end + Duration::from_millis(ms);
        audio.delivered(
            Timing {
                end,
                sealed: at(704),
                start: at(723),
                recognized: at(767),
                routed: at(786),
                reused: false,
            },
            at(801),
        );
        for cause in [
            Miss::Name,
            Miss::Name,
            Miss::Blank,
            Miss::Elsewhere,
            Miss::Lost,
        ] {
            audio.missed(cause);
        }
        let r = stats.reply("show voice diagnostics", true).unwrap();
        for detail in [
            "Name required",
            "without name 2",
            "Other addressee 1",
            "No words 1",
            "Audio errors 1",
            "801 ms",
            "704",
            "Queue 19",
            "Recognition 44 (full)",
            "Routing 19",
            "Delivery 15",
        ] {
            assert!(r.text.contains(detail), "{r:?}");
        }
        assert!(r.spoken.contains("801 milliseconds"));
        assert!(matches!(
            r.view,
            View::VoiceReport {
                name_required: true,
                ..
            }
        ));
        assert_eq!(
            stats.reply("clear voice diagnostics", true).unwrap().card,
            Card::Voice
        );
        let r = audio.reply("voice diagnostics", false).unwrap();
        assert!(r.text.contains("No previous") && r.text.contains("Audio errors 0"));
    }
}
