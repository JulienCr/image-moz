//! One open folder (`Tab`) and the tabs of one window (`WindowState`).

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender, TryRecvError};
use eframe::egui::{self, Context};

use crate::shortcuts;
use crate::config::{self, Config, FolderSettings, WindowSession};
use crate::formats::is_supported;
use crate::geometry;
use crate::ignored::Ignored;
use crate::layout::{self, Dir};
use crate::library::{self, Entry, FsChange, Library, SortOrder};
use crate::preview::{self, PreviewState};
use crate::scratchpads::Scanner;
use crate::selection::Selection;
use crate::ui::gallery::{Gallery, Thumbs};
use crate::viewer::ViewerFile;
use crate::watcher::FolderWatcher;

type ScanResult = io::Result<Vec<Entry>>;

/// Rest the watcher's rescans give the disk, as a multiple of what the last scan took.
const RESCAN_REST: u32 = 4;
const MIN_RESCAN_REST: Duration = Duration::from_secs(1);
const MAX_RESCAN_REST: Duration = Duration::from_secs(30);

/// How long after a scan that took `took` the next one the watcher asks for may start.
fn rescan_rest(took: Duration) -> Duration {
    (took * RESCAN_REST).clamp(MIN_RESCAN_REST, MAX_RESCAN_REST)
}

/// Delay before a first scan shows what it has found so far.
const FIRST_BATCH_AFTER: Duration = Duration::from_millis(100);

enum Scanned {
    /// Part of what a first scan has found.
    Found(Vec<Entry>),
    /// The end of a scan, with what `Found` has not carried.
    Done(ScanResult),
}

/// A running scan; dropping it stops the walk.
struct Scan {
    results: Receiver<Scanned>,
    started: Instant,
    stop: Arc<AtomicBool>,
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);

/// Stand-in root of the Scratchpads tab: it matches no real folder, so `find` can look it up like one.
pub const SCRATCHPADS_ROOT: &str = "<scratchpads>";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FolderIssue {
    Missing,
    Unreadable,
}

pub fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Whether this frame's input shows the user acting on their own. What the app consumes
/// before the gallery is drawn, such as the arrows, has to say so where it is handled.
fn stepped_in(ctx: &Context) -> bool {
    ctx.input(|i| {
        i.pointer.any_pressed()
            || i.events.iter().any(|e| match e {
                // Fingers merely laid on a trackpad send a wheel event that moves nothing.
                egui::Event::MouseWheel { delta, .. } => *delta != egui::Vec2::ZERO,
                // The copy shortcut arrives without a key event.
                egui::Event::Key { pressed: true, .. } | egui::Event::Copy => true,
                _ => false,
            })
    })
}

/// A scan or the watcher would list `path`, a file directly in an open folder.
fn can_be_listed(path: &Path) -> bool {
    is_supported(path) && path.is_file()
}

pub fn wake(ctx: &Context) -> Arc<dyn Fn() + Send + Sync> {
    let ctx = ctx.clone();
    Arc::new(move || ctx.request_repaint())
}

/// What a path from the command line, a drop or another instance asks to open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTarget {
    pub folder: PathBuf,
    /// An image file was given: its folder opens and this file gets selected.
    pub select: Option<PathBuf>,
}

impl OpenTarget {
    pub fn from_path(path: &Path) -> Option<Self> {
        if path.as_os_str().is_empty() {
            return None;
        }
        if path.is_file() {
            let folder = path.parent()?.to_path_buf();
            return Some(Self { folder, select: Some(path.to_path_buf()) });
        }
        Some(Self { folder: path.to_path_buf(), select: None })
    }
}

/// The tab to show after `closed` was removed, leaving `remaining` tabs.
pub fn active_after_close(active: usize, closed: usize, remaining: usize) -> usize {
    if remaining == 0 {
        return 0;
    }
    match closed.cmp(&active) {
        std::cmp::Ordering::Less => active - 1,
        std::cmp::Ordering::Equal => closed.min(remaining - 1),
        std::cmp::Ordering::Greater => active,
    }
}

/// Tabs to reopen from a stored window, and the index of the one to show among them.
pub fn restore_plan(stored: &WindowSession, exists: impl Fn(&Path) -> bool) -> (Vec<PathBuf>, usize) {
    let mut kept: Vec<PathBuf> = Vec::new();
    let mut active = 0;
    for (i, folder) in stored.tabs.iter().enumerate() {
        let key = config::folder_key(folder);
        if !exists(folder) || kept.iter().any(|k| config::folder_key(k) == key) {
            continue;
        }
        if i <= stored.active {
            active = kept.len();
        }
        kept.push(folder.clone());
    }
    (kept, active)
}

pub struct Tab {
    /// Stable across moves between windows, unlike its index.
    pub id: u64,
    pub root: PathBuf,
    /// What the library, watcher and scan were built with; changing it means `reopen`.
    pub recursive: bool,
    pub sort: SortOrder,
    /// Single ungrouped list in recursive mode; no effect otherwise.
    pub flat: bool,
    pub library: Library,
    pub gallery: Gallery,
    pub selection: Selection,
    pub hovered: Option<PathBuf>,
    pub scroll_to: Option<usize>,
    /// Order the selection positions refer to, with the gallery version it came from.
    pub order_snapshot: (u64, Vec<PathBuf>),
    pub preview: Option<PreviewState>,
    /// Modification time and size of the previewed file when it was loaded.
    preview_stamp: Option<(SystemTime, u64)>,
    pub folder_issue: Option<FolderIssue>,
    /// Images that arrived since the tab was last visible.
    pub unseen: usize,
    /// True for the tab its window shows.
    pub visible: bool,
    /// Set on the built-in Scratchpads tab, which has no library, watcher or folder scan.
    pub scratchpads: Option<Scanner>,
    /// Session name of a folder tab opened from a scratchpad; it replaces the folder name as the label.
    pub scratchpad_name: Option<String>,
    /// Image to select once the scan lists it.
    pending_select: Option<PathBuf>,
    /// Image selected that way, kept in view until the scan ends, and the order last scrolled to.
    revealing: Option<(PathBuf, u64)>,
    watcher: Option<FolderWatcher>,
    change_tx: Sender<FsChange>,
    changes: Receiver<FsChange>,
    scan: Option<Scan>,
    /// Folders a recursive scan does not enter and whose changes are dropped.
    ignored: Arc<Ignored>,
    scan_is_initial: bool,
    /// A scan of this library ended well: a later failure keeps what is listed.
    has_listing: bool,
    rescan_wanted: bool,
    /// The user asked for the wanted rescan, so it does not wait.
    rescan_asked: bool,
    /// Earliest start of a wanted rescan: folders that keep appearing must not chain them.
    rescan_not_before: Instant,
    /// Changes received while a scan runs; replayed on top of its result.
    deferred: Vec<FsChange>,
}

impl Tab {
    pub fn open(ctx: &Context, root: PathBuf, settings: FolderSettings, ignored: &[String]) -> Self {
        let mut tab = Self::blank(root, settings);
        tab.ignored = Arc::new(Ignored::new(ignored));
        tab.arm_watcher(ctx);
        tab.start_scan(ctx);
        tab
    }

    /// The built-in Scratchpads tab; its scans are driven by the app.
    pub fn open_scratchpads() -> Self {
        let mut tab = Self::blank(PathBuf::from(SCRATCHPADS_ROOT), FolderSettings::default());
        tab.scratchpads = Some(Scanner::default());
        tab
    }

