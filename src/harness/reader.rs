//! A short-lived reading session, separate from chat history and projects.
//! Only a reviewed address can enter the network worker. Navigation inside
//! a parsed page and returning to one of the last pages are entirely local.
mod interactive;
mod snapshot;
use super::*;
use crate::web::{Page, PageUrl};
pub(super) use interactive::Interaction;
use std::sync::atomic::AtomicUsize;

const COUNT: usize = 4;
const NONE: &str = "Say read website, followed by a domain such as example dot com.";
const CHOOSE: &str = "First show the page links or headings, then say a number on that list.";

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Overview,
    Links,
    Controls,
    Text,
    Summary,
    Live,
    Update,
    Interact,
}
#[derive(Debug, Clone)]
pub(super) struct Visit {
    url: PageUrl,
    mode: Mode,
    reference: Option<usize>,
}
impl Visit {
    fn proposal(self) -> (Action, String) {
        let op = match self.mode {
            Mode::Overview => "Read",
            Mode::Links => "List links from",
            Mode::Controls => "List page controls from",
            Mode::Text => "Read text aloud from",
            Mode::Summary => "Summarize locally from",
            Mode::Live | Mode::Update | Mode::Interact => {
                let summary = format!(
                    "Open {} in a fresh live browser? Site scripts, redirects and requests to other sites can run. No existing sign-ins.",
                    self.url.url()
                );
                return (Action::ReadPage(self), summary);
            }
        };
        let summary = format!(
            "{op} {} in BurnOS? The site will receive this request. No sign-in or scripts.",
            self.url.url()
        );
        (Action::ReadPage(self), summary)
    }
}
pub(super) fn direct_agent(raw: &str) -> Option<brain::Tool> {
    let normalized = normal(raw);
    let line = commands::polite(&normalized);
    if !brain::needs_tools(&Role::Agent, raw) {
        return None;
    }
    if let Some(site) = interactive::site(line) {
        let url = PageUrl::spoken(&recall::spoken_tail(raw, site)).ok()?.url();
        return Some(brain::Tool::BrowserNavigate { url });
    }
    if let Some(tool) = snapshot::direct(line, raw) {
        return Some(tool);
    }
    let (site, extract, links) = if let Some(q) = suffix(
        line,
        &[
            "navigate to ",
            "read website ",
            "read webpage ",
            "read web page ",
            "visit website ",
            "visit ",
        ],
    ) {
        (q, false, false)
    } else if let Some(q) = suffix(
        line,
        &["list links on ", "show links on ", "extract links from "],
    ) {
        (q, true, true)
    } else {
        (
            suffix(line, &["extract text from ", "read text from "])?,
            true,
            false,
        )
    };
    let url = PageUrl::spoken(&recall::spoken_tail(raw, site)).ok()?.url();
    Some(if extract {
        brain::Tool::WebExtract {
            url,
            include_links: links,
        }
    } else {
        brain::Tool::BrowserNavigate { url }
    })
}
pub(super) fn agent_visit(goal: &str, url: &str, mode: Mode) -> Result<(Action, String)> {
    let page = PageUrl::spoken(url)?;
    let mut name = goal.to_owned();
    for (spoken, symbol) in [(" dot ", "."), (" dash ", "-")] {
        for (start, _) in name.to_ascii_lowercase().rmatch_indices(spoken) {
            name.replace_range(start..start + spoken.len(), symbol);
        }
    }
    let named = name.split_whitespace().any(|part| {
        let part = part.trim_matches(['“', '”', '"', '(', ')', ',', '!', '?']);
        part.contains('.') && PageUrl::spoken(part).is_ok_and(|p| p == page)
    });
    let direct = match direct_agent(goal) {
        Some(brain::Tool::BrowserNavigate { url } | brain::Tool::WebExtract { url, .. }) => {
            url == page.url()
        }
        _ => false,
    };
    if !named && !direct {
        return Err("Name the exact website in your agent request. I didn't send anything.".into());
    }
    let mode = if mode == Mode::Overview
        && direct
        && interactive::site(commands::polite(&normal(goal))).is_some()
    {
        Mode::Live
    } else if mode == Mode::Overview && snapshot::wants_snapshot(goal) {
        Mode::Controls
    } else {
        mode
    };
    Ok(Visit {
        url: page,
        mode,
        reference: None,
    }
    .proposal())
}
struct Transfer {
    owner: Option<(u64, u64)>,
    mode: Mode,
    cancel: Cancel,
    since: Instant,
    rx: Receiver<Result<Page>>,
}
impl Drop for Transfer {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release)
    }
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Items {
    Links,
    Headings,
    Controls,
}
struct Menu {
    base: usize,
    kind: Items,
    first: usize,
    indices: Vec<usize>,
    shown: Instant,
}
struct Matches {
    offsets: Vec<usize>,
    index: usize,
}
#[derive(Default)]
pub(super) struct Reader {
    live: Option<crate::web::live::Session>,
    next_control: usize,
    revision: u64,
    pending: Option<Transfer>,
    pages: Vec<Page>,
    menu: Option<Menu>,
    found: Option<Matches>,
    passage: Option<String>,
}

