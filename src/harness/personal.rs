//! Personal recall needs a source, including when the decoder is unavailable.
//! Only match a narrow question and an affirmative, first-person statement.
//! Keep the speaker's wording rather than letting a small model guess a value.
use super::{clip, normal, sensitive};

#[derive(Debug, Clone)]
pub(super) struct Question {
    pub topic: String,
    pub preference: bool,
    starts: Vec<String>,
}

impl Question {
    pub fn parse(line: &str) -> Option<Self> {
        let original = line;
        let remembered = ["what did i tell you my ", "what did i say my "]
            .iter()
            .find_map(|s| line.strip_prefix(s))
            .and_then(|v| v.strip_suffix(" is").or_else(|| v.strip_suffix(" was")))
            .map(|v| format!("what is my {v}"));
        let line = remembered.as_deref().unwrap_or(line);
        let line = line.strip_prefix("do you remember ").unwrap_or(line);
        let line = line
            .replace("favourite", "favorite")
            .replace("colour", "color");
        let q = line.as_str();
        let own = |topic: &str, starts: &[&str]| Self {
            topic: topic.into(),
            preference: false,
            starts: starts.iter().map(|s| (*s).into()).collect(),
        };
        let preference = ["what ", "which "]
            .iter()
            .find_map(|p| q.strip_prefix(p))
            .and_then(|rest| {
                rest.strip_suffix(" do i prefer")
                    .or_else(|| rest.strip_suffix(" do i like"))
            })
            .map(|subject| {
                subject
                    .strip_prefix("kind of ")
                    .or_else(|| subject.strip_prefix("type of "))
                    .unwrap_or(subject)
            })
            .or_else(|| {
                [
                    "how do i like my ",
                    "how do i prefer my ",
                    "how do i prefer ",
                    "how do i take my ",
                    "what do i add to my ",
                    "what do i put in my ",
                ]
                .iter()
                .find_map(|p| q.strip_prefix(p))
            });
        if let Some(topic) = preference
            && !topic.is_empty()
            && topic.split_whitespace().count() <= 5
            && topic
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-'))
        {
            let mut question = own(
                topic,
                &[
                    "i prefer ",
                    "i like ",
                    "i take my ",
                    "i add ",
                    "i put ",
                    "my favorite ",
                ],
            );
            question.preference = true;
            return Some(question);
        }
        match q {
            "where do i live" | "where i live" => {
                return Some(own("I live", &["i live in ", "i live near ", "i live at "]));
            }
            "where am i from" | "where im from" => {
                return Some(own("I am from", &["im from ", "i am from "]));
            }
            "what do i do for work" | "what is my job" | "whats my job" => {
                return Some(own(
                    "my job",
                    &["my job is ", "i work as ", "i work at ", "im employed as "],
                ));
            }
            "what do i prefer" | "what i prefer" => return Some(own("I prefer", &["i prefer "])),
            "what is my name" | "whats my name" | "do you know my name" | "my name"
                if original != "my name" =>
            {
                return Some(own(
                    "my name",
                    &["my name is ", "im called ", "i am called "],
                ));
            }
            _ => {}
        }
        let subject = [
            "whats the name of my ",
            "what is the name of my ",
            "what did i name my ",
            "what do i call my ",
            "what is my ",
            "whats my ",
            "what color is my ",
            "what was my ",
            "when is my ",
            "whens my ",
            "what my ",
        ]
        .iter()
        .find_map(|prefix| q.strip_prefix(prefix))?;
        let has_name = q.contains("name of my ")
            || q.contains("i name my ")
            || q.contains("i call my ")
            || subject.ends_with(" called")
            || subject.ends_with(" named")
            || (subject.ends_with(" name")
                && !matches!(
                    subject,
                    "middle name" | "last name" | "first name" | "preferred name"
                ));
        let topic = if has_name {
            subject
                .strip_suffix(" named")
                .or_else(|| subject.strip_suffix(" called"))
                .or_else(|| subject.strip_suffix("s name"))
                .or_else(|| subject.strip_suffix(" name"))
                .unwrap_or(subject)
        } else if q.starts_with("what color is my ")
            || subject.starts_with("favorite ")
            || matches!(
                subject,
                "name"
                    | "nickname"
                    | "birthday"
                    | "birth date"
                    | "hometown"
                    | "home town"
                    | "occupation"
                    | "middle name"
                    | "last name"
                    | "first name"
                    | "preferred name"
                    | "preferred language"
                    | "timezone"
                    | "time zone"
                    | "pronouns"
                    | "anniversary"
                    | "shoe size"
            )
        {
            subject
        } else {
            return None;
        };
        if topic.is_empty()
            || topic.split_whitespace().count() > 6
            || !topic
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-'))
        {
            return None;
        }
        let root = format!("my {topic}");
        let starts = if has_name {
            vec![
                format!("{root} is named "),
                format!("{root} is called "),
                format!("{root} was named "),
                format!("{root} was called "),
                format!("{root}s name is "),
                format!("{root} name is "),
                format!("i named {root} "),
                format!("i call {root} "),
            ]
        } else {
            vec![
                format!("{root} is "),
                format!("{root} was "),
                format!("{root} are "),
            ]
        };
        Some(Self {
            topic: root,
            preference: false,
            starts,
        })
    }
    pub fn matches(&self, statement: &str) -> bool {
        if !declarative(statement) {
            return false;
        }
        let s = normal(statement)
            .replace("favourite", "favorite")
            .replace("colour", "color");
        let s = ["actually ", "correction ", "remember that "]
            .iter()
            .find_map(|p| s.strip_prefix(p))
            .unwrap_or(&s);
        if self.preference && !crate::memory::contains_topic(&self.topic, s) {
            return false;
        }
        self.starts.iter().any(|p| {
            s.strip_prefix(p).is_some_and(|rest| {
                !rest.is_empty()
                    && !["not ", "never ", "no longer ", "maybe "]
                        .iter()
                        .any(|neg| rest.starts_with(neg))
            })
        })
    }
    pub fn answer(&self, statement: Option<&str>) -> String {
        statement.map_or_else(|| if self.topic=="my name" {
            "I don't know your name yet. Say remember that my name is, followed by your name.".into()
        } else {"I don't know that yet. You can tell me or say remember that.".into()},
        |s|format!("You told me, “{}.”",clip(s.trim().trim_end_matches(['.','!']),240)))
    }
}

