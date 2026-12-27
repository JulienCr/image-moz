use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{RecvTimeoutError, Sender};
use serde::{Deserialize, Serialize};

use crate::formats::{is_supported, type_label};
use crate::ignored::Ignored;
use crate::paths::{fold, listed_metadata};
use crate::thumbs::{ThumbKey, key_for_folded};

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    /// Directory relative to the root, '/'-separated; empty for the root itself.
    pub rel_dir: String,
    pub name: String,
    pub mtime: SystemTime,
    /// Not every filesystem records a creation time.
    pub created: Option<SystemTime>,
    pub size: u64,
    pub dims: Option<(u32, u32)>,
    /// Triangle count of a 3D model, once its thumbnail has been made.
    pub triangles: Option<u32>,
    /// Length of an audio or video file, once its thumbnail has been made.
    pub duration: Option<Duration>,
    /// The file is valid but has no preview to draw (a `.blend` without thumbnail).
    pub no_preview: bool,
    pub error: bool,
    /// Why the file cannot be read here, when that is no fault of the file.
    pub unavailable: Option<String>,
    pub arrived_at: Option<Instant>,
    /// Key of the thumbnail of this version of the file, see `thumbs::key_for`.
    pub thumb_key: ThumbKey,
    /// Folded path and lowercase name, computed once: folding on every frame is too slow.
    pub(crate) folded: PathBuf,
    pub(crate) sort_name: String,
}

impl Entry {
    pub fn new(path: PathBuf, rel_dir: String, mtime: SystemTime, size: u64) -> Self {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let folded = fold(&path.to_string_lossy());
        Self {
            thumb_key: key_for_folded(&folded, mtime, size),
            folded: PathBuf::from(folded),
            sort_name: name.to_lowercase(),
            path,
            rel_dir,
            name,
            mtime,
            created: None,
            size,
            dims: None,
            triangles: None,
            duration: None,
            no_preview: false,
            error: false,
            unavailable: None,
            arrived_at: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum SortOrder {
    #[default]
    DateDesc,
    DateAsc,
    NameAsc,
    NameDesc,
    SizeDesc,
    SizeAsc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsChange {
    Upsert(PathBuf),
    Remove(PathBuf),
    Rescan,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub rel_dir: String,
    pub items: Vec<PathBuf>,
}

/// What the gallery shows; every active criterion must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    /// Case-insensitive part of the file name; blank matches everything.
    pub text: String,
    /// Keeps entries modified or created at or after this instant (the start of today).
    pub since: Option<SystemTime>,
    /// Selected type labels (see `type_label`); empty means every type.
    pub types: BTreeSet<String>,
}

impl Filter {
    pub fn named(text: &str) -> Self {
        Self { text: text.to_owned(), ..Self::default() }
    }

    /// Any criterion besides the name.
    pub fn has_quick(&self) -> bool {
        self.since.is_some() || !self.types.is_empty()
    }

    pub fn is_active(&self) -> bool {
        self.has_quick() || !self.text.trim().is_empty()
    }

    fn matches(&self, e: &Entry, needle: &str) -> bool {
        (needle.is_empty() || fold(&e.name).contains(needle))
            && self.since.is_none_or(|t| e.mtime >= t || e.created.is_some_and(|c| c >= t))
            && (self.types.is_empty() || type_label(&e.path).is_some_and(|l| self.types.contains(&l)))
    }
}

/// What the quick-filter chips show, over the whole library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuickCounts {
    pub today: usize,
    /// Type label and file count, most files first, then by name.
    pub types: Vec<(String, usize)>,
}

/// One section being built, with what sections are sorted on.
struct Group<'a> {
    dir: &'a str,
    lower: String,
    newest: Option<SystemTime>,
    total: u64,
    items: Vec<&'a Entry>,
}

fn comp_key(c: Component) -> String {
    fold(&c.as_os_str().to_string_lossy())
}

/// Folded map key; paths are case-insensitive.
fn map_key(path: &Path) -> PathBuf {
    path.components().map(comp_key).collect()
}

/// `/`-joined directory of `path` below `root`, or `None` if outside it.
fn rel_dir_of(root: &Path, path: &Path) -> Option<String> {
    let mut rc = root.components().map(comp_key);
    let mut pc = path.parent()?.components();
    for r in rc.by_ref() {
        if comp_key(pc.next()?) != r {
            return None;
        }
    }
    let parts: Vec<_> = pc.map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    Some(parts.join("/"))
}

pub(crate) fn make_entry(path: &Path, rel_dir: String) -> Option<Entry> {
    entry_of(path.to_path_buf(), rel_dir, path.metadata().ok()?)
}

fn entry_of(path: PathBuf, rel_dir: String, meta: Metadata) -> Option<Entry> {
    if !meta.is_file() {
        return None;
    }
    path.file_name()?;
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let created = meta.created().ok();
    Some(Entry { created, ..Entry::new(path, rel_dir, mtime, meta.len()) })
}

/// Threads walking a tree; measured on 134k folders, more than this gains nothing.
const WALKERS: usize = 6;
/// Entries a walker hands over at once, so that one huge folder shows before it is read through.
const CHUNK: usize = 256;
/// Longest wait between two batches; the delay doubles up to it.
const MAX_BATCH_EVERY: Duration = Duration::from_secs(1);

/// Folders left to read, each with its `rel_dir`.
#[derive(Default)]
struct Queue {
    dirs: Vec<(PathBuf, String)>,
    /// Walkers reading a folder, which may still add to `dirs`.
    busy: usize,
}

/// A folder being read: given back even if reading it panics, or the other walkers wait for ever.
struct Reading<'a, 'b>(&'a Walk<'b>);

impl Drop for Reading<'_, '_> {
    fn drop(&mut self) {
        self.0.lock().busy -= 1;
        self.0.more.notify_all();
    }
}

struct Walk<'a> {
    recursive: bool,
    ignored: &'a Ignored,
    stop: &'a AtomicBool,
    queue: Mutex<Queue>,
    more: Condvar,
}