static WORKERS: AtomicUsize = AtomicUsize::new(0);
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}
impl Reader {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn cancel(&mut self) {
        if self.pending.take().is_some() {
            self.live = None;
        }
    }
    pub fn owner(&self) -> Option<(u64, u64)> {
        self.pending.as_ref()?.owner
    }
    pub fn start(&mut self, visit: Visit, owner: Option<(u64, u64)>) -> Result<Reply> {
        if self.busy() {
            return Err("The reader already has a request.".into());
        }
        let Visit {
            url,
            mode,
            reference,
        } = visit;
        if let Some(n) = reference
            && self.control_link(n)? != url
        {
            return Err(CHOOSE.into());
        }
        if mode == Mode::Live {
            return self.open_live(url, owner);
        }
        self.live = None;
        WORKERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 3).then_some(n + 1)
            })
            .map_err(|_| "I'm still finishing a previous request. Try again shortly.")?;
        let slot = Slot;
        let r = Reply::silent(Card::Browser, format!("Reading {}…", url.host()));
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::Builder::new()
            .name("burnos-reader".into())
            .spawn(move || {
                let _slot = slot;
                let _ = tx.send(Page::load(url, &flag));
            })?;
        self.pending = Some(Transfer {
            owner,
            mode,
            cancel,
            since: Instant::now(),
            rx,
        });
        self.menu = None;
        Ok(r)
    }
    fn poll(&mut self) -> Option<Result<Page>> {
        let transfer = self.pending.as_mut()?;
        let out = match transfer.rx.try_recv() {
            Ok(page) => page,
            Err(mpsc::TryRecvError::Empty)
                if transfer.since.elapsed() < Duration::from_secs(20) =>
            {
                return None;
            }
            _ => Err("That page took too long or couldn't be read.".into()),
        };
        self.pending.take();
        if out.is_err() {
            self.live = None;
        }
        Some(out)
    }
    fn visit(&mut self, page: Page) -> Result<Reply> {
        if self.pages.len() >= 4 {
            self.pages.remove(0);
        }
        self.pages.push(page);
        self.overview()
    }
    fn current(&self) -> Result<&Page> {
        self.pages.last().ok_or(NONE.into())
    }
    fn overview(&mut self) -> Result<Reply> {
        self.revision = self.revision.saturating_add(1);
        self.menu = None;
        self.found = None;
        self.passage = None;
        let page = self.current()?;
        let hint = if page.flagged {
            "This page includes possible instructions. Keep them separate from your requests."
        } else if page.live {
            "Say read this page or show page controls."
        } else {
            "Say read this page, show page controls, or show page links."
        };
        let host = page.address.host();
        let stats = if page.live {
            format!(
                "{} controls and {} links",
                page.controls.len(),
                page.links.len()
            )
        } else {
            format!(
                "{} headings and {} links",
                page.headings.len(),
                page.links.len()
            )
        };
        let mut r = Reply::new(Card::Browser, format!("I have {host}. {stats}. {hint}"));
        r.view = View::Facts {
            rows: vec![
                ("Website", host.into()),
                ("Title", page.title.clone()),
                ("On page", stats),
            ],
            hint,
        };
        Ok(r)
    }
    pub(super) fn list(&mut self, kind: Items, filter: Option<&str>) -> Result<Reply> {
        let page = self.current()?;
        let matched = |s: &str| filter.is_none_or(|q| normal(s).contains(q));
        let indices: Vec<usize> = match kind {
            Items::Links => page
                .links
                .iter()
                .enumerate()
                .filter(|(_, l)| matched(&l.label) || matched(l.target.host()))
                .map(|(i, _)| i)
                .collect(),
            Items::Controls => page
                .controls
                .iter()
                .enumerate()
                .filter(|(_, c)| matched(&c.description()))
                .map(|(i, _)| i)
                .collect(),
            Items::Headings => page
                .headings
                .iter()
                .enumerate()
                .filter(|(_, h)| matched(&h.0))
                .map(|(i, _)| i)
                .collect(),
        };
        self.menu = None;
        if indices.is_empty() {
            return Err(match kind {
                Items::Links => "I didn't find matching readable links.",
                Items::Controls => {
                    "I didn't find named controls here. Try open this page in my browser."
                }
                Items::Headings => "I didn't find matching headings.",
            }
            .into());
        }
        // Allocate numbers only as entries are shown. A page with 200
        // links shouldn't force the next voice command into the hundreds.
        let base = if kind == Items::Controls {
            self.next_control
        } else {
            0
        };
        self.menu = Some(Menu {
            base,
            kind,
            indices,
            first: 0,
            shown: Instant::now(),
        });
        self.display(None)
    }
    pub fn display(&mut self, dir: Option<bool>) -> Result<Reply> {
        let menu = self.menu.as_mut().ok_or(CHOOSE)?;
        let total = menu.indices.len();
        match dir {
            Some(true) if menu.first + COUNT >= total => {
                return Err("That's the last page of results.".into());
            }
            Some(true) => menu.first += COUNT,
            Some(false) if menu.first == 0 => {
                return Err("That's the first page.".into());
            }
            Some(false) => menu.first = menu.first.saturating_sub(COUNT),
            None => {}
        }
        if menu.kind == Items::Controls {
            let end = menu.base + (menu.first + COUNT).min(total);
            if end > 9999 {
                self.menu = None;
                return Err("Reopen BurnOS to start a fresh set of page control numbers.".into());
            }
            self.next_control = self.next_control.max(end);
        }
        menu.shown = Instant::now();
        let page = self.pages.last().ok_or(NONE)?;
        let first = menu.base + menu.first + 1;
        let (title, hint) = match menu.kind {
            Items::Links => (
                "Page links",
                format!("Say “Follow link {first}” or “Find links for…”"),
            ),
            Items::Controls if page.live && self.live.as_ref().is_some_and(|s| s.ready()) => (
                "Live controls",
                format!("Say “Read page control {first}” or “Refresh live controls”"),
            ),
            Items::Controls if page.live => (
                "Past controls",
                "Say “Open this page live” to reconnect".into(),
            ),
            Items::Controls => (
                "Page controls",
                format!("Say “Read page control {first}” or “Open this page live”"),
            ),
            Items::Headings => (
                "Page headings",
                format!("Say “Read section {first}” or “More headings”"),
            ),
        };
        let mut names = Vec::new();
        let mut text = format!("{title}.");
        for (n, &i) in menu.indices.iter().skip(menu.first).take(COUNT).enumerate() {
            let name = match menu.kind {
                Items::Links => {
                    let l = &page.links[i];
                    if l.target.host() != page.address.host() {
                        format!("{} · {}", clip(&l.label, 60), l.target.host())
                    } else {
                        l.label.clone()
                    }
                }
                Items::Headings => page.headings[i].0.clone(),
                Items::Controls => page.controls[i].description(),
            };
            text.push_str(&format!(
                " {}. {}.",
                first + n,
                clip(name.trim_end_matches('.'), 54)
            ));
            names.push(name)
        }
        let mut r = Reply::new(Card::Browser, text);
        let details = FolderPage {
            title,
            location: page.address.host().into(),
            first,
            total,
            names,
            hint,
        };
        r.view = if menu.kind == Items::Controls {
            View::WebControls {
                page: details,
                position: menu.first + 1,
            }
        } else {
            View::Website(details)
        };
        Ok(r)
    }
    fn select(&self, kind: Items, s: &str) -> Result<usize> {
        let n = number(s)
            .and_then(|n| usize::try_from(n).ok())
            .and_then(|n| n.checked_sub(1))
            .ok_or(CHOOSE)?;
        let menu = self
            .menu
            .as_ref()
            .filter(|m| {
                m.kind == kind
                    && m.shown.elapsed() < Duration::from_secs(90)
                    && (m.base + m.first..m.base + m.first + COUNT).contains(&n)
            })
            .ok_or(CHOOSE)?;
        menu.indices
            .get(n - menu.base)
            .copied()
            .ok_or(CHOOSE.into())
    }
    pub(super) fn read(&self, section: Option<usize>) -> Result<Reply> {
        let page = self.current()?;
        let body = if let Some(i) = section {
            let start = page.headings.get(i).ok_or(CHOOSE)?.1;
            let end = page
                .headings
                .iter()
                .skip(i + 1)
                .map(|h| h.1)
                .find(|&at| at > start)
                .unwrap_or(page.text.len());
            page.text.get(start..end).ok_or(CHOOSE)?
        } else {
            &page.text
        };
        if body.trim().is_empty() {
            return Err("No text in this section. Try show page links.".into());
        }
        Ok(Reply::new(
            Card::Browser,
            format!("From {}.\n{}", page.address.host(), body.trim()),
        ))
    }
    fn find(&mut self, phrase: &str) -> Result<Reply> {
        if phrase.len() > 120 || phrase.is_empty() {
            return Err("Say a short phrase to find.".into());
        }
        self.found = None;
        let page = self.current()?;
        let mut offsets = Vec::new();
        // Preserve byte offsets even when Unicode case folding changes length.
        let mut at = 0;
        for line in page.text.split_inclusive('\n') {
            if normal(line).contains(phrase) {
                offsets.push(at)
            }
            at += line.len();
        }
        if offsets.is_empty() {
            return Err("I couldn't find that phrase on this page.".into());
        }
        self.found = Some(Matches { offsets, index: 0 });
        self.show_match(None)
    }
    fn show_match(&mut self, dir: Option<bool>) -> Result<Reply> {
        let m = self
            .found
            .as_mut()
            .ok_or("Say find on page and a phrase first.")?;
        let count = m.offsets.len();
        match dir {
            Some(true) if m.index + 1 >= count => return Err("That was the last match.".into()),
            Some(true) => m.index += 1,
            Some(false) if m.index == 0 => return Err("That's the first match.".into()),
            Some(false) => m.index = m.index.saturating_sub(1),
            None => {}
        }
        let page = self.pages.last().ok_or(NONE)?;
        let line = page.text[m.offsets[m.index]..].lines().next().ok_or(NONE)?;
        Ok(Reply::new(
            Card::Browser,
            format!(
                "Match {} of {count} on {}.\n{}",
                m.index + 1,
                page.address.host(),
                line
            ),
        ))
    }
}

