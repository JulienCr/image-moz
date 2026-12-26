//! Clipboard, drag out, shell and window helpers, one backend per OS.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;
