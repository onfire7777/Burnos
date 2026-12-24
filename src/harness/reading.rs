//! A voice cursor over what is actually visible. A review has a private
//! cursor. Its content and confirmation never become ordinary readback.
use super::*;

#[derive(Debug)]
pub(super) struct Pages {
    source: Reply,
    starts: Vec<usize>,
    current: usize,
    shown: Instant,
}

#[derive(Clone, Copy)]
enum Move {
    Next,
    Previous,
    Repeat,
}

fn movement(line: &str) -> Option<Move> {
    match commands::polite(line) {
        "read more" | "continue reading" | "next page" | "read the next page"
        | "show the next page" => Some(Move::Next),
        "previous page"
        | "go back a page"
        | "read the previous page"
        | "show the previous page" => Some(Move::Previous),
        "repeat that" | "say that again" | "read that again" | "repeat the review"
        | "review again" => Some(Move::Repeat),
        _ => None,
    }
}

impl Pages {
    fn new(source: Reply) -> Self {
        Self {
            source,
            starts: vec![0],
            current: 0,
            shown: Instant::now(),
        }
    }

    pub(super) fn result_attempt(&self) -> Option<(u64, u64)> {
        match self.source.view {
            View::Outcome { task, run, .. } if self.shown.elapsed() < Duration::from_secs(90) => {
                Some((task, run))
            }
            _ => None,
        }
    }

    fn render(&self) -> Reply {
        if self.current == 0
            && let View::Outcome { task, success, .. } = self.source.view
            && let Some((heading, body)) = self.source.text.split_once('\n')
        {
            // Preserve the entire objective as a separate label. Page the
            // actual result and read only the visible portion aloud.
            let n = crate::ui::page_bytes(Card::Task, body, 185);
            let state = if success { "finished" } else { "failed" };
            let mut r = Reply::new(Card::Task, format!("{heading}\n{}", &body[..n]));
            r.spoken = format!("Task {task} {state}. {}", body[..n].trim());
            r.view = self.source.view.clone();
            if let View::Outcome { more, .. } = &mut r.view {
                *more = n < body.len();
            }
            return r;
        }
        if !matches!(self.source.view, View::Standard | View::Outcome { .. }) {
            return self.source.clone();
        }
        let at = self.starts[self.current];
        let remaining = &self.source.text[at..];
        let cap = match self.source.card {
            Card::Approval => 215,
            Card::Task => 280,
            Card::Terminal => 185,
            _ => 300,
        };
        let n = crate::ui::page_bytes(self.source.card, remaining, cap);
        if at == 0 && n == remaining.len() {
            return self.source.clone();
        }
        let text = &remaining[..n];
        let mut r = Reply::new(self.source.card, text);
        r.view = View::Page {
            number: self.current + 1,
            more: n < remaining.len(),
        };
        if self.source.spoken.is_empty() {
            r.spoken.clear()
        }
        r
    }

    fn move_to(&mut self, dir: Move) -> bool {
        match dir {
            Move::Next => {
                if self.current + 1 == self.starts.len() {
                    let r = self.render();
                    let next = self.starts[self.current] + r.text.len();
                    if next >= self.source.text.len() {
                        return false;
                    }
                    self.starts.push(next);
                }
                self.current += 1;
            }
            Move::Previous => {
                if self.current == 0 {
                    return false;
                }
                self.current -= 1;
            }
            Move::Repeat => {}
        }
        true
    }

    fn response(&self) -> Reply {
        let mut r = self.render();
        if matches!(
            r.view,
            View::Page { more: true, .. } | View::Outcome { more: true, .. }
        ) && !r.spoken.is_empty()
        {
            r.spoken.push_str(" Say read more.");
        }
        r
    }
}

impl Pending {
    pub(super) fn new(action: Action, summary: String) -> Self {
        let deadline = if matches!(action, Action::Clarify(_)) {
            60
        } else {
            30
        };
        Self {
            action,
            owner: None,
            expires: Instant::now() + Duration::from_secs(deadline),
            issued: Instant::now(),
            words: String::new(),
            pages: Pages::new(Reply::new(Card::Approval, summary)),
        }
    }

    // A recognizer may join two spoken colors (e.g. "blue-green").
    // Only allow punctuation between the exact two challenge words.
    pub(super) fn matches_confirmation(&self, heard: &str) -> bool {
        let Some((first, last)) = self
            .words
            .strip_prefix("confirm ")
            .and_then(|s| s.split_once(' '))
        else {
            return false;
        };
        heard
            .strip_prefix("confirm ")
            .and_then(|s| s.split_once([' ', '-', '‐', '‑']))
            == Some((first, last))
    }

