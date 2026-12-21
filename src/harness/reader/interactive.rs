//! Live browser commands share the reader's display and ephemeral page
//! storage. Only a reviewed address may start the separate engine.
use super::*;
use crate::web::live::{self, Kind, Operation};
const REFRESH: &str = "Say refresh live controls, then choose a number on that card.";
const CLOSED: &str = "Open a live website first. Say open live website followed by the address.";
pub(super) fn site(line: &str) -> Option<&str> {
    suffix(
        line,
        &[
            "open a live page on ",
            "open live website ",
            "open a live website ",
            "open live page ",
            "browse live ",
            "open interactive website ",
            "show live controls on ",
        ],
    )
}

#[derive(Clone, Debug)]
pub(in crate::harness) struct Interaction {
    revision: u64,
    number: Option<usize>,
    op: Operation,
}

impl Reader {
    fn tracking(
        &mut self,
        mode: Mode,
        owner: Option<(u64, u64)>,
        rx: Receiver<Result<Page>>,
    ) -> Reply {
        self.pending = Some(Transfer {
            owner,
            mode,
            cancel: Arc::new(AtomicBool::new(false)),
            since: Instant::now(),
            rx,
        });
        self.menu = None;
        self.found = None;
        self.passage = None;
        Reply::silent(
            Card::Browser,
            if mode == Mode::Live {
                "Opening a live page…"
            } else {
                "Checking the live page…"
            },
        )
    }
    pub(super) fn open_live(&mut self, url: PageUrl, owner: Option<(u64, u64)>) -> Result<Reply> {
        let (tx, rx) = mpsc::channel();
        self.live = None;
        self.live = Some(live::Session::start(url, tx)?);
        Ok(self.tracking(Mode::Live, owner, rx))
    }

    fn session(&self) -> Result<&live::Session> {
        self.live
            .as_ref()
            .filter(|s| s.ready() && !self.busy())
            .ok_or_else(|| CLOSED.into())
    }
    pub(super) fn review_control(
        &self,
        n: usize,
        text: Option<String>,
    ) -> Result<(Action, String)> {
        let page = self.current()?;
        let idx = self.select(Items::Controls, &n.to_string()).map_err(|_| {
            if page.live {
                REFRESH
            } else {
                "Say show page controls and use a number on the current card."
            }
        })?;
        let control = page.controls.get(idx).ok_or(REFRESH)?;
        let Some(binding) = control.live.as_ref() else {
            if page.live && control.link.is_none() {
                return Err(
                    "That control is unavailable. Choose an enabled public control.".into(),
                );
            }
            if text.is_some() {
                return Err("Choose an editable public text field.".into());
            }
            return Ok(self.control_visit(n)?.proposal());
        };
        if !page.live || page.flagged {
            return Err(CLOSED.into());
        }
        self.session()?;
        let label = &control.label;
        let host = page.address.host();
        let summary = match (binding.kind, &text) {
            (Kind::Press, None) => format!(
                "Click control {n}, “{label}” on {host}? This can submit data or change the site."
            ),
            (Kind::Fill, Some(value)) if live::valid_text(value) => format!(
                "Type “{value}” into field {n}, “{label}” on {host}? The site can receive it immediately."
            ),
            (Kind::Fill, None) => {
                return Err(
                    format!("Say fill page control {n} with, then the public text.").into(),
                );
            }
            _ => {
                return Err(
                    "Use a public text field and a short phrase without private details.".into(),
                );
            }
        };
        Ok((
            Action::UsePage(Interaction {
                revision: self.revision,
                number: Some(n),
                op: Operation::Control {
                    binding: binding.clone(),
                    text,
                },
            }),
            summary,
        ))
    }
    pub(in crate::harness) fn act(
        &mut self,
        request: Interaction,
        owner: Option<(u64, u64)>,
    ) -> Result<Reply> {
        self.session()?;
        let page = self.current()?;
        if !page.live || page.flagged || self.revision != request.revision {
            return Err(REFRESH.into());
        }
        match (&request.op, request.number) {
            (Operation::Refresh, None) => {}
            (Operation::Control { binding, .. }, Some(n)) => {
                let index = self.select(Items::Controls, &n.to_string())?;
                if page.controls.get(index).and_then(|c| c.live.as_ref()) != Some(binding) {
                    return Err(REFRESH.into());
                }
            }
            _ => return Err(REFRESH.into()),
        }
        let (tx, rx) = mpsc::channel();
        let mode = if request.number.is_some() {
            Mode::Interact
        } else {
            Mode::Update
        };
        self.live.as_mut().ok_or(CLOSED)?.submit(request.op, tx)?;
        Ok(self.tracking(mode, owner, rx))
    }
}

