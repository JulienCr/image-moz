//! Audio and video playback, as the UI sees it.
//!
//! Each [`Player`] runs one thread of the backend of the OS; the UI side only reads shared state
//! and queues commands, so it never blocks. What both backends do the same is here too.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use eframe::egui::ColorImage;

use super::backend;
use crate::formats::DecodeError;

const VIDEO_POLL: Duration = Duration::from_millis(4);
pub(super) const AUDIO_POLL: Duration = Duration::from_millis(40);
const IDLE_POLL: Duration = Duration::from_millis(250);
const RETRY_POLL: Duration = Duration::from_millis(20);
pub(super) const LOAD_TIMEOUT: Duration = Duration::from_secs(20);
pub(super) const LOAD_TIMEOUT_MESSAGE: &str = "Le chargement du fichier prend trop de temps";

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Volume {
    /// 0.0 to 1.0.
    pub level: f32,
    pub muted: bool,
}

/// Why nothing is shown or played. The message is user-facing, in French.
#[derive(Clone, PartialEq, Debug)]
pub enum Failure {
    /// The file could not be read.
    Unreadable(String),
    /// Not the file's fault: what would read it is missing, and the message says what.
    Unavailable(String),
}

impl Failure {
    pub fn message(&self) -> &str {
        match self {
            Self::Unreadable(message) | Self::Unavailable(message) => message,
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::Unreadable(message)
    }
}

impl From<DecodeError> for Failure {
    fn from(error: DecodeError) -> Self {
        match error {
            DecodeError::Unavailable(message) => Self::Unavailable(message),
            other => Self::Unreadable(other.to_string()),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Phase {
    Loading,
    /// Still being written: its conversion waits for the end.
    #[allow(dead_code, reason = "only macOS converts")]
    AwaitingSource,
    /// Being made into a file the player reads: percent done, 99 at most.
    #[allow(dead_code, reason = "only macOS converts")]
    Converting(u8),
    Ready,
    Failed(Failure),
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

pub(super) struct State {
    pub(super) status: Status,
    /// Newest seek not yet reached by the engine, and its sequence number.
    pub(super) pending_seek: Option<Duration>,
    pub(super) seek_seq: u64,
}

pub(super) struct Shared {
    state: Mutex<State>,
    pub(super) frame: Mutex<Option<ColorImage>>,
    /// The player was dropped; said at once, while [`Msg::Close`] waits for its turn.
    pub(super) closed: AtomicBool,
}

impl Shared {
    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn put_frame(&self, frame: ColorImage) {
        *self.frame.lock().unwrap_or_else(|e| e.into_inner()) = Some(frame);
    }

    /// Where the engine is, unless a seek or the end says otherwise.
    pub(super) fn follow_position(&self, position: Duration) {
        let mut state = self.state();
        if state.pending_seek.is_none() && !state.status.ended {
            let duration = state.status.duration;
            state.status.position = if duration.is_zero() { position } else { position.min(duration) };
        }
    }
}

pub(super) enum Msg {
    Play,
    Pause,
    Seek(Duration),
    Volume(Volume),
    Target((u32, u32)),
    #[allow(dead_code, reason = "only the Windows engine queues events, AVPlayer's blocks set flags")]
    Event(backend::Event),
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
            closed: AtomicBool::new(false),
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
        let spawned = std::thread::Builder::new().name("media-player".into()).spawn(move || backend::run(job));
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
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let _ = self.tx.send(Msg::Close);
    }
}

pub(super) fn fail(shared: &Shared, wake: &Arc<dyn Fn() + Send + Sync>, message: String) {
    fail_with(shared, wake, Failure::Unreadable(message));
}

pub(super) fn fail_with(shared: &Shared, wake: &Arc<dyn Fn() + Send + Sync>, failure: Failure) {
    let mut state = shared.state();
    state.status.phase = Phase::Failed(failure);
    state.status.playing = false;
    drop(state);
    wake();
}

pub(super) struct Job {
    pub(super) path: PathBuf,
    pub(super) volume: Volume,
    pub(super) autoplay: bool,
    pub(super) shared: Arc<Shared>,
    pub(super) wake: Arc<dyn Fn() + Send + Sync>,
    #[allow(dead_code, reason = "only the Windows engine queues events, AVPlayer's blocks set flags")]
    pub(super) tx: Sender<Msg>,
    pub(super) rx: Receiver<Msg>,
}

/// What the thread of a backend does; [`run`] drives it.
pub(super) trait Engine: Sized {
    fn poll_interval(&self) -> Duration;
    fn play(&mut self);
    fn pause(&mut self);
    fn wants_play(&self) -> bool;
    fn seek(&mut self, to: Duration);
    fn set_volume(&mut self, volume: Volume);
    fn set_target(&mut self, size: (u32, u32));
    fn on_event(&mut self, event: backend::Event);
    /// Called after each batch of commands, and every [`Engine::poll_interval`] without one.
    fn tick(&mut self);

    /// Wraps one turn of the loop.
    fn turn(&mut self, work: impl FnOnce(&mut Self)) {
        work(self);
    }
}

/// The body of the player thread: `start` opens the file, then commands are served until
/// the player is dropped. A failure or a panic ends in [`Phase::Failed`].
pub(super) fn run<E: Engine>(job: Job, start: impl FnOnce(&Job) -> Result<E, String>) {
    let (shared, wake) = (job.shared.clone(), job.wake.clone());
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match start(&job) {
        Ok(engine) => serve(engine, &job.rx),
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

fn serve(mut engine: impl Engine, rx: &Receiver<Msg>) {
    loop {
        let batch = match rx.recv_timeout(engine.poll_interval()) {
            Ok(first) => std::iter::once(first).chain(rx.try_iter()).collect(),
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if batch.iter().any(|m| matches!(m, Msg::Close)) {
            break;
        }
        engine.turn(|engine| {
            apply(engine, batch);
            engine.tick();
        });
    }
}

/// Applies a batch of commands in order; a burst of seeks collapses to the newest.
fn apply(engine: &mut impl Engine, batch: Vec<Msg>) {
    let (mut seek, mut target) = (None, None);
    for msg in batch {
        match msg {
            Msg::Seek(to) => seek = Some(to),
            Msg::Target(size) => target = Some(size),
            Msg::Volume(volume) => engine.set_volume(volume),
            other => {
                if let Some(to) = seek.take() {
                    engine.seek(to);
                }
                match other {
                    Msg::Play => engine.play(),
                    Msg::Pause => engine.pause(),
                    Msg::Event(event) => engine.on_event(event),
                    _ => {}
                }
            }
        }
    }
    if let Some(to) = seek {
        engine.seek(to);
    }
    if let Some(size) = target {
        engine.set_target(size);
    }
}

/// How long the thread may sleep; `busy` while something it waits for has not happened.
pub(super) fn poll_interval(failed: bool, busy: bool, want_play: bool, has_video: bool) -> Duration {
    if failed {
        IDLE_POLL
    } else if busy {
        RETRY_POLL
    } else if want_play && has_video {
        VIDEO_POLL
    } else if want_play {
        AUDIO_POLL
    } else {
        IDLE_POLL
    }
}

/// The engine reached the end of the media.
pub(super) fn reach_end(engine: &mut impl Engine, shared: &Shared, wake: &Arc<dyn Fn() + Send + Sync>) {
    // A seek requested just before the end wins: playback goes on from there.
    if shared.state().pending_seek.is_some() {
        if engine.wants_play() {
            engine.play();
        }
        return;
    }
    // Otherwise the engine would resume by itself on the next seek.
    engine.pause();
    {
        let mut state = shared.state();
        state.status.playing = false;
        state.status.ended = true;
        state.status.position = state.status.duration;
    }
    wake();
}

/// Output size: the native size, shrunk to fit the target while keeping the aspect ratio.
pub(super) fn output_size((nw, nh): (u32, u32), target: Option<(u32, u32)>) -> (u32, u32) {
    let scale = target
        .map_or(1.0, |(tw, th)| (f64::from(tw) / f64::from(nw)).min(f64::from(th) / f64::from(nh)).min(1.0));
    (((f64::from(nw) * scale).round() as u32).max(1), ((f64::from(nh) * scale).round() as u32).max(1))
}
