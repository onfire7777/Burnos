//! Intent recognition for direct visits and searches. These requests stay
//! out of model context, long-term memory and job histories.
use super::*;
use crate::{
    platform::applications::Request as AppRequest,
    web::{Engine, Site},
};

pub(super) fn strip_search_fillers(query: &str) -> &str {
    let mut s = query.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let next = ["uh", "um", "uhm", "er", "erm"]
            .into_iter()
            .find_map(|filler| {
                let rest = lower.strip_prefix(filler)?;
                let sep = rest.chars().next()?;
                if sep.is_whitespace() || matches!(sep, ',' | '.' | '-' | '—') {
                    let tail = s[filler.len()..]
                        .trim_start_matches(|c: char| {
                            c.is_whitespace() || matches!(c, ',' | '.' | '-' | '—')
                        });
                    (!tail.is_empty()).then_some(tail)
                } else {
                    None
                }
            });
        match next {
            Some(tail) => s = tail,
            None => return s,
        }
    }
}

pub(super) fn explicit_engine(line: &str) -> Option<Engine> {
    if let Some(tail) = suffix(line, &["open ", "go to ", "visit "])
        && let Some((service, _)) = tail.split_once(" and ").or_else(|| tail.split_once(" then "))
        && let Some(engine) = Engine::named(service.trim())
    {
        return Some(engine);
    }
    if let Some((_, service)) = line.rsplit_once(" on ")
        && let Some(engine) = Engine::named(service.trim())
    {
        return Some(engine);
    }
    None
}

fn is_browser_name(service: &str) -> bool {
    matches!(
        service.trim(),
        "safari"
            | "chrome"
            | "google chrome"
            | "firefox"
            | "arc"
            | "edge"
            | "microsoft edge"
            | "brave"
            | "browser"
            | "the browser"
            | "my browser"
            | "web browser"
    )
}

fn query(line: &str, default: Engine) -> Option<(Engine, &str)> {
    if let Some(tail) = suffix(line, &["open ", "go to ", "visit "])
        && let Some((service, q)) = [
            " and search the web for ",
            " and search online for ",
            " and search the internet for ",
            " and search for ",
            " and look for ",
            " and look up ",
            " then search the web for ",
            " then search online for ",
            " then search the internet for ",
            " then search for ",
            " then look for ",
            " then look up ",
        ]
        .into_iter()
        .find_map(|sep| tail.split_once(sep))
    {
        return Engine::named(service)
            .or_else(|| is_browser_name(service).then_some(default))
            .map(|engine| (engine, q));
    }
    if let Some(tail) = suffix(
        line,
        &[
            "search the web on ",
            "search online on ",
            "search the internet on ",
        ],
    ) && let Some((service, q)) = tail.split_once(" for ")
    {
        return Engine::named(service)
            .or_else(|| is_browser_name(service).then_some(default))
            .map(|engine| (engine, q));
    }
    if let Some(q) = suffix(
        line,
        &[
            "search the web for ",
            "search online for ",
            "search the internet for ",
            "web search for ",
            "search web for ",
            "look online for ",
            "look up online ",
        ],
    ) {
        return Some((default, q));
    }
    if let Some(q) = line.strip_prefix("google ")
        && !q.starts_with("chrome")
    {
        return Some((Engine::Google, q));
    }
    if let Some(tail) = line.strip_prefix("search ") {
        let tail = tail.strip_prefix("on ").unwrap_or(tail);
        if let Some((service, q)) = tail.split_once(" for ") {
            return Some((Engine::named(service)?, q));
        }
    }
    if let Some(tail) = suffix(line, &["look up ", "search for ", "find "])
        && let Some((q, service)) = tail.rsplit_once(" on ")
    {
        return Engine::named(service).map(|engine| (engine, q));
    }
    if let Some(q) = line.strip_prefix("look up ") {
        let local_scope = [
            " in my files",
            " in the files",
            " in files",
            " in the project",
            " in this project",
            " in this repo",
            " in the repo",
            " in the workspace",
            " in this workspace",
            " in my workspace",
            " in memory",
            " in my memories",
            " in memories",
            " in my notes",
            " in the document",
            " in cargo",
            " tool",
            " skill",
        ]
        .iter()
        .any(|marker| q.contains(marker));
        if !q.is_empty() && !local_scope {
            return Some((default, q));
        }
    }
    None
}

