//! A page number belongs to one immutable reader listing. A new listing
//! receives fresh numbers even if the host, order and labels look identical.
//! Navigation only consumes the already parsed URL of an enabled link.
use super::*;
const ASK: &str = "Say show page controls and use a number on the current card.";
const SNAPSHOTS: &[&str] = &[
    "show page controls on ",
    "list page controls on ",
    "inspect controls on ",
    "show the controls on website ",
];

fn list_request(line: &str) -> bool {
    matches!(
        line,
        "show page controls"
            | "show the page controls"
            | "list page controls"
            | "what can i click on this page"
            | "inspect this page"
            | "show browser snapshot"
            | "read page controls"
    )
}

fn control_request(line: &str) -> Option<&str> {
    suffix(
        line,
        &[
            "follow page control ",
            "open page control ",
            "click page control ",
            "click on page control ",
            "choose page control ",
        ],
    )
    .map(|n| n.trim_start_matches("number "))
}

pub(super) fn direct(line: &str, raw: &str) -> Option<brain::Tool> {
    if list_request(line) {
        return Some(brain::Tool::BrowserSnapshot {});
    }
    if let Some(n) = control_request(line) {
        let id = number(n).filter(|n| *n > 0)?;
        return Some(brain::Tool::BrowserClick {
            selector: format!("e{id}"),
        });
    }
    let site = suffix(line, SNAPSHOTS)?;
    let url = PageUrl::spoken(&recall::spoken_tail(raw, site)).ok()?.url();
    Some(brain::Tool::BrowserNavigate { url })
}
pub(super) fn wants_snapshot(goal: &str) -> bool {
    suffix(commands::polite(&normal(goal)), SNAPSHOTS).is_some()
}

impl Reader {
    pub(super) fn control_link(&self, reference: usize) -> Result<PageUrl> {
        let i = self
            .select(Items::Controls, &reference.to_string())
            .map_err(|_| ASK)?;
        let page = self.current()?;
        let c = page.controls.get(i).ok_or(ASK)?;
        let target = c.link.and_then(|idx| page.links.get(idx)).ok_or(
            "That isn't an enabled reader link. Say open this page in my browser for live controls."
        )?;
        Ok(target.target.clone())
    }
    pub(super) fn control_visit(&self, reference: usize) -> Result<Visit> {
        Ok(Visit {
            url: self.control_link(reference)?,
            mode: Mode::Overview,
            reference: Some(reference),
        })
    }
    pub(crate) fn agent_snapshot(
        &self,
        goal: &str,
        selector: Option<&str>,
    ) -> Result<(Action, String)> {
        let line = normal(goal);
        let line = commands::polite(&line);
        if let Some(selector) = selector {
            let n = control_request(line)
                .and_then(number)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(ASK)?;
            // Accept only a specific visible reference spoken by the caller.
            if selector != format!("e{n}") && selector != format!("@e{n}") {
                return Err(ASK.into());
            }
            return self.review_control(n, None);
        }
        if !list_request(line) || self.busy() {
            return Err(ASK.into());
        }
        let page = self.current()?;
        let summary = format!(
            "Show the controls from {}? They will stay on this device.",
            page.address.host()
        );
        Ok((Action::PageSnapshot(self.revision), summary))
    }
    pub(crate) fn approved_snapshot(&mut self, revision: u64) -> Result<Reply> {
        if self.busy() || revision != self.revision {
            return Err(ASK.into());
        }
        self.list(Items::Controls, None)
    }
}

