//! Answer from observed counters. This view never sends a model request.
use super::*;
use crate::usage::Usage;

fn show(card: Card, label: String, usage: Usage) -> Reply {
    let last = usage.last;
    let kind = if last.window.is_some() {
        "Local"
    } else {
        "Cloud"
    };
    let calls = if usage.calls == 1 { "call" } else { "calls" };
    let mut rows = vec![
        ("Usage", label.clone()),
        ("Model", format!("{kind} · {} {calls}", usage.calls)),
        ("All inputs", format!("{} tokens", usage.input)),
        ("Generated", format!("{} tokens", usage.output)),
    ];
    let mut text = format!(
        "{label}. Across {} {kind} model {calls}, {} input and {} output tokens.",
        usage.calls, usage.input, usage.output
    );
    if let Some(n) = usage.cached {
        rows.push(("Reused input", format!("{n} tokens")));
        if n > 0 {
            text.push_str(&format!(" {n} input tokens were reused."));
        }
    }
    let hint = if let Some(w) = last.window {
        rows.push((
            "Last prompt",
            format!("{} of {} tokens", last.input, w.capacity),
        ));
        rows.push(("Reply budget", format!("{} tokens", w.reserve)));
        text.push_str(&format!(
            " The last prompt used {} of {} tokens.",
            last.input, w.capacity
        ));
        "Reused tokens are included in the input count."
    } else {
        rows.push(("Last prompt", format!("{} tokens", last.input)));
        "Provider counts for completed replies. Billing may differ."
    };
    let mut r = Reply::new(card, text);
    r.view = View::Facts { rows, hint };
    r
}

impl Harness {
    pub(super) fn task_usage(&self, job: &Job) -> Reply {
        let label = format!("Task {} · attempt {}", job.id, job.run);
        if let Some(usage) = job.usage {
            return show(Card::Task, label, usage);
        }
        let detail = if job.role == Role::Terminal {
            "BurnOS ran a terminal command without calling a model. A separate follow-up has its own task."
        } else if job.direct {
            "This used a direct tool. BurnOS used no model tokens for this attempt."
        } else if job.status == Status::Running {
            "No completed model call yet."
        } else if job.provider.is_some() {
            "I have no confirmed provider counts for this attempt."
        } else {
            "I have no recorded model counts for this attempt."
        };
        Reply::new(Card::Task, format!("{label}. {detail}"))
    }
    pub(super) fn chat_usage(&self) -> Reply {
        let p = self.profile();
        let grant = self.providers.chat.as_ref().map(|route| route.grant);
        let last = p
            .active_chat()
            .iter()
            .rev()
            .find(|d| d.this_launch && d.hosted == grant && !d.superseded);
        if let Some(usage) = last.and_then(|d| d.usage) {
            return show(
                Card::Conversation,
                format!("Conversation {} · last reply", p.conversation),
                usage,
            );
        }
        Reply::new(
            Card::Conversation,
            match (grant, last) {
                (Some(_), Some(_)) => {
                    "The provider didn't report usable token counts for the last reply."
                }
                (Some(_), None) => {
                    "There’s no completed reply in this conversation for the current cloud approval."
                }
                (None, _) => {
                    "No recorded local reply in this conversation since launch. For an agent, say show task one usage."
                }
            },
        )
    }
}
