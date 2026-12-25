//! A dedicated process per live page. No CDP listener, shared profile,
//! executable supplied by a model, or generic MCP dispatch from a prompt.
mod guard;
mod snapshot;
#[cfg(test)]
mod tests;
use super::{Page, PageUrl};
use crate::{Result, browser_runtime as runtime, mcp::Connection, tools::Cancel};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Sender, SyncSender},
    },
    time::{Duration, Instant},
};
const STALE: &str = "The live page changed. Open it again to choose a fresh control.";
const STOPPED: &str = "Live page closed. Say open live website and the address.";
const FAILURE: &str =
    "The live browser didn't confirm the request. Check the page before trying again.";
const LIFETIME: Duration = Duration::from_secs(120);
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
struct Slot;
impl Drop for Slot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}
struct Disposable(PathBuf);
impl Disposable {
    fn new() -> Result<Self> {
        let mut key = [0u8; 16];
        getrandom::fill(&mut key).map_err(|_| "Can't isolate a browser session.")?;
        let dir = env::temp_dir().join(format!("burnos-page-{:032x}", u128::from_le_bytes(key)));
        let make = fs::DirBuilder::new();
        #[cfg(unix)]
        let make = {
            use std::os::unix::fs::DirBuilderExt;
            let mut make = make;
            make.mode(0o700);
            make
        };
        make.create(&dir)?;
        Ok(Self(dir))
    }
}
impl Drop for Disposable {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Press,
    Fill,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Binding {
    key: String,
    pub kind: Kind,
}
#[derive(Clone, Debug)]
pub(crate) enum Operation {
    Refresh,
    Control {
        binding: Binding,
        text: Option<String>,
    },
}

struct Call {
    op: Operation,
    reply: Sender<Result<Page>>,
}
pub(crate) struct Session {
    send: SyncSender<Call>,
    closed: Cancel,
    since: Instant,
}
impl Drop for Session {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}
impl Session {
    pub fn start(url: PageUrl, reply: Sender<Result<Page>>) -> Result<Self> {
        ACTIVE
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < 2).then_some(n + 1)
            })
            .map_err(|_| "A previous browser is closing. Try again shortly.")?;
        let slot = Slot;
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let (send, receive) = mpsc::sync_channel::<Call>(1);
        std::thread::Builder::new()
            .name("burnos-live-page".into())
            .spawn(move || {
                let _slot = slot;
                let mut browser = match Browser::open(url, flag.clone()) {
                    Ok((browser, page)) => {
                        let blocked = page.flagged;
                        if reply.send(Ok(page)).is_err() || blocked {
                            flag.store(true, Ordering::Release);
                            return;
                        }
                        browser
                    }
                    Err(e) => {
                        flag.store(true, Ordering::Release);
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                drop(reply);
                while !flag.load(Ordering::Acquire) {
                    let Ok(call) = receive.recv_timeout(LIFETIME) else {
                        break;
                    };
                    let result = browser.perform(call.op);
                    let stop = !result.as_ref().is_ok_and(|p| !p.flagged);
                    if call.reply.send(result).is_err() || stop {
                        break;
                    }
                }
                flag.store(true, Ordering::Release);
            })?;
        Ok(Self {
            send,
            closed,
            since: Instant::now(),
        })
    }
    pub fn ready(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && self.since.elapsed() < LIFETIME
    }
    pub fn submit(&mut self, op: Operation, reply: Sender<Result<Page>>) -> Result<()> {
        if !self.ready() {
            return Err(STOPPED.into());
        }
        self.send
            .try_send(Call { op, reply })
            .map_err(|_| STOPPED)?;
        self.since = Instant::now();
        Ok(())
    }
}

