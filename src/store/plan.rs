//! Project-local Reformed todo state. Numeric IDs are stable within a
//! project and are never derived from the visible row or a vector index.
use super::*;
pub(crate) const MAX_ITEMS: usize = 64;
const MISSING: &str = "Say show my plan and use the number of an item in this project.";

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Progress {
    #[default]
    Pending,
    InProgress,
    Completed,
}
impl Progress {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::InProgress => "In progress",
            Self::Completed => "Completed",
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    High,
    #[default]
    Medium,
    Low,
}
impl Priority {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
        }
    }
}

/// Reformed Agent's todo argument names and status values. No proposed
/// operation carries an approval or a target project.
#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Todo {
    Create {
        title: String,
        description: Option<String>,
        #[serde(default)]
        priority: Priority,
    },
    Update {
        id: String,
        title: Option<String>,
        description: Option<String>,
        status: Option<Progress>,
        priority: Option<Priority>,
    },
    List {
        status: Option<Progress>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Item {
    pub id: u64,
    pub title: String,
    pub description: String,
    pub status: Progress,
    pub priority: Priority,
    pub job: Option<u64>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Plan {
    pub items: Vec<Item>,
    last: u64,
}
impl Plan {
    pub fn item(&self, id: u64) -> Result<&Item> {
        self.items
            .iter()
            .find(|i| i.id == id)
            .ok_or_else(|| MISSING.into())
    }
    pub fn next_id(&self) -> Result<u64> {
        self.last
            .max(self.items.iter().map(|i| i.id).max().unwrap_or_default())
            .checked_add(1)
            .ok_or("Plan item numbers are full.".into())
    }
    pub fn put(&mut self, entry: Item) -> Result<()> {
        if let Some(slot) = self.items.iter_mut().find(|i| i.id == entry.id) {
            *slot = entry;
        } else {
            if self.items.len() >= MAX_ITEMS {
                return Err("The project plan is full. Remove a completed item first.".into());
            }
            if entry.id != self.next_id()? {
                return Err("The plan changed. Please ask again.".into());
            }
            self.last = entry.id;
            self.items.push(entry);
        }
        Ok(())
    }
    pub fn remove(&mut self, id: u64) -> Result<()> {
        let pos = self.items.iter().position(|i| i.id == id).ok_or(MISSING)?;
        self.items.remove(pos);
        Ok(())
    }
    pub fn ordered(&self, status: Option<Progress>) -> Vec<&Item> {
        let mut rows = self
            .items
            .iter()
            .filter(|i| status.is_none_or(|s| i.status == s))
            .collect::<Vec<_>>();
        rows.sort_by_key(|i| {
            (
                match i.status {
                    Progress::InProgress => 0,
                    Progress::Pending => 1,
                    Progress::Completed => 2,
                },
                i.priority,
                i.id,
            )
        });
        rows
    }
}
