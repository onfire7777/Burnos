//! Deliver completed local chat turns in order, even if the service was
//! down. The bounded transcript itself owns the retry markers. We never
//! infer consent from the existence of old transcript text.
use super::*;

const RETRY_WINDOW: u64 = 24 * 60 * 60;

#[derive(Default)]
pub(super) struct Delivery {
    pub sending: Option<Observation>,
    failures: u8,
    retry: Option<Instant>,
    missed: bool,
}

impl Delivery {
    pub(super) fn due(&self) -> bool {
        self.retry.is_some_and(|t| t <= Instant::now())
    }
    fn backoff(&mut self) {
        self.sending = None;
        let delay = [2, 5, 15, 45, 120][self.failures.min(4) as usize];
        self.failures = self.failures.saturating_add(1);
        self.retry = Some(Instant::now() + Duration::from_secs(delay));
    }
}

fn allowed(turn: &Dialogue) -> bool {
    turn.reusable() && !crate::store::copied_request(&turn.request, &turn.answer)
}

impl Harness {
    pub(in crate::harness) fn remember_dialogue(&mut self, mut turn: Dialogue, id: u64, run: u64) {
        let p = self.profile();
        if self.memory.connected() && p.memory_on && p.record_turns && allowed(&turn) {
            turn.pending = Some(Observation {
                id,
                run,
                said: now(),
            });
        }
        let evicted = p.history.first().and_then(|d| d.pending);
        let before = p.history.len();
        if turn.hosted.is_none() {
            self.session.before_turn(&self.store.data)
        }
        self.data().remember_turn(turn);
        if self.profile().history.len() == before && evicted.is_some() {
            self.memory.delivery.missed = true;
        }
    }

    pub(in crate::harness) fn abandon_delivery(&mut self) {
        for pending in &self.memory.pending {
            if pending.observation.is_some() {
                pending.cancel.store(true, Ordering::Release);
            }
        }
        for turn in &mut self.data().history {
            turn.pending = None;
        }
        self.memory.delivery = Delivery::default();
    }

    /// One in flight at most. Never wait for startup or a retry in hear().
    pub(in crate::harness) fn deliver_dialogue(&mut self) {
        if !self.memory.connected()
            || !self.profile().memory_on
            || !self.profile().record_turns
            || self.memory.delivery.sending.is_some()
            || self
                .memory
                .delivery
                .retry
                .is_some_and(|t| t > Instant::now())
        {
            return;
        }
        // A new write must never cross a reviewed correction or erasure.
        if self.memory.changing()
            || self.has_pending()
            || self.memory.pending.iter().any(|p| p.observation.is_none())
        {
            self.memory.delivery.retry = Some(Instant::now() + Duration::from_millis(500));
            return;
        }
        self.memory.delivery.retry = None;
        let clock = now();
        let mut dropped = false;
        for turn in &mut self.store.data.history {
            let Some(m) = turn.pending else { continue };
            if !turn.allow_lookup
                || turn.session == 0
                || !allowed(turn)
                || clock.checked_sub(m.said).is_none_or(|s| s > RETRY_WINDOW)
            {
                turn.pending = None;
                dropped = true;
            }
        }
        self.memory.delivery.missed |= dropped;
        let Some((turn, marker)) = self
            .profile()
            .history
            .iter()
            .filter_map(|d| Some((d, d.pending?)))
            .min_by_key(|(_, m)| (m.said, m.id, m.run))
        else {
            return;
        };
        let session = format!("voice-{}", turn.session);
        let op = Op::Observe {
            id: format!("burnos-{session}-{}-{}", marker.id, marker.run),
            session,
            mentioned_at: timestamp(marker.said),
            request: turn.request.clone(),
            answer: turn.answer.clone(),
        };
        self.memory.delivery.sending = Some(marker);
        if self.request_memory(op, None, None).is_err() {
            self.memory.delivery.backoff();
        }
    }

    pub(super) fn delivered(&mut self, marker: Observation, acknowledged: bool) -> Result<()> {
        if self.memory.delivery.sending != Some(marker) {
            return Ok(());
        }
        if !acknowledged {
            self.memory.delivery.backoff();
            return Ok(());
        }
        self.memory.delivery.sending = None;
        self.memory.delivery.failures = 0;
        if let Some(turn) = self
            .data()
            .history
            .iter_mut()
            .find(|d| d.pending == Some(marker))
        {
            turn.pending = None;
            self.store.save()?;
        }
        self.deliver_dialogue();
        Ok(())
    }

