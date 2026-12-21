#![forbid(unsafe_code)]

use super::types::{ElementId, WindowId};
use std::fmt;

/// Typed macOS AXError codes (ApplicationServices/HIServices/AXError.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AxStatus {
    Success,                           //  0
    Failure,                           // -25200
    IllegalArgument,                   // -25201
    InvalidUiElement,                  // -25202
    InvalidUiElementObserver,          // -25203
    CannotComplete,                    // -25204
    AttributeUnsupported,              // -25205
    ActionUnsupported,                 // -25206
    NotificationUnsupported,           // -25207
    NotImplemented,                    // -25208
    NotificationAlreadyRegistered,     // -25209
    NotificationNotRegistered,         // -25210
    ApiDisabled,                       // -25211
    NoValue,                           // -25212
    ParameterizedAttributeUnsupported, // -25213
    NotEnoughPrecision,                // -25214
    Other(i32),
}

impl AxStatus {
    pub fn from_raw(code: i32) -> Self {
        match code {
            0 => Self::Success,
            -25200 => Self::Failure,
            -25201 => Self::IllegalArgument,
            -25202 => Self::InvalidUiElement,
            -25203 => Self::InvalidUiElementObserver,
            -25204 => Self::CannotComplete,
            -25205 => Self::AttributeUnsupported,
            -25206 => Self::ActionUnsupported,
            -25207 => Self::NotificationUnsupported,
            -25208 => Self::NotImplemented,
            -25209 => Self::NotificationAlreadyRegistered,
            -25210 => Self::NotificationNotRegistered,
            -25211 => Self::ApiDisabled,
            -25212 => Self::NoValue,
            -25213 => Self::ParameterizedAttributeUnsupported,
            -25214 => Self::NotEnoughPrecision,
            v => Self::Other(v),
        }
    }
    pub fn raw(self) -> i32 {
        match self {
            Self::Success => 0,
            Self::Failure => -25200,
            Self::IllegalArgument => -25201,
            Self::InvalidUiElement => -25202,
            Self::InvalidUiElementObserver => -25203,
            Self::CannotComplete => -25204,
            Self::AttributeUnsupported => -25205,
            Self::ActionUnsupported => -25206,
            Self::NotificationUnsupported => -25207,
            Self::NotImplemented => -25208,
            Self::NotificationAlreadyRegistered => -25209,
            Self::NotificationNotRegistered => -25210,
            Self::ApiDisabled => -25211,
            Self::NoValue => -25212,
            Self::ParameterizedAttributeUnsupported => -25213,
            Self::NotEnoughPrecision => -25214,
            Self::Other(v) => v,
        }
    }

    /// True when the OS explicitly reports the attribute/value is absent
    /// (safe to cache as absent within a single read pass).
    pub fn is_permanent_read_miss(self) -> bool {
        matches!(
            self,
            Self::AttributeUnsupported | Self::NoValue | Self::NotImplemented
        )
    }

    /// True when a mutation return code proves the target did NOT execute the mutation.
    /// Failure (-25200) and CannotComplete (-25204) NEVER prove non-delivery!
    pub fn proves_not_delivered(self) -> bool {
        matches!(
            self,
            Self::ApiDisabled
                | Self::InvalidUiElement
                | Self::IllegalArgument
                | Self::AttributeUnsupported
                | Self::ActionUnsupported
                | Self::NotImplemented
                | Self::NoValue
        )
    }
}

