//! Deterministic, in-memory fake browser and multi-app fixtures for
//! `burnos::orchestration::{BrowserAdapter, DesktopAppAdapter, Clock, EventSource}`.
//!
//! All synthetic labels, URL mappings, slot text values, document contents, and
//! virtual clipboard contents stay strictly inside fixture state and never enter
//! snapshots, observations, or replay traces.
#![forbid(unsafe_code)]

pub mod browser;
pub mod clock;
pub mod desktop;
pub mod presets;
pub mod world;

pub use browser::{
    BrowserClickEffect, BrowserElement, BrowserSessionConfig, BrowserTabConfig, PageDefinition,
};
pub use clock::{ClockError, DeterministicClock, DeterministicEventSource};
pub use desktop::{AppClickEffect, AppControl, AppKind, AppWindowConfig};
pub use world::{
    FaultEffect, FaultSurface, FaultTrigger, FixtureWorld, FocusTheftTiming, ReplaySummary,
    ReviewBinding, ScheduledEffect, TraceEntry,
};
