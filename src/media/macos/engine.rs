//! The player thread on macOS: it owns the [`AvPlayer`] and follows the rules of the Windows engine.
//! What macOS does not read is converted by FFmpeg first, here too: the interface never waits.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;

use super::av_player::{AvPlayer, Opening};
use super::converted::Converted;
use super::ffmpeg::{self, Conversion, Progress};
use super::reader::unreadable;
use super::settle::{self, Wait, stamp};
use super::{needs_ffmpeg, refusal};
use crate::media::player::{
    self, AUDIO_POLL, Engine, Failure, Job, LOAD_TIMEOUT, LOAD_TIMEOUT_MESSAGE, Phase, Shared, Volume,
    fail_with,
};

/// How long a picture is polled fast after it was asked for or a seek completed. It may never come.
const LATE_FRAME: Duration = Duration::from_millis(250);
const CONVERSION_POLL: Duration = Duration::from_millis(100);

/// Nothing is queued: the player's blocks set flags that the thread reads.
pub(in crate::media) enum Event {}

pub(in crate::media) fn run(job: Job) {
    player::run(job, Worker::start);
}

/// `None` when the folder cannot be made: what macOS reads still plays.
fn cache() -> Option<Converted> {
    let opened = Converted::open(Converted::default_dir());
    opened.inspect_err(|e| log::warn!("no folder for converted files: {e}")).ok()
}

enum Stage {
    /// `AVPlayer` on the file or on its conversion, loading or ready.
    Open(AvPlayer),
    /// To be converted once the file is left alone.
    Waiting(Wait),
    Converting(Conversion),
    /// Failed or dropped: the file, the audio output and FFmpeg are released.
    Closed,
}

struct Worker {
    source: PathBuf,
    stage: Stage,
    shared: Arc<Shared>,
    wake: Arc<dyn Fn() + Send + Sync>,
    /// When `AVPlayer` was given the file it has now.
    opened: Instant,
    volume: Volume,
    want_play: bool,
    ready: bool,
    /// A conversion was started: there is never a second one for one opening.
    converted: bool,
    has_video: bool,
    native: (u32, u32),
    target: Option<(u32, u32)>,
    out: (u32, u32),
    deferred_seek: Option<Duration>,
    /// The frame on screen must be produced again: the first one, a new size or a completed seek.
    redraw: bool,
    /// When a picture was last expected.
    expected_at: Option<Instant>,
    last_wake: Instant,
}

impl Worker {
    fn start(job: &Job) -> Result<Self, String> {
        // AVFoundation says the same of a missing file and of an unknown format.
        if File::open(&job.path).is_err() {
            let name = job.path.file_name().unwrap_or_default().to_string_lossy();
            return Err(format!("Impossible d'ouvrir « {name} »"));
        }
        let mut this = Self {
            source: job.path.clone(),
            stage: Stage::Closed,
            shared: job.shared.clone(),
            wake: job.wake.clone(),
            opened: Instant::now(),
            volume: job.volume,
            want_play: job.autoplay,
            ready: false,
            converted: false,
            has_video: false,
            native: (0, 0),
            target: None,
            out: (0, 0),
            deferred_seek: None,
            redraw: false,
            expected_at: None,
            last_wake: Instant::now(),
        };
        match cache().and_then(|cache| cache.get(&job.path)) {
            Some(made) => this.open(&made),
            None if needs_ffmpeg(&job.path) => this.convert_later(),
            None => this.open(&job.path),
        }
        Ok(this)
    }

    fn player(&self) -> Option<&AvPlayer> {
        match &self.stage {
            Stage::Open(player) => Some(player),
            _ => None,
        }
    }

    fn open(&mut self, path: &Path) {
        self.opened = Instant::now();
        self.stage = Stage::Open(autoreleasepool(|_| AvPlayer::open(path, self.volume)));
    }

    /// Converts the file once it is left alone; without FFmpeg, says so at once.
    fn convert_later(&mut self) {
        if ffmpeg::find().is_none() {
            return self.fail_playback(refusal(&self.source).into());
        }
        let wait = settle::memory().wait(&self.source, stamp(&self.source), Instant::now());
        self.stage = Stage::Waiting(wait);
        self.await_quiet();
    }

    fn await_quiet(&mut self) {
        let Stage::Waiting(wait) = &mut self.stage else { return };
        let now = Instant::now();
        if settle::memory().is_over(&self.source, wait, stamp(&self.source), now) {
            self.convert();
        } else if wait.is_worth_telling(now) {
            self.report(Phase::AwaitingSource);
        }
    }

