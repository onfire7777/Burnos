//! Separate command words from literal goals. Only the control phrase is
//! folded for matching. Names, model instructions and file paths retain case.
use super::*;

pub(super) enum Launch {
    One { goal: String, local: bool },
    Pair { goals: [String; 2], local: bool },
}

const HELP: &str = "Say start two local agents, one to count files and one to list files.";

pub(super) fn launch(line: &str, raw: &str) -> Result<Option<Launch>> {
    // Do not strip a trailing "now" or "please" from someone's goal.
    let polite = commands::polite(line);
    let head = line.find(polite).map_or(line, |n| &line[n..]);
    if let Some(s) = suffix(head, &["start ", "ask ", "launch ", "run "])
        && let Some(s) = suffix(s, &["two ", "2 "])
        && let Some(rest) = ["agents", "subagents", "sub agents"].iter().find_map(|p| {
            s.strip_prefix("local ")
                .unwrap_or(s)
                .strip_prefix(p)
                .filter(|r| !r.starts_with(char::is_alphanumeric))
        })
    {
        let rest = rest.trim_start_matches([' ', '.', ':', '-']);
        let goals = suffix(
            rest,
            &["one to ", "1 to ", "the first to ", "first to ", "first "],
        )
        .ok_or(HELP)?;
        let markers = [
            "and one to",
            "and 1 to",
            "and the other to",
            "and the second to",
            "and another to",
            "and second",
            "second to",
            "second",
        ];
        let split = |s: &str| {
            s.match_indices(' ').find_map(|(n, _)| {
                let tail = &s[n + 1..];
                markers
                    .iter()
                    .find_map(|p| tail.strip_prefix(p)?.strip_prefix(' '))
                    .map(|b| (n, b.len()))
            })
        };
        let (n, len) = split(goals).ok_or(HELP)?;
        let second = &goals[goals.len() - len..];
        if split(second).is_some() {
            return Err(HELP.into());
        }
        let pair = recall::spoken_tail(raw, goals);
        let boundary = recall::spoken_tail(raw, &goals[n + 1..]);
        let a = pair
            .strip_suffix(&boundary)
            .ok_or(HELP)?
            .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | ',' | '—' | ';'));
        let first = normal(a);
        if first != normal(&goals[..n]) || first.is_empty() || second.is_empty() || first == second
        {
            return Err(HELP.into());
        }
        return Ok(Some(Launch::Pair {
            goals: [a.to_owned(), recall::spoken_tail(raw, second)],
            local: s.starts_with("local "),
        }));
    }
    let local = suffix(
        head,
        &[
            "start a local agent to ",
            "ask a local agent to ",
            "start a local subagent to ",
            "start a local sub agent to ",
        ],
    );
    let goal = local.or_else(|| {
        suffix(
            head,
            &[
                "start a subagent to ",
                "start a sub agent to ",
                "start an agent to ",
                "ask an agent to ",
                "delegate ",
                "create a task to ",
                "start a task to ",
                "work on ",
                "in the background ",
                "start an agent for ",
            ],
        )
    });
    Ok(goal.map(|goal| Launch::One {
        goal: recall::spoken_tail(raw, goal),
        local: local.is_some(),
    }))
}
