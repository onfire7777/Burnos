//! Skills stay inside the single-owner BurnOS store. A voice lesson is a
//! text document. A model never supplies a filesystem path, authority,
//! success signal or import format for these operations.
use super::*;
use std::fs;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Skill {
    pub name: String,
    pub id: String,
    pub revision: u64,
    pub effects: Vec<String>,
    pub scripts: bool,
    pub framework: bool,
}

#[derive(Clone, Debug)]
pub struct Lesson {
    pub name: String,
    pub instruction: String,
    pub previous: Option<Skill>,
}

impl Lesson {
    pub fn new(name: &str, instruction: &str, previous: Option<Skill>) -> Result<Self> {
        let name = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let instruction = instruction.trim();
        if name.is_empty()
            || name.len() > 48
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-'))
            || !name.chars().any(char::is_alphabetic)
            || name == "skill"
            || previous
                .as_ref()
                .is_some_and(|s| normal(&s.name) != name || s.scripts || s.framework)
        {
            return Err("Use a short plain skill name.".into());
        }
        if instruction.is_empty()
            || instruction.len() > 1400
            || !plain(&name)
            || !plain(instruction)
            || instruction.chars().any(char::is_control)
            || instruction.starts_with("---")
        {
            return Err("Use one short spoken instruction without secrets.".into());
        }
        Ok(Self {
            name,
            instruction: instruction.into(),
            previous,
        })
    }

    fn source(&self) -> String {
        // The first sentence helps Mnemosyne find the skill by its purpose.
        let summary = clip(&self.instruction, 180);
        format!(
            "---\nname: {}\ndescription: Use this to {}\n---\n{}\n",
            self.name, summary, self.instruction
        )
    }
}

#[derive(Clone, Debug)]
pub enum Request {
    Find(String),
    Suggest(String),
    Named(String, Purpose),
    Open(Skill, Purpose),
    Teach(Lesson),
    Remove(Skill),
    Rate {
        skill: Skill,
        task: u64,
        success: bool,
    },
}

#[derive(Clone, Debug)]
pub enum Purpose {
    Read,
    Review(String),
    Suggest(String),
    Start {
        goal: String,
        digest: String,
    },
    Execute {
        terminal: u64,
        cwd: PathBuf,
        digest: String,
    },
}

#[derive(Debug)]
pub enum Response {
    Found(Vec<Skill>),
    Document {
        skill: Skill,
        text: String,
        complete: bool,
        purpose: Purpose,
    },
    Saved(Skill),
    Removed(Skill),
    Rated {
        skill: Skill,
        runs: u64,
    },
    Changed,
}
fn plain(s: &str) -> bool {
    !s.trim().is_empty()
        && !s.contains(['\0', '\u{202e}', '\u{202d}'])
        && !crate::harness::sensitive(&normal(s))
}

fn items(v: &Value, key: &str) -> Result<Vec<String>> {
    v[key]
        .as_array()
        .ok_or("Expected a skill list")?
        .iter()
        .map(|i| {
            let s = i
                .as_str()
                .filter(|s| plain(s) && s.len() <= 240)
                .ok_or("Invalid skill data")?;
            Ok(s.to_owned())
        })
        .collect()
}

impl Skill {
    fn parse(s: &Value) -> Result<Self> {
        let name = string(s, "name")?;
        let id = string(s, "skill_id")?;
        if !plain(name)
            || name.len() > 100
            || name.chars().any(char::is_control)
            || id.len() > 120
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
            || !matches!(s["state"].as_str(), Some("active" | "probation" | "labile"))
        {
            return Err("Unavailable skill".into());
        }
        Ok(Self {
            name: name.into(),
            id: id.into(),
            revision: s["revision"]
                .as_u64()
                .filter(|r| *r > 0)
                .ok_or("Missing revision")?,
            effects: items(s, "effects")?,
            scripts: s["scripts"].as_bool().ok_or("Missing script flag")?,
            framework: match s["kind"].as_str() {
                Some("skill") => false,
                Some("burnskill") => true,
                _ => return Err("Unknown skill type".into()),
            },
        })
    }
    fn matches(&self, v: &Value) -> bool {
        v["skill_id"] == self.id && v["revision"] == self.revision && v["name"] == self.name
    }
    /// For voice-created skills we can present the actual instruction once.
    /// A different document retains its front matter and supporting text.
    pub fn instruction<'a>(&self, text: &'a str) -> &'a str {
        if let Some((_, body)) = text.rsplit_once("\n---\n")
            && let Ok(lesson) = Lesson::new(&self.name, body, None)
            && lesson.source() == text
        {
            body.trim()
        } else {
            text
        }
    }

    pub fn source(&self) -> String {
        format!(
            "Mnemosyne skill “{}”, revision {}",
            self.name, self.revision
        )
    }
}