    /// Blocks while FFmpeg's `ffprobe` reads the file.
    fn convert(&mut self) {
        self.report(Phase::Loading);
        let Some(tools) = ffmpeg::find() else {
            return self.fail_playback(refusal(&self.source).into());
        };
        let Some(cache) = cache() else {
            return self.fail_playback(ffmpeg::conversion_failed().into());
        };
        // Probed once ahead: a player dropped while a slow disk answers starts no FFmpeg.
        if let Err(e) = ffmpeg::probe(&tools, &self.source) {
            return self.fail_playback(e.into());
        }
        if self.shared.closed.load(Ordering::Acquire) {
            self.stage = Stage::Closed;
            return;
        }
        match Conversion::start(&tools, &self.source, &cache) {
            Ok(conversion) => {
                self.converted = true;
                self.stage = Stage::Converting(conversion);
                self.report(Phase::Converting(0));
            }
            Err(e) => self.fail_playback(e.into()),
        }
    }

    fn report(&mut self, phase: Phase) {
        {
            let mut state = self.shared.state();
            if state.status.phase == phase {
                return;
            }
            state.status.phase = phase;
        }
        (self.wake)();
    }

    fn fail_playback(&mut self, failure: Failure) {
        self.stage = Stage::Closed;
        fail_with(&self.shared, &self.wake, failure);
    }

    /// A ready item without a picture may still have one that only FFmpeg decodes, VP9 in MP4 say.
    fn hides_a_picture(&self) -> bool {
        !self.converted && self.player().is_some_and(AvPlayer::has_video_track) && ffmpeg::find().is_some()
    }

    /// Follows `AVPlayer`: its loading, then playback.
    fn follow(&mut self) {
        let Stage::Open(player) = &mut self.stage else { return };
        match player.poll_opening() {
            // A failure in the middle of playback is the user's to know, not a reason to convert.
            Opening::Refused if self.ready || self.converted => {
                return self.fail_playback(unreadable().into());
            }
            Opening::Refused => return self.convert_later(),
            Opening::Waiting if !self.ready && self.opened.elapsed() > LOAD_TIMEOUT => {
                return self.fail_playback(Failure::Unreadable(LOAD_TIMEOUT_MESSAGE.into()));
            }
            Opening::Ready { duration, size } if !self.ready => {
                if size.is_none() && self.hides_a_picture() {
                    return self.convert_later();
                }
                self.become_ready(duration, size);
            }
            Opening::Waiting | Opening::Ready { .. } => {}
        }
        if !self.ready {
            return;
        }
        // Completion read before the end: an end reported before it must find the seek pending.
        let Some(completed) = self.player().map(AvPlayer::completed_seek) else { return };
        if self.player().is_some_and(AvPlayer::take_ended) {
            player::reach_end(self, &self.shared.clone(), &self.wake.clone());
        }
        self.finish_seek(completed);
        if let Some(player) = self.player() {
            self.shared.follow_position(player.position());
        }
        if self.has_video {
            self.pump_frame();
        } else if self.want_play && self.last_wake.elapsed() >= AUDIO_POLL {
            self.last_wake = Instant::now();
            (self.wake)();
        }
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
            self.expect_frame();
        }
    }

    fn expect_frame(&mut self) {
        self.redraw = self.has_video;
        self.expected_at = Some(Instant::now());
    }

    /// The position follows the request until the newest seek has completed.
    fn finish_seek(&mut self, completed: u64) {
        {
            let mut state = self.shared.state();
            if state.pending_seek.is_none() || completed < state.seek_seq {
                return;
            }
            state.pending_seek = None;
        }
        self.expect_frame();
        (self.wake)();
    }

    fn pump_frame(&mut self) {
        let Stage::Open(player) = &mut self.stage else { return };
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
        if matches!(self.stage, Stage::Waiting(_) | Stage::Converting(_)) {
            return CONVERSION_POLL;
        }
        let expecting = self.expected_at.is_some_and(|at| at.elapsed() < LATE_FRAME);
        let busy = !self.ready || expecting || self.shared.state().pending_seek.is_some();
        player::poll_interval(matches!(self.stage, Stage::Closed), busy, self.want_play, self.has_video)
    }

    fn play(&mut self) {
        self.want_play = true;
        if let Some(player) = self.player().filter(|_| self.ready) {
            player.play();
        }
    }

    fn pause(&mut self) {
        self.want_play = false;
        if let Some(player) = self.player().filter(|_| self.ready) {
            player.pause();
        }
    }

    fn wants_play(&self) -> bool {
        self.want_play
    }

    fn seek(&mut self, to: Duration) {
        let Some(player) = self.player().filter(|_| self.ready) else {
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
        self.volume = volume;
        if let Some(player) = self.player() {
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
        match &mut self.stage {
            Stage::Open(_) => self.follow(),
            Stage::Waiting(_) => self.await_quiet(),
            Stage::Converting(conversion) => match conversion.poll() {
                Progress::Running(percent) => self.report(Phase::Converting(percent)),
                Progress::Done(made) => self.open(&made),
                Progress::Failed(e) => self.fail_playback(e.into()),
            },
            Stage::Closed => {}
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        autoreleasepool(|_| self.stage = Stage::Closed);
    }
}
