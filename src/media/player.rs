//! Audio and video playback on the Media Foundation media engine, in frame-server mode.
//!
//! Each [`Player`] runs one thread that owns every COM object; the UI side only reads shared
//! state and queues commands, so it never blocks.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use eframe::egui::{Color32, ColorImage};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmap, IWICImagingFactory,
    WICBitmapCacheOnDemand,
};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFAttributes, IMFByteStream, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineEx, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_EVENT_CANPLAY, MF_MEDIA_ENGINE_EVENT_ENDED,
    MF_MEDIA_ENGINE_EVENT_ERROR, MF_MEDIA_ENGINE_EVENT_FORMATCHANGE,
    MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA,
    MF_MEDIA_ENGINE_EVENT_SEEKED, MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MFCreateAttributes,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::{BSTR, implement};

use super::{MfSession, open_byte_stream, reader};

const VIDEO_POLL: Duration = Duration::from_millis(4);
const AUDIO_POLL: Duration = Duration::from_millis(40);
const IDLE_POLL: Duration = Duration::from_millis(250);
const RETRY_POLL: Duration = Duration::from_millis(20);
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// A seek whose completion event never came is considered done after this long.
const SEEK_SETTLE: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Volume {
    /// 0.0 to 1.0.
    pub level: f32,
    pub muted: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Phase {
    Loading,
    Ready,
    /// User-facing, in French.
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Status {
    pub phase: Phase,
    pub playing: bool,
    pub ended: bool,
    /// Follows a requested seek at once, before the engine reaches it.
    pub position: Duration,
    pub duration: Duration,
    /// Displayed size of the video; `None` for audio.
    pub size: Option<(u32, u32)>,
}

struct State {
    status: Status,
    /// Newest seek not yet reached by the engine, and its sequence number.
    pending_seek: Option<Duration>,
    seek_seq: u64,
}

struct Shared {
    state: Mutex<State>,
    frame: Mutex<Option<ColorImage>>,
    exited: AtomicBool,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum Msg {
    Play,
    Pause,
    Seek(Duration),
    Volume(Volume),
    Target((u32, u32)),
    Event(u32, usize, u32),
    Close,
}

pub struct Player {
    shared: Arc<Shared>,
    tx: Sender<Msg>,
}

impl Player {
    /// Starts loading and, if `autoplay`, plays as soon as it can.
    ///
    /// `wake` is called from the player thread on every new frame or state change. Call
    /// [`Player::set_target_size`] right away: until then frames come at the native size.
    pub fn open(path: &Path, volume: Volume, autoplay: bool, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                status: Status {
                    phase: Phase::Loading,
                    playing: autoplay,
                    ended: false,
                    position: Duration::ZERO,
                    duration: Duration::ZERO,
                    size: None,
                },
                pending_seek: None,
                seek_seq: 0,
            }),
            frame: Mutex::new(None),
            exited: AtomicBool::new(false),
        });
        let (tx, rx) = crossbeam_channel::unbounded();
        let job = Job {
            path: path.to_path_buf(),
            volume,
            autoplay,
            shared: shared.clone(),
            wake: wake.clone(),
            tx: tx.clone(),
            rx,
        };
        let spawned = std::thread::Builder::new().name("media-player".into()).spawn(move || run(job));
        if let Err(e) = spawned {
            fail(&shared, &wake, format!("Lecture impossible : {e}"));
        }
        Self { shared, tx }
    }

    pub fn status(&self) -> Status {
        self.shared.state().status.clone()
    }

    /// Newest frame not taken yet, opaque.
    pub fn take_frame(&self) -> Option<ColorImage> {
        self.shared.frame.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// Pixel size wanted on screen: frames are scaled down to fit it, never above the native size.
    pub fn set_target_size(&self, size: (u32, u32)) {
        let _ = self.tx.send(Msg::Target(size));
    }

    /// Restarts from the beginning when the media has ended.
    pub fn play(&self) {
        let restart = {
            let mut state = self.shared.state();
            state.status.playing = true;
            state.status.ended
        };
        if restart {
            self.seek(Duration::ZERO);
        }
        let _ = self.tx.send(Msg::Play);
    }

    pub fn pause(&self) {
        self.shared.state().status.playing = false;
        let _ = self.tx.send(Msg::Pause);
    }

    pub fn toggle(&self) {
        if self.status().playing {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Clamped to the duration; shows the new frame even while paused.
    pub fn seek(&self, to: Duration) {
        let to = {
            let mut state = self.shared.state();
            let duration = state.status.duration;
            let to = if duration.is_zero() { to } else { to.min(duration) };
            state.status.position = to;
            state.status.ended = false;
            state.pending_seek = Some(to);
            state.seek_seq += 1;
            to
        };
        let _ = self.tx.send(Msg::Seek(to));
    }

    pub fn set_volume(&self, volume: Volume) {
        let _ = self.tx.send(Msg::Volume(volume));
    }

    #[cfg(test)]
    fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Close);
    }
}