struct Browser {
    // Drop the process before removing its private scratch directory.
    conn: Connection,
    _dir: Disposable,
    address: PageUrl,
    // Keep only the references that came from the latest server listing.
    bindings: Vec<(Binding, guard::Marker, String, &'static str)>,
    surface: String,
    #[cfg(test)]
    fixture: Option<String>,
}
impl Browser {
    fn launch(address: PageUrl, closed: Cancel, bin: PathBuf) -> Result<Self> {
        let dir = Disposable::new()?;
        let mut cmd = Command::new(bin);
        cmd.env_clear().arg("mcp").current_dir(&dir.0);
        for key in ["SYSTEMROOT", "WINDIR", "LANG", "TZ"] {
            if let Some(value) = env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "TMP",
            "TEMP",
            "TMPDIR",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
        ] {
            cmd.env(key, &dir.0);
        }
        let conn = Connection::browser(&mut cmd, closed)?;
        if conn.name != "obscura-mcp" || conn.version != runtime::VERSION {
            return Err("Unexpected live browser version.".into());
        }
        Ok(Self {
            conn,
            _dir: dir,
            address,
            bindings: vec![],
            surface: String::new(),
            #[cfg(test)]
            fixture: None,
        })
    }
    fn open(address: PageUrl, closed: Cancel) -> Result<(Self, Page)> {
        let executable = runtime::executable()?;
        address.check_host()?;
        if closed.load(Ordering::Acquire) {
            return Err(STOPPED.into());
        }
        let mut browser = Self::launch(address, closed, executable)?;
        browser.call(
            "browser_navigate",
            json!({"url":browser.address.url(),"waitUntil":"load"}),
        )?;
        let page = browser.snapshot(None)?;
        Ok((browser, page))
    }
    // All method names are program constants. Only plain text is accepted,
    // never embedded resources, additional tool calls or web-authored errors.
    fn call(&mut self, name: &'static str, args: Value) -> Result<String> {
        if !matches!(
            name,
            "browser_navigate"
                | "browser_tab_list"
                | "browser_snapshot"
                | "browser_interactive_elements"
                | "browser_links"
                | "browser_extract"
                | "browser_get_attribute"
                | "browser_click"
                | "browser_fill"
        ) {
            return Err(FAILURE.into());
        }
        let v = self
            .conn
            .rpc(
                "tools/call",
                json!({"name":name,"arguments":args}),
                Duration::from_secs(12),
            )
            .map_err(|_| FAILURE)?;
        if !matches!(v.get("isError"), None | Some(Value::Bool(false))) {
            return Err(FAILURE.into());
        }
        let [item] = v["content"].as_array().ok_or(FAILURE)?.as_slice() else {
            return Err(FAILURE.into());
        };
        if item["type"] != "text" {
            return Err(FAILURE.into());
        }
        Ok(item["text"].as_str().ok_or(FAILURE)?.to_owned())
    }
    fn location(&mut self) -> Result<PageUrl> {
        let tabs = self.call("browser_tab_list", json!({}))?;
        if tabs.lines().count() != 1 {
            return Err(STALE.into());
        }
        let url = tabs
            .strip_prefix("* ")
            .and_then(|s| s.split_once("  "))
            .and_then(|(_, s)| s.split_once("  "))
            .map(|(url, _)| url)
            .ok_or(STALE)?;
        #[cfg(test)]
        if self.fixture.as_deref() == Some(url) {
            return Ok(self.address.clone());
        }
        parse_live_location(url, self.address.host())
    }
    fn snapshot(&mut self, review: Option<Review>) -> Result<Page> {
        let location = self.location()?;
        let raw = self.call("browser_snapshot", json!({"max_chars":32000}))?;
        let links = self.call("browser_links", json!({"limit":128}))?;
        // Only this final tool generates the references retained by BurnOS.
        let refs = self.call("browser_interactive_elements", json!({"limit":128}))?;
        if self.location()? != location {
            return Err(STALE.into());
        }
        self.address = location.clone();
        let mut p = snapshot::parse(location, &raw, &refs, &links)?;
        self.remember(&mut p)?;
        if self.location()? != self.address {
            return Err(STALE.into());
        }
        let new_surface = crate::hash_bytes(&serde_json::to_vec(&(
            &p.address.url(),
            &p.title,
            &p.text,
            p.controls
                .iter()
                .map(|c| c.description())
                .collect::<Vec<_>>(),
        ))?);
        p.effect = review.map(|r| r.observe(&p, &refs, self.surface != new_surface));
        self.surface = new_surface;
        Ok(p)
    }
    fn attribute(&mut self, binding: &Binding, name: &'static str) -> Result<String> {
        self.call(
            "browser_get_attribute",
            json!({"ref":binding.key,"attribute":name}),
        )
    }
    fn perform(&mut self, op: Operation) -> Result<Page> {
        let Operation::Control { binding, text } = op else {
            return self.snapshot(None);
        };
        // Keep the original server handle. The server checks its node
        // allocation again when resolving the click or fill.
        let (label, state) = self.validate(&binding)?;
        match (binding.kind, &text) {
            (Kind::Press, None) => {
                self.call("browser_click", json!({"ref":binding.key}))?;
            }
            (Kind::Fill, Some(value)) if valid_text(value) => {
                self.call("browser_fill", json!({"ref":binding.key,"value":value}))?;
            }
            _ => return Err(STALE.into()),
        }
        self.snapshot(Some(Review {
            label,
            state,
            text,
            kind: binding.kind,
        }))
    }
}

pub(crate) fn valid_text(s: &str) -> bool {
    let line = crate::tools::normal(s);
    !line.is_empty()
        && s.len() <= 240
        && !s.chars().any(char::is_control)
        && !crate::harness::sensitive(s)
        && !super::flagged(s)
        && !s.contains('@')
        && s.chars().filter(|c| c.is_numeric()).count() < 6
}

struct Review {
    label: String,
    state: &'static str,
    text: Option<String>,
    kind: Kind,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Entered,
    Checked,
    Unchecked,
    Expanded,
    Collapsed,
    Selected,
    Changed,
    Unknown,
}
impl Effect {
    pub fn message(self) -> &'static str {
        match self {
            Self::Entered => "The field now contains your text.",
            Self::Checked => "The control is now checked.",
            Self::Unchecked => "The control is now unchecked.",
            Self::Expanded => "The control is now expanded.",
            Self::Collapsed => "The control is now collapsed.",
            Self::Selected => "The option is now selected.",
            Self::Changed => "The page changed. Check the result.",
            Self::Unknown => "I couldn't verify a change. Check before trying again.",
        }
    }
    pub fn verified(self) -> bool {
        !matches!(self, Self::Unknown | Self::Changed)
    }
}
impl Review {
    fn observe(&self, page: &Page, refs: &str, changed: bool) -> Effect {
        if page.flagged {
            return Effect::Unknown;
        }
        let mut matching = page.controls.iter().filter(|c| {
            c.label == self.label && c.live.as_ref().is_some_and(|b| b.kind == self.kind)
        });
        if let Some(c) = matching.next()
            && matching.next().is_none()
        {
            if let Some(value) = &self.text {
                return if c
                    .live
                    .as_ref()
                    .is_some_and(|b| snapshot::matches_text(refs, &b.key, value))
                {
                    Effect::Entered
                } else {
                    Effect::Unknown
                };
            }
            if c.state != self.state {
                match c.state {
                    "Checked" => return Effect::Checked,
                    "Unchecked" => return Effect::Unchecked,
                    "Expanded" => return Effect::Expanded,
                    "Collapsed" => return Effect::Collapsed,
                    "Selected" => return Effect::Selected,
                    _ => {}
                }
            }
        }
        if changed {
            Effect::Changed
        } else {
            Effect::Unknown
        }
    }
}

