//! Claude Code scratchpad folders (Windows, WSL or this Mac) linked to the session that owns them.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, TryRecvError};
use serde::{Deserialize, Serialize};

pub const CACHE_FILE: &str = "scratchpad-index.json";
/// New-layout folder names are this many digits; the id only appears inside session files.
const NEW_ID_LEN: usize = 12;
/// A session file's head holds its system prompt, which names the scratchpad.
const HEAD_LIMIT: u64 = 2 * 1024 * 1024;
/// Session files older than a scratchpad cannot name it; the margin absorbs clock skew between file systems.
const CREATED_SLACK: Duration = Duration::from_secs(120);
const CACHE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SourceFilter {
    #[default]
    Both,
    Windows,
    Wsl,
}

#[cfg(not(target_os = "macos"))]
impl SourceFilter {
    fn includes(self, origin: Origin) -> bool {
        matches!((self, origin), (Self::Both, _) | (Self::Windows, Origin::Windows) | (Self::Wsl, Origin::Wsl))
    }
}

/// The "Avancé" settings of the tab, persisted in the main config.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct ScratchpadSettings {
    pub show_empty: bool,
    pub show_sessionless: bool,
    pub sources: SourceFilter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Windows,
    Wsl,
    #[cfg(target_os = "macos")]
    Mac,
}

/// Whether there are several sources to choose from and to tell apart.
pub const HAS_SOURCES: bool = cfg!(not(target_os = "macos"));

impl Origin {
    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Wsl => "WSL",
            #[cfg(target_os = "macos")]
            Self::Mac => "Mac",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub id: String,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub project: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scratchpad {
    /// Name of the folder that holds `scratchpad`: 12 digits or the session uuid.
    pub id: String,
    /// The `scratchpad` folder itself.
    pub path: PathBuf,
    pub origin: Origin,
    /// Newest modification time among the folder and its direct entries.
    pub modified: SystemTime,
    pub entries: usize,
    pub session: Option<Session>,
}

impl Scratchpad {
    /// Custom title, else AI title, else project name; the raw folder id without a session.
    pub fn name(&self) -> String {
        let Some(session) = &self.session else { return self.id.clone() };
        [&session.custom_title, &session.ai_title, &session.project]
            .into_iter()
            .flatten()
            .map(|s| s.trim())
            .find(|s| !s.is_empty())
            .map_or_else(|| self.id.clone(), str::to_owned)
    }

    pub fn is_empty(&self) -> bool {
        self.entries == 0
    }
}

/// Rows the settings let through, in the scan's order.
pub fn visible<'a>(rows: &'a [Scratchpad], settings: &ScratchpadSettings) -> Vec<&'a Scratchpad> {
    rows.iter()
        .filter(|r| settings.show_empty || !r.is_empty())
        .filter(|r| settings.show_sessionless || r.session.is_some())
        .collect()
}

/// Where scratchpads and sessions of one machine side live.
#[derive(Clone, Debug)]
pub struct Source {
    pub origin: Origin,
    /// Folders holding `s\<id>` and `<hash>\<session>` (the `claude` folder of the temp dir).
    pub temp_dirs: Vec<PathBuf>,
    /// `~/.claude/projects` folders.
    pub project_dirs: Vec<PathBuf>,
}

fn dir_names(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(read) = fs::read_dir(dir) else { return Vec::new() };
    read.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .collect()
}

fn claude_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    Some(directories::BaseDirs::new()?.home_dir().join(".claude"))
}

#[cfg(not(target_os = "macos"))]
fn windows_source() -> Source {
    Source {
        origin: Origin::Windows,
        temp_dirs: vec![std::env::temp_dir().join("claude")],
        project_dirs: claude_config_dir().map(|d| d.join("projects")).into_iter().collect(),
    }
}

/// Names of the running WSL distributions; empty when WSL is absent or stopped.
#[cfg(not(target_os = "macos"))]
fn running_distros() -> Vec<String> {
    let mut command = std::process::Command::new("wsl.exe");
    command.args(["-l", "--running", "-q"]).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let Ok(output) = command.output() else { return Vec::new() };
    let units: Vec<u16> = output.stdout.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
    // A localized "no distribution" message has spaces; real names do not.
    String::from_utf16_lossy(&units)
        .lines()
        .map(|l| l.trim().trim_start_matches('\u{feff}').to_owned())
        .filter(|l| !l.is_empty() && !l.contains(char::is_whitespace) && !l.starts_with("docker-desktop"))
        .collect()
}