impl Harness {
    pub(super) fn set_quick_search(&mut self, engine: Option<Engine>) -> Result<Reply> {
        self.data().web.quick = engine;
        self.store.save()?;
        Ok(Reply::new(
            Card::Settings,
            match engine {
                Some(engine) => format!(
                    "Quick searches on {} are on. Say turn off quick searches to ask every time.",
                    engine.name()
                ),
                None => "I'll check with you before opening search results.".into(),
            },
        ))
    }

    pub(super) fn browser_command(&mut self, line: &str, raw: &str) -> Result<Option<Reply>> {
        let line = commands::polite(line);
        if let Some(reply) = self.reader_command(line, raw)? {
            return Ok(Some(reply));
        }
        let pref = self.profile().web;
        if matches!(
            line,
            "show browser settings"
                | "show search settings"
                | "what is my search engine"
                | "which search engine do you use"
        ) {
            let quick = pref
                .quick
                .map(|e| format!("Quick searches on {}.", e.name()))
                .unwrap_or_else(|| "I ask before each search.".into());
            return Ok(Some(Reply::new(
                Card::Settings,
                format!(
                    "Web searches use {}. {quick} Say use Bing for web searches, enable quick searches on YouTube, or turn off quick searches.",
                    pref.engine.name()
                ),
            )));
        }
        if matches!(
            line,
            "disable quick searches"
                | "turn off quick searches"
                | "ask before searches"
                | "ask before searching"
        ) {
            return self.set_quick_search(None).map(Some);
        }
        if let Some(s) = suffix(
            line,
            &[
                "set my search engine to ",
                "set search engine to ",
                "change my search engine to ",
            ],
        )
        .or_else(|| line.strip_prefix("use ")?.strip_suffix(" for web searches"))
        .or_else(|| {
            line.strip_prefix("use ")?
                .strip_suffix(" as my search engine")
        }) {
            let engine = Engine::named(s)
                .filter(|e| e.general())
                .ok_or("Choose DuckDuckGo, Google, Bing or Brave Search.")?;
            self.data().web.engine = engine;
            self.store.save()?;
            return Ok(Some(Reply::new(
                Card::Settings,
                format!("Web searches use {}.", engine.name()),
            )));
        }
        if let Some(s) = suffix(line, &["switch to ", "switch over to "])
            && let Some(engine) = Engine::named(s).filter(|e| e.general())
        {
            self.data().web.engine = engine;
            self.store.save()?;
            return Ok(Some(Reply::new(
                Card::Settings,
                format!("Web searches use {}.", engine.name()),
            )));
        }
        if let Some(s) = suffix(
            line,
            &[
                "enable quick searches on ",
                "enable quick searches for ",
                "turn on quick searches on ",
                "allow quick searches on ",
            ],
        )
        .or_else(|| {
            matches!(line, "enable quick searches" | "turn on quick searches").then_some("the web")
        }) {
            let engine = if s == "the web" {
                pref.engine
            } else {
                Engine::named(s).ok_or("Name a search service, like YouTube or Google.")?
            };
            return Ok(Some(self.review(Action::QuickSearch(engine), format!(
                "Open your spoken searches on {} directly in the browser from now on? This replaces your previous quick search setting.", engine.name()))));
        }
        let site = if let Some((engine, q)) = query(line, pref.engine) {
            let tail = recall::spoken_tail(raw, q);
            Site::search(engine, strip_search_fillers(&tail), pref.quick)?
        } else if let Some(name) = suffix(
            line,
            &[
                "go to ",
                "visit ",
                "open website ",
                "open the website ",
                "pull up ",
                "bring up ",
                "open up ",
                "open ",
            ],
        ) {
            let in_browser = name
                .strip_suffix(" in the browser")
                .or_else(|| name.strip_suffix(" in my browser"))
                .or_else(|| name.strip_suffix(" website"));
            let web = in_browser.is_some()
                || line.starts_with("visit ")
                || line.starts_with("open website ")
                || line.starts_with("open the website ");
            let Some(site) = Site::home(in_browser.unwrap_or(name), web)? else {
                return Ok(None);
            };
            site
        } else {
            return Ok(None);
        };
        if let Some(summary) = site.review().map(str::to_owned) {
            return Ok(Some(self.review(Action::Visit(site), summary)));
        }
        self.launch(AppRequest::Visit(site)).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        desktop::{Desktop, Detached},
        platform::applications::Outcome,
    };

