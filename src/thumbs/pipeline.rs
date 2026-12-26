use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crossbeam_channel::{Receiver, Sender};

use super::{
    CACHE_CEILING, DiskCache, THUMB_SIZE, Thumb, ThumbJob, ThumbKey, ThumbOutcome, ThumbResult,
};
use crate::formats::{self, MediaKind};

/// Each 4K decoder holds hundreds of megabytes, so only a few videos are open at once.
const MAX_VIDEOS: usize = 4;

#[derive(Default)]
struct State {
    /// Videos being worked on, thumbnails and probes together.
    videos: usize,
    wanted: VecDeque<ThumbJob>,
    probe: VecDeque<ThumbJob>,
    in_flight: HashSet<ThumbKey>,
    done: HashSet<ThumbKey>,
    probe_in_flight: HashSet<ThumbKey>,
    probe_done: HashSet<ThumbKey>,
    shutdown: bool,
}

struct Shared {
    state: Mutex<State>,
    cond: Condvar,
}

enum Work {
    Thumb(ThumbJob),
    Probe(ThumbJob),
}

fn is_video(job: &ThumbJob) -> bool {
    formats::kind(&job.path) == Some(MediaKind::Video)
}

/// The most urgent job that may start now: at the video limit, other files go ahead.
fn take_next(queue: &mut VecDeque<ThumbJob>, videos: usize) -> Option<ThumbJob> {
    let at = queue.iter().position(|j| videos < MAX_VIDEOS || !is_video(j))?;
    queue.remove(at)
}

pub struct ThumbPipeline {
    shared: Arc<Shared>,
    results: Receiver<ThumbResult>,
}

impl ThumbPipeline {
    pub fn new(cache: DiskCache, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cond: Condvar::new(),
        });
        let (tx, results) = crossbeam_channel::unbounded();
        let threads = thread::available_parallelism()
            .map_or(2, |n| n.get().saturating_sub(1))
            .max(2);
        for _ in 0..threads {
            let (shared, cache, tx, wake) =
                (shared.clone(), cache.clone(), tx.clone(), wake.clone());
            thread::spawn(move || worker(shared, cache, tx, wake));
        }
        thread::spawn(move || {
            if let Err(e) = cache.purge_to(CACHE_CEILING) {
                log::warn!("thumbnail cache purge failed: {e}");
            }
        });
        Self { shared, results }
    }

    /// Replaces the high-priority queue; the first job is the most urgent.
    pub fn set_wanted(&self, jobs: Vec<ThumbJob>) {
        let mut st = self.shared.state.lock().unwrap();
        let jobs: VecDeque<ThumbJob> = jobs
            .into_iter()
            .filter(|j| !st.done.contains(&j.key) && !st.in_flight.contains(&j.key))
            .collect();
        let added = !jobs.is_empty();
        st.wanted = jobs;
        drop(st);
        if added {
            self.shared.cond.notify_all();
        }
    }

    /// Replaces the low-priority queue of header-only dimension probes.
    pub fn set_probe(&self, jobs: Vec<ThumbJob>) {
        let mut st = self.shared.state.lock().unwrap();
        let jobs: VecDeque<ThumbJob> = jobs
            .into_iter()
            .filter(|j| !st.probe_done.contains(&j.key) && !st.probe_in_flight.contains(&j.key))
            .collect();
        let added = !jobs.is_empty();
        st.probe = jobs;
        drop(st);
        if added {
            self.shared.cond.notify_all();
        }
    }

    /// Lets `key` be requested again (thumb and probe); jobs already in flight are untouched.
    pub fn forget(&self, key: ThumbKey) {
        let mut st = self.shared.state.lock().unwrap();
        st.done.remove(&key);
        st.probe_done.remove(&key);
    }

    /// Forgets every finished key, e.g. when the folder changes.
    pub fn forget_all(&self) {
        let mut st = self.shared.state.lock().unwrap();
        st.done.clear();
        st.probe_done.clear();
    }

    pub fn try_iter(&self) -> Vec<ThumbResult> {
        self.results.try_iter().collect()
    }
}

impl Drop for ThumbPipeline {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().shutdown = true;
        self.shared.cond.notify_all();
    }
}

