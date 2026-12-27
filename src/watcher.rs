use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};
use notify::event::{CreateKind, RemoveKind, RenameMode};
use notify::event::MetadataKind;
#[cfg(target_os = "macos")]
use notify::Watcher;
use notify::{Event, EventKind, PollWatcher, RecommendedWatcher, RecursiveMode};
use notify_debouncer_full::{DebounceEventResult, Debouncer, NoCache, new_debouncer_opt};
#[cfg(target_os = "macos")]
use notify_debouncer_full::DebouncedEvent;

use crate::formats::is_supported;
use crate::ignored::Ignored;
use crate::library::FsChange;

const DEBOUNCE: Duration = Duration::from_millis(200);
const TICK: Duration = Duration::from_millis(100);
const STABLE_FOR: Duration = Duration::from_millis(300);
const ROOT_CHECK: Duration = Duration::from_secs(1);
/// Measured on a 3000-file recursive WSL folder: about 30 ms per scan, 0.5% of a core.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

type Signature = (u64, Option<SystemTime>);

struct Pending {
    signature: Option<Signature>,
    since: Instant,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hint {
    File,
    Folder,
    Unknown,
}

impl From<CreateKind> for Hint {
    fn from(kind: CreateKind) -> Self {
        match kind {
            CreateKind::File => Hint::File,
            CreateKind::Folder => Hint::Folder,
            _ => Hint::Unknown,
        }
    }
}

impl From<RemoveKind> for Hint {
    fn from(kind: RemoveKind) -> Self {
        match kind {
            RemoveKind::File => Hint::File,
            RemoveKind::Folder => Hint::Folder,
            _ => Hint::Unknown,
        }
    }
}

type Rules = Arc<Mutex<Arc<Ignored>>>;

fn current(rules: &Rules) -> Arc<Ignored> {
    rules.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Turns raw events into changes, on its own thread: the OS callback only queues, so that no
/// disk access ever holds it up.
struct Stabilizer {
    root: PathBuf,
    recursive: bool,
    /// Swapped by `FolderWatcher::set_ignored` while watching.
    shared: Rules,
    ignored: Arc<Ignored>,
    pending: HashMap<PathBuf, Pending>,
    /// What the next `flush` sends.
    changes: Vec<FsChange>,
    rescan: bool,
}

/// Held only to keep the OS watcher or poll thread alive.
#[allow(dead_code)]
enum Backend {
    #[cfg(not(target_os = "macos"))]
    Native(Debouncer<RecommendedWatcher, NoCache>),
    #[cfg(target_os = "macos")]
    Native(RecommendedWatcher),
    Poll(Debouncer<PollWatcher, NoCache>),
}

/// True for folders where Windows delivers no change notifications (WSL shares over 9P).
pub fn needs_polling(path: &Path) -> bool {
    is_wsl_path(path) || mapped_remote(path).is_some_and(|remote| is_wsl_path(Path::new(&remote)))
}

/// `\\wsl.localhost\`, `\\wsl$\` and their `\\?\UNC\` forms, case-insensitive.
fn is_wsl_path(path: &Path) -> bool {
    let text = path.to_string_lossy().to_lowercase().replace('/', r"\");
    let rest = text.strip_prefix(r"\\?\unc\").or_else(|| text.strip_prefix(r"\\"));
    rest.is_some_and(|r| ["wsl.localhost\\", "wsl$\\"].iter().any(|host| r.starts_with(host)))
}

/// The UNC target of a mapped drive letter (`Z:` to `\\wsl.localhost\Ubuntu`), if `path` is on one.
#[cfg(windows)]
fn mapped_remote(path: &Path) -> Option<String> {
    use windows::Win32::NetworkManagement::WNet::WNetGetConnectionW;
    use windows::core::{PCWSTR, PWSTR};

    let text = path.to_string_lossy();
    let bytes = text.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let local: Vec<u16> = format!("{}:", bytes[0] as char).encode_utf16().chain([0]).collect();
    let mut buffer = [0u16; 512];
    let mut len = buffer.len() as u32;
    // SAFETY: both pointers reference live buffers and `len` is the capacity of `buffer` in u16s.
    let status = unsafe { WNetGetConnectionW(PCWSTR(local.as_ptr()), Some(PWSTR(buffer.as_mut_ptr())), &mut len) };
    if status.0 != 0 {
        return None;
    }
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..end]))
}

#[cfg(not(windows))]
fn mapped_remote(_path: &Path) -> Option<String> {
    None
}

/// Watches a folder and forwards stabilized changes; dropping it stops watching.
pub struct FolderWatcher {
    _debouncer: Backend,
    ignored: Rules,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FolderWatcher {
    /// Paths are emitted as `root` joined with the relative name, never canonicalized. Nothing is
    /// reported from the `ignored` folders.
    pub fn start(
        root: &Path,
        recursive: bool,
        ignored: Arc<Ignored>,
        tx: Sender<FsChange>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> notify::Result<FolderWatcher> {
        let (queue, events) = crossbeam_channel::unbounded();
        let mode = if recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
        let backend = if needs_polling(root) {
            log::debug!("{} gets no OS notifications, polling every {POLL_INTERVAL:?}", root.display());
            let config = notify::Config::default().with_poll_interval(POLL_INTERVAL);
            let handler = move |result: DebounceEventResult| drop(queue.send(result));
            // NoCache: the default file-id cache walks and opens every file, blocking for seconds.
            let mut debouncer = new_debouncer_opt::<_, PollWatcher, NoCache>(DEBOUNCE, None, handler, NoCache, config)?;
            debouncer.watch(root, mode)?;
            Backend::Poll(debouncer)
        } else {
            watch_native(root, mode, queue)?
        };

        let ignored: Rules = Arc::new(Mutex::new(ignored));
        let mut stabilizer = Stabilizer::new(root.to_path_buf(), recursive, ignored.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let mut root_present = root.is_dir();
        let thread = std::thread::Builder::new()
            .name("watcher-stabilizer".into())
            .spawn(move || {
                let mut last_check = Instant::now();
                while !thread_stop.load(Ordering::Relaxed) {
                    std::thread::sleep(TICK);
                    stabilizer.ignored = current(&stabilizer.shared);
                    stabilizer.drain(&events, &thread_stop);
                    stabilizer.stabilize(&thread_stop);
                    if last_check.elapsed() >= ROOT_CHECK {
                        last_check = Instant::now();
                        stabilizer.rescan |= root_toggled(&stabilizer.root, &mut root_present);
                    }
                    stabilizer.flush(&tx, &*wake);
                }
            })
            .map_err(notify::Error::io)?;

        Ok(FolderWatcher { _debouncer: backend, ignored, stop, thread: Some(thread) })
    }

    /// Changes which folders are reported from, for the events not handled yet.
    pub fn set_ignored(&self, ignored: Arc<Ignored>) {
        *self.ignored.lock().unwrap_or_else(|e| e.into_inner()) = ignored;
    }
}

#[cfg(not(target_os = "macos"))]
fn watch_native(root: &Path, mode: RecursiveMode, queue: Sender<DebounceEventResult>) -> notify::Result<Backend> {
    let handler = move |result: DebounceEventResult| drop(queue.send(result));
    let config = notify::Config::default();
    let mut debouncer = new_debouncer_opt::<_, RecommendedWatcher, NoCache>(DEBOUNCE, None, handler, NoCache, config)?;
    debouncer.watch(root, mode)?;
    Ok(Backend::Native(debouncer))
}

/// Without the debouncer: FSEvents repeats a path's earlier flags, so a deletion arrives as
/// create plus remove, a pair the debouncer cancels. `stabilize` still groups the writes.
#[cfg(target_os = "macos")]
fn watch_native(root: &Path, mode: RecursiveMode, queue: Sender<DebounceEventResult>) -> notify::Result<Backend> {
    let real = fs::canonicalize(root).map_err(notify::Error::io)?;
    let opened = root.to_path_buf();
    let handler = move |result: notify::Result<Event>| {
        let batch = result.map(|mut event| {
            for path in &mut event.paths {
                *path = rebase(path, &real, &opened);
            }
            vec![DebouncedEvent::new(event, Instant::now())]
        });
        drop(queue.send(batch.map_err(|error| vec![error])));
    };
    let mut watcher = notify::recommended_watcher(handler)?;
    watcher.watch(root, mode)?;
    Ok(Backend::Native(watcher))
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The OS watcher dies silently with its root, so existence is polled; true on a change.
fn root_toggled(root: &Path, present: &mut bool) -> bool {
    let now = root.is_dir();
    std::mem::replace(present, now) != now
}

/// `path` with the prefix `real` replaced by `root`, unchanged when it is elsewhere.
#[cfg(target_os = "macos")]
fn rebase(path: &Path, real: &Path, root: &Path) -> PathBuf {
    path.strip_prefix(real).map_or_else(|_| path.to_path_buf(), |rest| root.join(rest))
}

impl Stabilizer {
    fn new(root: PathBuf, recursive: bool, shared: Rules) -> Self {
        let ignored = current(&shared);
        Self { root, recursive, shared, ignored, pending: HashMap::new(), changes: Vec::new(), rescan: false }
    }

    fn handle(&mut self, result: DebounceEventResult) {
        match result {
            Ok(events) => events.iter().for_each(|event| self.apply(event)),
            Err(errors) => {
                log::warn!("watcher errors, rescanning: {errors:?}");
                self.rescan = true;
            }
        }
    }

    /// Handles what is queued now, so that a flood still lets changes out; `stop` cuts it short.
    fn drain(&mut self, events: &Receiver<DebounceEventResult>, stop: &AtomicBool) {
        let queued = events.len();
        let wanted = events.try_iter().take(queued).take_while(|_| !stop.load(Ordering::Relaxed));
        wanted.for_each(|batch| self.handle(batch));
    }

    /// Whether `path` concerns an ignored folder, in which case nothing is done about it.
    fn skips(&self, path: &Path) -> bool {
        self.ignored.covers_path(&self.root, path)
    }

    fn apply(&mut self, event: &Event) {
        let seen: Vec<&PathBuf> = event.paths.iter().filter(|p| !self.skips(p)).collect();
        if seen.is_empty() && !event.paths.is_empty() {
            return;
        }
        if event.need_rescan() {
            self.rescan = true;
            return;
        }
        match event.kind {
            EventKind::Create(kind) => seen.iter().for_each(|path| self.added(path, kind.into())),
            EventKind::Remove(kind) => seen.iter().for_each(|path| self.removed(path, kind.into())),
            EventKind::Modify(notify::event::ModifyKind::Name(mode)) => match (mode, event.paths.as_slice()) {
                (RenameMode::Both, [from, to]) => {
                    let (from_seen, to_seen) = (!self.skips(from), !self.skips(to));
                    if self.recursive && to_seen && to.is_dir() {
                        self.rescan = true;
                        return;
                    }
                    if from_seen {
                        // Gone into an ignored folder, it may have been a folder itself.
                        self.removed(from, if to_seen { Hint::File } else { Hint::Unknown });
                    }
                    if to_seen {
                        self.added(to, Hint::File);
                    }
                }
                (RenameMode::From, _) => seen.iter().for_each(|path| self.removed(path, Hint::Unknown)),
                (RenameMode::To, _) => seen.iter().for_each(|path| self.added(path, Hint::Unknown)),
                _ => {
                    for path in seen {
                        if path.exists() {
                            self.added(path, Hint::Unknown);
                        } else {
                            self.removed(path, Hint::Unknown);
                        }
                    }
                }
            },
            // PollWatcher reports a rewritten file as a bare mtime change.
            EventKind::Modify(notify::event::ModifyKind::Metadata(MetadataKind::WriteTime)) => {
                seen.iter().filter(|p| is_supported(p)).for_each(|path| self.touch(path));
            }
            EventKind::Modify(notify::event::ModifyKind::Metadata(_)) => {}
            EventKind::Modify(_) => seen.iter().filter(|p| is_supported(p)).for_each(|path| self.touch(path)),
            _ => {}
        }
    }

    fn touch(&mut self, path: &Path) {
        self.pending.insert(path.to_path_buf(), Pending { signature: None, since: Instant::now() });
    }

    /// A folder that appeared needs a rescan: what it came with gets no events of its own.
    fn added(&mut self, path: &Path, hint: Hint) {
        if is_supported(path) {
            self.touch(path);
            return;
        }
        // FSEvents repeats a path's creation flag after the folder is gone.
        let folder = if cfg!(target_os = "macos") {
            hint != Hint::File && self.recursive && path.is_dir()
        } else {
            hint == Hint::Folder || (hint == Hint::Unknown && path.is_dir())
        };
        self.rescan |= self.recursive && folder;
    }

    /// A folder that vanished takes its children without an event for each of them.
    fn removed(&mut self, path: &Path, hint: Hint) {
        self.pending.remove(path);
        if is_supported(path) {
            // FSEvents merges the create, rename and remove flags of one path.
            if cfg!(target_os = "macos") && path.exists() {
                self.touch(path);
            } else {
                self.changes.push(FsChange::Remove(path.to_path_buf()));
            }
            return;
        }
        if !self.recursive || hint == Hint::File {
            return;
        }
        // A rename does not say whether it was a file, and atomic writes rename all the time: on
        // macOS the listing drops what it holds under the path, which costs nothing for a file.
        if cfg!(target_os = "macos") {
            self.changes.push(FsChange::Remove(path.to_path_buf()));
        } else {
            self.rescan = true;
        }
    }

    /// Reports the files that stopped changing; `stop` cuts a long pass short.
    fn stabilize(&mut self, stop: &AtomicBool) {
        let now = Instant::now();
        let changes = &mut self.changes;
        self.pending.retain(|path, entry| {
            if stop.load(Ordering::Relaxed) {
                return true;
            }
            let Ok(meta) = fs::metadata(path) else { return false };
            if !meta.is_file() {
                return false;
            }
            let signature = (meta.len(), meta.modified().ok());
            if entry.signature != Some(signature) {
                entry.signature = Some(signature);
                // Stamped once read: a stall since `now` must not count as quiet time.
                entry.since = Instant::now();
                return true;
            }
            if now.duration_since(entry.since) < STABLE_FOR || File::open(path).is_err() {
                return true;
            }
            changes.push(FsChange::Upsert(path.clone()));
            false
        });
    }

    /// Sends what has gathered, with at most one rescan, and wakes the app once.
    fn flush(&mut self, tx: &Sender<FsChange>, wake: &(dyn Fn() + Send + Sync)) {
        if self.changes.is_empty() && !self.rescan {
            return;
        }
        for change in self.changes.drain(..) {
            let _ = tx.send(change);
        }
        if std::mem::take(&mut self.rescan) {
            let _ = tx.send(FsChange::Rescan);
        }
        wake();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use crossbeam_channel::RecvTimeoutError;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    fn png_bytes(seed: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(64, 64, |x, y| image::Rgba([seed, x as u8, y as u8, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn write_png(path: &Path, seed: u8) {
        fs::write(path, png_bytes(seed)).unwrap();
    }

    fn start(dir: &Path, recursive: bool) -> (FolderWatcher, Receiver<FsChange>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = FolderWatcher::start(dir, recursive, Arc::default(), tx, Arc::new(|| {})).unwrap();
        (watcher, rx)
    }

    /// The first change a stabilizer of `root` sends after `event`.
    fn settled(root: &Path, event: &Event) -> Option<FsChange> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut stabilizer = Stabilizer::new(root.to_path_buf(), false, Arc::default());
        stabilizer.apply(event);
        let deadline = Instant::now() + WAIT;
        while rx.is_empty() && Instant::now() < deadline {
            std::thread::sleep(TICK);
            stabilizer.stabilize(&AtomicBool::new(false));
            stabilizer.flush(&tx, &|| {});
        }
        rx.try_recv().ok()
    }

    fn next(rx: &Receiver<FsChange>) -> FsChange {
        rx.recv_timeout(WAIT).expect("expected a change within 5s")
    }

    #[test]
    fn new_file_emits_upsert() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), false);
        let p = dir.path().join("a.png");
        write_png(&p, 1);
        assert_eq!(next(&rx), FsChange::Upsert(p));
    }

    /// Dropping the watcher joins its thread on the UI thread.
    #[test]
    fn a_stopped_watcher_leaves_the_rest_of_a_burst_unhandled() {
        let dir = tempfile::tempdir().unwrap();
        let (queue, events) = crossbeam_channel::unbounded();
        for _ in 0..3 {
            let event = Event::new(EventKind::Create(CreateKind::File)).add_path(dir.path().join("a.png"));
            queue.send(Ok(vec![notify_debouncer_full::DebouncedEvent::new(event, Instant::now())])).unwrap();
        }
        let mut stabilizer = Stabilizer::new(dir.path().to_path_buf(), false, Arc::default());
        stabilizer.drain(&events, &AtomicBool::new(true));
        assert!(stabilizer.pending.is_empty() && !events.is_empty());
        stabilizer.drain(&events, &AtomicBool::new(false));
        assert!(!stabilizer.pending.is_empty() && events.is_empty());
    }

    #[test]
    fn delete_emits_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), false);
        let p = dir.path().join("a.png");
        write_png(&p, 1);
        assert_eq!(next(&rx), FsChange::Upsert(p.clone()));
        fs::remove_file(&p).unwrap();
        assert_eq!(next(&rx), FsChange::Remove(p));
    }

    #[test]
    fn rename_emits_remove_then_upsert() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), false);
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        write_png(&a, 1);
        assert_eq!(next(&rx), FsChange::Upsert(a.clone()));
        fs::rename(&a, &b).unwrap();
        assert_eq!(next(&rx), FsChange::Remove(a));
        assert_eq!(next(&rx), FsChange::Upsert(b));
    }