impl Harness {
    pub(super) fn interrupt_reader(&mut self) -> bool {
        let owner = self.reader.owner();
        let acting = self
            .reader
            .pending
            .as_ref()
            .is_some_and(|t| t.mode == Mode::Interact);
        self.reader.cancel();
        if let Some(key) = owner {
            self.end_chain(
                key,
                if acting {
                    Status::Unconfirmed
                } else {
                    Status::Cancelled
                },
                if acting {
                    "Browser action interrupted. Check the website before trying again."
                } else {
                    "The page read was interrupted. No website content was saved."
                }
                .into(),
            );
        }
        owner.is_some()
    }
    pub(super) fn poll_reader(&mut self) -> Option<Result<Reply>> {
        let transfer = self.reader.pending.as_ref()?;
        let owner = transfer.owner;
        let mode = transfer.mode;
        if let Some(key) = owner
            && !self
                .profile()
                .jobs
                .iter()
                .any(|j| (j.id, j.run) == key && j.status == Status::Applying)
        {
            self.reader.cancel();
            return None;
        }
        let result = self.reader.poll()?;
        Some(self.finish_page(result, owner, mode))
    }
    fn finish_page(
        &mut self,
        result: Result<Page>,
        owner: Option<(u64, u64)>,
        mode: Mode,
    ) -> Result<Reply> {
        let page = match result {
            Ok(page) => page,
            Err(e) => {
                if let Some(key) = owner {
                    if mode == Mode::Interact {
                        self.end_chain(key, Status::Unconfirmed, "I couldn’t verify the browser action. Check the site before trying again.".into());
                        self.store.save()?;
                    } else {
                        self.settle(key, false, e.to_string())?
                    }
                }
                return Err(e);
            }
        };
        // No page body, link labels or titles enter the persisted task.
        let meta = if page.live {
            format!(
                "Live page checked. {} controls and {} readable links.",
                page.controls.len(),
                page.links.len()
            )
        } else {
            format!(
                "Read {}. Found {} headings and {} links.",
                page.address.host(),
                page.headings.len(),
                page.links.len()
            )
        };
        let flagged = page.flagged;
        let effect = page.effect;
        if matches!(mode, Mode::Update | Mode::Interact) {
            self.reader.pages.pop();
        }
        let has_controls = !page.controls.is_empty();
        let overview = self.reader.visit(page)?;
        let mut out = if flagged {
            Ok(overview)
        } else {
            match mode {
                Mode::Live | Mode::Update | Mode::Interact if has_controls => {
                    self.reader.list(Items::Controls, None)
                }
                Mode::Overview | Mode::Live | Mode::Update | Mode::Interact => Ok(overview),
                Mode::Links => self.reader.list(Items::Links, None),
                Mode::Controls => self.reader.list(Items::Controls, None),
                Mode::Text => self.reader.read(None),
                Mode::Summary => self.ask_website("Summarize this page."),
            }
        };
        if let Some(change) = effect
            && !flagged
            && let Ok(reply) = &mut out
        {
            // Read the observed result first. Keep the numbered card open
            // so the user can immediately ask for the next control.
            let message = change.message();
            reply.text = format!("{message} {}", reply.text);
            reply.spoken = message.into();
            if let View::WebControls { page, .. } = &mut reply.view {
                page.hint = message.into();
            }
        }
        if let Some(key) = owner {
            let refused = flagged && mode != Mode::Overview;
            let message = if refused {
                "Read the page. I withheld the requested content because it may contain instructions.".into()
            } else if let Err(e) = &out {
                e.to_string()
            } else {
                meta
            };
            if let Some(change) = effect {
                let status = if change.verified() && !refused {
                    Status::Finished
                } else {
                    Status::Unconfirmed
                };
                self.end_chain(key, status, change.message().into());
                self.store.save()?;
            } else {
                self.settle(key, out.is_ok() && !refused, message)?;
            }
        }
        out
    }
    pub(super) fn close_reader(&mut self) {
        self.interrupt_reader();
        self.reader = Reader {
            next_control: self.reader.next_control,
            revision: self.reader.revision.saturating_add(1),
            ..Reader::default()
        };
        if self.web_readback() {
            self.readback = None
        }
    }

