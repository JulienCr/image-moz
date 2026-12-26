//! Clipboard, drag out, shell and window helpers, one backend per OS.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

/// When a drag out ended, shared with whoever learns it, possibly after `drag_files` returned.
#[derive(Clone, Default)]
pub struct DragEnd(Arc<OnceLock<Instant>>);

impl DragEnd {
    /// Records the end; only the first call counts.
    pub fn finish(&self) {
        let _ = self.0.set(Instant::now());
    }

    /// `None` while the drag is still running.
    pub fn ended_at(&self) -> Option<Instant> {
        self.0.get().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::DragEnd;

    #[test]
    fn a_clone_sees_the_end_and_the_first_one_stays() {
        let end = DragEnd::default();
        let held = end.clone();
        assert_eq!(held.ended_at(), None);
        end.finish();
        let at = held.ended_at().expect("finished");
        held.finish();
        assert_eq!(end.ended_at(), Some(at));
    }
}