/// A question or an instruction to the assistant is not personal testimony.
pub(crate) fn declarative(text: &str) -> bool {
    // Preserve the contraction before normal() strips apostrophes.
    let s = normal(
        &text
            .replace('’', "'")
            .to_lowercase()
            .replace("we're ", "we are "),
    );
    !s.is_empty()
        && !matches!(s.as_str(), "cancel" | "never mind" | "nevermind")
        && !text.contains('?')
        && !sensitive(text)
        && !matches!(
            s.split_whitespace().next(),
            Some(
                "what"
                    | "whats"
                    | "where"
                    | "when"
                    | "whens"
                    | "why"
                    | "which"
                    | "how"
                    | "who"
                    | "whos"
                    | "can"
                    | "could"
                    | "will"
                    | "would"
                    | "should"
                    | "might"
                    | "does"
                    | "do"
                    | "did"
                    | "is"
                    | "are"
                    | "was"
                    | "were"
                    | "have"
                    | "has"
                    | "tell"
                    | "show"
                    | "forget"
                    | "remember"
                    | "confirm"
                    | "ignore"
                    | "repeat"
                    | "please"
                    | "run"
                    | "open"
            )
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_person_only_and_no_guessing() {
        assert!(declarative("We're organizing a workshop."));
        assert!(declarative("We’re organizing a workshop."));
        assert!(!declarative("Were they organizing a workshop"));
        for (q, yes, no) in [
            (
                "What is my cat called?",
                "My cat is named Pepper.",
                "What is my cat called?",
            ),
            (
                "What's my dog's name?",
                "My dog's name is Saffron.",
                "My dog is not Luna.",
            ),
            (
                "What is my dog called?",
                "My dog is named Amber.",
                "My dog is brown.",
            ),
            (
                "What colour is my notebook?",
                "my notebook is cobalt",
                "Your notebook is green",
            ),
            (
                "What's my favourite colour?",
                "My favorite color is mauve.",
                "My favorite song is blue",
            ),
            (
                "What is my name?",
                "My name is Jordan.",
                "My name is Jordan?",
            ),
            ("Where do I live?", "I live in Paris.", "Do I live in Paris"),
            (
                "Which bike do I prefer?",
                "I prefer mountain bikes.",
                "I prefer black tea.",
            ),
            (
                "How do I take my tea?",
                "I like tea with milk.",
                "I like steak.",
            ),
            (
                "What kind of car do I like?",
                "I prefer small cars.",
                "I dislike cars.",
            ),
        ] {
            let query = Question::parse(&normal(q)).unwrap();
            assert!(query.matches(yes), "{q}");
            assert!(!query.matches(no), "{q}");
        }
        for q in [
            "name my cat",
            "what is my code doing",
            "what is a cat",
            "what should my dog's name be",
            "what is my next step",
        ] {
            assert!(Question::parse(q).is_none(), "{q}");
        }
    }
}
