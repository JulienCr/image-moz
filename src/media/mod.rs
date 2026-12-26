//! Audio and video: a common front over one playback and decoding backend per OS.

pub mod peaks;
pub mod player;
pub mod reader;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use self::windows as backend;

pub use player::{Phase, Player, Status, Volume};

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media").join(name)
}
