//! Thin operating system bindings. Application behavior and UI are shared.
pub(crate) mod applications;
pub mod audio;
pub mod build;
pub mod clipboard;
pub(crate) mod folders;
pub(crate) mod microphone;
pub(crate) mod process;

#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Click,
    OpenConversation,
    Double,
    Menu,
    Quit,
    Move([i32; 2]),
    Dismiss,
}
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::Window;
#[cfg(windows)]
mod win_access;
#[cfg(all(test, not(windows)))]
#[path = "win_access/policy.rs"]
mod win_access_policy;
#[cfg(any(windows, test))]
pub mod win_agent;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::Window;
#[cfg(target_os = "macos")]
pub mod ax;
pub fn desktop(testing: bool) -> crate::desktop::Desktop {
    use crate::desktop::{Desktop, Detached};
    #[cfg(target_os = "macos")]
    if !testing {
        return Desktop::new(ax::Native::default(), false).with_launcher(applications::run);
    }
    #[cfg(windows)]
    if !testing {
        return Desktop::new(win_access::Native::default(), false).with_launcher(applications::run);
    }
    Desktop::new(Detached, true)
}
