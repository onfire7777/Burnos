//! Exact removal starts only from the last user-visible memory source.
//! A spoken number is a position, never an identifier or a search query.
use super::*;

impl Harness {
    pub(super) fn forget_selection(&mut self, line: &str) -> Result<Option<Reply>> {
        let request = commands::polite(line);
        let (number, preference) = if matches!(
            request,
            "forget that"
                | "forget it"
                | "forget this"
                | "forget that memory"
                | "forget this memory"
                | "delete that memory"
                | "remove that memory"
                | "forget that preference"
        ) {
            (None, request.ends_with("preference"))
        } else if let Some(n) = suffix(
            request,
            &["forget memory ", "remove memory ", "delete memory "],
        ) {
            (Some(n), false)
        } else if let Some(n) = suffix(
            request,
            &[
                "forget preference ",
                "remove preference ",
                "delete preference ",
            ],
        ) {
            (Some(n), true)
        } else if matches!(
            request,
            "forget memory" | "forget preference" | "delete memory" | "remove memory"
        ) {
            return Err("Say show memories, then forget memory and its number.".into());
        } else {
            return Ok(None);
        };
        self.stop_chat()?;
        let selected = self.choose_hit(number, preference)?;
        let text = format!(
            "Forget this one source and its linked chat turns?\n“{}”\nOther mentions stay.",
            selected.text
        );
        Ok(Some(self.review(Action::EraseSelected(selected), text)))
    }

    pub(in crate::harness) fn erase_selected(&mut self, hit: memory::Hit) -> Result<Reply> {
        self.stop_chat()?;
        self.session.clear();
        self.stop_briefs(Some(&hit.id))?;
        self.request_memory(Op::EraseOne(hit), None, None)
    }

    pub(super) fn clear_linked(&mut self, prior: &memory::Hit) -> Result<()> {
        self.session.clear();
        self.memory.sources.clear();
        self.memory.clear_selection();
        self.readback = None;
        let p = self.data();
        let words = normal(&prior.text);
        let matching =
            |request: &str, answer: &str| normal(request) == words || normal(answer) == words;
        let linked = |j: &Job| {
            j.role == Role::Talk
                && (matching(&j.goal, &j.result)
                    || j.evidence
                        .iter()
                        .any(|line| line.ends_with(&prior.id[..12])))
        };
        p.history.retain(|turn| {
            !turn.source_ids.contains(&prior.id)
                && !matching(&turn.request, &turn.answer)
                && (!turn.source_ids.is_empty()
                    || !p
                        .jobs
                        .iter()
                        .any(|j| linked(j) && j.goal == turn.request && j.result == turn.answer))
        });
        p.jobs.retain(|j| !linked(j));
        p.new_conversation()?;
        self.store.save()
    }
}
