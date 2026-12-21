//! User-selected text only. Never read the clipboard or the rest of the
//! document. Every spoken question obtains the current selection anew.
use super::*;
impl Harness {
    pub(super) fn selection_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let prompt = match line {
            "read my selection"
            | "read the selection"
            | "read the selected text"
            | "read selected text"
            | "read what i selected"
            | "read what i highlighted"
            | "read this selection" => None,
            "summarize my selection"
            | "summarize the selection"
            | "summarize the selected text"
            | "summarize what i selected"
            | "summarize this selection"
            | "summarize what i highlighted" => Some("Summarize this passage.".to_string()),
            "explain my selection" | "explain what i selected" | "explain the selected text" => {
                Some("Explain this passage in plain language.".to_string())
            }
            _ => {
                if let Some(q) = suffix(
                    line,
                    &[
                        "ask my selection ",
                        "ask the selected text ",
                        "in the selected text ",
                        "according to the selected text ",
                    ],
                ) {
                    Some(recall::spoken_tail(raw, q))
                } else {
                    return Ok(None);
                }
            }
        };
        self.read_selection(prompt)
    }
    pub(in crate::harness) fn read_selection(
        &mut self,
        prompt: Option<String>,
    ) -> Result<Option<Reply>> {
        self.stop_chat()?;
        self.clear_desktop_readback();
        let selected = self.desktop.selected_text()?;
        if sensitive(&normal(&selected)) || self.providers.contains_key(&selected) {
            return Err(
                "That selection may contain credentials. Select only the text you want to read."
                    .into(),
            );
        }
        let Some(question) = prompt else {
            return Ok(Some(Reply::new(
                Card::Desktop,
                format!("Selected text.\n{selected}"),
            )));
        };
        if crate::web::flagged(&selected) {
            return Err("That selection contains hidden text or instructions for an assistant. Choose a different passage.".into());
        }
        if question.len() > 512
            || question.trim().is_empty()
            || sensitive(&normal(&question))
            || self.providers.contains_key(&question)
        {
            return Err("Ask a short question without credentials.".into());
        }
        self.isolated_answer(&question, Some((interruption::Source::Selection, selected)))
            .map(Some)
    }
}
