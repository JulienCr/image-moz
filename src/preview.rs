use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{ColorImage, Context, Pos2, Rect, TextureHandle, TextureOptions, Vec2, ViewportId};
use image::RgbaImage;
use image::imageops::FilterType;

use crate::formats::{self, MediaKind};
use crate::media::{Phase, Player, Status, Volume};
use crate::model::{self, Scene, view::ModelView};

const MIN_SCALE: f32 = 0.02;
const MAX_SCALE: f32 = 64.0;
/// Video frames are asked for in multiples of this many pixels, so a zoom does not resize them every frame.
const TARGET_STEP: f32 = 64.0;
/// Used until the app says otherwise: nothing may be audible by accident.
const SILENT: Volume = Volume { level: 1.0, muted: true };

/// Maps image pixels to viewport coordinates: `viewport = offset + pixel * scale`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewTransform {
    pub scale: f32,
    /// Image origin in viewport coordinates.
    pub offset: Vec2,
}

/// The part of `viewport` a fitted image may occupy: below a `top_inset` banner, inside `margin`.
pub fn fit_area(viewport: Rect, top_inset: f32, margin: f32) -> Rect {
    let mut area = viewport;
    area.min.y += top_inset;
    let area = area.shrink(margin);
    if area.width() > 0.0 && area.height() > 0.0 { area } else { viewport }
}

impl ViewTransform {
    /// Contain-fit, centered; images smaller than the viewport are upscaled too.
    pub fn fit(image: Vec2, viewport: Rect) -> Self {
        let scale = if image.x > 0.0 && image.y > 0.0 {
            (viewport.width() / image.x).min(viewport.height() / image.y).clamp(MIN_SCALE, MAX_SCALE)
        } else {
            1.0
        };
        let offset = viewport.min.to_vec2() + (viewport.size() - image * scale) / 2.0;
        Self { scale, offset }
    }

    /// Keeps the image point under `cursor` fixed while scaling by `factor`.
    pub fn zoom_at(&mut self, factor: f32, cursor: Pos2) {
        let scale = (self.scale * factor).clamp(MIN_SCALE, MAX_SCALE);
        let ratio = scale / self.scale;
        self.offset = cursor.to_vec2() - (cursor.to_vec2() - self.offset) * ratio;
        self.scale = scale;
    }

    pub fn pan(&mut self, delta: Vec2) {
        self.offset += delta;
    }

    pub fn image_rect(&self, image: Vec2) -> Rect {
        Rect::from_min_size(self.offset.to_pos2(), image * self.scale)
    }
}

/// True for the files that are played rather than shown: videos and sounds.
pub fn is_media(path: &Path) -> bool {
    matches!(formats::kind(path), Some(MediaKind::Video | MediaKind::Audio))
}

/// Pixel size to ask a video player for: `shown` rounded up to a step, within the texture limit.
fn frame_target(shown: Vec2, max_side: usize) -> (u32, u32) {
    let round = |v: f32| ((v / TARGET_STEP).ceil().max(1.0) * TARGET_STEP).min(max_side as f32) as u32;
    (round(shown.x), round(shown.y))
}

/// How a media preview is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaMode {
    /// Frames go through zoom and pan.
    Video,
    /// A waveform, also used for a video container without a video stream.
    Audio,
}

/// Repaints the viewport that shows a preview, from any thread.
///
/// A detached viewer is another viewport than the one that opened it, so the target is
/// refreshed from [`PreviewState::poll`], which runs inside the viewport that draws it.
#[derive(Clone)]
struct Repaint {
    ctx: Context,
    viewport: Arc<Mutex<ViewportId>>,
}

impl Repaint {
    fn new(ctx: &Context) -> Self {
        Self { ctx: ctx.clone(), viewport: Arc::new(Mutex::new(ctx.viewport_id())) }
    }

