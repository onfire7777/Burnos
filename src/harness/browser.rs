//! Intent recognition for direct visits and searches. These requests stay
//! out of model context, long-term memory and job histories.
use super::*;
use crate::{
    platform::applications::Request as AppRequest,
    web::{Engine, Site},
};

fn query(line: &str, default: Engine) -> Option<(Engine, &str)> {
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
    if let Some(tail) = suffix(line, &["open ", "go to ", "visit "])
        && let Some((service, q)) = tail
            .split_once(" and search for ")
            .or_else(|| tail.split_once(" and look for "))
            .or_else(|| tail.split_once(" then search for "))
    {
        return Some((Engine::named(service)?, q));
    }
    if let Some(tail) = suffix(line, &["look up ", "search for ", "find "])
        && let Some((q, service)) = tail.rsplit_once(" on ")
    {
        return Some((Engine::named(service)?, q));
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
            Site::search(engine, &recall::spoken_tail(raw, q), pref.quick)?
        } else if let Some(name) = suffix(
            line,
            &[
                "go to ",
                "visit ",
                "open website ",
                "open the website ",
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
        drop(h);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
