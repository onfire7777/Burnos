//! A single conversation's prefix, distinct from the immutable instruction
//! caches. The harness owns the only strong reference. Work in flight cannot
//! repopulate this slot after a reset, model change, mute or erasure.
use super::{BLOCK, Prefix};
use frink_inference::core::cache::KvCache;
use std::sync::{Arc, Mutex, Weak};

const MAX_TOKENS: usize = 1024;
const MAX_ROWS_BYTES: usize = 192 * 1024 * 1024;
struct Saved {
    decoder: Weak<()>,
    data: Prefix,
}

#[derive(Default)]
pub(crate) struct Window(Arc<Mutex<Option<Saved>>>);

pub(crate) struct Lease(Weak<Mutex<Option<Saved>>>);

impl Window {
    pub fn lease(&self) -> Lease {
        Lease(Arc::downgrade(&self.0))
    }
    pub fn clear(&mut self) {
        *self = Self::default();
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
        let saved = self.0.upgrade()?.lock().ok()?.take()?;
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
        let Some(slot) = self.0.upgrade() else { return };
        let keep = ids.len() / BLOCK * BLOCK;
        let bytes_per_row =
            kv.iter().map(|c| c.k_width() + c.v_width()).sum::<usize>() * size_of::<f32>();
        if keep <= BLOCK
            || keep > MAX_TOKENS
            || bytes_per_row.saturating_mul(keep) > MAX_ROWS_BYTES
            || !truncate(&mut kv, keep)
        {
            return;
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

    fn small(slot: &Lease, model: &Arc<()>) {
        let mut layer = KvCache::new(1, 2);
        for i in 0..114 {
            layer.push(&[i as f32, 1.], &[2., 3.]).unwrap();
        }
        slot.save(model, vec![7; 101], vec![layer]);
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
}
