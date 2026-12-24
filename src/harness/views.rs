//! Small, application-owned views. Labels can come from app state or
//! data. A view can never introduce handlers, permissions or commands.
use crate::{models::Selection, speaker, store::Profile};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Standard,
    Page {
        number: usize,
        more: bool,
    },
    Outcome {
        task: u64,
        run: u64,
        goal: String,
        success: bool,
        more: bool,
    },
    VoiceReport {
        report: crate::voice::VoiceReport,
        name_required: bool,
    },
    Facts {
        rows: Vec<(&'static str, String)>,
        hint: &'static str,
    },
    Models {
        items: Vec<ModelRow>,
        total: usize,
    },
    Controls(crate::desktop::Controls),
    Grid(crate::desktop::Grid),
    Question {
        label: String,
        goal: Option<String>,
        text: String,
        choices: Vec<String>,
        hint: &'static str,
    },
    Context {
        active: u64,
        usage: crate::brain::window::Usage,
        memory: String,
        focus: String,
    },
    Folders(FolderPage),
    Apps(FolderPage),
    Website(FolderPage),
    WebControls {
        page: FolderPage,
        position: usize,
    },
    Tasks(TaskPage),
    Plan {
        page: TaskPage,
        filter: Option<crate::store::plan::Progress>,
    },
    Process {
        console: bool,
        accepts_input: bool,
        task: u64,
        terminal: u64,
        seconds: u64,
        program: String,
        folder: String,
        lines: Vec<String>,
    },
    Voices {
        selected: usize,
        preview: Option<usize>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPage {
    pub title: &'static str,
    pub location: String,
    pub first: usize,
    pub total: usize,
    pub names: Vec<String>,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRow {
    pub id: u64,
    pub role: &'static str,
    pub parent: Option<u64>,
    pub goal: String,
    pub state: String,
    pub status: crate::store::Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPage {
    pub title: &'static str,
    pub first: usize,
    pub total: usize,
    pub rows: Vec<TaskRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRow {
    pub number: usize,
    pub label: String,
    pub size: String,
    pub assignment: &'static str,
}
impl ModelRow {
    pub(crate) fn new(number: usize, choice: &Selection, size: String, p: &Profile) -> Self {
        let matches = |active: &Selection| match (choice, active) {
            (Selection::File { name, .. }, Selection::File { name: selected, .. }) => {
                name == selected
            }
            _ => active == choice,
        };
        let assignment = match (matches(&p.chat_model), matches(&p.agent_model)) {
            (true, true) => "Chat + agents",
            (true, false) => "Chat",
            (false, true) => "Agents",
            _ => "",
        };
        Self {
            number,
            label: choice.label(),
            size,
            assignment,
        }
    }
}

impl View {
    pub(crate) fn settings(p: &Profile) -> Self {
        let name = speaker::NAMES[speaker::voice_id(&p.voice).unwrap_or(0)];
        Self::Facts {
            rows: vec![
                ("Voice", name.into()),
                ("Volume", format!("{}%", p.volume)),
                ("Speed", format!("{}%", p.speed)),
                ("Pause", format!("{} ms", p.pause_ms)),
                ("Orb size", format!("{} px", p.size)),
                ("Approvals", p.approval_mode.label().into()),
                (
                    "Listen",
                    if p.require_name {
                        format!("“{}” each turn", p.wake.as_deref().unwrap_or("BurnOS"))
                    } else if let Some(name) = &p.wake {
                        format!("Wake with “{name}”")
                    } else {
                        "Open conversation".into()
                    },
                ),
            ],
            hint: if p.require_name {
                "Use your wake phrase, then “Listen normally”"
            } else {
                "Try “Require my wake word every time”"
            },
        }
    }

    pub(crate) fn voices(p: &Profile, preview: Option<usize>) -> Self {
        Self::Voices {
            selected: speaker::voice_id(&p.voice).unwrap_or(0),
            preview,
        }
    }

    pub(crate) fn skill_input(
        name: &str,
        revision: u64,
        input: &'static str,
        hint: &'static str,
    ) -> Self {
        Self::Facts {
            rows: vec![
                ("Skill", format!("{name} · v{revision}")),
                ("Folder", "Current workspace".into()),
                ("Waiting for", input.into()),
            ],
            hint,
        }
    }

    pub(crate) fn voice_preferences(name: String, usage: &str, length: &str) -> Self {
        Self::Facts {
            rows: vec![
                ("Call me", name),
                ("Use my name", usage.to_owned()),
                ("Answers", length.to_owned()),
            ],
            hint: "Say “Call me Alex” or “Keep your answers short”",
        }
    }
    pub(crate) fn context(active: u64, n: usize, limit: usize, memory: &str) -> Self {
        Self::Facts {
            rows: vec![
                ("Conversation", active.to_string()),
                ("Recent turns", format!("{n} of {limit}")),
                ("Memory", memory.into()),
            ],
            hint: "Say “Short context” or “Extended context”",
        }
    }
}
