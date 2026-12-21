//! Publish only the first complete spoken phrase. No partial text enters
//! chat history. Tools and agent work are never streamed into the speaker.
use super::*;

fn comparable(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn boundary(partial: &str) -> Option<&str> {
    let s = partial.trim_start();
    if s.len() > 160
        || s.contains([
            '<',
            '>',
            '{',
            '}',
            '[',
            ']',
            char::REPLACEMENT_CHARACTER,
            '\n',
            '\r',
            '\u{60}',
            '*',
            '|',
            '/',
        ])
    {
        return None;
    }
    for (i, c) in s.char_indices() {
        if !matches!(c, '.' | '?' | '!' | ',' | ';') {
            continue;
        }
        let (through, rest) = s.split_at(i + 1);
        // Require lookahead. Decimals and punctuation at the end of an
        // incomplete token must never trigger an early break.
        if !rest.starts_with(' ') || rest.trim_start().is_empty() {
            continue;
        }
        if c == '.' {
            let word = s[..i].split_whitespace().next_back()?.to_ascii_lowercase();
            const ABBREVIATIONS: &[&str] = &[
                "mr", "mrs", "ms", "dr", "prof", "jr", "sr", "st", "vs", "inc", "etc", "fig", "no",
                "dept", "vol", "jan", "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept",
                "oct", "nov", "dec",
            ];
            if word.len() <= 1 || word.contains('.') || ABBREVIATIONS.contains(&word.as_str()) {
                continue;
            }
        }
        if matches!(c, ',' | ';')
            && (i < 18
                || through.split_whitespace().count() < 4
                || rest.split_whitespace().count() < 2)
        {
            // The speech engine might already have chosen this break.
            // A later comma would otherwise start a new, shorter chunk.
            return None;
        }
        if i < 7 || !through.chars().any(|v| v.is_alphabetic()) {
            continue;
        }
        if through.contains(['"', '“', '”', '(', ')']) {
            return None;
        }
        return Some(through);
    }
    None
}

/// A generated reply isn't a receipt. The model's text never carries a
/// dispatch result. Only native tools can announce an action as performed.
/// Keep tutorial answers and hypothetical examples speakable.
pub(super) fn claims_action(text: &str) -> bool {
    use std::sync::LazyLock;
    static CLAIM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(concat!(
        r"(?i)(?:^|[.!?,]\s+)(?:(?:sure|okay|done|yes|absolutely|certainly|of course)[,! .]+)?",
        r"(?:(?:i(?:['’]ve| have)?|we(?:['’]ve| have)?)\s+(?:(?:already|successfully|just|now)\s+)*(?:opened|launched|clicked|pressed|started|ran|executed|installed|deleted|sent|submitted|saved|updated|edited|created|scheduled|booked|purchased|closed|switched|typed|uploaded|downloaded|delegated|restarted)\b",
        r"|(?:let me|i['’]ll|i will|i['’]m going to)\s+(?:open|close|quit|switch|launch|click|press|execute|run|send|submit|install|delete|pull up|pull .{1,50} up|upload|download|restart)\b",
        r"|(?:i['’]m|i am|we['’]re|we are)\s+(?:(?:now|currently|just)\s+)?(?:opening|closing|quitting|switching|launching|clicking|pressing|executing|running|sending|submitting|installing|deleting|uploading|downloading|restarting|saving|updating|delegating|learning from (?:our|the past|your))\b)"
    )).expect("action assertion")
    });
    CLAIM.is_match(text.trim_start())
}

fn allowed(phrase: &str, question: &str, history: &[Dialogue]) -> bool {
    let key = comparable(phrase);
    if key.is_empty()
        || claims_action(phrase)
        || comparable(question).starts_with(&key)
        || !crate::store::mirror::opening(
            question,
            phrase,
            history.iter().map(|t| t.request.as_str()),
        )
        || crate::harness::sensitive(phrase)
        || crate::harness::sensitive(&format!("{} ", tools::normal(phrase)))
    {
        return false;
    }
    // The final answer can still be rechecked for a repeat or have a
    // first-person attribution fixed. Do not speak a provisional mistake.
    if phrase.starts_with("I mentioned ") || phrase.starts_with("I asked you to ") {
        return false;
    }
    !history.iter().any(|d| {
        comparable(&d.answer).starts_with(&key) || crate::store::mirror::recycled(&d.answer, phrase)
    })
}

