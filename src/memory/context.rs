//! Keep the ranked server results and profile entries that actually fit a
//! spoken turn. This runs after access checks. Explicit searches still get
//! Mnemosyne's ranking and abstention unchanged.
use super::*;

// Conservative English plural matching for nouns in voice questions. Compare
// whole words only, so tea never matches team, teach or steak.
fn term(word: &str) -> String {
    if word.len() > 4 {
        if let Some(root) = word.strip_suffix("ies") {
            return format!("{root}y");
        }
        if ["sses", "xes", "ches", "shes"]
            .iter()
            .any(|s| word.ends_with(s))
        {
            return word[..word.len() - 2].into();
        }
    }
    if word.len() > 3
        && !["ss", "us", "is"].iter().any(|s| word.ends_with(s))
        && let Some(root) = word.strip_suffix('s')
    {
        return root.into();
    }
    word.into()
}

pub(super) fn terms(text: &str) -> Vec<String> {
    let text = normal(text);
    let mut words = Vec::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        const COMMON: &[&str] = &[
            "a", "an", "the", "of", "for", "to", "with", "in", "from", "at", "on", "by", "about",
            "and", "but", "or", "that", "this", "these", "those", "do", "does", "did", "is", "was",
            "are", "were", "will", "can", "could", "should", "would", "i", "im", "me", "my",
            "mine", "we", "us", "our", "it", "its", "you", "your", "they", "their", "them", "what",
            "whats", "which", "how", "where", "when", "who", "why", "tell", "say", "remember",
            "know", "please", "like", "prefer", "kind", "type", "have", "has", "want", "give",
            "make", "some", "more", "any", "another",
        ];
        if word.is_empty() || COMMON.contains(&word) {
            continue;
        }
        let key = term(word);
        if !words.contains(&key) {
            words.push(key);
        }
    }
    words
}

/// Relevance at search time may include a previous turn. A fragment on
/// its own cannot introduce a past transcript into a new prompt.
/// Address and length preferences are resolved separately.
pub(crate) fn pertinent(goal: &str, text: &str) -> bool {
    if goal.split_whitespace().count() < 2
        || !crate::harness::is_statement(text)
        || text.split_whitespace().count() < 2
    {
        return false;
    }
    let want = terms(goal);
    if want.is_empty() {
        return false;
    }
    let found = terms(text);
    want.iter()
        .any(|k| k.chars().count() >= 3 && found.contains(k))
}

pub(crate) fn contains_topic(topic: &str, text: &str) -> bool {
    let needed = terms(topic);
    let found = terms(text);
    !needed.is_empty() && needed.iter().all(|s| found.contains(s))
}

pub(super) fn relevant(query: &str, evidence: &mut Vec<Hit>, profile: Vec<Hit>) {
    // Keep Mnemosyne's evidence order for equal matches. Do not force the
    // newest preference onto unrelated questions simply because it exists.
    let focus = terms(query);
    let mut selected = Vec::new();
    for h in evidence.drain(..).chain(profile) {
        if h.kind == Origin::Proposal || !crate::harness::is_statement(&h.text) {
            continue;
        }
        let words = terms(&h.text);
        let overlap = focus.iter().filter(|w| words.contains(*w)).count();
        if overlap == 0 {
            continue;
        }
        if selected
            .iter()
            .any(|(_, prior): &(usize, Hit)| prior.id == h.id || prior.text == h.text)
        {
            continue;
        }
        selected.push((overlap, h));
    }
    selected.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    evidence.extend(selected.into_iter().take(8).map(|(_, h)| h));
}

