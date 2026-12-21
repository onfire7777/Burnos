#![forbid(unsafe_code)]

use super::error::AxStatus;

use crate::desktop::Button;
use std::{fmt::Debug, hash::Hash, time::Duration};

/// Monotonic clock seam for deterministic timeout tests (zero sleeping).
pub trait AxClock {
    fn now(&self) -> Duration;
}

/// Complete set of macOS AX attributes read or written by BurnOS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AxAttr {
    FocusedApplication,
    FocusedWindow,
    MainWindow,
    Windows,
    FocusedUiElement,
    Window,
    Parent,
    Children,
    VisibleChildren,
    Rows,
    Contents,
    Role,
    Subrole,
    RoleDescription,
    Identifier,
    Title,
    Description,
    PlaceholderValue,
    Help,
    Value,
    Enabled,
    Focused,
    Main,
    Minimized,
    Hidden,
    Selected,
    Expanded,
    ContainsProtectedContent,
    Position,
    Size,
    SelectedText,
    SelectedTextRange,
}

impl AxAttr {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FocusedApplication => "AXFocusedApplication",
            Self::FocusedWindow => "AXFocusedWindow",
            Self::MainWindow => "AXMainWindow",
            Self::Windows => "AXWindows",
            Self::FocusedUiElement => "AXFocusedUIElement",
            Self::Window => "AXWindow",
            Self::Parent => "AXParent",
            Self::Children => "AXChildren",
            Self::VisibleChildren => "AXVisibleChildren",
            Self::Rows => "AXRows",
            Self::Contents => "AXContents",
            Self::Role => "AXRole",
            Self::Subrole => "AXSubrole",
            Self::RoleDescription => "AXRoleDescription",
            Self::Identifier => "AXIdentifier",
            Self::Title => "AXTitle",
            Self::Description => "AXDescription",
            Self::PlaceholderValue => "AXPlaceholderValue",
            Self::Help => "AXHelp",
            Self::Value => "AXValue",
            Self::Enabled => "AXEnabled",
            Self::Focused => "AXFocused",
            Self::Main => "AXMain",
            Self::Minimized => "AXMinimized",
            Self::Hidden => "AXHidden",
            Self::Selected => "AXSelected",
            Self::Expanded => "AXExpanded",
            Self::ContainsProtectedContent => "AXContainsProtectedContent",
            Self::Position => "AXPosition",
            Self::Size => "AXSize",
            Self::SelectedText => "AXSelectedText",
            Self::SelectedTextRange => "AXSelectedTextRange",
        }
    }
}

/// Typed value returned across the AX FFI / mock boundary.
/// Raw unvalidated geometry/ranges are validated in safe Rust inside adapter.rs.
#[derive(Clone, Debug, PartialEq)]
pub enum AxAttrValue<E> {
    String(String),
    Bool(bool),
    Int(i64),
    Float(f64),
    Point { x: f64, y: f64 },
    Size { w: f64, h: f64 },
    RawRange { location: isize, length: isize },
    Element(E),
    Elements(Vec<E>),
    UnsupportedType,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AxWriteValue {
    Bool(bool),
    String(String),
}

pub type AxReadBatch<H> = Vec<(AxAttr, Result<AxAttrValue<H>, AxStatus>)>;

/// Native operations used by the macOS accessibility adapter.
/// LiveAxProvider implements this via raw macOS FFI; tests inject deterministic mocks.
pub trait AxProvider {
    type Element: Clone + Eq + Hash + Debug;

    fn is_trusted(&self) -> bool;
    fn own_pid(&self) -> i32;
    fn system_wide(&self) -> Result<Self::Element, AxStatus>;
    fn application(&self, pid: i32) -> Result<Self::Element, AxStatus>;
    fn pid(&self, element: &Self::Element) -> Result<i32, AxStatus>;
    fn set_messaging_timeout(
        &self,
        element: &Self::Element,
        timeout: Duration,
    ) -> Result<(), AxStatus>;

    fn copy_attribute(
        &self,
        element: &Self::Element,
        attr: AxAttr,
    ) -> Result<AxAttrValue<Self::Element>, AxStatus>;

    /// Batch read hook (AXUIElementCopyMultipleAttributeValues on LiveAxProvider).
    /// Default delegates to copy_attribute so mocks need not reimplement batching.
    fn copy_multiple_attributes(
        &self,
        element: &Self::Element,
        attrs: &[AxAttr],
    ) -> Result<AxReadBatch<Self::Element>, AxStatus> {
        Ok(attrs
            .iter()
            .copied()
            .map(|attr| (attr, self.copy_attribute(element, attr)))
            .collect())
    }

    fn is_attribute_settable(
        &self,
        element: &Self::Element,
        attr: AxAttr,
    ) -> Result<bool, AxStatus>;
    fn set_attribute(
        &self,
        element: &Self::Element,
        attr: AxAttr,
        value: AxWriteValue,
    ) -> Result<(), AxStatus>;
    fn copy_action_names(&self, element: &Self::Element) -> Result<Vec<String>, AxStatus>;
    fn perform_action(&self, element: &Self::Element, action: &str) -> Result<(), AxStatus>;
    fn element_at_position(
        &self,
        root: &Self::Element,
        x: f32,
        y: f32,
    ) -> Result<Self::Element, AxStatus>;

    fn is_known_browser(&self, _pid: i32) -> bool {
        false
    }
    fn post_scroll(&self, pid: i32, delta: i32) -> Result<(), AxStatus>;
    fn post_key(&self, pid: i32, key_code: u16, flags: u64) -> Result<(), AxStatus>;
    fn post_mouse_click(&self, pid: i32, x: i32, y: i32, button: Button) -> Result<(), AxStatus>;
}

#[derive(Debug)]
pub struct SystemClock(std::time::Instant);
impl Default for SystemClock {
    fn default() -> Self {
        Self(std::time::Instant::now())
    }
}
impl AxClock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}
