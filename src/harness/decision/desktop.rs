use super::*;
use crate::{
    desktop::{Command, Resolution},
    platform::applications::Request as AppRequest,
    web::Site,
};

impl Harness {
    pub(super) fn computer_goal(
        &mut self,
        p: &Prediction,
        line: &str,
        raw: &str,
    ) -> Result<Option<Reply>> {
        let target = p.target.as_deref().map(normal);
        // Ground an address or a spoken row against the same desktop state
        // as the explicit picker. Never turn a web label into a system action.
        let (_, check) = controls::split(line);
        if check.is_some() || line.contains(" then ") {
            return Ok(None);
        }
        let reply = match p.intent {
            I::Apps => {
                if let Some(r) = self.application_command(line)? {
                    return Ok(Some(r));
                }
                if p.score < 0.42 {
                    return Ok(None);
                }
                self.ask_app_name()
            }
            I::Launch => {
                if line.contains(" and ")
                    || line.contains(" in my browser")
                    || (line.split_whitespace().any(|w| {
                        matches!(
                            w,
                            "folder"
                                | "project"
                                | "terminal"
                                | "website"
                                | "file"
                                | "control"
                                | "link"
                                | "field"
                                | "page"
                                | "model"
                                | "agent"
                                | "task"
                                | "square"
                        )
                    }) || (line.split_whitespace().any(|w| w == "settings")
                        && !line.contains("system settings")
                        && !line.contains("settings app")))
                    || line.starts_with("open app ")
                    || line.starts_with("switch to ")
                {
                    return Ok(None);
                }
                if let Some(r) = self.browser_command(line, raw)? {
                    return Ok(Some(r));
                }
                let Some(name) = applications::open_request(line)
                    .or(target.as_deref())
                    .filter(|s| !s.is_empty())
                else {
                    if p.score > 0.58
                        && !line.contains("browser")
                        && !line.contains("back")
                        && !line.contains("forward")
                    {
                        return Ok(Some(self.ask_tool(
                            "Which app would you like me to open?",
                            vec![],
                            Missing::Application,
                        )));
                    }
                    return Ok(None);
                };
                if p.score < 0.37
                    || line.contains(" tab")
                    || number(name).is_some()
                    || name.contains('.')
                    || name.contains(" dot ")
                {
                    return Ok(None);
                }
                applications::valid_name(name)?;
                self.launch(AppRequest::Open(name.to_owned()))?
            }
            I::SearchWeb | I::Visit => {
                if let Some(r) = self.browser_command(line, raw)? {
                    return Ok(Some(r));
                }
                let Some(target) = p.target.as_deref() else {
                    return Ok(None);
                };
                let site = if p.intent == I::SearchWeb {
                    if normal(target) == line || normal(target) == normal(raw) {
                        return Ok(None);
                    }
                    // A guessed search is reviewed even when the speaker has
                    // enabled quick search for precisely specified queries.
                    let engine = browser::explicit_engine(line).unwrap_or(self.profile().web.engine);
                    let q = browser::strip_search_fillers(target.trim_start_matches("for "));
                    Site::search(engine, q, None)?
                } else {
                    let Some(site) = Site::home(&normal(target), true)? else {
                        return Ok(None);
                    };
                    site
                };
                let review = site
                    .review()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("Open {} in your browser?", site.url()));
                self.review(Action::Visit(site), review)
            }
            I::Page | I::PageControls => {
                if let Some(r) = self.page_control_command(line, raw)? {
                    return Ok(Some(r));
                }
                if let Some(r) = self.reader_command(line, raw)? {
                    return Ok(Some(r));
                }
                if p.intent == I::Page {
                    self.reader.read(None)?
                } else {
                    self.reader.list(reader::Items::Controls, None)?
                }
            }
            I::Observe | I::Controls | I::Grid | I::ReadSelection => {
                let plain = commands::polite(line);
                if matches!(
                    plain,
                    "pause" | "resume" | "stop" | "next" | "continue" | "hold" | "wait"
                ) || (raw.trim_end().ends_with('?')
                    && !plain.starts_with("can you ")
                    && !plain.starts_with("could you ")
                    && !plain.starts_with("would you ")
                    && !plain.starts_with("what is on ")
                    && !plain.starts_with("whats on "))
                {
                    return Ok(None);
                }
                if let Some(r) = self.control_command(line, raw)? {
                    return Ok(Some(r));
                }
                match p.intent {
                    I::Observe => Reply::new(Card::Desktop, self.desktop.describe()?),
                    I::ReadSelection => return self.read_selection(None),
                    I::Grid => {
                        let mut r = Reply::new(Card::Desktop, "Here's the grid. Choose a square.");
                        r.view = View::Grid(self.desktop.show_grid()?);
                        r
                    }
                    _ => controls::display(self.desktop.controls("")?),
                }
            }
            I::Click | I::Fill | I::ScrollUp | I::ScrollDown => {
                let plain = commands::polite(line);
                if matches!(
                    plain,
                    "pause" | "resume" | "stop" | "next" | "continue" | "hold" | "wait"
                ) || (raw.trim_end().ends_with('?')
                    && !plain.starts_with("can you ")
                    && !plain.starts_with("could you ")
                    && !plain.starts_with("would you ")
                    && !plain.starts_with("what is on ")
                    && !plain.starts_with("whats on "))
                {
                    return Ok(None);
                }
                if let Some(r) = self.page_control_command(line, raw)? {
                    return Ok(Some(r));
                }
                let explicit = p.intent != I::Fill
                    && (p.intent != I::Click
                        || target.as_deref().is_none_or(|s| {
                            number(s).is_some()
                                || line.contains("control ")
                                || line.contains("square ")
                                || line.contains("number ")
                                || p.score < 0.40
                                || p.margin < 0.12
                        }));
                if explicit && let Some(r) = self.control_command(line, raw)? {
                    return Ok(Some(r));
                }
                let min_margin = if p.intent == I::Click
                    && p.score >= 0.42
                    && p.conversation + 0.15 < p.score
                {
                    0.09
                } else {
                    0.12
                };
                if p.score < 0.40 || p.margin < min_margin {
                    return Ok(None);
                }
                let mut insert = None;
                let command = match p.intent {
                    I::ScrollUp => Command::Scroll(5),
                    I::ScrollDown => Command::Scroll(-5),
                    I::Click | I::Fill => {
                        let fill = p.intent == I::Fill;
                        let value = p
                            .value
                            .clone()
                            .filter(|v| !sensitive(v) && !self.providers.contains_key(v));
                        if fill && value.is_none() {
                            return Ok(None);
                        }
                        let page = line
                            .split_whitespace()
                            .any(|word| matches!(word, "webpage" | "page" | "site" | "website"));
                        if page {
                            let Some(name) = target else {
                                return Ok(None);
                            };
                            return self
                                .by_label(&name, if fill { value } else { None })
                                .map(Some);
                        }
                        if fill {
                            if let Some(name) = target {
                                insert = value;
                                Command::FocusField(name)
                            } else {
                                return Ok(None);
                            }
                        } else {
                            let Some(name) = target else {
                                return Ok(None);
                            };
                            Command::Click(name)
                        }
                    }
                    _ => unreachable!(),
                };
                match self.desktop.resolve(command)? {
                    Resolution::Choose(c) => controls::display(c),
                    Resolution::Action(proposal) => {
                        if let Some(text) = insert {
                            self.check_agent_text(&text)?;
                            let review = format!(
                                "{} Then insert “{text}” without submitting?",
                                proposal.summary()
                            );
                            if self.desktop.preview_only {
                                Reply::new(Card::Desktop, format!("Preview only. {review}"))
                            } else {
                                self.review(Action::FillField(proposal, text), review)
                            }
                        } else if self.desktop.preview_only {
                            Reply::new(
                                Card::Desktop,
                                format!("Preview only. {}", proposal.summary()),
                            )
                        } else {
                            self.review_desktop(proposal, None)
                        }
                    }
                }
            }
            _ => return Ok(None),
        };
        Ok(Some(reply))
    }
}