    fn attach(&self, ctx: &Context) {
        *self.viewport.lock().unwrap_or_else(|e| e.into_inner()) = ctx.viewport_id();
    }

    fn fire(&self) {
        let viewport = *self.viewport.lock().unwrap_or_else(|e| e.into_inner());
        self.ctx.request_repaint_of(viewport);
    }
}

/// Pointer state of the media control bar that must outlive a frame.
#[derive(Default)]
pub struct BarState {
    /// A drag that started on the bar is in progress.
    pub dragging: bool,
    /// Where the pointer was when the last seek or volume change was sent.
    pub last_x: Option<f32>,
}

/// What the worker decoded: a bitmap, or a model whose rendering is left to the UI thread.
enum Payload {
    Image(RgbaImage),
    Model(Arc<Scene>),
}

enum Loaded {
    Image { full: Arc<RgbaImage>, texture: ColorImage },
    Model(Arc<Scene>),
}

fn load_payload(path: &Path) -> Result<Payload, String> {
    match formats::kind(path) {
        Some(MediaKind::Model) => match model::load(path) {
            Ok(scene) => Ok(Payload::Model(Arc::new(scene))),
            Err(e) => model::embedded_preview(path).map(Payload::Image).ok_or_else(|| e.to_string()),
        },
        _ => formats::decode(path).map(|d| Payload::Image(d.image)).map_err(|e| e.to_string()),
    }
}

type Message = (u64, PathBuf, Result<Loaded, String>);

/// Full-frame preview of one image of the gallery order.
pub struct PreviewState {
    /// Position in the gallery's visible order.
    pub index: usize,
    /// Path being previewed; also the decode that is awaited until `image` is set.
    pub path: PathBuf,
    pub image: Option<TextureHandle>,
    /// Set instead of `image` when the file is a 3D model.
    pub model: Option<ModelView>,
    pub transform: Option<ViewTransform>,
    /// Refit to the viewport every frame until the user zooms or pans.
    pub fitted: bool,
    pub error: Option<String>,
    /// The file vanished under a detached viewer.
    pub deleted: bool,
    /// `Context` time of the last pointer movement; drives the help pill.
    pub pointer_moved_at: f64,
    /// Size the transform is computed against: the original dims once known.
    pub display_size: Option<Vec2>,
    pub bar: BarState,
    volume: Volume,
    /// Playback of a video or a sound; dropping it stops the sound at once.
    player: Option<Player>,
    /// A player to start at the next `poll`, with its autoplay flag.
    pending_start: Option<bool>,
    status: Option<Status>,
    target_px: (u32, u32),
    /// The waveform of a video container without a video stream was asked for.
    audio_decode: bool,
    repaint: Repaint,
    decoded: Option<Arc<RgbaImage>>,
    generation: u64,
    worker: Worker,
    rx: Receiver<Message>,
}