    pub(super) fn delivery_status(&self) -> String {
        let n = self
            .profile()
            .history
            .iter()
            .filter(|d| d.pending.is_some())
            .count();
        let mut s = match n {
            0 => String::new(),
            1 => " One chat turn is waiting to save.".into(),
            _ => format!(" {n} chat turns are waiting to save."),
        };
        if self.memory.delivery.missed {
            s.push_str(" An older turn left the retry window.");
        }
        s
    }
}

/// Mnemosyne dates words separately from the time it received them. This
/// path only sees recent, nonnegative Unix seconds screened above.
fn timestamp(seconds: u64) -> String {
    let mut days = seconds / 86_400;
    let mut year: u64 = 1970;
    let leap = |y: u64| y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
    loop {
        let n = 365 + u64::from(leap(year));
        if days < n {
            break;
        }
        days -= n;
        year += 1;
    }
    let mut month = 1;
    for n in [
        31,
        28 + u64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ] {
        if days < n {
            break;
        }
        days -= n;
        month += 1;
    }
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        days + 1,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_is_limited_to_recent_consented_turns() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("model"),
            None,
            crate::desktop::Desktop::new(crate::desktop::Detached, true),
        )?;
        h.attach_memory(dir.join("absent"));
        let talk = |s: &str| Dialogue {
            request: s.into(),
            answer: "Ok.".into(),
            ..Default::default()
        };
        h.remember_dialogue(talk("My boat is orange."), 1, 1);
        h.remember_dialogue(talk("my password is a fake"), 2, 1);
        assert!(h.profile().history[0].pending.is_some());
        assert!(h.profile().history[1].pending.is_none());
        h.data().history[0].pending.as_mut().unwrap().said = now() - RETRY_WINDOW - 1;
        h.deliver_dialogue();
        assert!(h.profile().history[0].pending.is_none());
        assert!(!h.busy());
        h.remember_dialogue(talk("My violin is brown."), 3, 1);
        h.hear("Only remember what I ask");
        h.remember_dialogue(talk("My bag is pink."), 4, 1);
        h.hear("Remember conversations");
        assert!(h.profile().history.iter().all(|t| t.pending.is_none()));
        h.remember_dialogue(talk("My bicycle is red."), 5, 1);
        assert!(h.profile().history.last().unwrap().pending.is_some());
        h.hear("Pause memory");
        assert!(h.profile().history.iter().all(|t| t.pending.is_none()));
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn privacy_is_checked_before_review_recap_and_retry_after_restart() -> Result<()> {
        let dir = crate::store::fixture();
        let reopen = || {
            Harness::open(
                &dir,
                dir.join("unused"),
                None,
                crate::desktop::Desktop::new(crate::desktop::Detached, true),
            )
        };
        let mut h = reopen()?;
        let private = "redis://demo:sample@local.invalid";
        for question in [
            "Repeat exactly",
            "Remember that the example is",
            "Start an agent to inspect",
        ] {
            let reply = h.hear(&format!("{question} {private}"));
            assert_eq!(reply.card, Card::Credential);
            assert!(!reply.text.contains(private) && !reply.spoken.contains(private));
        }
        assert!(h.profile().history.is_empty() && h.profile().jobs.is_empty() && !h.has_pending());
        // A historical build marked an exchange for delivery. Put the
        // credential past the prompt truncation point on the answer side.
        let safe = "Our goal is to finish the lighthouse before winter.";
        h.data().remember_turn(Dialogue {
            request: safe.into(),
            answer: "Got it.".into(),
            ..Default::default()
        });
        h.data().remember_turn(Dialogue {
            request: "Our goal is to finish the private windmill first.".into(),
            answer: format!("{} {private}", "fixture ".repeat(80)),
            pending: Some(Observation {
                id: 3,
                run: 2,
                said: now(),
            }),
            ..Default::default()
        });
        h.store.save()?;
        drop(h);
        let mut h = reopen()?;
        assert_eq!(h.profile().history.len(), 2);
        assert!(h.profile().history[1].pending.is_some());
        let used = h.profile().recent_chat();
        assert_eq!(used.len(), 1);
        assert_eq!(used[0].request, safe);
        h.attach_memory(dir.join("absent"));
        h.deliver_dialogue();
        assert!(h.profile().history[1].pending.is_none());
        assert!(h.memory.delivery.sending.is_none());
        assert!(h.memory.delivery.missed);
        for command in [
            "show history",
            "show chats",
            "what did you just say",
            "resume conversation one",
        ] {
            let reply = h.hear(command);
            assert!(
                !reply.text.contains(private) && !reply.spoken.contains(private),
                "{command}"
            );
            assert!(!reply.text.contains("private windmill"), "{command}");
        }
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn dates_the_utterance_in_utc() {
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(timestamp(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(timestamp(4_107_542_400), "2100-03-01T00:00:00Z");
    }
}
