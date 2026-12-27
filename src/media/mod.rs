//! Audio and video: a common front over one playback and decoding backend per OS.

pub mod peaks;
#[cfg_attr(target_os = "macos", expect(dead_code, reason = "no playback on macOS yet"))]
pub mod player;
pub mod reader;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use self::macos as backend;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as backend;

pub use player::{Phase, Player, Status, Volume};

/// Why nothing plays on macOS; the preview shows it without calling the file unreadable.
pub const NOT_YET: &str = "Lecture pas encore disponible sur Mac";

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media").join(name)
}