impl Harness {
    // A partial or duplicate label always leads to a choice card. An
    // unambiguous label goes through the same numbered review as a click.
    pub(in crate::harness) fn by_label(
        &mut self,
        label: &str,
        text: Option<String>,
    ) -> Result<Reply> {
        let label = label
            .trim_start_matches("called ")
            .trim_matches(['“', '”', '"']);
        if label.is_empty() {
            return Err(REFRESH.into());
        }
        let card = self.reader.list(Items::Controls, Some(label))?;
        let menu = self.reader.menu.as_ref().ok_or(REFRESH)?;
        let [idx] = menu.indices.as_slice() else {
            return Ok(card);
        };
        let target = &self.reader.current()?.controls[*idx];
        if normal(&target.label) != label {
            return Ok(card);
        }
        let (action, summary) = self.reader.review_control(menu.base + 1, text)?;
        Ok(self.review(action, summary))
    }
    pub(super) fn live_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let reply = if let Some(name) = site(line) {
            let url = PageUrl::spoken(&recall::spoken_tail(raw, name))?;
            self.request_visit(Visit {
                url,
                mode: Mode::Live,
                reference: None,
            })
        } else if matches!(
            line,
            "open this page live"
                | "make this page interactive"
                | "open the live page"
                | "open this website live"
        ) {
            let url = self.reader.current()?.address.clone();
            self.request_visit(Visit {
                url,
                mode: Mode::Live,
                reference: None,
            })
        } else if matches!(
            line,
            "close live page"
                | "close the live page"
                | "close live browser"
                | "close the live browser"
        ) {
            self.close_reader();
            Reply::new(Card::Browser, "Closed the reader and live browser.")
        } else if matches!(
            line,
            "refresh live controls"
                | "refresh page controls"
                | "show live controls"
                | "check the live page"
        ) {
            let request = Interaction {
                revision: self.reader.revision,
                number: None,
                op: Operation::Refresh,
            };
            self.reader.act(request, None)?
        } else if let Some(label) = suffix(
            line,
            &[
                "click page button ",
                "press page button ",
                "click on page button ",
                "click page control called ",
            ],
        ) {
            self.by_label(label, None)?
        } else if let Some(s) = suffix(
            line,
            &["fill page control ", "fill live field ", "fill page field "],
        ) {
            let (spoken, words) = s
                .split_once(" with ")
                .ok_or("Say fill page control, its number, and with, then the public text.")?;
            let n =
                number(spoken.trim_start_matches("number ")).and_then(|n| usize::try_from(n).ok());
            let text = recall::spoken_tail(raw, words);
            if self.providers.contains_key(&text) {
                return Err("Keep provider keys in the private field.".into());
            }
            let Some(n) = n else {
                return self.by_label(spoken, Some(text)).map(Some);
            };
            let (action, summary) = self.reader.review_control(n, Some(text))?;
            self.review(action, summary)
        } else {
            return Ok(None);
        };
        Ok(Some(reply))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    #[test]
    fn live_requests_have_independent_reviews_and_do_not_fall_through_to_chat() -> Result<()> {
        let root = crate::store::fixture();
        let mut h = Harness::open(
            &root,
            root.join("absent"),
            None,
            Desktop::new(Detached, false),
        )?;
        let review = h.hear("Please open live website example dot org");
        assert_eq!(review.card, Card::Approval, "{}", review.text);
        assert!(review.text.contains("scripts"));
        let challenge = h.pending.as_ref().unwrap().words.clone();
        h.hear("cancel");
        assert_ne!(h.hear(&challenge).card, Card::Approval);
        assert!(!h.reader.busy());
        let goal = "Open live website example dot org";
        assert!(matches!(
            agent_visit(goal, "https://example.org/", Mode::Overview)?.0,
            Action::ReadPage(Visit {
                mode: Mode::Live,
                ..
            })
        ));
        assert!(agent_visit(goal, "https://other.org/", Mode::Overview).is_err());
        assert!(matches!(
            agent_visit(
                "Read website example.org",
                "https://example.org/",
                Mode::Overview
            )?
            .0,
            Action::ReadPage(Visit {
                mode: Mode::Overview,
                ..
            })
        ));
        h.reader.visit(Page::parse(
            PageUrl::spoken("example.org")?,
            "<p>Welcome home</p><button>Order</button><button>Order</button>",
        )?)?;
        assert_eq!(h.hear("Click page button Order").card, Card::Browser);
        assert!(h.pending.is_none());
        assert!(h.hear("Read page").text.contains("Welcome home"));
        assert_eq!(h.hear("Close page").card, Card::Browser);
        assert!(h.reader.current().is_err());
        assert_eq!(h.hear("Read page").card, Card::Error);
        assert!(h.profile().jobs.is_empty());
        drop(h);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
