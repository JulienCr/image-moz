//! A detached viewer: one file of a gallery order frozen when the window was opened.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::Context;

use crate::library::{self, Entry};
use crate::preview::PreviewState;

/// How often the shown file is checked for a rewrite or a deletion.
const CHECK_EVERY: Duration = Duration::from_secs(1);

/// A file of the frozen order and its folder relative to the gallery root.
pub type ViewerFile = (PathBuf, String);

pub struct Viewer {
    files: Vec<ViewerFile>,
    pub preview: PreviewState,
    /// Metadata of the shown file as last seen; `None` while it is missing.
    pub entry: Option<Entry>,
    checked_at: Instant,
}

fn stamp(entry: Option<&Entry>) -> Option<(SystemTime, u64)> {
    entry.map(|e| (e.mtime, e.size))
}

impl Viewer {
    /// `None` when `index` is outside `files`.
    pub fn open(ctx: &Context, files: Vec<ViewerFile>, index: usize) -> Option<Self> {
        let (path, rel_dir) = files.get(index)?.clone();
        let entry = library::make_entry(&path, rel_dir);
        let preview = PreviewState::open(ctx, index, path, None);
        Some(Self { files, preview, entry, checked_at: Instant::now() })
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn name(&self) -> String {
        self.preview.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    }

    /// Moves to the next file in the direction of `delta` that still exists.
    pub fn step(&mut self, ctx: &Context, delta: isize) {
        let mut at = self.preview.index;
        while let Some(next) = at.checked_add_signed(delta.signum()).filter(|&i| i < self.files.len()) {
            if next == at {
                return;
            }
            at = next;
            let (path, rel_dir) = self.files[at].clone();
            if let Some(entry) = library::make_entry(&path, rel_dir) {
                self.entry = Some(entry);
                self.preview.show(ctx, at, path, None);
                return;
            }
        }
    }

    /// Reloads a rewritten file and flags a deleted one; polling also covers folders without notifications.
    pub fn refresh(&mut self, ctx: &Context) {
        ctx.request_repaint_after(CHECK_EVERY);
        if self.checked_at.elapsed() >= CHECK_EVERY {
            self.check(ctx);
        }
    }

    fn check(&mut self, ctx: &Context) {
        self.checked_at = Instant::now();
        let rel_dir = self.files[self.preview.index].1.clone();
        let current = library::make_entry(&self.preview.path, rel_dir);
        if stamp(current.as_ref()) == stamp(self.entry.as_ref()) {
            return;
        }
        match &current {
            Some(_) => self.preview.reload(ctx),
            None => self.preview.mark_deleted(),
        }
        self.entry = current;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer_of(dir: &std::path::Path, names: &[&str]) -> Viewer {
        let files = names
            .iter()
            .map(|n| {
                std::fs::write(dir.join(n), b"x").unwrap();
                (dir.join(n), String::new())
            })
            .collect();
        Viewer::open(&Context::default(), files, 0).unwrap()
    }

    #[test]
    fn stepping_skips_deleted_files_and_stops_at_the_ends() {
        let dir = tempfile::tempdir().unwrap();
        let mut viewer = viewer_of(dir.path(), &["a.png", "b.png", "c.png"]);
        std::fs::remove_file(dir.path().join("b.png")).unwrap();
        let ctx = Context::default();
        viewer.step(&ctx, 1);
        assert_eq!((viewer.preview.index, viewer.name()), (2, "c.png".to_owned()));
        viewer.step(&ctx, 1);
        assert_eq!(viewer.preview.index, 2);
        viewer.step(&ctx, -1);
        assert_eq!(viewer.preview.index, 0);
    }

    #[test]
    fn a_rewritten_media_is_reloaded_keeping_its_state_and_a_deleted_one_stops() {
        let dir = tempfile::tempdir().unwrap();
        let mut viewer = viewer_of(dir.path(), &["a.mp3"]);
        let ctx = Context::default();
        let loads = viewer.preview.loads();
        viewer.preview.pause();
        std::fs::write(dir.path().join("a.mp3"), b"rewritten").unwrap();
        viewer.check(&ctx);
        assert!(viewer.preview.loads() > loads, "the file was loaded again");
        assert_eq!(viewer.preview.is_playing(), Some(false), "paused stays paused");

        std::fs::remove_file(dir.path().join("a.mp3")).unwrap();
        viewer.check(&ctx);
        assert!(viewer.preview.deleted && !viewer.preview.has_player());
    }

    #[test]
    fn a_deleted_file_is_flagged_and_comes_back_when_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut viewer = viewer_of(dir.path(), &["a.png"]);
        let ctx = Context::default();
        std::fs::remove_file(dir.path().join("a.png")).unwrap();
        viewer.check(&ctx);
        assert!(viewer.preview.deleted && viewer.entry.is_none());
        std::fs::write(dir.path().join("a.png"), b"xy").unwrap();
        viewer.check(&ctx);
        assert!(!viewer.preview.deleted && viewer.entry.is_some());
    }
}