/// Distribution named by a `\\wsl.localhost\<distro>\...` or `\\wsl$\<distro>\...` path.
fn wsl_distro(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    let rest = text.strip_prefix(r"\\")?;
    let (host, rest) = rest.split_once('\\')?;
    if !host.eq_ignore_ascii_case("wsl.localhost") && !host.eq_ignore_ascii_case("wsl$") {
        return None;
    }
    rest.split('\\').next().filter(|d| !d.is_empty()).map(str::to_owned)
}

/// Whether a scratchpad tab's folder can be reopened at launch.
/// A WSL folder is only probed while its distribution runs, so a stopped one is never started.
pub fn restorable(path: &Path, running: impl FnOnce() -> Vec<String>) -> bool {
    match wsl_distro(path) {
        Some(distro) => running().iter().any(|r| r.eq_ignore_ascii_case(&distro)) && path.is_dir(),
        None => path.is_dir(),
    }
}

/// [`restorable`] against the distributions that run now.
pub fn restorable_now(path: &Path) -> bool {
    #[cfg(target_os = "macos")]
    let running = Vec::new;
    #[cfg(not(target_os = "macos"))]
    let running = running_distros;
    restorable(path, running)
}

#[cfg(not(target_os = "macos"))]
fn wsl_source(distro: &str) -> Option<Source> {
    let root = PathBuf::from(format!(r"\\wsl.localhost\{distro}"));
    let temp_dirs: Vec<PathBuf> =
        dir_names(&root.join("tmp")).into_iter().filter(|(n, _)| n.starts_with("claude-")).map(|(_, p)| p).collect();
    let mut homes = dir_names(&root.join("home")).into_iter().map(|(_, p)| p).collect::<Vec<_>>();
    homes.push(root.join("root"));
    let project_dirs: Vec<PathBuf> =
        homes.into_iter().map(|h| h.join(".claude").join("projects")).filter(|p| p.is_dir()).collect();
    (!temp_dirs.is_empty()).then_some(Source { origin: Origin::Wsl, temp_dirs, project_dirs })
}

/// The sources `filter` allows; WSL is silently left out when it is absent or not running.
#[cfg(not(target_os = "macos"))]
pub fn discover(filter: SourceFilter) -> Vec<Source> {
    let mut sources = Vec::new();
    if filter.includes(Origin::Windows) {
        sources.push(windows_source());
    }
    if filter.includes(Origin::Wsl) {
        sources.extend(running_distros().iter().filter_map(|d| wsl_source(d)));
    }
    sources
}

/// This Mac, the only source: the stored filter is for Windows and WSL.
#[cfg(target_os = "macos")]
pub fn discover(_: SourceFilter) -> Vec<Source> {
    use std::os::unix::fs::MetadataExt;
    let Some(dirs) = directories::BaseDirs::new() else { return Vec::new() };
    let Ok(home) = fs::metadata(dirs.home_dir()) else { return Vec::new() };
    vec![Source {
        origin: Origin::Mac,
        temp_dirs: vec![PathBuf::from(format!("/private/tmp/claude-{}", home.uid()))],
        project_dirs: claude_config_dir().map(|d| d.join("projects")).into_iter().collect(),
    }]
}

fn is_uuid(name: &str) -> bool {
    name.len() == 36
        && name.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }
        })
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Where a scratchpad folder was found, before it is linked to a session.
struct Found {
    row: Scratchpad,
    /// Session id for the old layout, where the folder name is the session.
    known_session: Option<String>,
    created: SystemTime,
}

fn describe(dir: &Path) -> (SystemTime, usize) {
    let mut newest = fs::metadata(dir).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH);
    let mut count = 0;
    if let Ok(read) = fs::read_dir(dir) {
        // The Finder drops its view settings in every folder it shows.
        for entry in read.flatten().filter(|e| e.file_name() != ".DS_Store") {
            count += 1;
            if let Ok(t) = entry.metadata().and_then(|m| m.modified()) {
                newest = newest.max(t);
            }
        }
    }
    (newest, count)
}

