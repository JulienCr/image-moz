//! Audio and video playback on the Media Foundation media engine, in frame-server mode.
//!
//! Each [`Player`] runs one thread that owns every COM object; the UI side only reads shared
//! state and queues commands, so it never blocks.

use std::path::{Path, PathBuf};
use std::sync::Arc;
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
use crate::media::player::{Job, Msg, Phase, Shared, Volume, fail};

const VIDEO_POLL: Duration = Duration::from_millis(4);
const AUDIO_POLL: Duration = Duration::from_millis(40);
const IDLE_POLL: Duration = Duration::from_millis(250);
const RETRY_POLL: Duration = Duration::from_millis(20);
const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// A seek whose completion event never came is considered done after this long.
const SEEK_SETTLE: Duration = Duration::from_millis(250);

/// A media engine event: its code and two parameters.
pub(in crate::media) type Event = (u32, usize, u32);

#[implement(IMFMediaEngineNotify)]
struct Notify(Sender<Msg>);

impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> windows::core::Result<()> {
        let _ = self.0.send(Msg::Event((event, param1, param2)));
        Ok(())
    }
}

pub(in crate::media) fn run(job: Job) {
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
                        Msg::Event((event, p1, p2)) => self.on_event(event, p1, p2),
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
