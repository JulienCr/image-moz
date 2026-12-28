//! Audio and video: a common front over one playback and decoding backend per OS.

pub mod peaks;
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

pub use player::{Failure, Phase, Player, Status, Volume};

/// To call as the app quits: ends the processes that read or convert media, for good.
pub fn stop_all() {
    backend::stop_all();
}

#[cfg(test)]
pub(crate) fn fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media").join(name)
}

/// Runs `f` on its own thread and fails the test instead of hanging with it.
#[cfg(test)]
pub(crate) fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(done) => done,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => backend::watch::stuck("media call still running after 30 s"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("media call panicked"),
    }
}
