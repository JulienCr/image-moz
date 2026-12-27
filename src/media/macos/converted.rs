//! The files converted for macOS, in a cache folder of their own.
//!
//! A purge may delete one that is playing: `AVPlayer` keeps it open, and macOS keeps an open file
//! readable, seeks included.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::lru;
use crate::thumbs::key_for;

/// What the converted files may total.
pub const CEILING: u64 = 2 << 30;
const STALE: Duration = Duration::from_secs(3600);
/// A file made or read this recently may not be open yet: a player opens it or gives up within
/// `LOAD_TIMEOUT`, and this is three times that.
const SPARED: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Converted {
    dir: PathBuf,
}

#[allow(dead_code, reason = "played by the next task")]
impl Converted {
    /// `IMAGE_MOZ_MEDIA_CACHE_DIR` replaces the default location.
    pub fn default_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("IMAGE_MOZ_MEDIA_CACHE_DIR").filter(|d| !d.is_empty()) {
            return PathBuf::from(dir);
        }
        let caches = directories::BaseDirs::new().map(|d| d.cache_dir().to_path_buf());
        caches.unwrap_or_else(std::env::temp_dir).join("image-moz").join("media")
    }

    /// Creates the folder and deletes the partial files that a crash left there.
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        for entry in fs::read_dir(&dir)?.flatten() {
            if is_abandoned(&entry.path()) {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The conversion of `source` as it is now, marked as just read.
    pub fn get(&self, source: &Path) -> Option<PathBuf> {
        let path = self.target(source).ok()?;
        mark_read(&path).ok()?;
        Some(path)
    }

    /// Brings the converted files down to [`CEILING`], least recently read first. `made`, the one
    /// just converted, stays whatever its size.
    pub(super) fn purge(&self, made: &Path) -> io::Result<u64> {
        self.purge_to(CEILING, made)
    }

    fn purge_to(&self, ceiling: u64, made: &Path) -> io::Result<u64> {
        let spared = |path: &Path, read: SystemTime| {
            path == made || !read.elapsed().is_ok_and(|age| age >= SPARED)
        };
        lru::purge_sparing(&self.dir, ceiling, is_converted, spared)
    }

    /// Where the conversion of `source` as it is now belongs.
    pub(super) fn target(&self, source: &Path) -> io::Result<PathBuf> {
        let meta = fs::metadata(source)?;
        let key = key_for(source, meta.modified()?, meta.len());
        Ok(self.dir.join(format!("{:016x}.mp4", key.0)))
    }
}

/// Marks a converted file as just made or read; an error when it is not there.
pub(super) fn mark_read(path: &Path) -> io::Result<()> {
    let file = OpenOptions::new().write(true).open(path)?;
    let _ = file.set_modified(SystemTime::now());
    Ok(())
}

// Only names the app gives are ever deleted: the folder may be one of the user's, by the variable.

fn is_key(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A `{key}.mp4`.
fn is_converted(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()?.strip_suffix(".mp4")).is_some_and(is_key)
}

/// The pid in a `{key}.{pid}-{n}.part`.
fn part_owner(path: &Path) -> Option<u32> {
    let (key, owner) = path.file_name()?.to_str()?.strip_suffix(".part")?.split_once('.')?;
    let (pid, n) = owner.split_once('-')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    (is_key(key) && digits(pid) && digits(n)).then(|| pid.parse().ok())?
}

/// A partial file untouched for an hour whose process is gone. The age alone would not do: a long
/// conversion that slept with the Mac looks old as it wakes.
fn is_abandoned(path: &Path) -> bool {
    let Some(owner) = part_owner(path) else { return false };
    let modified = fs::metadata(path).and_then(|m| m.modified());
    let stale = modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE));
    stale && !is_alive(owner)
}

fn is_alive(pid: u32) -> bool {
    let mut kill = Command::new("/bin/kill");
    kill.args(["-0", &pid.to_string()]).stderr(Stdio::null());
    kill.status().is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_partial_files_of_ended_processes_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let mut ended = Command::new("/usr/bin/true").spawn().unwrap();
        ended.wait().unwrap();
        let (gone, live) = (ended.id(), std::process::id());
        let old = SystemTime::now() - 2 * STALE;
        let file = |name: String, modified| {
            let path = dir.path().join(name);
            fs::write(&path, b"x").unwrap();
            OpenOptions::new().write(true).open(&path).unwrap().set_modified(modified).unwrap();
            path
        };
        let key = "0123456789abcdef";
        let abandoned = file(format!("{key}.{gone}-0.part"), old);
        let kept = [
            file(format!("{key}.{live}-0.part"), old),
            file(format!("{key}.{gone}-1.part"), SystemTime::now()),
            file(format!("{key}.mp4"), old),
            // Not names of the app.
            file("film.part".into(), old),
            file(format!("film.{gone}-0.part"), old),
            file(format!("{key}.{gone}.part"), old),
            file(format!("{key}.{gone}-x.part"), old),
            file(format!("{key}0.{gone}-0.part"), old),
        ];
        Converted::open(dir.path().to_path_buf()).unwrap();
        assert!(!abandoned.exists());
        assert!(kept.iter().all(|p| p.exists()), "{kept:?}");
    }

    #[test]
    fn a_purge_takes_only_old_converted_files() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Converted::open(dir.path().to_path_buf()).unwrap();
        let file = |name: &str, age: Duration| {
            let path = dir.path().join(name);
            fs::write(&path, [0; 100]).unwrap();
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
            path
        };
        let old = 2 * SPARED;
        let gone = file("00000000000000aa.mp4", old);
        let made = file("00000000000000bb.mp4", old);
        // Just announced by another conversion, or just handed out: not opened yet.
        let fresh = file("00000000000000cc.mp4", Duration::ZERO);
        let foreign = ["holiday.mp4", "00000000000000DD.mp4", "0000000000000aa.mp4"].map(|n| file(n, old));
        assert_eq!(cache.purge_to(0, &made).unwrap(), 100);
        assert!(!gone.exists() && made.exists() && fresh.exists());
        assert!(foreign.iter().all(|p| p.exists()));
    }

    #[test]
    fn a_rewritten_source_is_converted_again() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("a.mkv");
        fs::write(&source, b"one").unwrap();
        let cache = Converted::open(dir.path().join("cache")).unwrap();
        assert!(cache.get(&source).is_none());
        let made = cache.target(&source).unwrap();
        fs::write(&made, b"converted").unwrap();
        let file = OpenOptions::new().write(true).open(&made).unwrap();
        file.set_modified(SystemTime::now() - 2 * STALE).unwrap();
        assert_eq!(cache.get(&source), Some(made.clone()));
        assert!(fs::metadata(&made).unwrap().modified().unwrap().elapsed().unwrap() < STALE, "read");
        fs::write(&source, b"rewritten").unwrap();
        assert!(cache.get(&source).is_none());
        fs::remove_file(&source).unwrap();
        assert!(cache.get(&source).is_none());
    }
}