/// When a whole question isn't supported, use the overlap solely to
/// formulate a narrower second question. The first answer is never evidence.
fn shared_subject(query: &str, text: &str) -> Option<Vec<String>> {
    const VAGUE: &[&str] = &[
        "named",
        "called",
        "favorite",
        "favourite",
        "current",
        "usual",
        "today",
        "tomorrow",
        "yesterday",
        "right",
        "earlier",
        "conversation",
        "remembered",
        "previous",
        "started",
        "always",
        "never",
        "think",
        "thought",
        "something",
        "anything",
        "thing",
        "answer",
        "question",
        "prefer",
        "color",
        "colour",
        "using",
        "please",
        "really",
        "would",
        "could",
        "should",
        "about",
        "similar",
        "again",
        "other",
        "first",
        "short",
        "detail",
        "different",
        "sometimes",
        "often",
        "having",
        "start",
        "after",
        "before",
        "while",
        "because",
        "someone",
        "where",
        "their",
        "those",
        "these",
        "there",
        "which",
        "whose",
        "doing",
        "going",
    ];
    let words = terms(text);
    let overlap = terms(query)
        .into_iter()
        .filter(|word| {
            word.chars().count() >= 5
                && word.chars().any(char::is_alphabetic)
                && !VAGUE.contains(&word.as_str())
                && words.contains(word)
        })
        .take(4)
        .collect::<Vec<_>>();
    (!overlap.is_empty()).then_some(overlap)
}

impl Server {
    pub(super) fn conversation_hits(&mut self, query: &str, args: Value) -> Result<Reply> {
        let result = self.invoke("search", args.clone())?;
        if result["abstained"] != true {
            return read_hits(result, false);
        }
        // One retry on a word actually spoken by the owner. Do not repeat
        // if there is no checked evidence, only an assertion or a homonym
        // of a short or common word. Keep the original actor, scope, budget
        // and matching source identity on the independent response.
        let candidates = result["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .take(12)
            .filter_map(|item| hit(item, false))
            .filter(|h| crate::harness::is_statement(&h.text) && Choice::parse(&h.text).is_none())
            .filter_map(|h| Some((h.id, shared_subject(query, &h.text)?)))
            .collect::<Vec<_>>();
        let Some((_, best)) = candidates
            .iter()
            .min_by_key(|(_, words)| std::cmp::Reverse(words.len()))
        else {
            return Ok(Reply::Hits(vec![]));
        };
        let narrow = best.join(" ");
        if narrow == normal(query) {
            return Ok(Reply::Hits(vec![]));
        }
        let mut args = args;
        args["query"] = json!(narrow);
        let retry = self.invoke("search", args)?;
        let mut hits = read_hits(retry, false)?;
        if let Reply::Hits(ref mut hits) = hits {
            hits.retain(|h| {
                candidates
                    .iter()
                    .any(|(id, words)| id == &h.id && words == best)
                    && contains_topic(&narrow, &h.text)
            });
        }
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn narrow_a_question_only_on_a_shared_topic() {
        let text = "My telescope is named Comet.";
        assert_eq!(
            shared_subject("Give me a case for the telescope", text),
            Some(vec!["telescope".into()])
        );
        assert_eq!(
            shared_subject("Tell me about the telescopes", text),
            Some(vec!["telescope".into()])
        );
        assert_eq!(shared_subject("Who named the first satellite?", text), None);
        assert_eq!(shared_subject("Explain telescopefish", text), None);
        assert_eq!(
            shared_subject(
                "I have a question about another thing",
                "Another thing I have is a book."
            ),
            None
        );
    }
    fn hit(id: &str, text: &str) -> Hit {
        Hit {
            id: id.into(),
            text: text.into(),
            created_at: "2026-10-01".into(),
            kind: Origin::Preference,
        }
    }
    #[test]
    fn distinct_topics_neither_crowd_each_other_out_nor_leak_into_general_chat() {
        let profile = vec![
            hit("a", "I prefer stories about sailing."),
            hit("b", "I prefer sports teams."),
            hit("c", "I prefer Earl Grey tea."),
            hit("d", "I prefer mountain bikes."),
            hit("e", "I prefer tea with milk."),
        ];
        for (query, expected) in [
            ("How do I take my tea with milk?", vec!["e", "c"]),
            ("Tell me a story", vec!["a"]),
            ("What kind of bike do I like?", vec!["d"]),
            ("How do you make steak?", vec![]),
            ("What is the capital of Japan?", vec![]),
        ] {
            let mut results = vec![profile[0].clone(), profile[2].clone()];
            relevant(query, &mut results, profile.clone());
            assert_eq!(
                results.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
                expected,
                "{query}"
            );
        }
        assert!(contains_topic("mountain bike", "I prefer mountain bikes."));
        assert!(!contains_topic("mountain bike", "I prefer a road bike."));
        assert!(!contains_topic("tea", "What's the team score?"));
    }
}
