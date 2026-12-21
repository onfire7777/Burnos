#![forbid(unsafe_code)]

use super::DeliveryDisposition;
use crate::desktop::Bounds;
use std::time::Duration;

/// Monotonic snapshot identifier preventing cross-observation handle reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SnapshotId(pub u64);

/// Opaque handle to an enumerated window, bound to one SnapshotId.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WindowId {
    pub snapshot: SnapshotId,
    pub ordinal: u32,
}

/// Opaque handle to an enumerated control/element, bound to one SnapshotId.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ElementId {
    pub snapshot: SnapshotId,
    pub ordinal: u32,
}

/// Checked non-negative UTF-16 range (mirrors macOS CFRange with overflow checks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextRange {
    pub location: usize,
    pub length: usize,
}

impl TextRange {
    pub fn checked(location: isize, length: isize) -> Option<Self> {
        let loc = usize::try_from(location).ok()?;
        let len = usize::try_from(length).ok()?;
        location.checked_add(length)?;
        Some(Self {
            location: loc,
            length: len,
        })
    }

    pub fn end_after(self, text: &str) -> Option<Self> {
        let range = super::selection::Selection {
            location: isize::try_from(self.location).ok()?,
            length: isize::try_from(self.length).ok()?,
        };
        let caret = range.end_after(text)?;
        Self::checked(caret.location, caret.length)
    }
}

/// Which application's windows to enumerate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowScope {
    /// Currently focused non-BurnOS application (AXFocusedApplication).
    FocusedApplication,
    /// Specific application PID (must be > 0 and != own_pid).
    ApplicationPid(i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: WindowId,
    pub pid: i32,
    pub role: String,            // "AXWindow" or "AXSheet"
    pub subrole: Option<String>, // e.g., "AXStandardWindow", "AXDialog", "AXSheet"
    pub title: String,           // "Protected window" when protected == true
    pub bounds: Option<Bounds>,
    pub focused: bool,
    pub main: bool,
    pub minimized: bool,
    pub hidden: bool,
    pub protected: bool,
}

/// Checkbox / radio / switch logical state parsed from numeric AXValue (0/1/2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckedState {
    Unchecked,
    Checked,
    Mixed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettableFlags {
    pub focused: bool,
    pub value: bool,
    pub selected_text: bool,
    pub selected_text_range: bool,
    pub main: bool,
    pub minimized: bool,
}

/// Privacy-bounded representation of a non-protected element's AXValue.
#[derive(Clone, Debug, PartialEq)]
pub enum AxValueSummary {
    Text(String),
    Bool(bool),
    Int(i64),
    Float(f64),
}

/// Controls whether inspection may read non-protected AXValue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadPolicy {
    /// Never requests AXValue or AXSelectedText (used for BurnOS voice field discovery).
    PublicMetadataOnly,
    /// Reads bounded AXValue on non-protected elements only; still strictly blocks protected fields.
    IncludePublicValue,
}

/// Live identity fingerprint verified before any mutation (adapted from open-computer-use
/// ElementIdentity.swift & BurnOS checked_control).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ElementIdentity {
    pub pid: i32,
    pub role: String,
    pub subrole: Option<String>,
    pub label: Option<String>,      // normalized preferred public label
    pub identifier: Option<String>, // AXIdentifier when present
}

/// Full inspected state of an AX element.
#[derive(Clone, Debug, PartialEq)]
pub struct ElementState {
    pub id: ElementId,
    pub pid: i32,
    pub window_id: Option<WindowId>,
    pub parent_id: Option<ElementId>,
    pub depth: usize,
    pub role: String,
    pub subrole: Option<String>,
    pub role_description: Option<String>,
    pub identifier: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub placeholder: Option<String>,
    pub help: Option<String>,
    pub label: Option<String>, // resolved public display label (never AXValue for editable fields!)
    pub enabled: Option<bool>,
    pub focused: Option<bool>,
    pub hidden: Option<bool>,
    pub selected: Option<bool>,
    pub expanded: Option<bool>,
    pub checked: Option<CheckedState>,
    pub protected: bool,
    pub editable: bool,
    pub settable: SettableFlags,
    pub value: Option<AxValueSummary>,
    pub bounds: Option<Bounds>,
    pub actions: Vec<String>,
    pub selected_range: Option<TextRange>,
}

/// Compact tree entry returned by control enumeration.
#[derive(Clone, Debug, PartialEq)]
pub struct ControlNode {
    pub state: ElementState,
    pub child_ids: Vec<ElementId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncationPolicy {
    /// Stop cleanly at limit and mark EnumerationResult.truncated = true.
    Truncate,
    /// Fail with AxError::TreeLimitExceeded / Timeout (used by strict voice Backend).
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruncationReason {
    MaxNodes,
    MaxDepth,
    Deadline,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnumerationResult<T> {
    pub snapshot: SnapshotId,
    pub items: Vec<T>,
    pub visited_nodes: usize,
    pub truncated: bool,
    pub truncation_reason: Option<TruncationReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxLimits {
    pub max_nodes: usize,             // Default: 256
    pub max_depth: usize,             // Default: 32
    pub deadline: Duration,           // Default: 280ms
    pub read_timeout: Duration,       // Default: 75ms
    pub mutation_timeout: Duration,   // Default: 500ms
    pub max_ancestor_hops: usize,     // Default: 32 (window membership & protection walk)
    pub max_focus_child_depth: usize, // Default: 4 (composite editor focus verification)
    pub truncation: TruncationPolicy, // Default: TruncationPolicy::Error
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AxAction {
    /// Choose the element's primary advertised action in order: AXPress, AXConfirm, AXPick.
    Default,
    /// Explicitly invoke a named AX action (e.g. "AXPress", "AXConfirm", "AXCancel", "AXShowMenu", "AXRaise").
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionOutcome {
    pub element_id: ElementId,
    pub action: String,
    pub disposition: DeliveryDisposition, // Always DeliveryDisposition::Delivered on Ok
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusOutcome {
    pub pid: i32,
    pub verified: bool,
    pub focused_role: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEntryMode {
    /// Replace current selection via AXSelectedText and verify post-write UTF-16 caret.
    /// Required by BurnOS desktop::Backend::dispatch(Command::Type).
    ReplaceSelection,
    /// Replace entire AXValue (when AXValue is settable) and verify literal UTF-16 read-back.
    /// Refused on protected fields; never used as an automatic fallback from ReplaceSelection.
    ReplaceAll,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEntryOutcome {
    pub element_id: ElementId,
    pub mode: TextEntryMode,
    pub utf16_units_written: usize,
    pub caret_after: Option<TextRange>,
    pub verified: bool,
}

impl Default for AxLimits {
    fn default() -> Self {
        Self {
            max_nodes: 256,
            max_depth: 32,
            deadline: Duration::from_millis(280),
            read_timeout: Duration::from_millis(75),
            mutation_timeout: Duration::from_millis(500),
            max_ancestor_hops: 32,
            max_focus_child_depth: 4,
            truncation: TruncationPolicy::Error,
        }
    }
}