    // Distinct, ordered words that survived both continuous and punctuated
    // delivery across the eleven packaged voices. Never accept a near match.
    const PAIRS: [&str; 70] = [
        "amber blue",
        "amber yellow",
        "amber red",
        "amber orange",
        "amber purple",
        "amber pink",
        "amber black",
        "blue yellow",
        "blue red",
        "blue orange",
        "blue pink",
        "blue white",
        "blue black",
        "green blue",
        "green yellow",
        "green red",
        "green orange",
        "green purple",
        "green pink",
        "green white",
        "green black",
        "yellow amber",
        "yellow blue",
        "yellow green",
        "yellow orange",
        "yellow purple",
        "yellow pink",
        "yellow black",
        "red amber",
        "red blue",
        "red green",
        "red yellow",
        "red orange",
        "red pink",
        "orange blue",
        "orange yellow",
        "orange red",
        "orange purple",
        "orange pink",
        "orange white",
        "orange black",
        "purple amber",
        "purple blue",
        "purple yellow",
        "purple red",
        "purple orange",
        "purple white",
        "purple black",
        "pink amber",
        "pink blue",
        "pink yellow",
        "pink red",
        "pink orange",
        "pink white",
        "pink black",
        "white amber",
        "white blue",
        "white yellow",
        "white red",
        "white orange",
        "white pink",
        "white black",
        "black amber",
        "black blue",
        "black green",
        "black yellow",
        "black red",
        "black orange",
        "black purple",
        "black white",
    ];
    fn fresh_words(last: &str) -> String {
        use std::hash::{BuildHasher, RandomState};
        let words = Self::PAIRS;
        let n = RandomState::new().hash_one(now()) as usize;
        let phrase = |i: usize| format!("confirm {}", words[i % words.len()]);
        let next = phrase(n);
        if next == last {
            phrase(n.wrapping_add(1))
        } else {
            next
        }
    }

    pub(super) fn present(&mut self, last: &mut String) -> Reply {
        if let Action::Clarify(q) = &self.action {
            self.words.clear();
            return q.reply(self.owner);
        }
        let mut reply = self.pages.render();
        let prompt = if matches!(reply.view, View::Page { more: true, .. }) {
            self.words.clear();
            "Say read more, or cancel.".to_string()
        } else {
            if self.words.is_empty() {
                self.words = Self::fresh_words(last);
                self.issued = Instant::now();
                last.clone_from(&self.words);
            }
            format!("Say {}, or cancel.", self.words)
        };
        reply.text.push('\n');
        reply.text.push_str(&prompt);
        reply.spoken = format!("{} {prompt}", reply.spoken);
        reply
    }
}

impl Harness {
    pub(super) fn clear_desktop_readback(&mut self) {
        if self
            .readback
            .as_ref()
            .is_some_and(|p| p.source.card == Card::Desktop)
        {
            self.readback = None;
        }
    }
    pub(super) fn clear_task_readback(&mut self) {
        if self
            .readback
            .as_ref()
            .is_some_and(|p| p.source.card == Card::Task)
        {
            self.readback = None;
        }
    }
    pub(super) fn plan_readback(&self) -> bool {
        self.readback
            .as_ref()
            .is_some_and(|p| matches!(p.source.view, View::Plan { .. }))
    }
    pub(super) fn web_readback(&self) -> bool {
        self.readback
            .as_ref()
            .is_some_and(|p| p.source.card == Card::Browser)
    }
    pub(crate) fn has_readback(&self) -> bool {
        self.readback.is_some()
    }

    pub(super) fn keep(&mut self, mut reply: Reply) -> Reply {
        if matches!(reply.delivery, speaker::Delivery::Opening(..))
            || reply.text.is_empty()
            || matches!(reply.view, View::Grid(_) | View::Question { .. })
            || matches!(reply.card, Card::Approval | Card::Credential | Card::Error)
        {
            return reply;
        }
        let delivery = std::mem::take(&mut reply.delivery);
        let book = Pages::new(reply);
        let mut front = book.response();
        front.delivery = delivery;
        self.readback = Some(book);
        front
    }

