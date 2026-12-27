//! The files converted for macOS, in a cache folder of their own.
//!
//! A purge may delete one that is playing: `AVPlayer` keeps it open, and macOS keeps an open file
//! readable, seeks included.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::thumbs::key_for;

/// What the converted files may total.
pub const CEILING: u64 = 2 << 30;
const STALE: Duration = Duration::from_secs(3600);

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
        let file = OpenOptions::new().write(true).open(&path).ok()?;
        let _ = file.set_modified(SystemTime::now());
        Some(path)
    }

    /// Where the conversion of `source` as it is now belongs.
    pub(super) fn target(&self, source: &Path) -> io::Result<PathBuf> {
        let meta = fs::metadata(source)?;
        let key = key_for(source, meta.modified()?, meta.len());
        Ok(self.dir.join(format!("{:016x}.mp4", key.0)))
    }
}

/// A `{key}.{pid}-{n}.part` untouched for an hour whose process is gone. The age alone would not
/// do: a long conversion that slept with the Mac looks old as it wakes.
fn is_abandoned(path: &Path) -> bool {
    if path.extension().is_none_or(|e| e != "part") {
        return false;
    }
    let modified = fs::metadata(path).and_then(|m| m.modified());
    let stale = modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STALE));
    let owner = path.file_stem().and_then(|s| Path::new(s).extension()?.to_str()?.split_once('-'));
    stale && !owner.is_some_and(|(pid, _)| pid.parse().is_ok_and(is_alive))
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
        let abandoned = file(format!("00ab.{gone}-0.part"), old);
        let kept = [
            file(format!("00ab.{live}-0.part"), old),
            file(format!("00ab.{gone}-1.part"), SystemTime::now()),
            file("00ab.mp4".into(), old),
        ];
        Converted::open(dir.path().to_path_buf()).unwrap();
        assert!(!abandoned.exists());
        assert!(kept.iter().all(|p| p.exists()));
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