fn find_folders(source: &Source) -> Vec<Found> {
    let mut found = Vec::new();
    let mut add = |holder: &Path, id: &str, known_session: Option<String>| {
        let path = holder.join("scratchpad");
        if !path.is_dir() {
            return;
        }
        let (modified, entries) = describe(&path);
        let created = fs::metadata(holder).and_then(|m| m.created()).unwrap_or(UNIX_EPOCH);
        let row = Scratchpad { id: id.to_owned(), path, origin: source.origin, modified, entries, session: None };
        found.push(Found { row, known_session, created });
    };
    for dir in &source.temp_dirs {
        for (name, path) in dir_names(dir) {
            if name == "s" {
                for (id, holder) in dir_names(&path) {
                    if id.len() == NEW_ID_LEN && id.bytes().all(|b| b.is_ascii_digit()) {
                        add(&holder, &id, None);
                    }
                }
            } else {
                for (id, holder) in dir_names(&path).into_iter().filter(|(n, _)| is_uuid(n)) {
                    add(&holder, &id, Some(id.clone()));
                }
            }
        }
    }
    found
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
struct FileInfo {
    custom_title: Option<String>,
    ai_title: Option<String>,
    cwd: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct FileEntry {
    mtime_ms: u64,
    size: u64,
    /// Scratchpad ids named in the head of the file; `None` until it was scanned.
    ids: Option<Vec<String>>,
    info: Option<FileInfo>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
struct Cache {
    version: u32,
    files: BTreeMap<String, FileEntry>,
}

impl Cache {
    fn load(path: &Path) -> Cache {
        let cache: Option<Cache> = fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok());
        cache.filter(|c| c.version == CACHE_VERSION).unwrap_or(Cache { version: CACHE_VERSION, files: BTreeMap::new() })
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string(self).map_err(io::Error::other)?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, json)?;
        fs::rename(&tmp, path)
    }

    /// The entry for a file in this state; a file that changed since is forgotten.
    fn entry(&mut self, file: &SessionFile) -> &mut FileEntry {
        let entry = self.files.entry(file.path.to_string_lossy().into_owned()).or_default();
        if entry.mtime_ms != file.mtime_ms || entry.size != file.size {
            *entry = FileEntry { mtime_ms: file.mtime_ms, size: file.size, ..FileEntry::default() };
        }
        entry
    }
}

struct SessionFile {
    path: PathBuf,
    session_id: String,
    slug: String,
    mtime: SystemTime,
    mtime_ms: u64,
    size: u64,
}

fn list_session_files(source: &Source) -> Vec<SessionFile> {
    let mut files = Vec::new();
    for dir in &source.project_dirs {
        for (slug, project) in dir_names(dir) {
            let Ok(read) = fs::read_dir(&project) else { continue };
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(stem) = name.strip_suffix(".jsonl").filter(|s| is_uuid(s)) else { continue };
                let Ok(meta) = entry.metadata() else { continue };
                let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
                files.push(SessionFile {
                    path: entry.path(),
                    session_id: stem.to_owned(),
                    slug: slug.clone(),
                    mtime,
                    mtime_ms: millis(mtime),
                    size: meta.len(),
                });
            }
        }
    }
    files
}