fn fail(shared: &Shared, wake: &Arc<dyn Fn() + Send + Sync>, message: String) {
    let mut state = shared.state();
    state.status.phase = Phase::Failed(message);
    state.status.playing = false;
    drop(state);
    wake();
}

struct Job {
    path: PathBuf,
    volume: Volume,
    autoplay: bool,
    shared: Arc<Shared>,
    wake: Arc<dyn Fn() + Send + Sync>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
}

#[implement(IMFMediaEngineNotify)]
struct Notify(Sender<Msg>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> windows::core::Result<()> {
        let _ = self.0.send(Msg::Event(event, param1, param2));
        Ok(())
    }
}

fn run(job: Job) {
    let (shared, wake) = (job.shared.clone(), job.wake.clone());
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match Worker::start(&job) {
        Ok(worker) => worker.serve(&job.rx),
        Err(message) => {
            fail(&shared, &wake, message);
            // Keep draining until the player is dropped, so that commands never pile up.
            while !matches!(job.rx.recv(), Ok(Msg::Close) | Err(_)) {}
        }
    }));
    if outcome.is_err() {
        log::error!("media player thread panicked on {}", job.path.display());
        fail(&shared, &wake, "La lecture a échoué de façon inattendue".into());
    }
    shared.exited.store(true, Ordering::Release);
}

struct Worker {
    engine: IMFMediaEngine,
    factory: IWICImagingFactory,
    bitmap: Option<IWICBitmap>,
    _stream: IMFByteStream,
    shared: Arc<Shared>,
    wake: Arc<dyn Fn() + Send + Sync>,
    path: PathBuf,
    started: Instant,
    want_play: bool,
    ready: bool,
    failed: bool,
    has_video: bool,
    native: (u32, u32),
    target: Option<(u32, u32)>,
    out: (u32, u32),
    deferred_seek: Option<Duration>,
    applied_seq: u64,
    applied_at: Instant,
    last_pts: i64,
    /// The output size changed: the frame on screen must be produced again at the new size.
    rescale: bool,
    last_wake: Instant,
    pixels: Vec<u8>,
    _session: MfSession,
}

