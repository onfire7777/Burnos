//! A single conversation's prefix, distinct from the immutable instruction
//! caches. The harness owns the only strong reference. Work in flight cannot
//! repopulate this slot after a reset, model change, mute or erasure.
use super::{
    BLOCK, Prefix,
    reformed::refill_watch::{RefillGate, RefillWatch},
};
use crate::store::{Dialogue, Profile};
use frink_inference::core::cache::KvCache;
use std::sync::{Arc, Mutex, Weak};

const MAX_TOKENS: usize = 1024;
const MAX_ROWS_BYTES: usize = 192 * 1024 * 1024;
struct Saved {
    decoder: Weak<()>,
    data: Prefix,
}

#[derive(Default)]
pub(crate) struct Window {
    cached: Arc<Mutex<Option<Saved>>>,
    state: Arc<Mutex<State>>,
    focus: String,
    // Only brief user statements from this live local conversation can
    // outlive a transcript rollover. Never persist or submit these to memory.
    carry: Vec<Dialogue>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub tokens: usize,
    pub reserved: usize,
    pub capacity: usize,
    pub recent: usize,
    pub excerpts: usize,
    pub reused: usize,
    pub reduced: usize,
    pub paused: bool,
}
#[derive(Default)]
struct State {
    usage: Option<Usage>,
    watch: RefillWatch,
    /// The exact quoted statements from the last completed local prompt.
    excerpts: Vec<String>,
    conversation: u64,
}
pub(crate) struct Lease {
    cached: Weak<Mutex<Option<Saved>>>,
    state: Weak<Mutex<State>>,
    conversation: u64,
    pub(super) earlier: Vec<Dialogue>,
    pub(super) focus: String,
    pub(super) goal: String,
    pub(super) target: usize,
}

impl Window {
    pub fn lease(&self) -> Lease {
        Lease {
            cached: Arc::downgrade(&self.cached),
            state: Arc::downgrade(&self.state),
            conversation: 0,
            earlier: vec![],
            focus: self.focus.clone(),
            goal: String::new(),
            target: 2048,
        }
    }
    pub fn for_chat(&self, p: &Profile, goal: &str) -> Lease {
        let mut lease = self.lease();
        lease.conversation = p.conversation;
        lease.target = match p.context_turns {
            0..=3 => 1024,
            4..=16 => 2048,
            _ => 4096,
        };
        lease.earlier = self.earlier(p);
        lease.goal = goal.to_string();
        lease
    }
    fn earlier(&self, p: &Profile) -> Vec<Dialogue> {
        let mut earlier = Vec::new();
        if p.context_turns > 4 {
            earlier.extend(
                self.carry
                    .iter()
                    .filter(|d| d.session == p.conversation)
                    .cloned(),
            )
        }
        earlier.extend(p.earlier_chat());
        earlier
    }
    pub fn recap(&self, p: &Profile) -> Vec<String> {
        if let Ok(state) = self.state.lock()
            && state.conversation == p.conversation
            && !state.excerpts.is_empty()
        {
            return state.excerpts.iter().rev().cloned().collect();
        }
        let earlier = self.earlier(p);
        let mut lines = super::pressure::recap(earlier.iter(), "", &self.focus);
        lines.reverse();
        lines
    }

    pub fn before_turn(&mut self, p: &Profile) {
        if p.context_turns <= 4 || p.active_chat().len() != p.context_turns || p.chat_start != 0 {
            return;
        }
        let Some(first) = p.active_chat().first() else {
            return;
        };
        if first.hosted.is_some()
            || first.superseded
            || !first.source_ids.is_empty()
            || !crate::store::mirror::usable(first, &[])
            || first.session != p.conversation
        {
            return;
        }
        let Some(text) = super::pressure::recap(std::iter::once(first), "", "").pop() else {
            return;
        };
        if self.carry.iter().any(|d| d.request == text) {
            return;
        }
        // Keep the first statement and up to four recent statements. When
        // explicitly focused, prefer replacing a line outside that topic.
        if self.carry.len() >= 5 {
            let index = self
                .carry
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, d)| {
                    self.focus.is_empty() || !crate::memory::contains_topic(&self.focus, &d.request)
                })
                .map_or(1, |(i, _)| i);
            self.carry.remove(index);
        }
        self.carry.push(Dialogue {
            request: text,
            session: first.session,
            ..Default::default()
        });
    }
    pub fn usage(&self) -> Option<Usage> {
        self.state.lock().ok()?.usage
    }
    pub fn compact(&mut self, focus: &str) {
        let carry = std::mem::take(&mut self.carry);
        self.clear();
        self.carry = carry;
        self.focus = focus.to_owned();
    }
    pub fn focus(&self) -> &str {
        &self.focus
    }
    pub fn clear(&mut self) {
        if let Ok(mut old) = self.state.lock() {
            old.watch.reset()
        }
        *self = Self::default();
    }
}
impl Lease {
    pub(super) fn should_compact(&self, used: usize, threshold: usize, hard: usize) -> bool {
        let Some(state) = self.state.upgrade() else {
            return used > threshold;
        };
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if used <= threshold {
            state.watch.note_reading(used, threshold);
            false
        } else {
            matches!(state.watch.gate(used, threshold, hard), RefillGate::Compact)
        }
    }
    pub(super) fn report(&self, usage: Usage, excerpts: Vec<String>) {
        if let Some(state) = self.state.upgrade()
            && let Ok(mut state) = state.lock()
        {
            if usage.reduced > 0 {
                state.watch.note_compacted();
                let threshold = usage.capacity.saturating_sub(usage.reserved) * 4 / 5;
                if usage.tokens <= threshold {
                    state.watch.note_reading(usage.tokens, threshold)
                }
            }
            state.excerpts = excerpts;
            state.conversation = self.conversation;
            state.usage = Some(usage)
        }
    }
}

