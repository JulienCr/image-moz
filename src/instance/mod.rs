//! One running instance per user session, one backend per OS.

use std::path::PathBuf;

/// What a launch asks of the running instance: open this path, or (`None`) just come forward.
pub type Forwarded = Option<PathBuf>;

/// What a launch does once it knows who else is running.
pub enum Claim {
    /// Run: as the primary instance with a `Primary`, standalone without.
    Run(Option<Primary>),
    /// The running instance took the argument: exit.
    Handed,
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;