fn secs(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

fn duration_of(seconds: f64) -> Duration {
    if seconds.is_finite() && seconds > 0.0 { Duration::from_secs_f64(seconds) } else { Duration::ZERO }
}

fn describe(e: &windows::core::Error) -> String {
    format!("Lecture impossible (erreur {:#010X})", e.code().0 as u32)
}

impl Worker {
    fn start(job: &Job) -> Result<Self, String> {
        let err = |e: windows::core::Error| describe(&e);
        let session = MfSession::new().map_err(err)?;
        let stream = open_byte_stream(&job.path).map_err(|e| describe_io(&job.path, &e))?;
        let notify: IMFMediaEngineNotify = Notify(job.tx.clone()).into();
        let mut attributes: Option<IMFAttributes> = None;
        unsafe { MFCreateAttributes(&mut attributes, 3) }.map_err(err)?;
        let attributes = attributes.ok_or("Lecture impossible")?;
        unsafe {
            attributes.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify).map_err(err)?;
            attributes
                .SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32)
                .map_err(err)?;
        }
        let factory: IMFMediaEngineClassFactory =
            unsafe { CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER) }
                .map_err(err)?;
        let engine = unsafe { factory.CreateInstance(0, &attributes) }.map_err(err)?;
        let wic: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }.map_err(err)?;
        let worker = Worker {
            engine,
            factory: wic,
            bitmap: None,
            _stream: stream,
            shared: job.shared.clone(),
            wake: job.wake.clone(),
            path: job.path.clone(),
            started: Instant::now(),
            want_play: job.autoplay,
            ready: false,
            failed: false,
            has_video: false,
            native: (0, 0),
            target: None,
            out: (0, 0),
            deferred_seek: None,
            applied_seq: 0,
            applied_at: Instant::now(),
            last_pts: i64::MIN,
            rescale: false,
            last_wake: Instant::now(),
            pixels: Vec::new(),
            _session: session,
        };
        // Silent before the source loads, so that nothing can leak out first.
        worker.apply_volume(job.volume);
        let ex: IMFMediaEngineEx = windows::core::Interface::cast(&worker.engine).map_err(err)?;
        let name = BSTR::from(job.path.to_string_lossy().as_ref());
        unsafe { ex.SetSourceFromByteStream(&worker._stream, &name) }.map_err(err)?;
        Ok(worker)
    }

    fn serve(mut self, rx: &Receiver<Msg>) {
        loop {
            let first = match rx.recv_timeout(self.poll_interval()) {
                Ok(msg) => Some(msg),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if let Some(first) = first {
                let mut batch = vec![first];
                batch.extend(rx.try_iter());
                if !self.handle(batch) {
                    break;
                }
            }
            self.tick();
        }
    }

    fn poll_interval(&self) -> Duration {
        if self.failed {
            IDLE_POLL
        } else if !self.ready || self.rescale || self.shared.state().pending_seek.is_some() {
            RETRY_POLL
        } else if self.want_play && self.has_video {
            VIDEO_POLL
        } else if self.want_play {
            AUDIO_POLL
        } else {
            IDLE_POLL
        }
    }

    /// Applies a batch of commands in order; a burst of seeks collapses to the newest.
    fn handle(&mut self, batch: Vec<Msg>) -> bool {
        if batch.iter().any(|m| matches!(m, Msg::Close)) {
            return false;
        }
        let (mut seek, mut target) = (None, None);
        for msg in batch {
            match msg {
                Msg::Seek(to) => seek = Some(to),
                Msg::Target(size) => target = Some(size),
                Msg::Volume(volume) => self.apply_volume(volume),
                other => {
                    if let Some(to) = seek.take() {
                        self.seek(to);
                    }
                    match other {
                        Msg::Play => self.play(),
                        Msg::Pause => self.pause(),
                        Msg::Event(event, p1, p2) => self.on_event(event, p1, p2),
                        _ => {}
                    }
                }
            }
        }
        if let Some(to) = seek {
            self.seek(to);
        }
        if let Some(size) = target {
            self.target = Some(size);
            self.update_output();
        }
        true
    }

    fn apply_volume(&self, volume: Volume) {
        unsafe {
            let _ = self.engine.SetVolume(f64::from(volume.level.clamp(0.0, 1.0)));
            let _ = self.engine.SetMuted(volume.muted);
        }
    }

    fn play(&mut self) {
        self.want_play = true;
        if !self.ready || self.failed {
            return;
        }
        unsafe {
            let _ = self.engine.Play();
        }
    }

    fn pause(&mut self) {
        self.want_play = false;
        if self.ready && !self.failed {
            unsafe {
                let _ = self.engine.Pause();
            }
        }
    }

    fn seek(&mut self, to: Duration) {
        if !self.ready || self.failed {
            self.deferred_seek = Some(to);
            return;
        }
        let duration = duration_of(unsafe { self.engine.GetDuration() });
        let to = if duration.is_zero() { to } else { to.min(duration) };
        let _ = unsafe { self.engine.SetCurrentTime(secs(to)) };
        self.applied_seq = self.shared.state().seek_seq;
        self.applied_at = Instant::now();
    }

    fn on_event(&mut self, event: u32, p1: usize, p2: u32) {
        if self.failed {
            return;
        }
        let is = |e: windows::Win32::Media::MediaFoundation::MF_MEDIA_ENGINE_EVENT| e.0 as u32 == event;
        if is(MF_MEDIA_ENGINE_EVENT_ERROR) {
            self.fail_playback(p1, p2);
        } else if is(MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA) || is(MF_MEDIA_ENGINE_EVENT_FORMATCHANGE) {
            self.read_metadata();
        } else if is(MF_MEDIA_ENGINE_EVENT_CANPLAY) {
            self.become_ready();
        } else if is(MF_MEDIA_ENGINE_EVENT_SEEKED) {
            self.finish_seek();
        } else if is(MF_MEDIA_ENGINE_EVENT_ENDED) {
            self.on_ended();
        }
    }

    fn fail_playback(&mut self, code: usize, hresult: u32) {
        let message = reader::failure_message(&self.path)
            .unwrap_or_else(|| format!("Lecture impossible (erreur {hresult:#010X}, code {code})"));
        self.failed = true;
        unsafe {
            let _ = self.engine.SetMuted(true);
            let _ = self.engine.Shutdown();
        }
        fail(&self.shared, &self.wake, message);
    }

    fn read_metadata(&mut self) {
        let (mut w, mut h) = (0u32, 0u32);
        self.has_video = unsafe { self.engine.HasVideo() }.as_bool();
        if self.has_video {
            let _ = unsafe { self.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h)) };
            self.native = (w, h);
            self.update_output();
        }
        let duration = duration_of(unsafe { self.engine.GetDuration() });
        {
            let mut state = self.shared.state();
            state.status.duration = duration;
            state.status.size = (self.has_video && w > 0 && h > 0).then_some((w, h));
        }
        (self.wake)();
    }

    fn become_ready(&mut self) {
        if self.ready {
            return;
        }
        self.read_metadata();
        self.ready = true;
        self.shared.state().status.phase = Phase::Ready;
        if let Some(to) = self.deferred_seek.take() {
            self.seek(to);
        }
        if self.want_play {
            self.play();
        }
        (self.wake)();
    }

    fn finish_seek(&mut self) {
        if unsafe { self.engine.IsSeeking() }.as_bool() {
            return;
        }
        let mut state = self.shared.state();
        if state.seek_seq != self.applied_seq {
            return;
        }
        state.pending_seek = None;
        drop(state);
        (self.wake)();
    }

    fn on_ended(&mut self) {
        // A seek requested just before the end wins: playback goes on from there.
        if self.shared.state().pending_seek.is_some() {
            if self.want_play {
                self.play();
            }
            return;
        }
        // Otherwise the engine would resume by itself on the next seek.
        self.pause();
        {
            let mut state = self.shared.state();
            state.status.playing = false;
            state.status.ended = true;
            state.status.position = state.status.duration;
        }
        (self.wake)();
    }

    /// Output size: the native size, shrunk to fit the target while keeping the aspect ratio.
    fn update_output(&mut self) {
        let (nw, nh) = self.native;
        if nw == 0 || nh == 0 {
            return;
        }
        let scale = self
            .target
            .map_or(1.0, |(tw, th)| (f64::from(tw) / f64::from(nw)).min(f64::from(th) / f64::from(nh)).min(1.0));
        let out = (((f64::from(nw) * scale).round() as u32).max(1), ((f64::from(nh) * scale).round() as u32).max(1));
        if out != self.out || self.bitmap.is_none() {
            self.out = out;
            self.bitmap = unsafe {
                self.factory.CreateBitmap(out.0, out.1, &GUID_WICPixelFormat32bppBGRA, WICBitmapCacheOnDemand)
            }
            .ok();
            self.rescale = true;
        }
    }

    fn tick(&mut self) {
        if self.failed {
            return;
        }
        if !self.ready {
            if self.started.elapsed() > LOAD_TIMEOUT {
                self.failed = true;
                unsafe {
                    let _ = self.engine.Shutdown();
                }
                fail(&self.shared, &self.wake, "Le chargement du fichier prend trop de temps".into());
            }
            return;
        }
        self.settle_seek();
        let position = duration_of(unsafe { self.engine.GetCurrentTime() });
        {
            let mut state = self.shared.state();
            if state.pending_seek.is_none() && !state.status.ended {
                let duration = state.status.duration;
                state.status.position = if duration.is_zero() { position } else { position.min(duration) };
            }
        }
        if self.has_video {
            self.pump_frame();
        } else if self.want_play && self.last_wake.elapsed() >= AUDIO_POLL {
            self.last_wake = Instant::now();
            (self.wake)();
        }
    }

    /// A completion event that never arrived must not freeze the position forever.
    fn settle_seek(&mut self) {
        let pending = self.shared.state().pending_seek.is_some();
        if pending && self.applied_at.elapsed() > SEEK_SETTLE {
            self.finish_seek();
        }
    }

    fn pump_frame(&mut self) {
        let fresh = match unsafe { self.engine.OnVideoStreamTick() } {
            // `i64::MIN` is what the engine reports before its first frame.
            Ok(pts) if pts != self.last_pts && pts >= 0 => {
                self.last_pts = pts;
                true
            }
            _ => false,
        };
        if fresh || (self.rescale && self.last_pts >= 0) {
            let shown = self.transfer();
            // A fresh frame that could not be shown is retried once the output is ready.
            self.rescale = fresh && !shown;
        }
    }

    fn transfer(&mut self) -> bool {
        let Some(bitmap) = &self.bitmap else { return false };
        let (w, h) = self.out;
        let area = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
        if unsafe { self.engine.TransferVideoFrame(bitmap, None, &area, None) }.is_err() {
            return false;
        }
        self.pixels.resize(w as usize * h as usize * 4, 0);
        if unsafe { bitmap.CopyPixels(std::ptr::null(), w * 4, &mut self.pixels) }.is_err() {
            return false;
        }
        let pixels = self
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| Color32::from_rgb(p[2], p[1], p[0]))
            .collect();
        *self.shared.frame.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(ColorImage::new([w as usize, h as usize], pixels));
        self.last_wake = Instant::now();
        (self.wake)();
        true
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        unsafe {
            let _ = self.engine.Pause();
            let _ = self.engine.SetMuted(true);
            let _ = self.engine.Shutdown();
        }
    }
}