impl Harness {
    pub(crate) fn page_control_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        if let Some(reply) = self.live_command(commands::lead(line), raw)? {
            return Ok(Some(reply));
        }
        let line = commands::polite(line);
        if let Some(site) = suffix(line, SNAPSHOTS) {
            let url = PageUrl::spoken(&recall::spoken_tail(raw, site))?;
            return Ok(Some(self.request_visit(Visit {
                url,
                mode: Mode::Controls,
                reference: None,
            })));
        }
        // Resolve names only against links parsed from the current, immutable
        // page. Ambiguous or partial names need a numbered choice. Review
        // always displays the actual destination, never a page-authored label.
        if let Some(name) = suffix(
            line,
            &[
                "follow the link called ",
                "follow link called ",
                "open the page link called ",
                "follow the page link ",
            ],
        ) {
            let page = self.reader.current()?;
            let mut targets = page
                .controls
                .iter()
                .filter(|c| normal(&c.label) == name)
                .filter_map(|c| c.link.and_then(|i| page.links.get(i)));
            if let Some(target) = targets.next()
                && targets.next().is_none()
            {
                return Ok(Some(self.request_page(target.target.clone())));
            }
            return self.reader.list(Items::Controls, Some(name)).map(Some);
        }
        let r = if list_request(line) {
            self.reader.list(Items::Controls, None)?
        } else if let Some(filter) = suffix(
            line,
            &[
                "find page controls for ",
                "show page controls for ",
                "find page control ",
            ],
        ) {
            self.reader.list(Items::Controls, Some(filter))?
        } else if matches!(
            line,
            "next page controls" | "more page controls" | "previous page controls"
        ) {
            if self
                .reader
                .menu
                .as_ref()
                .is_none_or(|m| m.kind != Items::Controls)
            {
                return Err(ASK.into());
            }
            self.reader.display(Some(!line.starts_with("previous")))?
        } else if let Some(n) = suffix(
            line,
            &[
                "read page control ",
                "describe page control ",
                "inspect page control ",
            ],
        ) {
            let idx = self
                .reader
                .select(Items::Controls, n.trim_start_matches("number "))
                .map_err(|_| ASK)?;
            let page = self.reader.current()?;
            let c = page.controls.get(idx).ok_or(ASK)?;
            let detail = if let Some(binding) = &c.live {
                if !self.reader.live.as_ref().is_some_and(|s| s.ready()) {
                    "This snapshot has expired. Open the live website again.".to_string()
                } else if binding.kind == crate::web::live::Kind::Fill {
                    format!("Say fill page control {n} with, then the public text.")
                } else {
                    format!("Say click page control {n} to review it.")
                }
            } else if let Some(target) = c.link.and_then(|i| page.links.get(i)) {
                format!(
                    "Leads to {}. Say follow page control {n}.",
                    target.target.url()
                )
            } else if page.live {
                "This control is unavailable.".to_string()
            } else {
                "Say open this page live to try interactive controls.".to_string()
            };
            Reply::new(Card::Browser, format!("{}. {detail}", c.description()))
        } else if let Some(n) = control_request(line) {
            let reference = number(n).and_then(|n| usize::try_from(n).ok()).ok_or(ASK)?;
            let (action, summary) = self.reader.review_control(reference, None)?;
            self.review(action, summary)
        } else if matches!(
            line,
            "open this page in my browser"
                | "open this page in the browser"
                | "open reader page in my browser"
        ) {
            let site = crate::web::Site::from_reader(&self.reader.current()?.address);
            let summary = format!(
                "Open {} in your regular browser? It can use signed-in accounts and run site scripts.",
                site.url()
            );
            self.review(Action::Visit(site), summary)
        } else {
            return Ok(None);
        };
        Ok(Some(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brain::Tool;
    use crate::desktop::{Desktop, Detached};

    fn page() -> Result<Page> {
        Page::parse(
            PageUrl::spoken("example.org/Guide")?,
            r#"
            <a href="/First">First item</a><button>Save</button><input type="password" value="never reveal">
            <label>Notify <input type="checkbox" checked></label><a href="/Next">Next item</a>
            <a href="/Last">Last item</a>"#,
        )
    }
    #[test]
    fn controls_are_speakable_local_and_do_not_retarget_old_numbers() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false),
        )?;
        h.reader.visit(page()?)?;
        let r = h.hear("Show page controls.");
        assert!(
            matches!(r.view, View::WebControls { .. })
                && r.text.contains("Notify")
                && !r.text.contains("never reveal"),
            "{r:?}"
        );
        assert!(h.hear("Read page control three").text.contains("Checked"));
        assert_eq!(h.hear("Click page control two").card, Card::Error);
        assert_eq!(h.hear("Follow page control five").card, Card::Error);
        assert!(h.hear("More page controls").text.contains("Last item"));
        assert_eq!(h.hear("Follow page control one").card, Card::Error);
        let r = h.hear("Click page control five");
        assert!(
            r.text.contains("https://example.org/Last") && r.card == Card::Approval,
            "{r:?}"
        );
        h.hear("Cancel");
        let filtered = h.hear("Find page controls for first item");
        assert!(filtered.text.contains("6."), "{filtered:?}");
        assert_eq!(h.hear("Follow page control one").card, Card::Error);
        let old = h.reader.control_visit(6)?;
        let epoch = h.reader.revision;
        h.close_reader();
        h.reader.visit(page()?)?;
        assert!(h.reader.approved_snapshot(epoch).is_err());
        h.hear("Show page controls");
        assert!(h.reader.start(old, None).is_err());
        assert_eq!(h.hear("Follow page control six").card, Card::Error);
        let r = h.hear("Open this page in my browser");
        assert_eq!(r.card, Card::Approval);
        assert!(r.text.contains("example.org/Guide"));
        h.hear("Cancel");
        assert!(h.profile().jobs.is_empty() && h.profile().history.is_empty() && !h.busy());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn names_offer_reviews_and_only_visible_controls_consume_numbers() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false),
        )?;
        let html = (0..90)
            .map(|i| format!("<a href='/part-{i}'>Docs</a>"))
            .collect::<String>();
        h.reader
            .visit(Page::parse(PageUrl::spoken("example.org")?, &html)?)?;
        let multiple = h.hear("Follow the link called docs");
        assert!(matches!(multiple.view, View::WebControls { .. }));
        assert!(h.pending.is_none());
        h.reader.visit(page()?)?;
        let r = h.hear("Show page controls");
        assert!(r.text.contains("5. Link"), "{r:?}");
        let r = h.hear("Follow the link called last item.");
        assert!(
            r.card == Card::Approval && r.text.contains("/Last"),
            "{r:?}"
        );
        h.hear("Cancel");
        assert!(h.profile().history.is_empty());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reformed_snapshot_and_obscura_click_require_an_explicit_spoken_reference() -> Result<()> {
        let mut reader = Reader::default();
        reader.visit(page()?)?;
        let tool = Tool::parse(r#"{"name":"browser_snapshot","arguments":{}}"#)?;
        assert_eq!(Some(tool), direct_agent("show page controls"));
        assert!(matches!(
            direct_agent("show page controls on example dot org"),
            Some(Tool::BrowserNavigate { .. })
        ));
        let (action, _) = agent_visit(
            "show page controls on example dot org",
            "https://example.org/",
            Mode::Overview,
        )?;
        assert!(matches!(
            action,
            Action::ReadPage(Visit {
                mode: Mode::Controls,
                ..
            })
        ));
        let (Action::PageSnapshot(rev), _) = reader.agent_snapshot("show page controls", None)?
        else {
            panic!()
        };
        reader.approved_snapshot(rev)?;
        assert!(reader.agent_snapshot("read the news", Some("e1")).is_err());
        assert!(
            reader
                .agent_snapshot("click page control one", Some("#submit"))
                .is_err()
        );
        assert!(
            reader
                .agent_snapshot("click page control one", Some("e4"))
                .is_err()
        );
        let tool = Tool::parse(r#"{"name":"browser_click","arguments":{"selector":"e1"}}"#)?;
        assert_eq!(Some(tool), direct_agent("click page control one"));
        let (_, summary) = reader.agent_snapshot("click page control one", Some("e1"))?;
        assert!(summary.contains("https://example.org/First"));
        assert!(!summary.contains("First item"));
        Ok(())
    }
}
