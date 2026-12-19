use std::fs;
use std::io::{self, Cursor};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::{Thumb, ThumbKey};

/// Current format: dimensions, triangles, then the duration in milliseconds.
const MAGIC: &[u8; 4] = b"IMZ3";
const HEADER_LEN: usize = 24;
/// Entries written before durations existed are still read, without one.
const MAGIC_V2: &[u8; 4] = b"IMZ2";
const HEADER_LEN_V2: usize = 16;
const NO_TRIANGLES: u32 = u32::MAX;
const NO_DURATION: u64 = u64::MAX;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct DiskCache {
    dir: PathBuf,
}

impl DiskCache {
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    /// `IMAGE_MOZ_CACHE_DIR` replaces the default location; used by the end-to-end suite.
    pub fn default_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("IMAGE_MOZ_CACHE_DIR").filter(|d| !d.is_empty()) {
            return PathBuf::from(dir);
        }
        directories::BaseDirs::new()
            .map(|d| d.data_local_dir().join("image-moz").join("thumbs"))
            .unwrap_or_else(|| std::env::temp_dir().join("image-moz").join("thumbs"))
    }

    fn path_for(&self, key: ThumbKey) -> PathBuf {
        self.dir.join(format!("{:016x}.imz", key.0))
    }

    /// Returns the cached thumbnail and refreshes its mtime so purging is LRU.
    pub fn get(&self, key: ThumbKey) -> Option<Thumb> {
        let path = self.path_for(key);
        let bytes = fs::read(&path).ok()?;
        let thumb = decode(&bytes)?;
        if let Ok(file) = fs::OpenOptions::new().write(true).open(&path) {
            let _ = file.set_modified(SystemTime::now());
        }
        Some(thumb)
    }

    pub fn put(&self, key: ThumbKey, thumb: &Thumb) -> io::Result<()> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&thumb.orig_dims.0.to_le_bytes());
        bytes.extend_from_slice(&thumb.orig_dims.1.to_le_bytes());
        bytes.extend_from_slice(&thumb.triangles.unwrap_or(NO_TRIANGLES).to_le_bytes());
        let millis = thumb.duration.map_or(NO_DURATION, |d| d.as_millis().min(u128::from(NO_DURATION - 1)) as u64);
        bytes.extend_from_slice(&millis.to_le_bytes());
        let mut qoi = Cursor::new(Vec::new());
        thumb
            .image
            .write_to(&mut qoi, image::ImageFormat::Qoi)
            .map_err(io::Error::other)?;
        bytes.extend_from_slice(&qoi.into_inner());
        let tmp = self.dir.join(format!(
            "{:016x}.{}.tmp",
            key.0,
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&tmp, &bytes)?;
        fs::rename(&tmp, self.path_for(key)).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    /// Drops the entry for `key`; a missing one is not an error.
    pub fn remove(&self, key: ThumbKey) {
        let _ = fs::remove_file(self.path_for(key));
    }

    /// Deletes the least recently used entries until the total is at most
    /// `ceiling`; returns the number of bytes removed.
    pub fn purge_to(&self, ceiling: u64) -> io::Result<u64> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "imz") {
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
        for (_, len, path) in entries {
            if total <= ceiling {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                total -= len;
                removed += len;
            }
        }
        Ok(removed)
    }
}

