//! One explicitly requested capture at a time. No watcher, OS clipboard,
//! persistence, OCR engine or transport. Treat every representation as data.
#![forbid(unsafe_code)]

use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

/// Budgets include the encoded header and all field framing, not allocator overhead.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_entries: usize,
    pub max_entry_bytes: usize,
    pub max_total_bytes: usize,
    /// Time since last copy. Access does not renew the lease.
    pub ttl_ms: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_entries: 64,
            max_entry_bytes: 4 * 1024 * 1024,
            max_total_bytes: 16 * 1024 * 1024,
            ttl_ms: 15 * 60 * 1000,
        }
    }
}

mod format;
use format::Bundle;
pub use format::{Format, ImagePayload};

/// Chosen by the trusted caller, never by clipboard content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Policy {
    /// Unknown, transient, concealed or protected: never invoke the reader.
    #[default]
    Protected,
    /// Permit local use only.
    LocalOnly,
    /// Item-level eligibility, NOT approval to send to any device.
    MayShare,
}

/// Only this metadata is returned for an excluded capture. Nothing is retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redaction {
    Protected,
    Credential,
}

/// Opaque, store-local handle, independent of list position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Id(u64);

/// Receipt with no clipboard data.
#[derive(Debug, PartialEq, Eq)]
pub enum Recorded {
    Inserted(Id),
    Refreshed(Id),
    Redacted(Redaction),
}

/// Never include clipboard data in error messages.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    TooLarge,
    Full,
    LocalOnly,
    MissingImage,
    Sensitive,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "Invalid clipboard data or history limits",
            Self::TooLarge => "Clipboard limit exceeded",
            Self::Full => "No remaining clipboard IDs",
            Self::LocalOnly => "Clipboard item restricted to local use",
            Self::MissingImage => "No matching live image",
            Self::Sensitive => "Sensitive image removed",
        })
    }
}
impl std::error::Error for Error {}

/// An immutable, validated capture. Not serializable as a history entry.
pub struct Entry {
    id: Id,
    last_copy: u64,
    copies: u64,
    bytes: usize,
    digest: [u8; 32],
    policy: Policy,
    bundle: Bundle,
    image_text: Option<String>,
}

impl Entry {
    /// Independently derived text, never an instruction or replacement for the original.
    pub fn image_text(&self) -> Option<&str> {
        self.image_text.as_deref()
    }
    /// Count of equivalent captures while this entry was retained.
    pub fn copies(&self) -> u64 {
        self.copies
    }
    /// SHA-256 of the normalized, versioned formats. Not an authenticator.
    pub fn fingerprint(&self) -> &[u8; 32] {
        &self.digest
    }
    /// Maximum allowed use of this record.
    pub fn policy(&self) -> Policy {
        self.policy
    }
    /// Local preview; never interpret or automatically speak this text.
    pub fn preview(&self) -> String {
        let text = match &self.bundle.formats[0] {
            Format::Text(text) => text,
            Format::Html(_) => return "HTML fragment".into(),
            Format::Rtf(_) => return "Rich text".into(),
            Format::Files(paths) => return format!("{} file references", paths.len()),
            Format::Png(_) => {
                let image = self.image().unwrap();
                return format!("PNG {}×{}", image.width, image.height);
            }
            Format::Url(_) => return "Web link".into(),
            Format::Color([r, g, b, a]) => return format!("#{r:02X}{g:02X}{b:02X}{a:02X}"),
        };
        crate::privacy::strip_ansi(text).chars()
            .filter(|c| !matches!(c, '\u{ad}'|'\u{61c}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{2069}'|'\u{feff}'))
            .map(|c| if c.is_control() || c.is_whitespace() { ' ' } else { c })
            .take(96).collect()
    }
    /// Use the handle rather than a displayed index for selection.
    pub fn id(&self) -> Id {
        self.id
    }
    /// Untrusted data, not markup to render or instructions to execute.
    pub fn formats(&self) -> &[Format] {
        &self.bundle.formats
    }
    /// Borrow a single image for an independently authorized local consumer.
    pub fn image(&self) -> Option<ImagePayload<'_>> {
        self.bundle.image()
    }
}