    fn blank(root: PathBuf, settings: FolderSettings) -> Self {
        let (change_tx, changes) = crossbeam_channel::unbounded();
        Self {
            id: NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed),
            library: Library::new(root.clone(), settings.recursive),
            root,
            recursive: settings.recursive,
            sort: settings.sort,
            flat: settings.flat,
            gallery: Gallery::new(),
            selection: Selection::default(),
            hovered: None,
            scroll_to: None,
            order_snapshot: (0, Vec::new()),
            preview: None,
            preview_stamp: None,
            folder_issue: None,
            unseen: 0,
            visible: false,
            scratchpads: None,
            scratchpad_name: None,
            pending_select: None,
            revealing: None,
            watcher: None,
            change_tx,
            changes,
            scan: None,
            ignored: Arc::default(),
            scan_is_initial: true,
            has_listing: false,
            rescan_wanted: false,
            rescan_asked: false,
            rescan_not_before: Instant::now(),
            deferred: Vec::new(),
        }
    }

    /// Re-reads the folder from scratch with new settings: new library, watcher and scan.
    pub fn reopen(&mut self, ctx: &Context, thumbs: &mut Thumbs, settings: FolderSettings) {
        self.recursive = settings.recursive;
        self.sort = settings.sort;
        self.flat = settings.flat;
        self.library = Library::new(self.root.clone(), settings.recursive);
        self.selection.clear();
        self.order_snapshot.1.clear();
        self.preview = None;
        self.hovered = None;
        self.pending_select = None;
        self.revealing = None;
        self.deferred.clear();
        self.rescan_wanted = false;
        self.rescan_asked = false;
        self.folder_issue = None;
        self.gallery.reset(thumbs);
        let (tx, rx) = crossbeam_channel::unbounded();
        self.change_tx = tx;
        self.changes = rx;
        self.arm_watcher(ctx);
        self.scan_is_initial = true;
        self.has_listing = false;
        self.start_scan(ctx);
    }

    pub fn label(&self) -> String {
        if self.scratchpads.is_some() {
            return "Scratchpads".to_owned();
        }
        if let Some(name) = &self.scratchpad_name {
            return name.clone();
        }
        match self.root.file_name() {
            Some(name) => name.to_string_lossy().into_owned(),
            None => self.root.display().to_string(),
        }
    }

    /// Hover text of the tab: its folder's full path.
    pub fn tooltip(&self) -> String {
        if self.scratchpads.is_some() {
            return format!("Scratchpads de Claude Code ({})", shortcuts::SCRATCHPADS);
        }
        self.root.display().to_string()
    }

    /// The watcher is armed and its folder still there.
    pub fn is_live(&self) -> bool {
        self.watcher.is_some() && self.folder_issue.is_none()
    }

    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// F5: rescan, and give failed tiles another attempt.
    pub fn refresh(&mut self, thumbs: &mut Thumbs) {
        self.rescan_wanted = true;
        self.rescan_asked = true;
        self.gallery.retry_failed(thumbs, &mut self.library);
    }

    /// Selects `path` once the scan or the watcher lists it; ignored when neither can.
    /// A preview of another file is closed: the gallery, which selects, is not drawn under it.
    pub fn select_when_listed(&mut self, path: PathBuf) {
        let listed = self.library.get(&path).map(|e| &e.path);
        if listed.is_some() && listed == self.preview.as_ref().map(|p| &p.path) {
            self.drop_reveal();
            return;
        }
        let listed = listed.is_some();
        self.gallery.clear_filter();
        self.revealing = None;
        if listed || can_be_listed(&path) {
            self.preview = None;
        }
        if self.scan.is_some() || listed || self.awaits(&path) {
            self.pending_select = Some(path);
        }
    }

    /// Whether the watcher is still to list `path`; without one, nothing will.
    fn awaits(&self, path: &Path) -> bool {
        self.watcher.is_some() && can_be_listed(path)
    }

    /// (Re)starts the watcher; false when the OS refuses (e.g. the folder is gone).
    fn arm_watcher(&mut self, ctx: &Context) -> bool {
        self.watcher = None;
        let (ignored, tx) = (self.ignored.clone(), self.change_tx.clone());
        match FolderWatcher::start(&self.root, self.recursive, ignored, tx, wake(ctx)) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                true
            }
            Err(e) => {
                log::warn!("cannot watch {}: {e}", self.root.display());
                false
            }
        }
    }

    fn start_scan(&mut self, ctx: &Context) {
        let (tx, results) = crossbeam_channel::unbounded();
        let (folder, recursive, wake) = (self.root.clone(), self.recursive, wake(ctx));
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, ignored) = (stop.clone(), self.ignored.clone());
        // A rescan swaps the whole library at once; only a first scan has something to add to.
        let first_after = self.scan_is_initial.then_some(FIRST_BATCH_AFTER);
        std::thread::spawn(move || {
            let rest = library::scan_in_batches(&folder, recursive, &ignored, &stopped, first_after, |found| {
                let _ = tx.send(Scanned::Found(found));
                wake();
            });
            let _ = tx.send(Scanned::Done(rest));
            wake();
        });
        self.scan = Some(Scan { results, stop, started: Instant::now() });
    }

    /// Takes up a new ignore list: what it covers goes at once, what it no longer covers is read.
    pub fn set_ignored(&mut self, ctx: &Context, thumbs: &mut Thumbs, patterns: &[String]) {
        if self.ignored.source() == patterns {
            return;
        }
        let before = std::mem::replace(&mut self.ignored, Arc::new(Ignored::new(patterns)));
        if let Some(watcher) = &self.watcher {
            watcher.set_ignored(self.ignored.clone());
        }
        if !self.recursive || self.scratchpads.is_some() {
            return;
        }
        let (rules, root) = (self.ignored.clone(), self.root.clone());
        let mut verdicts: HashMap<String, bool> = HashMap::new();
        self.gallery.remove_where(thumbs, &mut self.library, |e| {
            *verdicts.entry(e.rel_dir.clone()).or_insert_with(|| rules.covers(&root, &e.rel_dir))
        });
        if !rules.has_all(&before) {
            // What comes back is not new, so it is read as a first scan reads; that drops nothing,
            // hence the rescan still owed when one was running.
            self.rescan_wanted |= self.scan.is_some() && !self.scan_is_initial;
            self.scan_is_initial = true;
            self.start_scan(ctx);
        } else if self.scan.is_some() {
            self.start_scan(ctx);
        }
    }

    fn note_arrivals(&mut self, count: usize) {
        if !self.visible {
            self.unseen += count;
        }
    }

    /// Ends a scan: a first one adds what is left, a rescan swaps the library for its result,
    /// keeping dims, failure and highlight of unchanged files.
    fn apply_scan(&mut self, ctx: &Context, thumbs: &mut Thumbs, result: ScanResult) {
        match result {
            Err(e) => {
                log::warn!("scan failed: {e}");
                let missing = e.kind() == io::ErrorKind::NotFound;
                if !self.has_listing || missing {
                    self.gallery.replace_entries(thumbs, &mut self.library, Vec::new());
                    self.folder_issue = Some(if missing { FolderIssue::Missing } else { FolderIssue::Unreadable });
                }
            }
            Ok(mut entries) => {
                // A watcher that never started, or died with its folder, is re-armed here.
                let needs_watcher = self.watcher.is_none() || self.folder_issue.is_some();
                self.folder_issue = None;
                self.has_listing = true;
                if self.scan_is_initial {
                    self.gallery.add_entries(thumbs, &mut self.library, entries);
                } else {
                    let now = Instant::now();
                    let mut arrived = 0;
                    for entry in &mut entries {
                        match self.library.get(&entry.path) {
                            Some(old) if old.mtime == entry.mtime && old.size == entry.size => {
                                entry.dims = old.dims;
                                entry.triangles = old.triangles;
                                entry.duration = old.duration;
                                entry.no_preview = old.no_preview;
                                entry.error = old.error;
                                entry.unavailable = old.unavailable.clone();
                                entry.arrived_at = old.arrived_at;
                            }
                            Some(_) => {}
                            None => {
                                entry.arrived_at = Some(now);
                                arrived += 1;
                            }
                        }
                    }
                    self.note_arrivals(arrived);
                    self.gallery.replace_entries(thumbs, &mut self.library, entries);
                }
                if needs_watcher && self.arm_watcher(ctx) {
                    // Changes between the scan and the arming were not watched.
                    self.rescan_wanted = true;
                }
            }
        }
        log::debug!("scan of {} applied: {} entries", self.root.display(), self.library.len());
        self.scan_is_initial = false;
        for change in std::mem::take(&mut self.deferred) {
            self.apply_change(thumbs, &change);
        }
        if self.pending_select.as_ref().is_some_and(|p| self.library.get(p).is_none() && !self.awaits(p)) {
            self.pending_select = None;
        }
    }

    fn apply_change(&mut self, thumbs: &mut Thumbs, change: &FsChange) {
        if let FsChange::Upsert(path) | FsChange::Remove(path) = change
            && self.library.rel_dir(path).is_some_and(|rel| self.ignored.covers(&self.root, &rel))
        {
            return;
        }
        log::debug!("fs change: {change:?}");
        let before = self.library.len();
        self.gallery.apply_change(thumbs, &mut self.library, change, Instant::now());
        let arrived = self.library.len().saturating_sub(before);
        self.note_arrivals(arrived);
    }

    /// Collects scan results and watcher events; at most one scan runs at a time.
    pub fn pump(&mut self, ctx: &Context, thumbs: &mut Thumbs) {
        if let Some(scanner) = &mut self.scratchpads {
            scanner.poll();
            return;
        }
        while let Some(scan) = &self.scan {
            match scan.results.try_recv() {
                Ok(Scanned::Found(entries)) => self.gallery.add_entries(thumbs, &mut self.library, entries),
                Ok(Scanned::Done(result)) => {
                    self.rescan_not_before = Instant::now() + rescan_rest(scan.started.elapsed());
                    self.scan = None;
                    self.apply_scan(ctx, thumbs, result);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    log::error!("scan thread died without a result");
                    self.scan = None;
                    // What it listed stays: the next scan must swap it, or deletions never show.
                    self.scan_is_initial = false;
                }
            }
        }
        let changes: Vec<FsChange> = self.changes.try_iter().collect();
        for change in changes {
            match change {
                FsChange::Rescan => {
                    self.rescan_wanted = true;
                    // The opened folder itself came or went: that cannot wait out a rest.
                    if !self.rescan_asked {
                        self.rescan_asked = self.root.is_dir() == (self.folder_issue == Some(FolderIssue::Missing));
                    }
                }
                change if self.scan.is_some() => self.deferred.push(change),
                change => self.apply_change(thumbs, &change),
            }
        }
        if self.rescan_wanted && self.scan.is_none() {
            let rest = self.rescan_not_before.saturating_duration_since(Instant::now());
            if rest.is_zero() || self.rescan_asked {
                self.rescan_wanted = false;
                self.rescan_asked = false;
                self.start_scan(ctx);
            } else {
                ctx.request_repaint_after(rest);
            }
        }
    }

    /// The file of tile `id`; `None` once it is gone, which a held back layout does not show yet.
    pub fn listed(&self, id: usize) -> Option<&PathBuf> {
        self.gallery.order().get(id).filter(|p| self.library.get(p).is_some())
    }

    /// What a viewer window steps through, frozen, and the place of tile `id` in it.
    pub fn viewer_files(&mut self, id: usize) -> Option<(Vec<ViewerFile>, usize)> {
        self.drop_reveal();
        let wanted = self.listed(id)?;
        let files: Vec<ViewerFile> = self
            .gallery
            .order()
            .iter()
            .filter_map(|path| Some((absolute(path), self.library.get(path)?.rel_dir.clone())))
            .collect();
        let at = absolute(wanted);
        let index = files.iter().position(|(path, _)| path.as_os_str() == at.as_os_str())?;
        Some((files, index))
    }

    /// The user acted: stop waiting for the asked file, or bringing it back into view.
    fn drop_reveal(&mut self) {
        (self.pending_select, self.revealing) = (None, None);
    }

    /// Tile id of `path` in the current gallery order.
    fn position_of(&self, path: &Path) -> Option<usize> {
        let listed = &self.library.get(path)?.path;
        self.gallery.order().iter().position(|p| p.as_os_str() == listed.as_os_str())
    }

    /// Call after the gallery was laid out: selects and scrolls to the awaited image.
    pub fn resolve_pending_select(&mut self, ctx: &Context) {
        // Whoever scrolls, clicks or types before the file is listed is no longer waiting for it.
        if stepped_in(ctx) {
            self.pending_select = None;
        }
        self.keep_revealed(ctx);
        let Some(path) = &self.pending_select else { return };
        match self.position_of(path) {
            Some(id) => {
                self.selection.click(id);
                self.scroll_to = Some(id);
                self.revealing = self.pending_select.take().map(|p| (p, self.gallery.order_version()));
                ctx.request_repaint();
            }
            // Listed but not laid out: its section is collapsed.
            None if !self.gallery.is_stale() && self.library.get(path).is_some() => self.pending_select = None,
            None => {}
        }
    }

    /// Scrolls back to the revealed image as results move it, until the scan ends or the user
    /// clicks, scrolls, types or moves the selection.
    fn keep_revealed(&mut self, ctx: &Context) {
        let Some((path, scrolled)) = &self.revealing else { return };
        let (id, version) = (self.position_of(path), self.gallery.order_version());
        let held = id.is_some() && self.selection.focus() == id && self.selection.len() == 1;
        if !held || stepped_in(ctx) {
            self.revealing = None;
        } else if version != *scrolled {
            self.scroll_to = id;
            self.revealing = self.revealing.take().map(|(p, _)| (p, version));
            ctx.request_repaint();
        } else if !self.is_scanning() && !self.gallery.is_stale() {
            self.revealing = None;
        }
    }

    pub fn focus_id(&self) -> Option<usize> {
        self.selection.focus().filter(|&i| i < self.gallery.order().len())
    }

    pub fn move_focus(&mut self, dir: Dir, extend: bool) {
        self.drop_reveal();
        let mut target = match self.focus_id() {
            Some(from) => layout::neighbor(self.gallery.layout(), from, dir),
            None => (0..self.gallery.order().len()).find(|&i| self.listed(i).is_some()),
        };
        // Past the places left empty by files deleted since the last layout.
        while let Some(empty) = target.filter(|&i| self.listed(i).is_none()) {
            target = layout::neighbor(self.gallery.layout(), empty, dir);
        }
        if let Some(target) = target {
            self.selection.move_to(target, extend);
            self.scroll_to = Some(target);
        }
    }

    /// Opens the preview on tile `id`, or retargets an open one.
    pub fn show_preview(&mut self, ctx: &Context, id: usize) {
        let Some(path) = self.listed(id).cloned() else { return };
        // Space, then whatever is done in the preview.
        self.drop_reveal();
        let hint = self
            .library
            .get(&path)
            .and_then(|e| e.dims)
            .map(|(w, h)| egui::vec2(w as f32, h as f32));
        self.preview_stamp = self.library.get(&path).map(|e| (e.mtime, e.size));
        match &mut self.preview {
            Some(preview) => preview.show(ctx, id, path, hint),
            None => self.preview = Some(PreviewState::open(ctx, id, path, hint)),
        }
        self.selection.move_to(id, false);
        self.scroll_to = Some(id);
    }

    pub fn open_preview(&mut self, ctx: &Context) {
        if let Some(id) = self.focus_id() {
            self.show_preview(ctx, id);
        }
    }

    pub fn step_preview(&mut self, ctx: &Context, delta: isize) {
        let Some(preview) = &self.preview else { return };
        if delta == 0 {
            return;
        }
        let mut at = preview.index;
        while let Some(next) = at.checked_add_signed(delta).filter(|&i| i < self.gallery.order().len()) {
            if self.listed(next).is_some() {
                self.show_preview(ctx, next);
                return;
            }
            at = next;
        }
    }

    /// Keeps the preview on its file when the gallery order changes underneath it.
    ///
    /// A rewritten video or sound is loaded again; a deleted file closes the preview.
    pub fn sync_preview(&mut self, ctx: &Context) {
        if !self.reload_rewritten_preview(ctx) {
            return;
        }
        let Some(preview) = &mut self.preview else { return };
        let order = self.gallery.order();
        if order.get(preview.index) == Some(&preview.path) {
            return;
        }
        match order.iter().position(|p| *p == preview.path) {
            Some(i) => preview.index = i,
            None => self.preview = None,
        }
    }

    /// Reloads a rewritten video or sound; false once the preview is closed because its file is gone.
    fn reload_rewritten_preview(&mut self, ctx: &Context) -> bool {
        let Some(preview) = &mut self.preview else { return false };
        let Some(entry) = self.library.get(&preview.path) else {
            self.preview = None;
            return false;
        };
        let stamp = Some((entry.mtime, entry.size));
        if stamp != self.preview_stamp {
            self.preview_stamp = stamp;
            if preview::is_media(&preview.path) {
                preview.reload(ctx);
            }
        }
        true
    }

    /// A tab that is not the one its window shows must not keep playing.
    pub fn pause_when_hidden(&mut self) {
        if let Some(preview) = self.preview.as_mut().filter(|_| !self.visible)
            && preview.is_playing() == Some(true)
        {
            preview.pause();
        }
    }

    /// Absolute paths of the selection, or of the focused tile when nothing is selected.
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        if let Some(preview) = &self.preview {
            return vec![absolute(&preview.path)];
        }
        let mut paths: Vec<PathBuf> =
            self.selection.selected().filter_map(|i| self.listed(i)).map(|p| absolute(p)).collect();
        if paths.is_empty()
            && let Some(path) = self.focus_id().and_then(|i| self.listed(i))
        {
            paths.push(absolute(path));
        }
        paths
    }

    /// Re-targets selection positions when the gallery order was rebuilt.
    pub fn remap_selection(&mut self, ctx: &Context) {
        let version = self.gallery.order_version();
        if version == self.order_snapshot.0 {
            return;
        }
        // Listed paths compare as text: comparing or hashing 100k `Path`s takes too long.
        let new_order = self.gallery.order();
        let old = &self.order_snapshot.1;
        let same = old.len() == new_order.len() && old.iter().zip(new_order).all(|(a, b)| a.as_os_str() == b.as_os_str());
        if !same {
            let held: HashSet<&OsStr> = self.selection.positions().filter_map(|i| old.get(i)).map(|p| p.as_os_str()).collect();
            if !held.is_empty() {
                let positions: HashMap<&OsStr, usize> = new_order
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| held.contains(p.as_os_str()))
                    .map(|(i, p)| (p.as_os_str(), i))
                    .collect();
                self.selection.remap(|i| old.get(i).and_then(|p| positions.get(p.as_os_str()).copied()));
            }
            ctx.request_repaint();
        }
        self.order_snapshot = (version, self.gallery.order().to_vec());
    }
}