fn suggestions(query: &str, result: &Value) -> Result<Vec<Skill>> {
    let words = |s: &str| {
        context::terms(s)
            .into_iter()
            .filter(|w| {
                w.len() >= 3
                    && !matches!(
                        w.as_str(),
                        "use"
                            | "run"
                            | "skill"
                            | "task"
                            | "agent"
                            | "saved"
                            | "each"
                            | "every"
                            | "time"
                            | "work"
                            | "project"
                            | "local"
                            | "workspace"
                            | "current"
                            | "named"
                            | "called"
                            | "request"
                            | "approval"
                    )
            })
            .collect::<Vec<_>>()
    };
    let query_terms = words(query);
    let mut named = Vec::new();
    let mut related = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for v in result["skills"]
        .as_array()
        .ok_or("Missing matching skills")?
        .iter()
        .take(10)
    {
        let Ok(skill) = Skill::parse(v) else { continue };
        if skill.scripts || !seen.insert(skill.id.clone()) || skill.name.len() > 48 {
            continue;
        }
        if !words(&skill.name).is_empty() && context::contains_topic(&skill.name, query) {
            named.push(skill);
            continue;
        }
        let terms = words(v["applicability"].as_str().unwrap_or_default());
        if terms.iter().filter(|w| query_terms.contains(w)).count() >= 2 {
            related.push(skill);
        }
    }
    let mut chosen = if named.is_empty() { related } else { named };
    chosen.truncate(3);
    Ok(chosen)
}

struct Draft(PathBuf);
impl Drop for Draft {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0.join("SKILL.md"));
        let _ = fs::remove_dir(&self.0);
    }
}

impl Server {
    fn skill_catalog(&mut self, query: &str) -> Result<Vec<Skill>> {
        let v = self.invoke(
            "skill_search",
            json!({"query":clip(query,500),"available":["memory"],"limit":10}),
        )?;
        Ok(v["skills"]
            .as_array()
            .ok_or("Missing skill catalog")?
            .iter()
            .filter_map(|s| Skill::parse(s).ok())
            .collect())
    }

    fn current(&mut self, skill: &Skill) -> Result<bool> {
        // A revision may still be readable after replacement. It must also
        // still be the eligible revision returned by the catalog.
        Ok(self.skill_catalog("")?.contains(skill))
    }

    fn skill_text(&mut self, skill: &Skill) -> Result<(String, bool)> {
        const LIMIT: usize = 12_000;
        let mut v=self.invoke("skill_get",json!({"skill_id":skill.id,"revision":skill.revision,"section":"document","limit":LIMIT}))?;
        if !skill.matches(&v) || v["offset"] != 0 {
            return Err("Skill reference changed".into());
        }
        let main = string(&v, "text")?;
        if !plain(main) {
            return Err("Private or empty skill".into());
        }
        let mut text = main.to_owned();
        let mut complete =
            v["more"] == false && v["total"] == main.chars().count() && !skill.scripts;
        if skill.framework {
            return Ok((text, complete));
        }
        let file = string(&v, "file")?.to_string();
        let files = items(&v, "files")?;
        if !files.contains(&file) || items(&v, "effects")? != skill.effects {
            return Err("Invalid skill document".into());
        }
        for part in files.into_iter().filter(|f| *f != file) {
            let allowed = part
                .split('/')
                .all(|p| !p.is_empty() && !matches!(p, "." | ".."))
                && !part.contains(['\\', ':'])
                && part.to_ascii_lowercase().ends_with(".md");
            if !allowed || text.len() >= LIMIT || !complete {
                complete = false;
                break;
            }
            v = self.invoke(
                "skill_get",
                json!({"skill_id":skill.id,"revision":skill.revision,
                "attachment":part,"limit":LIMIT-text.len()}),
            )?;
            let body = string(&v, "text")?;
            if !skill.matches(&v) || v["offset"] != 0 || !plain(body) {
                return Err("Invalid supporting document".into());
            }
            complete = v["more"] == false && v["total"] == body.chars().count();
            text.push_str(&format!("\n[{part}]\n{body}"));
        }
        Ok((text, complete))
    }