fn find_bytes(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let first = *needle.first()?;
    let mut at = from;
    while at + needle.len() <= hay.len() {
        at += hay[at..=hay.len() - needle.len()].iter().position(|&b| b == first)?;
        if hay[at..].starts_with(needle) {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Ids of the form `s<sep><12 digits><sep>scratchpad`, with the separators JSON-escaped or not.
fn extract_ids(line: &[u8], ids: &mut BTreeSet<String>) {
    let is_sep = |b: u8| b == b'\\' || b == b'/';
    let run_before = |end: usize| line[..end].iter().rev().take_while(|&&b| is_sep(b)).count();
    let mut from = 0;
    while let Some(at) = find_bytes(line, b"scratchpad", from) {
        from = at + 1;
        let seps = run_before(at);
        let digits_end = at - seps;
        let digits = line[..digits_end].iter().rev().take_while(|b| b.is_ascii_digit()).count();
        if seps == 0 || digits != NEW_ID_LEN {
            continue;
        }
        let start = digits_end - digits;
        let seps = run_before(start);
        let s_at = start.checked_sub(seps + 1);
        let named_s = s_at.is_some_and(|i| line[i] == b's' && (i == 0 || is_sep(line[i - 1])));
        if seps > 0 && named_s {
            ids.insert(String::from_utf8_lossy(&line[start..digits_end]).into_owned());
        }
    }
}

fn for_each_line(path: &Path, limit: u64, mut f: impl FnMut(&[u8]) -> bool) -> io::Result<()> {
    let mut reader = BufReader::with_capacity(256 * 1024, fs::File::open(path)?);
    let mut line = Vec::new();
    let mut read = 0u64;
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        read += n as u64;
        if n == 0 || read > limit || !f(&line) {
            return Ok(());
        }
    }
}

fn head_ids(path: &Path) -> io::Result<Vec<String>> {
    let mut ids = BTreeSet::new();
    for_each_line(path, HEAD_LIMIT, |line| {
        extract_ids(line, &mut ids);
        true
    })?;
    Ok(ids.into_iter().collect())
}

fn json_string_field(line: &[u8], key: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(line).ok()?;
    Some(value.get(key)?.as_str()?.to_owned())
}

/// First `"cwd":"…"` value of a line.
fn cwd_of(line: &[u8]) -> Option<String> {
    let start = find_bytes(line, b"\"cwd\":\"", 0)? + 6;
    let mut end = start + 1;
    while end < line.len() {
        match line[end] {
            b'\\' => end += 2,
            b'"' => break,
            _ => end += 1,
        }
    }
    serde_json::from_slice(line.get(start..=end)?).ok()
}

/// Reads a whole session file, keeping the last title of each kind.
fn read_info(path: &Path) -> io::Result<FileInfo> {
    let mut info = FileInfo::default();
    for_each_line(path, u64::MAX, |line| {
        if line.starts_with(br#"{"type":"custom-title""#) {
            info.custom_title = json_string_field(line, "customTitle").or(info.custom_title.take());
        } else if line.starts_with(br#"{"type":"ai-title""#) {
            info.ai_title = json_string_field(line, "aiTitle").or(info.ai_title.take());
        } else if info.cwd.is_none() {
            info.cwd = cwd_of(line);
        }
        true
    })?;
    Ok(info)
}

/// Last segment of a working directory, whichever separator it uses.
fn project_name(info: &FileInfo, slug: &str) -> Option<String> {
    let from_cwd = info.cwd.as_deref().and_then(|c| c.rsplit(['\\', '/']).find(|s| !s.is_empty()));
    from_cwd.or_else(|| slug.rsplit('-').find(|s| !s.is_empty())).map(str::to_owned)
}

fn scan_source(source: &Source, cache: &Mutex<Cache>, seen: &Mutex<BTreeSet<String>>) -> Vec<Scratchpad> {
    let mut found = find_folders(source);
    if found.is_empty() {
        return Vec::new();
    }
    let mut files = list_session_files(source);
    files.sort_by_key(|f| std::cmp::Reverse(f.mtime));
    let by_session: HashMap<&str, usize> = files.iter().enumerate().map(|(i, f)| (f.session_id.as_str(), i)).collect();
    let mut wanted: BTreeMap<String, SystemTime> = found
        .iter()
        .filter(|f| f.known_session.is_none())
        .map(|f| (f.row.id.clone(), f.created.checked_sub(CREATED_SLACK).unwrap_or(UNIX_EPOCH)))
        .collect();
    let mut owner: HashMap<String, usize> = HashMap::new();
    for (index, file) in files.iter().enumerate() {
        if wanted.is_empty() || wanted.values().all(|created| file.mtime < *created) {
            break;
        }
        let known = lock(cache).entry(file).ids.clone();
        let ids = match known {
            Some(ids) => ids,
            None => {
                let ids = head_ids(&file.path).unwrap_or_default();
                lock(cache).entry(file).ids = Some(ids.clone());
                ids
            }
        };
        for id in ids {
            if wanted.remove(&id).is_some() {
                owner.insert(id, index);
            }
        }
    }
    lock(seen).extend(files.iter().map(|f| f.path.to_string_lossy().into_owned()));

    let mut infos: HashMap<usize, FileInfo> = HashMap::new();
    for item in &mut found {
        let index = match &item.known_session {
            Some(session) => by_session.get(session.as_str()).copied(),
            None => owner.get(&item.row.id).copied(),
        };
        let Some(index) = index else { continue };
        let file = &files[index];
        let info = infos.entry(index).or_insert_with(|| {
            let cached = lock(cache).entry(file).info.clone();
            cached.unwrap_or_else(|| {
                let info = read_info(&file.path).unwrap_or_default();
                lock(cache).entry(file).info = Some(info.clone());
                info
            })
        });
        item.row.session = Some(Session {
            id: file.session_id.clone(),
            custom_title: info.custom_title.clone(),
            ai_title: info.ai_title.clone(),
            project: project_name(info, &file.slug),
        });
    }
    found.into_iter().map(|f| f.row).collect()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Every scratchpad of `sources`, newest first. Sources are scanned in parallel; the cache file is updated.
pub fn scan(sources: &[Source], cache_path: &Path) -> Vec<Scratchpad> {
    let cache = Mutex::new(Cache::load(cache_path));
    let before = lock(&cache).files.clone().into_iter().map(|(k, v)| (k, (v.mtime_ms, v.size, v.ids.is_some(), v.info.is_some()))).collect::<BTreeMap<_, _>>();
    let seen = Mutex::new(BTreeSet::new());
    let mut rows: Vec<Scratchpad> = std::thread::scope(|scope| {
        let handles: Vec<_> = sources.iter().map(|s| scope.spawn(|| scan_source(s, &cache, &seen))).collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    rows.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.id.cmp(&b.id)));

    let mut cache = cache.into_inner().unwrap_or_else(|p| p.into_inner());
    let seen = seen.into_inner().unwrap_or_default();
    // Only files under a scanned side can be judged gone; a stopped WSL keeps its entries.
    let scanned: Vec<&Path> = sources.iter().flat_map(|s| s.project_dirs.iter().map(PathBuf::as_path)).collect();
    cache.files.retain(|k, _| seen.contains(k) || !scanned.iter().any(|d| Path::new(k).starts_with(d)));
    let after: BTreeMap<_, _> =
        cache.files.iter().map(|(k, v)| (k.clone(), (v.mtime_ms, v.size, v.ids.is_some(), v.info.is_some()))).collect();
    if before != after
        && let Err(e) = cache.save(cache_path)
    {
        log::warn!("cannot save scratchpad index {}: {e}", cache_path.display());
    }
    rows
}

/// What a scan needs; `wake` repaints the UI when the result is ready.
#[derive(Clone)]
pub struct ScanRequest {
    pub filter: SourceFilter,
    pub cache_path: PathBuf,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

/// Runs scans off the UI thread, one at a time; a request made meanwhile runs once the current one ends.
#[derive(Default)]
pub struct Scanner {
    running: Option<Receiver<Vec<Scratchpad>>>,
    queued: Option<ScanRequest>,
    pub rows: Vec<Scratchpad>,
    pub loaded: bool,
    /// Set when `rows` was replaced; the app clears it after refreshing tab names.
    pub fresh: bool,
}

impl Scanner {
    pub fn is_loading(&self) -> bool {
        self.running.is_some() || self.queued.is_some()
    }

    pub fn request(&mut self, request: ScanRequest) {
        if self.running.is_some() {
            self.queued = Some(request);
            return;
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let rows = scan(&discover(request.filter), &request.cache_path);
            log::debug!("scratchpad scan: {} rows in {:?}", rows.len(), started.elapsed());
            let _ = tx.send(rows);
            (request.wake)();
        });
        self.running = Some(rx);
    }

    pub fn poll(&mut self) {
        let Some(running) = &self.running else { return };
        let rows = match running.try_recv() {
            Ok(rows) => Some(rows),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
        };
        self.running = None;
        if let Some(rows) = rows {
            self.rows = rows;
            self.loaded = true;
            self.fresh = true;
        }
        if let Some(next) = self.queued.take() {
            self.request(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID_OLD: &str = "11111111-2222-3333-4444-555555555555";
    const UUID_NEW: &str = "66666666-7777-8888-9999-000000000000";

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self { dir: tempfile::tempdir().unwrap() }
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.dir.path().join(rel)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.path(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn source(&self) -> Source {
            Source {
                origin: Origin::Windows,
                temp_dirs: vec![self.path("tmp/claude")],
                project_dirs: vec![self.path("home/.claude/projects")],
            }
        }

        fn scan(&self) -> Vec<Scratchpad> {
            scan(&[self.source()], &self.path("scratchpad-index.json"))
        }
    }

    fn title_lines(custom: Option<&str>, ai: Option<&str>) -> String {
        let mut text = String::from(r#"{"type":"user","cwd":"D:\\dev\\image-moz","message":"hi"}"#);
        text.push('\n');
        if let Some(t) = ai {
            text += &format!("{{\"type\":\"ai-title\",\"aiTitle\":\"{t}\",\"sessionId\":\"x\"}}\n");
        }
        if let Some(t) = custom {
            text += &format!("{{\"type\":\"custom-title\",\"customTitle\":\"{t}\",\"sessionId\":\"x\"}}\n");
        }
        text
    }

    /// Old layout `UUID_OLD` (named by hand) and new layout `111111111111` (named by AI), plus an empty and a sessionless one.
    fn populated() -> Fixture {
        let fx = Fixture::new();
        fx.write(&format!("tmp/claude/0123456789abcdef/{UUID_OLD}/scratchpad/a.txt"), "a");
        fx.write("tmp/claude/s/111111111111/scratchpad/b.txt", "b");
        fx.write("tmp/claude/s/222222222222/scratchpad/.keep", "");
        fs::remove_file(fx.path("tmp/claude/s/222222222222/scratchpad/.keep")).unwrap();
        fx.write("tmp/claude/s/333333333333/scratchpad/c.txt", "c");
        fs::create_dir_all(fx.path("tmp/claude/s/444444444444/scratchpad")).unwrap();
        fx.write(&format!("home/.claude/projects/D--dev-image-moz/{UUID_OLD}.jsonl"), &title_lines(Some("Mon nom"), Some("Titre IA")));
        let mut head = title_lines(None, Some("Titre IA seul"));
        head += r#"{"type":"system","content":"dirs: C:\\Temp\\claude\\s\\111111111111\\scratchpad C:\\Temp\\claude\\s\\444444444444\\scratchpad"}"#;
        head += "\n";
        fx.write(&format!("home/.claude/projects/-home-me-dev-other/{UUID_NEW}.jsonl"), &head);
        fx
    }

    fn row<'a>(rows: &'a [Scratchpad], id: &str) -> &'a Scratchpad {
        rows.iter().find(|r| r.id == id).unwrap_or_else(|| panic!("no row {id}"))
    }

    #[test]
    fn both_layouts_are_linked_and_the_custom_title_beats_the_ai_title() {
        let rows = populated().scan();
        assert_eq!(rows.len(), 5);
        let old = row(&rows, UUID_OLD);
        assert_eq!(old.name(), "Mon nom");
        assert_eq!(old.session.as_ref().unwrap().project.as_deref(), Some("image-moz"));
        let new = row(&rows, "111111111111");
        assert_eq!(new.name(), "Titre IA seul");
        assert_eq!(new.session.as_ref().unwrap().id, UUID_NEW);
        let orphan = row(&rows, "333333333333");
        assert!(orphan.session.is_none());
        assert_eq!(orphan.name(), "333333333333");
    }

    #[test]
    fn an_untitled_session_falls_back_to_its_project() {
        let fx = populated();
        fx.write(&format!("home/.claude/projects/D--dev-image-moz/{UUID_OLD}.jsonl"), &title_lines(None, None));
        assert_eq!(row(&fx.scan(), UUID_OLD).name(), "image-moz");
    }

    #[test]
    fn empty_and_sessionless_folders_are_hidden_unless_asked_for() {
        let rows = populated().scan();
        let shown = |settings| visible(&rows, &settings).iter().map(|r| r.id.clone()).collect::<BTreeSet<_>>();
        assert_eq!(shown(ScratchpadSettings::default()), [UUID_OLD, "111111111111"].map(String::from).into());
        let with_empty = ScratchpadSettings { show_empty: true, ..Default::default() };
        assert_eq!(shown(with_empty), [UUID_OLD, "111111111111", "444444444444"].map(String::from).into());
        let with_orphans = ScratchpadSettings { show_sessionless: true, ..Default::default() };
        assert_eq!(shown(with_orphans), [UUID_OLD, "111111111111", "333333333333"].map(String::from).into());
        let all = ScratchpadSettings { show_empty: true, show_sessionless: true, ..Default::default() };
        assert_eq!(shown(all).len(), 5);
    }

    #[test]
    fn a_folder_holding_only_the_finder_file_is_empty() {
        let fx = Fixture::new();
        fx.write("tmp/claude/s/555555555555/scratchpad/.DS_Store", "x");
        let later = SystemTime::now() + std::time::Duration::from_secs(3600);
        let file = fx.path("tmp/claude/s/555555555555/scratchpad/.DS_Store");
        fs::File::options().write(true).open(file).unwrap().set_modified(later).unwrap();
        let rows = fx.scan();
        let row = row(&rows, "555555555555");
        assert!(row.is_empty());
        assert!(row.modified < later, "nor does it date the folder");
    }

    #[test]
    fn rows_come_newest_first() {
        let fx = populated();
        let file = fx.path("tmp/claude/s/111111111111/scratchpad/b.txt");
        let later = SystemTime::now() + Duration::from_secs(3600);
        fs::File::options().write(true).open(file).unwrap().set_modified(later).unwrap();
        let rows = fx.scan();
        assert_eq!(rows[0].id, "111111111111");
        assert!(rows.windows(2).all(|w| w[0].modified >= w[1].modified));
    }

    #[test]
    fn the_cache_serves_unchanged_files_and_drops_changed_ones() {
        let fx = populated();
        fx.scan();
        let cache_path = fx.path("scratchpad-index.json");
        let cached = fs::read_to_string(&cache_path).unwrap();
        assert!(cached.contains("Mon nom"));
        fs::write(&cache_path, cached.replace("Mon nom", "Depuis le cache")).unwrap();
        assert_eq!(row(&fx.scan(), UUID_OLD).name(), "Depuis le cache");

        let session_file = format!("home/.claude/projects/D--dev-image-moz/{UUID_OLD}.jsonl");
        let mut text = fs::read_to_string(fx.path(&session_file)).unwrap();
        text += "{\"type\":\"custom-title\",\"customTitle\":\"Renomme\",\"sessionId\":\"x\"}\n";
        fs::write(fx.path(&session_file), text).unwrap();
        assert_eq!(row(&fx.scan(), UUID_OLD).name(), "Renomme");
    }

    #[test]
    fn only_folders_that_exist_and_whose_distro_runs_are_restorable() {
        let fx = Fixture::new();
        fx.write("here/a.txt", "a");
        let no_wsl = || panic!("a local folder must not look at WSL");
        assert!(restorable(&fx.path("here"), no_wsl));
        assert!(!restorable(&fx.path("gone"), no_wsl));
        let stopped = Path::new(r"\\wsl.localhost\Ubuntu\tmp\claude-1000\s\1\scratchpad");
        assert!(!restorable(stopped, || vec!["Debian".to_owned()]));
        assert!(!restorable(stopped, Vec::new));
        assert_eq!(wsl_distro(Path::new(r"\\WSL$\Ubuntu\tmp")).as_deref(), Some("Ubuntu"));
        assert_eq!(wsl_distro(Path::new(r"D:\dev")), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_has_one_source_whatever_the_stored_filter() {
        use std::os::unix::fs::MetadataExt;
        let home = directories::BaseDirs::new().unwrap().home_dir().to_owned();
        let uid = fs::metadata(&home).unwrap().uid();
        let sources = discover(SourceFilter::Wsl);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].origin, Origin::Mac);
        assert_eq!(sources[0].temp_dirs, [PathBuf::from(format!("/private/tmp/claude-{uid}"))]);
        assert_eq!(sources[0].project_dirs, [claude_config_dir().unwrap().join("projects")]);
    }

    #[test]
    fn a_missing_side_yields_nothing_instead_of_failing() {
        let fx = Fixture::new();
        assert!(fx.scan().is_empty());
    }

    #[test]
    fn ids_are_found_with_escaped_and_plain_separators() {
        let mut ids = BTreeSet::new();
        extract_ids(br#"x C:\\T\\claude\\s\\123456789012\\scratchpad y"#, &mut ids);
        extract_ids(b"/tmp/claude-1000/s/210987654321/scratchpad", &mut ids);
        extract_ids(br#"\\s\\12345678901\\scratchpad \\s\\1234567890123\\scratchpad \\x\\123456789012\\scratchpad"#, &mut ids);
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), ["123456789012", "210987654321"]);
    }
}