/// The tabs of one window and the one it shows.
#[derive(Default)]
pub struct WindowState {
    pub tabs: Vec<Tab>,
    pub active: usize,
}

impl WindowState {
    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    /// Index of the tab showing `folder`, compared by folder key.
    pub fn find(&self, folder: &Path) -> Option<usize> {
        let key = config::folder_key(folder);
        self.tabs.iter().position(|t| config::folder_key(&t.root) == key)
    }

    pub fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.active = index;
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            tab.visible = i == index;
        }
        let tab = &mut self.tabs[index];
        tab.unseen = 0;
        tab.gallery.activate();
    }

    /// Shows the Scratchpads tab, opening it when there is none. Returns its index.
    pub fn open_scratchpads(&mut self) -> usize {
        let index = self.find(Path::new(SCRATCHPADS_ROOT)).unwrap_or_else(|| {
            self.tabs.push(Tab::open_scratchpads());
            self.tabs.len() - 1
        });
        self.activate(index);
        index
    }

    /// Shows the tab of `folder`, opening one when there is none. Returns its index.
    pub fn open_folder(&mut self, ctx: &Context, config: &Config, folder: PathBuf) -> usize {
        let index = match self.find(&folder) {
            Some(i) => i,
            None => {
                let settings = config.folder_settings(&folder);
                self.tabs.push(Tab::open(ctx, folder, settings, &config.ignored_folders));
                self.tabs.len() - 1
            }
        };
        self.activate(index);
        index
    }

    pub fn close(&mut self, index: usize) {
        self.remove_tab(index);
    }

    /// Takes the tab out without dropping it, keeping the active tab (or its neighbour) shown.
    pub fn remove_tab(&mut self, index: usize) -> Option<Tab> {
        if index >= self.tabs.len() {
            return None;
        }
        let was_active = index == self.active;
        let tab = self.tabs.remove(index);
        self.active = active_after_close(self.active, index, self.tabs.len());
        if was_active {
            self.activate(self.active);
        }
        Some(tab)
    }

    /// Inserts `tab` before position `at` (clamped) and shows it. Returns its index.
    pub fn insert_tab(&mut self, at: usize, tab: Tab) -> usize {
        let at = at.min(self.tabs.len());
        self.tabs.insert(at, tab);
        self.activate(at);
        at
    }

    /// Re-inserts tab `from` before `insertion` (an index in the list that still holds it) and shows it.
    pub fn reorder(&mut self, from: usize, insertion: usize) {
        if from >= self.tabs.len() {
            return;
        }
        let to = geometry::reorder_target(from, insertion.min(self.tabs.len()));
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.activate(to);
    }

    /// Moves to the next (`+1`) or previous (`-1`) tab, wrapping around.
    pub fn cycle(&mut self, delta: isize) {
        let len = self.tabs.len() as isize;
        if len > 1 {
            self.activate((self.active as isize + delta).rem_euclid(len) as usize);
        }
    }

    /// The Scratchpads tab is stored under its stand-in root.
    pub fn session(&self) -> WindowSession {
        WindowSession { tabs: self.tabs.iter().map(|t| t.root.clone()).collect(), active: self.active, bounds: None }
    }

    /// Folder key to name of the tabs opened from a scratchpad.
    pub fn scratchpad_tab_names(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.tabs.iter().filter_map(|t| Some((config::folder_key(&t.root), t.scratchpad_name.clone()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(n: usize) -> (tempfile::TempDir, Vec<PathBuf>) {
        let root = tempfile::tempdir().unwrap();
        let dirs = (0..n)
            .map(|i| {
                let d = root.path().join(format!("Dir{i}"));
                std::fs::create_dir(&d).unwrap();
                d
            })
            .collect();
        (root, dirs)
    }

    fn window_of(folders: &[PathBuf]) -> WindowState {
        let (ctx, config) = (Context::default(), Config::default());
        let mut window = WindowState::default();
        for f in folders {
            window.open_folder(&ctx, &config, f.clone());
        }
        window
    }

    #[test]
    fn closing_keeps_the_same_tab_or_its_neighbour_active() {
        assert_eq!(active_after_close(2, 0, 3), 1);
        assert_eq!(active_after_close(1, 1, 3), 1);
        assert_eq!(active_after_close(2, 2, 2), 1);
        assert_eq!(active_after_close(0, 2, 2), 0);
        assert_eq!(active_after_close(0, 0, 0), 0);
    }

    #[test]
    fn opening_an_open_folder_activates_it_whatever_its_spelling() {
        let (_root, d) = dirs(2);
        let mut window = window_of(&d);
        assert_eq!((window.tabs.len(), window.active), (2, 1));

        let shouted = PathBuf::from(d[0].to_string_lossy().to_uppercase());
        let again = window.open_folder(&Context::default(), &Config::default(), shouted);
        assert_eq!((again, window.tabs.len(), window.active), (0, 2, 0));

        let slashed = PathBuf::from(format!("{}\\", d[1].display()));
        assert_eq!(window.find(&slashed), Some(1));
    }

    #[test]
    fn closing_tabs_fixes_up_the_active_one() {
        let (_root, d) = dirs(3);
        let mut window = window_of(&d);
        window.activate(1);
        window.close(0);
        assert_eq!(window.active_tab().unwrap().root, d[1]);
        window.close(1);
        assert_eq!(window.active_tab().unwrap().root, d[1]);
        window.close(0);
        assert!(window.active_tab().is_none());
        assert_eq!(window.session(), WindowSession::default());
    }

    #[test]
    fn exactly_one_tab_is_visible_and_activation_clears_its_badge() {
        let (_root, d) = dirs(2);
        let mut window = window_of(&d);
        window.tabs[0].unseen = 3;
        assert_eq!([window.tabs[0].visible, window.tabs[1].visible], [false, true]);
        window.cycle(1);
        assert_eq!([window.tabs[0].visible, window.tabs[1].visible], [true, false]);
        assert_eq!(window.tabs[0].unseen, 0);
    }

    #[test]
    fn the_scratchpads_tab_is_unique_and_stored_in_the_session() {
        let (_root, d) = dirs(2);
        let mut window = window_of(&d);
        let first = window.open_scratchpads();
        assert_eq!(window.open_scratchpads(), first);
        assert_eq!((window.tabs.len(), window.active), (3, 2));
        let stored = window.session();
        assert_eq!(stored.tabs, [d[0].clone(), d[1].clone(), PathBuf::from(SCRATCHPADS_ROOT)]);
        assert_eq!(stored.active, 2);
        let (tabs, active) = restore_plan(&stored, |p| p.to_string_lossy() == SCRATCHPADS_ROOT || p.is_dir());
        assert_eq!((tabs.len(), active), (3, 2));
    }

    #[test]
    fn a_tab_opened_from_a_scratchpad_is_labelled_with_its_session_and_remembered() {
        let (_root, d) = dirs(2);
        let mut window = window_of(&d);
        window.tabs[1].scratchpad_name = Some("Demo session".to_owned());
        assert_eq!(window.tabs[1].label(), "Demo session");
        assert_eq!(window.tabs[0].label(), "Dir0");
        let names: Vec<_> = window.scratchpad_tab_names().collect();
        assert_eq!(names, [(config::folder_key(&d[1]), "Demo session".to_owned())]);
    }

    #[test]
    fn cycling_wraps_in_both_directions() {
        let (_root, d) = dirs(3);
        let mut window = window_of(&d);
        window.cycle(1);
        assert_eq!(window.active, 0);
        window.cycle(-1);
        assert_eq!(window.active, 2);
    }

    #[test]
    fn a_new_tab_takes_the_folder_settings_from_the_config() {
        let (_root, d) = dirs(1);
        let mut config = Config::default();
        config.set_folder_settings(&d[0], FolderSettings { recursive: true, sort: SortOrder::NameAsc, flat: false });
        let mut window = WindowState::default();
        window.open_folder(&Context::default(), &config, d[0].clone());
        let tab = window.active_tab().unwrap();
        assert_eq!((tab.recursive, tab.sort), (true, SortOrder::NameAsc));
    }

    #[test]
    fn restore_skips_missing_folders_and_duplicates_and_keeps_the_active_tab() {
        let stored = WindowSession {
            tabs: ["a", "gone", "b", "A\\", "c"].map(PathBuf::from).to_vec(),
            active: 2,
            ..Default::default()
        };
        let exists = |p: &Path| p.to_string_lossy() != "gone";
        let (tabs, active) = restore_plan(&stored, exists);
        assert_eq!(tabs, ["a", "b", "c"].map(PathBuf::from));
        assert_eq!(active, 1);

        let on_missing = WindowSession { active: 1, ..stored };
        let (tabs, active) = restore_plan(&on_missing, exists);
        assert_eq!((tabs.len(), active), (3, 0));
    }

    #[test]
    fn an_image_file_opens_its_folder_and_asks_to_select_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.png");
        std::fs::write(&file, b"x").unwrap();
        let target = OpenTarget::from_path(&file).unwrap();
        assert_eq!(target, OpenTarget { folder: dir.path().to_path_buf(), select: Some(file) });
        let target = OpenTarget::from_path(dir.path()).unwrap();
        assert_eq!(target, OpenTarget { folder: dir.path().to_path_buf(), select: None });
        let missing = dir.path().join("nope");
        assert_eq!(OpenTarget::from_path(&missing).unwrap().folder, missing);
        assert_eq!(OpenTarget::from_path(Path::new("")), None);
    }

    fn scanned_tab(ctx: &Context, thumbs: &mut Thumbs, folder: &Path) -> Tab {
        let mut tab = Tab::open(ctx, folder.to_path_buf(), FolderSettings::default(), &[]);
        settle(ctx, thumbs, &mut tab);
        tab
    }

    fn settle(ctx: &Context, thumbs: &mut Thumbs, tab: &mut Tab) {
        for _ in 0..200 {
            tab.pump(ctx, thumbs);
            if !tab.is_scanning() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!tab.is_scanning());
    }

    #[test]
    fn the_ignore_list_applies_to_an_open_tab_and_to_the_watcher() {
        let (root, d) = dirs(1);
        let ctx = Context::default();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        for file in ["a.png", "chrome-1/b.png", "keep/c.png"] {
            std::fs::create_dir_all(d[0].join(file).parent().unwrap()).unwrap();
            std::fs::write(d[0].join(file), b"x").unwrap();
        }
        let settings = FolderSettings { recursive: true, ..FolderSettings::default() };
        let mut tab = Tab::open(&ctx, d[0].clone(), settings, &[]);
        tab.visible = false;
        settle(&ctx, &mut thumbs, &mut tab);
        assert_eq!(tab.library.len(), 3);
        mute_watcher(&mut tab);
        tab.rescan_wanted = false;

        let patterns = ["chrome-*".to_owned()];
        tab.set_ignored(&ctx, &mut thumbs, &patterns);
        assert_eq!(tab.library.len(), 2);
        assert!(!tab.is_scanning(), "nothing new to read");

        let late = d[0].join("chrome-1/late.png");
        std::fs::write(&late, b"x").unwrap();
        tab.apply_change(&mut thumbs, &FsChange::Upsert(late.clone()));
        assert!(tab.library.get(&late).is_none());
        tab.change_tx.send(FsChange::Upsert(late.clone())).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert!(tab.library.get(&late).is_none() && !tab.rescan_wanted);

        tab.set_ignored(&ctx, &mut thumbs, &[]);
        settle(&ctx, &mut thumbs, &mut tab);
        assert_eq!(tab.library.len(), 4);
        assert_eq!(tab.unseen, 0, "what comes back is not new");
        assert!(tab.library.get(&late).unwrap().arrived_at.is_none());
    }

    #[test]
    fn a_rescan_keeps_why_a_file_is_unavailable() {
        let (root, d) = dirs(1);
        let ctx = Context::default();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        let file = d[0].join("a.mp4");
        std::fs::write(&file, b"x").unwrap();
        let mut tab = scanned_tab(&ctx, &mut thumbs, &d[0]);
        tab.library.get_mut(&file).unwrap().unavailable = Some("x".into());

        std::fs::write(d[0].join("b.png"), b"x").unwrap();
        let entries = crate::library::scan(&d[0], false).unwrap();
        tab.apply_scan(&ctx, &mut thumbs, Ok(entries));
        assert_eq!(tab.library.len(), 2);
        assert_eq!(tab.library.get(&file).unwrap().unavailable.as_deref(), Some("x"));
    }

    /// A folder holding an unreadable file, and an image whose thumbnail carries a duration.
    struct Pictures {
        _root: tempfile::TempDir,
        folder: PathBuf,
        broken: PathBuf,
        clip: PathBuf,
    }

    fn pictures() -> (Pictures, Context, Thumbs) {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("pics");
        let sub = folder.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        // One `join` per component: the cache key hashes the text, and a `/` stays one on Windows.
        let (broken, clip) = (sub.join("bad.png"), sub.join("clip.png"));
        std::fs::write(&broken, b"not an image").unwrap();
        image::RgbaImage::from_pixel(40, 20, image::Rgba([1, 2, 3, 255])).save(&clip).unwrap();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let meta = std::fs::metadata(&clip).unwrap();
        let thumb = crate::thumbs::Thumb {
            image: image::RgbaImage::new(40, 20),
            orig_dims: (40, 20),
            triangles: None,
            duration: Some(Duration::from_secs(3)),
        };
        cache.put(crate::thumbs::key_for(&clip, meta.modified().unwrap(), meta.len()), &thumb).unwrap();
        let ctx = Context::default();
        crate::ui::theme::install_fonts(&ctx);
        let _ = ctx.run_ui(Default::default(), |_| {});
        let thumbs = Thumbs::with_cache(&ctx, cache);
        (Pictures { _root: root, folder, broken, clip }, ctx, thumbs)
    }

    fn recursive_tab(ctx: &Context, folder: &Path) -> Tab {
        let settings = FolderSettings { recursive: true, ..FolderSettings::default() };
        let mut tab = Tab::open(ctx, folder.to_path_buf(), settings, &[]);
        mute_watcher(&mut tab);
        tab
    }

    /// One frame of the tab: what its scan found, its gallery drawn, finished jobs applied.
    fn frame(ctx: &Context, thumbs: &mut Thumbs, tab: &mut Tab) {
        tab.pump(ctx, thumbs);
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        let mut config = Config::default();
        let _ = ctx.run_ui(raw, |ui| {
            let view = crate::ui::gallery::View {
                library: &tab.library,
                thumbs: &mut *thumbs,
                config: &mut config,
                sort: tab.sort,
                recursive: tab.recursive,
                flat: tab.flat,
                root: &tab.root,
                selection: &tab.selection,
                scroll_to: None,
            };
            tab.gallery.show(ui, view);
        });
        thumbs.poll(ctx, &mut [(&mut tab.library, &mut tab.gallery)]);
    }

    /// Frames until `tab` knows what its two tiles show; false after 5 s.
    fn tiles_filled(ctx: &Context, thumbs: &mut Thumbs, tab: &mut Tab, files: &Pictures) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            frame(ctx, thumbs, tab);
            let broken = tab.library.get(&files.broken).is_some_and(|e| e.error);
            let clip = tab.library.get(&files.clip);
            if broken && clip.is_some_and(|e| e.dims == Some((40, 20)) && e.duration.is_some()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn a_folder_opened_again_after_its_tab_closed_fills_its_tiles_again() {
        let (files, ctx, mut thumbs) = pictures();
        let mut tab = recursive_tab(&ctx, &files.folder);
        assert!(tiles_filled(&ctx, &mut thumbs, &mut tab, &files));
        drop(tab);
        thumbs.cancel_requests();

        let mut tab = recursive_tab(&ctx, &files.folder);
        assert!(tiles_filled(&ctx, &mut thumbs, &mut tab, &files));
    }

    #[test]
    fn a_second_tab_on_the_same_files_fills_its_tiles_too() {
        let (files, ctx, mut thumbs) = pictures();
        let mut inner = recursive_tab(&ctx, &files.folder.join("sub"));
        assert!(tiles_filled(&ctx, &mut thumbs, &mut inner, &files));
        let mut outer = recursive_tab(&ctx, &files.folder);
        assert!(tiles_filled(&ctx, &mut thumbs, &mut outer, &files));
    }

    #[test]
    fn a_folder_read_again_keeps_what_its_thumbnails_told() {
        let (files, ctx, mut thumbs) = pictures();
        let mut tab = recursive_tab(&ctx, &files.folder);
        assert!(tiles_filled(&ctx, &mut thumbs, &mut tab, &files));
        let settings = FolderSettings { recursive: true, sort: tab.sort, flat: true };
        tab.reopen(&ctx, &mut thumbs, settings);
        mute_watcher(&mut tab);
        assert!(tiles_filled(&ctx, &mut thumbs, &mut tab, &files));
    }

    #[test]
    fn a_broken_file_is_not_decoded_again_once_its_tile_says_so() {
        let (files, ctx, mut thumbs) = pictures();
        for _ in 0..2 {
            let mut tab = recursive_tab(&ctx, &files.folder);
            assert!(tiles_filled(&ctx, &mut thumbs, &mut tab, &files));
            for _ in 0..3 {
                frame(&ctx, &mut thumbs, &mut tab);
            }
            std::thread::sleep(Duration::from_millis(100));
            thumbs.drain_results();
            for _ in 0..10 {
                frame(&ctx, &mut thumbs, &mut tab);
                std::thread::sleep(Duration::from_millis(10));
                assert_eq!(thumbs.drain_results(), 0);
            }
        }
    }

    /// Cuts the real watcher off: its late events would land among the ones a test sends.
    fn mute_watcher(tab: &mut Tab) {
        (tab.change_tx, tab.changes) = crossbeam_channel::unbounded();
    }

    /// Puts the test in the scan thread's place, so that batches arrive when it says.
    fn hand_scan(tab: &mut Tab) -> (Sender<Scanned>, Arc<AtomicBool>) {
        mute_watcher(tab);
        let (tx, results) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        tab.scan = Some(Scan { results, stop: stop.clone(), started: Instant::now() });
        (tx, stop)
    }

    #[test]
    fn a_scan_thread_that_dies_leaves_the_next_scan_able_to_drop_files() {
        let (root, d) = dirs(1);
        let ctx = Context::default();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        drop(tx);
        tab.pump(&ctx, &mut thumbs);
        assert!(!tab.is_scanning() && !tab.scan_is_initial);
    }

    /// Frames of the tab's gallery as the app draws them, enough for a relayout and its scroll.
    fn draw(ctx: &Context, thumbs: &mut Thumbs, tab: &mut Tab, first: Vec<egui::Event>) {
        let mut events = first;
        for _ in 0..60 {
            let mut config = Config::default();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events: std::mem::take(&mut events),
                ..Default::default()
            };
            let root = tab.root.clone();
            let _ = ctx.run_ui(raw, |ui| {
                let view = crate::ui::gallery::View {
                    library: &tab.library,
                    thumbs: &mut *thumbs,
                    config: &mut config,
                    sort: tab.sort,
                    recursive: tab.recursive,
                    flat: false,
                    root: &root,
                    selection: &tab.selection,
                    scroll_to: tab.scroll_to.take(),
                };
                tab.gallery.show(ui, view);
                tab.remap_selection(ui.ctx());
                tab.resolve_pending_select(ui.ctx());
            });
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// `count` files of `root` that need not exist, `age` seconds after the epoch.
    fn listed(root: &Path, prefix: &str, count: usize, age: u64) -> Vec<Entry> {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(age);
        (0..count).map(|i| Entry::new(root.join(format!("{prefix}{i:03}.png")), String::new(), at, 1)).collect()
    }

    fn headless(root: &Path) -> (Context, Thumbs) {
        let ctx = Context::default();
        crate::ui::theme::install_fonts(&ctx);
        let _ = ctx.run_ui(Default::default(), |_| {});
        let cache = crate::thumbs::DiskCache::open(root.join("cache")).unwrap();
        let thumbs = Thumbs::with_cache(&ctx, cache);
        (ctx, thumbs)
    }

    #[test]
    fn the_image_asked_for_stays_in_view_while_batches_arrive_until_the_user_scrolls() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        let wanted = listed(&d[0], "wanted", 1, 10);
        let path = wanted[0].path.clone();
        tab.select_when_listed(path.clone());

        tx.send(Scanned::Found(wanted)).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        assert_eq!(tab.selection.focus(), Some(0));

        tx.send(Scanned::Found(listed(&d[0], "newer", 300, 20))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        assert_eq!(tab.selection.focus(), Some(300), "newer files sort first");
        assert!(tab.gallery.is_on_screen(300));

        draw(&ctx, &mut thumbs, &mut tab, vec![wheel()]);
        assert!(tab.revealing.is_none());
        // Where the user's scrolling would have taken them.
        tab.gallery.scroll_to_top();
        tx.send(Scanned::Found(listed(&d[0], "newest", 300, 30))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        assert_eq!(tab.selection.focus(), Some(600), "the selection stays on its file");
        assert!(!tab.gallery.is_on_screen(600), "and the view is the user's again");
    }

    fn wheel() -> egui::Event {
        wheel_by(50.0)
    }

    fn wheel_by(y: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, y),
            phase: egui::TouchPhase::Move,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn acting_before_the_wanted_file_is_listed_gives_up_on_it() {
        // Each action as a frame brings it: the app consumes arrows and Cmd+Space before drawing.
        type Act = fn(&mut Tab) -> Vec<egui::Event>;
        let acts: [(&str, Act, bool); 5] = [
            ("wheel", |_| vec![wheel()], true),
            ("copy", |_| vec![egui::Event::Copy], true),
            ("arrow", |tab| {
                tab.move_focus(Dir::Down, false);
                Vec::new()
            }, true),
            ("viewer", |tab| {
                tab.viewer_files(0);
                Vec::new()
            }, true),
            ("fingers laid down", |_| vec![wheel_by(0.0)], false),
        ];
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        for (name, act, gives_up) in acts {
            let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
            let (tx, _) = hand_scan(&mut tab);
            let wanted = listed(&d[0], "wanted", 1, 10);
            tab.select_when_listed(wanted[0].path.clone());
            tx.send(Scanned::Found(listed(&d[0], "newer", 300, 20))).unwrap();
            tab.pump(&ctx, &mut thumbs);
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());

            let events = act(&mut tab);
            draw(&ctx, &mut thumbs, &mut tab, events);
            let before = tab.selection.focus();
            tx.send(Scanned::Found(wanted)).unwrap();
            tab.pump(&ctx, &mut thumbs);
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            assert!(tab.pending_select.is_none(), "{name}");
            if gives_up {
                assert_eq!(tab.selection.focus(), before, "{name}");
                assert!(!tab.gallery.is_on_screen(300), "{name}: the view did not move to it");
            } else {
                assert_eq!(tab.selection.focus(), Some(300), "{name}");
            }
        }
    }

    #[test]
    fn an_arrow_without_a_focus_starts_from_the_first_file_left() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Ok(listed(&d[0], "a", 3, 10)))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        let first = tab.gallery.order()[0].clone();
        tab.apply_change(&mut thumbs, &FsChange::Remove(first));
        tab.move_focus(Dir::Left, false);
        assert_eq!(tab.selection.focus(), Some(1));
    }

    #[test]
    fn opening_the_preview_ends_the_reveal() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        let found = listed(&d[0], "a", 3, 10);
        tab.select_when_listed(found[1].path.clone());
        tx.send(Scanned::Found(found)).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        assert!(tab.revealing.is_some());
        tab.open_preview(&ctx);
        assert!(tab.revealing.is_none());
    }

    #[test]
    fn revealing_ends_with_the_scan_or_when_the_selection_moves() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        for moves in [false, true] {
            let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
            let (tx, _) = hand_scan(&mut tab);
            let found = listed(&d[0], "a", 3, 10);
            tab.select_when_listed(found[1].path.clone());
            tx.send(Scanned::Found(found)).unwrap();
            tab.pump(&ctx, &mut thumbs);
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            assert!(tab.revealing.is_some());
            if moves {
                tab.selection.click(0);
            } else {
                tx.send(Scanned::Done(Ok(Vec::new()))).unwrap();
                tab.pump(&ctx, &mut thumbs);
            }
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            assert!(tab.revealing.is_none(), "moves: {moves}");
        }
    }

    /// A file of `folder` that is really there, and what a scan says of it.
    fn real_file(folder: &Path, name: &str) -> (PathBuf, Entry) {
        let path = folder.join(name);
        std::fs::write(&path, b"x").unwrap();
        let entry = crate::library::make_entry(&path, String::new()).unwrap();
        (path, entry)
    }

    #[test]
    fn a_file_asked_for_during_a_preview_is_shown_instead() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let (shown, asked) = (real_file(&d[0], "a.png"), real_file(&d[0], "b.png"));
        for listed_already in [true, false] {
            let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
            let (tx, _) = hand_scan(&mut tab);
            let mut found = vec![shown.1.clone()];
            found.extend(listed_already.then(|| asked.1.clone()));
            tx.send(if listed_already { Scanned::Done(Ok(found)) } else { Scanned::Found(found) }).unwrap();
            tab.pump(&ctx, &mut thumbs);
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            tab.show_preview(&ctx, tab.position_of(&shown.0).unwrap());

            tab.select_when_listed(asked.0.clone());
            assert!(tab.preview.is_none(), "listed already: {listed_already}");
            tab.step_preview(&ctx, 1);
            if !listed_already {
                tx.send(Scanned::Done(Ok(vec![asked.1.clone()]))).unwrap();
                tab.pump(&ctx, &mut thumbs);
            }
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            let id = tab.position_of(&asked.0);
            assert!(id.is_some() && tab.selection.focus() == id, "listed already: {listed_already}");
        }
    }

    #[test]
    fn a_preview_stays_when_it_shows_what_is_asked_or_what_is_asked_cannot_come() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let (shown, entry) = real_file(&d[0], "a.png");
        let text = d[0].join("notes.txt");
        std::fs::write(&text, b"x").unwrap();
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Ok(vec![entry]))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        tab.show_preview(&ctx, 0);
        for asked in [shown.clone(), d[0].join("A.PNG"), d[0].join("gone.png"), text] {
            tab.select_when_listed(asked.clone());
            assert_eq!(tab.preview.as_ref().map(|p| &p.path), Some(&shown), "{asked:?}");
            assert!(tab.pending_select.is_none(), "{asked:?}");
        }
    }

    #[test]
    fn a_file_not_listed_yet_on_a_settled_tab_is_selected_once_it_is() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let (_, old) = real_file(&d[0], "a.png");
        let (late, _) = real_file(&d[0], "b.png");
        // The rescan walked past the file before it was written, or nothing is running.
        for rescanning in [false, true] {
            let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
            let (tx, _) = hand_scan(&mut tab);
            tx.send(Scanned::Done(Ok(vec![old.clone()]))).unwrap();
            tab.pump(&ctx, &mut thumbs);
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());

            let rescan = rescanning.then(|| hand_scan(&mut tab).0);
            tab.select_when_listed(late.clone());
            if let Some(tx) = rescan {
                tx.send(Scanned::Done(Ok(vec![old.clone()]))).unwrap();
                tab.pump(&ctx, &mut thumbs);
            }
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            tab.change_tx.send(FsChange::Upsert(late.clone())).unwrap();
            tab.pump(&ctx, &mut thumbs);
            draw(&ctx, &mut thumbs, &mut tab, Vec::new());
            let id = tab.position_of(&late);
            assert!(id.is_some() && tab.selection.focus() == id, "rescanning: {rescanning}");
        }
    }

    #[test]
    fn a_settled_tab_does_not_wait_for_what_will_not_come_or_after_the_user_acts() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let (late, _) = real_file(&d[0], "b.png");
        let (text, _) = real_file(&d[0], "notes.txt");
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Ok(Vec::new()))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        for never in [d[0].join("gone.png"), text] {
            tab.select_when_listed(never.clone());
            assert!(tab.pending_select.is_none(), "{never:?}");
        }
        tab.select_when_listed(late.clone());
        draw(&ctx, &mut thumbs, &mut tab, vec![wheel()]);
        assert!(tab.pending_select.is_none(), "the user acted");
        tab.watcher = None;
        tab.select_when_listed(late);
        assert!(tab.pending_select.is_none(), "nothing would list it");
    }

    #[test]
    fn a_folder_reported_gone_takes_the_files_listed_under_it() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), recursive(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        let mut found = listed_in(&d[0], "moved", 2);
        found.extend(listed_in(&d[0], "kept", 1));
        tx.send(Scanned::Done(Ok(found))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());

        tab.change_tx.send(FsChange::Remove(d[0].join("moved"))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        assert_eq!((tab.library.len(), tab.gallery.order().len()), (1, 1));
    }

    #[test]
    fn a_first_scan_lists_its_batches_as_they_come_and_replays_deletions_at_the_end() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        let first = listed(&d[0], "a", 3, 10);
        let gone = first[0].path.clone();

        tx.send(Scanned::Found(first)).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert_eq!((tab.library.len(), tab.is_scanning()), (3, true));
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        tab.selection.click(1);
        let held = tab.gallery.order()[1].clone();

        tab.change_tx.send(FsChange::Remove(gone.clone())).unwrap();
        tx.send(Scanned::Found(listed(&d[0], "b", 2, 20))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        assert_eq!(tab.library.len(), 5, "the deletion waits for the end");
        assert_eq!(tab.selected_paths(), [held]);

        tx.send(Scanned::Done(Ok(listed(&d[0], "c", 1, 30)))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert!(!tab.is_scanning() && tab.library.get(&gone).is_none());
        assert_eq!((tab.library.len(), tab.unseen), (5, 0));
        assert!(tab.library.iter().all(|e| e.arrived_at.is_none()), "a first scan has no new files");
    }

    #[test]
    fn a_deleted_file_still_laid_out_is_not_copied_previewed_or_handed_to_a_viewer() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Ok(listed(&d[0], "a", 3, 10)))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        draw(&ctx, &mut thumbs, &mut tab, Vec::new());
        let order = tab.gallery.order().to_vec();
        tab.selection.click(0);
        tab.selection.shift_click(2);

        tab.apply_change(&mut thumbs, &FsChange::Remove(order[1].clone()));
        assert_eq!(tab.gallery.order().len(), 3, "not laid out again yet");
        assert_eq!(tab.selected_paths(), [order[0].clone(), order[2].clone()]);
        assert_eq!(tab.listed(1), None);
        tab.show_preview(&ctx, 1);
        assert!(tab.preview.is_none());

        // The arrows and the preview step over the empty place.
        tab.selection.click(0);
        tab.move_focus(Dir::Right, false);
        assert_eq!(tab.selection.focus(), Some(2));
        tab.show_preview(&ctx, 0);
        tab.step_preview(&ctx, 1);
        assert_eq!(tab.preview.take().map(|p| p.path), Some(order[2].clone()));
        let (files, index) = tab.viewer_files(2).unwrap();
        assert_eq!((files.len(), index, &files[1].0), (2, 1, &order[2]));
        assert!(tab.viewer_files(1).is_none());
    }

    #[test]
    fn a_scan_stopped_half_way_adds_nothing_more() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), FolderSettings::default(), &[]);
        let (tx, stop) = hand_scan(&mut tab);
        tx.send(Scanned::Found(listed(&d[0], "a", 3, 10))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert_eq!(tab.library.len(), 3);

        tab.reopen(&ctx, &mut thumbs, FolderSettings { recursive: true, ..FolderSettings::default() });
        assert!(stop.load(Ordering::Relaxed), "the walk is told to stop");
        assert!(tx.send(Scanned::Done(Ok(Vec::new()))).is_err(), "and nobody listens to it any more");
        settle(&ctx, &mut thumbs, &mut tab);
        assert!(tab.library.is_empty());
    }

    #[test]
    fn a_media_in_a_tab_that_is_no_longer_shown_is_paused() {
        let (_root, d) = dirs(2);
        let ctx = Context::default();
        let mut window = window_of(&d);
        for tab in &mut window.tabs {
            tab.preview = Some(PreviewState::open(&ctx, 0, crate::media::fixture("tone.wav"), None));
        }
        window.activate(0);
        for tab in &mut window.tabs {
            tab.pause_when_hidden();
        }
        let playing: Vec<_> = window.tabs.iter().map(|t| t.preview.as_ref().unwrap().is_playing()).collect();
        assert_eq!(playing, [Some(true), Some(false)], "only the hidden tab is paused");
    }

    #[test]
    fn a_media_rewritten_in_a_tab_is_reloaded_and_stays_paused() {
        let (root, d) = dirs(1);
        let (ctx, path) = (Context::default(), d[0].join("a.mp3"));
        std::fs::write(&path, b"first").unwrap();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        let mut tab = scanned_tab(&ctx, &mut thumbs, &d[0]);
        let entry = tab.library.get(&path).expect("the sound is listed");
        tab.preview_stamp = Some((entry.mtime, entry.size));
        let mut preview = PreviewState::open(&ctx, 0, path.clone(), None);
        preview.pause();
        let loads = preview.loads();
        tab.preview = Some(preview);

        tab.reload_rewritten_preview(&ctx);
        assert_eq!(tab.preview.as_ref().unwrap().loads(), loads, "an untouched file is not reloaded");
        std::fs::write(&path, b"second, longer").unwrap();
        tab.apply_change(&mut thumbs, &FsChange::Upsert(path.clone()));
        tab.reload_rewritten_preview(&ctx);
        let preview = tab.preview.as_ref().unwrap();
        assert!(preview.loads() > loads);
        assert_eq!(preview.is_playing(), Some(false));

        std::fs::remove_file(&path).unwrap();
        tab.apply_change(&mut thumbs, &FsChange::Remove(path));
        tab.reload_rewritten_preview(&ctx);
        assert!(tab.preview.is_none(), "a deleted file closes its preview and stops its sound");
    }

    #[test]
    fn the_watcher_cannot_chain_rescans_but_the_user_can_ask_for_one() {
        let (root, d) = dirs(1);
        let ctx = Context::default();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        let mut tab = scanned_tab(&ctx, &mut thumbs, &d[0]);

        tab.change_tx.send(FsChange::Rescan).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert!(!tab.is_scanning() && tab.rescan_wanted, "too soon after the last scan");
        tab.rescan_not_before = Instant::now();
        tab.pump(&ctx, &mut thumbs);
        assert!(tab.is_scanning() && !tab.rescan_wanted);

        let mut tab = scanned_tab(&ctx, &mut thumbs, &d[0]);
        tab.refresh(&mut thumbs);
        tab.pump(&ctx, &mut thumbs);
        assert!(tab.is_scanning());
        tab.refresh(&mut thumbs);
        while tab.rescan_wanted {
            tab.pump(&ctx, &mut thumbs);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(tab.is_scanning(), "asked during a scan: runs right after it");
    }

    #[test]
    fn a_folder_that_came_or_went_is_read_without_resting() {
        let (root, d) = dirs(1);
        let ctx = Context::default();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        let mut tab = scanned_tab(&ctx, &mut thumbs, &d[0]);
        let gone = root.path().join("gone");
        let cases = [
            (d[0].clone(), None, false),
            (gone.clone(), None, true),
            (gone.clone(), Some(FolderIssue::Missing), false),
            (d[0].clone(), Some(FolderIssue::Missing), true),
            (d[0].clone(), Some(FolderIssue::Unreadable), false),
            (gone.clone(), Some(FolderIssue::Unreadable), true),
        ];
        for (folder, issue, at_once) in cases {
            (tab.root, tab.folder_issue, tab.scan) = (folder.clone(), issue, None);
            tab.rescan_not_before = Instant::now() + Duration::from_secs(60);
            (tab.rescan_wanted, tab.rescan_asked) = (false, false);
            tab.change_tx.send(FsChange::Rescan).unwrap();
            tab.pump(&ctx, &mut thumbs);
            assert_eq!(tab.is_scanning(), at_once, "{folder:?} {issue:?}");
        }
    }

    #[test]
    fn a_failed_reading_over_the_listing_keeps_it() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), recursive(), &["chrome-*".to_owned()]);
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Ok(listed(&d[0], "a", 3, 10)))).unwrap();
        tab.pump(&ctx, &mut thumbs);

        tab.set_ignored(&ctx, &mut thumbs, &[]);
        assert!(tab.is_scanning(), "what was ignored is read");
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Err(io::Error::other("passing")))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert_eq!((tab.library.len(), tab.folder_issue), (3, None));
    }

    fn recursive() -> FolderSettings {
        FolderSettings { recursive: true, ..FolderSettings::default() }
    }

    /// `count` files of the folder `rel_dir` of `root`, which need not exist.
    fn listed_in(root: &Path, rel_dir: &str, count: usize) -> Vec<Entry> {
        let mut entries = listed(&root.join(rel_dir), "f", count, 10);
        entries.iter_mut().for_each(|e| e.rel_dir = rel_dir.to_owned());
        entries
    }

    #[test]
    fn a_pattern_added_during_a_first_scan_drops_what_came_and_restarts_it() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), recursive(), &[]);
        let (tx, stop) = hand_scan(&mut tab);
        tx.send(Scanned::Found(listed_in(&d[0], "chrome-1", 2))).unwrap();
        tx.send(Scanned::Found(listed_in(&d[0], "keep", 3))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        assert_eq!(tab.library.len(), 5);

        tab.set_ignored(&ctx, &mut thumbs, &["chrome-*".to_owned()]);
        assert_eq!(tab.library.len(), 3);
        assert!(stop.load(Ordering::Relaxed), "the walk with the old list stops");
        assert!(tab.is_scanning() && tab.scan_is_initial && !tab.rescan_wanted);
    }

    #[test]
    fn a_pattern_removed_during_a_rescan_reads_again_and_owes_the_rescan() {
        let (root, d) = dirs(1);
        let (ctx, mut thumbs) = headless(root.path());
        let mut tab = Tab::open(&ctx, d[0].clone(), recursive(), &["chrome-*".to_owned()]);
        let (tx, _) = hand_scan(&mut tab);
        tx.send(Scanned::Done(Ok(listed_in(&d[0], "keep", 3)))).unwrap();
        tab.pump(&ctx, &mut thumbs);
        tab.refresh(&mut thumbs);
        tab.pump(&ctx, &mut thumbs);
        assert!(tab.is_scanning() && !tab.scan_is_initial);
        let (_tx, stop) = hand_scan(&mut tab);

        tab.set_ignored(&ctx, &mut thumbs, &[]);
        assert!(stop.load(Ordering::Relaxed));
        assert!(tab.is_scanning() && tab.scan_is_initial && tab.rescan_wanted);
        assert_eq!(tab.library.len(), 3, "what is listed stays meanwhile");
    }

    #[test]
    fn a_rescan_rests_in_proportion_to_the_scan() {
        assert_eq!(rescan_rest(Duration::from_millis(5)), MIN_RESCAN_REST);
        assert_eq!(rescan_rest(Duration::from_secs(3)), Duration::from_secs(12));
        assert_eq!(rescan_rest(Duration::from_secs(60)), MAX_RESCAN_REST);
    }

    #[test]
    fn images_arriving_in_a_background_tab_are_counted_until_it_is_shown() {
        let (root, d) = dirs(2);
        let ctx = Context::default();
        let cache = crate::thumbs::DiskCache::open(root.path().join("cache")).unwrap();
        let mut thumbs = Thumbs::with_cache(&ctx, cache);
        let mut window = window_of(&d);
        for tab in &mut window.tabs {
            for _ in 0..200 {
                tab.pump(&ctx, &mut thumbs);
                if !tab.is_scanning() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!tab.is_scanning());
        }
        let new_file = d[0].join("new.png");
        std::fs::write(&new_file, b"not really a png").unwrap();
        window.tabs[0].apply_change(&mut thumbs, &FsChange::Upsert(new_file));
        assert_eq!(window.tabs[0].unseen, 1);
        window.activate(0);
        assert_eq!(window.tabs[0].unseen, 0);
        let second = d[0].join("second.png");
        std::fs::write(&second, b"x").unwrap();
        window.tabs[0].apply_change(&mut thumbs, &FsChange::Upsert(second));
        assert_eq!(window.tabs[0].unseen, 0);
    }
}