fn describe_io(path: &Path, e: &windows::core::Error) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    format!("Impossible d'ouvrir « {name} » (erreur {:#010X})", e.code().0 as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::fixture;
    use std::sync::atomic::AtomicUsize;

    /// Nothing may ever come out of the speakers while the suite runs.
    const SILENT: Volume = Volume { level: 0.0, muted: true };
    const WAIT: Duration = Duration::from_secs(15);

    fn open(path: &Path, autoplay: bool) -> (Player, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        });
        (Player::open(path, SILENT, autoplay, wake), wakes)
    }

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn ready(player: &Player) {
        until("the player to be ready", || {
            match player.status().phase {
                Phase::Failed(message) => panic!("failed: {message}"),
                phase => phase == Phase::Ready,
            }
        });
    }

    /// Newest frame once one arrives that satisfies `accept`.
    fn frame_where(player: &Player, accept: impl Fn(&ColorImage) -> bool) -> ColorImage {
        let mut found = None;
        until("a matching frame", || {
            found = player.take_frame().filter(|f| accept(f));
            found.is_some()
        });
        found.unwrap()
    }

    fn rgb(frame: &ColorImage, x: usize, y: usize) -> [u8; 3] {
        let c = frame.pixels[y * frame.size[0] + x];
        [c.r(), c.g(), c.b()]
    }

    fn near(actual: [u8; 3], expected: [u8; 3]) -> bool {
        (0..3).all(|i| actual[i].abs_diff(expected[i]) <= 60)
    }

    fn is_red(frame: &ColorImage) -> bool {
        near(rgb(frame, frame.size[0] / 2, frame.size[1] / 2), [255, 0, 0])
    }

    fn is_blue(frame: &ColorImage) -> bool {
        near(rgb(frame, frame.size[0] / 2, frame.size[1] / 2), [0, 0, 255])
    }

    #[test]
    fn plays_to_the_end_then_restarts() {
        let (player, wakes) = open(&fixture("h264_aac.mp4"), true);
        player.set_target_size((80, 60));
        ready(&player);
        let status = player.status();
        assert_eq!(status.size, Some((160, 90)));
        assert!((0.9..1.2).contains(&status.duration.as_secs_f32()), "{status:?}");

        let frame = frame_where(&player, |_| true);
        assert_eq!(frame.size, [80, 45], "scaled down, aspect kept");
        assert!(near(rgb(&frame, 10, 30), [255, 0, 0]) && near(rgb(&frame, 70, 30), [0, 0, 255]));
        assert!(frame.pixels.iter().all(|p| p.a() == 255));

        until("the end", || player.status().ended);
        let ended = player.status();
        assert!(!ended.playing && ended.position == ended.duration, "{ended:?}");
        assert!(wakes.load(Ordering::Relaxed) > 2);

        player.play();
        assert!(player.status().playing && !player.status().ended);
        until("the second end", || player.status().ended);
    }

    #[test]
    fn seeking_back_after_the_end_stays_paused_there() {
        let (player, _) = open(&fixture("steps.mp4"), true);
        ready(&player);
        until("the end", || player.status().ended);
        player.seek(Duration::from_millis(200));
        frame_where(&player, is_red);
        std::thread::sleep(Duration::from_millis(400));
        let status = player.status();
        assert!(!status.playing && !status.ended, "{status:?}");
        assert!(status.position < Duration::from_millis(300), "resumed by itself: {status:?}");
        player.play();
        until("the end again", || player.status().ended);
    }

    #[test]
    fn seeking_while_paused_shows_the_new_frame_and_keeps_the_position() {
        let (player, _) = open(&fixture("steps.mp4"), false);
        ready(&player);
        let first = frame_where(&player, |_| true);
        assert!(is_red(&first), "paused player still shows its first frame");
        assert!(!player.status().playing);

        player.seek(Duration::from_millis(800));
        assert_eq!(player.status().position, Duration::from_millis(800), "tracks the request at once");
        frame_where(&player, is_blue);
        player.seek(Duration::from_millis(100));
        frame_where(&player, is_red);

        // A burst ends on its last value, and the position never wanders back meanwhile.
        for ms in (0..40).map(|i| 50 + i * 20) {
            player.seek(Duration::from_millis(ms));
        }
        player.seek(Duration::from_millis(900));
        let until_settled = Instant::now() + Duration::from_millis(400);
        while Instant::now() < until_settled {
            let position = player.status().position;
            assert!(position >= Duration::from_millis(850), "{position:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        frame_where(&player, is_blue);
        assert!(!player.status().playing);
        player.seek(Duration::from_secs(60));
        assert_eq!(player.status().position, player.status().duration, "clamped");
    }

    #[test]
    fn target_size_rescales_even_while_paused() {
        let (player, _) = open(&fixture("h264_aac.mp4"), false);
        ready(&player);
        assert_eq!(frame_where(&player, |_| true).size, [160, 90], "native until a target is set");
        player.set_target_size((40, 40));
        assert_eq!(frame_where(&player, |f| f.size[0] == 40).size[0], 40);
        player.set_target_size((4000, 4000));
        assert_eq!(frame_where(&player, |f| f.size[0] != 40).size, [160, 90], "never above native");
        assert!(!player.status().playing);
    }

    #[test]
    fn names_with_accents_and_url_characters_play() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("été #1 100% clip.mp4");
        std::fs::copy(fixture("h264_aac.mp4"), &path).unwrap();
        let (player, _) = open(&path, false);
        ready(&player);
        assert!(frame_where(&player, |_| true).size[0] > 0);
    }

    #[test]
    fn audio_files_play_without_frames() {
        for name in ["tone.wav", "tone.mp3", "tone.ogg"] {
            let (player, _) = open(&fixture(name), true);
            ready(&player);
            let status = player.status();
            assert_eq!(status.size, None, "{name}");
            assert!(status.duration > Duration::from_millis(800), "{name}: {status:?}");
            until("the end of the audio", || player.status().ended);
            assert!(player.take_frame().is_none(), "{name}");
        }
    }

    #[test]
    fn toggle_pauses_and_resumes() {
        let (player, _) = open(&fixture("tone.wav"), true);
        ready(&player);
        player.toggle();
        assert!(!player.status().playing);
        player.set_volume(SILENT);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!player.status().ended);
        player.toggle();
        assert!(player.status().playing);
    }

    #[test]
    fn broken_files_fail_with_a_french_message() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.mp4");
        std::fs::write(&junk, b"definitely not a movie, just text pretending").unwrap();
        let cut = dir.path().join("cut.mp4");
        let bytes = std::fs::read(fixture("h264_aac.mp4")).unwrap();
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        for path in [dir.path().join("missing.mp4"), junk, cut] {
            let (player, _) = open(&path, true);
            let mut message = None;
            until("a failure", || match player.status().phase {
                Phase::Failed(m) => {
                    message = Some(m);
                    true
                }
                Phase::Ready => panic!("{} should not load", path.display()),
                Phase::Loading => false,
            });
            let message = message.unwrap();
            assert!(!message.is_empty() && !player.status().playing, "{message}");
            player.play();
            player.seek(Duration::from_secs(1));
            player.set_target_size((10, 10));
            assert!(matches!(player.status().phase, Phase::Failed(_)));
        }
    }

    #[test]
    fn unsupported_codec_fails_or_plays() {
        let (player, _) = open(&fixture("prores.mov"), false);
        until("an outcome", || player.status().phase != Phase::Loading);
        if let Phase::Failed(message) = player.status().phase {
            assert!(message.contains("ProRes"), "{message}");
        }
    }

    #[test]
    fn the_file_stays_writable_while_it_plays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("render.mp4");
        std::fs::copy(fixture("h264_aac.mp4"), &path).unwrap();
        let (player, _) = open(&path, false);
        ready(&player);
        frame_where(&player, |_| true);
        std::fs::write(&path, b"overwritten by the next render").unwrap();
        let moved = dir.path().join("old.mp4");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::remove_file(&moved).unwrap();
        assert!(player.status().phase == Phase::Ready);
    }

    #[test]
    fn dropping_ends_the_thread_at_any_stage() {
        let (loading, _) = open(&fixture("h264_aac.mp4"), true);
        let (playing, _) = open(&fixture("h264_aac.mp4"), true);
        let (failed, _) = open(Path::new("missing.mp4"), true);
        ready(&playing);
        until("a failure", || matches!(failed.status().phase, Phase::Failed(_)));
        let flags: Vec<_> = [&loading, &playing, &failed].iter().map(|p| p.shared()).collect();
        let started = Instant::now();
        drop((loading, playing, failed));
        assert!(started.elapsed() < Duration::from_millis(100), "drop must not block");
        for shared in flags {
            until("the thread to exit", || shared.exited.load(Ordering::Acquire));
        }
    }
}
