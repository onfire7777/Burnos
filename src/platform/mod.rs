//! Thin operating system bindings. Application behavior and UI are shared.
pub mod audio;

#[derive(Clone, Copy, Debug)]
pub enum Gesture {
    Click,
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
mod windows;
#[cfg(windows)]
pub use windows::Window;