impl PreviewState {
    pub fn open(ctx: &Context, index: usize, path: PathBuf, size_hint: Option<Vec2>) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let repaint = Repaint::new(ctx);
        let notify = repaint.clone();
        let worker = Worker::spawn(load_payload, tx, Box::new(move || notify.fire()));
        let mut state = Self {
            index,
            path: PathBuf::new(),
            image: None,
            model: None,
            transform: None,
            fitted: true,
            error: None,
            deleted: false,
            pointer_moved_at: ctx.input(|i| i.time),
            display_size: None,
            bar: BarState::default(),
            volume: SILENT,
            player: None,
            pending_start: None,
            status: None,
            target_px: (0, 0),
            audio_decode: false,
            repaint,
            decoded: None,
            generation: 0,
            worker,
            rx,
        };
        state.show(ctx, index, path, size_hint);
        state
    }

    /// Switches to another image; results of earlier decodes are dropped.
    pub fn show(&mut self, ctx: &Context, index: usize, path: PathBuf, size_hint: Option<Vec2>) {
        self.index = index;
        self.path = path.clone();
        self.image = None;
        self.model = None;
        self.decoded = None;
        self.error = None;
        self.deleted = false;
        self.transform = None;
        self.fitted = true;
        self.display_size = size_hint;
        self.bar = BarState::default();
        self.load(ctx, true);
    }

    /// Loads the same file again, keeping what is on screen until the new content arrives.
    ///
    /// A media keeps playing or staying paused, but restarts from the beginning.
    pub fn reload(&mut self, ctx: &Context) {
        let autoplay = self.is_playing().unwrap_or(true);
        self.error = None;
        self.deleted = false;
        self.load(ctx, autoplay);
    }

    /// Starts decoding `path`, or playing it when it is a video or a sound.
    fn load(&mut self, ctx: &Context, autoplay: bool) {
        self.player = None;
        self.status = None;
        self.pending_start = None;
        self.audio_decode = false;
        match formats::kind(&self.path) {
            Some(MediaKind::Video) => {
                // Invalidates what an earlier file may still be decoding.
                self.generation += 1;
                self.pending_start = Some(autoplay);
            }
            Some(MediaKind::Audio) => {
                self.pending_start = Some(autoplay);
                self.submit(ctx);
            }
            _ => self.submit(ctx),
        }
    }

    fn submit(&mut self, ctx: &Context) {
        let path = self.path.clone();
        self.generation += 1;
        let max_side = ctx.input(|i| i.max_texture_side).max(1);
        self.worker.submit(Request { generation: self.generation, path, max_side });
    }

    /// The file vanished: nothing is shown or played any more.
    pub fn mark_deleted(&mut self) {
        self.deleted = true;
        self.player = None;
        self.pending_start = None;
        self.status = None;
    }

    pub fn poll(&mut self, ctx: &Context) {
        self.repaint.attach(ctx);
        self.poll_decode(ctx);
        self.poll_media(ctx);
    }

    fn poll_decode(&mut self, ctx: &Context) {
        let live = self.generation;
        while let Ok((generation, path, result)) = self.rx.try_recv() {
            if generation != live || path != self.path {
                continue;
            }
            match result {
                Ok(Loaded::Image { full, texture }) => {
                    let size = Vec2::new(full.width() as f32, full.height() as f32);
                    if self.display_size != Some(size) {
                        self.fitted = true;
                    }
                    self.display_size = Some(size);
                    self.image = Some(ctx.load_texture("preview", texture, TextureOptions::LINEAR));
                    self.decoded = Some(full);
                }
                Ok(Loaded::Model(scene)) => match ModelView::new(scene, &self.path) {
                    Some(view) => self.model = Some(view),
                    None => self.error = Some(model::ModelError::Empty.to_string()),
                },
                Err(e) => {
                    self.error = Some(e);
                    self.player = None;
                    self.pending_start = None;
                }
            }
        }
    }

    /// The full original decode of `path`, if it is the one previewed and already loaded.
    pub fn decoded_for(&self, path: &Path) -> Option<Arc<RgbaImage>> {
        (self.path == path).then(|| self.decoded.clone()).flatten()
    }

    fn poll_media(&mut self, ctx: &Context) {
        if let Some(autoplay) = self.pending_start.take() {
            self.start_player(ctx, autoplay);
        }
        let Some(player) = &self.player else {
            self.status = None;
            return;
        };
        let (status, frame) = (player.status(), player.take_frame());
        match &status.phase {
            Phase::Failed(message) => {
                self.error = Some(message.clone());
                self.player = None;
                self.status = None;
                return;
            }
            Phase::Ready => self.on_ready(ctx, status.size),
            Phase::Loading => {}
        }
        if let Some(frame) = frame {
            self.show_frame(ctx, frame);
        }
        self.status = Some(status);
    }

    fn start_player(&mut self, ctx: &Context, autoplay: bool) {
        let repaint = self.repaint.clone();
        let player = Player::open(&self.path, self.volume, autoplay, Arc::new(move || repaint.fire()));
        let screen = ctx.content_rect().size() * ctx.pixels_per_point();
        self.target_px = frame_target(screen, ctx.input(|i| i.max_texture_side).max(1));
        player.set_target_size(self.target_px);
        self.player = Some(player);
    }

    fn on_ready(&mut self, ctx: &Context, size: Option<(u32, u32)>) {
        match size {
            Some((w, h)) => {
                let size = Vec2::new(w as f32, h as f32);
                if self.display_size != Some(size) {
                    self.fitted = true;
                    self.display_size = Some(size);
                }
            }
            None if formats::kind(&self.path) == Some(MediaKind::Video) && !self.audio_decode => {
                self.audio_decode = true;
                self.submit(ctx);
            }
            None => {}
        }
    }

    /// One texture lives as long as the file, so playing does not allocate per frame.
    fn show_frame(&mut self, ctx: &Context, frame: ColorImage) {
        match &mut self.image {
            Some(texture) => texture.set(frame, TextureOptions::LINEAR),
            None => self.image = Some(ctx.load_texture("preview", frame, TextureOptions::LINEAR)),
        }
    }

    /// Asks the player for frames sharp enough for `shown` physical pixels on screen.
    pub fn want_pixels(&mut self, ctx: &Context, shown: Vec2) {
        let Some(player) = &self.player else { return };
        let target = frame_target(shown, ctx.input(|i| i.max_texture_side).max(1));
        if target != self.target_px {
            self.target_px = target;
            player.set_target_size(target);
        }
    }

    pub fn status(&self) -> Option<&Status> {
        self.status.as_ref()
    }

    /// How many times the file was (re)loaded.
    #[cfg(test)]
    pub(crate) fn loads(&self) -> u64 {
        self.generation
    }

    pub fn volume(&self) -> Volume {
        self.volume
    }

    /// Applies at once to the sound being played, and to the next one opened.
    pub fn set_volume(&mut self, volume: Volume) {
        if self.volume == volume {
            return;
        }
        self.volume = volume;
        if let Some(player) = &self.player {
            player.set_volume(volume);
        }
    }

    /// True while a player exists or is about to start.
    pub fn has_player(&self) -> bool {
        self.player.is_some() || self.pending_start.is_some()
    }

    pub fn media_mode(&self) -> Option<MediaMode> {
        if !self.has_player() {
            return None;
        }
        match formats::kind(&self.path)? {
            MediaKind::Audio => Some(MediaMode::Audio),
            MediaKind::Video => {
                let no_picture = self.status.as_ref().is_some_and(|s| s.phase == Phase::Ready && s.size.is_none());
                Some(if no_picture { MediaMode::Audio } else { MediaMode::Video })
            }
            _ => None,
        }
    }

    /// `None` without a player.
    pub fn is_playing(&self) -> Option<bool> {
        match (&self.pending_start, &self.player) {
            (Some(autoplay), _) => Some(*autoplay),
            (None, Some(player)) => Some(player.status().playing),
            (None, None) => None,
        }
    }

    /// Plays or pauses; replays from the start once the end was reached.
    pub fn toggle_play(&mut self) {
        match (&mut self.pending_start, &self.player) {
            (Some(autoplay), _) => *autoplay = !*autoplay,
            (None, Some(player)) => player.toggle(),
            (None, None) => {}
        }
    }

    pub fn pause(&mut self) {
        match (&mut self.pending_start, &self.player) {
            (Some(autoplay), _) => *autoplay = false,
            (None, Some(player)) => player.pause(),
            (None, None) => {}
        }
    }

    pub fn seek_to(&self, to: Duration) {
        if let Some(player) = &self.player {
            player.seek(to);
        }
    }

    /// Moves by `seconds` from the position shown, which follows a seek at once.
    pub fn seek_by(&self, seconds: i64) {
        let Some(player) = &self.player else { return };
        let position = player.status().position;
        let step = Duration::from_secs(seconds.unsigned_abs());
        player.seek(if seconds < 0 { position.saturating_sub(step) } else { position + step });
    }

    /// Length of the media, once its player knows it.
    pub fn duration(&self) -> Option<Duration> {
        self.status.as_ref().map(|s| s.duration).filter(|d| !d.is_zero())
    }
}