    pub(super) fn navigate(&mut self, line: &str) -> Result<Option<Reply>> {
        let Some(dir) = movement(line) else {
            return Ok(None);
        };
        if let Some(review) = self.pending.as_mut() {
            if review.expires <= Instant::now() {
                self.close_review(
                    Status::Paused,
                    "Review expired. Resume the task to review again.",
                )?;
                return Ok(Some(Reply::silent(Card::Approval, "Request expired")));
            }
            if !matches!(review.action, Action::Clarify(_))
                && review.pages.move_to(dir)
                && !matches!(dir, Move::Repeat)
            {
                // Advancing through the review starts a new reading interval.
                // No authority exists while another page remains unread.
                review.expires = Instant::now() + Duration::from_secs(30);
            }
            return Ok(Some(review.present(&mut self.last_challenge)));
        }
        let Some(pages) = self.readback.as_mut() else {
            return Ok(Some(Reply::new(Card::Caption, "Nothing to repeat yet.")));
        };
        if matches!(
            pages.source.view,
            View::Website(_) | View::WebControls { .. }
        ) {
            let direction = match dir {
                Move::Next => Some(true),
                Move::Previous => Some(false),
                Move::Repeat => None,
            };
            return self.reader.display(direction).map(Some);
        }
        if matches!(pages.source.view, View::Apps(_)) {
            let direction = match dir {
                Move::Next => Some(true),
                Move::Previous => Some(false),
                Move::Repeat => None,
            };
            return self.applications.page(direction).map(Some);
        }
        if let View::Plan { page, filter } = &pages.source.view {
            let start = page.first.saturating_sub(1);
            let offset = match dir {
                Move::Next => start + page.rows.len(),
                Move::Previous => start.saturating_sub(plan::ROWS),
                Move::Repeat => start,
            };
            let filter = *filter;
            let r = self.plan_page(filter, offset)?;
            self.readback = Some(Pages::new(r.clone()));
            return Ok(Some(r));
        }
        if matches!(pages.source.view, View::Tasks(_)) {
            let next = match dir {
                Move::Next => Some(true),
                Move::Previous => Some(false),
                Move::Repeat => None,
            };
            return self.page_tasks(next).map(Some);
        }
        if matches!(pages.source.view, View::Controls(_)) {
            let page = match dir {
                Move::Repeat => self.desktop.repeat_controls(),
                Move::Next => self.desktop.page(true),
                Move::Previous => self.desktop.page(false),
            }?;
            return Ok(Some(controls::display(page)));
        }
        if !pages.move_to(dir) {
            let text = if matches!(dir, Move::Previous) {
                "That's the first page."
            } else {
                "That's everything."
            };
            return Ok(Some(Reply::new(Card::Caption, text)));
        }
        Ok(Some(pages.response()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Desktop, Detached},
        store::fixture,
    };
    use std::fs;

    #[test]
    fn pages_keep_original_boundaries_and_support_backtracking() {
        for card in [
            Card::Caption,
            Card::Approval,
            Card::Task,
            Card::Terminal,
            Card::Memory,
        ] {
            for source in [
                "line one\nline two \n\nend\n".repeat(100),
                "abπ語🟦w".repeat(450),
                "supercalifragilisticexpialidocious is a word. ".repeat(45),
            ] {
                let mut book = Pages::new(Reply::new(card, source.clone()));
                let mut pages = Vec::new();
                loop {
                    let r = book.render();
                    assert!(!r.text.is_empty());
                    assert_eq!(
                        crate::ui::page_bytes(card, &r.text, usize::MAX),
                        r.text.len()
                    );
                    assert_eq!(r.spoken, r.text);
                    pages.push(r.text);
                    if !book.move_to(Move::Next) {
                        break;
                    }
                }
                assert!(pages.len() > 1);
                assert_eq!(pages.concat(), source);
                for expected in pages.into_iter().rev().skip(1) {
                    assert!(book.move_to(Move::Previous));
                    assert_eq!(book.render().text, expected);
                }
                assert!(!book.move_to(Move::Previous));
            }
        }
    }

    #[test]
    fn exact_color_confirmation_survives_stt_hyphenation_and_no_other_words() {
        let mut p = Pending::new(Action::Clear, "Example".into());
        assert!(!p.matches_confirmation(""));
        p.words = "confirm blue green".into();
        for text in [
            "Confirm blue-green.",
            "CONFIRM BLUE GREEN!",
            "Confirm blue‑green",
        ] {
            assert!(p.matches_confirmation(&normal(text)), "{text}");
        }
        for text in [
            "yes",
            "confirm",
            "confirm blue",
            "confirm green blue",
            "confirm one green",
            "confirm blueberry green",
            "confirm blue grease",
            "confirm blue--green",
            "confirm-blue-green",
            "confirm blue-green please",
            "confirm blue green and clear",
        ] {
            assert!(!p.matches_confirmation(text), "{text}");
        }
        let mut last = String::new();
        for _ in 0..256 {
            let previous = last.clone();
            let mut next = Pending::new(Action::Clear, "Example".into());
            next.present(&mut last);
            assert_ne!(previous, last);
            assert_eq!(next.words, last);
            assert!(!next.matches_confirmation(&previous));
            assert!(next.matches_confirmation(&last));
        }
    }

    #[test]
    #[ignore = "requires BURNOS_MODELS"]
    fn all_confirmation_pairs_survive_silero_and_parakeet() -> Result<()> {
        use crate::{
            speaker::Synth,
            speech,
            vad::{self, VoiceDetector},
        };
        let root = PathBuf::from(std::env::var("BURNOS_MODELS")?);
        let mut synth = Synth::new(&root.join("kokoro"), 0)?;
        let mut gate = VoiceDetector::load(&root.join(vad::MODEL_FILE))?;
        let model = speech::load(&root.join("parakeet.pack"))?;
        let profile = Profile::default();
        let mut errors = vec![];
        let mut review = Pending::new(Action::Clear, "Example".into());
        for pair in Pending::PAIRS {
            review.words = format!("confirm {pair}");
            // Both the punctuated and continuous deliveries occur in voice replays.
            for phrase in [format!("Confirm {pair}."), review.words.clone()] {
                let sample = synth.render(&phrase, 0, 100)?;
                let pcm = sample
                    .samples
                    .iter()
                    .map(|s| *s as f32 / 32768.)
                    .collect::<Vec<_>>();
                let mut room = vec![0.; 8000];
                room.extend(telmo::resample::resample(&pcm, sample.sample_rate, 16000));
                room.resize(room.len() + 24000, 0.);
                gate.reset();
                let mut phrases = vec![];
                for chunk in room.chunks(320) {
                    if let Some(clip) = gate.push(chunk, profile.threshold, profile.pause_ms) {
                        phrases.push(speech::recognize(&model, &clip, None, false)?);
                    }
                }
                if phrases.len() != 1 || !review.matches_confirmation(&normal(&phrases[0])) {
                    errors.push((phrase, phrases));
                }
            }
        }
        assert!(errors.is_empty(), "{errors:?}");
        Ok(())
    }

    #[test]
    fn a_long_edit_can_be_read_before_approval_and_never_becomes_readback() -> Result<()> {
        let dir = fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        let previous = h.hear("What are you written in?");
        let text = "Quarterly notes. This sentence has a number two in it. ".repeat(12);
        let edit = Edit::write(&h.workspace, "memo.md".into(), text.clone())?;
        let source = edit.preview();
        let r = h.review(Action::Edit(edit.clone()), source.clone());
        assert!(!r.spoken.contains("confirm "));
        assert!(r.spoken.contains("read more"));
        assert!(h.pending.as_ref().unwrap().words.is_empty());
        assert_eq!(h.hear("confirm").card, Card::Error);
        assert!(!h.workspace.join("memo.md").exists());
        let mut r = h.review(Action::Edit(edit.clone()), source.clone());
        let mut content = String::new();
        loop {
            assert_eq!(h.hear("repeat that"), r);
            let (body, hint) = r.text.rsplit_once("\nSay ").unwrap();
            content.push_str(body);
            if hint.starts_with("confirm ") {
                break;
            }
            assert!(hint.starts_with("read more"));
            r = h.hear("read more");
        }
        assert_eq!(source, content);
        assert_eq!(h.hear("stop talking").text, r.text);
        let words = h.pending.as_ref().unwrap().words.clone();
        assert!(!words.is_empty());
        assert_eq!(h.hear("previous page").card, Card::Approval);
        assert_eq!(h.hear(&words).card, Card::Error);
        assert!(!h.workspace.join("memo.md").exists());
        assert_eq!(h.hear("repeat that"), previous);
        h.review(Action::Edit(edit), source);
        while h.pending.as_ref().unwrap().words.is_empty() {
            h.hear("next page");
        }
        let words = h.pending.as_ref().unwrap().words.clone();
        assert_eq!(h.hear(&words).card, Card::Note);
        assert_eq!(fs::read_to_string(h.workspace.join("memo.md"))?, text);
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn expiry_cannot_be_extended_by_a_late_page_request() -> Result<()> {
        let dir = fixture();
        let mut h = Harness::open(&dir, dir.join("absent"), None, Desktop::new(Detached, true))?;
        let review = h.review(Action::Clear, "detail ".repeat(100));
        assert!(review.text.contains("read more"));
        h.pending.as_mut().unwrap().expires = Instant::now() - Duration::from_secs(1);
        assert!(h.hear("read more").text.contains("expired"));
        assert!(!h.has_pending());
        drop(h);
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
