//! Distinguish speech supplied by the owner from an answer. A match is
//! never used to authorize a command or to edit a user's original record.
mod similarity;

use super::{Dialogue, same_answer};
use crate::tools::normal;

pub(crate) fn literal(goal: &str) -> Option<&str> {
    let goal = goal.trim();
    let mut words = goal.split_whitespace();
    let mut first = words.next()?;
    if first.eq_ignore_ascii_case("please") {
        first = words.next()?;
    }
    let verb = first.to_ascii_lowercase();
    let following = words
        .next()?
        .trim_end_matches([',', ':'])
        .to_ascii_lowercase();
    match (verb.as_str(), following.as_str()) {
        ("repeat", "after")
            if words
                .next()?
                .trim_end_matches([',', ':'])
                .eq_ignore_ascii_case("me") => {}
        ("repeat" | "say", "exactly") | ("quote", "me") | ("echo", "back") => {}
        _ => return None,
    }
    let first_value = words.next()?;
    Some(&goal[first_value.as_ptr() as usize - goal.as_ptr() as usize..])
}

fn tokens(raw: &str) -> String {
    let mut key = String::new();
    for c in raw.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            key.push(c)
        } else if !matches!(c, '\'' | '’') && !key.ends_with(' ') && !key.is_empty() {
            key.push(' ')
        }
    }
    key.truncate(key.trim_end().len());
    key
}

fn peeled(mut s: &str) -> &str {
    const LEADS: &[&str] = &[
        "you just said ",
        "you said ",
        "you asked me to ",
        "you asked ",
        "youre asking ",
        "you are asking ",
        "what you said was ",
        "i heard you say ",
        "i heard ",
        "your question is ",
        "your request is ",
        "the user said ",
        "user ",
        "assistant ",
        "burnos ",
        "okay ",
        "ok ",
        "sure ",
        "of course ",
        "got it ",
        "please ",
    ];
    for _ in 0..4 {
        let Some(rest) = LEADS.iter().find_map(|p| s.strip_prefix(p)) else {
            break;
        };
        s = rest;
    }
    s
}

fn mirrored(goal: &str, answer: &str) -> bool {
    // Compare every token, not just the first pronoun. A different verb,
    // qualifier, number or negation may be a real answer.
    fn reflected(s: &str) -> impl Iterator<Item = &str> {
        s.split_whitespace()
            .flat_map(|w| match w {
                "i" | "me" | "we" | "us" => ["you", ""],
                "am" => ["are", ""],
                "my" | "our" => ["your", ""],
                "mine" | "ours" => ["yours", ""],
                "im" | "youre" => ["you", "are"],
                "ive" | "youve" => ["you", "have"],
                "ill" | "youll" => ["you", "will"],
                _ => [w, ""],
            })
            .filter(|s| !s.is_empty())
    }
    goal.split_whitespace().any(|t| {
        matches!(
            t,
            "i" | "im" | "ive" | "ill" | "my" | "me" | "our" | "we" | "mine" | "ours"
        )
    }) && reflected(goal).eq(reflected(answer))
}

// A recognizer and a decoder may render the same number differently.
// Compare complete words. Never erase a change to a number, sign or unit.
fn spoken_numbers(a: &str, b: &str) -> bool {
    if !a.bytes().chain(b.bytes()).any(|c| c.is_ascii_digit()) {
        return false;
    }
    let mut left = a.split_whitespace();
    let mut right = b.split_whitespace();
    loop {
        match (left.next(), right.next()) {
            (Some(l), Some(r)) if l == r => continue,
            (Some(l), Some(r))
                if l.as_bytes()[0].is_ascii_digit() != r.as_bytes()[0].is_ascii_digit()
                    && crate::tools::number(l)
                        .is_some_and(|n| Some(n) == crate::tools::number(r)) =>
            {
                continue;
            }
            (None, None) => return true,
            _ => return false,
        }
    }
}

