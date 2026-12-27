//! The player thread on macOS: it owns the [`AvPlayer`] and follows the rules of the Windows engine.

use std::fs::File;
use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;

use super::av_player::{AvPlayer, Opening};
use super::reader::UNREADABLE;
use crate::media::player::{
    self, AUDIO_POLL, Engine, Job, LOAD_TIMEOUT, LOAD_TIMEOUT_MESSAGE, Phase, Shared, Volume, fail,
};

/// How long frames are still polled fast once a seek completed, for a picture that comes late.
const LATE_FRAME: Duration = Duration::from_millis(250);

/// Nothing is queued: the player's blocks set flags that the thread reads.
pub(in crate::media) enum Event {}

pub(in crate::media) fn run(job: Job) {
    player::run(job, Worker::start);
}

struct Worker {
    /// `None` once playback has failed, which releases the file and the audio output.
    player: Option<AvPlayer>,
    shared: Arc<Shared>,
    wake: Arc<dyn Fn() + Send + Sync>,
    started: Instant,
    want_play: bool,
    ready: bool,
    has_video: bool,
    native: (u32, u32),
    target: Option<(u32, u32)>,
    out: (u32, u32),
    deferred_seek: Option<Duration>,
    /// The frame on screen must be produced again: the first one, a new size or a completed seek.
    redraw: bool,
    sought_at: Option<Instant>,
    last_wake: Instant,
}

impl Worker {
    fn start(job: &Job) -> Result<Self, String> {
        // AVFoundation says the same of a missing file and of an unknown format.
        if File::open(&job.path).is_err() {
            let name = job.path.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!("Impossible d'ouvrir « {name} »"));
        }
        Ok(Self {
            player: Some(autoreleasepool(|_| AvPlayer::open(&job.path, job.volume))),
            shared: job.shared.clone(),
            wake: job.wake.clone(),
            started: Instant::now(),
            want_play: job.autoplay,
            ready: false,
            has_video: false,
            native: (0, 0),
            target: None,
            out: (0, 0),
            deferred_seek: None,
            redraw: false,
            sought_at: None,
            last_wake: Instant::now(),
        })
    }

    fn fail_playback(&mut self, message: &str) {
        self.player = None;
        fail(&self.shared, &self.wake, message.into());
    }

    fn become_ready(&mut self, duration: Duration, size: Option<(u32, u32)>) {
        self.ready = true;
        self.has_video = size.is_some();
        if let Some(size) = size {
            self.native = size;
            self.update_output();
        }
        {
            let mut state = self.shared.state();
            state.status.duration = duration;
            state.status.size = size;
            state.status.phase = Phase::Ready;
        }
        if let Some(to) = self.deferred_seek.take() {
            self.seek(to);
        }
        if self.want_play {
            self.play();
        }
        (self.wake)();
    }

    fn update_output(&mut self) {
        if !self.has_video {
            return;
        }
        let out = player::output_size(self.native, self.target);
        if out != self.out {
            self.out = out;
            self.redraw = true;
        }
    }

    /// The position follows the request until the newest seek has completed.
    fn finish_seek(&mut self) {
        let Some(player) = &self.player else { return };
        let completed = player.completed_seek();
        {
            let mut state = self.shared.state();
            if state.pending_seek.is_none() || completed < state.seek_seq {
                return;
            }
            state.pending_seek = None;
        }
        self.redraw = self.has_video;
        self.sought_at = Some(Instant::now());
        (self.wake)();
    }

    fn pump_frame(&mut self) {
        let Some(player) = &mut self.player else { return };
        if let Some(frame) = player.frame(self.out, self.redraw) {
            self.redraw = false;
            self.shared.put_frame(frame);
            self.last_wake = Instant::now();
            (self.wake)();
        }
    }
}

impl Engine for Worker {
    fn turn(&mut self, work: impl FnOnce(&mut Self)) {
        autoreleasepool(|_| work(self));
    }

    fn poll_interval(&self) -> Duration {
        let settling = self.sought_at.is_some_and(|at| at.elapsed() < LATE_FRAME);
        let busy = !self.ready || self.redraw || settling || self.shared.state().pending_seek.is_some();
        player::poll_interval(self.player.is_none(), busy, self.want_play, self.has_video)
    }

    fn play(&mut self) {
        self.want_play = true;
        if let Some(player) = self.player.as_ref().filter(|_| self.ready) {
            player.play();
        }
    }

    fn pause(&mut self) {
        self.want_play = false;
        if let Some(player) = self.player.as_ref().filter(|_| self.ready) {
            player.pause();
        }
    }

    fn wants_play(&self) -> bool {
        self.want_play
    }

    fn seek(&mut self, to: Duration) {
        let Some(player) = self.player.as_ref().filter(|_| self.ready) else {
            self.deferred_seek = Some(to);
            return;
        };
        let (duration, seq) = {
            let state = self.shared.state();
            // A newer request, whose message is still on its way, must not be seen as done.
            let seq = if state.pending_seek == Some(to) { state.seek_seq } else { 0 };
            (state.status.duration, seq)
        };
        player.seek(if duration.is_zero() { to } else { to.min(duration) }, seq);
    }

    fn set_volume(&mut self, volume: Volume) {
        if let Some(player) = &self.player {
            player.set_volume(volume);
        }
    }

    fn set_target(&mut self, size: (u32, u32)) {
        self.target = Some(size);
        self.update_output();
    }

    fn on_event(&mut self, event: Event) {
        match event {}
    }

    fn tick(&mut self) {
        let Some(player) = &mut self.player else { return };
        match player.poll_opening() {
            Opening::Refused => return self.fail_playback(UNREADABLE),
            Opening::Waiting if !self.ready && self.started.elapsed() > LOAD_TIMEOUT => {
                return self.fail_playback(LOAD_TIMEOUT_MESSAGE);
            }
            Opening::Ready { duration, size } if !self.ready => self.become_ready(duration, size),
            Opening::Waiting | Opening::Ready { .. } => {}
        }
        if !self.ready {
            return;
        }
        // Before the seek is found completed: an end reached just before it must see it pending.
        if self.player.as_ref().is_some_and(AvPlayer::take_ended) {
            player::reach_end(self, &self.shared.clone(), &self.wake.clone());
        }
        self.finish_seek();
        if let Some(player) = &self.player {
            self.shared.follow_position(player.position());
        }
        if self.has_video {
            self.pump_frame();
        } else if self.want_play && self.last_wake.elapsed() >= AUDIO_POLL {
            self.last_wake = Instant::now();
            (self.wake)();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        autoreleasepool(|_| self.player = None);
    }
}