fn same_reviewed_host(actual: &str, reviewed: &str) -> bool {
    if actual == reviewed {
        return true;
    }
    fn bare(host: &str) -> &str {
        host.strip_prefix("www.")
            .filter(|rest| rest.contains('.'))
            .unwrap_or(host)
    }
    bare(actual) == bare(reviewed)
}

fn parse_live_location(raw_url: &str, reviewed_host: &str) -> Result<PageUrl> {
    let without_fragment = raw_url.split('#').next().ok_or(STALE)?;
    if without_fragment.is_empty()
        || without_fragment.len() > 4096
        || without_fragment.chars().any(char::is_control)
    {
        return Err(STALE.into());
    }
    let (base, query) = without_fragment
        .split_once('?')
        .map_or((without_fragment, None), |(base, query)| (base, Some(query)));
    if query.is_some_and(|q| q.chars().any(|c| c.is_control() || c.is_whitespace())) {
        return Err(STALE.into());
    }
    let page = PageUrl::parse(base).map_err(|_| STALE)?;
    if !same_reviewed_host(page.host(), reviewed_host) {
        return Err("The page left the reviewed website. I closed the live session.".into());
    }
    Ok(page)
}

#[cfg(test)]
mod live_location_tests {
    use super::*;

    #[test]
    fn live_location_permits_same_host_queries_and_www_canonicalization_while_stripping_query()
    -> Result<()> {
        let submitted = parse_live_location(
            "https://selenium.dev/selenium/web/submitted-form.html?my-text=hello+world&my-select=2#top",
            "selenium.dev",
        )?;
        assert_eq!(
            submitted.url(),
            "https://selenium.dev/selenium/web/submitted-form.html"
        );
        assert!(!submitted.url().contains('?'));

        // Brackets/pipes in real browser query strings are tolerated and stripped.
        let filtered = parse_live_location(
            "https://example.org/search?filter[0]=a|b&page=1",
            "example.org",
        )?;
        assert_eq!(filtered.url(), "https://example.org/search");

        // www. canonicalization works in both directions.
        let to_www = parse_live_location("https://www.example.org/welcome?ref=home", "example.org")?;
        assert_eq!(to_www.url(), "https://www.example.org/welcome");
        let from_www = parse_live_location("https://example.org/welcome?ref=home", "www.example.org")?;
        assert_eq!(from_www.url(), "https://example.org/welcome");

        // Different hosts or unrelated subdomains are rejected.
        for bad_host in [
            "https://evil.org/search?q=1",
            "https://sub.example.org/page?q=1",
            "https://api.example.org/page",
            "https://www.www.example.org/",
        ] {
            let err = parse_live_location(bad_host, "example.org")
                .unwrap_err()
                .to_string();
            assert!(err.contains("left the reviewed website"), "{bad_host}: {err}");
        }

        // Non-HTTPS, ports, userinfo, local hosts, path traversal, and invalid queries fail.
        for invalid in [
            "http://example.org/search?q=1",
            "https://example.org:8443/search?q=1",
            "https://user@example.org/search?q=1",
            "https://localhost/search?q=1",
            "https://example.org/a/../b?q=1",
            "https://example.org/search?q=bad value",
            "https://example.org/search?q=bad\nvalue",
        ] {
            assert!(parse_live_location(invalid, "example.org").is_err(), "{invalid}");
        }
        Ok(())
    }
}