/// Whether a mutating AX operation may have reached the target app.
/// Mirrors PLAN.md:22 ("Never replay a write after timeout") and
/// open-computer-use / agent-desktop delivery-certainty semantics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryDisposition {
    /// Proved not sent or rejected before execution; safe to re-observe and decide.
    NotDelivered,
    /// Sent and confirmed by OS + post-condition check (when applicable).
    Delivered,
    /// Sent to target app, but OS returned ambiguous error/timeout or read-back failed.
    /// Callers MUST re-observe state and MUST NOT auto-retry or fall back.
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AxError {
    /// AXIsProcessTrusted() == false or kAXErrorAPIDisabled (-25211).
    PermissionDenied { message: String },
    /// No non-BurnOS focused application or requested PID is invalid/self.
    NoFocusedApplication,
    /// No usable focused/target window exists (e.g., empty or all minimized/hidden).
    NoFocusedWindow,
    /// Requested WindowId does not exist in the current snapshot or disappeared.
    WindowNotFound { window_id: WindowId },
    /// Invalid target ID, cross-snapshot ID, self-PID, or kAXErrorIllegalArgument.
    InvalidTarget { reason: String },
    /// Element handle expired, kAXErrorInvalidUIElement (-25202), window/PID drift,
    /// or live ElementIdentity changed since observation.
    StaleElement {
        id: Option<ElementId>,
        reason: String,
    },
    /// Password/secure text field or AXContainsProtectedContent on node/ancestor/window.
    ProtectedContent { reason: String },
    /// Control has AXEnabled == Some(false).
    ElementDisabled { id: ElementId },
    /// Action not present in AXUIElementCopyActionNames or kAXErrorActionUnsupported / NotImplemented.
    UnsupportedAction {
        id: ElementId,
        action: String,
        available: Vec<String>,
    },
    /// Element is read-only, non-text, or required write attribute is not settable.
    NotEditable {
        id: Option<ElementId>,
        reason: String,
    },
    /// Disallowed control characters, empty text, length exceeded, or UTF-16 range overflow.
    InvalidTextInput { reason: String },
    /// Window or element focus request rejected or failed read-back verification.
    FocusFailed {
        reason: String,
        disposition: DeliveryDisposition,
    },
    /// Text write failed or post-write UTF-16 caret / read-back verification failed.
    TextEntryFailed {
        id: Option<ElementId>,
        reason: String,
        disposition: DeliveryDisposition,
    },
    /// Mutation returned kAXErrorFailure (-25200) or kAXErrorCannotComplete (-25204).
    /// NEVER auto-retry; caller must re-observe.
    DeliveryUncertain {
        operation: String,
        status: AxStatus,
        reason: String,
    },
    /// Bounded traversal or IPC deadline expired.
    Timeout { operation: String, elapsed_ms: u64 },
    /// Strict traversal exceeded max_nodes limit (used when TruncationPolicy::Error is set).
    TreeLimitExceeded { visited: usize, limit: usize },
    /// Circular AX parent/child reference detected.
    CycleDetected { depth: usize },
    /// Any other OS-level AX failure, preserving numeric status without leaking UI content.
    OsError { operation: String, status: AxStatus },
}

pub type AxResult<T> = std::result::Result<T, AxError>;

impl AxError {
    pub fn disposition(&self) -> DeliveryDisposition {
        match self {
            Self::FocusFailed { disposition, .. } | Self::TextEntryFailed { disposition, .. } => {
                *disposition
            }
            Self::DeliveryUncertain { .. } => DeliveryDisposition::Uncertain,
            _ => DeliveryDisposition::NotDelivered,
        }
    }

    /// Spoken-safe message suitable for BurnOS voice replies (never leaks private field values).
    pub fn user_message(&self) -> String {
        let message = match self {
            Self::PermissionDenied { .. } => {
                "macOS denied this copy of BurnOS. In Privacy & Security, open Accessibility. If BurnOS is already on, remove its old entry and add the current app. Then say check Accessibility."
            }
            Self::NoFocusedApplication => "Focus an application first.",
            Self::NoFocusedWindow | Self::WindowNotFound { .. } => "Select a window first.",
            Self::InvalidTarget { .. } => "Select a valid target in another app first.",
            Self::StaleElement { .. } => {
                "The control changed. Check the window and select it again."
            }
            Self::ProtectedContent { .. } => "Protected field or window. Screen reading is paused.",
            Self::ElementDisabled { .. } => "The control is disabled.",
            Self::UnsupportedAction { .. } => "The control doesn't support that action.",
            Self::NotEditable { .. } => "Select an editable field first.",
            Self::InvalidTextInput { .. } => "Use short text without control characters.",
            Self::FocusFailed { .. } => "I couldn't verify focus. Check the target before typing.",
            Self::TextEntryFailed { .. } => {
                "The app did not confirm insertion. Check the text before retrying."
            }
            Self::DeliveryUncertain { .. } => {
                "The app did not confirm the action. Check its state before retrying."
            }
            Self::Timeout { .. } => "This app took too long to answer. Try a smaller window.",
            Self::TreeLimitExceeded { .. } => "Too many controls. Narrow the view first.",
            Self::CycleDetected { .. } => "This app returned a circular list of controls.",
            Self::OsError { .. } => "The system couldn't read this control.",
        };
        message.into()
    }
    pub(super) fn stale() -> Self {
        Self::StaleElement {
            id: None,
            reason: "Snapshot identity changed".into(),
        }
    }
    pub(super) fn invalid() -> Self {
        Self::InvalidTarget {
            reason: "Invalid handle or process".into(),
        }
    }
    pub(super) fn protected() -> Self {
        Self::ProtectedContent {
            reason: "Protected content".into(),
        }
    }
    pub(super) fn read(operation: &str, status: AxStatus) -> Self {
        match status {
            AxStatus::ApiDisabled => Self::PermissionDenied {
                message: "Accessibility permission required".into(),
            },
            AxStatus::InvalidUiElement => Self::stale(),
            AxStatus::IllegalArgument => Self::invalid(),
            _ => Self::OsError {
                operation: operation.into(),
                status,
            },
        }
    }
}
impl fmt::Display for AxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.user_message())
    }
}
impl std::error::Error for AxError {}