    fn open(request: AppRequest, _: &AtomicBool) -> Result<Outcome> {
        match request {
            AppRequest::Visit(site) => Ok(Outcome::Opened(site.url().into(), None)),
            _ => Err("Expected a website".into()),
        }
    }
    fn finish(h: &mut Harness, mut reply: Reply) -> String {
        let begin = Instant::now();
        while h.busy() {
            if let Some(end) = h.poll() {
                reply = end;
            }
            assert!(begin.elapsed() < Duration::from_secs(3));
            std::thread::yield_now();
        }
        reply.text
    }
    fn approve(h: &mut Harness) -> String {
        let words = h.pending.as_ref().unwrap().words.clone();
        let r = h.hear(&words);
        finish(h, r)
    }
    #[test]
    fn only_intentional_searches_reach_the_os() -> Result<()> {
        let dir = crate::store::fixture();
        let mut h = Harness::open(
            &dir,
            dir.join("no-model"),
            None,
            Desktop::new(Detached, false).with_launcher(open),
        )?;
        let r = h.hear("Open YouTube.");
        assert!(finish(&mut h, r).contains("https://www.youtube.com/"));
        let r = h.hear("Open YouTube and search for Rust & C++ #2.");
        assert_eq!(r.card, Card::Approval, "{}", r.text);
        assert!(r.text.contains("Rust & C++"));
        assert!(approve(&mut h).contains("results?search_query=Rust%20%26%20C%2B%2B%20%232"));
        assert_eq!(h.hear("Search GitHub for bevy").card, Card::Approval);
        h.hear("cancel");
        assert_eq!(h.hear("use Bing for web searches").card, Card::Settings);
        assert_eq!(h.hear("Enable quick searches").card, Card::Approval);
        approve(&mut h);
        let r = h.hear("Search the web for Café.");
        assert!(finish(&mut h, r).contains("bing.com/search?q=Caf%C3%A9"));
        assert_eq!(h.hear("Go to example dot com.").card, Card::Approval);
        assert!(approve(&mut h).contains("https://example.com/"));
        assert_eq!(h.hear("Search Google for snow.").card, Card::Approval);
        h.hear("turn off quick searches");
        assert_eq!(h.hear("Search the web for snow.").card, Card::Approval);
        h.hear("cancel");
        let r = h.hear("Go to Google and search the web for uh the color black.");
        assert_eq!(r.card, Card::Approval, "{}", r.text);
        assert!(
            r.text.contains("Search Google") && r.text.contains("“the color black”"),
            "{}",
            r.text
        );
        assert!(
            approve(&mut h).contains("www.google.com/search?q=the%20color%20black"),
            "explicit Google search should not fall back to DuckDuckGo or keep 'uh'"
        );
        let r = h.hear("Search the web on Bing for um, Rust tutorials.");
        assert_eq!(r.card, Card::Approval, "{}", r.text);
        assert!(
            approve(&mut h).contains("www.bing.com/search?q=Rust%20tutorials"),
            "explicit Bing search should strip leading filler"
        );
        assert_eq!(strip_search_fillers("uh"), "uh");
        for name in [
            "https://someone@example.com",
            "127.0.0.1",
            "file:///temp",
            "javascript:alert(1)",
            "a.b.com/a",
            "example.com&other.com",
            "abc.ru:43",
            "http://example.org",
            "example.local",
            "google.com\\no",
            "x.xn--abc",
        ] {
            assert!(Site::home(name, true).is_err(), "{name}");
        }
        assert!(h.profile().history.is_empty() && h.profile().jobs.is_empty());
        // Natural "look up <query>" and "pull up <domain>" reach the browser
        // without hijacking local app or workspace queries.
        let r = h.hear("Look up how to make sourdough bread");
        assert_eq!(r.card, Card::Approval, "{}", r.text);
        assert!(r.text.contains("sourdough bread"), "{}", r.text);
        h.hear("cancel");
        let r = h.hear("Pull up youtube.com for me");
        let text = finish(&mut h, r);
        assert!(
            text.contains("https://youtube.com/") || text.contains("youtube.com"),
            "{text}"
        );
        assert!(query("look up TODO in my files", Engine::Google).is_none());
        assert!(Site::home("notes", false)?.is_none());
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