fn next_work(shared: &Shared) -> Option<Work> {
    let mut st = shared.state.lock().unwrap();
    loop {
        if st.shutdown {
            return None;
        }
        let videos = st.videos;
        if let Some(job) = take_next(&mut st.wanted, videos) {
            if st.in_flight.insert(job.key) {
                st.videos += usize::from(is_video(&job));
                return Some(Work::Thumb(job));
            }
            continue;
        }
        if let Some(job) = take_next(&mut st.probe, videos) {
            if st.probe_in_flight.insert(job.key) {
                st.videos += usize::from(is_video(&job));
                return Some(Work::Probe(job));
            }
            continue;
        }
        st = shared.cond.wait(st).unwrap();
    }
}

fn worker(
    shared: Arc<Shared>,
    cache: DiskCache,
    tx: Sender<ThumbResult>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    while let Some(work) = next_work(&shared) {
        let (job, is_probe, outcome) = match work {
            Work::Thumb(job) => {
                let outcome = guarded(&job, || make_thumb(&cache, &job));
                (job, false, outcome)
            }
            Work::Probe(job) => {
                let outcome = guarded(&job, || match formats::dimensions(&job.path) {
                    Ok(dims) => ThumbOutcome::Dims(dims),
                    Err(e) => failed(&job.path, true, e),
                });
                (job, true, outcome)
            }
        };
        {
            let mut st = shared.state.lock().unwrap();
            if is_probe {
                st.probe_in_flight.remove(&job.key);
                st.probe_done.insert(job.key);
            } else {
                st.in_flight.remove(&job.key);
                st.done.insert(job.key);
            }
            if is_video(&job) {
                st.videos -= 1;
                shared.cond.notify_one();
            }
        }
        let result = ThumbResult {
            path: job.path,
            key: job.key,
            outcome,
        };
        if tx.send(result).is_err() {
            return;
        }
        wake();
    }
}

/// Decoders can panic on malformed input; a panic must become `Failed`, not a dead worker.
fn guarded(job: &ThumbJob, f: impl FnOnce() -> ThumbOutcome) -> ThumbOutcome {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| {
        log::error!("thumbnail worker panicked on {}", job.path.display());
        ThumbOutcome::Failed
    })
}

/// What a tile is told when its file gives nothing; a failed probe is not worth a log line.
fn failed(path: &Path, is_probe: bool, error: formats::DecodeError) -> ThumbOutcome {
    match error {
        formats::DecodeError::NoPreview => ThumbOutcome::NoPreview,
        formats::DecodeError::Unavailable(reason) => ThumbOutcome::Unavailable(reason),
        e => {
            if !is_probe {
                log::warn!("thumbnail decode failed for {}: {e}", path.display());
            }
            ThumbOutcome::Failed
        }
    }
}