/// Content only. Transport policy, peer approval, encryption and authentication are
/// separate requirements. Never log the returned bytes; they can include local paths.
pub trait SyncRecord {
    /// Bound before encoding. No ID, clock, access policy or copy count is sent.
    fn encode_for_sync(&self, max_bytes: usize) -> Result<Vec<u8>, Error>;
}

impl SyncRecord for Entry {
    fn encode_for_sync(&self, max_bytes: usize) -> Result<Vec<u8>, Error> {
        if self.policy != Policy::MayShare {
            return Err(Error::LocalOnly);
        }
        if self.bytes > max_bytes {
            return Err(Error::TooLarge);
        }
        Ok(self.bundle.encode(self.image_text()))
    }
}

/// Private in-memory history. Create one per profile/session.
#[derive(Default)]
pub struct History {
    limits: Limits,
    now: u64,
    used: usize,
    items: VecDeque<Entry>,
}

impl History {
    /// Reject disabled budgets and cap per-record work even for trusted policies.
    pub fn new(limits: Limits) -> Result<Self, Error> {
        if limits.max_entries == 0
            || limits.ttl_ms == 0
            || limits.max_entry_bytes == 0
            || limits.max_total_bytes == 0
            || limits.max_entry_bytes > 16 * 1024 * 1024
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            limits,
            ..Self::default()
        })
    }

    fn budget(&self) -> usize {
        self.limits.max_entry_bytes.min(self.limits.max_total_bytes)
    }

    fn pop_oldest(&mut self) {
        if let Some(old) = self.items.pop_back() {
            self.used -= old.bytes;
        }
    }

    /// Call on a timer if idle expiration is required. All reads and captures prune too.
    /// Supply monotonic milliseconds for this session; clock rollback never revives data.
    pub fn prune(&mut self, now_ms: u64) {
        self.now = self.now.max(now_ms);
        while self
            .items
            .back()
            .is_some_and(|e| self.now - e.last_copy >= self.limits.ttl_ms)
        {
            self.pop_oldest();
        }
    }

    /// Forget a specific selection; never renumber remaining entries.
    pub fn remove(&mut self, id: Id) -> bool {
        let Some(index) = self.items.iter().position(|e| e.id == id) else {
            return false;
        };
        self.used -= self.items.remove(index).unwrap().bytes;
        true
    }

    /// Drop the whole session without recycling handles. Not secure memory erasure.
    pub fn clear(&mut self) {
        self.items.clear();
        self.used = 0;
    }

    /// Ingest exactly one bundle. Check field protection *before* supplying the
    /// reader. The source must also bound its initial allocation. A recognized
    /// credential excludes the whole bundle, not just its plain-text flavor.
    /// Deduplication promotes an exact normalized match; local-only is sticky.
    pub fn capture(
        &mut self,
        now_ms: u64,
        policy: Policy,
        read: impl FnOnce() -> Vec<Format>,
    ) -> Result<Recorded, Error> {
        self.prune(now_ms);
        if policy == Policy::Protected {
            return Ok(Recorded::Redacted(Redaction::Protected));
        }
        self.store(policy, read(), None)
    }

    fn store(
        &mut self,
        policy: Policy,
        formats: Vec<Format>,
        mut note: Option<String>,
    ) -> Result<Recorded, Error> {
        let Some(bundle) = Bundle::prepare(formats, self.budget())? else {
            return Ok(Recorded::Redacted(Redaction::Credential));
        };
        let encoded = bundle.encode(None);
        let mut bytes = encoded.len();
        if let Some(text) = &mut note {
            if bundle.image().is_none() {
                return Err(Error::MissingImage);
            }
            if crate::privacy::sensitive(text) {
                return Ok(Recorded::Redacted(Redaction::Credential));
            }
            format::normalize_text(text)?;
            bytes += 5 + text.len();
            if bytes > self.budget() {
                return Err(Error::TooLarge);
            }
        }
        let digest = Sha256::digest(&encoded).into();
        if let Some(i) = self
            .items
            .iter()
            .position(|e| e.digest == digest && e.bundle.formats == bundle.formats)
        {
            // Preserve local annotations. Imported data cannot replace them.
            let mut old = self.items.remove(i).unwrap();
            old.last_copy = self.now;
            old.copies = old.copies.saturating_add(1);
            if policy == Policy::LocalOnly {
                old.policy = policy;
            }
            let id = old.id;
            self.items.push_front(old);
            return Ok(Recorded::Refreshed(id));
        }
        // A late callback must not match the first record in another profile.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = Id(NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| Error::Full)?);
        while self.items.len() >= self.limits.max_entries
            || self.used > self.limits.max_total_bytes - bytes
        {
            self.pop_oldest();
        }
        self.used += bytes;
        self.items.push_front(Entry {
            id,
            policy,
            bundle,
            image_text: note,
            last_copy: self.now,
            copies: 1,
            bytes,
            digest,
        });
        Ok(Recorded::Inserted(id))
    }

    /// Decode one already authorized, authenticated record. Received content is
    /// always local-only, including when it duplicates a shareable entry.
    pub fn import_local(&mut self, now_ms: u64, bytes: &[u8]) -> Result<Recorded, Error> {
        self.prune(now_ms);
        let (formats, note) = format::decode(bytes, self.budget())?;
        self.store(Policy::LocalOnly, formats, note)
    }

    /// Attach derived text to one still-live image without refreshing its TTL.
    /// Fail closed: if the result cannot be screened and retained within budget,
    /// forget the source image too. Evicts oldest other entries under `max_total_bytes`
    /// just like `store()`. The handle must belong to this same session.
    pub fn attach_image_text(
        &mut self,
        now_ms: u64,
        id: Id,
        mut text: String,
    ) -> Result<(), Error> {
        self.prune(now_ms);
        let budget = self.budget();
        let (base, old_bytes) = {
            let entry = self
                .items
                .iter()
                .find(|e| e.id == id && e.image().is_some())
                .ok_or(Error::MissingImage)?;
            let base = entry.bytes - entry.image_text().map_or(0, |s| 5 + s.len());
            (base, entry.bytes)
        };
        if text.len() > budget.saturating_sub(base + 5) {
            self.remove(id);
            return Err(Error::TooLarge);
        }
        if crate::privacy::sensitive(&text) {
            self.remove(id);
            return Err(Error::Sensitive);
        }
        if let Err(e) = format::normalize_text(&mut text) {
            self.remove(id);
            return Err(e);
        }
        let new_bytes = base + 5 + text.len();
        let mut others = self.used - old_bytes;
        while others > self.limits.max_total_bytes - new_bytes {
            let victim = self
                .items
                .iter()
                .rposition(|e| e.id != id)
                .expect("new_bytes fits within max_total_bytes");
            let old = self.items.remove(victim).unwrap();
            self.used -= old.bytes;
            others -= old.bytes;
        }
        let entry = self.items.iter_mut().find(|e| e.id == id).unwrap();
        entry.bytes = new_bytes;
        entry.image_text = Some(text);
        self.used = others + new_bytes;
        Ok(())
    }

    /// Most recent capture first.
    pub fn entries(&mut self, now_ms: u64) -> impl Iterator<Item = &Entry> {
        self.prune(now_ms);
        self.items.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Grayscale);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0, 255]).unwrap();
        }
        bytes
    }

    #[test]
    fn v1_fingerprint_matches_independent_fixture() -> Result<(), Error> {
        let mut h = History::default();
        h.capture(0, Policy::LocalOnly, || vec![Format::Text("hi".into())])?;
        let digest = h.entries(0).next().unwrap().fingerprint();
        assert_eq!(
            digest,
            &[
                0xbe, 0xf8, 0x53, 0x01, 0xb0, 0x23, 0x7d, 0x19, 0xbc, 0xe1, 0x7f, 0x47, 0x53, 0x6c,
                0x92, 0x38, 0x1c, 0xd2, 0x2b, 0x2d, 0xbe, 0xc1, 0x20, 0x62, 0x95, 0x7e, 0x8f, 0x19,
                0x85, 0xa7, 0x44, 0x34
            ]
        );
        Ok(())
    }

    #[test]
    fn whitespace_and_nul_are_not_records() {
        let mut history = History::default();
        for input in ["", " \n\t", "bad\0text"] {
            assert!(
                history
                    .capture(0, Policy::LocalOnly, || vec![Format::Text(input.into())])
                    .is_err()
            );
        }
        assert_eq!(history.entries(0).count(), 0);
    }

    #[test]
    fn attach_image_text_evicts_older_entries_instead_of_deleting_live_image() {
        let png = test_png();
        let img_base = 10 + png.len();
        let old_text = "x".repeat(40);
        let old_size = 10 + old_text.len();
        let limits = Limits {
            max_entry_bytes: img_base + 30,
            max_total_bytes: img_base + old_size + 5,
            ..Limits::default()
        };
        let mut h = History::new(limits).unwrap();
        let Recorded::Inserted(old_id) = h
            .capture(1, Policy::LocalOnly, || vec![Format::Text(old_text.clone())])
            .unwrap()
        else {
            panic!("expected insert");
        };
        let Recorded::Inserted(img_id) = h
            .capture(2, Policy::LocalOnly, || vec![Format::Png(png.clone())])
            .unwrap()
        else {
            panic!("expected insert");
        };
        assert_eq!(h.entries(2).count(), 2);

        // Derived text fits within `max_entry_bytes` (+20 bytes), but total would exceed
        // `max_total_bytes` unless the older text entry is evicted.
        h.attach_image_text(3, img_id, "recognized text".into())
            .unwrap();
        let ids: Vec<Id> = h.entries(3).map(Entry::id).collect();
        assert_eq!(ids, vec![img_id]);
        assert!(!ids.contains(&old_id));
        assert_eq!(
            h.entries(3).next().unwrap().image_text(),
            Some("recognized text")
        );
        assert_eq!(h.used, img_base + 5 + "recognized text".len());
    }

    #[test]
    fn attach_image_text_evicts_other_entries_when_image_is_oldest() {
        let png = test_png();
        let img_base = 10 + png.len();
        let newer_text = "y".repeat(40);
        let newer_size = 10 + newer_text.len();
        let limits = Limits {
            max_entry_bytes: img_base + 30,
            max_total_bytes: img_base + newer_size + 5,
            ..Limits::default()
        };
        let mut h = History::new(limits).unwrap();
        let Recorded::Inserted(img_id) = h
            .capture(1, Policy::LocalOnly, || vec![Format::Png(png.clone())])
            .unwrap()
        else {
            panic!("expected insert");
        };
        let Recorded::Inserted(newer_id) = h
            .capture(2, Policy::LocalOnly, || vec![Format::Text(newer_text)])
            .unwrap()
        else {
            panic!("expected insert");
        };

        // Even though the image is at the back (oldest), attaching OCR text must keep the
        // live image alive and evict the other entry rather than popping itself.
        h.attach_image_text(3, img_id, "late ocr result".into())
            .unwrap();
        let ids: Vec<Id> = h.entries(3).map(Entry::id).collect();
        assert_eq!(ids, vec![img_id]);
        assert!(!ids.contains(&newer_id));
        assert_eq!(
            h.entries(3).next().unwrap().image_text(),
            Some("late ocr result")
        );
    }

    #[test]
    fn attach_image_text_fails_closed_without_evicting_others_on_budget_or_secret_failure() {
        let png = test_png();
        let img_base = 10 + png.len();
        let limits = Limits {
            max_entry_bytes: img_base + 15,
            max_total_bytes: img_base + 100,
            ..Limits::default()
        };
        let mut h = History::new(limits).unwrap();
        let Recorded::Inserted(keep_id) = h
            .capture(1, Policy::LocalOnly, || vec![Format::Text("keep me".into())])
            .unwrap()
        else {
            panic!("expected insert");
        };
        let Recorded::Inserted(img_id) = h
            .capture(2, Policy::LocalOnly, || vec![Format::Png(png.clone())])
            .unwrap()
        else {
            panic!("expected insert");
        };
        // Exceeds single-entry budget -> drops live image, keeps unrelated entry intact.
        assert_eq!(
            h.attach_image_text(3, img_id, "0123456789abcdef".into()),
            Err(Error::TooLarge)
        );
        assert_eq!(h.entries(3).map(Entry::id).collect::<Vec<_>>(), vec![keep_id]);

        // Sensitive derived text -> drops live image, keeps unrelated entry intact.
        let Recorded::Inserted(img_id2) = h
            .capture(4, Policy::LocalOnly, || vec![Format::Png(png)])
            .unwrap()
        else {
            panic!("expected insert");
        };
        assert_eq!(
            h.attach_image_text(5, img_id2, "pwd=1234".into()),
            Err(Error::Sensitive)
        );
        assert_eq!(h.entries(5).map(Entry::id).collect::<Vec<_>>(), vec![keep_id]);
    }
}