struct Request {
    generation: u64,
    path: PathBuf,
    max_side: usize,
}

struct Slot {
    request: Option<Request>,
    latest: u64,
    closed: bool,
}

struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
}

/// One long-lived decode thread that only ever works on the newest request.
struct Worker {
    shared: Arc<Shared>,
}

impl Worker {
    fn spawn(
        decode: impl Fn(&Path) -> Result<Payload, String> + Send + 'static,
        tx: Sender<Message>,
        notify: Box<dyn Fn() + Send>,
    ) -> Self {
        let shared = Arc::new(Shared {
            slot: Mutex::new(Slot { request: None, latest: 0, closed: false }),
            wake: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::spawn(move || {
            loop {
                let request = {
                    let mut slot = worker.slot.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if slot.closed {
                            return;
                        }
                        if let Some(r) = slot.request.take() {
                            break r;
                        }
                        slot = worker.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let is_stale = || {
                    let slot = worker.slot.lock().unwrap_or_else(|e| e.into_inner());
                    slot.closed || slot.latest != request.generation
                };
                if is_stale() {
                    continue;
                }
                let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decode(&request.path)))
                    .unwrap_or_else(|_| Err("decoder crashed".to_string()));
                if is_stale() {
                    continue;
                }
                let result = decoded.map(|payload| prepare(payload, request.max_side));
                let _ = tx.send((request.generation, request.path, result));
                notify();
            }
        });
        Self { shared }
    }

    fn submit(&self, request: Request) {
        let mut slot = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.latest = request.generation;
        slot.request = Some(request);
        self.shared.wake.notify_one();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shared.slot.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        self.shared.wake.notify_one();
    }
}

/// Texture-sized copy of an image (downscaled when a side exceeds `max_side`); models pass through.
fn prepare(payload: Payload, max_side: usize) -> Loaded {
    let full = match payload {
        Payload::Image(full) => full,
        Payload::Model(scene) => return Loaded::Model(scene),
    };
    let (w, h) = (full.width() as usize, full.height() as usize);
    let texture = if w.max(h) > max_side {
        let k = max_side as f32 / w.max(h) as f32;
        let (nw, nh) = (((w as f32 * k) as u32).max(1), ((h as f32 * k) as u32).max(1));
        let small = image::imageops::resize(&full, nw, nh, FilterType::Triangle);
        ColorImage::from_rgba_unmultiplied([nw as usize, nh as usize], small.as_raw())
    } else {
        ColorImage::from_rgba_unmultiplied([w, h], full.as_raw())
    };
    Loaded::Image { full: Arc::new(full), texture }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2, Rect};