impl Walk<'_> {
    /// Reads one folder, handing its files to `tx` and returning its subfolders.
    fn list(
        &self,
        dir: &Path,
        rel: &str,
        tx: &Sender<io::Result<Vec<Entry>>>,
        subdirs: &mut Vec<(PathBuf, String)>,
    ) -> io::Result<()> {
        let mut found = Vec::new();
        let result = std::fs::read_dir(dir).and_then(|items| {
            for item in items {
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
                let item = item?;
                let path = item.path();
                #[cfg(test)]
                tests::injected_fault(&path)?;
                let ft = item.file_type()?;
                if ft.is_dir() {
                    if self.recursive && !self.ignored.matches(&path) {
                        let name = item.file_name();
                        let name = name.to_string_lossy();
                        let below = if rel.is_empty() { name.into_owned() } else { format!("{rel}/{name}") };
                        subdirs.push((path, below));
                    }
                } else if is_supported(&path) {
                    let meta = if ft.is_file() { listed_metadata(&item) } else { path.metadata() };
                    found.extend(meta.ok().and_then(|m| entry_of(path, rel.to_owned(), m)));
                    if found.len() >= CHUNK {
                        let _ = tx.send(Ok(std::mem::take(&mut found)));
                    }
                }
            }
            Ok(())
        });
        if !found.is_empty() {
            let _ = tx.send(Ok(found));
        }
        result
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes folders off the queue until none is left or the scan is stopped.
    fn run(&self, tx: &Sender<io::Result<Vec<Entry>>>) {
        loop {
            let (dir, rel) = {
                let mut queue = self.lock();
                loop {
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if let Some(next) = queue.dirs.pop() {
                        queue.busy += 1;
                        break next;
                    }
                    if queue.busy == 0 {
                        return;
                    }
                    queue = self.more.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            };
            let _reading = Reading(self);
            let mut subdirs = Vec::new();
            if let Err(e) = self.list(&dir, &rel, tx, &mut subdirs) {
                if rel.is_empty() {
                    // The root itself: the whole scan fails, so its subfolders are not worth reading.
                    let _ = tx.send(Err(e));
                    subdirs.clear();
                } else {
                    log::warn!("skipping unreadable dir {}: {e}", dir.display());
                }
            }
            self.lock().dirs.append(&mut subdirs);
        }
    }
}

/// Walks `root` on several threads, never entering an `ignored` folder; an unreadable `root` is
/// the only error.
///
/// With `first_after`, what is found goes to `batch` as the walk goes, the first time after that
/// delay, and only the rest is returned. Setting `stop` ends the walk early.
pub fn scan_in_batches(
    root: &Path,
    recursive: bool,
    ignored: &Ignored,
    stop: &AtomicBool,
    first_after: Option<Duration>,
    mut batch: impl FnMut(Vec<Entry>),
) -> io::Result<Vec<Entry>> {
    let walkers = if recursive { std::thread::available_parallelism().map_or(2, |n| n.get()).min(WALKERS) } else { 1 };
    let queue = Queue { dirs: vec![(root.to_path_buf(), String::new())], busy: 0 };
    let walk = Walk { recursive, ignored, stop, queue: Mutex::new(queue), more: Condvar::new() };
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::scope(|scope| {
        for _ in 0..walkers {
            let (walk, tx) = (&walk, tx.clone());
            scope.spawn(move || walk.run(&tx));
        }
        drop(tx);
        let mut pending = Vec::new();
        let mut every = first_after.unwrap_or_default();
        let mut due = Instant::now() + every;
        loop {
            let received = if pending.is_empty() || first_after.is_none() {
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                rx.recv_deadline(due)
            };
            match received {
                Ok(Ok(mut found)) => pending.append(&mut found),
                Ok(Err(e)) => return Err(e),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(pending),
            }
            if first_after.is_some() && !pending.is_empty() && Instant::now() >= due {
                batch(std::mem::take(&mut pending));
                every = (every * 2).min(MAX_BATCH_EVERY);
                due = Instant::now() + every;
            }
        }
    })
}

pub fn scan(root: &Path, recursive: bool) -> io::Result<Vec<Entry>> {
    scan_in_batches(root, recursive, &Ignored::default(), &AtomicBool::new(false), None, |_| {})
}

pub struct Library {
    root: PathBuf,
    recursive: bool,
    /// Keyed by `Entry::path` as text: looking up a listed path then needs no folding,
    /// and hashing it is several times cheaper than hashing a `Path`, component by component.
    entries: HashMap<OsString, Entry>,
    /// Folded path to `Entry::path`, for the other spellings.
    spellings: HashMap<PathBuf, OsString>,
    /// Folded folders that hold entries, with how many, to answer "is anything under this path".
    folders: BTreeMap<PathBuf, usize>,
}

impl Library {
    pub fn new(root: PathBuf, recursive: bool) -> Self {
        Self { root, recursive, entries: HashMap::new(), spellings: HashMap::new(), folders: BTreeMap::new() }
    }

    pub fn replace_all(&mut self, entries: Vec<Entry>) {
        self.entries = HashMap::with_capacity(entries.len());
        self.spellings = HashMap::with_capacity(entries.len());
        self.folders.clear();
        for entry in entries {
            self.insert(entry);
        }
    }

    /// Whether `entries` are the listed files, none of them changed.
    pub fn lists_exactly(&self, entries: &[Entry]) -> bool {
        entries.len() == self.entries.len()
            && entries.iter().all(|new| {
                self.entries
                    .get(new.path.as_os_str())
                    .is_some_and(|old| old.thumb_key == new.thumb_key && old.created == new.created)
            })
    }

    /// Adds what a scan found on top of what is listed.
    pub fn extend(&mut self, entries: Vec<Entry>) {
        self.entries.reserve(entries.len());
        self.spellings.reserve(entries.len());
        for entry in entries {
            // A file listed as it is keeps its size, its failure and its highlight.
            if !self.entries.get(entry.path.as_os_str()).is_some_and(|old| old.thumb_key == entry.thumb_key) {
                self.insert(entry);
            }
        }
    }

    /// Takes out and returns the entries `gone` picks.
    pub fn remove_where(&mut self, mut gone: impl FnMut(&Entry) -> bool) -> Vec<Entry> {
        let keys: Vec<OsString> = self.entries.iter().filter(|(_, e)| gone(e)).map(|(k, _)| k.clone()).collect();
        let removed: Vec<Entry> = keys.iter().filter_map(|k| self.entries.remove(k)).collect();
        for entry in &removed {
            self.spellings.remove(&entry.folded);
            self.uncount(entry);
        }
        removed
    }

    /// Takes out what is listed under `path`, a folder that is gone or moved away. Cheap when
    /// nothing is listed there, which is the case of a temporary file that was renamed.
    pub fn remove_under(&mut self, path: &Path) -> Vec<Entry> {
        let dir = map_key(path);
        let listed = self.folders.range(dir.clone()..).next().is_some_and(|(folder, _)| folder.starts_with(&dir));
        // Still a folder: it came back before this was applied.
        if !listed || path.is_dir() {
            return Vec::new();
        }
        self.remove_where(|e| e.folded.starts_with(&dir))
    }

    fn count(&mut self, entry: &Entry) {
        let Some(folder) = entry.folded.parent() else { return };
        match self.folders.get_mut(folder) {
            Some(held) => *held += 1,
            None => {
                self.folders.insert(folder.to_path_buf(), 1);
            }
        }
    }

    fn uncount(&mut self, entry: &Entry) {
        let Some(folder) = entry.folded.parent() else { return };
        if let Some(held) = self.folders.get_mut(folder) {
            *held -= 1;
            if *held == 0 {
                self.folders.remove(folder);
            }
        }
    }

    /// The `rel_dir` a file at `path` would be listed under; `None` outside the folder.
    pub fn rel_dir(&self, path: &Path) -> Option<String> {
        rel_dir_of(&self.root, path)
    }

    /// Adds `entry`, replacing any other spelling of the same file.
    fn insert(&mut self, entry: Entry) {
        let listed = entry.path.as_os_str().to_owned();
        self.count(&entry);
        if let Some(old) = self.spellings.insert(entry.folded.clone(), listed.clone())
            && old != listed
            && let Some(replaced) = self.entries.remove(&old)
        {
            self.uncount(&replaced);
        }
        if let Some(replaced) = self.entries.insert(listed, entry) {
            self.uncount(&replaced);
        }
    }

    /// Returns true when a new entry was added. `Rescan` is the caller's job.
    pub fn apply(&mut self, change: &FsChange, now: Instant) -> bool {
        match change {
            FsChange::Rescan => false,
            FsChange::Remove(p) => {
                if let Some(exact) = self.spellings.remove(&map_key(p))
                    && let Some(removed) = self.entries.remove(&exact)
                {
                    self.uncount(&removed);
                }
                false
            }
            FsChange::Upsert(p) => {
                if !is_supported(p) {
                    return false;
                }
                let Some(rel) = rel_dir_of(&self.root, p) else { return false };
                if !self.recursive && !rel.is_empty() {
                    return false;
                }
                if let Some(e) = self.get_mut(p) {
                    if let Ok(m) = p.metadata() {
                        e.mtime = m.modified().unwrap_or(e.mtime);
                        e.created = m.created().ok().or(e.created);
                        e.size = m.len();
                    }
                    e.dims = None;
                    e.triangles = None;
                    e.duration = None;
                    e.no_preview = false;
                    e.error = false;
                    e.unavailable = None;
                    e.thumb_key = key_for_folded(&e.folded.to_string_lossy(), e.mtime, e.size);
                    return false;
                }
                let Some(mut e) = make_entry(p, rel) else { return false };
                e.arrived_at = Some(now);
                self.insert(e);
                true
            }
        }
    }

    pub fn get(&self, path: &Path) -> Option<&Entry> {
        self.entries
            .get(path.as_os_str())
            .or_else(|| self.entries.get(self.spellings.get(&map_key(path))?))
    }

    pub fn get_mut(&mut self, path: &Path) -> Option<&mut Entry> {
        if !self.entries.contains_key(path.as_os_str()) {
            return self.entries.get_mut(self.spellings.get(&map_key(path))?);
        }
        self.entries.get_mut(path.as_os_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    /// Lets every failed entry be retried.
    pub fn clear_errors(&mut self) {
        for entry in self.entries.values_mut() {
            entry.error = false;
            entry.unavailable = None;
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Counts for the quick-filter chips; `since` is the start of today.
    pub fn quick_counts(&self, since: SystemTime) -> QuickCounts {
        let mut today = 0;
        let mut by_extension: HashMap<Option<&OsStr>, (&Path, usize)> = HashMap::new();
        for e in self.entries.values() {
            today += usize::from(e.mtime >= since || e.created.is_some_and(|c| c >= since));
            by_extension.entry(e.path.extension()).or_insert((&e.path, 0)).1 += 1;
        }
        let mut by_type: HashMap<String, usize> = HashMap::new();
        for (path, count) in by_extension.into_values() {
            if let Some(label) = type_label(path) {
                *by_type.entry(label).or_default() += count;
            }
        }
        let mut types: Vec<_> = by_type.into_iter().collect();
        types.sort_by(|(na, ca), (nb, cb)| cb.cmp(ca).then_with(|| na.cmp(nb)));
        QuickCounts { today, types }
    }

    /// Entries grouped by folder, keeping those that match `filter`.
    pub fn sections(&self, sort: SortOrder, filter: &Filter, flat: bool) -> Vec<Section> {
        let needle = fold(filter.text.trim());
        let mut groups: HashMap<&str, Vec<&Entry>> = HashMap::new();
        for e in self.entries.values().filter(|e| filter.matches(e, &needle)) {
            groups.entry(if flat { "" } else { e.rel_dir.as_str() }).or_default().push(e);
        }
        let mut sections: Vec<Group> = groups
            .into_iter()
            .map(|(dir, mut items)| {
                items.sort_unstable_by(|a, b| {
                    let name = || a.sort_name.cmp(&b.sort_name);
                    match sort {
                        SortOrder::DateDesc => b.mtime.cmp(&a.mtime).then_with(name),
                        SortOrder::DateAsc => a.mtime.cmp(&b.mtime).then_with(name),
                        SortOrder::NameAsc => name(),
                        SortOrder::NameDesc => name().reverse(),
                        SortOrder::SizeDesc => b.size.cmp(&a.size).then_with(name),
                        SortOrder::SizeAsc => a.size.cmp(&b.size).then_with(name),
                    }
                    .then_with(|| a.path.cmp(&b.path))
                });
                Group {
                    dir,
                    lower: dir.to_lowercase(),
                    newest: items.iter().map(|e| e.mtime).max(),
                    total: items.iter().map(|e| e.size).sum(),
                    items,
                }
            })
            .collect();
        sections.sort_unstable_by(|a, b| {
            (!a.dir.is_empty()).cmp(&!b.dir.is_empty()).then_with(|| match sort {
                SortOrder::DateDesc => b.newest.cmp(&a.newest),
                SortOrder::DateAsc => a.newest.cmp(&b.newest),
                SortOrder::NameAsc => a.lower.cmp(&b.lower),
                SortOrder::NameDesc => b.lower.cmp(&a.lower),
                SortOrder::SizeDesc => b.total.cmp(&a.total),
                SortOrder::SizeAsc => a.total.cmp(&b.total),
            })
            .then_with(|| a.dir.cmp(b.dir))
        });
        sections
            .into_iter()
            .map(|g| Section {
                rel_dir: g.dir.to_string(),
                items: g.items.into_iter().map(|e| e.path.clone()).collect(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::time::Duration;

    /// Fails the listing, or panics, on a file named for it; no real disk does that on demand.
    pub(super) fn injected_fault(path: &Path) -> io::Result<()> {
        match path.file_name().and_then(|n| n.to_str()) {
            Some("injected-panic") => panic!("injected"),
            Some("zz-injected-error") => Err(io::Error::other("injected")),
            _ => Ok(()),
        }
    }

    #[test]
    fn a_walker_that_panics_ends_the_scan_instead_of_hanging_it() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..50 {
            touch(&d.path().join(format!("{i}/a.png")), 10);
        }
        touch(&d.path().join("7/deep/injected-panic"), 10);
        let root = d.path().to_path_buf();
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let ended = std::panic::catch_unwind(|| scan(&root, true).map(|e| e.len()));
            let _ = tx.send(ended.is_err());
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(20)), Ok(true), "the scan must end, in a panic");
    }

    #[test]
    fn a_root_that_fails_half_read_is_an_error_and_is_not_walked() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("sub/a.png"), 10);
        touch(&d.path().join("zz-injected-error"), 10);
        // Listings come in no set order: the fault must come after a folder is queued.
        let fault_first = || fs::read_dir(d.path()).unwrap().next().unwrap().unwrap().file_name() == "zz-injected-error";
        for i in 0..200 {
            if fault_first() {
                touch(&d.path().join(format!("other{i}/a.png")), 10);
            }
        }
        assert!(!fault_first(), "no listing order puts a folder first");
        assert!(scan(d.path(), true).is_err());

        let (ignored, stop) = (Ignored::default(), AtomicBool::new(false));
        let queue = Queue { dirs: vec![(d.path().to_path_buf(), String::new())], busy: 0 };
        let walk = Walk { recursive: true, ignored: &ignored, stop: &stop, queue: Mutex::new(queue), more: Condvar::new() };
        let (tx, rx) = crossbeam_channel::unbounded();
        walk.run(&tx);
        drop(tx);
        let sent: Vec<_> = rx.iter().collect();
        assert!(sent.iter().any(Result::is_err));
        assert!(sent.iter().flatten().flatten().all(|e| e.rel_dir.is_empty()), "no subfolder was read");
    }

    /// A fixed "start of today" for the tests that build entries by hand.
    fn noon() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }

    fn touch(path: &Path, age_secs: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let f = File::create(path).unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        f.set_modified(t).unwrap();
    }

    fn names(lib: &Library, sort: SortOrder) -> Vec<String> {
        lib.sections(sort, &Filter::default(), false)
            .iter()
            .flat_map(|s| s.items.iter().map(|p| lib.get(p).unwrap().name.clone()))
            .collect()
    }

    fn lib_of(dir: &Path, recursive: bool) -> Library {
        let mut lib = Library::new(dir.to_path_buf(), recursive);
        lib.replace_all(scan(dir, recursive).unwrap());
        lib
    }

    #[test]
    fn scan_flat_ignores_subdirs_and_non_images() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("a.png"), 10);
        touch(&d.path().join("b.txt"), 10);
        touch(&d.path().join("sub/c.png"), 10);
        let es = scan(d.path(), false).unwrap();
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].name, "a.png");
        assert_eq!(es[0].rel_dir, "");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_composed_filter_finds_a_decomposed_name() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("e\u{301}te\u{301}.png"), 10);
        let lib = lib_of(d.path(), false);
        let sections = lib.sections(SortOrder::NameAsc, &Filter::named("\u{e9}t\u{e9}"), false);
        assert_eq!(sections.iter().map(|s| s.items.len()).sum::<usize>(), 1);
    }

    #[test]
    fn scan_recursive_sets_rel_dir() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("sub/deep/x.png"), 10);
        let es = scan(d.path(), true).unwrap();
        assert_eq!(es.len(), 1);
        assert_eq!(es[0].rel_dir, "sub/deep");
    }

    #[test]
    fn scan_missing_dir_is_err() {
        let d = tempfile::tempdir().unwrap();
        assert!(scan(&d.path().join("nope"), false).is_err());
    }

    #[test]
    fn batches_and_the_rest_make_up_the_whole_tree() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..40 {
            touch(&d.path().join(format!("{}/deep/{i}.png", i % 7)), 10);
        }
        touch(&d.path().join("root.png"), 10);
        let (mut names, mut batches) = (Vec::new(), 0);
        let take = |found: Vec<Entry>| found.into_iter().map(|e| (e.rel_dir, e.name)).collect::<Vec<_>>();
        let (all, go) = (Ignored::default(), AtomicBool::new(false));
        let rest = scan_in_batches(d.path(), true, &all, &go, Some(Duration::ZERO), |b| {
            batches += 1;
            names.extend(take(b));
        });
        assert!(batches >= 1, "what is found first is handed over before the end");
        names.extend(take(rest.unwrap()));
        names.sort();
        let mut whole = take(scan(d.path(), true).unwrap());
        whole.sort();
        assert_eq!(names, whole);
        assert_eq!(whole.len(), 41);
        assert!(whole.contains(&("3/deep".to_owned(), "3.png".to_owned())));
    }

    #[test]
    fn a_stopped_scan_reads_nothing_more() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("sub/a.png"), 10);
        let stop = AtomicBool::new(true);
        let found = scan_in_batches(d.path(), true, &Ignored::default(), &stop, None, |_| {}).unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn an_ignored_folder_is_not_walked_but_the_opened_one_is() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("chrome-opened");
        for file in ["a.png", "chrome-1/b.png", "chrome-1/deep/c.png", "keep/chrome-2/d.png", "keep/e.png"] {
            touch(&root.join(file), 10);
        }
        let rules = Ignored::new(&["Chrome-*".to_owned()]);
        let found = scan_in_batches(&root, true, &rules, &AtomicBool::new(false), None, |_| {}).unwrap();
        let mut names: Vec<_> = found.iter().map(|e| e.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["a.png", "e.png"]);
    }

    #[test]
    fn a_path_pattern_counts_the_opened_folder_as_a_parent() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("profiles");
        for file in ["chrome-a/a.png", "x/chrome-a/b.png"] {
            touch(&root.join(file), 10);
        }
        let rules = Ignored::new(&["profiles/chrome-*".to_owned()]);
        let found = scan_in_batches(&root, true, &rules, &AtomicBool::new(false), None, |_| {}).unwrap();
        assert_eq!(found.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["b.png"]);
    }

    #[test]
    fn a_folder_that_is_gone_takes_what_it_listed_and_nothing_else() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        for file in ["a.png", "Gone/b.png", "Gone/deep/c.png", "Gone-not/d.png", "kept/e.png"] {
            touch(&root.join(file), 10);
        }
        let mut lib = lib_of(root, true);
        // Still there, and a path nothing is listed under: nothing goes.
        assert!(lib.remove_under(&root.join("Gone")).is_empty());
        assert!(lib.remove_under(&root.join("a.tmp")).is_empty());
        fs::remove_dir_all(root.join("Gone")).unwrap();
        let mut gone: Vec<_> = lib.remove_under(&root.join("gone")).into_iter().map(|e| e.name).collect();
        gone.sort();
        assert_eq!(gone, ["b.png", "c.png"]);
        assert_eq!(lib.len(), 3);
        assert!(lib.remove_under(&root.join("Gone")).is_empty());
    }

    #[test]
    fn folder_counts_follow_every_way_in_and_out() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        touch(&root.join("sub/a.png"), 10);
        let mut lib = lib_of(root, true);
        lib.extend(scan(root, true).unwrap());
        lib.apply(&FsChange::Upsert(root.join("sub/a.png")), Instant::now());
        lib.apply(&FsChange::Remove(root.join("sub/a.png")), Instant::now());
        assert!(lib.folders.is_empty());
        lib.replace_all(scan(root, true).unwrap());
        assert_eq!(lib.folders.values().copied().collect::<Vec<_>>(), [1]);
        lib.remove_where(|_| true);
        assert!(lib.folders.is_empty());
    }

    #[test]
    fn sort_date_desc_default() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("old.png"), 100);
        touch(&d.path().join("new.png"), 1);
        let lib = lib_of(d.path(), false);
        assert_eq!(SortOrder::default(), SortOrder::DateDesc);
        assert_eq!(names(&lib, SortOrder::DateDesc), ["new.png", "old.png"]);
        assert_eq!(names(&lib, SortOrder::DateAsc), ["old.png", "new.png"]);
    }

    #[test]
    fn sort_name_case_insensitive() {
        let d = tempfile::tempdir().unwrap();
        for n in ["b.png", "A.png", "c.png"] {
            touch(&d.path().join(n), 10);
        }
        let lib = lib_of(d.path(), false);
        assert_eq!(names(&lib, SortOrder::NameAsc), ["A.png", "b.png", "c.png"]);
        assert_eq!(names(&lib, SortOrder::NameDesc), ["c.png", "b.png", "A.png"]);
    }

    #[test]
    fn sort_size_orders_items_and_breaks_ties_by_name() {
        let d = tempfile::tempdir().unwrap();
        for (n, bytes) in [("b.png", 10), ("a.png", 10), ("big.png", 500), ("small.png", 1)] {
            touch(&d.path().join(n), 10);
            fs::write(d.path().join(n), vec![0u8; bytes]).unwrap();
        }
        let lib = lib_of(d.path(), false);
        assert_eq!(names(&lib, SortOrder::SizeDesc), ["big.png", "a.png", "b.png", "small.png"]);
        assert_eq!(names(&lib, SortOrder::SizeAsc), ["small.png", "a.png", "b.png", "big.png"]);
    }

    #[test]
    fn sections_by_size_use_folder_total() {
        let d = tempfile::tempdir().unwrap();
        for (n, bytes) in [("root.png", 1), ("many/a.png", 30), ("many/b.png", 30), ("one/c.png", 50)] {
            touch(&d.path().join(n), 10);
            fs::write(d.path().join(n), vec![0u8; bytes]).unwrap();
        }
        let lib = lib_of(d.path(), true);
        let dirs = |s| lib.sections(s, &Filter::default(), false).into_iter().map(|s| s.rel_dir).collect::<Vec<_>>();
        assert_eq!(dirs(SortOrder::SizeDesc), ["", "many", "one"]);
        assert_eq!(dirs(SortOrder::SizeAsc), ["", "one", "many"]);
    }

    #[test]
    fn sections_root_first_then_by_latest_mtime() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("root.png"), 500);
        touch(&d.path().join("older/o.png"), 200);
        touch(&d.path().join("newer/n.png"), 5);
        let lib = lib_of(d.path(), true);
        let dirs: Vec<_> = lib
            .sections(SortOrder::DateDesc, &Filter::default(), false)
            .into_iter()
            .map(|s| s.rel_dir)
            .collect();
        assert_eq!(dirs, ["", "newer", "older"]);
        let dirs: Vec<_> = lib
            .sections(SortOrder::NameAsc, &Filter::default(), false)
            .into_iter()
            .map(|s| s.rel_dir)
            .collect();
        assert_eq!(dirs, ["", "newer", "older"]);
    }

    #[test]
    fn sections_with_equal_sort_keys_are_ordered_by_rel_dir() {
        let d = tempfile::tempdir().unwrap();
        let t = SystemTime::now() - Duration::from_secs(50);
        for name in ["Beta", "alpha", "ALPHA2"] {
            let p = d.path().join(name).join("x.png");
            touch(&p, 0);
            File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        for _ in 0..20 {
            let lib = lib_of(d.path(), true);
            let dirs: Vec<_> = lib.sections(SortOrder::DateDesc, &Filter::default(), false).into_iter().map(|s| s.rel_dir).collect();
            assert_eq!(dirs, ["ALPHA2", "Beta", "alpha"]);
        }
    }

    #[test]
    fn filter_matches_name_only_ignoring_case_and_empty_sections() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("Cat.png"), 10);
        touch(&d.path().join("dog.png"), 10);
        touch(&d.path().join("cats/dog2.png"), 10);
        touch(&d.path().join("birds/owl.png"), 10);
        let lib = lib_of(d.path(), true);
        let found = |q: &str| -> Vec<String> {
            let mut v: Vec<_> = lib
                .sections(SortOrder::NameAsc, &Filter::named(q), false)
                .iter()
                .flat_map(|s| s.items.iter().map(|p| lib.get(p).unwrap().name.clone()))
                .collect();
            v.sort();
            v
        };
        assert_eq!(found("CAT"), ["Cat.png"]);
        assert_eq!(found("  dog "), ["dog.png", "dog2.png"]);
        assert_eq!(found("   ").len(), 4);
        let dirs: Vec<_> = lib.sections(SortOrder::NameAsc, &Filter::named("owl"), false).into_iter().map(|s| s.rel_dir).collect();
        assert_eq!(dirs, ["birds"]);
        assert!(lib.sections(SortOrder::NameAsc, &Filter::named("zzz"), false).is_empty());
    }

    /// A library of in-memory entries: (name, modified, created), as seconds relative to `noon()`.
    fn lib_with(files: &[(&str, i64, Option<i64>)]) -> Library {
        let time = |secs: i64| {
            let d = Duration::from_secs(secs.unsigned_abs());
            if secs >= 0 { noon() + d } else { noon() - d }
        };
        let entries = files.iter().map(|(name, m, c)| {
            let entry = Entry::new(PathBuf::from(name), String::new(), time(*m), 1);
            Entry { created: c.map(time), ..entry }
        });
        let mut lib = Library::new(PathBuf::new(), false);
        lib.replace_all(entries.collect());
        lib
    }

    fn matching(lib: &Library, filter: &Filter) -> Vec<String> {
        let mut v: Vec<_> = lib
            .sections(SortOrder::NameAsc, filter, false)
            .iter()
            .flat_map(|s| s.items.iter().map(|p| p.to_string_lossy().into_owned()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn today_filter_keeps_files_modified_or_created_since_the_given_instant() {
        let lib = lib_with(&[
            ("modified.png", 10, Some(-500)),
            ("created.png", -500, Some(10)),
            ("neither.png", -500, Some(-400)),
            ("no_birth.png", -500, None),
            ("no_birth_today.png", 10, None),
        ]);
        let today = Filter { since: Some(noon()), ..Filter::default() };
        assert_eq!(matching(&lib, &today), ["created.png", "modified.png", "no_birth_today.png"]);
        assert_eq!(matching(&lib, &Filter::default()).len(), 5);
    }

    #[test]
    fn type_filter_ors_selected_types_and_merges_aliases() {
        let lib = lib_with(&[("a.png", 0, None), ("b.jpeg", 0, None), ("c.JPG", 0, None), ("d.tiff", 0, None), ("e.glb", 0, None)]);
        let types = |labels: &[&str]| Filter { types: labels.iter().map(|l| (*l).to_owned()).collect(), ..Filter::default() };
        assert_eq!(matching(&lib, &types(&["JPG"])), ["b.jpeg", "c.JPG"]);
        assert_eq!(matching(&lib, &types(&["PNG", "TIF"])), ["a.png", "d.tiff"]);
        assert_eq!(matching(&lib, &types(&["GLB", "JPG", "PNG"])).len(), 4);
        assert!(matching(&lib, &types(&["BLEND"])).is_empty());
    }

    #[test]
    fn name_today_and_types_combine_with_and() {
        let lib = lib_with(&[("cat.png", 10, None), ("cat.jpg", 10, None), ("dog.png", 10, None), ("cat_old.png", -10, None)]);
        let filter = Filter {
            text: " CAT ".to_owned(),
            since: Some(noon()),
            types: ["PNG".to_owned()].into(),
        };
        assert_eq!(matching(&lib, &filter), ["cat.png"]);
        assert!(filter.is_active() && filter.has_quick());
        assert!(Filter::named("cat").is_active() && !Filter::named("cat").has_quick());
        assert!(!Filter::named("  ").is_active());
    }

    #[test]
    fn quick_counts_cover_the_whole_library_sorted_by_count_then_name() {
        let lib = lib_with(&[
            ("a.png", 10, None),
            ("b.png", -10, None),
            ("c.jpeg", 10, None),
            ("d.jpg", -10, None),
            ("e.glb", -10, Some(10)),
            ("f.blend", -10, None),
        ]);
        let counts = lib.quick_counts(noon());
        assert_eq!(counts.today, 3);
        let types: Vec<_> = counts.types.iter().map(|(n, c)| (n.as_str(), *c)).collect();
        assert_eq!(types, [("JPG", 2), ("PNG", 2), ("BLEND", 1), ("GLB", 1)]);
    }

    #[test]
    fn flat_sections_merge_folders_in_one_sorted_list() {
        let d = tempfile::tempdir().unwrap();
        touch(&d.path().join("a/old.png"), 300);
        touch(&d.path().join("b/mid.png"), 200);
        touch(&d.path().join("a/new.png"), 100);
        touch(&d.path().join("b/other.png"), 50);
        let lib = lib_of(d.path(), true);
        let flat = |q: &str| -> Vec<String> {
            let sections = lib.sections(SortOrder::DateDesc, &Filter::named(q), true);
            assert!(sections.len() <= 1 && sections.iter().all(|s| s.rel_dir.is_empty()));
            sections.iter().flat_map(|s| s.items.iter().map(|p| lib.get(p).unwrap().name.clone())).collect()
        };
        assert_eq!(flat(""), ["other.png", "new.png", "mid.png", "old.png"]);
        assert_eq!(flat("o"), ["other.png", "old.png"]);
        assert!(flat("zzz").is_empty());
    }

    #[test]
    fn upsert_new_returns_true_and_marks_arrival() {
        let d = tempfile::tempdir().unwrap();
        let mut lib = lib_of(d.path(), false);
        let p = d.path().join("n.png");
        touch(&p, 1);
        let now = Instant::now();
        assert!(lib.apply(&FsChange::Upsert(p.clone()), now));
        assert_eq!(lib.get(&p).unwrap().arrived_at, Some(now));
        assert_eq!(lib.len(), 1);
    }

    #[test]
    fn modify_clears_error() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.png");
        touch(&p, 10);
        let mut lib = lib_of(d.path(), false);
        lib.get_mut(&p).unwrap().error = true;
        lib.get_mut(&p).unwrap().unavailable = Some("x".into());
        lib.get_mut(&p).unwrap().dims = Some((1, 1));
        assert!(!lib.apply(&FsChange::Upsert(p.clone()), Instant::now()));
        let e = lib.get(&p).unwrap();
        assert!(!e.error);
        assert_eq!(e.unavailable, None);
        assert_eq!(e.dims, None);
    }

    #[test]
    fn remove_drops_entry() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.png");
        touch(&p, 10);
        let mut lib = lib_of(d.path(), false);
        assert!(!lib.apply(&FsChange::Remove(p.clone()), Instant::now()));
        assert!(lib.get(&p).is_none());
        assert_eq!(lib.len(), 0);
    }

    #[test]
    fn upsert_in_subdir_ignored_when_not_recursive() {
        let d = tempfile::tempdir().unwrap();
        let mut lib = lib_of(d.path(), false);
        let p = d.path().join("sub/x.png");
        touch(&p, 1);
        assert!(!lib.apply(&FsChange::Upsert(p), Instant::now()));
        assert_eq!(lib.len(), 0);
    }
}