/// The exact same positive naming statement supports both referent lookup
/// and the speaker check. The caller normalizes punctuation and casing first.
pub(crate) fn named(text: &str) -> Option<(&str, &str)> {
    let own = text.strip_prefix("my ")?;
    let (item, name) = [" is named ", " is called ", "s name is ", " name is "]
        .iter()
        .find_map(|sep| own.split_once(sep))?;
    if !(1..=5).contains(&item.split_whitespace().count())
        || !(1..=5).contains(&name.split_whitespace().count())
        || !item
            .chars()
            .chain(name.chars())
            .all(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-'))
        || text.split_whitespace().any(|word| {
            matches!(
                word,
                "and" | "or" | "maybe" | "not" | "never" | "if" | "but" | "instead" | "might"
            )
        })
    {
        return None;
    }
    Some((item, name))
}

// Some decoders add a clause to a copied statement, or exchange "is
// named" for the possessive form. Never match a partial word, a changed
// quantity, a different name or a sentence spoken from a new perspective.
fn appropriated(source: &str, answer: &str) -> bool {
    if !matches!(
        source.split_whitespace().next(),
        Some("i" | "im" | "ive" | "my" | "we" | "our")
    ) {
        return false;
    }
    if source.split_whitespace().count() >= 4
        && let Some(extra) = answer.strip_prefix(source)
        && [
            " and ",
            " which ",
            " because ",
            " especially ",
            " so ",
            " its ",
            " thats ",
            " but ",
        ]
        .iter()
        .any(|s| extra.starts_with(s))
    {
        return true;
    }
    let Some((item, name)) = named(source) else {
        return false;
    };
    let clause = answer.split_once(" and ").map_or(answer, |(head, _)| head);
    named(clause) == Some((item, name))
}

/// Respond to a personal introduction only when the model returned the
/// speaker's own fact without a useful sentence of its own. Use the original
/// spelling. Never substitute a name pulled from a completion or prior chat.
pub(crate) fn name_follow_up(goal: &str, answer: &str) -> Option<String> {
    if goal.len() > 180 || !goal.trim_start().to_ascii_lowercase().starts_with("my ") {
        return None;
    }
    let normalized = normal(goal);
    let (_, name) = named(&normalized)?;
    if !crate::harness::is_statement(goal) || !copied_request(goal, answer) {
        return None;
    }
    let raw = goal.trim_end().trim_end_matches(['.', '!', ',', ':']);
    let name_at = raw
        .rmatch_indices(char::is_whitespace)
        .nth(name.split_whitespace().count().checked_sub(1)?)?
        .0;
    let original = raw[name_at..].trim_start();
    if original.len() > 64
        || normal(original) != name
        || !original
            .chars()
            .all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '’' | '\''))
    {
        return None;
    }
    Some(format!("What inspired the name {original}?"))
}