    fn viewport() -> Rect {
        Rect::from_min_size(pos2(10.0, 20.0), vec2(800.0, 600.0))
    }

    #[test]
    fn fit_centers_and_contains() {
        let t = ViewTransform::fit(vec2(400.0, 100.0), viewport());
        let r = t.image_rect(vec2(400.0, 100.0));
        assert!((t.scale - 2.0).abs() < 1e-4, "small images are upscaled: {}", t.scale);
        assert!(viewport().contains_rect(r.expand(-0.01)));
        assert!((r.center() - viewport().center()).length() < 1e-3);
        let tall = ViewTransform::fit(vec2(3000.0, 6000.0), viewport());
        assert!((tall.scale - 0.1).abs() < 1e-4);
    }

    #[test]
    fn fitted_image_clears_the_banner() {
        let area = fit_area(viewport(), 44.0, 8.0);
        assert_eq!(area.min, pos2(18.0, 72.0));
        assert_eq!(area.max, pos2(802.0, 612.0));
        let image = vec2(1000.0, 1000.0);
        let r = ViewTransform::fit(image, area).image_rect(image);
        assert!((r.min.y - 72.0).abs() < 1e-3, "tall image touches the top of the area: {}", r.min.y);
        assert_eq!(fit_area(Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 40.0)), 44.0, 8.0).height(), 40.0);
    }

    #[test]
    fn zoom_keeps_point_under_cursor() {
        let image = vec2(1000.0, 500.0);
        let mut t = ViewTransform::fit(image, viewport());
        let cursor = pos2(300.0, 250.0);
        let before = (cursor - t.image_rect(image).min) / t.scale;
        t.zoom_at(1.1, cursor);
        t.zoom_at(1.1, cursor);
        let after = (cursor - t.image_rect(image).min) / t.scale;
        assert!((before - after).length() < 1e-3, "{before:?} vs {after:?}");
    }

    #[test]
    fn zoom_clamped() {
        let mut t = ViewTransform::fit(vec2(100.0, 100.0), viewport());
        t.zoom_at(1e9, pos2(0.0, 0.0));
        assert_eq!(t.scale, 64.0);
        t.zoom_at(1e-9, pos2(0.0, 0.0));
        assert_eq!(t.scale, 0.02);
    }

    #[test]
    fn worker_decodes_only_the_latest_request() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let (tx, rx) = crossbeam_channel::unbounded();
        let worker = Worker::spawn(
            move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(150));
                Ok(Payload::Image(RgbaImage::new(1, 1)))
            },
            tx,
            Box::new(|| {}),
        );
        let req = |g: u64| Request { generation: g, path: PathBuf::from(format!("{g}.png")), max_side: 100 };
        worker.submit(req(1));
        std::thread::sleep(Duration::from_millis(50));
        worker.submit(req(2));
        worker.submit(req(3));
        let (generation, _, result) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(generation, 3);
        assert!(result.is_ok());
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err(), "superseded results must not be sent");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "request 2 must be skipped");
    }

    #[test]
    fn worker_reports_decoder_panic() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let worker = Worker::spawn(|_| panic!("boom"), tx, Box::new(|| {}));
        worker.submit(Request { generation: 1, path: PathBuf::from("a.png"), max_side: 10 });
        let (_, _, result) = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(result.is_err());
    }

    /// Nothing may ever come out of the speakers while the suite runs.
    const MUTED: Volume = Volume { level: 0.0, muted: true };

    fn media_fixture(name: &str) -> PathBuf {
        crate::media::fixture(name)
    }

    fn silent_preview(ctx: &Context, name: &str) -> PreviewState {
        let mut preview = PreviewState::open(ctx, 0, media_fixture(name), None);
        preview.set_volume(MUTED);
        preview
    }

    fn poll_until(ctx: &Context, preview: &mut PreviewState, what: &str, done: impl Fn(&PreviewState) -> bool) {
        let start = std::time::Instant::now();
        loop {
            preview.poll(ctx);
            if done(preview) {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn frames_are_not_asked_beyond_what_is_shown_or_the_texture_limit() {
        assert_eq!(frame_target(Vec2::new(100.0, 40.0), 4096), (128, 64));
        assert_eq!(frame_target(Vec2::new(128.0, 64.0), 4096), (128, 64));
        assert_eq!(frame_target(Vec2::new(9000.0, 100.0), 2048), (2048, 128));
        assert_eq!(frame_target(Vec2::ZERO, 2048), (64, 64));
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn a_video_plays_into_one_texture_and_stepping_away_drops_the_player() {
        let ctx = Context::default();
        let mut preview = silent_preview(&ctx, "h264_aac.mp4");
        assert!(preview.has_player(), "a media is about to play from the moment it is opened");
        poll_until(&ctx, &mut preview, "the first frame", |p| p.image.is_some());
        assert_eq!(preview.media_mode(), Some(MediaMode::Video));
        assert_eq!(preview.display_size, Some(Vec2::new(160.0, 90.0)));
        let texture = preview.image.as_ref().unwrap().id();
        poll_until(&ctx, &mut preview, "playback", |p| p.status().is_some_and(|s| s.position > Duration::ZERO));
        assert_eq!(preview.image.as_ref().unwrap().id(), texture, "one texture is reused for every frame");
        assert!(preview.decoded_for(&preview.path).is_none(), "a video is not decoded as a whole");

        preview.show(&ctx, 1, PathBuf::from("still.png"), None);
        assert!(!preview.has_player() && preview.status().is_none() && preview.image.is_none());
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn a_reloaded_media_keeps_its_paused_state() {
        let ctx = Context::default();
        let mut preview = silent_preview(&ctx, "h264_aac.mp4");
        poll_until(&ctx, &mut preview, "the first frame", |p| p.image.is_some());
        preview.pause();
        preview.reload(&ctx);
        assert!(preview.image.is_some(), "what is on screen stays until the new content arrives");
        poll_until(&ctx, &mut preview, "the new player", |p| p.status().is_some_and(|s| s.phase == Phase::Ready));
        assert_eq!(preview.is_playing(), Some(false));

        preview.toggle_play();
        preview.reload(&ctx);
        poll_until(&ctx, &mut preview, "the new player", |p| p.status().is_some_and(|s| s.phase == Phase::Ready));
        assert_eq!(preview.is_playing(), Some(true));
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn a_video_container_without_picture_behaves_as_a_sound() {
        let ctx = Context::default();
        let mut preview = silent_preview(&ctx, "audio_only.mkv");
        poll_until(&ctx, &mut preview, "the waveform", |p| p.media_mode() == Some(MediaMode::Audio) && p.image.is_some());
        assert!(preview.duration().is_some());
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn a_sound_shows_its_waveform_and_a_deleted_file_stops_playing() {
        let ctx = Context::default();
        let mut preview = silent_preview(&ctx, "tone.ogg");
        assert_eq!(preview.media_mode(), Some(MediaMode::Audio));
        poll_until(&ctx, &mut preview, "the waveform", |p| p.image.is_some());
        poll_until(&ctx, &mut preview, "the player", |p| p.status().is_some_and(|s| s.phase == Phase::Ready));
        preview.mark_deleted();
        assert!(!preview.has_player() && preview.deleted);
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn an_unreadable_media_reports_a_french_error_and_drops_its_player() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.mp4");
        std::fs::write(&path, b"this is no video").unwrap();
        let ctx = Context::default();
        let mut preview = PreviewState::open(&ctx, 0, path, None);
        preview.set_volume(MUTED);
        poll_until(&ctx, &mut preview, "the failure", |p| p.error.is_some());
        assert!(!preview.has_player());
    }

    #[test]
    fn pausing_before_the_player_starts_prevents_autoplay() {
        let ctx = Context::default();
        let mut preview = PreviewState::open(&ctx, 0, media_fixture("tone.wav"), None);
        assert_eq!(preview.is_playing(), Some(true));
        preview.pause();
        assert_eq!(preview.is_playing(), Some(false));
        preview.toggle_play();
        assert_eq!(preview.is_playing(), Some(true));
        assert_eq!(PreviewState::open(&ctx, 0, PathBuf::from("a.png"), None).is_playing(), None);
    }

    #[test]
    fn pan_moves_offset() {
        let mut t = ViewTransform::fit(vec2(100.0, 100.0), viewport());
        let before = t.offset;
        t.pan(vec2(5.0, -7.0));
        assert_eq!(t.offset - before, vec2(5.0, -7.0));
    }
}