fn make_thumb(cache: &DiskCache, job: &ThumbJob) -> ThumbOutcome {
    if let Some(thumb) = cache.get(job.key) {
        return ThumbOutcome::Ready(thumb);
    }
    let decoded = match formats::decode(&job.path) {
        Ok(decoded) => decoded,
        Err(e) => return failed(&job.path, false, e),
    };
    let orig_dims = decoded.image.dimensions();
    // `thumbnail` upscales small images, so only call it when shrinking.
    let image = if orig_dims.0.max(orig_dims.1) > THUMB_SIZE {
        image::DynamicImage::ImageRgba8(decoded.image)
            .thumbnail(THUMB_SIZE, THUMB_SIZE)
            .to_rgba8()
    } else {
        decoded.image
    };
    let thumb = Thumb { image, orig_dims, triangles: decoded.triangles, duration: decoded.duration };
    if let Err(e) = cache.put(job.key, &thumb) {
        log::warn!("thumbnail cache write failed: {e}");
    }
    ThumbOutcome::Ready(thumb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thumbs::key_for;
    use std::time::{Duration, Instant};

    fn job(path: &Path) -> ThumbJob {
        let meta = std::fs::metadata(path).unwrap();
        ThumbJob {
            path: path.to_path_buf(),
            key: key_for(path, meta.modified().unwrap(), meta.len()),
        }
    }

    fn pipeline(dir: &Path) -> ThumbPipeline {
        ThumbPipeline::new(DiskCache::open(dir.to_path_buf()).unwrap(), Arc::new(|| {}))
    }

    fn wait_one(p: &ThumbPipeline) -> ThumbResult {
        let start = Instant::now();
        loop {
            if let Some(r) = p.try_iter().into_iter().next() {
                return r;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "timeout");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    fn wait_many(p: &ThumbPipeline, count: usize) -> Vec<ThumbResult> {
        let start = Instant::now();
        let mut results = Vec::new();
        while results.len() < count {
            results.extend(p.try_iter());
            assert!(start.elapsed() < Duration::from_secs(20), "timeout");
            thread::sleep(Duration::from_millis(10));
        }
        results
    }

    fn write_png(path: &Path, w: u32, h: u32) {
        image::RgbaImage::from_pixel(w, h, image::Rgba([10, 200, 30, 255]))
            .save(path)
            .unwrap();
    }

    fn ready(r: ThumbResult) -> Thumb {
        match r.outcome {
            ThumbOutcome::Ready(t) => t,
            _ => panic!("expected Ready"),
        }
    }

    #[test]
    fn pipeline_produces_thumb_with_long_side_512() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.png");
        write_png(&src, 2000, 1000);
        let p = pipeline(&dir.path().join("cache"));
        p.set_wanted(vec![job(&src)]);
        let t = ready(wait_one(&p));
        assert_eq!(t.image.dimensions(), (512, 256));
        assert_eq!(t.orig_dims, (2000, 1000));
    }

    #[test]
    fn images_go_ahead_of_videos_once_enough_videos_are_open() {
        let queued = |names: &[&str]| -> VecDeque<ThumbJob> {
            names.iter().zip(0..).map(|(n, k)| ThumbJob { path: n.into(), key: ThumbKey(k) }).collect()
        };
        let mut queue = queued(&["a.mp4", "b.mkv", "c.png"]);
        let mut next = |videos| take_next(&mut queue, videos).map(|j| j.path);
        assert_eq!(next(MAX_VIDEOS), Some("c.png".into()), "the limit holds back videos only");
        assert_eq!(next(MAX_VIDEOS), None);
        assert_eq!(next(MAX_VIDEOS - 1), Some("a.mp4".into()), "order is kept below the limit");
    }

    #[cfg(windows)]
    #[test]
    fn more_videos_than_the_limit_all_get_a_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let jobs: Vec<_> = (0..MAX_VIDEOS * 3)
            .map(|i| {
                let path = dir.path().join(format!("{i}.mp4"));
                std::fs::copy(crate::media::fixture("h264_aac.mp4"), &path).unwrap();
                job(&path)
            })
            .collect();
        let p = pipeline(&dir.path().join("cache"));
        let count = jobs.len();
        p.set_wanted(jobs);
        let results = wait_many(&p, count);
        assert!(results.iter().all(|r| matches!(r.outcome, ThumbOutcome::Ready(_))));
        assert_eq!(p.shared.state.lock().unwrap().videos, 0);
    }

    #[test]
    fn pipeline_small_image_not_upscaled() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.png");
        write_png(&src, 100, 50);
        let p = pipeline(&dir.path().join("cache"));
        p.set_wanted(vec![job(&src)]);
        assert_eq!(ready(wait_one(&p)).image.dimensions(), (100, 50));
    }

    #[test]
    fn pipeline_failed_on_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("bad.png");
        std::fs::write(&src, b"not an image").unwrap();
        let p = pipeline(&dir.path().join("cache"));
        p.set_wanted(vec![job(&src)]);
        assert!(matches!(wait_one(&p).outcome, ThumbOutcome::Failed));
    }

    #[test]
    fn pipeline_second_request_hits_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let src = dir.path().join("a.png");
        write_png(&src, 300, 300);
        let j = job(&src);
        let p = pipeline(&cache_dir);
        p.set_wanted(vec![ThumbJob {
            path: j.path.clone(),
            key: j.key,
        }]);
        ready(wait_one(&p));
        drop(p);
        std::fs::remove_file(&src).unwrap();
        let p2 = pipeline(&cache_dir);
        p2.set_wanted(vec![j]);
        assert_eq!(ready(wait_one(&p2)).orig_dims, (300, 300));
    }

    #[test]
    fn finished_key_is_not_produced_again() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.png");
        write_png(&src, 64, 64);
        let j = job(&src);
        let p = pipeline(&dir.path().join("cache"));
        p.set_wanted(vec![ThumbJob {
            path: j.path.clone(),
            key: j.key,
        }]);
        wait_one(&p);
        p.set_wanted(vec![j]);
        thread::sleep(Duration::from_millis(200));
        assert!(p.try_iter().is_empty());
    }

    #[test]
    fn forgotten_key_is_produced_again() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.png");
        write_png(&src, 64, 64);
        let j = job(&src);
        let p = pipeline(&dir.path().join("cache"));
        let again = || ThumbJob { path: j.path.clone(), key: j.key };
        p.set_wanted(vec![again()]);
        p.set_probe(vec![again()]);
        let mut seen = 0;
        let start = Instant::now();
        while seen < 2 {
            seen += p.try_iter().len();
            assert!(start.elapsed() < Duration::from_secs(20), "timeout");
            thread::sleep(Duration::from_millis(10));
        }
        p.set_wanted(vec![again()]);
        p.set_probe(vec![again()]);
        thread::sleep(Duration::from_millis(200));
        assert!(p.try_iter().is_empty());

        p.forget(j.key);
        p.set_wanted(vec![again()]);
        assert!(matches!(wait_one(&p).outcome, ThumbOutcome::Ready(_)));
        p.set_probe(vec![again()]);
        assert!(matches!(wait_one(&p).outcome, ThumbOutcome::Dims((64, 64))));
    }

    #[test]
    fn forget_all_clears_every_finished_key() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.png");
        write_png(&src, 64, 64);
        let j = job(&src);
        let p = pipeline(&dir.path().join("cache"));
        p.set_wanted(vec![ThumbJob { path: j.path.clone(), key: j.key }]);
        wait_one(&p);
        p.forget_all();
        p.set_wanted(vec![j]);
        assert!(matches!(wait_one(&p).outcome, ThumbOutcome::Ready(_)));
    }

    #[test]
    fn panic_in_job_becomes_failed() {
        let job = ThumbJob {
            path: "x".into(),
            key: ThumbKey(1),
        };
        let out = guarded(&job, || panic!("boom"));
        assert!(matches!(out, ThumbOutcome::Failed));
    }

    #[test]
    fn an_unavailable_format_keeps_its_reason() {
        let unavailable = || formats::DecodeError::Unavailable("x".into());
        for is_probe in [false, true] {
            let outcome = failed(Path::new("a.mp4"), is_probe, unavailable());
            assert!(matches!(outcome, ThumbOutcome::Unavailable(reason) if reason == "x"));
        }
    }

    #[test]
    fn pipeline_reports_no_preview() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.blend");
        let blocks = vec![(*b"REND", vec![0; 16]), (*b"GLOB", vec![0; 8])];
        std::fs::write(&src, crate::blend::synth(b"BLENDER17-01v0501", &blocks, None)).unwrap();
        let p = pipeline(&dir.path().join("cache"));
        p.set_wanted(vec![job(&src)]);
        assert!(matches!(wait_one(&p).outcome, ThumbOutcome::NoPreview));
        p.set_probe(vec![job(&src)]);
        assert!(matches!(wait_one(&p).outcome, ThumbOutcome::NoPreview));
    }

    #[cfg(windows)]
    #[test]
    fn video_and_audio_thumbs_keep_their_duration_through_the_cache() {
        let media = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/media");
        let dir = tempfile::tempdir().unwrap();
        let (video, audio) = (dir.path().join("a.mp4"), dir.path().join("a.wav"));
        std::fs::copy(media.join("h264_aac.mp4"), &video).unwrap();
        std::fs::copy(media.join("tone.wav"), &audio).unwrap();
        let cache_dir = dir.path().join("cache");
        let jobs = [job(&video), job(&audio)];
        let p = pipeline(&cache_dir);
        p.set_wanted(jobs.to_vec());
        let mut thumbs: Vec<Thumb> = wait_many(&p, 2).into_iter().map(ready).collect();
        thumbs.sort_by_key(|t| t.orig_dims);
        assert_eq!(thumbs[0].orig_dims, (160, 90));
        assert_eq!(thumbs[1].orig_dims, (1024, 512));
        assert_eq!(thumbs[1].image.dimensions(), (512, 256));
        assert!(thumbs.iter().all(|t| t.duration.is_some_and(|d| d.as_millis() > 800)));
        drop(p);

        std::fs::remove_file(&video).unwrap();
        std::fs::remove_file(&audio).unwrap();
        let p = pipeline(&cache_dir);
        p.set_wanted(jobs.to_vec());
        let cached: Vec<Thumb> = wait_many(&p, 2).into_iter().map(ready).collect();
        assert!(cached.iter().all(|t| t.duration.is_some_and(|d| d.as_millis() > 800)));
    }

    #[test]
    fn probe_returns_dims() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.png");
        write_png(&src, 123, 45);
        let p = pipeline(&dir.path().join("cache"));
        p.set_probe(vec![job(&src)]);
        assert!(matches!(
            wait_one(&p).outcome,
            ThumbOutcome::Dims((123, 45))
        ));
    }
}
