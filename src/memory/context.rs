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

fn terms(text: &str) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use super::*;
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