    #[test]
    fn non_image_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), false);
        fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        let b = dir.path().join("b.png");
        write_png(&b, 2);
        assert_eq!(next(&rx), FsChange::Upsert(b));
    }

    #[test]
    fn slow_writer_emits_once_after_stable() {
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let (_w, rx) = start(dir.path(), false);
            let p = dir.path().join("slow.png");
            let bytes = png_bytes(3);
            // Taken before each write, so that a stall of this thread only widens what is measured.
            let mut began = Instant::now();
            let mut file = File::create(&p).unwrap();
            let mut untouched = Duration::ZERO;
            let mut early = Vec::new();
            for chunk in bytes.chunks(bytes.len().div_ceil(4)) {
                early.extend(rx.recv_timeout(Duration::from_millis(150)));
                let previous = std::mem::replace(&mut began, Instant::now());
                file.write_all(chunk).unwrap();
                file.flush().unwrap();
                untouched = untouched.max(previous.elapsed());
            }
            // Left alone this long, the file may rightly have been reported half written.
            if untouched >= STABLE_FOR {
                continue;
            }
            assert_eq!(early, [], "emitted while the file was being written");
            assert_eq!(next(&rx), FsChange::Upsert(p.clone()));
            assert!(began.elapsed() >= STABLE_FOR, "emitted before the file was stable");
            assert!(crate::formats::decode(&p).is_ok());
            assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Err(RecvTimeoutError::Timeout));
            return;
        }
        panic!("5 tries, and this machine never kept two writes less than {STABLE_FOR:?} apart");
    }

    #[test]
    fn directory_create_and_remove_rescan_when_recursive() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), true);
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        assert_eq!(next(&rx), FsChange::Rescan);
        fs::remove_dir(&sub).unwrap();
        // On macOS the listing drops what was under it, without reading the tree again.
        let gone = if cfg!(target_os = "macos") { FsChange::Remove(sub) } else { FsChange::Rescan };
        assert_eq!(next(&rx), gone);
    }

    #[test]
    fn root_vanishing_and_reappearing_rescans() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("watched");
        fs::create_dir(&root).unwrap();
        let (_w, rx) = start(&root, false);
        fs::remove_dir(&root).unwrap();
        assert_eq!(next(&rx), FsChange::Rescan);
        fs::create_dir(&root).unwrap();
        assert_eq!(next(&rx), FsChange::Rescan);
    }

    #[test]
    fn root_toggled_reports_each_transition_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("r");
        let mut present = false;
        assert!(!root_toggled(&root, &mut present));
        fs::create_dir(&root).unwrap();
        assert!(root_toggled(&root, &mut present));
        assert!(!root_toggled(&root, &mut present));
        fs::remove_dir(&root).unwrap();
        assert!(root_toggled(&root, &mut present));
    }

    #[test]
    fn burst_of_200_files_all_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), false);
        let expected: std::collections::HashSet<PathBuf> =
            (0..200).map(|i| dir.path().join(format!("img{i:03}.png"))).collect();
        for (i, p) in expected.iter().enumerate() {
            write_png(p, i as u8);
        }
        let mut seen = std::collections::HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.len() < expected.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(FsChange::Upsert(p)) => assert!(seen.insert(p.clone()), "duplicate {p:?}"),
                Ok(other) => panic!("unexpected {other:?}"),
                Err(_) => break,
            }
        }
        assert_eq!(seen, expected);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Err(RecvTimeoutError::Timeout));
    }

    fn ignoring(patterns: &[&str]) -> Arc<Ignored> {
        Arc::new(Ignored::new(&patterns.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>()))
    }

    #[test]
    fn nothing_is_reported_from_an_ignored_folder_and_a_new_list_reaches_the_watcher() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("chrome-1")).unwrap();
        fs::create_dir_all(dir.path().join("keep")).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let (tx, rx) = crossbeam_channel::unbounded();
        let watcher = FolderWatcher::start(dir.path(), true, ignoring(&["chrome-*"]), tx, Arc::new(|| {})).unwrap();
        // Late events of the two folders created above.
        while rx.recv_timeout(Duration::from_secs(1)).is_ok() {}

        fs::create_dir(dir.path().join("chrome-1/Cache")).unwrap();
        write_png(&dir.path().join("chrome-1/Cache/a.png"), 1);
        fs::create_dir(dir.path().join("chrome-2")).unwrap();
        fs::remove_dir(dir.path().join("chrome-2")).unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Err(RecvTimeoutError::Timeout));

        let seen = dir.path().join("keep/b.png");
        write_png(&seen, 2);
        assert_eq!(next(&rx), FsChange::Upsert(seen));

        watcher.set_ignored(ignoring(&["keep"]));
        std::thread::sleep(TICK * 2);
        write_png(&dir.path().join("keep/c.png"), 3);
        let shown = dir.path().join("chrome-1/d.png");
        write_png(&shown, 4);
        assert_eq!(next(&rx), FsChange::Upsert(shown));
    }

    #[test]
    fn a_burst_asks_for_one_rescan_and_wakes_once() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut stabilizer = Stabilizer::new(dir.path().to_path_buf(), true, Arc::default());
        for _ in 0..1000 {
            let event = Event::new(EventKind::Create(CreateKind::Folder)).add_path(dir.path().to_path_buf());
            stabilizer.apply(&event);
        }
        let woken = std::sync::atomic::AtomicUsize::new(0);
        let wake = move || assert_eq!(woken.fetch_add(1, Ordering::Relaxed), 0, "woken twice");
        stabilizer.flush(&tx, &wake);
        stabilizer.flush(&tx, &wake);
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [FsChange::Rescan]);
    }

    /// The writes many programs do: to a temporary file, renamed over the target.
    #[test]
    #[cfg(target_os = "macos")]
    fn an_atomic_write_asks_for_no_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        std::thread::sleep(Duration::from_secs(1));
        let (_w, rx) = start(dir.path(), true);
        drain(&rx);
        for (tmp, target) in [("a.tmp", "a.png"), ("state.json.tmp", "state.json"), ("b.tmp", "a.png")] {
            write_png(&sub.join(tmp), 1);
            fs::rename(sub.join(tmp), sub.join(target)).unwrap();
        }
        let target = sub.join("a.png");
        let changes = drain_from(&rx, &FsChange::Upsert(target.clone()));
        assert!(!changes.contains(&FsChange::Rescan), "{changes:?}");
        assert_eq!(last_about(&changes, &target), Some(&FsChange::Upsert(target.clone())));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_folder_moved_away_or_deleted_takes_its_images_from_the_listing() {
        let dir = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in ["moved", "deleted", "kept"] {
            fs::create_dir_all(root.join(name).join("deep")).unwrap();
            write_png(&root.join(name).join("deep/a.png"), 1);
        }
        std::thread::sleep(Duration::from_secs(1));
        let (_w, rx) = start(root, true);
        drain(&rx);
        let mut library = crate::library::Library::new(root.to_path_buf(), true);
        library.replace_all(crate::library::scan(root, true).unwrap());

        fs::rename(root.join("moved"), out.path().join("moved")).unwrap();
        fs::remove_dir_all(root.join("deleted")).unwrap();
        let mut apply = |change: FsChange| {
            if let FsChange::Remove(path) = &change {
                library.apply(&change, Instant::now());
                library.remove_under(path);
            }
            library.len()
        };
        while apply(next(&rx)) > 1 {}
        for change in drain(&rx) {
            apply(change);
        }
        let left: Vec<_> = library.iter().map(|e| e.rel_dir.as_str()).collect();
        assert_eq!(left, ["kept/deep"]);
    }

    #[test]
    fn wsl_paths_are_detected_case_insensitively() {
        for yes in [
            r"\\wsl.localhost\Ubuntu\home\me",
            r"\\WSL.LOCALHOST\Ubuntu",
            r"\\wsl$\Ubuntu\tmp\x",
            r"\\WSL$\Ubuntu",
            r"\\?\UNC\wsl.localhost\Ubuntu\tmp",
            r"\\?\unc\wsl$\Ubuntu\tmp",
            "//wsl.localhost/Ubuntu/tmp",
        ] {
            assert!(is_wsl_path(Path::new(yes)), "{yes}");
        }
        for no in [
            r"D:\dev\wsl.localhost\x",
            r"\\server\share\wsl$\x",
            r"\\wsl.localhost.example\share",
            r"\\wslx\Ubuntu",
            r"\\wsl.localhost",
            r"\\?\D:\images",
            r"C:\Users\me",
        ] {
            assert!(!is_wsl_path(Path::new(no)), "{no}");
        }
    }

    /// Every change up to `wanted`, however slow the machine, then those of the second after.
    #[cfg(target_os = "macos")]
    fn drain_from(rx: &Receiver<FsChange>, wanted: &FsChange) -> Vec<FsChange> {
        let mut changes = vec![next(rx)];
        while changes.last() != Some(wanted) {
            changes.push(next(rx));
        }
        changes.extend(drain(rx));
        changes
    }

    #[cfg(target_os = "macos")]
    fn last_about<'a>(changes: &'a [FsChange], path: &Path) -> Option<&'a FsChange> {
        changes.iter().rev().find(|c| matches!(c, FsChange::Upsert(p) | FsChange::Remove(p) if p == path))
    }

    /// Every change until the watcher stays quiet for a second.
    #[cfg(target_os = "macos")]
    fn drain(rx: &Receiver<FsChange>) -> Vec<FsChange> {
        std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(1)).ok()).collect()
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn rebase_swaps_the_real_prefix_only() {
        let (real, root) = (Path::new("/private/tmp/x"), Path::new("/tmp/x"));
        assert_eq!(rebase(Path::new("/private/tmp/x/a.png"), real, root), Path::new("/tmp/x/a.png"));
        assert_eq!(rebase(Path::new("/other/a.png"), real, root), Path::new("/other/a.png"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_folder_watched_through_a_symlink_reports_paths_below_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (_w, rx) = start(&link, false);
        write_png(&real.join("\u{e9}.png"), 1);
        assert_eq!(next(&rx), FsChange::Upsert(link.join("\u{e9}.png")));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn deleting_a_file_older_than_the_watch_emits_remove() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        write_png(&p, 1);
        std::thread::sleep(Duration::from_secs(1));
        let (_w, rx) = start(dir.path(), false);
        fs::remove_file(&p).unwrap();
        assert_eq!(next(&rx), FsChange::Remove(p));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_replaced_or_rewritten_file_ends_with_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        write_png(&p, 1);
        let (_w, rx) = start(dir.path(), false);
        let tmp = dir.path().join("a.tmp");
        write_png(&tmp, 2);
        fs::rename(&tmp, &p).unwrap();
        let updated = FsChange::Upsert(p.clone());
        assert_eq!(last_about(&drain_from(&rx, &updated), &p), Some(&updated));
        write_png(&p, 3);
        assert_eq!(last_about(&drain_from(&rx, &updated), &p), Some(&updated));
    }

    /// The disk holds a decomposed name; the deleting process spells it composed, in upper case.
    #[test]
    #[cfg(target_os = "macos")]
    fn event_spellings_designate_the_scanned_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (_w, rx) = start(dir.path(), false);
        write_png(&dir.path().join("e\u{301}.png"), 1);
        let mut library = crate::library::Library::new(dir.path().to_path_buf(), false);
        library.replace_all(crate::library::scan(dir.path(), false).unwrap());
        assert!(!library.apply(&next(&rx), Instant::now()), "added a second entry");
        assert_eq!(library.len(), 1);
        fs::remove_file(dir.path().join("\u{c9}.PNG")).unwrap();
        library.apply(&next(&rx), Instant::now());
        assert_eq!(library.len(), 0);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_remove_flag_on_a_file_that_still_exists_is_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        write_png(&p, 1);
        let event = Event::new(EventKind::Remove(RemoveKind::File)).add_path(p.clone());
        assert_eq!(settled(dir.path(), &event), Some(FsChange::Upsert(p)));
    }

    #[test]
    fn mtime_change_from_a_polling_watcher_is_stabilized() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        write_png(&p, 1);
        let kind = notify::event::ModifyKind::Metadata(MetadataKind::WriteTime);
        let event = Event::new(EventKind::Modify(kind)).add_path(p.clone());
        assert_eq!(settled(dir.path(), &event), Some(FsChange::Upsert(p)));
    }
}