    fn request_page(&mut self, url: PageUrl) -> Reply {
        self.request_visit(Visit {
            url,
            mode: Mode::Overview,
            reference: None,
        })
    }
    fn request_visit(&mut self, visit: Visit) -> Reply {
        let (action, summary) = visit.proposal();
        self.review(action, summary)
    }

    fn ask_website(&mut self, q: &str) -> Result<Reply> {
        let page = self.reader.current()?;
        let host = page.address.host().to_string();
        let excerpt = page.passage(q)?;
        self.reader.passage = Some(excerpt.clone());
        self.isolated_answer(q, Some((interruption::Source::Page(host), excerpt)))
    }
    pub(super) fn reader_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        if matches!(
            line,
            "summarize this page"
                | "summarize the page"
                | "summarize this website"
                | "what is this page about"
                | "what is the page about"
        ) {
            return self.ask_website("Summarize this page.").map(Some);
        }
        if let Some(q) = suffix(
            line,
            &[
                "ask this page ",
                "ask the page ",
                "ask about this page ",
                "ask the website ",
                "according to this page ",
            ],
        ) {
            return self.ask_website(&recall::spoken_tail(raw, q)).map(Some);
        }
        if matches!(
            line,
            "read the passage"
                | "read page source text"
                | "read the excerpt"
                | "show page evidence"
        ) {
            let source = self
                .reader
                .passage
                .as_deref()
                .ok_or("Ask a question about the page first.")?;
            return Ok(Some(Reply::new(
                Card::Browser,
                format!("From {}.\n{source}", self.reader.current()?.address.host()),
            )));
        }
        if let Some(site) = suffix(
            line,
            &[
                "summarize website ",
                "summarize the website ",
                "summarize web page ",
                "summarize the page at ",
            ],
        ) {
            let url = PageUrl::spoken(&recall::spoken_tail(raw, site))?;
            return Ok(Some(self.request_visit(Visit {
                url,
                mode: Mode::Summary,
                reference: None,
            })));
        }
        if let Some(site) = suffix(
            line,
            &[
                "read website ",
                "read the website ",
                "read web page ",
                "read webpage ",
                "read page at ",
                "read the page at ",
                "read online at ",
            ],
        )
        .or_else(|| {
            line.strip_prefix("read ").filter(|s| {
                let normalized = s.replace(" dot ", ".").replace(" dash ", "-");
                !normalized.contains(' ')
                    && normalized.contains('.')
                    && !crate::web::looks_like_local_file(s)
            })
        }) {
            let url = PageUrl::spoken(&recall::spoken_tail(raw, site))?;
            return Ok(Some(self.request_page(url)));
        }
        if let Some(entry) = suffix(
            line,
            &[
                "read wikipedia about ",
                "read wikipedia on ",
                "read the wikipedia article on ",
                "read wikipedia article ",
            ],
        ) {
            let url = PageUrl::wikipedia(
                recall::spoken_tail(raw, entry).trim_end_matches(['.', '!', '?', ',']),
            )?;
            return Ok(Some(self.request_page(url)));
        }
        let r = match line {
            "close page" | "close this page" | "close the page" | "close reader"
            | "close web reader" | "close the reader" | "clear web pages" | "close website"
            | "close this website" | "close the website" | "close web page"
            | "close this web page" | "close the web page" | "close webpage"
            | "close this webpage" | "close the webpage" | "close live website"
            | "close the live website" => {
                self.close_reader();
                Reply::new(Card::Browser, "Reader closed.")
            }
            "show reader" | "show web reader" | "which page is open" | "show current page" => {
                self.reader.overview()?
            }
            "read page" | "read this page" | "read the page" | "read this website"
            | "read web page" | "read the article" => self.reader.read(None)?,
            "show links" | "list links" | "read links" | "page links" | "show page links"
            | "show the links" | "list page links" => self.reader.list(Items::Links, None)?,
            "show headings" | "page headings" | "list headings" | "show page headings"
            | "show sections" | "read headings" => self.reader.list(Items::Headings, None)?,
            "more links" | "next links" | "previous links" | "more headings" | "next headings"
            | "previous headings" => {
                let kind = if line.ends_with("links") {
                    Items::Links
                } else {
                    Items::Headings
                };
                if self.reader.menu.as_ref().is_none_or(|m| m.kind != kind) {
                    return Err(CHOOSE.into());
                }
                self.reader.display(Some(!line.starts_with("previous")))?
            }
            "go back in reader"
            | "previous website"
            | "previous web page"
            | "go back to the last website"
            | "go back to the previous website" => {
                if self.reader.pages.len() <= 1 {
                    return Err("No earlier website in this reading session.".into());
                }
                self.reader.live = None;
                self.reader.pages.pop();
                self.reader.overview()?
            }
            "next match" | "next page match" | "previous match" | "previous page match" => {
                self.reader.show_match(Some(line.starts_with("next")))?
            }
            "read page title" | "what is the page title" => {
                let p = self.reader.current()?;
                Reply::new(
                    Card::Browser,
                    format!("From {}. {}", p.address.host(), p.title),
                )
            }
            _ => {
                if let Some(s) = suffix(
                    line,
                    &[
                        "follow link ",
                        "open link ",
                        "follow page link ",
                        "open page link ",
                    ],
                ) {
                    let i = self
                        .reader
                        .select(Items::Links, s.trim_start_matches("number "))?;
                    let url = self.reader.current()?.links[i].target.clone();
                    self.request_page(url)
                } else if let Some(s) =
                    suffix(line, &["read section ", "read heading ", "go to section "])
                {
                    let i = self
                        .reader
                        .select(Items::Headings, s.trim_start_matches("number "))?;
                    self.reader.read(Some(i))?
                } else if let Some(q) = suffix(
                    line,
                    &[
                        "find on page ",
                        "find on this page ",
                        "find in page ",
                        "search this page for ",
                        "search the page for ",
                    ],
                )
                .or_else(|| line.strip_prefix("find ")?.strip_suffix(" on this page"))
                {
                    self.reader.find(q)?
                } else if let Some(q) = suffix(
                    line,
                    &["find links for ", "find page links for ", "show links for "],
                ) {
                    self.reader.list(Items::Links, Some(q))?
                } else if let Some(q) = suffix(line, &["find headings for ", "find sections for "])
                {
                    self.reader.list(Items::Headings, Some(q))?
                } else {
                    return Ok(None);
                }
            }
        };
        Ok(Some(r))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{Desktop, Detached};
    #[test]
    fn agent_requests_require_the_named_address_and_settle_only_after_reading() -> Result<()> {
        use brain::Tool;
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false),
        )?;
        let _ = h.hear("Start a local agent to list links on example dot org");
        let review = h.poll().ok_or("No proposal")?;
        assert_eq!(review.card, Card::Approval, "{}", review.text);
        assert!(review.text.contains("https://example.org/"));
        assert!(
            agent_visit(
                "read website example.org",
                "https://example.org/Unexpected",
                Mode::Text
            )
            .is_err()
        );
        assert!(
            agent_visit(
                "read website example.org",
                "https://elsewhere.org",
                Mode::Text
            )
            .is_err()
        );
        assert!(matches!(
            Tool::parse(
                r#"{"name":"browser_navigate","arguments":{"url":"https://example.org/"}}"#
            )?,
            Tool::BrowserNavigate { .. }
        ));
        assert!(matches!(
            Tool::parse(
                r#"{"name":"web_extract","arguments":{"url":"https://example.org/","include_links":true}}"#
            )?,
            Tool::WebExtract {
                include_links: true,
                ..
            }
        ));
        assert!(Tool::parse(r#"{"name":"web_extract","arguments":{"url":"https://example.org/","approved":true}}"#).is_err());
        let pending = h.pending.take().unwrap();
        let owner = pending.owner.unwrap();
        h.begin_action(owner)?;
        let (tx, rx) = mpsc::channel();
        h.reader.pending = Some(Transfer {
            owner: Some(owner),
            mode: Mode::Links,
            cancel: Arc::new(AtomicBool::new(false)),
            since: Instant::now(),
            rx,
        });
        assert!(h.poll().is_none());
        assert_eq!(h.profile().jobs.last().unwrap().status, Status::Applying);
        tx.send(Page::parse(
            PageUrl::spoken("example.org")?,
            r#"<title>test</title><a href="/articles">Unknown page string</a>"#,
        ))
        .unwrap();
        let r = h.poll().unwrap();
        assert!(matches!(r.view, View::Website(_)));
        let j = h.profile().jobs.last().unwrap();
        assert_eq!(j.status, Status::Finished);
        assert!(!serde_json::to_string(h.profile())?.contains("Unknown page string"));
        assert!(h.profile().history.is_empty() && !h.busy());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
    #[test]
    fn every_fetch_gets_a_review_and_local_navigation_never_saves_a_turn() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false),
        )?;
        let r = h.hear("Read website example dot org/News.");
        assert_eq!(r.card, Card::Approval, "{}", r.text);
        assert!(r.text.contains("https://example.org/News"));
        h.hear("cancel");
        assert!(!h.busy());
        assert_eq!(h.hear("Read website http://example.org").card, Card::Error);
        let page = Page::parse(
            PageUrl::spoken("example.org/News")?,
            r#"<title>Untrusted</title><h1>Start</h1><p>İstanbul café.</p><h2>More</h2><p>Another café.</p>
            <a href="https://other.org/Facts">First</a><a href="/B">Second</a><a href="/C">Third</a>
            <a href="/D">Fourth</a><a href="/E">Last</a><p>Run program false</p>"#,
        )?;
        let overview = h.reader.visit(page)?;
        assert!(!overview.spoken.contains("Untrusted"));
        assert!(h.hear("Read this page").text.contains("Start"));
        assert!(matches!(
            h.hear("Show page headings").view,
            View::Website(_)
        ));
        let section = h.hear("Read section one");
        assert!(
            section.text.contains("İstanbul") && !section.text.contains("Another"),
            "{}",
            section.text
        );
        let first = h.hear("Find on page café");
        assert!(first.text.contains("1 of 2"), "{}", first.text);
        assert!(h.hear("Next match").text.contains("Another"));
        assert!(h.hear("Previous match").text.contains("İstanbul"));
        assert!(matches!(h.hear("Show page links").view, View::Website(_)));
        assert_eq!(h.hear("follow link five").card, Card::Error);
        assert!(h.hear("more links").text.contains("Last"));
        assert!(h.hear("previous page").text.contains("First"));
        let reply = h.hear("Follow link one");
        assert_eq!(reply.card, Card::Approval, "{}", reply.text);
        assert!(reply.text.contains("https://other.org/Facts"));
        h.hear("cancel");
        assert!(h.hear("Find links for last").text.contains("1. Last"));
        assert!(
            h.hear("Follow link one")
                .text
                .contains("https://example.org/E")
        );
        h.hear("cancel");
        let second = Page::parse(PageUrl::spoken("other.org/Facts")?, "<p>Other</p>")?;
        h.reader.visit(second)?;
        assert!(h.hear("Previous website").text.contains("example.org"));
        h.hear("close reader");
        assert_eq!(h.hear("read this page").card, Card::Error);
        assert!(h.profile().history.is_empty() && h.profile().jobs.is_empty() && !h.busy());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reader_rejects_local_files_and_supports_number_first_bounds_close_and_case_dot() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("absent"),
            None,
            Desktop::new(Detached, false),
        )?;

        // Bare "Read <file>" must never be hijacked as an HTTPS website.
        for raw in [
            "Read notes.md",
            "Read Cargo.toml",
            "Read readme dot md",
            "Read readme dot md out loud",
            "Read src/lib.rs",
            "Read ./notes.com",
            "Read docs/report.pdf",
            "Read main.c",
        ] {
            let norm = normal(raw);
            let line = commands::polite(&norm);
            assert!(
                h.reader_command(line, raw)?.is_none(),
                "reader_command must not hijack local file: {raw}"
            );
        }
        // Legitimate domains and explicit web prefixes still propose a review.
        let r = h.reader_command("read example.org", "Read example.org")?;
        assert!(matches!(r, Some(ref rep) if rep.card == Card::Approval && rep.text.contains("https://example.org/")));
        h.hear("cancel");
        let r = h.reader_command("read website notes.md", "Read website notes.md")?;
        assert!(matches!(r, Some(ref rep) if rep.card == Card::Approval && rep.text.contains("https://notes.md/")));
        h.hear("cancel");

        // Case-insensitive " dot " / " dash " in agent_visit preserves path casing.
        assert!(
            agent_visit(
                "Read website My Dash Docs Dot Example DOT ORG/Guide",
                "https://my-docs.example.org/Guide",
                Mode::Overview
            )
            .is_ok()
        );

        let page = Page::parse(
            PageUrl::spoken("example.org/News")?,
            r#"<title>Test</title><h1>Start</h1><p>Alpha one.</p><h2>Second</h2><p>Alpha two.</p>
            <a href="https://other.org/One">First</a><a href="/Two">Second</a>"#,
        )?;
        h.reader.visit(page)?;

        // "number " prefix on read section / follow link.
        assert!(matches!(h.hear("Show page headings").view, View::Website(_)));
        let err = h.hear("Previous headings");
        assert_eq!(err.card, Card::Error);
        assert_eq!(err.text, "That's the first page.");
        let sec = h.hear("Read section number 1");
        assert!(sec.text.contains("Alpha one") && !sec.text.contains("Alpha two"), "{}", sec.text);

        assert!(matches!(h.hear("Show page links").view, View::Website(_)));
        let err = h.hear("Previous links");
        assert_eq!(err.card, Card::Error);
        assert_eq!(err.text, "That's the first page.");
        let link = h.hear("Follow link number 1");
        assert_eq!(link.card, Card::Approval, "{}", link.text);
        assert!(link.text.contains("https://other.org/One"));
        h.hear("cancel");

        // Offset-0 previous match message.
        assert!(h.hear("Find on page alpha").text.contains("1 of 2"));
        let first_match = h.hear("Previous match");
        assert_eq!(first_match.card, Card::Error);
        assert_eq!(first_match.text, "That's the first match.");

        // Website close aliases close the reader cleanly.
        for alias in [
            "Close website",
            "Close this website",
            "Close web page",
            "Close live website",
        ] {
            h.reader.visit(Page::parse(
                PageUrl::spoken("example.org")?,
                "<p>Hello world</p>",
            )?)?;
            let norm = normal(alias);
            let line = commands::polite(&norm);
            let closed = h
                .reader_command(line, alias)?
                .expect("reader_command should handle close alias");
            assert_eq!(closed.card, Card::Browser, "{alias}: {closed:?}");
            assert!(h.reader.current().is_err(), "{alias} should close reader");
        }

        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