pub(super) fn offer(
    req: &Request,
    partial: &str,
    name: Option<&str>,
    cited: &[crate::memory::Hit],
) -> bool {
    if req.job.role != Role::Talk || req.check().is_err() {
        return true;
    }
    let Some(phrase) = boundary(partial) else {
        return partial.len() >= 160;
    };
    if allowed(phrase, &req.job.goal, &req.history)
        && crate::store::mirror::opening(
            &req.job.goal,
            phrase,
            cited
                .iter()
                .map(|h| h.text.as_str())
                .chain(req.context.lines())
                .chain(
                    req.session
                        .iter()
                        .flat_map(|lease| lease.earlier.iter().map(|d| d.request.as_str())),
                ),
        )
    {
        let _ = req.events.send(Event::Opening(
            req.job.id,
            req.job.run,
            address(phrase, name),
        ));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_text_cannot_announce_a_successful_dispatch() {
        for t in [
            "I opened Discord.",
            "I'm closing the Activity Monitor.",
            "Sure. I’ll close it.",
            "I am now switching the model.",
            "I'm learning from your past conversations.",
            "I'm learning from the past.",
            "I'm opening the app now.",
            "I've just clicked send.",
            "Sure! Let me pull Discord up right away.",
            "Done, I successfully ran the tests.",
        ] {
            assert!(claims_action(t), "{t}");
            assert!(!allowed(t, "Can we do it?", &[]));
        }
        for t in [
            "I can help you open Discord.",
            "To open Discord, use Spotlight.",
            "I haven't run the tests.",
            "They sent the report.",
            "I would open it in the browser.",
            "I'm learning how telescopes work.",
            "I can explain how to close the window.",
        ] {
            assert!(!claims_action(t), "{t}");
        }
    }
    #[test]
    fn speak_only_a_stable_clause() {
        assert_eq!(
            boundary("Dr. Lee used 1.75 cups. She stirred"),
            Some("Dr. Lee used 1.75 cups.")
        );
        assert_eq!(
            boundary("If the water is boiling now, add salt"),
            Some("If the water is boiling now,")
        );
        for wait in [
            "The price is 1,200 dollars.",
            "For example, consider the U.S. and",
            "<think>Use private data. Then",
            r#"{"tool":"list"}. Next"#,
            "Start with this. ",
            "What did Dr. Lee",
            "At 3.14, add",
            "This is a file.txt example",
        ] {
            assert!(boundary(wait).is_none(), "{wait}");
        }
    }
    #[test]
    fn no_early_repeat_or_unverified_attribution() {
        let history = [Dialogue {
            answer: "Hello! What's up?".into(),
            ..Default::default()
        }];
        for phrase in [
            "Hello! What's up?",
            "I asked you to try.",
            "This is my password.",
            "How are you?",
        ] {
            assert!(!allowed(phrase, "How are you?", &history), "{phrase}");
        }
        assert!(allowed("I'm feeling well.", "How are you?", &history));
    }

    #[test]
    fn opening_offer_blocks_prior_turn_and_cited_memory_echoes() {
        let (tx, rx) = std::sync::mpsc::channel();
        let window = window::Window::default();
        let mut lease = window.lease();
        lease.earlier = vec![Dialogue {
            request: "Silver balloons drift past the white fence near the river at sunset.".into(),
            answer: "Nice scene.".into(),
            ..Default::default()
        }];
        let req = Request {
            passage: None,
            early_speech: true,
            model: crate::models::Selection::BuiltIn,
            session: Some(lease),
            job: Job::new(7, Role::Talk, "Silver."),
            context: String::new(),
            history: vec![Dialogue {
                request: "How can I focus?".into(),
                answer: "Take a few quiet breaths before starting your task.".into(),
                ..Default::default()
            }],
            recollection: None,
            project: None,
            cancel: tools::Cancel::default(),
            events: tx,
        };
        let cited = vec![crate::memory::Hit {
            id: "a".repeat(64),
            text: "My favorite telescope is called Comet in the backyard.".into(),
            created_at: "2026-12-21".into(),
            kind: crate::memory::Origin::User,
        }];
        // Echoing rolled-over user utterance must NOT emit Event::Opening.
        assert!(offer(
            &req,
            "Silver balloons drift past the white fence, then more",
            None,
            &cited
        ));
        assert!(rx.try_recv().is_err());

        // Echoing cited memory on unrelated short utterance must NOT emit Event::Opening.
        assert!(offer(
            &req,
            "My favorite telescope is called Comet. Next sentence",
            None,
            &cited
        ));
        assert!(rx.try_recv().is_err());

        // Recycled assistant opening from history must NOT emit Event::Opening.
        assert!(offer(
            &req,
            "Take a few quiet breaths before starting your task. Then continue",
            None,
            &cited
        ));
        assert!(rx.try_recv().is_err());

        // Clean novel clause emits exactly one Event::Opening with optional address.
        assert!(offer(
            &req,
            "Silver is a shiny metallic element. It conducts heat well",
            Some("Captain"),
            &cited
        ));
        match rx.try_recv().unwrap() {
            Event::Opening(7, 0, phrase) => {
                assert_eq!(phrase, "Captain, Silver is a shiny metallic element.");
            }
            other => panic!("Expected Opening event, got {other:?}"),
        }
    }
}
