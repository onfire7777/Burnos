//! An explicit, short-lived numbered view of the front window. Indices in
//! the filtered list refer back to the original native discovery order.
use super::*;
use crate::tools::{normal, number};
use std::time::{Duration, Instant};

type Snapshot = (Target, Vec<String>, Option<Controls>);

const ROWS: usize = 4;
const FRESH: Duration = Duration::from_secs(45);
const STALE: &str = "Those controls changed or expired. Say show controls again.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Controls {
    pub fields: bool,
    pub window: String,
    pub first: usize,
    pub labels: Vec<String>,
    pub total: usize,
}
impl Controls {
    pub(crate) fn more(&self) -> bool {
        self.first + self.labels.len() <= self.total
    }
    pub(crate) fn spoken(&self) -> String {
        let mut lines = Vec::new();
        for (i, label) in self.labels.iter().enumerate() {
            lines.push(format!("{}. {}", self.first + i, clip(label, 48)))
        }
        let next = if self.fields && self.more() {
            ". Say more fields for the next page."
        } else if self.fields {
            ". Say focus field and its number."
        } else if self.more() {
            ". Say more controls for the next page."
        } else {
            ". Say click control and its number."
        };
        format!("{}. {}{next}", clip(&self.window, 48), lines.join(". "))
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Selection {
    pub index: usize,
    pub number: usize,
    pub label: String,
    pub occurrence: usize,
    pub count: usize,
}

pub(super) struct Listing {
    fields: bool,
    created: Instant,
    target: Target,
    labels: Vec<String>,
    positions: Vec<usize>,
    page: usize,
}

fn infer_control_role(label: &str, fields: bool) -> deep_use::ControlRole {
    let norm = normal(label);
    if fields {
        if norm.contains("search")
            || norm.contains("find")
            || norm.contains("filter")
            || norm.contains("address")
            || norm.contains("omnibox")
            || norm.contains("url")
            || norm.contains("location bar")
        {
            deep_use::ControlRole::SearchField
        } else if norm.contains("body")
            || norm.contains("comment")
            || norm.contains("message")
            || norm.contains("editor")
            || norm.contains("notes")
        {
            deep_use::ControlRole::TextArea
        } else {
            deep_use::ControlRole::TextField
        }
    } else if !norm.ends_with(" button")
        && (norm == "search"
            || norm.contains("search box")
            || norm.contains("search bar")
            || norm.contains("search field")
            || norm.contains("smart search")
            || norm.contains("address bar")
            || norm.contains("address and search")
            || norm.contains("location bar")
            || norm.contains("url bar")
            || norm.contains("omnibox"))
    {
        deep_use::ControlRole::SearchField
    } else if !norm.ends_with(" button")
        && (norm.contains("text field")
            || norm.contains("text box")
            || norm.contains("textbox")
            || norm.contains("input field")
            || norm.contains("input box"))
    {
        deep_use::ControlRole::TextField
    } else if norm.contains("checkbox") || norm.contains("check box") {
        deep_use::ControlRole::CheckBox
    } else if norm.contains("toggle") || norm.contains("switch") {
        deep_use::ControlRole::Switch
    } else if norm.contains("radio") {
        deep_use::ControlRole::RadioButton
    } else if norm.contains("slider") {
        deep_use::ControlRole::Slider
    } else if norm.contains("link") || norm.contains("hyperlink") {
        deep_use::ControlRole::Link
    } else if norm.contains("dropdown")
        || norm.contains("drop down")
        || norm.contains("menu")
        || norm.contains("picker")
        || norm.contains("combo")
    {
        deep_use::ControlRole::MenuButton
    } else if (norm == "tab" || norm.ends_with(" tab"))
        && !norm.starts_with("close ")
        && !norm.starts_with("new ")
        && !norm.starts_with("reopen ")
        && !norm.starts_with("open ")
    {
        deep_use::ControlRole::Tab
    } else {
        deep_use::ControlRole::Button
    }
}

fn click_hints_field(text: &str) -> bool {
    let norm = normal(text);
    const FIELD_HINTS: &[&str] = &[
        "search box",
        "search bar",
        "search field",
        "search input",
        "address bar",
        "address and search bar",
        "location bar",
        "url bar",
        "omnibox",
        "text field",
        "text input",
        "text box",
        "textbox",
        "input field",
        "input box",
        "edit field",
        "edit box",
        "text area",
        "textarea",
        "message box",
        "comment box",
        "field",
        "input",
        "search",
    ];
    FIELD_HINTS.iter().any(|hint| {
        norm == *hint
            || norm.ends_with(&format!(" {hint}"))
            || norm.starts_with(&format!("{hint} "))
            || norm.contains(&format!(" {hint} "))
    })
}

impl Listing {
    pub(super) fn new(
        target: Target,
        labels: Vec<String>,
        query: &str,
        exact: bool,
    ) -> Result<Self> {
        Self::build(target, labels, query, exact, false)
    }
    fn build(
        target: Target,
        labels: Vec<String>,
        query: &str,
        exact: bool,
        fields: bool,
    ) -> Result<Self> {
        let query = normal(query);
        let mut positions = labels
            .iter()
            .enumerate()
            .filter_map(|(i, label)| {
                if label.len() > 768 || label.chars().any(char::is_control) {
                    return None;
                }
                let text = normal(label);
                (!text.is_empty()
                    && (if exact {
                        text == query
                    } else {
                        query.split_whitespace().all(|word| text.contains(word))
                    }))
                .then_some(i)
            })
            .collect::<Vec<_>>();
        if positions.is_empty() && !exact && !query.is_empty() {
            let snapshots: Vec<deep_use::ControlSnapshot> = labels
                .iter()
                .enumerate()
                .filter_map(|(i, label)| {
                    if label.len() > 768 || label.chars().any(char::is_control) {
                        return None;
                    }
                    let trimmed = label.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    let role = infer_control_role(trimmed, fields);
                    Some(
                        deep_use::ControlSnapshot::new(i.to_string(), i + 1, trimmed, role)
                            .with_editable(fields || role.is_editable()),
                    )
                })
                .collect();
            match deep_use::resolve_semantic_target(&query, &snapshots) {
                deep_use::SemanticResolution::Unique(id) => {
                    if let Ok(idx) = id.parse::<usize>()
                        && idx < labels.len()
                    {
                        positions.push(idx);
                    }
                }
                deep_use::SemanticResolution::Ambiguous(candidates) => {
                    for cand in candidates {
                        if let Ok(idx) = cand.id.parse::<usize>()
                            && idx < labels.len()
                            && !positions.contains(&idx)
                        {
                            positions.push(idx);
                        }
                    }
                }
                deep_use::SemanticResolution::NotFound => {}
            }
        }
        if positions.is_empty() {
            return Err(if query.is_empty() {
                "This window doesn't expose any usable controls."
            } else {
                "I couldn't find a matching control. Say show controls."
            }
            .into());
        }
        Ok(Self {
            fields,
            created: Instant::now(),
            target,
            labels,
            positions,
            page: 0,
        })
    }
    fn fields(target: Target, labels: Vec<String>, query: &str, exact: bool) -> Result<Self> {
        Self::build(target, labels, query, exact, true).map_err(|_| {
            if query.is_empty() {
                "I couldn't find any accessible, editable fields here."
            } else {
                "I couldn't match that field. Say show fields."
            }
            .into()
        })
    }
    pub(super) fn page(&self) -> Controls {
        let start = self.page * ROWS;
        Controls {
            fields: self.fields,
            window: self.target.window.clone(),
            first: start + 1,
            total: self.positions.len(),
            labels: self.positions[start..]
                .iter()
                .take(ROWS)
                .map(|&i| self.labels[i].clone())
                .collect(),
        }
    }
    pub(super) fn select(&self, spoken: &str) -> Result<Selection> {
        let n = match spoken {
            "first" => 1,
            "second" | "too" | "to" => 2,
            "third" => 3,
            "fourth" | "for" => 4,
            "fifth" => 5,
            "sixth" => 6,
            "seventh" => 7,
            "eighth" => 8,
            _ => number(spoken)
                .and_then(|s| usize::try_from(s).ok())
                .ok_or("Say click control, followed by its number.")?,
        };
        if n == 0 || n > self.positions.len() {
            return Err("That number isn't in the list. Say show controls.".into());
        }
        if (n - 1) / ROWS != self.page {
            return Err(
                "Choose a control on the current page. Say more controls or previous controls."
                    .into(),
            );
        }
        let index = self.positions[n - 1];
        let label = &self.labels[index];
        let key = normal(label);
        let mut count = 0;
        let mut occurrence = 0;
        for (i, entry) in self.labels.iter().enumerate() {
            if normal(entry) == key {
                count += 1;
                if i == index {
                    occurrence = count;
                }
            }
        }
        Ok(Selection {
            index,
            number: n,
            label: label.clone(),
            occurrence,
            count,
        })
    }
}

pub enum Resolution {
    Action(Proposal),
    Choose(Controls),
}

impl Desktop {
    pub(crate) fn capture(&mut self, intended: &Target, query: &str) -> Result<Controls> {
        self.invalidate_list();
        if intended != &self.available()? {
            return Err(STALE.into());
        }
        let labels = self.backend.refresh(intended)?;
        if intended != &self.available()? {
            return Err(STALE.into());
        }
        let list = Listing::new(intended.clone(), labels, query, false)?;
        let page = list.page();
        self.listing = Some(list);
        Ok(page)
    }
    pub(crate) fn available(&mut self) -> Result<Target> {
        let t = self.backend.focus()?;
        if t.secure {
            return Err("Protected field. Screen reading is paused.".into());
        }
        Ok(t)
    }

    pub fn fields(&mut self, query: &str) -> Result<Controls> {
        self.invalidate_list();
        let target = self.available()?;
        let labels = self.backend.fields(&target)?;
        if self.available()? != target {
            return Err(STALE.into());
        }
        let listing = Listing::fields(target, labels, query, false)?;
        let page = listing.page();
        self.listing = Some(listing);
        Ok(page)
    }

    pub fn controls(&mut self, query: &str) -> Result<Controls> {
        self.invalidate_list();
        let target = self.available()?;
        let labels = self.backend.labels(&target)?;
        let listing = Listing::new(target, labels, query, false)?;
        let page = listing.page();
        self.listing = Some(listing);
        Ok(page)
    }

    /// Read only from the process that actually received the action. A focus
    /// switch mid-read discards the entire result, including click targets.
    pub(crate) fn observe(
        &mut self,
        pid: i32,
        query: &str,
        exact: bool,
        fields: bool,
    ) -> Result<Option<Snapshot>> {
        self.invalidate_list();
        let target = self.available()?;
        if pid <= 0 || target.pid != pid {
            return Ok(None);
        }
        let labels = if fields {
            self.backend.fields(&target)?
        } else {
            self.backend.refresh(&target)?
        };
        if self.available()? != target {
            return Ok(None);
        }
        let listing = if fields {
            Listing::fields(target.clone(), labels.clone(), query, exact).or_else(|err| {
                if exact && !query.trim().is_empty() {
                    Listing::fields(target.clone(), labels.clone(), query, false)
                } else {
                    Err(err)
                }
            })
        } else {
            Listing::new(target.clone(), labels.clone(), query, exact).or_else(|err| {
                if exact && !query.trim().is_empty() {
                    Listing::new(target.clone(), labels.clone(), query, false)
                } else {
                    Err(err)
                }
            })
        }
        .ok();
        let page = listing.as_ref().map(Listing::page);
        self.listing = listing;
        Ok(Some((target, labels, page)))
    }
    fn checked_list(&mut self) -> Result<&mut Listing> {
        let Some(snapshot) = &self.listing else {
            return Err(STALE.into());
        };
        if snapshot.created.elapsed() > FRESH
            || self.backend.focus().ok().as_ref() != Some(&snapshot.target)
        {
            self.invalidate_list();
            return Err(STALE.into());
        }
        self.listing.as_mut().ok_or_else(|| STALE.into())
    }

    /// If geometry is missing, keep a gap rather than renumbering controls.
    pub(crate) fn markers(&mut self, page: &Controls) -> Vec<Marker> {
        let Some(list) = self
            .listing
            .as_ref()
            .filter(|l| l.created.elapsed() <= FRESH && l.page() == *page)
        else {
            return vec![];
        };
        let start = list.page * ROWS;
        let ids = &list.positions[start..start + page.labels.len()];
        let Ok(areas) = self.backend.locations(&list.target, ids) else {
            return vec![];
        };
        if areas.len() != ids.len() {
            return vec![];
        }
        areas
            .into_iter()
            .enumerate()
            .filter_map(|(i, bounds)| {
                Some(Marker {
                    pid: list.target.pid,
                    number: page.first + i,
                    bounds: bounds?,
                })
            })
            .collect()
    }

    pub fn repeat_controls(&mut self) -> Result<Controls> {
        Ok(self.checked_list()?.page())
    }

    pub fn page(&mut self, forward: bool) -> Result<Controls> {
        let listing = self.checked_list()?;
        if forward {
            if (listing.page + 1) * ROWS >= listing.positions.len() {
                return Err("That was the last page of controls.".into());
            }
            listing.page += 1;
        } else {
            listing.page = listing
                .page
                .checked_sub(1)
                .ok_or("That's the first page of controls.")?;
        }
        Ok(listing.page())
    }

    pub fn choose(&mut self, spoken: &str) -> Result<Proposal> {
        self.choose_from(spoken, false)
    }

    fn choose_from(&mut self, spoken: &str, fields: bool) -> Result<Proposal> {
        let listing = self.checked_list()?;
        if listing.fields != fields {
            return Err(if fields {
                "Say show fields before choosing a field number."
            } else {
                "Say show controls before choosing a button."
            }
            .into());
        }
        let selected = listing.select(spoken)?;
        let target = listing.target.clone();
        let observed_labels = (!fields).then(|| std::mem::take(&mut listing.labels));
        let command = if fields {
            Command::FocusField(normal(&selected.label))
        } else {
            Command::Click(normal(&selected.label))
        };
        self.listing = None;
        Ok(Proposal {
            command,
            target,
            selected: Some(selected),
            observed_labels,
            generation: self.generation,
        })
    }
    pub fn resolve(&mut self, command: Command) -> Result<Resolution> {
        if let Command::FocusField(request) = &command {
            let n = request.trim_start_matches("number ");
            if number(n).is_some()
                || matches!(
                    n,
                    "first"
                        | "second"
                        | "third"
                        | "fourth"
                        | "fifth"
                        | "sixth"
                        | "seventh"
                        | "eighth"
                        | "too"
                        | "to"
                        | "for"
                )
            {
                return self.choose_from(n, true).map(Resolution::Action);
            }
        }
        self.invalidate_list();
        let target = self.available()?;
        let mut command = command;
        let mut selected = None;
        let mut observed_labels = None;
        match &command {
            Command::Point(_) => return Err("Say show grid first.".into()),
            Command::Shortcut(op) => self.check_shortcut(*op, &target)?,
            Command::Type(text) => {
                if !target.editable {
                    return Err("Choose an editable text field first.".into());
                }
                if text.chars().any(char::is_control) {
                    return Err("Control characters are not typed".into());
                }
            }
            Command::FocusField(text) => {
                if text.trim().is_empty() {
                    return Err("Name a field to focus.".into());
                }
                let labels = self.backend.fields(&target)?;
                if self.available()? != target {
                    return Err(STALE.into());
                }
                let (listing, used_fallback) =
                    match Listing::fields(target.clone(), labels.clone(), text, true) {
                        Ok(exact_list) => (exact_list, false),
                        Err(_) => (Listing::fields(target.clone(), labels, text, false)?, true),
                    };
                if listing.positions.len() > 1 {
                    let page = listing.page();
                    self.listing = Some(listing);
                    return Ok(Resolution::Choose(page));
                }
                if used_fallback {
                    let chosen = listing.select("1")?;
                    command = Command::FocusField(normal(&chosen.label));
                    selected = Some(chosen);
                }
                // Observation compares button labels. Field names stay local
                // to the focus request and are not a baseline for buttons.
            }
            Command::Click(text) => {
                if text.trim().is_empty() {
                    return Err("Name a control to click.".into());
                }
                let labels = self.backend.labels(&target)?;
                let (listing, used_fallback) =
                    match Listing::new(target.clone(), labels.clone(), text, true) {
                        Ok(exact_list) => (exact_list, false),
                        Err(_) => match Listing::new(target.clone(), labels, text, false) {
                            Ok(sem_list) => (sem_list, true),
                            Err(click_err) => {
                                if click_hints_field(text)
                                    && let Ok(field_labels) = self.backend.fields(&target)
                                {
                                    if self.available()? != target {
                                        return Err(STALE.into());
                                    }
                                    if let Ok(field_listing) =
                                        Listing::fields(target.clone(), field_labels, text, false)
                                    {
                                        if field_listing.positions.len() > 1 {
                                            let page = field_listing.page();
                                            self.listing = Some(field_listing);
                                            return Ok(Resolution::Choose(page));
                                        }
                                        let chosen = field_listing.select("1")?;
                                        command = Command::FocusField(normal(&chosen.label));
                                        selected = Some(chosen);
                                        return Ok(Resolution::Action(Proposal {
                                            target,
                                            command,
                                            selected,
                                            observed_labels: None,
                                            generation: self.generation,
                                        }));
                                    }
                                }
                                return Err(click_err);
                            }
                        },
                    };
                if listing.positions.len() > 1 {
                    let page = listing.page();
                    self.listing = Some(listing);
                    return Ok(Resolution::Choose(page));
                }
                if used_fallback {
                    let chosen = listing.select("1")?;
                    command = Command::Click(normal(&chosen.label));
                    selected = Some(chosen);
                }
                observed_labels = Some(listing.labels);
            }
            _ => {}
        }
        Ok(Resolution::Action(Proposal {
            target,
            command,
            selected,
            observed_labels,
            generation: self.generation,
        }))
    }
    pub(crate) fn dismiss_controls(&mut self) {
        if self.listing.is_some() {
            self.invalidate_list();
        }
    }
    pub(super) fn invalidate_list(&mut self) {
        self.listing = None;
        self.grid = None;
        self.generation = self.generation.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Listing {
        let target = Target {
            pid: 55,
            window: "Preview".into(),
            focus: "Field".into(),
            secure: false,
            editable: true,
        };
        let labels = [
            "Cancel", "Apply", "Details", "Apply", "Help", "Edit", "Export",
        ];
        Listing::new(target, labels.map(str::to_owned).to_vec(), "", false).unwrap()
    }
    #[test]
    fn expired_control_list_cannot_refresh_itself() {
        let mut listing = sample();
        listing.created = Instant::now() - FRESH - Duration::from_secs(1);
        let mut desktop = Desktop::new(Detached, false);
        desktop.listing = Some(listing);
        assert_eq!(desktop.choose("two").unwrap_err().to_string(), STALE);
        assert!(desktop.listing.is_none());
        assert!(desktop.repeat_controls().is_err());
    }

    #[test]
    fn numbered_controls_preserve_native_identity_and_original_label() {
        let mut listing = sample();
        assert!(listing.page().more());
        assert_eq!(listing.select("four").unwrap().index, 3);
        assert!(listing.select("zero").is_err());
        assert!(listing.select("5").is_err());
        listing.page += 1;
        assert_eq!(listing.select("7").unwrap().label, "Export");
        assert!(listing.select("4").is_err());
        let filtered = Listing::new(listing.target, listing.labels, "app", false).unwrap();
        let second = filtered.select("two").unwrap();
        assert_eq!(second.index, 3);
        assert_eq!(second.number, 2);
        assert_eq!(second.occurrence, 2);
        assert_eq!(second.count, 2);
        assert!(filtered.select("two then exit").is_err());
    }

    struct SemanticMockBackend {
        target: Target,
        labels: Vec<String>,
        fields: Vec<String>,
        dispatched: Vec<(Command, Option<usize>)>,
        chords: Vec<String>,
    }

    impl Backend for SemanticMockBackend {
        fn focus(&mut self) -> Result<Target> {
            Ok(self.target.clone())
        }
        fn labels(&mut self, _: &Target) -> Result<Vec<String>> {
            Ok(self.labels.clone())
        }
        fn fields(&mut self, _: &Target) -> Result<Vec<String>> {
            Ok(self.fields.clone())
        }
        fn dispatch(&mut self, proposal: &Proposal) -> Result<String> {
            self.dispatched
                .push((proposal.command.clone(), proposal.selected_index()));
            Ok("Dispatched.".into())
        }
        fn press_key_chord(
            &mut self,
            chord: &deep_use::KeyChord,
        ) -> std::result::Result<(), String> {
            self.chords.push(chord.display_label());
            Ok(())
        }
    }

    #[test]
    fn resolve_uses_semantic_fallback_rewrites_command_and_falls_back_to_fields() -> Result<()> {
        let backend = SemanticMockBackend {
            target: Target {
                pid: 88,
                window: "Mail".into(),
                focus: "Main".into(),
                editable: false,
                secure: false,
            },
            labels: vec!["Back".into(), "Compose".into(), "Close Tab".into()],
            fields: vec![
                "Smart Search Field".into(),
                "To".into(),
                "Subject".into(),
            ],
            dispatched: Vec::new(),
            chords: Vec::new(),
        };
        let mut desktop = Desktop::new(backend, false);

        // "click compose button" -> exact fails -> semantic fallback matches "Compose" (index 1)
        // with rewritten Command::Click("compose") and selected_index == Some(1).
        let prop = desktop.propose(Command::Click("compose button".into()))?;
        assert_eq!(prop.command, Command::Click("compose".into()));
        assert_eq!(prop.selected_index(), Some(1));
        assert_eq!(desktop.perform(&prop)?, "Dispatched.");

        // "click the search box" -> not in labels -> falls back to backend.fields()
        // -> matches "Smart Search Field" (index 0) as FocusField("smart search field").
        let search_prop = desktop.propose(Command::Click("the search box".into()))?;
        assert_eq!(
            search_prop.command,
            Command::FocusField("smart search field".into())
        );
        assert_eq!(search_prop.selected_index(), Some(0));
        assert_eq!(desktop.perform(&search_prop)?, "Dispatched.");

        // "focus the search box" -> FocusField semantic fallback matches "Smart Search Field".
        let focus_search = desktop.propose(Command::FocusField("the search box".into()))?;
        assert_eq!(
            focus_search.command,
            Command::FocusField("smart search field".into())
        );
        assert_eq!(focus_search.selected_index(), Some(0));

        // Direct key chord dispatch enforces preview_only and delegates to Backend::press_key_chord.
        let chord = deep_use::parse_key_chord("press command shift p", deep_use::Platform::MacOs)
            .expect("valid chord");
        desktop.press_key_chord(&chord).unwrap();
        desktop.preview_only = true;
        assert!(desktop.press_key_chord(&chord).is_err());

        // Detached backend returns default fallback error.
        let mut detached = Desktop::new(Detached, false);
        assert!(detached.press_key_chord(&chord).is_err());
        Ok(())
    }

    #[test]
    fn listing_build_infers_search_field_role_for_non_field_search_controls() -> Result<()> {
        let target = Target {
            pid: 99,
            window: "Browser".into(),
            focus: "Toolbar".into(),
            editable: false,
            secure: false,
        };
        let labels = vec![
            "Back".into(),
            "Smart Search Field".into(),
            "Reload".into(),
        ];
        let listing = Listing::new(target, labels, "the search box", false)?;
        assert_eq!(listing.positions, vec![1]);
        assert_eq!(listing.select("1")?.label, "Smart Search Field");
        Ok(())
    }
}
