//! Local equivalent of Reformed's context manager. Keep instructions and
//! current input whole. Retain complete recent exchanges, then make a
//! short, topic-aware recap from the original user statements. No second
//! model pass, persistent shadow transcript or inferred memory.
use super::{
    Brain, Dialogue, Prompt, Result,
    window::{Lease, Usage},
};
use crate::{
    memory,
    tools::{clip, normal},
};

const PROTECTED: usize = 2; // Reformed's four messages are two voice exchanges.
const NO_ROOM: &str =
    "The current request needs more room than the local model has. Try a shorter request.";

pub(super) fn recap<'a>(
    turns: impl Iterator<Item = &'a Dialogue>,
    goal: &str,
    focus: &str,
) -> Vec<String> {
    // Adapted from ContextCompressor::build_summary at 55c5449. Keep
    // speaker attribution. Repeated questions and earlier model speculation
    // are particularly bad few-shot examples for a small speech model.
    let mut lines = Vec::<(usize, u8, String)>::new();
    let explicit = normal(focus);
    for (position, d) in turns.enumerate() {
        let text = d.request.trim();
        // The rollover buffer contains the owner’s statement alone.
        if !d.eligible_text()
            || !crate::harness::is_statement(text)
            || text.split_whitespace().count() < 3
            || crate::store::mirror::literal(text).is_some()
            || crate::store::same_answer(text, goal)
        {
            continue;
        }
        let targeted = !explicit.is_empty() && memory::contains_topic(&explicit, text);
        if !targeted && goal.is_empty() && !explicit.is_empty() {
            continue;
        }
        let score = if targeted {
            3
        } else if memory::pertinent(goal, text) {
            2
        } else if goal.is_empty()
            || normal(text).starts_with("our goal ")
            || normal(text).starts_with("my goal ")
        {
            1
        } else {
            continue;
        };
        let line = clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), 180);
        if !lines.iter().any(|(_, _, s)| s == &line) {
            lines.push((position, score, line))
        }
    }
    lines.sort_by_key(|(i, score, _)| std::cmp::Reverse((*score, *i)));
    lines.truncate(3);
    // Most relevant first so dropping entries under pressure loses it last.
    lines.into_iter().map(|(_, _, line)| line).collect()
}

pub(super) struct Fit {
    pub header: String,
    pub ids: Vec<usize>,
    pub usage: Usage,
    pub excerpts: Vec<String>,
}