fn matches_copy(goal: &str, answer: &str, older: bool) -> bool {
    if goal.is_empty() || answer.is_empty() {
        return false;
    }
    let a = peeled(goal);
    let b = peeled(answer);
    let count = b.split_whitespace().count();
    if older
        && count < 3
        && !(count == 2
            && matches!(
                a.split_whitespace().next(),
                Some(
                    "open"
                        | "close"
                        | "click"
                        | "write"
                        | "launch"
                        | "show"
                        | "run"
                        | "start"
                        | "send"
                        | "type"
                )
            ))
    {
        return false;
    }
    if count >= 3
        && [" right now", " please", " nice", " got it", " okay"]
            .iter()
            .filter_map(|suffix| b.strip_suffix(suffix))
            .any(|core| a == core || mirrored(a, core))
    {
        return true;
    }
    if a == b
        || same_answer(a, b)
        || mirrored(a, b)
        || appropriated(a, b)
        || (count >= 3 && spoken_numbers(a, b))
    {
        return true;
    }
    // A short name change after a long shared subject can clear the
    // similarity threshold. The two explicit name records still disagree.
    if let (Some(first), Some(second)) = (named(a), named(b))
        && first != second
    {
        return false;
    }
    // Substrings catch a truncated recollection. Require word boundaries
    // and enough text that a concise factual answer remains valid.
    if count >= 4
        && a.len() > b.len()
        && a.match_indices(b).any(|(i, _)| {
            (i == 0 || a.as_bytes()[i - 1] == b' ')
                && a.as_bytes().get(i + b.len()).is_none_or(|&v| v == b' ')
        })
    {
        return true;
    }
    // Bound worst-case LCS work, and never mistake new numbers or words
    // such as "not" for a tiny correction to an otherwise identical copy.
    if count < 4 || a.len().max(b.len()) > 512 || a.len().min(b.len()) < 16 {
        return false;
    }
    let changed = b
        .split_whitespace()
        .filter(|w| !a.split_whitespace().any(|v| v == *w));
    if changed.clone().any(|w| {
        w.chars().any(char::is_numeric)
            || matches!(
                w,
                "not" | "no" | "never" | "yes" | "dont" | "wont" | "cant" | "isnt"
            )
    }) {
        return false;
    }
    if changed.take(2).count() > 1 {
        return false;
    }
    similarity::sequence_similarity_at_least(a, b, 0.925)
}

pub(crate) fn copied_request(request: &str, answer: &str) -> bool {
    literal(request).is_none() && matches_copy(&tokens(request), &tokens(answer), false)
}

fn recall(goal: &str) -> bool {
    let key = normal(goal);
    literal(goal).is_some()
        || [
            "what did i ",
            "what was my ",
            "what have i ",
            "what is my ",
            "whats my ",
            "do you remember ",
            "repeat ",
            "read back ",
            "quote ",
            "remind me ",
            "translate ",
            "rephrase ",
            "summarize what i ",
            "spell ",
        ]
        .iter()
        .any(|p| key.starts_with(p))
}

// A direct factual question may require words from a matching statement.
// Only grant that exception for a topic shared with the specific source.
// It never changes the independent check against the current utterance.
pub(crate) fn fact_question(goal: &str, source: &str) -> bool {
    let question = normal(goal);
    let plain = question
        .strip_prefix("can you tell me ")
        .unwrap_or(&question);
    (matches!(
        plain.split_whitespace().next(),
        Some("what" | "whats" | "which" | "when" | "whens" | "where" | "wheres" | "who" | "whos")
    ) || plain.starts_with("how many ")
        || plain.starts_with("how much ")
        || plain.starts_with("how long "))
        && crate::memory::pertinent(plain, source)
}
fn answers_fact(goal: &str, source: &str, answer: &str) -> bool {
    let asked = tokens(goal);
    fact_question(goal, source)
        && !answer.contains('?')
        && crate::harness::is_statement(answer)
        && !copied_request(goal, answer)
        && answer.len() <= 320
        && tokens(answer)
            .split_whitespace()
            .any(|a| a.len() > 1 && !asked.split_whitespace().any(|b| b == a))
}

pub(crate) fn prior<'a>(goal: &str, answer: &str, sources: impl Iterator<Item = &'a str>) -> bool {
    if recall(goal) {
        return false;
    }
    let key = tokens(answer);
    if !key.contains(' ') {
        return false;
    }
    sources
        .take(96)
        .any(|s| matches_copy(&tokens(s), &key, true) && !answers_fact(goal, s, answer))
}

// The first complete clause has to satisfy the same checks as a final
// response. Also hold back partial readings of a longer user utterance.
pub(crate) fn opening<'a>(
    goal: &str,
    phrase: &str,
    sources: impl Iterator<Item = &'a str>,
) -> bool {
    let answer = tokens(phrase);
    let a = peeled(&answer);
    if a.is_empty() || recall(goal) {
        return false;
    }
    let source = tokens(goal);
    if peeled(&source).starts_with(a) || matches_copy(&source, &answer, false) {
        return false;
    }
    !sources.take(96).any(|raw| {
        let s = tokens(raw);
        ((a.contains(' ') && peeled(&s).starts_with(a)) || matches_copy(&s, &answer, true))
            && !answers_fact(goal, raw, phrase)
    })
}

