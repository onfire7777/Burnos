//! Bind explicit combinations of a source and an operation that a
//! single-label intent cannot express. No inferred paths or raw commands.
use super::*;
use crate::store::{
    LocalRead,
    plan::{Priority, Todo},
};

fn count_request(plain: &str) -> Option<&str> {
    let body = ["search ", "look through ", "search through "]
        .into_iter()
        .find_map(|prefix| {
            plain
                .strip_prefix(prefix)
                .and_then(|s| s.split_once(" for "))
        })?;
    if !matches!(
        body.0,
        "files"
            | "my files"
            | "the files"
            | "the project"
            | "this project"
            | "this workspace"
            | "the workspace"
            | "this repo"
            | "the repo"
    ) {
        return None;
    }
    let (query, action) = body.1.rsplit_once(" and ")?;
    if !matches!(
        action,
        "count them"
            | "count the matches"
            | "count the hits"
            | "tell me how many"
            | "count occurrences"
            | "count the occurrences"
    ) || query.is_empty()
        || query.len() > 200
        || query.split_whitespace().any(|word| {
            matches!(
                word,
                "and" | "then" | "before" | "after" | "except" | "without"
            )
        })
    {
        return None;
    }
    Some(query)
}

fn version_request(plain: &str) -> Option<tools::Manifest> {
    let source = if let Some((prefix, action)) = plain.split_once(" and ") {
        if !matches!(
            action,
            "tell me the package version"
                | "tell me the version"
                | "find the package version"
                | "tell me what the version is"
                | "get the version"
        ) {
            return None;
        }
        ["look inside ", "look in ", "check ", "read ", "open "]
            .into_iter()
            .find_map(|p| prefix.strip_prefix(p))?
    } else {
        [
            "whats the version in ",
            "whats the package version in ",
            "what version is in ",
            "what is the package version in ",
            "what is the version in ",
            "get the package version from ",
        ]
        .into_iter()
        .find_map(|p| plain.strip_prefix(p))?
    };
    tools::Manifest::named(source)
}

// Preserve names and punctuation in the middle of the utterance even
// when case folding or a wake phrase changes byte offsets.
fn checklist_title(plain: &str, raw: &str) -> Option<String> {
    let rest = plain.strip_prefix("add ")?;
    let (title, destination) = rest.rsplit_once(" to ")?;
    if !matches!(
        destination,
        "my checklist"
            | "the checklist"
            | "my to-do list"
            | "my todo list"
            | "my plan"
            | "the plan"
    ) || title.is_empty()
    {
        return None;
    }
    let source = recall::spoken_tail(raw, rest);
    let n = title.split_whitespace().count();
    let original = source
        .split_whitespace()
        .take(n)
        .collect::<Vec<_>>()
        .join(" ");
    Some(if normal(&original) == title {
        original
    } else {
        title.into()
    })
}

fn project_reference(plain: &str) -> &str {
    [
        " in this repo",
        " in this project",
        " in the project",
        " in the workspace",
        " in this workspace",
        " for me",
    ]
    .into_iter()
    .find_map(|s| plain.strip_suffix(s))
    .unwrap_or(plain)
}

impl Harness {
    pub(in crate::harness) fn project_request(
        &mut self,
        line: &str,
        raw: &str,
        decision: Option<&Prediction>,
    ) -> Result<Option<Reply>> {
        let plain = commands::polite(line);
        if discussion(line) || discussion(plain) {
            return Ok(None);
        }
        if let Some(term) = count_request(plain) {
            return self
                .local_worker(raw, LocalRead::CountMatches(term.into()))
                .map(Some);
        }
        if let Some(manifest) = version_request(plain) {
            return self
                .local_worker(raw, LocalRead::PackageVersion(manifest))
                .map(Some);
        }
        if let Some(title) = checklist_title(plain, raw) {
            let (action, review) = self.propose_todo(Todo::Create {
                title,
                description: None,
                priority: Priority::Medium,
            })?;
            return Ok(Some(self.review(action, review)));
        }
        // Keep ordinary requests on the learned route when it is loaded.
        if decision.is_some() {
            return Ok(None);
        }
        match project_reference(plain) {
            "check why the tests are failing"
            | "check why tests are failing"
            | "find out why the tests are failing"
            | "figure out why the tests failed" => self.project_goal(I::Test, None, plain),
            "open a shell" | "open a terminal" | "open the terminal" | "start a shell"
            | "open the shell" => self.project_goal(I::Terminal, None, plain),
            "have a helper count the files"
            | "have an agent count the files"
            | "ask a helper to count the files"
            | "ask an agent to count the files" => {
                self.local_worker(raw, LocalRead::Count).map(Some)
            }
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn compound_questions_require_the_speakers_whole_source_and_action() {
        assert!(count_request("search my files for logs and delete them and count them").is_none());
        assert!(version_request("read ../cargo.toml and tell me the version").is_none());
        assert!(version_request("check cargo.toml and tell me the version then run it").is_none());
        assert!(checklist_title("add a file to this folder", "").is_none());
        assert_eq!(
            checklist_title(
                "add ship burnos to my checklist",
                "Add ship BurnOS to my checklist!"
            )
            .unwrap(),
            "ship BurnOS"
        );
    }
}
