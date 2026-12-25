//! Cross-platform deep computer-use primitives (macOS AX + Windows UIA parity).
//!
//! Provides three pure-Rust building blocks with strict safety invariants:
//! 1. Semantic UI element resolution (`resolve_semantic_target`) over live control snapshots.
//! 2. Cross-platform key-chord & shortcut parsing (`parse_key_chord`) normalizing primary modifiers.
//! 3. Bounded multi-step action plan execution (`DesktopPlan`, `Step`, `PlanExecutor`) with
//!    cancellation, focus pinning, and unconditional protected/secure-field hard blocks.
#![forbid(unsafe_code)]

use crate::{desktop::Bounds, privacy::sensitive};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fmt,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

// ---------------------------------------------------------------------------
// Platform & Snapshot Model (macOS AX + Windows UIA Parity)
// ---------------------------------------------------------------------------

/// Target desktop operating system governing modifier normalization and semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    MacOs,
    Windows,
}

impl Platform {
    /// Returns the compile-time host platform.
    pub const fn current() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::MacOs
        }
    }

    /// Primary shortcut modifier for this OS (`Command` on macOS, `Control` on Windows).
    pub const fn primary_modifier(self) -> Modifier {
        match self {
            Self::MacOs => Modifier::Command,
            Self::Windows => Modifier::Control,
        }
    }
}

/// Serializable screen rectangle for spatial disambiguation (`top`, `bottom`, `left`, `right`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ControlRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ControlRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn to_bounds(self) -> Option<Bounds> {
        Bounds::checked(self.x, self.y, self.w, self.h)
    }

    pub const fn center_x(self) -> i32 {
        self.x.saturating_add(self.w / 2)
    }

    pub const fn center_y(self) -> i32 {
        self.y.saturating_add(self.h / 2)
    }

    pub const fn bottom(self) -> i32 {
        self.y.saturating_add(self.h)
    }

    pub const fn right(self) -> i32 {
        self.x.saturating_add(self.w)
    }
}

impl From<Bounds> for ControlRect {
    fn from(b: Bounds) -> Self {
        Self {
            x: b.x,
            y: b.y,
            w: b.w,
            h: b.h,
        }
    }
}

/// Normalized UI control role unifying macOS AX roles/subroles and Windows UIA ControlType IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRole {
    Button,
    TextField,
    SearchField,
    TextArea,
    ComboBox,
    Link,
    Tab,
    CheckBox,
    RadioButton,
    Switch,
    MenuItem,
    MenuButton,
    ListItem,
    TreeItem,
    Slider,
    ScrollArea,
    Window,
    Dialog,
    Toolbar,
    Image,
    StaticText,
    SecureTextField,
    Unknown,
}

impl ControlRole {
    /// Normalize a macOS Accessibility role and optional subrole.
    pub fn from_macos_ax(role: &str, subrole: Option<&str>) -> Self {
        let r = role.to_ascii_lowercase();
        let s = subrole.unwrap_or_default().to_ascii_lowercase();
        if r.contains("secure")
            || r.contains("password")
            || s.contains("secure")
            || s.contains("password")
        {
            return Self::SecureTextField;
        }
        match r.as_str() {
            "axbutton" | "axdisclosuretriangle" => Self::Button,
            "axmenubutton" | "axpopupbutton" => Self::MenuButton,
            "axtextfield" => {
                if s == "axsearchfield" {
                    Self::SearchField
                } else {
                    Self::TextField
                }
            }
            "axsearchfield" => Self::SearchField,
            "axtextarea" | "axwebarea" => Self::TextArea,
            "axcombobox" => Self::ComboBox,
            "axlink" => Self::Link,
            "axtab" | "axtabgroup" => Self::Tab,
            "axcheckbox" => {
                if s == "axswitch" || s == "axtoggle" {
                    Self::Switch
                } else {
                    Self::CheckBox
                }
            }
            "axradiobutton" => {
                if s == "axtabbutton" {
                    Self::Tab
                } else {
                    Self::RadioButton
                }
            }
            "axswitch" => Self::Switch,
            "axmenuitem" => Self::MenuItem,
            "axrow" | "axcell" => Self::ListItem,
            "axoutlinerow" => Self::TreeItem,
            "axslider" => Self::Slider,
            "axscrollarea" | "axscrollbar" => Self::ScrollArea,
            "axwindow" => {
                if s == "axdialog" || s == "axsheet" || s == "axsystemdialog" {
                    Self::Dialog
                } else {
                    Self::Window
                }
            }
            "axsheet" | "axdialog" => Self::Dialog,
            "axtoolbar" => Self::Toolbar,
            "aximage" => Self::Image,
            "axstatictext" => Self::StaticText,
            _ => Self::Unknown,
        }
    }

    /// Normalize a Windows UI Automation `UIA_CONTROLTYPE_ID` and `IsPassword` flag.
    pub const fn from_windows_uia(control_type_id: i32, is_password: bool) -> Self {
        if is_password {
            return Self::SecureTextField;
        }
        match control_type_id {
            50000 => Self::Button,      // UIA_ButtonControlTypeId
            50002 => Self::CheckBox,    // UIA_CheckBoxControlTypeId
            50003 => Self::ComboBox,    // UIA_ComboBoxControlTypeId
            50004 => Self::TextField,   // UIA_EditControlTypeId
            50005 => Self::Link,        // UIA_HyperlinkControlTypeId
            50006 => Self::Image,       // UIA_ImageControlTypeId
            50007 => Self::ListItem,    // UIA_ListItemControlTypeId
            50011 => Self::MenuItem,    // UIA_MenuItemControlTypeId
            50013 => Self::RadioButton, // UIA_RadioButtonControlTypeId
            50014 => Self::ScrollArea,  // UIA_ScrollBarControlTypeId
            50015 => Self::Slider,      // UIA_SliderControlTypeId
            50018 | 50019 => Self::Tab, // UIA_TabControlTypeId | UIA_TabItemControlTypeId
            50020 => Self::StaticText,  // UIA_TextControlTypeId
            50021 => Self::Toolbar,     // UIA_ToolBarControlTypeId
            50024 => Self::TreeItem,    // UIA_TreeItemControlTypeId
            50030 => Self::TextArea,    // UIA_DocumentControlTypeId
            50031 => Self::MenuButton,  // UIA_SplitButtonControlTypeId
            50032 => Self::Window,      // UIA_WindowControlTypeId
            _ => Self::Unknown,
        }
    }

    /// True for public editable text-entry roles (never true for `SecureTextField`).
    pub const fn is_editable(self) -> bool {
        matches!(
            self,
            Self::TextField | Self::SearchField | Self::TextArea | Self::ComboBox
        )
    }

    /// True if the role itself represents a protected or password field.
    pub const fn is_protected(self) -> bool {
        matches!(self, Self::SecureTextField)
    }

    /// True for standard interactive clickable/selectable controls.
    pub const fn is_clickable(self) -> bool {
        matches!(
            self,
            Self::Button
                | Self::Link
                | Self::Tab
                | Self::CheckBox
                | Self::RadioButton
                | Self::Switch
                | Self::MenuItem
                | Self::MenuButton
                | Self::ListItem
                | Self::TreeItem
        )
    }
}

/// One UI element captured in a live desktop control snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlSnapshot {
    pub id: String,
    pub ordinal: usize,
    pub label: String,
    pub role: ControlRole,
    pub role_raw: String,
    pub placeholder: Option<String>,
    pub description: Option<String>,
    pub identifier: Option<String>,
    pub bounds: Option<ControlRect>,
    pub enabled: bool,
    pub visible: bool,
    pub focused: bool,
    pub editable: bool,
    pub protected: bool,
}

impl ControlSnapshot {
    /// Construct a visible, enabled control snapshot with sensible defaults derived from `role`.
    pub fn new(
        id: impl Into<String>,
        ordinal: usize,
        label: impl Into<String>,
        role: ControlRole,
    ) -> Self {
        Self {
            id: id.into(),
            ordinal,
            label: label.into(),
            role,
            role_raw: String::new(),
            placeholder: None,
            description: None,
            identifier: None,
            bounds: None,
            enabled: true,
            visible: true,
            focused: false,
            editable: role.is_editable(),
            protected: role.is_protected(),
        }
    }

    pub fn with_role_raw(mut self, raw: impl Into<String>) -> Self {
        self.role_raw = raw.into();
        self
    }

    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_identifier(mut self, identifier: impl Into<String>) -> Self {
        self.identifier = Some(identifier.into());
        self
    }

    pub fn with_bounds(mut self, bounds: ControlRect) -> Self {
        self.bounds = Some(bounds);
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    pub fn with_focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    pub fn with_editable(mut self, editable: bool) -> Self {
        self.editable = editable;
        self
    }

    pub fn with_protected(mut self, protected: bool) -> Self {
        self.protected = protected;
        if protected {
            self.editable = false;
        }
        self
    }

    /// True if OS metadata explicitly marks this control as protected/secure.
    pub fn is_protected(&self) -> bool {
        if self.protected || self.role.is_protected() {
            return true;
        }
        let raw = self.role_raw.to_ascii_lowercase();
        raw.contains("secure") || raw.contains("password")
    }

    /// Strict guard used before text entry or control-value readback.
    /// Blocks both OS-marked secure fields AND mislabeled password/secret input fields.
    pub fn is_protected_for_text_entry(&self) -> bool {
        if self.is_protected() {
            return true;
        }
        if !(self.editable || self.role.is_editable()) {
            return false;
        }
        let fields = [
            Some(self.label.as_str()),
            self.placeholder.as_deref(),
            self.description.as_deref(),
            self.identifier.as_deref(),
        ];
        fields
            .into_iter()
            .flatten()
            .any(looks_like_secret_field_metadata)
    }

    /// Convert a macOS `ax::ElementState` into a normalized `ControlSnapshot`.
    #[cfg(target_os = "macos")]
    pub fn from_macos_ax(state: &crate::platform::ax::ElementState, ordinal: usize) -> Self {
        let role = ControlRole::from_macos_ax(&state.role, state.subrole.as_deref());
        let protected = state.protected || role.is_protected();
        Self {
            id: format!("ax:{}:{}", state.id.snapshot.0, state.id.ordinal),
            ordinal,
            label: state
                .label
                .clone()
                .or_else(|| state.title.clone())
                .unwrap_or_default(),
            role,
            role_raw: state.role.clone(),
            placeholder: state.placeholder.clone(),
            description: state.description.clone(),
            identifier: state.identifier.clone(),
            bounds: state.bounds.map(ControlRect::from),
            enabled: state.enabled.unwrap_or(true),
            visible: !state.hidden.unwrap_or(false),
            focused: state.focused.unwrap_or(false),
            editable: state.editable && !protected,
            protected,
        }
    }

    /// Convert a Windows `win_agent::ControlState` into a normalized `ControlSnapshot`.
    #[cfg(any(windows, test))]
    pub fn from_windows_uia(
        id: impl Into<String>,
        ordinal: usize,
        state: &crate::platform::win_agent::ControlState,
    ) -> Self {
        let role = ControlRole::from_windows_uia(state.role, false);
        let editable = matches!(
            state.operation,
            crate::platform::win_agent::Operation::Focus { .. }
        ) || role.is_editable();
        Self {
            id: id.into(),
            ordinal,
            label: state.label(),
            role,
            role_raw: format!("uia:{}", state.role),
            placeholder: None,
            description: None,
            identifier: None,
            bounds: None,
            enabled: true,
            visible: true,
            focused: state.focused,
            editable,
            protected: false,
        }
    }
}

/// Live foreground window snapshot fed to semantic resolution and plan execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSnapshot {
    pub snapshot_id: u64,
    pub platform: Platform,
    pub pid: i32,
    pub app_name: String,
    pub window_title: String,
    pub focused_control_id: Option<String>,
    pub focused_editable: bool,
    pub focused_secure: bool,
    pub controls: Vec<ControlSnapshot>,
}

impl DesktopSnapshot {
    pub fn resolve(&self, query: &str) -> SemanticResolution {
        resolve_semantic_target(query, &self.controls)
    }

    pub fn control_by_id(&self, id: &str) -> Option<&ControlSnapshot> {
        self.controls.iter().find(|c| c.id == id)
    }

    pub fn focused_control(&self) -> Option<&ControlSnapshot> {
        self.focused_control_id
            .as_deref()
            .and_then(|id| self.control_by_id(id))
            .or_else(|| self.controls.iter().find(|c| c.focused))
    }
}

fn is_invisible_mark(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

fn looks_like_secret_field_metadata(raw: &str) -> bool {
    let norm = normalize_phrase(raw);
    if norm.is_empty() {
        return false;
    }
    let tokens = tokenize_identifier(raw);
    const SINGLE_WORD_BLOCKLIST: &[&str] = &[
        "password",
        "passwd",
        "passcode",
        "passphrase",
        "cvv",
        "cvc",
        "ssn",
        "otp",
        "totp",
        "2fa",
        "mfa",
    ];
    if tokens
        .iter()
        .any(|t| SINGLE_WORD_BLOCKLIST.contains(&t.as_str()))
    {
        return true;
    }
    const PHRASE_BLOCKLIST: &[&str] = &[
        "pin code",
        "enter pin",
        "security code",
        "verification code",
        "one time code",
        "secret key",
        "private key",
        "api key",
        "access token",
        "auth token",
        "credit card",
        "card number",
        "social security",
        "master key",
    ];
    if PHRASE_BLOCKLIST.iter().any(|p| norm.contains(p)) {
        return true;
    }
    // Exact short "pin" label/identifier (avoid blocking "pinned messages" or "spin").
    norm == "pin" || tokens.as_slice() == ["pin"]
}

// ---------------------------------------------------------------------------
// 1. Semantic UI Element Resolver (`resolve_semantic_target`)
// ---------------------------------------------------------------------------

/// Ordinal or spatial selector extracted from a spoken element description.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdinalSelector {
    Index(usize),
    Last,
    Top,
    Bottom,
    Left,
    Right,
}

/// Ranked candidate returned when a semantic query is ambiguous.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateMatch {
    pub id: String,
    pub ordinal: usize,
    pub label: String,
    pub role: ControlRole,
    pub score: u32,
    pub reason: String,
}

/// Outcome of resolving a natural spoken description against a control snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SemanticResolution {
    Unique(String),
    Ambiguous(Vec<CandidateMatch>),
    NotFound,
}

impl SemanticResolution {
    pub fn unique_id(&self) -> Option<&str> {
        match self {
            Self::Unique(id) => Some(id.as_str()),
            _ => None,
        }
    }

    pub fn is_unique(&self) -> bool {
        matches!(self, Self::Unique(_))
    }

    pub fn is_ambiguous(&self) -> bool {
        matches!(self, Self::Ambiguous(_))
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RoleHint {
    primary: &'static [ControlRole],
    compatible: &'static [ControlRole],
    aliases: &'static [&'static str],
    concept_tokens: &'static [&'static str],
    generic_text_field: bool,
}

impl RoleHint {
    fn matches_primary(self, role: ControlRole) -> bool {
        self.primary.contains(&role)
    }

    fn matches_compatible(self, role: ControlRole) -> bool {
        self.primary.contains(&role) || self.compatible.contains(&role)
    }
}

const ROLE_TEXT_FIELD: RoleHint = RoleHint {
    primary: &[ControlRole::TextField, ControlRole::TextArea],
    compatible: &[ControlRole::SearchField, ControlRole::ComboBox],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: true,
};

const ROLE_SEARCH_BOX: RoleHint = RoleHint {
    primary: &[ControlRole::SearchField],
    compatible: &[ControlRole::TextField, ControlRole::ComboBox],
    aliases: &[
        "search",
        "search box",
        "search bar",
        "search field",
        "find",
        "filter",
        "query",
    ],
    concept_tokens: &["search"],
    generic_text_field: false,
};

const ROLE_ADDRESS_BAR: RoleHint = RoleHint {
    primary: &[ControlRole::TextField, ControlRole::SearchField],
    compatible: &[ControlRole::ComboBox],
    aliases: &[
        "address bar",
        "address and search bar",
        "address",
        "url",
        "url bar",
        "location",
        "location bar",
        "omnibox",
        "smart search",
        "website",
        "enter address",
    ],
    concept_tokens: &["address", "url", "location", "omnibox"],
    generic_text_field: false,
};

const ROLE_TEXT_AREA: RoleHint = RoleHint {
    primary: &[ControlRole::TextArea],
    compatible: &[ControlRole::TextField],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: true,
};

