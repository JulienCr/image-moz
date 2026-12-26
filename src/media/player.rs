//! Audio and video playback, as the UI sees it.
//!
//! Each [`Player`] runs one thread of the backend of the OS; the UI side only reads shared state
//! and queues commands, so it never blocks.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use eframe::egui::ColorImage;

use super::backend;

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

pub(super) struct State {
    pub(super) status: Status,
    /// Newest seek not yet reached by the engine, and its sequence number.
    pub(super) pending_seek: Option<Duration>,
    pub(super) seek_seq: u64,
}

pub(super) struct Shared {
    state: Mutex<State>,
    pub(super) frame: Mutex<Option<ColorImage>>,
    pub(super) exited: AtomicBool,
}

impl Shared {
    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) enum Msg {
    Play,
    Pause,
    Seek(Duration),
    Volume(Volume),
    Target((u32, u32)),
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

    #[cfg(test)]
    pub(super) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Close);
    }
}

pub(super) fn fail(shared: &Shared, wake: &Arc<dyn Fn() + Send + Sync>, message: String) {
    let mut state = shared.state();
    state.status.phase = Phase::Failed(message);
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
    pub(super) tx: Sender<Msg>,
    pub(super) rx: Receiver<Msg>,
}