fn truncate(cache: &mut [KvCache], keep: usize) -> bool {
    if !cache.iter().all(|c| c.can_truncate_to(keep)) {
        return false;
    }
    for layer in cache {
        layer.truncate(keep);
    }
    true
}

impl Lease {
    pub(super) fn take(
        &self,
        decoder: &Arc<()>,
        ids: &[usize],
        minimum: usize,
    ) -> Option<(usize, Vec<KvCache>)> {
        let saved = self.cached.upgrade()?.lock().ok()?.take()?;
        if !saved.decoder.ptr_eq(&Arc::downgrade(decoder)) {
            return None;
        }
        let Prefix {
            ids: previous,
            mut kv,
        } = saved.data;
        // The final block must still run to compute its logits. Reuse exactly
        // the rows a cold batched pass would have produced, never sampled rows.
        let same = previous.iter().zip(ids).take_while(|(a, b)| a == b).count();
        let keep = same.min(ids.len().saturating_sub(1)) / BLOCK * BLOCK;
        (keep > minimum && truncate(&mut kv, keep)).then_some((keep, kv))
    }

    pub(super) fn save(&self, decoder: &Arc<()>, mut ids: Vec<usize>, mut kv: Vec<KvCache>) {
        let Some(slot) = self.cached.upgrade() else {
            return;
        };
        // A long prompt can still share its beginning with the next turn.
        // Truncating only the length retains allocations for the entire
        // decode, so bound *capacity* too before leasing the rows again.
        let bytes_per_row =
            kv.iter().map(|c| c.k_width() + c.v_width()).sum::<usize>() * size_of::<f32>();
        let row_limit = MAX_ROWS_BYTES.checked_div(bytes_per_row).unwrap_or(0);
        let keep = ids.len().min(MAX_TOKENS).min(row_limit) / BLOCK * BLOCK;
        if keep <= BLOCK || !truncate(&mut kv, keep) {
            return;
        }
        let allocated =
            |layers: &[KvCache]| layers.iter().map(KvCache::allocated_bytes).sum::<usize>();
        if allocated(&kv) > MAX_ROWS_BYTES {
            for layer in &mut kv {
                layer.k.shrink_to(0);
                layer.v.shrink_to(0);
            }
            if allocated(&kv) > MAX_ROWS_BYTES {
                return;
            }
        }
        ids.truncate(keep);
        if let Ok(mut value) = slot.lock() {
            *value = Some(Saved {
                decoder: Arc::downgrade(decoder),
                data: Prefix { ids, kv },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlong_prompt_keeps_a_whole_bounded_prefix_and_reports_only_actual_excerpts() {
        let mut window = Window::default();
        let p = Profile::default();
        let lease = window.for_chat(&p, "Which date?");
        let model = Arc::new(());
        let mut layer = KvCache::new(1, 2);
        for i in 0..1464 {
            layer.push(&[i as f32, 1.], &[2., 3.]).unwrap();
        }
        lease.save(&model, vec![7; 1340], vec![layer]);
        let (rows, kv) = lease.take(&model, &[7; 1450], 32).unwrap();
        assert_eq!(rows, MAX_TOKENS);
        assert_eq!(kv[0].positions(), rows);
        assert!(kv[0].allocated_bytes() <= MAX_ROWS_BYTES);
        let excerpts = vec!["We meet in June.".to_string()];
        lease.report(
            Usage {
                excerpts: 1,
                ..Usage::default()
            },
            excerpts.clone(),
        );
        assert_eq!(window.recap(&p), excerpts);
        let mut other = p.clone();
        other.new_conversation().unwrap();
        assert!(window.recap(&other).is_empty());
        window.clear();
        lease.report(Usage::default(), excerpts);
        assert!(window.recap(&p).is_empty());
    }
    #[test]
    #[ignore = "requires BURNOS_QWEN"]
    fn long_prompt_reuses_a_bounded_prefix_with_identical_logits() -> crate::Result<()> {
        use crate::brain::{Brain, Prompt, TALK};
        use std::time::Instant;
        let model = Brain::load(std::path::Path::new(
            &std::env::var_os("BURNOS_QWEN").unwrap(),
        ))?;
        let session = Window::default();
        let mut lease = session.lease();
        lease.target = 4096;
        let text = "A red book rests on a wooden shelf in the room. ".repeat(95);
        let prompt = Prompt::single(TALK, &text);
        let seed = model.prefill(&prompt, 112, &|| Ok(()), Some(&lease))?;
        assert!(seed.ids.len() > MAX_TOKENS);
        lease.save(&model.identity, seed.ids, seed.cache);
        let next = format!("{text} What color is the book?");
        let prompt = Prompt::single(TALK, &next);
        let start = Instant::now();
        let warm = model.prefill(&prompt, 112, &|| Ok(()), Some(&lease))?;
        let resumed = start.elapsed();
        let used = session.usage().unwrap();
        let start = Instant::now();
        let cold = model.prefill(&prompt, 112, &|| Ok(()), None)?;
        eprintln!(
            "Long prompt {} tokens, reused {}, warm {resumed:.2?}, cold {:.2?}",
            used.tokens,
            used.reused,
            start.elapsed()
        );
        assert!(used.reused >= BLOCK * 10);
        assert_eq!(warm.ids, cold.ids);
        assert!(warm.logits == cold.logits);
        Ok(())
    }

    fn small(slot: &Lease, model: &Arc<()>) {
        let mut layer = KvCache::new(1, 2);
        for i in 0..114 {
            layer.push(&[i as f32, 1.], &[2., 3.]).unwrap();
        }
        slot.save(model, vec![7; 101], vec![layer]);
    }
    #[test]
    fn rollover_carries_only_local_statements_in_the_same_live_chat() {
        let mut p = Profile::default();
        let mut window = Window::default();
        for i in 0..50 {
            window.before_turn(&p);
            p.remember_turn(Dialogue {
                request: if i == 0 {
                    "Our goal is to build a lighthouse.".into()
                } else if i == 2 {
                    "The encrypted brief cannot leave the hosted route.".into()
                } else {
                    format!("The weekly team update says item {i} is complete.")
                },
                answer: format!("Answer {i}"),
                hosted: (i == 2).then_some(3),
                ..Default::default()
            });
        }
        assert_eq!(window.carry.len(), 5);
        assert!(window.carry[0].request.contains("lighthouse"));
        assert!(!serde_json::to_string(&p).unwrap().contains("lighthouse"));
        let lease = window.for_chat(&p, "What was our goal?");
        assert!(
            lease
                .earlier
                .iter()
                .any(|d| d.request.contains("lighthouse"))
        );
        assert!(
            lease
                .earlier
                .iter()
                .all(|d| !d.request.contains("encrypted"))
        );
        window.compact("goal");
        assert!(window.recap(&p).iter().any(|s| s.contains("lighthouse")));
        p.new_conversation().unwrap();
        assert!(window.recap(&p).is_empty());
        window.clear();
        assert!(window.carry.is_empty());
    }
    #[test]
    fn only_exact_blocks_for_the_same_chat_and_decoder_can_be_reused() {
        let mut window = Window::default();
        let model = Arc::new(());
        let lease = window.lease();
        let mut ids = vec![7; 130];
        ids[70] = 6;
        small(&lease, &model);
        let (n, kv) = lease.take(&model, &ids, 32).unwrap();
        assert_eq!(n, 64);
        assert_eq!(kv[0].positions(), 64);
        assert!(lease.take(&model, &ids, 32).is_none());
        small(&lease, &model);
        assert!(lease.take(&Arc::new(()), &ids, 32).is_none());
        small(&lease, &model);
        assert_eq!(lease.take(&model, &ids[..64], 0).unwrap().0, 32);
        small(&lease, &model);
        window.clear();
        small(&lease, &model);
        assert!(lease.take(&model, &ids, 0).is_none());
        assert!(window.lease().take(&model, &ids, 0).is_none());
    }

    #[test]
    fn rollover_carry_preserves_conversation_two_goal_after_chat_one_drains() {
        let mut p = Profile::default();
        let mut window = Window::default();
        // Conversation 1 has 2 turns so Conversation 2 starts with chat_start == 2.
        for i in 0..2 {
            p.remember_turn(Dialogue {
                request: format!("Old conversation statement {i}."),
                answer: format!("Old answer {i}."),
                ..Default::default()
            });
        }
        p.new_conversation().unwrap();
        window.clear();
        assert_eq!(p.chat_start, 2);

        // Run 18 turns in Conversation 2, starting with an explicit goal statement.
        for i in 0..18 {
            window.before_turn(&p);
            p.remember_turn(Dialogue {
                request: if i == 0 {
                    "Our goal is to build a lighthouse.".into()
                } else {
                    format!("The weekly team update says item {i} is complete.")
                },
                answer: format!("Answer {i}"),
                ..Default::default()
            });
        }
        let lease = window.for_chat(&p, "What was our goal?");
        assert!(
            lease
                .earlier
                .iter()
                .any(|d| d.request.contains("lighthouse")),
            "carry={:?}, earlier={:?}",
            window.carry,
            lease.earlier
        );
        assert!(
            lease
                .earlier
                .iter()
                .all(|d| !d.request.contains("Old conversation")),
            "Conversation 1 must never leak into Conversation 2 rollover carry"
        );
    }
}