/// A tiny addition to the preceding answer can slip past exact string
/// checks. Require enough words to avoid penalizing short factual replies.
pub(crate) fn recycled(previous: &str, next: &str) -> bool {
    // Tokenization drops signs and decimal/time separators. Compare whole
    // quantities before accepting even a punctuation-insensitive exact match.
    fn quantities(s: &str) -> impl Iterator<Item = &str> {
        s.split_whitespace()
            .filter(|word| word.chars().any(char::is_numeric))
            .map(|word| {
                word.trim_start_matches(['"', '“'])
                    .trim_end_matches(['.', ',', '!', '?', ':', ';', '"', '”'])
            })
    }
    // A one-word edit can change the answer without changing many letters.
    // Use the same spoken cardinals as the voice command parser.
    fn markers(s: &str) -> impl Iterator<Item = &str> {
        const MARKERS: &[&str] = &[
            "yes", "no", "not", "never", "without", "cannot", "cant", "wont", "dont", "doesnt",
            "didnt", "isnt", "arent", "wasnt", "werent", "hasnt", "havent", "hadnt", "shouldnt",
            "couldnt", "wouldnt", "minus", "plus", "hundred", "thousand", "million",
        ];
        s.split_whitespace()
            .filter(|w| MARKERS.contains(w) || crate::tools::number(w).is_some())
    }
    let a = tokens(previous);
    let b = tokens(next);
    if a != b && (a.len().max(b.len()) > 512 || b.split_whitespace().count() < 6) {
        return false;
    }
    !a.is_empty()
        && quantities(previous).eq(quantities(next))
        && (a == b
            || (similarity::sequence_similarity_at_least(&a, &b, 0.90)
                && markers(&a).eq(markers(&b))))
}

/// Short answers such as “yes” or a number often legitimately recur.
/// Do not prime a new completion with two recycled sentences, including
/// when two different replies alternate. Keep all unrelated turns.
pub(super) fn looped(turns: &[Dialogue]) -> Vec<bool> {
    fn repeated(a: &Dialogue, b: &Dialogue) -> bool {
        a.reusable()
            && b.reusable()
            && a.hosted == b.hosted
            && a.answer.split_whitespace().take(3).count() == 3
            && b.answer.split_whitespace().take(3).count() == 3
            && !same_answer(&a.request, &b.request)
            && recycled(&a.answer, &b.answer)
    }
    let mut mask = vec![false; turns.len()];
    for i in 1..turns.len() {
        if repeated(&turns[i - 1], &turns[i]) {
            mask[i - 1..=i].fill(true);
        }
        if i >= 3 && repeated(&turns[i - 3], &turns[i - 1]) && repeated(&turns[i - 2], &turns[i]) {
            mask[i - 3..=i].fill(true);
        }
    }
    mask
}

