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
            let role = if fields {
                deep_use::ControlRole::TextField
            } else {
                deep_use::ControlRole::Button
            };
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
                    Some(
                        deep_use::ControlSnapshot::new(i.to_string(), i + 1, trimmed, role)
                            .with_editable(fields),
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
            Listing::fields(target.clone(), labels.clone(), query, exact)
        } else {
            Listing::new(target.clone(), labels.clone(), query, exact)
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
                let listing = Listing::fields(target.clone(), labels, text, true)?;
                if listing.positions.len() > 1 {
                    let page = listing.page();
                    self.listing = Some(listing);
                    return Ok(Resolution::Choose(page));
                }
                // Observation compares button labels. Field names stay local
                // to the focus request and are not a baseline for buttons.
            }
            Command::Click(text) => {
                if text.trim().is_empty() {
                    return Err("Name a control to click.".into());
                }
                let labels = self.backend.labels(&target)?;
                let listing = Listing::new(target.clone(), labels, text, true)?;
                if listing.positions.len() > 1 {
                    let page = listing.page();
                    self.listing = Some(listing);
                    return Ok(Resolution::Choose(page));
                }
                observed_labels = Some(listing.labels);
            }
            _ => {}
        }
        Ok(Resolution::Action(Proposal {
            target,
            command,
            selected: None,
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
}