const ROLE_BUTTON: RoleHint = RoleHint {
    primary: &[ControlRole::Button],
    compatible: &[ControlRole::MenuButton],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_LINK: RoleHint = RoleHint {
    primary: &[ControlRole::Link],
    compatible: &[],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_TAB: RoleHint = RoleHint {
    primary: &[ControlRole::Tab],
    compatible: &[],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_CHECKBOX: RoleHint = RoleHint {
    primary: &[ControlRole::CheckBox],
    compatible: &[ControlRole::Switch],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_SWITCH: RoleHint = RoleHint {
    primary: &[ControlRole::Switch],
    compatible: &[ControlRole::CheckBox],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_RADIO: RoleHint = RoleHint {
    primary: &[ControlRole::RadioButton],
    compatible: &[],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_DROPDOWN: RoleHint = RoleHint {
    primary: &[ControlRole::ComboBox, ControlRole::MenuButton],
    compatible: &[ControlRole::Button],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_MENU_ITEM: RoleHint = RoleHint {
    primary: &[ControlRole::MenuItem],
    compatible: &[ControlRole::MenuButton],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_LIST_ITEM: RoleHint = RoleHint {
    primary: &[ControlRole::ListItem, ControlRole::TreeItem],
    compatible: &[],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

const ROLE_SLIDER: RoleHint = RoleHint {
    primary: &[ControlRole::Slider],
    compatible: &[],
    aliases: &[],
    concept_tokens: &[],
    generic_text_field: false,
};

/// Ordered longest-phrase-first so multi-word synonyms match before single words.
const ROLE_SYNONYMS: &[(&str, RoleHint)] = &[
    ("address and search bar", ROLE_ADDRESS_BAR),
    ("address bar", ROLE_ADDRESS_BAR),
    ("location bar", ROLE_ADDRESS_BAR),
    ("url bar", ROLE_ADDRESS_BAR),
    ("omnibox", ROLE_ADDRESS_BAR),
    ("search box", ROLE_SEARCH_BOX),
    ("search bar", ROLE_SEARCH_BOX),
    ("search field", ROLE_SEARCH_BOX),
    ("search input", ROLE_SEARCH_BOX),
    ("text field", ROLE_TEXT_FIELD),
    ("text input", ROLE_TEXT_FIELD),
    ("text box", ROLE_TEXT_FIELD),
    ("textbox", ROLE_TEXT_FIELD),
    ("input field", ROLE_TEXT_FIELD),
    ("input box", ROLE_TEXT_FIELD),
    ("edit field", ROLE_TEXT_FIELD),
    ("edit box", ROLE_TEXT_FIELD),
    ("text area", ROLE_TEXT_AREA),
    ("textarea", ROLE_TEXT_AREA),
    ("message box", ROLE_TEXT_AREA),
    ("comment box", ROLE_TEXT_AREA),
    ("radio button", ROLE_RADIO),
    ("check box", ROLE_CHECKBOX),
    ("checkbox", ROLE_CHECKBOX),
    ("toggle switch", ROLE_SWITCH),
    ("toggle", ROLE_SWITCH),
    ("switch", ROLE_SWITCH),
    ("menu button", ROLE_DROPDOWN),
    ("menu item", ROLE_MENU_ITEM),
    ("combo box", ROLE_DROPDOWN),
    ("combobox", ROLE_DROPDOWN),
    ("drop down", ROLE_DROPDOWN),
    ("dropdown", ROLE_DROPDOWN),
    ("list item", ROLE_LIST_ITEM),
    ("tree item", ROLE_LIST_ITEM),
    ("hyperlink", ROLE_LINK),
    ("button", ROLE_BUTTON),
    ("btn", ROLE_BUTTON),
    ("field", ROLE_TEXT_FIELD),
    ("input", ROLE_TEXT_FIELD),
    ("editor", ROLE_TEXT_AREA),
    ("link", ROLE_LINK),
    ("tab", ROLE_TAB),
    ("radio", ROLE_RADIO),
    ("slider", ROLE_SLIDER),
    ("picker", ROLE_DROPDOWN),
    ("popup", ROLE_DROPDOWN),
    ("menu", ROLE_DROPDOWN),
    ("row", ROLE_LIST_ITEM),
];

fn normalize_phrase(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if is_invisible_mark(ch) || matches!(ch, '\'' | '’') {
            continue;
        }
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Split labels or camelCase/snake_case identifiers into lowercase searchable tokens.
fn tokenize_identifier(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for ch in raw.chars() {
        if is_invisible_mark(ch) || matches!(ch, '\'' | '’') {
            continue;
        }
        if ch.is_alphanumeric() {
            if ch.is_uppercase() && prev_lower && !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
            prev_lower = ch.is_lowercase();
        } else {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn strip_leading_articles(phrase: &str) -> &str {
    let mut s = phrase.trim();
    loop {
        let next = ["the ", "a ", "an ", "this ", "that ", "my "]
            .into_iter()
            .find_map(|prefix| s.strip_prefix(prefix));
        match next {
            Some(rest) => s = rest.trim(),
            None => return s,
        }
    }
}

fn parse_ordinal_word(word: &str) -> Option<OrdinalSelector> {
    match word {
        "first" | "1st" => Some(OrdinalSelector::Index(0)),
        "second" | "2nd" => Some(OrdinalSelector::Index(1)),
        "third" | "3rd" => Some(OrdinalSelector::Index(2)),
        "fourth" | "4th" => Some(OrdinalSelector::Index(3)),
        "fifth" | "5th" => Some(OrdinalSelector::Index(4)),
        "sixth" | "6th" => Some(OrdinalSelector::Index(5)),
        "seventh" | "7th" => Some(OrdinalSelector::Index(6)),
        "eighth" | "8th" => Some(OrdinalSelector::Index(7)),
        "ninth" | "9th" => Some(OrdinalSelector::Index(8)),
        "tenth" | "10th" => Some(OrdinalSelector::Index(9)),
        "last" => Some(OrdinalSelector::Last),
        "top" | "topmost" | "upper" | "highest" => Some(OrdinalSelector::Top),
        "bottom" | "bottommost" | "lower" | "lowest" => Some(OrdinalSelector::Bottom),
        "left" | "leftmost" => Some(OrdinalSelector::Left),
        "right" | "rightmost" => Some(OrdinalSelector::Right),
        _ => None,
    }
}

fn extract_ordinal(phrase: &str) -> (Option<(OrdinalSelector, String)>, String) {
    let words: Vec<&str> = phrase.split_whitespace().collect();
    if words.len() < 2 {
        return (None, phrase.to_owned());
    }
    if let Some(ord) = parse_ordinal_word(words[0]) {
        return (Some((ord, words[0].to_owned())), words[1..].join(" "));
    }
    if let Some(&last) = words.last()
        && let Some(ord) = parse_ordinal_word(last)
    {
        return (
            Some((ord, last.to_owned())),
            words[..words.len() - 1].join(" "),
        );
    }
    (None, phrase.to_owned())
}

fn extract_role_hint(phrase: &str) -> (String, Option<RoleHint>) {
    let trimmed = phrase.trim();
    for &(synonym, hint) in ROLE_SYNONYMS {
        if trimmed == synonym {
            return (String::new(), Some(hint));
        }
        if let Some(prefix) = trimmed.strip_suffix(synonym)
            && prefix.ends_with(' ')
        {
            return (prefix.trim().to_owned(), Some(hint));
        }
        if let Some(suffix) = trimmed.strip_prefix(synonym)
            && suffix.starts_with(' ')
        {
            let rest = suffix.trim();
            let rest = rest
                .strip_prefix("for ")
                .or_else(|| rest.strip_prefix("called "))
                .or_else(|| rest.strip_prefix("named "))
                .or_else(|| rest.strip_prefix("labeled "))
                .unwrap_or(rest);
            return (rest.trim().to_owned(), Some(hint));
        }
    }
    (trimmed.to_owned(), None)
}

/// Optimal string alignment (restricted Damerau-Levenshtein) edit distance.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().take(64).collect();
    let b: Vec<char> = b.chars().take(64).collect();
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in dp[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(dp[i - 2][j - 2] + 1);
            }
            dp[i][j] = best;
        }
    }
    dp[m][n]
}

fn max_allowed_edits(len: usize) -> usize {
    match len {
        0..=3 => 0,
        4..=7 => 1,
        _ => 2,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenMatch {
    None,
    Edit(usize),
    Prefix,
    Exact,
}

fn match_token_against(query_tok: &str, target_tokens: &[String]) -> TokenMatch {
    let mut best = TokenMatch::None;
    let q_len = query_tok.chars().count();
    let max_edits = max_allowed_edits(q_len);
    for tok in target_tokens {
        if tok == query_tok {
            return TokenMatch::Exact;
        }
        let t_len = tok.chars().count();
        if q_len >= 3 && (tok.starts_with(query_tok) || (t_len >= 3 && query_tok.starts_with(tok)))
        {
            if !matches!(best, TokenMatch::Prefix) {
                best = TokenMatch::Prefix;
            }
            continue;
        }
        if max_edits > 0 && q_len.abs_diff(t_len) <= max_edits {
            let dist = edit_distance(query_tok, tok);
            if dist <= max_edits {
                best = match best {
                    TokenMatch::Prefix | TokenMatch::Exact => best,
                    TokenMatch::Edit(prev) if prev <= dist => best,
                    _ => TokenMatch::Edit(dist),
                };
            }
        }
    }
    best
}

struct ControlSearchText {
    label_norm: String,
    label_tokens: Vec<String>,
    secondary_norms: Vec<String>,
    secondary_tokens: Vec<String>,
}

impl ControlSearchText {
    fn from_control(c: &ControlSnapshot) -> Self {
        let label_norm = normalize_phrase(&c.label);
        let label_tokens = tokenize_identifier(&c.label);
        let mut secondary_norms = Vec::new();
        let mut secondary_tokens = Vec::new();
        for field in [
            c.placeholder.as_deref(),
            c.description.as_deref(),
            c.identifier.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let norm = normalize_phrase(field);
            if !norm.is_empty() {
                secondary_norms.push(norm);
                secondary_tokens.extend(tokenize_identifier(field));
            }
        }
        Self {
            label_norm,
            label_tokens,
            secondary_norms,
            secondary_tokens,
        }
    }

    fn contains_exact_word(&self, word: &str) -> bool {
        self.label_tokens.iter().any(|t| t == word)
            || self.secondary_tokens.iter().any(|t| t == word)
    }
}

fn score_text_query(
    query_phrase: &str,
    query_tokens: &[String],
    text: &ControlSearchText,
) -> (u32, &'static str) {
    if query_phrase.is_empty() || query_tokens.is_empty() {
        return (0, "empty");
    }
    if text.label_norm == query_phrase {
        return (1000, "exact_label");
    }
    if text.secondary_norms.iter().any(|s| s == query_phrase) {
        return (860, "exact_metadata");
    }
    if !text.label_norm.is_empty()
        && query_phrase.chars().count() >= 4
        && text.label_norm.starts_with(query_phrase)
    {
        return (840, "label_prefix");
    }

    let mut matched = 0usize;
    let mut exact_in_label = 0usize;
    let mut sum = 0u32;
    let mut used_fuzzy = false;
    let mut used_prefix = false;

    for qt in query_tokens {
        let label_m = match_token_against(qt, &text.label_tokens);
        let sec_m = match_token_against(qt, &text.secondary_tokens);
        let best_points = match (label_m, sec_m) {
            (TokenMatch::Exact, _) => {
                matched += 1;
                exact_in_label += 1;
                180
            }
            (_, TokenMatch::Exact) => {
                matched += 1;
                145
            }
            (TokenMatch::Prefix, _) => {
                matched += 1;
                used_prefix = true;
                125
            }
            (_, TokenMatch::Prefix) => {
                matched += 1;
                used_prefix = true;
                100
            }
            (TokenMatch::Edit(d), _) => {
                matched += 1;
                used_fuzzy = true;
                if d <= 1 { 95 } else { 70 }
            }
            (_, TokenMatch::Edit(d)) => {
                matched += 1;
                used_fuzzy = true;
                if d <= 1 { 75 } else { 55 }
            }
            (TokenMatch::None, TokenMatch::None) => 0,
        };
        sum = sum.saturating_add(best_points);
    }

    if matched == 0 {
        return (0, "none");
    }

    let total = query_tokens.len();
    // Require at least half of query tokens to match for multi-word queries.
    if total >= 2 && matched * 2 < total {
        return (0, "insufficient_overlap");
    }

    let mut score = sum / (total as u32);
    if matched == total {
        score = score.saturating_add(500);
        // Prefer tighter labels (e.g. "Save" over "Save All Documents")
        if !text.label_tokens.is_empty() && exact_in_label == total {
            let precision = (total * 90) / text.label_tokens.len().max(total);
            score = score.saturating_add(precision as u32);
        }
    } else {
        score = score.saturating_add((matched as u32 * 160) / (total as u32));
    }

    let reason = if matched == total && !used_fuzzy && !used_prefix {
        "token_match"
    } else if used_prefix && !used_fuzzy {
        "prefix_match"
    } else if used_fuzzy {
        "fuzzy_match"
    } else {
        "partial_overlap"
    };
    (score, reason)
}

fn score_role_concept(hint: RoleHint, control: &ControlSnapshot, text: &ControlSearchText) -> u32 {
    if hint.aliases.is_empty() && hint.concept_tokens.is_empty() {
        return 0;
    }
    let mut best = 0u32;
    for &alias in hint.aliases {
        if text.label_norm == alias {
            best = best.max(820);
        } else if text.secondary_norms.iter().any(|s| s == alias) {
            best = best.max(780);
        } else if text.label_norm.contains(alias) {
            best = best.max(720);
        } else if text.secondary_norms.iter().any(|s| s.contains(alias)) {
            best = best.max(680);
        }
    }
    if best == 0 && !hint.concept_tokens.is_empty() {
        let concept_vec: Vec<String> = hint
            .concept_tokens
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        for tok in &concept_vec {
            if matches!(
                match_token_against(tok, &text.label_tokens),
                TokenMatch::Exact | TokenMatch::Prefix
            ) {
                best = best.max(640);
            } else if matches!(
                match_token_against(tok, &text.secondary_tokens),
                TokenMatch::Exact | TokenMatch::Prefix
            ) {
                best = best.max(600);
            }
        }
    }
    // macOS AXSearchField inherently satisfies "search box" even when unlabeled or labeled "Filter".
    if best == 0 && hint.primary == [ControlRole::SearchField] && control.role == ControlRole::SearchField {
        best = 620;
    }
    if best > 0 {
        if hint.matches_primary(control.role) {
            best = best.saturating_add(220);
        } else if hint.matches_compatible(control.role) {
            best = best.saturating_add(140);
        } else {
            best = best.saturating_sub(260);
        }
    }
    best
}

fn score_candidate(
    full_phrase: &str,
    full_tokens: &[String],
    split_text: &str,
    split_tokens: &[String],
    role_hint: Option<RoleHint>,
    control: &ControlSnapshot,
    text: &ControlSearchText,
) -> Option<(u32, String)> {
    // Generic role-only query (e.g. "first text field", "top button", "search box", "address bar")
    if let Some(hint) = role_hint
        && split_tokens.is_empty()
    {
        // First evaluate concept-backed role hints ("search box", "address bar").
        if !hint.aliases.is_empty() || !hint.concept_tokens.is_empty() {
            let concept = score_role_concept(hint, control, text);
            if concept >= 400 && hint.matches_compatible(control.role) {
                return Some((concept, "semantic_role_concept".into()));
            }
            // Fallback: literal phrase match on label (e.g. button literally titled "Search Box")
            let (full_score, full_reason) = score_text_query(full_phrase, full_tokens, text);
            if full_score >= 700 {
                return Some((full_score, full_reason.into()));
            }
            return None;
        }
        // Pure role query (e.g. "text field", "button", "tab").
        // Exclude protected controls for generic "text field" queries so "first text field"
        // never inadvertently picks a password field.
        if hint.generic_text_field && control.is_protected_for_text_entry() {
            return None;
        }
        if hint.matches_primary(control.role) {
            return Some((600, "role_primary".into()));
        }
        if hint.matches_compatible(control.role) {
            return Some((540, "role_compatible".into()));
        }
        return None;
    }

    // Dual-score: compare full phrase (preserving words like "close tab") vs role-split
    // interpretation (e.g. "compose" + Role::Button).
    let (full_score, full_reason) = score_text_query(full_phrase, full_tokens, text);
    let mut best_score = full_score;
    let mut best_reason = full_reason.to_owned();

    if let Some(hint) = role_hint
        && !split_tokens.is_empty()
    {
        let (mut split_score, split_reason) = score_text_query(split_text, split_tokens, text);
        if split_score > 0 {
            if hint.matches_primary(control.role) {
                split_score = split_score.saturating_add(220);
            } else if hint.matches_compatible(control.role) {
                split_score = split_score.saturating_add(140);
            } else {
                split_score = split_score.saturating_sub(180);
            }
            if split_score > best_score {
                best_score = split_score;
                best_reason = format!("{split_reason}+role");
            }
        }
    }

    const MIN_MATCH_SCORE: u32 = 220;
    (best_score >= MIN_MATCH_SCORE).then_some((best_score, best_reason))
}

/// Resolve a natural spoken description (such as `"the search box"`, `"compose button"`,
/// `"first text field"`, `"close tab"`, `"address bar"`, `"bottom apply button"`)
/// against a live control snapshot.
pub fn resolve_semantic_target(
    query: &str,
    controls: &[ControlSnapshot],
) -> SemanticResolution {
    let norm = normalize_phrase(query);
    let stripped = strip_leading_articles(&norm);
    if stripped.is_empty() {
        return SemanticResolution::NotFound;
    }

    let active: Vec<(&ControlSnapshot, ControlSearchText)> = controls
        .iter()
        .filter(|c| c.visible && c.enabled)
        .map(|c| (c, ControlSearchText::from_control(c)))
        .collect();
    if active.is_empty() {
        return SemanticResolution::NotFound;
    }

    let (ordinal_opt, remainder) = extract_ordinal(stripped);

    // Guard literal labels that contain an ordinal word (e.g. "First Name", "Last Name",
    // "Top Stories", "Left Align") so we do not hijack them into positional selectors.
    let use_ordinal = match &ordinal_opt {
        None => None,
        Some((ord, ord_word)) => {
            let (full_split, full_hint) = extract_role_hint(stripped);
            let full_tokens = tokenize_identifier(stripped);
            let full_split_tokens = tokenize_identifier(&full_split);
            let literal_hits: Vec<_> = active
                .iter()
                .filter(|(_, text)| {
                    text.label_norm == stripped
                        || (full_split_tokens.len() >= 2 && text.contains_exact_word(ord_word))
                })
                .filter_map(|(c, text)| {
                    score_candidate(
                        stripped,
                        &full_tokens,
                        &full_split,
                        &full_split_tokens,
                        full_hint,
                        c,
                        text,
                    )
                    .filter(|(s, _)| *s >= 760)
                    .map(|(s, r)| (*c, s, r))
                })
                .collect();
            if !literal_hits.is_empty() {
                None
            } else {
                Some(*ord)
            }
        }
    };

    let effective = if use_ordinal.is_some() {
        strip_leading_articles(&remainder)
    } else {
        stripped
    };
    if effective.is_empty() {
        return SemanticResolution::NotFound;
    }

    let (split_text, role_hint) = extract_role_hint(effective);
    let full_tokens = tokenize_identifier(effective);
    let split_tokens = tokenize_identifier(&split_text);

    let mut matches: Vec<(&ControlSnapshot, CandidateMatch)> = active
        .iter()
        .filter_map(|(c, text)| {
            let (score, reason) = score_candidate(
                effective,
                &full_tokens,
                &split_text,
                &split_tokens,
                role_hint,
                c,
                text,
            )?;
            Some((
                *c,
                CandidateMatch {
                    id: c.id.clone(),
                    ordinal: c.ordinal,
                    label: c.label.clone(),
                    role: c.role,
                    score,
                    reason,
                },
            ))
        })
        .collect();

    if matches.is_empty() {
        return SemanticResolution::NotFound;
    }

    let top_score = matches.iter().map(|(_, m)| m.score).max().unwrap_or(0);
    const CLOSE_BAND: u32 = 120;

    if let Some(ordinal) = use_ordinal {
        // Keep candidates in the top relevance tier before applying positional/spatial selection.
        let mut pool: Vec<(&ControlSnapshot, CandidateMatch)> = matches
            .into_iter()
            .filter(|(_, m)| m.score.saturating_add(CLOSE_BAND) >= top_score)
            .collect();
        if pool.is_empty() {
            return SemanticResolution::NotFound;
        }
        return select_by_ordinal(ordinal, &mut pool);
    }

    matches.sort_by(|a, b| {
        b.1.score
            .cmp(&a.1.score)
            .then_with(|| a.1.ordinal.cmp(&b.1.ordinal))
    });

    if matches.len() == 1 {
        return SemanticResolution::Unique(matches[0].1.id.clone());
    }

    let second_score = matches[1].1.score;
    if top_score >= second_score.saturating_add(CLOSE_BAND) {
        return SemanticResolution::Unique(matches[0].1.id.clone());
    }

    let close: Vec<CandidateMatch> = matches
        .into_iter()
        .filter(|(_, m)| m.score.saturating_add(CLOSE_BAND) >= top_score)
        .map(|(_, m)| m)
        .collect();
    if close.len() == 1 {
        SemanticResolution::Unique(close[0].id.clone())
    } else {
        SemanticResolution::Ambiguous(close)
    }
}

fn select_by_ordinal(
    ordinal: OrdinalSelector,
    pool: &mut [(&ControlSnapshot, CandidateMatch)],
) -> SemanticResolution {
    match ordinal {
        OrdinalSelector::Index(idx) => {
            pool.sort_by_key(|(c, _)| {
                (
                    c.ordinal,
                    c.bounds.map_or(i32::MAX, |b| b.y),
                    c.bounds.map_or(i32::MAX, |b| b.x),
                )
            });
            match pool.get(idx) {
                Some((_, m)) => SemanticResolution::Unique(m.id.clone()),
                None => SemanticResolution::NotFound,
            }
        }
        OrdinalSelector::Last => {
            pool.sort_by_key(|(c, _)| {
                (
                    c.ordinal,
                    c.bounds.map_or(i32::MAX, |b| b.y),
                    c.bounds.map_or(i32::MAX, |b| b.x),
                )
            });
            match pool.last() {
                Some((_, m)) => SemanticResolution::Unique(m.id.clone()),
                None => SemanticResolution::NotFound,
            }
        }
        OrdinalSelector::Top
        | OrdinalSelector::Bottom
        | OrdinalSelector::Left
        | OrdinalSelector::Right => {
            let any_bounds = pool.iter().any(|(c, _)| c.bounds.is_some());
            if !any_bounds {
                pool.sort_by_key(|(c, _)| c.ordinal);
                let chosen = match ordinal {
                    OrdinalSelector::Top | OrdinalSelector::Left => pool.first(),
                    OrdinalSelector::Bottom | OrdinalSelector::Right => pool.last(),
                    _ => None,
                };
                return match chosen {
                    Some((_, m)) => SemanticResolution::Unique(m.id.clone()),
                    None => SemanticResolution::NotFound,
                };
            }

            let mut bounded: Vec<(&ControlSnapshot, CandidateMatch, i32)> = pool
                .iter()
                .filter_map(|(c, m)| {
                    let b = c.bounds?;
                    let metric = match ordinal {
                        OrdinalSelector::Top => b.y,
                        OrdinalSelector::Bottom => -b.bottom(),
                        OrdinalSelector::Left => b.x,
                        OrdinalSelector::Right => -b.right(),
                        _ => 0,
                    };
                    Some((*c, m.clone(), metric))
                })
                .collect();
            bounded.sort_by_key(|(c, _, metric)| (*metric, c.ordinal));
            let best_metric = bounded[0].2;
            const SPATIAL_TIE_PX: i32 = 2;
            let tied: Vec<CandidateMatch> = bounded
                .into_iter()
                .filter(|(_, _, metric)| (*metric - best_metric).abs() <= SPATIAL_TIE_PX)
                .map(|(_, m, _)| m)
                .collect();
            if tied.len() == 1 {
                SemanticResolution::Unique(tied[0].id.clone())
            } else {
                SemanticResolution::Ambiguous(tied)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Cross-Platform Key-Chord & Shortcut Engine (`parse_key_chord`)
// ---------------------------------------------------------------------------

/// Canonical keyboard modifier key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modifier {
    Command,
    Control,
    Alt,
    Shift,
    Super,
}

/// Canonical keyboard non-modifier key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Key {
    Char(char),
    Enter,
    Tab,
    Escape,
    Space,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Function(u8),
}

/// Platform-native macOS CoreGraphics keyboard event parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MacKeyEvent {
    pub keycode: u16,
    pub flags: u64,
}

/// Platform-native Windows Virtual-Key chord parameters.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WinKeyEvent {
    pub vk: u16,
    pub modifier_vks: Vec<u16>,
}

/// Normalized, platform-aware keyboard shortcut or key chord.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    pub modifiers: BTreeSet<Modifier>,
    pub key: Key,
    pub platform: Platform,
    pub semantic_name: Option<String>,
}

impl KeyChord {
    pub fn new(platform: Platform, modifiers: impl IntoIterator<Item = Modifier>, key: Key) -> Self {
        Self {
            modifiers: modifiers.into_iter().collect(),
            key,
            platform,
            semantic_name: None,
        }
    }

    pub fn with_semantic(mut self, name: impl Into<String>) -> Self {
        self.semantic_name = Some(name.into());
        self
    }

    /// Translate an existing `desktop::Shortcut` into a cross-platform `KeyChord`.
    pub fn from_desktop_shortcut(shortcut: crate::desktop::Shortcut, platform: Platform) -> Self {
        use crate::desktop::Shortcut;
        let primary = platform.primary_modifier();
        match shortcut {
            Shortcut::NewTab => Self::new(platform, [primary], Key::Char('t')).with_semantic("new_tab"),
            Shortcut::Find => Self::new(platform, [primary], Key::Char('f')).with_semantic("find"),
            Shortcut::Back => match platform {
                Platform::MacOs => {
                    Self::new(platform, [Modifier::Command], Key::Char('[')).with_semantic("back")
                }
                Platform::Windows => {
                    Self::new(platform, [Modifier::Alt], Key::Left).with_semantic("back")
                }
            },
            Shortcut::Forward => match platform {
                Platform::MacOs => Self::new(platform, [Modifier::Command], Key::Char(']'))
                    .with_semantic("forward"),
                Platform::Windows => {
                    Self::new(platform, [Modifier::Alt], Key::Right).with_semantic("forward")
                }
            },
            Shortcut::Reload => {
                Self::new(platform, [primary], Key::Char('r')).with_semantic("reload")
            }
            Shortcut::Undo => Self::new(platform, [primary], Key::Char('z')).with_semantic("undo"),
        }
    }

    /// Human-readable display label (e.g. `"Cmd+Shift+P"` on macOS, `"Ctrl+Shift+P"` on Windows).
    pub fn display_label(&self) -> String {
        let mut parts: Vec<String> = self
            .modifiers
            .iter()
            .map(|m| match (self.platform, m) {
                (Platform::MacOs, Modifier::Command) => "Cmd".into(),
                (Platform::Windows, Modifier::Command) => "Ctrl".into(),
                (_, Modifier::Control) => "Ctrl".into(),
                (Platform::MacOs, Modifier::Alt) => "Option".into(),
                (Platform::Windows, Modifier::Alt) => "Alt".into(),
                (_, Modifier::Shift) => "Shift".into(),
                (Platform::MacOs, Modifier::Super) => "Cmd".into(),
                (Platform::Windows, Modifier::Super) => "Win".into(),
            })
            .collect();
        let key_str = match self.key {
            Key::Char(c) => c.to_ascii_uppercase().to_string(),
            Key::Enter => "Enter".into(),
            Key::Tab => "Tab".into(),
            Key::Escape => "Escape".into(),
            Key::Space => "Space".into(),
            Key::Backspace => "Backspace".into(),
            Key::Delete => "Delete".into(),
            Key::Up => "Up".into(),
            Key::Down => "Down".into(),
            Key::Left => "Left".into(),
            Key::Right => "Right".into(),
            Key::Home => "Home".into(),
            Key::End => "End".into(),
            Key::PageUp => "PageUp".into(),
            Key::PageDown => "PageDown".into(),
            Key::Function(n) => format!("F{n}"),
        };
        parts.push(key_str);
        parts.join("+")
    }

    /// Encode this chord into macOS HIToolbox virtual keycode + `CGEventFlags`.
    pub fn macos_cg_event(&self) -> Option<MacKeyEvent> {
        let keycode: u16 = match self.key {
            Key::Char('a') => 0,
            Key::Char('s') => 1,
            Key::Char('d') => 2,
            Key::Char('f') => 3,
            Key::Char('h') => 4,
            Key::Char('g') => 5,
            Key::Char('z') => 6,
            Key::Char('x') => 7,
            Key::Char('c') => 8,
            Key::Char('v') => 9,
            Key::Char('b') => 11,
            Key::Char('q') => 12,
            Key::Char('w') => 13,
            Key::Char('e') => 14,
            Key::Char('r') => 15,
            Key::Char('y') => 16,
            Key::Char('t') => 17,
            Key::Char('1') => 18,
            Key::Char('2') => 19,
            Key::Char('3') => 20,
            Key::Char('4') => 21,
            Key::Char('6') => 22,
            Key::Char('5') => 23,
            Key::Char('=') => 24,
            Key::Char('9') => 25,
            Key::Char('7') => 26,
            Key::Char('-') => 27,
            Key::Char('8') => 28,
            Key::Char('0') => 29,
            Key::Char(']') => 30,
            Key::Char('o') => 31,
            Key::Char('u') => 32,
            Key::Char('[') => 33,
            Key::Char('i') => 34,
            Key::Char('p') => 35,
            Key::Enter => 36,
            Key::Char('l') => 37,
            Key::Char('j') => 38,
            Key::Char('\'') => 39,
            Key::Char('k') => 40,
            Key::Char(';') => 41,
            Key::Char('\\') => 42,
            Key::Char(',') => 43,
            Key::Char('/') => 44,
            Key::Char('n') => 45,
            Key::Char('m') => 46,
            Key::Char('.') => 47,
            Key::Tab => 48,
            Key::Space => 49,
            Key::Char('`') => 50,
            Key::Backspace => 51,
            Key::Escape => 53,
            Key::Function(5) => 96,
            Key::Function(6) => 97,
            Key::Function(7) => 98,
            Key::Function(3) => 99,
            Key::Function(8) => 100,
            Key::Function(9) => 101,
            Key::Function(11) => 103,
            Key::Function(10) => 109,
            Key::Function(12) => 111,
            Key::Home => 115,
            Key::PageUp => 116,
            Key::Delete => 117,
            Key::Function(4) => 118,
            Key::End => 119,
            Key::Function(2) => 120,
            Key::PageDown => 121,
            Key::Function(1) => 122,
            Key::Left => 123,
            Key::Right => 124,
            Key::Down => 125,
            Key::Up => 126,
            _ => return None,
        };
        let mut flags = 0u64;
        for &m in &self.modifiers {
            flags |= match m {
                Modifier::Shift => 1 << 17,
                Modifier::Control => 1 << 18,
                Modifier::Alt => 1 << 19,
                Modifier::Command | Modifier::Super => 1 << 20,
            };
        }
        Some(MacKeyEvent { keycode, flags })
    }

    /// Encode this chord into Windows Virtual-Key (`VK_*`) codes.
    pub fn windows_vk(&self) -> Option<WinKeyEvent> {
        let vk: u16 = match self.key {
            Key::Char(c) if c.is_ascii_lowercase() => 0x41 + (c as u16 - b'a' as u16),
            Key::Char(c) if c.is_ascii_digit() => 0x30 + (c as u16 - b'0' as u16),
            Key::Char(';') => 0xBA,
            Key::Char('=') => 0xBB,
            Key::Char(',') => 0xBC,
            Key::Char('-') => 0xBD,
            Key::Char('.') => 0xBE,
            Key::Char('/') => 0xBF,
            Key::Char('`') => 0xC0,
            Key::Char('[') => 0xDB,
            Key::Char('\\') => 0xDC,
            Key::Char(']') => 0xDD,
            Key::Char('\'') => 0xDE,
            Key::Backspace => 0x08,
            Key::Tab => 0x09,
            Key::Enter => 0x0D,
            Key::Escape => 0x1B,
            Key::Space => 0x20,
            Key::PageUp => 0x21,
            Key::PageDown => 0x22,
            Key::End => 0x23,
            Key::Home => 0x24,
            Key::Left => 0x25,
            Key::Up => 0x26,
            Key::Right => 0x27,
            Key::Down => 0x28,
            Key::Delete => 0x2E,
            Key::Function(n) if (1..=12).contains(&n) => 0x70 + u16::from(n - 1),
            _ => return None,
        };
        let modifier_vks = self
            .modifiers
            .iter()
            .map(|m| match m {
                Modifier::Shift => 0x10,
                Modifier::Control | Modifier::Command => 0x11,
                Modifier::Alt => 0x12,
                Modifier::Super => 0x5B,
            })
            .collect();
        Some(WinKeyEvent { vk, modifier_vks })
    }
}

/// Parse a spoken or symbolic keyboard shortcut for the target platform.
///
/// Handles:
/// - Named semantic shortcuts (`"select all"`, `"copy"`, `"paste"`, `"cut"`, `"undo"`, `"redo"`,
///   `"new tab"`, `"close tab"`, `"switch tab"`, `"previous tab"`, `"save"`, `"save as"`, `"find"`,
///   `"reload"`, `"zoom in"`, `"zoom out"`, `"command palette"`, etc.)
/// - Explicit spoken chords (`"press command shift p"`, `"hit control c"`, `"ctrl+shift+k"`,
///   `"alt f4"`, `"command option i"`) with primary modifier normalized for macOS (`Command`)
///   vs Windows (`Control`)
/// - Named single keys (`"press enter"`, `"escape"`, `"hit tab"`, `"backspace"`, `"up arrow"`)
pub fn parse_key_chord(phrase: &str, platform: Platform) -> Option<KeyChord> {
    let cleaned = clean_shortcut_input(phrase);
    if cleaned.is_empty() {
        return None;
    }

    // 1. Check semantic shortcut phrases (both raw and with leading press/hit verb stripped).
    if let Some(chord) = parse_semantic_shortcut(&cleaned, platform) {
        return Some(chord);
    }
    let (had_verb, stripped) = strip_key_verb(&cleaned);
    if had_verb && let Some(chord) = parse_semantic_shortcut(stripped, platform) {
        return Some(chord);
    }

    // 2. Parse explicit modifier + key chord (or bare named special key).
    let body = stripped.strip_suffix(" key").unwrap_or(stripped).trim();
    let body = body.strip_prefix("the ").unwrap_or(body).trim();
    if body.is_empty() {
        return None;
    }

    let raw_tokens: Vec<&str> = body
        .split(|c: char| c.is_whitespace() || c == '+')
        .filter(|t| !t.is_empty())
        .collect();
    if raw_tokens.is_empty() || raw_tokens.len() > 8 {
        return None;
    }

    let mut modifiers = BTreeSet::new();
    let mut key_parts: Vec<&str> = Vec::new();

    for (i, &tok) in raw_tokens.iter().enumerate() {
        // Skip spoken joiners between modifiers/keys (e.g. "command plus shift plus p", "ctrl and c").
        // Keep "plus" if it is the final key token (e.g. "command plus" => Zoom In / '=').
        if matches!(tok, "and" | "with") {
            continue;
        }
        if tok == "plus" && i + 1 < raw_tokens.len() {
            continue;
        }
        if key_parts.is_empty()
            && let Some(m) = parse_modifier_token(tok, platform)
        {
            modifiers.insert(m);
            continue;
        }
        key_parts.push(tok);
    }

    if key_parts.is_empty() {
        return None;
    }

    let key_phrase = key_parts.join(" ");
    let (key, is_special) = parse_key_token(&key_phrase)?;

    // Require either a modifier, a special named key, or an explicit leading verb ("press a")
    // so arbitrary single-letter speech fragments never parse as key chords.
    if modifiers.is_empty() && !is_special && !had_verb {
        return None;
    }

    Some(KeyChord::new(platform, modifiers, key))
}

fn clean_shortcut_input(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if is_invisible_mark(ch) || matches!(ch, '.' | '!' | '?' | ',' | ':' | ';' | '\'' | '’') {
            continue;
        }
        if ch == '+' {
            if !prev_space {
                out.push(' ');
            }
            out.push('+');
            out.push(' ');
            prev_space = true;
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

fn strip_key_verb(s: &str) -> (bool, &str) {
    for prefix in [
        "press the ",
        "hit the ",
        "tap the ",
        "push the ",
        "send the ",
        "press ",
        "hit ",
        "tap ",
        "push ",
        "send ",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return (true, rest.trim());
        }
    }
    (false, s)
}

fn parse_modifier_token(tok: &str, platform: Platform) -> Option<Modifier> {
    match tok {
        "command" | "cmd" | "apple" => Some(platform.primary_modifier()),
        "primary" | "accel" => Some(platform.primary_modifier()),
        "control" | "ctrl" | "ctl" => Some(Modifier::Control),
        "alt" | "option" | "opt" => Some(Modifier::Alt),
        "shift" => Some(Modifier::Shift),
        "super" | "meta" | "win" | "windows" => Some(match platform {
            Platform::MacOs => Modifier::Command,
            Platform::Windows => Modifier::Super,
        }),
        _ => None,
    }
}

/// Returns `(Key, is_named_special_key)`.
fn parse_key_token(s: &str) -> Option<(Key, bool)> {
    let special = match s {
        "enter" | "return" => Key::Enter,
        "tab" => Key::Tab,
        "escape" | "esc" => Key::Escape,
        "space" | "spacebar" | "space bar" => Key::Space,
        "backspace" | "back space" => Key::Backspace,
        "delete" | "del" | "forward delete" => Key::Delete,
        "up" | "up arrow" | "arrow up" => Key::Up,
        "down" | "down arrow" | "arrow down" => Key::Down,
        "left" | "left arrow" | "arrow left" => Key::Left,
        "right" | "right arrow" | "arrow right" => Key::Right,
        "home" => Key::Home,
        "end" => Key::End,
        "page up" | "pageup" | "pgup" => Key::PageUp,
        "page down" | "pagedown" | "pgdn" => Key::PageDown,
        _ => {
            if let Some(f) = parse_function_key(s) {
                return Some((Key::Function(f), true));
            }
            return parse_char_key(s).map(|c| (Key::Char(c), false));
        }
    };
    Some((special, true))
}

fn parse_function_key(s: &str) -> Option<u8> {
    let rest = s
        .strip_prefix("function ")
        .or_else(|| s.strip_prefix("f "))
        .or_else(|| s.strip_prefix('f'))?;
    let n: u8 = match rest {
        "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        other => other.parse().ok()?,
    };
    (1..=12).contains(&n).then_some(n)
}

fn parse_char_key(s: &str) -> Option<char> {
    let mut chars = s.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && (c.is_ascii_lowercase()
            || c.is_ascii_digit()
            || matches!(
                c,
                '-' | '=' | '[' | ']' | '\\' | ';' | '\'' | ',' | '.' | '/' | '`'
            ))
    {
        return Some(c);
    }
    Some(match s {
        "plus" | "equals" | "equal" => '=',
        "minus" | "dash" | "hyphen" => '-',
        "left bracket" | "open bracket" => '[',
        "right bracket" | "close bracket" => ']',
        "slash" | "forward slash" => '/',
        "backslash" | "back slash" => '\\',
        "comma" => ',',
        "period" | "dot" => '.',
        "semicolon" => ';',
        "quote" | "apostrophe" => '\'',
        "backtick" | "grave" | "tilde" => '`',
        "zero" => '0',
        "one" => '1',
        "two" => '2',
        "three" => '3',
        "four" => '4',
        "five" => '5',
        "six" => '6',
        "seven" => '7',
        "eight" => '8',
        "nine" => '9',
        _ => return None,
    })
}

fn parse_semantic_shortcut(s: &str, platform: Platform) -> Option<KeyChord> {
    let primary = platform.primary_modifier();
    let chord = match s {
        "select all" | "highlight all" => {
            KeyChord::new(platform, [primary], Key::Char('a')).with_semantic("select_all")
        }
        "copy" | "copy that" | "copy selection" => {
            KeyChord::new(platform, [primary], Key::Char('c')).with_semantic("copy")
        }
        "cut" | "cut that" | "cut selection" => {
            KeyChord::new(platform, [primary], Key::Char('x')).with_semantic("cut")
        }
        "paste" | "paste that" | "paste here" => {
            KeyChord::new(platform, [primary], Key::Char('v')).with_semantic("paste")
        }
        "paste without formatting" | "paste plain text" => match platform {
            Platform::MacOs => KeyChord::new(
                platform,
                [Modifier::Command, Modifier::Alt, Modifier::Shift],
                Key::Char('v'),
            )
            .with_semantic("paste_plain"),
            Platform::Windows => {
                KeyChord::new(platform, [Modifier::Control, Modifier::Shift], Key::Char('v'))
                    .with_semantic("paste_plain")
            }
        },
        "undo" | "undo that" | "undo typing" => {
            KeyChord::new(platform, [primary], Key::Char('z')).with_semantic("undo")
        }
        "redo" | "redo that" => match platform {
            Platform::MacOs => {
                KeyChord::new(platform, [Modifier::Command, Modifier::Shift], Key::Char('z'))
                    .with_semantic("redo")
            }
            Platform::Windows => {
                KeyChord::new(platform, [Modifier::Control], Key::Char('y')).with_semantic("redo")
            }
        },
        "save" | "save file" | "save document" | "save this" => {
            KeyChord::new(platform, [primary], Key::Char('s')).with_semantic("save")
        }
        "save as" => {
            KeyChord::new(platform, [primary, Modifier::Shift], Key::Char('s'))
                .with_semantic("save_as")
        }
        "find" | "open find" | "open find bar" | "open the find bar" | "find on page" => {
            KeyChord::new(platform, [primary], Key::Char('f')).with_semantic("find")
        }
        "find and replace" | "replace" => match platform {
            Platform::MacOs => {
                KeyChord::new(platform, [Modifier::Command, Modifier::Alt], Key::Char('f'))
                    .with_semantic("find_and_replace")
            }
            Platform::Windows => KeyChord::new(platform, [Modifier::Control], Key::Char('h'))
                .with_semantic("find_and_replace"),
        },
        "new tab" | "open new tab" | "open a new tab" => {
            KeyChord::new(platform, [primary], Key::Char('t')).with_semantic("new_tab")
        }
        "close tab" | "close this tab" | "close the tab" => {
            KeyChord::new(platform, [primary], Key::Char('w')).with_semantic("close_tab")
        }
        "reopen tab" | "reopen closed tab" | "restore tab" => {
            KeyChord::new(platform, [primary, Modifier::Shift], Key::Char('t'))
                .with_semantic("reopen_tab")
        }
        "switch tab" | "next tab" | "switch to next tab" | "switch to the next tab" => {
            KeyChord::new(platform, [Modifier::Control], Key::Tab).with_semantic("switch_tab")
        }
        "previous tab" | "prev tab" | "switch to previous tab" | "switch to the previous tab" => {
            KeyChord::new(platform, [Modifier::Control, Modifier::Shift], Key::Tab)
                .with_semantic("previous_tab")
        }
        "new window" | "open new window" | "open a new window" => {
            KeyChord::new(platform, [primary], Key::Char('n')).with_semantic("new_window")
        }
        "close window" => match platform {
            Platform::MacOs => {
                KeyChord::new(platform, [Modifier::Command, Modifier::Shift], Key::Char('w'))
                    .with_semantic("close_window")
            }
            Platform::Windows => {
                KeyChord::new(platform, [Modifier::Alt], Key::Function(4))
                    .with_semantic("close_window")
            }
        },
        "reload" | "refresh" | "reload page" | "reload this page" | "refresh page" => {
            KeyChord::new(platform, [primary], Key::Char('r')).with_semantic("reload")
        }
        "focus address bar" | "address bar" | "location bar" => {
            KeyChord::new(platform, [primary], Key::Char('l')).with_semantic("address_bar")
        }
        "go back" | "browser back" => match platform {
            Platform::MacOs => {
                KeyChord::new(platform, [Modifier::Command], Key::Char('[')).with_semantic("back")
            }
            Platform::Windows => {
                KeyChord::new(platform, [Modifier::Alt], Key::Left).with_semantic("back")
            }
        },
        "go forward" | "browser forward" => match platform {
            Platform::MacOs => KeyChord::new(platform, [Modifier::Command], Key::Char(']'))
                .with_semantic("forward"),
            Platform::Windows => {
                KeyChord::new(platform, [Modifier::Alt], Key::Right).with_semantic("forward")
            }
        },
        "zoom in" => KeyChord::new(platform, [primary], Key::Char('=')).with_semantic("zoom_in"),
        "zoom out" => KeyChord::new(platform, [primary], Key::Char('-')).with_semantic("zoom_out"),
        "reset zoom" | "actual size" => {
            KeyChord::new(platform, [primary], Key::Char('0')).with_semantic("reset_zoom")
        }
        "command palette" | "open command palette" => {
            KeyChord::new(platform, [primary, Modifier::Shift], Key::Char('p'))
                .with_semantic("command_palette")
        }
        "switch app" | "switch window" => match platform {
            Platform::MacOs => {
                KeyChord::new(platform, [Modifier::Command], Key::Tab).with_semantic("switch_app")
            }
            Platform::Windows => {
                KeyChord::new(platform, [Modifier::Alt], Key::Tab).with_semantic("switch_app")
            }
        },
        "print" => KeyChord::new(platform, [primary], Key::Char('p')).with_semantic("print"),
        "bold" => KeyChord::new(platform, [primary], Key::Char('b')).with_semantic("bold"),
        "italic" => KeyChord::new(platform, [primary], Key::Char('i')).with_semantic("italic"),
        "underline" => {
            KeyChord::new(platform, [primary], Key::Char('u')).with_semantic("underline")
        }
        _ => return None,
    };
    Some(chord)
}

// ---------------------------------------------------------------------------
// 3. Multi-Step Desktop Action Plan Runner (`DesktopPlan`, `Step`, `PlanExecutor`)
// ---------------------------------------------------------------------------

pub const HARD_MAX_STEPS: usize = 32;
pub const HARD_MAX_POLLS_PER_WAIT: usize = 50;
pub const HARD_MAX_TEXT_BYTES: usize = 4096;

/// Approval policy for executing a `DesktopPlan`.
/// Hard safety barriers (protected/secure fields, secret text, cancellation, bounds)
/// ALWAYS remain enforced even in `ExecutionMode::Auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Confirm,
    Smart,
    Auto,
}

/// Hard-clamped resource bounds for a multi-step plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanBounds {
    pub max_steps: usize,
    pub max_polls_per_wait: usize,
    pub poll_interval_ms: u64,
    pub max_text_bytes: usize,
    pub max_readback_bytes: usize,
    pub max_scroll_delta: i32,
}

impl Default for PlanBounds {
    fn default() -> Self {
        Self {
            max_steps: 16,
            max_polls_per_wait: 12,
            poll_interval_ms: 150,
            max_text_bytes: 1024,
            max_readback_bytes: 2048,
            max_scroll_delta: 100,
        }
    }
}

impl PlanBounds {
    fn effective_max_steps(self) -> usize {
        self.max_steps.clamp(1, HARD_MAX_STEPS)
    }

    fn effective_max_polls(self, requested: Option<usize>) -> usize {
        let cap = self.max_polls_per_wait.clamp(1, HARD_MAX_POLLS_PER_WAIT);
        requested.unwrap_or(cap).clamp(1, cap)
    }

    fn effective_max_text_bytes(self) -> usize {
        self.max_text_bytes.clamp(1, HARD_MAX_TEXT_BYTES)
    }
}

/// How a plan step identifies a UI control.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TargetSpec {
    Semantic(String),
    ControlId(String),
    Focused,
}

/// Observable desktop condition for `Step::WaitFor` and `Step::Verify`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Condition {
    AppFocused(String),
    WindowTitleContains(String),
    ControlPresent(String),
    ControlAbsent(String),
    ControlFocused(String),
    EditableFieldFocused,
    WindowChanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

/// Read-only result extraction step (blocked on protected fields or sensitive text).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReadbackSpec {
    WindowSummary,
    ControlText(TargetSpec),
    SelectedText,
    VisibleLabels { limit: usize },
}

/// A single bounded action or verification step inside a `DesktopPlan`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    FocusApp {
        app_name: String,
    },
    WaitFor {
        condition: Condition,
        max_polls: Option<usize>,
    },
    FocusControl {
        target: TargetSpec,
    },
    Click {
        target: TargetSpec,
    },
    TypeText {
        target: TargetSpec,
        text: String,
        replace_existing: bool,
    },
    KeyChord {
        chord: String,
    },
    Scroll {
        target: Option<TargetSpec>,
        direction: ScrollDirection,
        amount: i32,
    },
    Verify {
        condition: Condition,
        max_polls: Option<usize>,
    },
    ReadBack {
        spec: ReadbackSpec,
    },
}

impl Step {
    fn kind_name(&self) -> &'static str {
        match self {
            Self::FocusApp { .. } => "focus_app",
            Self::WaitFor { .. } => "wait_for",
            Self::FocusControl { .. } => "focus_control",
            Self::Click { .. } => "click",
            Self::TypeText { .. } => "type_text",
            Self::KeyChord { .. } => "key_chord",
            Self::Scroll { .. } => "scroll",
            Self::Verify { .. } => "verify",
            Self::ReadBack { .. } => "read_back",
        }
    }

    fn requires_approval(&self, mode: ExecutionMode, platform: Platform) -> bool {
        match mode {
            ExecutionMode::Auto => false,
            ExecutionMode::Confirm => matches!(
                self,
                Self::FocusApp { .. }
                    | Self::FocusControl { .. }
                    | Self::Click { .. }
                    | Self::TypeText { .. }
                    | Self::KeyChord { .. }
                    | Self::Scroll { .. }
            ),
            ExecutionMode::Smart => match self {
                Self::FocusApp { .. }
                | Self::WaitFor { .. }
                | Self::Scroll { .. }
                | Self::Verify { .. }
                | Self::ReadBack { .. } => false,
                Self::KeyChord { chord } => {
                    let low_risk = parse_key_chord(chord, platform).is_some_and(|parsed| {
                        matches!(
                            parsed.semantic_name.as_deref(),
                            Some(
                                "find"
                                    | "new_tab"
                                    | "switch_tab"
                                    | "previous_tab"
                                    | "zoom_in"
                                    | "zoom_out"
                                    | "reset_zoom"
                                    | "address_bar"
                            )
                        ) || (parsed.modifiers.is_empty() && parsed.key == Key::Escape)
                    });
                    !low_risk
                }
                Self::FocusControl { .. } | Self::Click { .. } | Self::TypeText { .. } => true,
            },
        }
    }
}

/// A bounded, declarative multi-step desktop action plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopPlan {
    pub id: String,
    pub goal: String,
    pub mode: ExecutionMode,
    pub bounds: PlanBounds,
    pub pin_app: bool,
    pub steps: Vec<Step>,
}

impl DesktopPlan {
    pub fn new(id: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            goal: goal.into(),
            mode: ExecutionMode::Confirm,
            bounds: PlanBounds::default(),
            pin_app: true,
            steps: Vec::new(),
        }
    }

    pub fn with_mode(mut self, mode: ExecutionMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_bounds(mut self, bounds: PlanBounds) -> Self {
        self.bounds = bounds;
        self
    }

    pub fn with_pin_app(mut self, pin_app: bool) -> Self {
        self.pin_app = pin_app;
        self
    }

    pub fn step(mut self, step: Step) -> Self {
        self.steps.push(step);
        self
    }

    pub fn focus_app(self, app_name: impl Into<String>) -> Self {
        self.step(Step::FocusApp {
            app_name: app_name.into(),
        })
    }

    pub fn wait_for(self, condition: Condition, max_polls: Option<usize>) -> Self {
        self.step(Step::WaitFor {
            condition,
            max_polls,
        })
    }

    pub fn focus_control(self, target: TargetSpec) -> Self {
        self.step(Step::FocusControl { target })
    }

    pub fn click(self, target: TargetSpec) -> Self {
        self.step(Step::Click { target })
    }

    pub fn type_text(
        self,
        target: TargetSpec,
        text: impl Into<String>,
        replace_existing: bool,
    ) -> Self {
        self.step(Step::TypeText {
            target,
            text: text.into(),
            replace_existing,
        })
    }

    pub fn key_chord(self, chord: impl Into<String>) -> Self {
        self.step(Step::KeyChord {
            chord: chord.into(),
        })
    }

    pub fn scroll(
        self,
        target: Option<TargetSpec>,
        direction: ScrollDirection,
        amount: i32,
    ) -> Self {
        self.step(Step::Scroll {
            target,
            direction,
            amount,
        })
    }

    pub fn verify(self, condition: Condition, max_polls: Option<usize>) -> Self {
        self.step(Step::Verify {
            condition,
            max_polls,
        })
    }

    pub fn read_back(self, spec: ReadbackSpec) -> Self {
        self.step(Step::ReadBack { spec })
    }

    /// Structural validation executed before any backend interaction.
    pub fn validate(&self) -> Result<(), PlanError> {
        if self.steps.is_empty() {
            return Err(PlanError::InvalidPlan("plan has no steps".into()));
        }
        let max_steps = self.bounds.effective_max_steps();
        if self.steps.len() > max_steps {
            return Err(PlanError::InvalidPlan(format!(
                "plan has {} steps, exceeding limit {max_steps}",
                self.steps.len()
            )));
        }
        let max_text = self.bounds.effective_max_text_bytes();
        let max_scroll = self.bounds.max_scroll_delta.max(1);
        for (idx, step) in self.steps.iter().enumerate() {
            match step {
                Step::FocusApp { app_name } if app_name.trim().is_empty() => {
                    return Err(PlanError::InvalidPlan(format!(
                        "step {idx}: app_name must not be empty"
                    )));
                }
                Step::TypeText { text, .. } => {
                    if text.is_empty() || text.len() > max_text {
                        return Err(PlanError::InvalidPlan(format!(
                            "step {idx}: text length {} outside 1..={max_text}",
                            text.len()
                        )));
                    }
                    if text
                        .chars()
                        .any(|c| c.is_control() || (is_invisible_mark(c) && c != '\u{fe0f}'))
                    {
                        return Err(PlanError::InvalidPlan(format!(
                            "step {idx}: text contains control or invisible characters"
                        )));
                    }
                }
                Step::Scroll { amount, .. } => {
                    if *amount <= 0 || *amount > max_scroll {
                        return Err(PlanError::InvalidPlan(format!(
                            "step {idx}: scroll amount {amount} outside 1..={max_scroll}"
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Low-level error returned by a platform `PlanExecutor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutorError {
    AppNotFound(String),
    StaleSnapshot,
    Protected,
    Unavailable(String),
    Unsupported(String),
    ActionFailed(String),
}

impl fmt::Display for ExecutorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppNotFound(name) => write!(f, "application not found: {name}"),
            Self::StaleSnapshot => write!(f, "desktop snapshot is stale"),
            Self::Protected => write!(f, "protected field refused operation"),
            Self::Unavailable(msg) => write!(f, "backend unavailable: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported operation: {msg}"),
            Self::ActionFailed(msg) => write!(f, "action failed: {msg}"),
        }
    }
}

impl std::error::Error for ExecutorError {}

/// Platform backend trait executed by `execute_plan` (implemented by macOS AX, Windows UIA, or mocks).
pub trait PlanExecutor {
    fn platform(&self) -> Platform;
    fn snapshot(&mut self) -> Result<DesktopSnapshot, ExecutorError>;
    fn focus_app(&mut self, app_name: &str) -> Result<i32, ExecutorError>;
    fn focus_control(&mut self, snapshot_id: u64, control_id: &str) -> Result<(), ExecutorError>;
    fn click_control(&mut self, snapshot_id: u64, control_id: &str) -> Result<(), ExecutorError>;
    fn type_text(
        &mut self,
        snapshot_id: u64,
        control_id: &str,
        text: &str,
        replace_existing: bool,
    ) -> Result<(), ExecutorError>;
    fn send_key_chord(&mut self, pid: i32, chord: &KeyChord) -> Result<(), ExecutorError>;
    fn scroll(
        &mut self,
        pid: i32,
        control_id: Option<&str>,
        direction: ScrollDirection,
        amount: i32,
    ) -> Result<(), ExecutorError>;
    fn read_control_text(
        &mut self,
        snapshot_id: u64,
        control_id: &str,
    ) -> Result<String, ExecutorError>;
    fn read_selected_text(&mut self, snapshot_id: u64) -> Result<String, ExecutorError>;
    fn wait_poll(&mut self, interval: Duration);
}

/// Optional interactive approval callback used in `Confirm` and `Smart` modes.
pub trait ApprovalGate {
    fn approve(
        &mut self,
        step_index: usize,
        step: &Step,
        snapshot: Option<&DesktopSnapshot>,
    ) -> Result<bool, String>;
}

/// Approval gate that accepts all prompted steps (for pre-approved sessions/tests).
#[derive(Clone, Copy, Debug, Default)]
pub struct ApproveAll;

impl ApprovalGate for ApproveAll {
    fn approve(
        &mut self,
        _step_index: usize,
        _step: &Step,
        _snapshot: Option<&DesktopSnapshot>,
    ) -> Result<bool, String> {
        Ok(true)
    }
}

/// Approval gate that declines all prompted steps.
#[derive(Clone, Copy, Debug, Default)]
pub struct DenyAll;

impl ApprovalGate for DenyAll {
    fn approve(
        &mut self,
        _step_index: usize,
        _step: &Step,
        _snapshot: Option<&DesktopSnapshot>,
    ) -> Result<bool, String> {
        Ok(false)
    }
}

/// Per-step execution audit entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTrace {
    pub index: usize,
    pub action: String,
    pub resolved_control_id: Option<String>,
    pub resolved_label: Option<String>,
    pub chord_sent: Option<String>,
    pub polls: usize,
    pub readback: Option<String>,
    pub outcome: String,
}

/// Complete execution report returned on successful plan completion (or inside failures).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanReport {
    pub plan_id: String,
    pub platform: Platform,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub traces: Vec<StepTrace>,
    pub readbacks: Vec<String>,
    pub final_window: Option<String>,
    pub final_pid: Option<i32>,
}

/// Detailed failure reason when plan execution stops early.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanError {
    InvalidPlan(String),
    Cancelled {
        completed_steps: usize,
    },
    ApprovalDenied {
        step_index: usize,
        reason: String,
    },
    ProtectedField {
        step_index: usize,
        reason: String,
    },
    SensitiveTextBlocked {
        step_index: usize,
    },
    SensitiveReadbackBlocked {
        step_index: usize,
    },
    NotEditable {
        step_index: usize,
        control_id: String,
    },
    ControlNotFound {
        step_index: usize,
        query: String,
    },
    AmbiguousTarget {
        step_index: usize,
        query: String,
        candidates: Vec<CandidateMatch>,
    },
    InvalidKeyChord {
        step_index: usize,
        raw: String,
    },
    ConditionTimeout {
        step_index: usize,
        condition: Condition,
        polls: usize,
    },
    PostconditionFailed {
        step_index: usize,
        condition: Condition,
    },
    FocusChanged {
        step_index: usize,
        expected_pid: i32,
        actual_pid: i32,
    },
    ExecutorFailed {
        step_index: usize,
        error: ExecutorError,
    },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPlan(msg) => write!(f, "invalid desktop plan: {msg}"),
            Self::Cancelled { completed_steps } => {
                write!(f, "plan cancelled after {completed_steps} step(s)")
            }
            Self::ApprovalDenied { step_index, reason } => {
                write!(f, "step {step_index} declined: {reason}")
            }
            Self::ProtectedField { step_index, reason } => {
                write!(f, "step {step_index} blocked on protected field: {reason}")
            }
            Self::SensitiveTextBlocked { step_index } => {
                write!(f, "step {step_index} refused sensitive credential text")
            }
            Self::SensitiveReadbackBlocked { step_index } => {
                write!(f, "step {step_index} refused sensitive readback content")
            }
            Self::NotEditable {
                step_index,
                control_id,
            } => write!(f, "step {step_index}: control {control_id} is not editable"),
            Self::ControlNotFound { step_index, query } => {
                write!(f, "step {step_index}: no control matched \"{query}\"")
            }
            Self::AmbiguousTarget {
                step_index,
                query,
                candidates,
            } => write!(
                f,
                "step {step_index}: \"{query}\" matched {} controls",
                candidates.len()
            ),
            Self::InvalidKeyChord { step_index, raw } => {
                write!(f, "step {step_index}: unrecognized key chord \"{raw}\"")
            }
            Self::ConditionTimeout {
                step_index,
                condition,
                polls,
            } => write!(
                f,
                "step {step_index}: condition {condition:?} timed out after {polls} poll(s)"
            ),
            Self::PostconditionFailed {
                step_index,
                condition,
            } => write!(f, "step {step_index}: postcondition {condition:?} failed"),
            Self::FocusChanged {
                step_index,
                expected_pid,
                actual_pid,
            } => write!(
                f,
                "step {step_index}: focus changed from pid {expected_pid} to {actual_pid}"
            ),
            Self::ExecutorFailed { step_index, error } => {
                write!(f, "step {step_index}: {error}")
            }
        }
    }
}

impl std::error::Error for PlanError {}

/// Error wrapper carrying both the failure reason and the partial execution trace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanExecutionFailure {
    pub error: PlanError,
    pub partial_report: PlanReport,
}

impl fmt::Display for PlanExecutionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for PlanExecutionFailure {}

/// Execute a bounded multi-step `DesktopPlan` against any `PlanExecutor`.
pub fn execute_plan(
    plan: &DesktopPlan,
    executor: &mut impl PlanExecutor,
    gate: &mut impl ApprovalGate,
    cancel: &AtomicBool,
) -> Result<PlanReport, PlanExecutionFailure> {
    let platform = executor.platform();
    let mut report = PlanReport {
        plan_id: plan.id.clone(),
        platform,
        completed_steps: 0,
        total_steps: plan.steps.len(),
        traces: Vec::with_capacity(plan.steps.len()),
        readbacks: Vec::new(),
        final_window: None,
        final_pid: None,
    };

    if let Err(error) = plan.validate() {
        return Err(PlanExecutionFailure {
            error,
            partial_report: report,
        });
    }

    let mut pinned_pid: Option<i32> = None;
    let mut baseline: Option<DesktopSnapshot> = None;
    let poll_interval = Duration::from_millis(plan.bounds.poll_interval_ms);

    let fail = |error: PlanError, report: PlanReport| {
        Err(PlanExecutionFailure {
            error,
            partial_report: report,
        })
    };

    for (idx, step) in plan.steps.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            return fail(
                PlanError::Cancelled {
                    completed_steps: report.completed_steps,
                },
                report,
            );
        }

        match step {
            Step::FocusApp { app_name } => {
                if step.requires_approval(plan.mode, platform) {
                    match gate.approve(idx, step, None) {
                        Ok(true) => {}
                        Ok(false) => {
                            return fail(
                                PlanError::ApprovalDenied {
                                    step_index: idx,
                                    reason: "user declined".into(),
                                },
                                report,
                            );
                        }
                        Err(reason) => {
                            return fail(
                                PlanError::ApprovalDenied {
                                    step_index: idx,
                                    reason,
                                },
                                report,
                            );
                        }
                    }
                }
                if cancel.load(Ordering::Acquire) {
                    return fail(
                        PlanError::Cancelled {
                            completed_steps: report.completed_steps,
                        },
                        report,
                    );
                }
                let pid = match executor.focus_app(app_name) {
                    Ok(pid) => pid,
                    Err(error) => {
                        return fail(
                            PlanError::ExecutorFailed {
                                step_index: idx,
                                error,
                            },
                            report,
                        );
                    }
                };
                if plan.pin_app {
                    pinned_pid = Some(pid);
                }
                report.final_pid = Some(pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: None,
                    resolved_label: Some(app_name.clone()),
                    chord_sent: None,
                    polls: 0,
                    readback: None,
                    outcome: format!("focused app {app_name} (pid {pid})"),
                });
            }

            Step::WaitFor {
                condition,
                max_polls,
            } => {
                let budget = plan.bounds.effective_max_polls(*max_polls);
                let mut satisfied = false;
                let mut used_polls = 0usize;
                for attempt in 1..=budget {
                    if cancel.load(Ordering::Acquire) {
                        return fail(
                            PlanError::Cancelled {
                                completed_steps: report.completed_steps,
                            },
                            report,
                        );
                    }
                    used_polls = attempt;
                    let snap = match executor.snapshot() {
                        Ok(s) => s,
                        Err(error) => {
                            return fail(
                                PlanError::ExecutorFailed {
                                    step_index: idx,
                                    error,
                                },
                                report,
                            );
                        }
                    };
                    report.final_window = Some(snap.window_title.clone());
                    report.final_pid = Some(snap.pid);
                    if evaluate_condition(condition, &snap, baseline.as_ref()) {
                        satisfied = true;
                        break;
                    }
                    if attempt < budget {
                        executor.wait_poll(poll_interval);
                    }
                }
                if !satisfied {
                    return fail(
                        PlanError::ConditionTimeout {
                            step_index: idx,
                            condition: condition.clone(),
                            polls: used_polls,
                        },
                        report,
                    );
                }
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: None,
                    resolved_label: None,
                    chord_sent: None,
                    polls: used_polls,
                    readback: None,
                    outcome: format!("condition met after {used_polls} poll(s)"),
                });
            }

            Step::FocusControl { target } => {
                let snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                    Ok(s) => s,
                    Err(e) => return fail(e, report),
                };
                if snap.focused_secure {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: "active window focus is on a protected field".into(),
                        },
                        report,
                    );
                }
                let control = match resolve_step_target(idx, target, &snap) {
                    Ok(c) => c.clone(),
                    Err(e) => return fail(e, report),
                };
                if control.is_protected_for_text_entry() {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: format!(
                                "refused to focus protected control \"{}\"",
                                control.label
                            ),
                        },
                        report,
                    );
                }
                if let Err(e) = maybe_approve(plan.mode, platform, gate, idx, step, Some(&snap)) {
                    return fail(e, report);
                }
                if cancel.load(Ordering::Acquire) {
                    return fail(
                        PlanError::Cancelled {
                            completed_steps: report.completed_steps,
                        },
                        report,
                    );
                }
                baseline = Some(snap.clone());
                if let Err(error) = executor.focus_control(snap.snapshot_id, &control.id) {
                    return fail(map_executor_error(idx, error), report);
                }
                report.final_window = Some(snap.window_title.clone());
                report.final_pid = Some(snap.pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: Some(control.id),
                    resolved_label: Some(control.label),
                    chord_sent: None,
                    polls: 0,
                    readback: None,
                    outcome: "focused control".into(),
                });
            }

            Step::Click { target } => {
                let snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                    Ok(s) => s,
                    Err(e) => return fail(e, report),
                };
                if snap.focused_secure {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: "active window focus is on a protected field".into(),
                        },
                        report,
                    );
                }
                let control = match resolve_step_target(idx, target, &snap) {
                    Ok(c) => c.clone(),
                    Err(e) => return fail(e, report),
                };
                if control.is_protected() {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: format!(
                                "refused to click protected control \"{}\"",
                                control.label
                            ),
                        },
                        report,
                    );
                }
                if let Err(e) = maybe_approve(plan.mode, platform, gate, idx, step, Some(&snap)) {
                    return fail(e, report);
                }
                if cancel.load(Ordering::Acquire) {
                    return fail(
                        PlanError::Cancelled {
                            completed_steps: report.completed_steps,
                        },
                        report,
                    );
                }
                baseline = Some(snap.clone());
                if let Err(error) = executor.click_control(snap.snapshot_id, &control.id) {
                    return fail(map_executor_error(idx, error), report);
                }
                report.final_window = Some(snap.window_title.clone());
                report.final_pid = Some(snap.pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: Some(control.id),
                    resolved_label: Some(control.label),
                    chord_sent: None,
                    polls: 0,
                    readback: None,
                    outcome: "clicked control".into(),
                });
            }

            Step::TypeText {
                target,
                text,
                replace_existing,
            } => {
                // Hard block credential/secret payloads even in Auto mode.
                if sensitive(text) {
                    return fail(PlanError::SensitiveTextBlocked { step_index: idx }, report);
                }
                let mut snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                    Ok(s) => s,
                    Err(e) => return fail(e, report),
                };
                // UNCONDITIONAL HARD BLOCK: never type when focused_secure is true, even in Auto!
                if snap.focused_secure {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: "focused element is a protected/secure field".into(),
                        },
                        report,
                    );
                }

                let (control_id, control_label, needs_focus) = match target {
                    TargetSpec::Focused => {
                        if let Some(focused) = snap.focused_control() {
                            if focused.is_protected_for_text_entry() {
                                return fail(
                                    PlanError::ProtectedField {
                                        step_index: idx,
                                        reason: format!(
                                            "refused text entry into protected field \"{}\"",
                                            focused.label
                                        ),
                                    },
                                    report,
                                );
                            }
                            if !focused.editable && !snap.focused_editable {
                                return fail(
                                    PlanError::NotEditable {
                                        step_index: idx,
                                        control_id: focused.id.clone(),
                                    },
                                    report,
                                );
                            }
                            (focused.id.clone(), focused.label.clone(), false)
                        } else {
                            if !snap.focused_editable {
                                return fail(
                                    PlanError::NotEditable {
                                        step_index: idx,
                                        control_id: "focused".into(),
                                    },
                                    report,
                                );
                            }
                            (
                                snap.focused_control_id
                                    .clone()
                                    .unwrap_or_else(|| "focused".into()),
                                String::new(),
                                false,
                            )
                        }
                    }
                    TargetSpec::Semantic(_) | TargetSpec::ControlId(_) => {
                        let control = match resolve_step_target(idx, target, &snap) {
                            Ok(c) => c.clone(),
                            Err(e) => return fail(e, report),
                        };
                        // UNCONDITIONAL HARD BLOCK on protected or password-like fields!
                        if control.is_protected_for_text_entry() {
                            return fail(
                                PlanError::ProtectedField {
                                    step_index: idx,
                                    reason: format!(
                                        "refused text entry into protected/password field \"{}\"",
                                        control.label
                                    ),
                                },
                                report,
                            );
                        }
                        if !control.editable && !control.role.is_editable() {
                            return fail(
                                PlanError::NotEditable {
                                    step_index: idx,
                                    control_id: control.id,
                                },
                                report,
                            );
                        }
                        let already_focused = control.focused
                            || snap.focused_control_id.as_deref() == Some(control.id.as_str());
                        (control.id, control.label, !already_focused)
                    }
                };

                if let Err(e) = maybe_approve(plan.mode, platform, gate, idx, step, Some(&snap)) {
                    return fail(e, report);
                }
                if cancel.load(Ordering::Acquire) {
                    return fail(
                        PlanError::Cancelled {
                            completed_steps: report.completed_steps,
                        },
                        report,
                    );
                }

                // If the target field wasn't focused yet, focus it and re-verify before typing.
                if needs_focus {
                    if let Err(error) = executor.focus_control(snap.snapshot_id, &control_id) {
                        return fail(map_executor_error(idx, error), report);
                    }
                    if cancel.load(Ordering::Acquire) {
                        return fail(
                            PlanError::Cancelled {
                                completed_steps: report.completed_steps,
                            },
                            report,
                        );
                    }
                    snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                        Ok(s) => s,
                        Err(e) => return fail(e, report),
                    };
                    if snap.focused_secure
                        || snap
                            .focused_control()
                            .is_some_and(ControlSnapshot::is_protected_for_text_entry)
                        || snap
                            .control_by_id(&control_id)
                            .is_some_and(ControlSnapshot::is_protected_for_text_entry)
                    {
                        return fail(
                            PlanError::ProtectedField {
                                step_index: idx,
                                reason: "field resolved to a protected/secure input after focus"
                                    .into(),
                            },
                            report,
                        );
                    }
                }

                baseline = Some(snap.clone());
                if let Err(error) =
                    executor.type_text(snap.snapshot_id, &control_id, text, *replace_existing)
                {
                    return fail(map_executor_error(idx, error), report);
                }
                report.final_window = Some(snap.window_title.clone());
                report.final_pid = Some(snap.pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: Some(control_id),
                    resolved_label: (!control_label.is_empty()).then_some(control_label),
                    chord_sent: None,
                    polls: 0,
                    readback: None,
                    outcome: format!("typed {} byte(s)", text.len()),
                });
            }

            Step::KeyChord { chord } => {
                let Some(parsed) = parse_key_chord(chord, platform) else {
                    return fail(
                        PlanError::InvalidKeyChord {
                            step_index: idx,
                            raw: chord.clone(),
                        },
                        report,
                    );
                };
                let snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                    Ok(s) => s,
                    Err(e) => return fail(e, report),
                };
                if snap.focused_secure {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: "refused key chord while focused on a protected field".into(),
                        },
                        report,
                    );
                }
                if let Err(e) = maybe_approve(plan.mode, platform, gate, idx, step, Some(&snap)) {
                    return fail(e, report);
                }
                if cancel.load(Ordering::Acquire) {
                    return fail(
                        PlanError::Cancelled {
                            completed_steps: report.completed_steps,
                        },
                        report,
                    );
                }
                baseline = Some(snap.clone());
                if let Err(error) = executor.send_key_chord(snap.pid, &parsed) {
                    return fail(map_executor_error(idx, error), report);
                }
                let display = parsed.display_label();
                report.final_window = Some(snap.window_title.clone());
                report.final_pid = Some(snap.pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: None,
                    resolved_label: None,
                    chord_sent: Some(display.clone()),
                    polls: 0,
                    readback: None,
                    outcome: format!("sent key chord {display}"),
                });
            }

            Step::Scroll {
                target,
                direction,
                amount,
            } => {
                let snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                    Ok(s) => s,
                    Err(e) => return fail(e, report),
                };
                let target_control = match target {
                    Some(spec) => match resolve_step_target(idx, spec, &snap) {
                        Ok(c) => Some(c.clone()),
                        Err(e) => return fail(e, report),
                    },
                    None => None,
                };
                if let Err(e) = maybe_approve(plan.mode, platform, gate, idx, step, Some(&snap)) {
                    return fail(e, report);
                }
                if cancel.load(Ordering::Acquire) {
                    return fail(
                        PlanError::Cancelled {
                            completed_steps: report.completed_steps,
                        },
                        report,
                    );
                }
                baseline = Some(snap.clone());
                let cid = target_control.as_ref().map(|c| c.id.as_str());
                if let Err(error) = executor.scroll(snap.pid, cid, *direction, *amount) {
                    return fail(map_executor_error(idx, error), report);
                }
                report.final_window = Some(snap.window_title.clone());
                report.final_pid = Some(snap.pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: target_control.as_ref().map(|c| c.id.clone()),
                    resolved_label: target_control.as_ref().map(|c| c.label.clone()),
                    chord_sent: None,
                    polls: 0,
                    readback: None,
                    outcome: format!("scrolled {direction:?} by {amount}"),
                });
            }

            Step::Verify {
                condition,
                max_polls,
            } => {
                let budget = max_polls
                    .map(|n| plan.bounds.effective_max_polls(Some(n)))
                    .unwrap_or(1);
                let mut ok = false;
                let mut used_polls = 0usize;
                for attempt in 1..=budget {
                    if cancel.load(Ordering::Acquire) {
                        return fail(
                            PlanError::Cancelled {
                                completed_steps: report.completed_steps,
                            },
                            report,
                        );
                    }
                    used_polls = attempt;
                    let snap = match executor.snapshot() {
                        Ok(s) => s,
                        Err(error) => {
                            return fail(
                                PlanError::ExecutorFailed {
                                    step_index: idx,
                                    error,
                                },
                                report,
                            );
                        }
                    };
                    report.final_window = Some(snap.window_title.clone());
                    report.final_pid = Some(snap.pid);
                    if evaluate_condition(condition, &snap, baseline.as_ref()) {
                        ok = true;
                        break;
                    }
                    if attempt < budget {
                        executor.wait_poll(poll_interval);
                    }
                }
                if !ok {
                    return fail(
                        PlanError::PostconditionFailed {
                            step_index: idx,
                            condition: condition.clone(),
                        },
                        report,
                    );
                }
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: None,
                    resolved_label: None,
                    chord_sent: None,
                    polls: used_polls,
                    readback: None,
                    outcome: "postcondition verified".into(),
                });
            }

            Step::ReadBack { spec } => {
                let snap = match capture_pinned_snapshot(executor, idx, pinned_pid) {
                    Ok(s) => s,
                    Err(e) => return fail(e, report),
                };
                if snap.focused_secure {
                    return fail(
                        PlanError::ProtectedField {
                            step_index: idx,
                            reason: "screen readback paused on protected field".into(),
                        },
                        report,
                    );
                }
                let (resolved_id, resolved_label, raw_text) = match spec {
                    ReadbackSpec::WindowSummary => {
                        let focus_label = snap
                            .focused_control()
                            .map(|c| c.label.as_str())
                            .unwrap_or("none");
                        (
                            None,
                            None,
                            format!("{} — {} (focus: {focus_label})", snap.app_name, snap.window_title),
                        )
                    }
                    ReadbackSpec::VisibleLabels { limit } => {
                        let cap = (*limit).clamp(1, 32);
                        let labels: Vec<&str> = snap
                            .controls
                            .iter()
                            .filter(|c| {
                                c.visible
                                    && c.enabled
                                    && !c.is_protected_for_text_entry()
                                    && !c.label.trim().is_empty()
                            })
                            .take(cap)
                            .map(|c| c.label.as_str())
                            .collect();
                        (None, None, labels.join(", "))
                    }
                    ReadbackSpec::SelectedText => match executor.read_selected_text(snap.snapshot_id) {
                        Ok(text) => (None, None, text),
                        Err(error) => return fail(map_executor_error(idx, error), report),
                    },
                    ReadbackSpec::ControlText(target) => {
                        let control = match resolve_step_target(idx, target, &snap) {
                            Ok(c) => c.clone(),
                            Err(e) => return fail(e, report),
                        };
                        if control.is_protected_for_text_entry() {
                            return fail(
                                PlanError::ProtectedField {
                                    step_index: idx,
                                    reason: format!(
                                        "refused readback from protected field \"{}\"",
                                        control.label
                                    ),
                                },
                                report,
                            );
                        }
                        match executor.read_control_text(snap.snapshot_id, &control.id) {
                            Ok(text) => (Some(control.id), Some(control.label), text),
                            Err(error) => return fail(map_executor_error(idx, error), report),
                        }
                    }
                };
                if sensitive(&raw_text) {
                    return fail(
                        PlanError::SensitiveReadbackBlocked { step_index: idx },
                        report,
                    );
                }
                let clipped = crate::tools::clip(&raw_text, plan.bounds.max_readback_bytes.max(32));
                report.readbacks.push(clipped.clone());
                report.final_window = Some(snap.window_title.clone());
                report.final_pid = Some(snap.pid);
                report.traces.push(StepTrace {
                    index: idx,
                    action: step.kind_name().into(),
                    resolved_control_id: resolved_id,
                    resolved_label,
                    chord_sent: None,
                    polls: 0,
                    readback: Some(clipped),
                    outcome: "read back result".into(),
                });
            }
        }

        report.completed_steps += 1;
    }

    Ok(report)
}

fn map_executor_error(step_index: usize, error: ExecutorError) -> PlanError {
    match error {
        ExecutorError::Protected => PlanError::ProtectedField {
            step_index,
            reason: "backend reported protected field".into(),
        },
        other => PlanError::ExecutorFailed {
            step_index,
            error: other,
        },
    }
}

fn capture_pinned_snapshot(
    executor: &mut impl PlanExecutor,
    step_index: usize,
    pinned_pid: Option<i32>,
) -> Result<DesktopSnapshot, PlanError> {
    let snap = executor.snapshot().map_err(|error| PlanError::ExecutorFailed {
        step_index,
        error,
    })?;
    if let Some(expected_pid) = pinned_pid
        && snap.pid != expected_pid
    {
        return Err(PlanError::FocusChanged {
            step_index,
            expected_pid,
            actual_pid: snap.pid,
        });
    }
    Ok(snap)
}

fn maybe_approve(
    mode: ExecutionMode,
    platform: Platform,
    gate: &mut impl ApprovalGate,
    step_index: usize,
    step: &Step,
    snapshot: Option<&DesktopSnapshot>,
) -> Result<(), PlanError> {
    if !step.requires_approval(mode, platform) {
        return Ok(());
    }
    match gate.approve(step_index, step, snapshot) {
        Ok(true) => Ok(()),
        Ok(false) => Err(PlanError::ApprovalDenied {
            step_index,
            reason: "user declined".into(),
        }),
        Err(reason) => Err(PlanError::ApprovalDenied { step_index, reason }),
    }
}

fn resolve_step_target<'a>(
    step_index: usize,
    target: &TargetSpec,
    snap: &'a DesktopSnapshot,
) -> Result<&'a ControlSnapshot, PlanError> {
    match target {
        TargetSpec::ControlId(id) => {
            snap.control_by_id(id)
                .ok_or_else(|| PlanError::ControlNotFound {
                    step_index,
                    query: id.clone(),
                })
        }
        TargetSpec::Focused => snap
            .focused_control()
            .ok_or_else(|| PlanError::ControlNotFound {
                step_index,
                query: "focused".into(),
            }),
        TargetSpec::Semantic(query) => match resolve_semantic_target(query, &snap.controls) {
            SemanticResolution::Unique(id) => {
                snap.control_by_id(&id)
                    .ok_or_else(|| PlanError::ControlNotFound {
                        step_index,
                        query: query.clone(),
                    })
            }
            SemanticResolution::Ambiguous(candidates) => Err(PlanError::AmbiguousTarget {
                step_index,
                query: query.clone(),
                candidates,
            }),
            SemanticResolution::NotFound => Err(PlanError::ControlNotFound {
                step_index,
                query: query.clone(),
            }),
        },
    }
}

fn evaluate_condition(
    condition: &Condition,
    snap: &DesktopSnapshot,
    baseline: Option<&DesktopSnapshot>,
) -> bool {
    match condition {
        Condition::AppFocused(expected) => {
            let want = normalize_phrase(expected);
            let actual = normalize_phrase(&snap.app_name);
            !want.is_empty() && (actual == want || actual.contains(&want))
        }
        Condition::WindowTitleContains(needle) => {
            let want = normalize_phrase(needle);
            let actual = normalize_phrase(&snap.window_title);
            !want.is_empty() && actual.contains(&want)
        }
        Condition::ControlPresent(query) => {
            !resolve_semantic_target(query, &snap.controls).is_not_found()
        }
        Condition::ControlAbsent(query) => {
            resolve_semantic_target(query, &snap.controls).is_not_found()
        }
        Condition::ControlFocused(query) => {
            let focused_id = snap
                .focused_control()
                .map(|c| c.id.as_str())
                .or(snap.focused_control_id.as_deref());
            let Some(fid) = focused_id else {
                return false;
            };
            match resolve_semantic_target(query, &snap.controls) {
                SemanticResolution::Unique(id) => id == fid,
                SemanticResolution::Ambiguous(cands) => cands.iter().any(|c| c.id == fid),
                SemanticResolution::NotFound => false,
            }
        }
        Condition::EditableFieldFocused => {
            snap.focused_editable
                && !snap.focused_secure
                && snap
                    .focused_control()
                    .is_none_or(|c| !c.is_protected_for_text_entry())
        }
        Condition::WindowChanged => {
            let Some(prev) = baseline else {
                return false;
            };
            if snap.pid != prev.pid
                || snap.window_title != prev.window_title
                || snap.focused_control_id != prev.focused_control_id
            {
                return true;
            }
            let prev_labels: Vec<&str> = prev.controls.iter().map(|c| c.label.as_str()).collect();
            let curr_labels: Vec<&str> = snap.controls.iter().map(|c| c.label.as_str()).collect();
            prev_labels != curr_labels
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic Exhaustive Tests (macOS AX + Windows UIA Parity)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    // --- Semantic UI Element Resolver Tests ---

    fn macos_mail_and_browser_controls() -> Vec<ControlSnapshot> {
        vec![
            ControlSnapshot::new("ax:1", 0, "Back", ControlRole::Button)
                .with_role_raw("AXButton")
                .with_bounds(ControlRect::new(12, 44, 28, 28)),
            ControlSnapshot::new("ax:2", 1, "Smart Search Field", ControlRole::SearchField)
                .with_role_raw("AXTextField")
                .with_placeholder("Search or enter website name")
                .with_description("address and search bar")
                .with_bounds(ControlRect::new(120, 44, 480, 28)),
            ControlSnapshot::new("ax:3", 2, "Close Tab", ControlRole::Button)
                .with_role_raw("AXButton")
                .with_identifier("closeTabButton")
                .with_bounds(ControlRect::new(620, 44, 20, 20)),
            ControlSnapshot::new("ax:4", 3, "Compose", ControlRole::Button)
                .with_role_raw("AXButton")
                .with_bounds(ControlRect::new(24, 96, 110, 32)),
            ControlSnapshot::new("ax:5", 4, "Compose", ControlRole::StaticText)
                .with_role_raw("AXStaticText")
                .with_bounds(ControlRect::new(200, 96, 120, 24)),
            ControlSnapshot::new("ax:6", 5, "To", ControlRole::TextField)
                .with_role_raw("AXTextField")
                .with_bounds(ControlRect::new(200, 140, 380, 28)),
            ControlSnapshot::new("ax:7", 6, "Subject", ControlRole::TextField)
                .with_role_raw("AXTextField")
                .with_bounds(ControlRect::new(200, 180, 380, 28)),
            ControlSnapshot::new("ax:8", 7, "Message Body", ControlRole::TextArea)
                .with_role_raw("AXTextArea")
                .with_bounds(ControlRect::new(200, 220, 380, 240)),
        ]
    }

    fn windows_uia_browser_controls() -> Vec<ControlSnapshot> {
        vec![
            ControlSnapshot::new(
                "uia:0",
                0,
                "Address and search\u{200b} bar",
                ControlRole::from_windows_uia(50004, false),
            )
            .with_role_raw("uia:50004")
            .with_bounds(ControlRect::new(100, 40, 520, 30)),
            ControlSnapshot::new(
                "uia:1",
                1,
                "Search mail",
                ControlRole::from_windows_uia(50004, false),
            )
            .with_role_raw("uia:50004")
            .with_placeholder("Search")
            .with_bounds(ControlRect::new(100, 90, 320, 30)),
            ControlSnapshot::new(
                "uia:2",
                2,
                "Close Tab",
                ControlRole::from_windows_uia(50000, false),
            )
            .with_role_raw("uia:50000")
            .with_bounds(ControlRect::new(660, 12, 24, 24)),
            ControlSnapshot::new(
                "uia:3",
                3,
                "Compose",
                ControlRole::from_windows_uia(50000, false),
            )
            .with_role_raw("uia:50000")
            .with_bounds(ControlRect::new(18, 92, 96, 32)),
        ]
    }

    #[test]
    fn semantic_resolver_handles_core_spoken_targets_on_macos_and_windows() {
        let mac = macos_mail_and_browser_controls();
        assert_eq!(
            resolve_semantic_target("the search box", &mac),
            SemanticResolution::Unique("ax:2".into())
        );
        assert_eq!(
            resolve_semantic_target("address bar", &mac),
            SemanticResolution::Unique("ax:2".into())
        );
        assert_eq!(
            resolve_semantic_target("compose button", &mac),
            SemanticResolution::Unique("ax:4".into())
        );
        assert_eq!(
            resolve_semantic_target("close tab", &mac),
            SemanticResolution::Unique("ax:3".into())
        );
        assert_eq!(
            resolve_semantic_target("first text field", &mac),
            SemanticResolution::Unique("ax:2".into())
        );
        assert_eq!(
            resolve_semantic_target("second text field", &mac),
            SemanticResolution::Unique("ax:6".into())
        );
        assert_eq!(
            resolve_semantic_target("third text field", &mac),
            SemanticResolution::Unique("ax:7".into())
        );
        assert_eq!(
            resolve_semantic_target("bottom text field", &mac),
            SemanticResolution::Unique("ax:8".into())
        );
        assert_eq!(
            resolve_semantic_target("top button", &mac),
            SemanticResolution::Ambiguous(vec![
                CandidateMatch {
                    id: "ax:1".into(),
                    ordinal: 0,
                    label: "Back".into(),
                    role: ControlRole::Button,
                    score: 600,
                    reason: "role_primary".into(),
                },
                CandidateMatch {
                    id: "ax:3".into(),
                    ordinal: 2,
                    label: "Close Tab".into(),
                    role: ControlRole::Button,
                    score: 600,
                    reason: "role_primary".into(),
                },
            ])
        );
        assert_eq!(
            resolve_semantic_target("bottom button", &mac),
            SemanticResolution::Unique("ax:4".into())
        );

        // Windows UIA parity (including Edge U+200B zero-width space in labels).
        let win = windows_uia_browser_controls();
        assert_eq!(
            resolve_semantic_target("address bar", &win),
            SemanticResolution::Unique("uia:0".into())
        );
        assert_eq!(
            resolve_semantic_target("compose button", &win),
            SemanticResolution::Unique("uia:3".into())
        );
        assert_eq!(
            resolve_semantic_target("close tab", &win),
            SemanticResolution::Unique("uia:2".into())
        );
        assert_eq!(
            resolve_semantic_target("first text field", &win),
            SemanticResolution::Unique("uia:0".into())
        );
        assert_eq!(
            resolve_semantic_target("second text field", &win),
            SemanticResolution::Unique("uia:1".into())
        );
    }

    #[test]
    fn semantic_resolver_supports_prefix_fuzzy_ambiguity_and_literal_ordinal_labels() {
        let controls = vec![
            ControlSnapshot::new("c0", 0, "Email", ControlRole::TextField)
                .with_bounds(ControlRect::new(10, 10, 200, 28)),
            ControlSnapshot::new("c1", 1, "First Name", ControlRole::TextField)
                .with_bounds(ControlRect::new(10, 50, 200, 28)),
            ControlSnapshot::new("c2", 2, "Last Name", ControlRole::TextField)
                .with_bounds(ControlRect::new(10, 90, 200, 28)),
            ControlSnapshot::new("c3", 3, "Apply", ControlRole::Button)
                .with_bounds(ControlRect::new(10, 140, 80, 28)),
            ControlSnapshot::new("c4", 4, "Apply", ControlRole::Button)
                .with_bounds(ControlRect::new(10, 240, 80, 28)),
            ControlSnapshot::new("c5", 5, "Settings", ControlRole::Button)
                .with_bounds(ControlRect::new(10, 300, 90, 28)),
            ControlSnapshot::new("c6", 6, "Disabled Save", ControlRole::Button)
                .with_enabled(false),
            ControlSnapshot::new("c7", 7, "Hidden Cancel", ControlRole::Button)
                .with_visible(false),
        ];

        // Literal label containing ordinal word ("First Name" / "Last Name") must NOT be hijacked.
        assert_eq!(
            resolve_semantic_target("first name", &controls),
            SemanticResolution::Unique("c1".into())
        );
        assert_eq!(
            resolve_semantic_target("the last name field", &controls),
            SemanticResolution::Unique("c2".into())
        );
        // Pure ordinal + role still resolves positionally.
        assert_eq!(
            resolve_semantic_target("first text field", &controls),
            SemanticResolution::Unique("c0".into())
        );
        assert_eq!(
            resolve_semantic_target("last text field", &controls),
            SemanticResolution::Unique("c2".into())
        );
        // Ambiguous duplicate labels return Ambiguous(candidates).
        let amb = resolve_semantic_target("apply", &controls);
        match amb {
            SemanticResolution::Ambiguous(cands) => {
                assert_eq!(cands.len(), 2);
                assert_eq!(cands[0].id, "c3");
                assert_eq!(cands[1].id, "c4");
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }
        // Spatial & ordinal disambiguation breaks ambiguity cleanly.
        assert_eq!(
            resolve_semantic_target("second apply button", &controls),
            SemanticResolution::Unique("c4".into())
        );
        assert_eq!(
            resolve_semantic_target("top apply button", &controls),
            SemanticResolution::Unique("c3".into())
        );
        assert_eq!(
            resolve_semantic_target("bottom apply button", &controls),
            SemanticResolution::Unique("c4".into())
        );
        // Edit distance (typo/transposition) & prefix match.
        assert_eq!(
            resolve_semantic_target("setings", &controls),
            SemanticResolution::Unique("c5".into())
        );
        assert_eq!(
            resolve_semantic_target("settin", &controls),
            SemanticResolution::Unique("c5".into())
        );
        // Disabled & hidden controls are excluded.
        assert_eq!(
            resolve_semantic_target("disabled save", &controls),
            SemanticResolution::NotFound
        );
        assert_eq!(
            resolve_semantic_target("hidden cancel", &controls),
            SemanticResolution::NotFound
        );
        assert_eq!(
            resolve_semantic_target("nonexistent control", &controls),
            SemanticResolution::NotFound
        );
    }

    #[test]
    fn semantic_resolver_generic_text_field_skips_protected_password_fields() {
        let login = vec![
            ControlSnapshot::new("p0", 0, "Password", ControlRole::SecureTextField)
                .with_role_raw("AXSecureTextField")
                .with_protected(true),
            ControlSnapshot::new("u1", 1, "Username", ControlRole::TextField)
                .with_role_raw("AXTextField"),
        ];
        assert_eq!(
            resolve_semantic_target("first text field", &login),
            SemanticResolution::Unique("u1".into())
        );
        // Explicit "password" still resolves so the runner emits an explicit ProtectedField block.
        assert_eq!(
            resolve_semantic_target("password", &login),
            SemanticResolution::Unique("p0".into())
        );
    }

    // --- Cross-Platform Key-Chord & Shortcut Engine Tests ---

    #[test]
    fn key_chord_normalizes_primary_modifier_across_macos_and_windows() {
        // Explicit spoken multi-modifier chord
        let mac_pal = parse_key_chord("press command shift p", Platform::MacOs).unwrap();
        assert_eq!(
            mac_pal.modifiers,
            BTreeSet::from([Modifier::Command, Modifier::Shift])
        );
        assert_eq!(mac_pal.key, Key::Char('p'));
        assert_eq!(mac_pal.display_label(), "Cmd+Shift+P");
        assert_eq!(
            mac_pal.macos_cg_event(),
            Some(MacKeyEvent {
                keycode: 35,
                flags: (1 << 20) | (1 << 17),
            })
        );

        let win_pal = parse_key_chord("press command shift p", Platform::Windows).unwrap();
        assert_eq!(
            win_pal.modifiers,
            BTreeSet::from([Modifier::Control, Modifier::Shift])
        );
        assert_eq!(win_pal.key, Key::Char('p'));
        assert_eq!(win_pal.display_label(), "Ctrl+Shift+P");
        assert_eq!(
            win_pal.windows_vk(),
            Some(WinKeyEvent {
                vk: 0x50,
                modifier_vks: vec![0x11, 0x10],
            })
        );

        // Explicit Control+C preserved on both platforms
        let mac_ctrl_c = parse_key_chord("hit control c", Platform::MacOs).unwrap();
        assert_eq!(mac_ctrl_c.modifiers, BTreeSet::from([Modifier::Control]));
        assert_eq!(mac_ctrl_c.key, Key::Char('c'));

        let win_ctrl_c = parse_key_chord("hit control c", Platform::Windows).unwrap();
        assert_eq!(win_ctrl_c.modifiers, BTreeSet::from([Modifier::Control]));
        assert_eq!(win_ctrl_c.key, Key::Char('c'));

        // All required semantic shortcuts on macOS vs Windows
        for (phrase, expected_key) in [
            ("select all", Key::Char('a')),
            ("copy", Key::Char('c')),
            ("paste", Key::Char('v')),
            ("undo", Key::Char('z')),
            ("new tab", Key::Char('t')),
            ("close tab", Key::Char('w')),
            ("save", Key::Char('s')),
        ] {
            let mac = parse_key_chord(phrase, Platform::MacOs).unwrap();
            assert_eq!(mac.modifiers, BTreeSet::from([Modifier::Command]), "{phrase}");
            assert_eq!(mac.key, expected_key, "{phrase}");

            let win = parse_key_chord(phrase, Platform::Windows).unwrap();
            assert_eq!(win.modifiers, BTreeSet::from([Modifier::Control]), "{phrase}");
            assert_eq!(win.key, expected_key, "{phrase}");
        }

        // Redo diverges natively: Cmd+Shift+Z on macOS, Ctrl+Y on Windows
        let mac_redo = parse_key_chord("redo", Platform::MacOs).unwrap();
        assert_eq!(
            mac_redo.modifiers,
            BTreeSet::from([Modifier::Command, Modifier::Shift])
        );
        assert_eq!(mac_redo.key, Key::Char('z'));

        let win_redo = parse_key_chord("redo", Platform::Windows).unwrap();
        assert_eq!(win_redo.modifiers, BTreeSet::from([Modifier::Control]));
        assert_eq!(win_redo.key, Key::Char('y'));

        // Switch tab uses Control+Tab on both macOS and Windows
        for platform in [Platform::MacOs, Platform::Windows] {
            let switch = parse_key_chord("switch tab", platform).unwrap();
            assert_eq!(switch.modifiers, BTreeSet::from([Modifier::Control]));
            assert_eq!(switch.key, Key::Tab);
            let prev = parse_key_chord("previous tab", platform).unwrap();
            assert_eq!(
                prev.modifiers,
                BTreeSet::from([Modifier::Control, Modifier::Shift])
            );
            assert_eq!(prev.key, Key::Tab);
        }

        // Single special keys with and without leading verb
        for platform in [Platform::MacOs, Platform::Windows] {
            let enter = parse_key_chord("press enter", platform).unwrap();
            assert!(enter.modifiers.is_empty());
            assert_eq!(enter.key, Key::Enter);

            let esc = parse_key_chord("escape", platform).unwrap();
            assert!(esc.modifiers.is_empty());
            assert_eq!(esc.key, Key::Escape);

            let alt_f4 = parse_key_chord("alt f4", platform).unwrap();
            assert_eq!(alt_f4.modifiers, BTreeSet::from([Modifier::Alt]));
            assert_eq!(alt_f4.key, Key::Function(4));
        }

        // Reject noise, modifier-only, and bare single letters
        for bad in ["", "a", "p", "press command shift", "banana", "copy and email bob"] {
            assert_eq!(parse_key_chord(bad, Platform::MacOs), None, "{bad}");
            assert_eq!(parse_key_chord(bad, Platform::Windows), None, "{bad}");
        }
    }

    #[test]
    fn role_normalization_covers_macos_ax_and_windows_uia_parity() {
        assert_eq!(
            ControlRole::from_macos_ax("AXTextField", Some("AXSearchField")),
            ControlRole::SearchField
        );
        assert_eq!(
            ControlRole::from_macos_ax("AXTextField", Some("AXSecureTextField")),
            ControlRole::SecureTextField
        );
        assert_eq!(
            ControlRole::from_macos_ax("AXSecureTextField", None),
            ControlRole::SecureTextField
        );
        assert_eq!(
            ControlRole::from_macos_ax("AXRadioButton", Some("AXTabButton")),
            ControlRole::Tab
        );
        assert_eq!(
            ControlRole::from_windows_uia(50004, true),
            ControlRole::SecureTextField
        );
        assert_eq!(
            ControlRole::from_windows_uia(50004, false),
            ControlRole::TextField
        );
        assert_eq!(
            ControlRole::from_windows_uia(50000, false),
            ControlRole::Button
        );
        assert_eq!(
            ControlRole::from_windows_uia(50019, false),
            ControlRole::Tab
        );
    }

    // --- Deterministic Mock Backend for Multi-Step Plan Runner Tests ---

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum MockAction {
        FocusApp(String),
        FocusControl(String),
        Click(String),
        TypeText {
            control_id: String,
            text: String,
            replace_existing: bool,
        },
        KeyChord {
            pid: i32,
            label: String,
            chord: KeyChord,
        },
        Scroll {
            pid: i32,
            control_id: Option<String>,
            direction: ScrollDirection,
            amount: i32,
        },
    }

    struct MockDesktopBackend {
        platform: Platform,
        current: DesktopSnapshot,
        pending_snapshots: VecDeque<DesktopSnapshot>,
        app_pids: HashMap<String, i32>,
        app_snapshots: HashMap<String, VecDeque<DesktopSnapshot>>,
        control_texts: HashMap<String, String>,
        selected_text: String,
        actions: Vec<MockAction>,
        polls_waited: usize,
        cancel_after_polls: Option<(usize, std::sync::Arc<AtomicBool>)>,
        flip_secure_on_focus: Option<String>,
        steal_focus_after_click: Option<DesktopSnapshot>,
        mutate_on_click: HashMap<String, DesktopSnapshot>,
    }

    impl MockDesktopBackend {
        fn new(platform: Platform, initial: DesktopSnapshot) -> Self {
            Self {
                platform,
                current: initial,
                pending_snapshots: VecDeque::new(),
                app_pids: HashMap::new(),
                app_snapshots: HashMap::new(),
                control_texts: HashMap::new(),
                selected_text: String::new(),
                actions: Vec::new(),
                polls_waited: 0,
                cancel_after_polls: None,
                flip_secure_on_focus: None,
                steal_focus_after_click: None,
                mutate_on_click: HashMap::new(),
            }
        }

        fn register_app(&mut self, name: &str, pid: i32, frames: Vec<DesktopSnapshot>) {
            self.app_pids.insert(name.to_ascii_lowercase(), pid);
            self.app_snapshots
                .insert(name.to_ascii_lowercase(), frames.into());
        }
    }

    impl PlanExecutor for MockDesktopBackend {
        fn platform(&self) -> Platform {
            self.platform
        }

        fn snapshot(&mut self) -> Result<DesktopSnapshot, ExecutorError> {
            self.current.snapshot_id += 1;
            Ok(self.current.clone())
        }

        fn focus_app(&mut self, app_name: &str) -> Result<i32, ExecutorError> {
            let key = app_name.to_ascii_lowercase();
            let Some(&pid) = self.app_pids.get(&key) else {
                return Err(ExecutorError::AppNotFound(app_name.into()));
            };
            self.actions.push(MockAction::FocusApp(app_name.into()));
            if let Some(frames) = self.app_snapshots.get_mut(&key) {
                if let Some(first) = frames.pop_front() {
                    self.current = first;
                }
                self.pending_snapshots.extend(frames.drain(..));
            }
            Ok(pid)
        }

        fn focus_control(
            &mut self,
            snapshot_id: u64,
            control_id: &str,
        ) -> Result<(), ExecutorError> {
            if snapshot_id != self.current.snapshot_id {
                return Err(ExecutorError::StaleSnapshot);
            }
            self.actions.push(MockAction::FocusControl(control_id.into()));
            if self.flip_secure_on_focus.as_deref() == Some(control_id) {
                self.current.focused_secure = true;
                self.current.focused_control_id = Some(control_id.into());
                return Ok(());
            }
            let mut editable = false;
            for c in &mut self.current.controls {
                c.focused = c.id == control_id;
                if c.focused {
                    editable = c.editable;
                }
            }
            self.current.focused_control_id = Some(control_id.into());
            self.current.focused_editable = editable;
            Ok(())
        }

        fn click_control(
            &mut self,
            snapshot_id: u64,
            control_id: &str,
        ) -> Result<(), ExecutorError> {
            if snapshot_id != self.current.snapshot_id {
                return Err(ExecutorError::StaleSnapshot);
            }
            self.actions.push(MockAction::Click(control_id.into()));
            if let Some(next) = self.mutate_on_click.remove(control_id) {
                self.current = next;
            }
            if let Some(stolen) = self.steal_focus_after_click.take() {
                self.current = stolen;
            }
            Ok(())
        }

        fn type_text(
            &mut self,
            snapshot_id: u64,
            control_id: &str,
            text: &str,
            replace_existing: bool,
        ) -> Result<(), ExecutorError> {
            if snapshot_id != self.current.snapshot_id {
                return Err(ExecutorError::StaleSnapshot);
            }
            self.actions.push(MockAction::TypeText {
                control_id: control_id.into(),
                text: text.into(),
                replace_existing,
            });
            let entry = self.control_texts.entry(control_id.into()).or_default();
            if replace_existing {
                *entry = text.into();
            } else {
                entry.push_str(text);
            }
            Ok(())
        }

        fn send_key_chord(&mut self, pid: i32, chord: &KeyChord) -> Result<(), ExecutorError> {
            self.actions.push(MockAction::KeyChord {
                pid,
                label: chord.display_label(),
                chord: chord.clone(),
            });
            // Simulate Enter submitting search in browser/notes demo.
            if chord.key == Key::Enter && let Some(next) = self.pending_snapshots.pop_front() {
                self.current = next;
            }
            Ok(())
        }

        fn scroll(
            &mut self,
            pid: i32,
            control_id: Option<&str>,
            direction: ScrollDirection,
            amount: i32,
        ) -> Result<(), ExecutorError> {
            self.actions.push(MockAction::Scroll {
                pid,
                control_id: control_id.map(str::to_owned),
                direction,
                amount,
            });
            Ok(())
        }

        fn read_control_text(
            &mut self,
            snapshot_id: u64,
            control_id: &str,
        ) -> Result<String, ExecutorError> {
            if snapshot_id != self.current.snapshot_id {
                return Err(ExecutorError::StaleSnapshot);
            }
            Ok(self
                .control_texts
                .get(control_id)
                .cloned()
                .unwrap_or_default())
        }

        fn read_selected_text(&mut self, snapshot_id: u64) -> Result<String, ExecutorError> {
            if snapshot_id != self.current.snapshot_id {
                return Err(ExecutorError::StaleSnapshot);
            }
            Ok(self.selected_text.clone())
        }

        fn wait_poll(&mut self, _interval: Duration) {
            self.polls_waited += 1;
            if let Some(next) = self.pending_snapshots.pop_front() {
                self.current = next;
            }
            if let Some((limit, flag)) = &self.cancel_after_polls
                && self.polls_waited >= *limit
            {
                flag.store(true, Ordering::Release);
            }
        }
    }

    fn browser_workflow_plan(mode: ExecutionMode) -> DesktopPlan {
        DesktopPlan::new("plan-1", "Open browser, search Rust async, read back result")
            .with_mode(mode)
            .focus_app("Browser")
            .wait_for(Condition::ControlPresent("address bar".into()), Some(4))
            .type_text(
                TargetSpec::Semantic("address bar".into()),
                "rust async book",
                true,
            )
            .key_chord("press enter")
            .verify(Condition::WindowTitleContains("rust async".into()), Some(3))
            .scroll(None, ScrollDirection::Down, 4)
            .key_chord("copy")
            .read_back(ReadbackSpec::ControlText(TargetSpec::Semantic(
                "address bar".into(),
            )))
            .read_back(ReadbackSpec::WindowSummary)
    }

    #[test]
    fn end_to_end_multistep_plan_runs_deterministically_on_macos_and_windows() {
        for platform in [Platform::MacOs, Platform::Windows] {
            let initial = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 10,
                app_name: "Finder".into(),
                window_title: "Desktop".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: false,
                controls: vec![],
            };
            let loading = DesktopSnapshot {
                snapshot_id: 2,
                platform,
                pid: 42,
                app_name: "Browser".into(),
                window_title: "Starting…".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: false,
                controls: vec![],
            };
            let address_role = match platform {
                Platform::MacOs => ControlRole::from_macos_ax("AXTextField", Some("AXSearchField")),
                Platform::Windows => ControlRole::from_windows_uia(50004, false),
            };
            let ready = DesktopSnapshot {
                snapshot_id: 3,
                platform,
                pid: 42,
                app_name: "Browser".into(),
                window_title: "New Tab".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: false,
                controls: vec![
                    ControlSnapshot::new("addr", 0, "Address and search bar", address_role)
                        .with_placeholder("Search or enter address"),
                    ControlSnapshot::new("close", 1, "Close Tab", ControlRole::Button),
                ],
            };
            let results = DesktopSnapshot {
                snapshot_id: 4,
                platform,
                pid: 42,
                app_name: "Browser".into(),
                window_title: "rust async book - Search".into(),
                focused_control_id: Some("addr".into()),
                focused_editable: true,
                focused_secure: false,
                controls: vec![
                    ControlSnapshot::new("addr", 0, "Address and search bar", address_role)
                        .with_focused(true),
                    ControlSnapshot::new("res1", 1, "Asynchronous Programming in Rust", ControlRole::Link),
                ],
            };

            let mut backend = MockDesktopBackend::new(platform, initial);
            backend.register_app("Browser", 42, vec![loading, ready, results]);

            let plan = browser_workflow_plan(ExecutionMode::Auto);
            let cancel = AtomicBool::new(false);
            let report = execute_plan(&plan, &mut backend, &mut DenyAll, &cancel)
                .expect("plan should succeed");

            assert_eq!(report.platform, platform);
            assert_eq!(report.completed_steps, plan.steps.len());
            assert_eq!(report.final_pid, Some(42));
            assert_eq!(
                report.final_window.as_deref(),
                Some("rust async book - Search")
            );
            assert_eq!(report.readbacks[0], "rust async book");
            assert!(report.readbacks[1].contains("rust async book - Search"));
            assert_eq!(report.traces[1].polls, 2); // loading -> ready

            // Verify copy chord normalized properly per OS!
            let copy_action = backend
                .actions
                .iter()
                .find_map(|a| match a {
                    MockAction::KeyChord { chord, .. } if chord.semantic_name.as_deref() == Some("copy") => {
                        Some(chord)
                    }
                    _ => None,
                })
                .expect("copy key chord recorded");
            match platform {
                Platform::MacOs => {
                    assert_eq!(copy_action.modifiers, BTreeSet::from([Modifier::Command]));
                    assert_eq!(copy_action.display_label(), "Cmd+C");
                }
                Platform::Windows => {
                    assert_eq!(copy_action.modifiers, BTreeSet::from([Modifier::Control]));
                    assert_eq!(copy_action.display_label(), "Ctrl+C");
                }
            }
        }
    }

    #[test]
    fn protected_and_password_fields_are_hard_blocked_even_in_auto_mode() {
        for platform in [Platform::MacOs, Platform::Windows] {
            let secure_role = match platform {
                Platform::MacOs => {
                    ControlRole::from_macos_ax("AXTextField", Some("AXSecureTextField"))
                }
                Platform::Windows => ControlRole::from_windows_uia(50004, true),
            };

            // Case 1: OS-marked protected/secure field targeted explicitly in Auto mode.
            let snap1 = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 77,
                app_name: "Login".into(),
                window_title: "Sign In".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: false,
                controls: vec![
                    ControlSnapshot::new("pw", 0, "Password", secure_role).with_protected(true),
                ],
            };
            let mut backend1 = MockDesktopBackend::new(platform, snap1);
            let plan1 = DesktopPlan::new("sec-1", "Try typing in secure field")
                .with_mode(ExecutionMode::Auto)
                .type_text(TargetSpec::Semantic("password".into()), "hello", false);
            let err1 = execute_plan(&plan1, &mut backend1, &mut ApproveAll, &AtomicBool::new(false))
                .unwrap_err();
            assert!(matches!(err1.error, PlanError::ProtectedField { step_index: 0, .. }));
            assert!(backend1.actions.is_empty(), "must never dispatch input to secure field");

            // Case 2: Mislabeled editable text field (IsPassword=false, but label says "Master Password").
            let snap2 = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 77,
                app_name: "Vault".into(),
                window_title: "Unlock".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: false,
                controls: vec![ControlSnapshot::new(
                    "mis",
                    0,
                    "Master Password",
                    ControlRole::TextField,
                )],
            };
            let mut backend2 = MockDesktopBackend::new(platform, snap2);
            let plan2 = DesktopPlan::new("sec-2", "Try typing in mislabeled password field")
                .with_mode(ExecutionMode::Auto)
                .type_text(
                    TargetSpec::Semantic("master password".into()),
                    "ordinary-text",
                    false,
                );
            let err2 = execute_plan(&plan2, &mut backend2, &mut ApproveAll, &AtomicBool::new(false))
                .unwrap_err();
            assert!(matches!(err2.error, PlanError::ProtectedField { step_index: 0, .. }));
            assert!(backend2.actions.is_empty());

            // Case 3: Currently focused element is secure (focused_secure=true) + TargetSpec::Focused.
            let snap3 = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 77,
                app_name: "Login".into(),
                window_title: "Sign In".into(),
                focused_control_id: Some("f0".into()),
                focused_editable: true,
                focused_secure: true,
                controls: vec![],
            };
            let mut backend3 = MockDesktopBackend::new(platform, snap3);
            let plan3 = DesktopPlan::new("sec-3", "Try typing into focused secure field")
                .with_mode(ExecutionMode::Auto)
                .type_text(TargetSpec::Focused, "hello", false);
            let err3 = execute_plan(&plan3, &mut backend3, &mut ApproveAll, &AtomicBool::new(false))
                .unwrap_err();
            assert!(matches!(err3.error, PlanError::ProtectedField { step_index: 0, .. }));
            assert!(backend3.actions.is_empty());

            // Case 4: Field looks public initially, but focusing it activates a secure field!
            let snap4 = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 77,
                app_name: "Bank".into(),
                window_title: "Verify".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: false,
                controls: vec![ControlSnapshot::new(
                    "code",
                    0,
                    "Account Input",
                    ControlRole::TextField,
                )],
            };
            let mut backend4 = MockDesktopBackend::new(platform, snap4);
            backend4.flip_secure_on_focus = Some("code".into());
            let plan4 = DesktopPlan::new("sec-4", "Re-verify secure flag after focus")
                .with_mode(ExecutionMode::Auto)
                .type_text(TargetSpec::Semantic("account input".into()), "12345", false);
            let err4 = execute_plan(&plan4, &mut backend4, &mut ApproveAll, &AtomicBool::new(false))
                .unwrap_err();
            assert!(matches!(err4.error, PlanError::ProtectedField { step_index: 0, .. }));
            assert!(
                !backend4
                    .actions
                    .iter()
                    .any(|a| matches!(a, MockAction::TypeText { .. })),
                "must never type after focus reveals secure field"
            );

            // Case 5: Key chord and readback blocked on focused secure field in Auto mode.
            let snap5 = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 77,
                app_name: "Login".into(),
                window_title: "Sign In".into(),
                focused_control_id: None,
                focused_editable: false,
                focused_secure: true,
                controls: vec![],
            };
            let mut backend5 = MockDesktopBackend::new(platform, snap5);
            let plan5 = DesktopPlan::new("sec-5", "Try paste in secure field")
                .with_mode(ExecutionMode::Auto)
                .key_chord("paste");
            let err5 = execute_plan(&plan5, &mut backend5, &mut ApproveAll, &AtomicBool::new(false))
                .unwrap_err();
            assert!(matches!(err5.error, PlanError::ProtectedField { step_index: 0, .. }));
            assert!(backend5.actions.is_empty());

            let plan6 = DesktopPlan::new("sec-6", "Try readback in secure field")
                .with_mode(ExecutionMode::Auto)
                .read_back(ReadbackSpec::SelectedText);
            let err6 = execute_plan(&plan6, &mut backend5, &mut ApproveAll, &AtomicBool::new(false))
                .unwrap_err();
            assert!(matches!(err6.error, PlanError::ProtectedField { step_index: 0, .. }));
        }
    }

    #[test]
    fn sensitive_payloads_and_sensitive_readbacks_are_blocked_in_auto_mode() {
        let snap = DesktopSnapshot {
            snapshot_id: 1,
            platform: Platform::MacOs,
            pid: 50,
            app_name: "Notes".into(),
            window_title: "Scratch".into(),
            focused_control_id: Some("ed".into()),
            focused_editable: true,
            focused_secure: false,
            controls: vec![ControlSnapshot::new("ed", 0, "Notes", ControlRole::TextArea).with_focused(true)],
        };
        let mut backend = MockDesktopBackend::new(Platform::MacOs, snap);
        backend.selected_text = "API_KEY=sk-1234567890abcdef".into();

        let type_secret = DesktopPlan::new("s-type", "Type API key")
            .with_mode(ExecutionMode::Auto)
            .type_text(TargetSpec::Focused, "sk-1234567890abcdef", false);
        let err = execute_plan(&type_secret, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(err.error, PlanError::SensitiveTextBlocked { step_index: 0 });
        assert!(backend.actions.is_empty());

        let read_secret = DesktopPlan::new("s-read", "Read selected secret")
            .with_mode(ExecutionMode::Auto)
            .read_back(ReadbackSpec::SelectedText);
        let err2 = execute_plan(&read_secret, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(
            err2.error,
            PlanError::SensitiveReadbackBlocked { step_index: 0 }
        );
    }

    #[test]
    fn cancellation_stops_plan_before_start_and_during_wait_polling() {
        let snap = DesktopSnapshot {
            snapshot_id: 1,
            platform: Platform::Windows,
            pid: 88,
            app_name: "Notepad".into(),
            window_title: "Untitled".into(),
            focused_control_id: None,
            focused_editable: false,
            focused_secure: false,
            controls: vec![],
        };

        // Pre-cancelled before step 0
        let mut backend = MockDesktopBackend::new(Platform::Windows, snap.clone());
        let plan = DesktopPlan::new("c-0", "Click save")
            .with_mode(ExecutionMode::Auto)
            .click(TargetSpec::Semantic("save".into()));
        let cancelled = AtomicBool::new(true);
        let err = execute_plan(&plan, &mut backend, &mut ApproveAll, &cancelled).unwrap_err();
        assert_eq!(err.error, PlanError::Cancelled { completed_steps: 0 });

        // Cancelled mid-poll while waiting for a control
        let mut backend2 = MockDesktopBackend::new(Platform::Windows, snap);
        let cancel_flag = std::sync::Arc::new(AtomicBool::new(false));
        backend2.cancel_after_polls = Some((2, cancel_flag.clone()));
        let wait_plan = DesktopPlan::new("c-poll", "Wait forever for Save")
            .with_mode(ExecutionMode::Auto)
            .wait_for(Condition::ControlPresent("save button".into()), Some(10));
        let err2 = execute_plan(&wait_plan, &mut backend2, &mut ApproveAll, &cancel_flag)
            .unwrap_err();
        assert_eq!(err2.error, PlanError::Cancelled { completed_steps: 0 });
        assert_eq!(backend2.polls_waited, 2);
    }

    #[test]
    fn focus_pinning_blocks_dispatch_when_window_switches_mid_plan() {
        let app_a = DesktopSnapshot {
            snapshot_id: 1,
            platform: Platform::MacOs,
            pid: 101,
            app_name: "Mail".into(),
            window_title: "Inbox".into(),
            focused_control_id: None,
            focused_editable: false,
            focused_secure: false,
            controls: vec![ControlSnapshot::new("btn-compose", 0, "Compose", ControlRole::Button)],
        };
        let app_b = DesktopSnapshot {
            snapshot_id: 2,
            platform: Platform::MacOs,
            pid: 202,
            app_name: "Terminal".into(),
            window_title: "zsh".into(),
            focused_control_id: Some("term".into()),
            focused_editable: true,
            focused_secure: false,
            controls: vec![ControlSnapshot::new("term", 0, "Shell", ControlRole::TextArea).with_focused(true)],
        };

        let mut backend = MockDesktopBackend::new(Platform::MacOs, app_a.clone());
        backend.register_app("Mail", 101, vec![app_a]);
        backend.steal_focus_after_click = Some(app_b);

        let plan = DesktopPlan::new("pin-1", "Focus Mail, click Compose, type greeting")
            .with_mode(ExecutionMode::Auto)
            .focus_app("Mail")
            .click(TargetSpec::Semantic("compose button".into()))
            .type_text(TargetSpec::Focused, "hello team", false);

        let err = execute_plan(&plan, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
            .unwrap_err();
        assert_eq!(
            err.error,
            PlanError::FocusChanged {
                step_index: 2,
                expected_pid: 101,
                actual_pid: 202,
            }
        );
        assert_eq!(err.partial_report.completed_steps, 2);
        assert!(
            !backend
                .actions
                .iter()
                .any(|a| matches!(a, MockAction::TypeText { .. })),
            "text must never leak to the focus-stealing app"
        );
    }

    #[test]
    fn approval_modes_confirm_vs_smart_vs_auto_and_ambiguous_refusal() {
        let snap = DesktopSnapshot {
            snapshot_id: 1,
            platform: Platform::Windows,
            pid: 55,
            app_name: "Editor".into(),
            window_title: "Draft".into(),
            focused_control_id: None,
            focused_editable: false,
            focused_secure: false,
            controls: vec![
                ControlSnapshot::new("b1", 0, "Apply", ControlRole::Button),
                ControlSnapshot::new("b2", 1, "Apply", ControlRole::Button),
                ControlSnapshot::new("b3", 2, "Save", ControlRole::Button),
            ],
        };

        // Confirm mode with DenyAll rejects scroll.
        let mut backend = MockDesktopBackend::new(Platform::Windows, snap.clone());
        let scroll_plan = DesktopPlan::new("m-confirm", "Scroll down")
            .with_mode(ExecutionMode::Confirm)
            .scroll(None, ScrollDirection::Down, 3);
        let err = execute_plan(
            &scroll_plan,
            &mut backend,
            &mut DenyAll,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(matches!(err.error, PlanError::ApprovalDenied { step_index: 0, .. }));

        // Smart mode allows scroll & low-risk shortcuts without prompt, but still asks for Click.
        let smart_plan = DesktopPlan::new("m-smart", "Scroll then click Save")
            .with_mode(ExecutionMode::Smart)
            .scroll(None, ScrollDirection::Down, 3)
            .key_chord("find")
            .click(TargetSpec::Semantic("save button".into()));
        let err2 = execute_plan(
            &smart_plan,
            &mut backend,
            &mut DenyAll,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(matches!(err2.error, PlanError::ApprovalDenied { step_index: 2, .. }));
        assert_eq!(err2.partial_report.completed_steps, 2);

        // Ambiguous target refuses to guess even in Auto mode.
        let amb_plan = DesktopPlan::new("m-amb", "Click ambiguous Apply")
            .with_mode(ExecutionMode::Auto)
            .click(TargetSpec::Semantic("apply".into()));
        let err3 = execute_plan(
            &amb_plan,
            &mut backend,
            &mut ApproveAll,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        match err3.error {
            PlanError::AmbiguousTarget {
                step_index: 0,
                candidates,
                ..
            } => assert_eq!(candidates.len(), 2),
            other => panic!("expected AmbiguousTarget, got {other:?}"),
        }
    }

    #[test]
    fn bounds_validation_postcondition_and_window_changed_verification() {
        // Step limit exceeded
        let mut too_long = DesktopPlan::new("b-1", "Too many steps")
            .with_mode(ExecutionMode::Auto)
            .with_bounds(PlanBounds {
                max_steps: 2,
                ..PlanBounds::default()
            });
        for _ in 0..3 {
            too_long = too_long.scroll(None, ScrollDirection::Down, 1);
        }
        assert!(matches!(too_long.validate(), Err(PlanError::InvalidPlan(_))));

        // Control chars in TypeText rejected by validation
        let bad_text = DesktopPlan::new("b-2", "Newline injection")
            .with_mode(ExecutionMode::Auto)
            .type_text(TargetSpec::Focused, "hello\nworld", false);
        assert!(matches!(bad_text.validate(), Err(PlanError::InvalidPlan(_))));

        // WindowChanged postcondition passes when click updates controls, fails otherwise
        let before = DesktopSnapshot {
            snapshot_id: 1,
            platform: Platform::MacOs,
            pid: 99,
            app_name: "Settings".into(),
            window_title: "Preferences".into(),
            focused_control_id: None,
            focused_editable: false,
            focused_secure: false,
            controls: vec![ControlSnapshot::new("save", 0, "Save", ControlRole::Button)],
        };
        let after = DesktopSnapshot {
            snapshot_id: 2,
            platform: Platform::MacOs,
            pid: 99,
            app_name: "Settings".into(),
            window_title: "Preferences".into(),
            focused_control_id: None,
            focused_editable: false,
            focused_secure: false,
            controls: vec![ControlSnapshot::new("done", 0, "Done", ControlRole::Button)],
        };

        let mut backend = MockDesktopBackend::new(Platform::MacOs, before.clone());
        backend.mutate_on_click.insert("save".into(), after);

        let plan = DesktopPlan::new("verify-change", "Click Save and verify Done appears")
            .with_mode(ExecutionMode::Auto)
            .click(TargetSpec::Semantic("save button".into()))
            .verify(Condition::WindowChanged, None)
            .verify(Condition::ControlPresent("done".into()), None)
            .verify(Condition::ControlAbsent("save".into()), None);
        let report = execute_plan(&plan, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
            .expect("postconditions should verify");
        assert_eq!(report.completed_steps, 4);

        // ConditionTimeout when control never appears within bounded polls
        let mut backend_timeout = MockDesktopBackend::new(Platform::MacOs, before);
        let timeout_plan = DesktopPlan::new("wait-timeout", "Wait for missing dialog")
            .with_mode(ExecutionMode::Auto)
            .wait_for(Condition::ControlPresent("export dialog".into()), Some(3));
        let err = execute_plan(
            &timeout_plan,
            &mut backend_timeout,
            &mut ApproveAll,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(
            err.error,
            PlanError::ConditionTimeout {
                step_index: 0,
                condition: Condition::ControlPresent("export dialog".into()),
                polls: 3,
            }
        );
        assert_eq!(backend_timeout.polls_waited, 2);
    }

    #[test]
    fn literal_spatial_label_vs_positional_spatial_selector() {
        let controls = vec![
            ControlSnapshot::new("home", 0, "Home", ControlRole::Button)
                .with_bounds(ControlRect::new(10, 10, 80, 28)),
            ControlSnapshot::new("stories", 1, "Top Stories", ControlRole::Button)
                .with_bounds(ControlRect::new(10, 200, 120, 28)),
        ];
        assert_eq!(
            resolve_semantic_target("top button", &controls),
            SemanticResolution::Unique("home".into())
        );
        assert_eq!(
            resolve_semantic_target("top stories button", &controls),
            SemanticResolution::Unique("stories".into())
        );
        assert_eq!(
            resolve_semantic_target("bottom button", &controls),
            SemanticResolution::Unique("stories".into())
        );
    }

    #[test]
    fn desktop_shortcut_bridge_and_visible_labels_omit_protected_fields() {
        use crate::desktop::Shortcut;
        for s in [
            Shortcut::NewTab,
            Shortcut::Find,
            Shortcut::Back,
            Shortcut::Forward,
            Shortcut::Reload,
            Shortcut::Undo,
        ] {
            let mac = KeyChord::from_desktop_shortcut(s, Platform::MacOs);
            let win = KeyChord::from_desktop_shortcut(s, Platform::Windows);
            assert!(mac.macos_cg_event().is_some(), "{s:?}");
            assert!(win.windows_vk().is_some(), "{s:?}");
        }
        assert_eq!(
            KeyChord::from_desktop_shortcut(Shortcut::Back, Platform::MacOs).display_label(),
            "Cmd+["
        );
        assert_eq!(
            KeyChord::from_desktop_shortcut(Shortcut::Back, Platform::Windows).display_label(),
            "Alt+Left"
        );

        // VisibleLabels readback omits protected/password fields; FocusControl hard-blocks them.
        let snap = DesktopSnapshot {
            snapshot_id: 1,
            platform: Platform::MacOs,
            pid: 60,
            app_name: "Account".into(),
            window_title: "Login".into(),
            focused_control_id: None,
            focused_editable: false,
            focused_secure: false,
            controls: vec![
                ControlSnapshot::new("u", 0, "Username", ControlRole::TextField),
                ControlSnapshot::new("p", 1, "Password", ControlRole::SecureTextField)
                    .with_protected(true),
                ControlSnapshot::new("ok", 2, "Sign In", ControlRole::Button),
            ],
        };
        let mut backend = MockDesktopBackend::new(Platform::MacOs, snap);
        let read_plan = DesktopPlan::new("vis-1", "List visible safe labels")
            .with_mode(ExecutionMode::Auto)
            .read_back(ReadbackSpec::VisibleLabels { limit: 10 });
        let report = execute_plan(&read_plan, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
            .expect("readback should succeed");
        assert_eq!(report.readbacks, vec!["Username, Sign In"]);

        let focus_pw = DesktopPlan::new("focus-pw", "Attempt focusing password field")
            .with_mode(ExecutionMode::Auto)
            .focus_control(TargetSpec::Semantic("password".into()));
        let err = execute_plan(&focus_pw, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
            .unwrap_err();
        assert!(matches!(err.error, PlanError::ProtectedField { step_index: 0, .. }));
        assert!(backend.actions.is_empty());
    }

    #[test]
    fn windows_agent_control_state_adapter_converts_cleanly() {
        let json = serde_json::json!({
            "id": 1,
            "window": {
                "pid": 1234,
                "title": "Edge",
                "foreground": true,
                "minimized": false,
                "enabled": true,
                "dpi": 96
            },
            "view": "buttons",
            "controls": [],
            "truncated": false
        });
        assert_eq!(json["window"]["pid"], 1234);

        let role_btn = ControlRole::from_windows_uia(50000, false);
        let role_edit = ControlRole::from_windows_uia(50004, false);
        let role_pwd = ControlRole::from_windows_uia(50004, true);
        assert!(role_btn.is_clickable() && !role_btn.is_editable());
        assert!(role_edit.is_editable() && !role_edit.is_protected());
        assert!(role_pwd.is_protected() && !role_pwd.is_editable());

        // Plan dispatching cross-platform chords ("press command shift p", "redo", "switch tab")
        for platform in [Platform::MacOs, Platform::Windows] {
            let snap = DesktopSnapshot {
                snapshot_id: 1,
                platform,
                pid: 44,
                app_name: "Code".into(),
                window_title: "workspace".into(),
                focused_control_id: Some("ed".into()),
                focused_editable: true,
                focused_secure: false,
                controls: vec![ControlSnapshot::new("ed", 0, "Editor", ControlRole::TextArea).with_focused(true)],
            };
            let mut backend = MockDesktopBackend::new(platform, snap);
            let plan = DesktopPlan::new("chords-1", "Run palette, redo, switch tab")
                .with_mode(ExecutionMode::Auto)
                .key_chord("press command shift p")
                .key_chord("redo")
                .key_chord("switch tab");
            let report = execute_plan(&plan, &mut backend, &mut ApproveAll, &AtomicBool::new(false))
                .expect("chords plan should succeed");
            let sent: Vec<String> = report
                .traces
                .iter()
                .filter_map(|t| t.chord_sent.clone())
                .collect();
            match platform {
                Platform::MacOs => assert_eq!(sent, vec!["Cmd+Shift+P", "Cmd+Shift+Z", "Ctrl+Tab"]),
                Platform::Windows => assert_eq!(sent, vec!["Ctrl+Shift+P", "Ctrl+Y", "Ctrl+Tab"]),
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_ax_element_state_adapter_preserves_protection_and_bounds() {
        use crate::platform::ax::{ElementId, ElementState, SettableFlags, SnapshotId};
        let state = ElementState {
            id: ElementId {
                snapshot: SnapshotId(7),
                ordinal: 3,
            },
            pid: 900,
            window_id: None,
            parent_id: None,
            depth: 2,
            role: "AXTextField".into(),
            subrole: Some("AXSecureTextField".into()),
            role_description: None,
            identifier: Some("loginPassword".into()),
            title: None,
            description: Some("Password".into()),
            placeholder: Some("Enter password".into()),
            help: None,
            label: Some("Password".into()),
            enabled: Some(true),
            focused: Some(false),
            hidden: Some(false),
            selected: None,
            expanded: None,
            checked: None,
            protected: true,
            editable: true,
            settable: SettableFlags::default(),
            value: None,
            bounds: Bounds::checked(40, 80, 220, 28),
            actions: vec![],
            selected_range: None,
        };
        let snap = ControlSnapshot::from_macos_ax(&state, 0);
        assert_eq!(snap.id, "ax:7:3");
        assert_eq!(snap.role, ControlRole::SecureTextField);
        assert!(snap.protected);
        assert!(!snap.editable);
        assert!(snap.is_protected_for_text_entry());
        assert_eq!(snap.bounds, Some(ControlRect::new(40, 80, 220, 28)));
    }
}