pub(crate) fn usable(turn: &Dialogue, earlier: &[Dialogue]) -> bool {
    turn.reusable()
        && !copied_request(&turn.request, &turn.answer)
        && !prior(
            &turn.request,
            &turn.answer,
            earlier
                .iter()
                .rev()
                .filter(|t| !t.superseded)
                .map(|t| t.request.as_str()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_facts_are_not_first_person_voice_openings_or_future_examples() {
        for (request, answer) in [
            (
                "My telescope is named Comet.",
                "My telescope is named Comet, and it's a great tool for observing celestial objects.",
            ),
            ("My cat is named Pepper.", "My cat's name is Pepper."),
            ("My dog’s name is Lilac.", "My dog is called Lilac."),
            (
                "I’ve been thinking about telescopes lately.",
                "I've been thinking about telescopes lately, especially refractors.",
            ),
            (
                "I live in Rhode Island.",
                "I live in Rhode Island and enjoy walking on the coast.",
            ),
        ] {
            assert!(copied_request(request, answer), "{request} -> {answer}");
            assert!(!opening(request, answer, std::iter::empty()));
            let turn = Dialogue {
                request: request.into(),
                answer: answer.into(),
                ..Default::default()
            };
            assert!(!usable(&turn, &[]));
        }
        for (request, answer) in [
            ("My flight is at 9.", "My flight is at 9:30."),
            (
                "My cat is named Pepper.",
                "What made you choose the name Pepper?",
            ),
            ("My cat is named Pepper.", "Your cat is not named Pepper."),
            ("What is my telescope called?", "You called it Comet."),
            ("My train arrives at 7.", "Your train arrives at 7 or 8."),
            ("My dog is called Gem", "My dog is called Gemini."),
            (
                "Repeat after me, my cat is named Pepper.",
                "My cat is named Pepper.",
            ),
            ("My project", "My project timeline depends on testing."),
            ("How do I introduce myself?", "My name is Pat."),
        ] {
            assert!(!copied_request(request, answer), "{request} -> {answer}");
        }
    }

    #[test]
    fn distinguish_an_answer_from_an_utterance() {
        for (q, a) in [
            ("Open Discord", "Sure! You said, “Open DISCORD.”"),
            (
                "The workshop is called Cedar Circle and starts at nine.",
                "The workshop is called Cedar Circle and starts at 9.",
            ),
            ("okay, open discord", "Open Discord."),
            ("Open Discord", "Okay, open Discord right now."),
            (
                "My observatory is where I test my lens.",
                "Your observatory is where you test your lens. Nice!",
            ),
            (
                "I've been reading about quasars.",
                "You’ve been reading about quasars.",
            ),
            (
                "I am testing microphone quality.",
                "You're testing microphone quality!",
            ),
            ("I like sailing", "You like sailing."),
            (
                "My telescope is called Comet",
                "Your telescope is called Comet.",
            ),
            (
                "Could you help with a project for next week",
                "Could you help with the project for next week?",
            ),
            (
                "is the meeting on Friday afternoon or tomorrow morning",
                "is the meeting on Friday afternoon",
            ),
        ] {
            assert!(copied_request(q, a), "{q} => {a}")
        }
        for (q, a) in [
            ("How are you?", "I'm well."),
            ("What color is the blue whale?", "Blue."),
            (
                "My train arrives at 7 and I leave at 9.",
                "Your train arrives at 7 and you leave at 10.",
            ),
            ("I test my lens.", "You should not test your lens."),
            (
                "Is Paris in the United States?",
                "Paris is not in the United States.",
            ),
            ("Which page is next after page 10?", "Page 11."),
            (
                "The presentation starts at nine",
                "The presentation starts at 10.",
            ),
            ("What is Discord?", "Discord is a chat service."),
            ("Repeat after me: take a break", "take a break"),
        ] {
            assert!(!copied_request(q, a), "{q} => {a}")
        }
        assert_eq!(
            literal("Please say exactly: Red and BLUE."),
            Some("Red and BLUE.")
        );
    }
    #[test]
    fn factual_answers_may_quote_a_specific_relevant_statement() {
        let text = "The workshop is called Cedar Circle and starts at nine.";
        let answer = "The workshop is called Cedar Circle.";
        let question = "What is the name of the workshop?";
        assert!(!prior(question, answer, [text].into_iter()));
        assert!(opening(question, answer, [text].into_iter()));
        for q in [
            "Cedar.",
            "What time is the train?",
            "Tell me about workshops.",
            "Open Discord",
        ] {
            assert!(prior(q, answer, [text].into_iter()), "{q}");
            assert!(!opening(q, answer, [text].into_iter()), "{q}");
        }
        assert!(prior(
            "What is the next workshop?",
            "Open the workshop folder.",
            ["Open the workshop folder."].into_iter()
        ));
    }
    #[test]
    fn reject_the_first_ten_words_of_an_old_twelve_word_request() {
        const OLD: &str = "Silver balloons drift past the white fence near the river at sunset.";
        let first = "Silver balloons drift past the white fence near the river.";
        assert!(prior("Silver.", first, [OLD].into_iter()));
        assert!(!opening(
            "Silver.",
            "Silver balloons drift past,",
            [OLD].into_iter()
        ));
        assert!(!prior(
            "What did I say about silver?",
            first,
            [OLD].into_iter()
        ));
        assert!(!prior(
            "What color were they?",
            "Silver.",
            [OLD].into_iter()
        ));
        let mut p = crate::store::Profile::default();
        for (q, a) in [
            (OLD, OLD),
            ("Silver.", first),
            ("What is a balloon?", "An inflatable bag."),
        ] {
            p.remember_turn(Dialogue {
                request: q.into(),
                answer: a.into(),
                ..Default::default()
            });
        }
        assert!(prior(
            "Discord?",
            "Open Discord.",
            ["Open Discord."].into_iter()
        ));
        assert!(recycled(
            "A good way to focus is to stay calm and take a few deep breaths before starting.",
            "A good way to focus is to take a few deep breaths before starting."
        ));
        assert_eq!(p.history.len(), 3);
        assert_eq!(p.recent_chat().len(), 1);
    }

    #[test]
    fn recycled_catches_near_duplicates_and_respects_digit_and_short_boundaries() {
        let base =
            "A good way to focus is to stay calm and take a few deep breaths before starting.";
        let near =
            "A good way to focus is to stay calm and take a few deep breaths before starting now.";
        assert!(recycled(base, near));
        // Distinct numeric answers must not be collapsed as recycled.
        assert!(!recycled(
            "The workshop starts at 9 o'clock in the main hall.",
            "The workshop starts at 10 o'clock in the main hall."
        ));
        // Exact short repeat is caught, while distinct short replies (<6 words) are preserved.
        assert!(recycled("Four.", "Four!"));
        assert!(!recycled("I can help.", "I can try."));
    }

    #[test]
    fn recycled_distinguishes_quantities_and_negation_from_fillers() {
        for (a, b) in [
            ("nine", "five"),
            ("9", "10"),
            ("1.25", "12.5"),
            ("-3", "3"),
            (".5", "5"),
            ("2:50", "2.50"),
            ("two hundred", "two thousand"),
            ("available", "not available"),
            ("is ready", "isn’t ready"),
        ] {
            let first = format!("The updated morning workshop schedule says {a}.");
            let second = format!("The updated morning workshop schedule says {b}.");
            assert!(!recycled(&first, &second), "{a} → {b}");
            assert!(!recycled(&second, &first), "{b} → {a}");
        }
        assert!(recycled(
            "The morning workshop starts at nine.",
            "The morning workshop starts at nine now!"
        ));
        assert!(recycled("We need 3.", "We need 3!"));
    }

    #[test]
    fn repro_reject_multi_pronoun_mirrors_and_filler_echoes() {
        let cases = [
            (
                "My telescope is called Comet and I use it every night.",
                "Your telescope is called Comet and you use it every night.",
            ),
            ("Open Discord", "Okay, open Discord right now."),
            (
                "My favorite animal is a blue whale.",
                "Your favorite animal is a blue whale, nice!",
            ),
        ];
        let missed: Vec<_> = cases
            .into_iter()
            .filter(|(q, a)| !copied_request(q, a))
            .collect();
        assert!(
            missed.is_empty(),
            "Expected copied_request() to catch mirrored/filler echoes, but missed: {missed:?}"
        );
    }
}
