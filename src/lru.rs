//! Cache folders bounded in size: the least recently used files go first.

use std::fs;
use std::io;
use std::path::Path;
use std::time::SystemTime;

/// Deletes the files of `dir` named `*.extension`, oldest modification first, until they total
/// `ceiling` bytes at most; returns the number of bytes removed.
pub fn purge(dir: &Path, extension: &str, ceiling: u64) -> io::Result<u64> {
    let ours = |path: &Path| path.extension().is_some_and(|e| e == extension);
    purge_sparing(dir, ceiling, ours, |_, _| false)
}

/// [`purge`] over the files `ours` accepts. One that `spared` accepts, given its modification time,
/// counts but stays, even when that leaves the total above `ceiling`.
pub fn purge_sparing(
    dir: &Path,
    ceiling: u64,
    ours: impl Fn(&Path) -> bool,
    spared: impl Fn(&Path, SystemTime) -> bool,
) -> io::Result<u64> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if !ours(&path) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push((mtime, meta.len(), path));
        }
    }
    let mut total: u64 = entries.iter().map(|e| e.1).sum();
    entries.sort_by_key(|e| e.0);
    let mut removed = 0;
    for (mtime, len, path) in entries {
        if total <= ceiling {
            break;
        }
        if spared(&path, mtime) {
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += len,
            // Gone already, by another purge: it no longer counts.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        total -= len;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_least_recently_read_goes_first() {
        let dir = tempfile::tempdir().unwrap();
        let base = SystemTime::now() - Duration::from_secs(1000);
        let files = ["3.imz", "1.imz", "2.imz", "older.txt"].map(|name| dir.path().join(name));
        for (path, age) in files.iter().zip([30, 10, 20, 0]) {
            fs::write(path, [0; 100]).unwrap();
            let file = fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(base + Duration::from_secs(age)).unwrap();
        }
        let [newest, oldest, middle, other] = &files;
        assert_eq!(purge(dir.path(), "imz", 200).unwrap(), 100);
        assert!(!oldest.exists() && middle.exists() && newest.exists() && other.exists());

        // One spared is passed over, and counts.
        let ours = |p: &Path| p.extension().is_some_and(|e| e == "imz");
        let spare = |p: &Path, _: SystemTime| p == middle.as_path();
        assert_eq!(purge_sparing(dir.path(), 100, ours, spare).unwrap(), 100);
        assert!(middle.exists() && !newest.exists() && other.exists());
        assert_eq!(purge_sparing(dir.path(), 0, ours, spare).unwrap(), 0);
        assert!(middle.exists());
    }
}