impl Brain {
    pub(super) fn fit_conversation(
        &self,
        prompt: &Prompt<'_>,
        limit: usize,
        lease: &Lease,
    ) -> Result<Fit> {
        let n = prompt.history.len();
        let render = |offset: usize, notes: &[String]| {
            let input;
            let question = if notes.is_empty() {
                prompt.question
            } else {
                let mut facts =
                    String::from("Earlier user statements, quoted as background only.\n");
                for text in notes.iter().rev() {
                    facts.push_str(&format!("{text:?}\n"))
                }
                input = format!("{facts}Current request:\n{}", prompt.question);
                &input
            };
            let (header, text) = Prompt {
                history: &prompt.history[offset..],
                question,
                ..*prompt
            }
            .local();
            (header, self.encode(&text))
        };
        let mut notes = recap(lease.earlier.iter(), &lease.goal, &lease.focus);
        let mut encoded = render(0, &notes);
        let original = encoded.1.len();
        let mut capacity = self.capacity.min(lease.target);
        let mut hard = capacity.saturating_sub(limit);
        // A preference limits carried history, never the owner's words.
        // A large single request may use the remaining model capacity.
        if original > hard {
            let needed = render(n, &[]).1.len().saturating_add(limit);
            if needed > self.capacity {
                return Err(NO_ROOM.into());
            }
            capacity = capacity.max(needed);
            hard = capacity.saturating_sub(limit);
        }
        let threshold = hard * 4 / 5;
        let compact = lease.should_compact(original, threshold, hard);
        let mut offset = 0;
        if compact {
            // Aim below the next warning band, instead of repeatedly evicting
            // just one exchange and discarding the whole prefix cache.
            let target = hard * 7 / 10;
            let protected = n.saturating_sub(PROTECTED);
            let mut hi = protected;
            let mut lo = 0;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if render(mid, &notes).1.len() <= target {
                    hi = mid
                } else {
                    lo = mid + 1
                }
            }
            offset = lo;
            notes = recap(
                lease.earlier.iter().chain(&prompt.history[..offset]),
                &lease.goal,
                &lease.focus,
            );
            encoded = render(offset, &notes);
            while encoded.1.len() > threshold && offset < protected {
                offset += 1;
                notes = recap(
                    lease.earlier.iter().chain(&prompt.history[..offset]),
                    &lease.goal,
                    &lease.focus,
                );
                encoded = render(offset, &notes);
            }
            while encoded.1.len() > hard && !notes.is_empty() {
                notes.pop();
                encoded = render(offset, &notes);
            }
            while encoded.1.len() > hard && offset < n {
                offset += 1;
                encoded = render(offset, &notes)
            }
        }
        let (header, ids) = encoded;
        if ids.len() > hard {
            return Err(NO_ROOM.into());
        }
        let usage = Usage {
            capacity,
            tokens: ids.len(),
            reserved: limit,
            recent: n - offset,
            excerpts: notes.len(),
            paused: !compact && original > threshold,
            reduced: original.saturating_sub(ids.len()),
            reused: 0,
        };
        Ok(Fit {
            header,
            ids,
            usage,
            excerpts: notes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::{self, window::Window};
    fn dialogue(q: &str, a: &str) -> Dialogue {
        Dialogue {
            request: q.to_owned(),
            answer: a.to_owned(),
            ..Default::default()
        }
    }
    #[test]
    fn recap_uses_user_evidence_without_commands_or_old_answers() {
        let items = [
            dialogue(
                "The workshop is called Cedar Circle and starts at nine.",
                "Fabricated output",
            ),
            dialogue("What is a workshop?", "irrelevant"),
            dialogue("Open the workshop folder", "never"),
            Dialogue {
                superseded: true,
                ..dialogue("We chose Red for the workshop.", "retired")
            },
            dialogue("My password is not for the workshop", "credential"),
            dialogue("The workshop is held on Monday.", "AP\u{200b}I_KEY=sample"),
        ];
        let recap = recap(items.iter(), "What is the name of the workshop?", "");
        assert_eq!(recap, vec![items[0].request.clone()]);
    }
    #[test]
    #[ignore = "requires BURNOS_QWEN"]
    fn pressure_keeps_speaker_and_current_question_while_reserving_output() -> Result<()> {
        let model = Brain::load(std::path::Path::new(
            &std::env::var_os("BURNOS_QWEN").unwrap(),
        ))?;
        let window = Window::default();
        let mut lease = window.lease();
        let goal = "What is the name of the workshop?";
        lease.goal = goal.into();
        lease.earlier = vec![
            dialogue(
                "We're planning a workshop for ten people next Thursday.",
                "OK",
            ),
            dialogue(
                "The workshop is called Cedar Circle and starts at nine.",
                "Thanks.",
            ),
        ];
        let mut history = vec![
            dialogue(
                "Is a triangle a polygon?",
                "Yes, a triangle is a polygon because it is a closed shape made up of straight lines.",
            ),
            dialogue(
                "Name a primary color.",
                "A primary color is red, blue, or yellow.",
            ),
            dialogue(
                "How many minutes are in an hour?",
                "An hour has 60 minutes.",
            ),
            dialogue(
                "How many weeks are in a year?",
                "A year has 12 months, so 12 weeks.",
            ),
        ];
        let prompt = Prompt {
            instruction: brain::TALK,
            history: &history,
            question: goal,
            background: false,
        };
        let answer = model.complete(&prompt, 112, || Ok(()), Some(&lease))?;
        let echoed = crate::store::mirror::prior(
            goal,
            &answer,
            lease.earlier.iter().map(|t| t.request.as_str()),
        );
        assert!(!echoed, "A grounded answer was rejected: {answer}");
        assert!(
            answer.to_ascii_lowercase().contains("cedar circle"),
            "Lost the workshop name: {answer}"
        );
        let stats = window.usage().unwrap();
        assert_eq!(stats.excerpts, 2);
        assert_eq!(stats.recent, 4);
        for i in 0..20 {
            history.insert(
                0,
                dialogue(
                    &format!("Row {i} {}", "long text ".repeat(16)),
                    &"older answer ".repeat(22),
                ),
            );
        }
        let prompt = Prompt {
            instruction: brain::TALK,
            history: &history,
            question: goal,
            background: false,
        };
        let Fit {
            ids: tokens,
            usage: stats,
            excerpts,
            ..
        } = model.fit_conversation(&prompt, 112, &lease)?;
        assert_eq!(stats.excerpts, excerpts.len());
        assert!(stats.reduced > 0 && stats.recent >= 2 && stats.recent < history.len());
        assert_eq!(stats.excerpts, 2);
        assert_eq!(tokens.len(), stats.tokens);
        assert!(stats.tokens + stats.reserved <= stats.capacity);
        assert!(tokens.ends_with(&model.encode(&format!(
            "{goal}<|im_end|>\n<|im_start|>assistant\n<think>\n\n</think>\n\n"
        ))));
        Ok(())
    }
}