    fn teach(&mut self, lesson: Lesson) -> Result<Response> {
        let Lesson {
            name,
            instruction,
            previous,
        } = lesson;
        let lesson = Lesson::new(&name, &instruction, previous)?;
        // Refuse collisions with a different, retired or unavailable skill.
        let all = self.invoke("skill_search", json!({"query":"","include_drafts":true}))?;
        let mut same = all["skills"]
            .as_array()
            .ok_or("Missing skill catalog")?
            .iter()
            .filter(|s| s["name"].as_str().is_some_and(|s| normal(s) == name));
        let target = same.next();
        if same.next().is_some()
            || match (&lesson.previous, target) {
                (None, None) => false,
                (Some(old), Some(v)) => !old.matches(v) || !self.current(old)?,
                _ => true,
            }
        {
            return Ok(Response::Changed);
        }
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|_| "Cannot stage lesson")?;
        let temp = self.root.join(format!(".lesson-{}", URL.encode(salt)));
        fs::create_dir(&temp)?;
        let draft = Draft(temp);
        let source = lesson.source();
        store::atomic_write(&draft.0.join("SKILL.md"), source.as_bytes())?;
        let data = self.invoke(
            "framework_import",
            json!({
                "path":draft.0.to_str().ok_or("Invalid skill location")?,
                "model":"local-text","name":name
            }),
        )?;
        drop(draft);
        let id = string(&data, "skill_id")?;
        let Some(active) = self.skill_catalog("")?.into_iter().find(|s| {
            s.id == id
                && s.name == name
                && data["revision"] == s.revision
                && lesson.previous.as_ref().is_none_or(|old| old.id == s.id)
        }) else {
            return Ok(Response::Changed);
        };
        if self.skill_text(&active)? != (source, true) {
            return Err("Lesson readback failed".into());
        }
        Ok(Response::Saved(active))
    }

    pub(super) fn skill_operation(&mut self, call: Request) -> Result<Response> {
        match call {
            Request::Find(query) => Ok(Response::Found(self.skill_catalog(&query)?)),
            Request::Suggest(query) => {
                // A ranked result on its own can reflect a single common word.
                // Require a matching name or descriptive words in addition.
                let v = self.invoke(
                    "skill_search",
                    json!({"query":query,"available":["memory"],"limit":10}),
                )?;
                Ok(Response::Found(suggestions(&query, &v)?))
            }
            Request::Named(name, purpose) => {
                let speech = |s: &str| normal(&s.replace(['-', '_'], " "));
                let mut exact = self
                    .skill_catalog("")?
                    .into_iter()
                    .filter(|s| speech(&s.name) == speech(&name));
                let Some(skill) = exact.next() else {
                    return Ok(Response::Changed);
                };
                if exact.next().is_some() {
                    return Ok(Response::Changed);
                }
                self.skill_operation(Request::Open(skill, purpose))
            }
            Request::Teach(lesson) => self.teach(lesson),
            Request::Open(skill, purpose) => {
                if !self.current(&skill)? {
                    return Ok(Response::Changed);
                }
                let (text, complete) = self.skill_text(&skill)?;
                if let Purpose::Start { digest, .. } | Purpose::Execute { digest, .. } = &purpose
                    && (!complete || crate::hash_bytes(text.as_bytes()) != *digest)
                {
                    return Ok(Response::Changed);
                }
                Ok(Response::Document {
                    skill,
                    text,
                    complete,
                    purpose,
                })
            }
            Request::Remove(skill) => {
                if !self.current(&skill)? {
                    return Ok(Response::Changed);
                }
                let result = self.invoke("skill_forget", json!({"skill_id":skill.id}))?;
                if result["forgotten"] != skill.id
                    || result["revisions"].as_u64().unwrap_or_default() == 0
                    || self.skill_catalog("")?.iter().any(|r| r.id == skill.id)
                {
                    return Err("Skill removal unconfirmed".into());
                }
                Ok(Response::Removed(skill))
            }
            Request::Rate {
                skill,
                task,
                success,
            } => {
                if !self.current(&skill)? {
                    return Ok(Response::Changed);
                }
                let verdict = if success { "useful" } else { "not useful" };
                let data=self.invoke("skill_outcome",json!({"skill_id":skill.id,"revision":skill.revision,
                    "success":success,"evidence":format!("User explicitly rated the skill {verdict} after completed BurnOS task {task}."),
                    "task":format!("BurnOS task {task}")}))?;
                if data["recorded"] == false
                    || data["skill_id"] != skill.id
                    || data["revision"] != skill.revision
                {
                    return Err("Rating not recorded".into());
                }
                Ok(Response::Rated {
                    skill,
                    runs: data["runs"].as_u64().ok_or("Missing rating receipt")?,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_requires_specific_words_and_excludes_scripts() -> Result<()> {
        let row = |name: &str, id: &str, scripts: bool| {
            json!({"skill_id":id,"name":name,"revision":1,"scripts":scripts,
          "kind":"skill","state":"active","effects":[],"applicability":"count current orders by supplier"})
        };
        let results = json!({"skills":[row("inventory","one",false),row("inventory","one",false),row("scripts","two",true),row("projects","three",false)]});
        assert!(suggestions("how to count votes", &results)?.is_empty());
        assert!(suggestions("check scripts", &results)?.is_empty());
        assert!(suggestions("review reinventorying", &results)?.is_empty());
        assert_eq!(
            suggestions("check inventory and count orders", &results)?.len(),
            1
        );
        assert_eq!(suggestions("list orders by supplier", &results)?.len(), 2);
        Ok(())
    }
    #[test]
    fn voice_lessons_allow_text_only() {
        for (name, words) in [
            ("../topic", "one"),
            ("topic", "one\n---"),
            ("my task", "my password is a test"),
            ("bad/name", "one"),
            ("", "two"),
        ] {
            assert!(Lesson::new(name, words, None).is_err())
        }
        assert!(Lesson::new("review", "Describe the largest change.", None).is_ok());
    }
    #[test]
    #[ignore = "requires a packaged local BURNOS_TEST_MEMORY service"]
    fn skills_survive_restart_and_check_revision_before_use_or_removal() -> Result<()> {
        let root = store::fixture();
        let dir = PathBuf::from(std::env::var("BURNOS_TEST_MEMORY")?);
        let open = || Server::open(&dir, &root);
        let mut s = open()?;
        assert!(s.skill_catalog("")?.is_empty());
        let lesson = Lesson::new("reading list", "Describe each book in one sentence.", None)?;
        let Response::Saved(old) = s.skill_operation(Request::Teach(lesson.clone()))? else {
            panic!("lesson not saved")
        };
        assert_eq!(old.revision, 1);
        assert!(matches!(
            s.skill_operation(Request::Teach(lesson.clone()))?,
            Response::Changed
        ));
        drop(s);
        let mut s = open()?;
        assert_eq!(s.skill_catalog("book")?, vec![old.clone()]);
        assert_eq!(s.skill_text(&old)?, (lesson.source(), true));
        let change = Request::Teach(Lesson::new(
            "reading list",
            "Summarize each novel and give the year.",
            Some(old.clone()),
        )?);
        let Response::Saved(new) = s.skill_operation(change.clone())? else {
            panic!("lesson not revised")
        };
        assert_eq!(new.revision, 2);
        assert_eq!(new.id, old.id);
        assert!(matches!(s.skill_operation(change)?, Response::Changed));
        assert!(matches!(
            s.skill_operation(Request::Open(old.clone(), Purpose::Read))?,
            Response::Changed
        ));
        assert!(matches!(
            s.skill_operation(Request::Open(
                new.clone(),
                Purpose::Start {
                    goal: "summarize this".into(),
                    digest: "stale".into()
                }
            ))?,
            Response::Changed
        ));
        assert!(matches!(
            s.skill_operation(Request::Rate {
                skill: new.clone(),
                task: 1,
                success: false
            })?,
            Response::Rated { runs: 1, .. }
        ));
        assert!(matches!(
            s.skill_operation(Request::Remove(old))?,
            Response::Changed
        ));
        assert!(matches!(
            s.skill_operation(Request::Remove(new))?,
            Response::Removed(_)
        ));
        drop(s);
        let mut s = open()?;
        assert!(s.skill_catalog("")?.is_empty());
        assert_eq!(fs::read_dir(root.join("skill-sources"))?.count(), 0);
        drop(s);
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