fn decode(bytes: &[u8]) -> Option<Thumb> {
    let (header_len, has_duration) = match bytes.get(..4)? {
        m if m == MAGIC => (HEADER_LEN, true),
        m if m == MAGIC_V2 => (HEADER_LEN_V2, false),
        _ => return None,
    };
    let w = u32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    let h = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    let triangles = u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?);
    let millis = if has_duration { u64::from_le_bytes(bytes.get(16..24)?.try_into().ok()?) } else { NO_DURATION };
    let image = image::load_from_memory_with_format(bytes.get(header_len..)?, image::ImageFormat::Qoi)
        .ok()?
        .to_rgba8();
    Some(Thumb {
        image,
        orig_dims: (w, h),
        triangles: (triangles != NO_TRIANGLES).then_some(triangles),
        duration: (millis != NO_DURATION).then(|| Duration::from_millis(millis)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thumbs::key_for;
    use std::path::Path;
    use std::time::Duration;

    fn thumb(w: u32, h: u32) -> Thumb {
        let image = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([x as u8, y as u8, 7, 255]));
        Thumb {
            image,
            orig_dims: (w * 4, h * 4),
            triangles: None,
            duration: None,
        }
    }

    #[test]
    fn key_changes_with_mtime_and_size() {
        let p = Path::new("C:/a/b.png");
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let base = key_for(p, t, 10);
        assert_ne!(base, key_for(p, t + Duration::from_micros(1), 10));
        assert_ne!(base, key_for(p, t, 11));
        assert_eq!(base, key_for(p, t, 10));
    }

    #[test]
    fn default_dir_has_no_cache_component() {
        let dir = DiskCache::default_dir();
        assert!(dir.ends_with(Path::new("image-moz").join("thumbs")));
        assert!(dir.components().all(|c| c.as_os_str() != "cache"));
    }

    #[test]
    fn key_is_case_insensitive_on_path() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(5);
        assert_eq!(
            key_for(Path::new("C:/Photos/A.PNG"), t, 1),
            key_for(Path::new("c:/photos/a.png"), t, 1)
        );
    }

    #[test]
    fn cache_roundtrip_unicode_path() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("\u{e9} dossier").join("\u{fc}.png");
        let cache = DiskCache::open(dir.path().join("cache")).unwrap();
        let key = key_for(&src, SystemTime::UNIX_EPOCH, 3);
        let t = thumb(20, 10);
        cache.put(key, &t).unwrap();
        let got = cache.get(key).unwrap();
        assert_eq!(got.image, t.image);
        assert_eq!(got.orig_dims, t.orig_dims);
    }

    #[test]
    fn cache_roundtrips_triangles() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        let mut t = thumb(8, 8);
        t.triangles = Some(7);
        cache.put(ThumbKey(1), &t).unwrap();
        assert_eq!(cache.get(ThumbKey(1)).unwrap().triangles, Some(7));
        t.triangles = None;
        cache.put(ThumbKey(2), &t).unwrap();
        assert_eq!(cache.get(ThumbKey(2)).unwrap().triangles, None);
    }

    #[test]
    fn cache_roundtrips_duration() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        let mut t = thumb(8, 8);
        t.duration = Some(Duration::from_millis(83_250));
        cache.put(ThumbKey(1), &t).unwrap();
        assert_eq!(cache.get(ThumbKey(1)).unwrap().duration, t.duration);
        t.duration = None;
        cache.put(ThumbKey(2), &t).unwrap();
        assert_eq!(cache.get(ThumbKey(2)).unwrap().duration, None);
    }

    #[test]
    fn previous_cache_format_is_still_read() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        let t = thumb(8, 6);
        let mut qoi = Cursor::new(Vec::new());
        t.image.write_to(&mut qoi, image::ImageFormat::Qoi).unwrap();
        let mut bytes = b"IMZ2".to_vec();
        for field in [32u32, 24, 7] {
            bytes.extend_from_slice(&field.to_le_bytes());
        }
        bytes.extend_from_slice(&qoi.into_inner());
        fs::write(cache.path_for(ThumbKey(1)), bytes).unwrap();
        let got = cache.get(ThumbKey(1)).unwrap();
        assert_eq!((got.image, got.orig_dims, got.triangles, got.duration), (t.image, (32, 24), Some(7), None));
    }

    #[test]
    fn truncated_header_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        for bytes in [&b"IMZ3"[..], b"IMZ3\x01\0\0\0", b"IMZ2\x01\0\0\0\x01\0\0\0\xff\xff\xff\xff"] {
            fs::write(cache.path_for(ThumbKey(1)), bytes).unwrap();
            assert!(cache.get(ThumbKey(1)).is_none());
        }
    }

    #[test]
    fn old_cache_format_is_a_miss() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        cache.put(ThumbKey(1), &thumb(8, 8)).unwrap();
        let path = cache.path_for(ThumbKey(1));
        let mut bytes = fs::read(&path).unwrap();
        bytes[..4].copy_from_slice(b"IMZ1");
        fs::write(&path, bytes).unwrap();
        assert!(cache.get(ThumbKey(1)).is_none());
    }

    #[test]
    fn remove_drops_only_the_given_key() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        cache.put(ThumbKey(1), &thumb(8, 8)).unwrap();
        cache.put(ThumbKey(2), &thumb(8, 8)).unwrap();
        cache.remove(ThumbKey(1));
        cache.remove(ThumbKey(99));
        assert!(cache.get(ThumbKey(1)).is_none());
        assert!(cache.get(ThumbKey(2)).is_some());
    }

    #[test]
    fn purge_removes_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        let cache = DiskCache::open(dir.path().to_path_buf()).unwrap();
        let keys = [ThumbKey(1), ThumbKey(2), ThumbKey(3)];
        let base = SystemTime::now() - Duration::from_secs(1000);
        for (i, k) in keys.iter().enumerate() {
            cache.put(*k, &thumb(16, 16)).unwrap();
            let f = fs::OpenOptions::new()
                .write(true)
                .open(cache.path_for(*k))
                .unwrap();
            f.set_modified(base + Duration::from_secs(i as u64 * 10))
                .unwrap();
        }
        let one = fs::metadata(cache.path_for(keys[0])).unwrap().len();
        let removed = cache.purge_to(one * 2).unwrap();
        assert_eq!(removed, one);
        assert!(!cache.path_for(keys[0]).exists());
        assert!(cache.path_for(keys[1]).exists());
        assert!(cache.path_for(keys[2]).exists());
    }
}
