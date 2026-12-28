//! The user's own FFmpeg, for what macOS does not read.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Cursor, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use image::{ImageFormat, ImageReader, Limits as ImageLimits, RgbaImage};
use serde::Deserialize;

use super::converted::{Converted, mark_read};
use super::reader::unreadable;
use crate::formats::{DecodeError, MAX_PIXELS};
use crate::media::player::{LOAD_TIMEOUT, LOAD_TIMEOUT_MESSAGE};

const FOLDERS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// For an answer expected at once: a probe or one picture.
const QUICK: Limits = Limits { stall: LOAD_TIMEOUT, total: LOAD_TIMEOUT };
/// A whole sound: an hour of AAC decodes in 2 s on an M3, so 120 s leaves room for slow disks.
const LONG: Limits = Limits { stall: LOAD_TIMEOUT, total: Duration::from_secs(120) };

/// A conversion has no total limit. This long without moving, it is stuck: far above a disk spinning
/// up, a share pausing, or the silent last pass of `+faststart` over gigabytes.
const CONVERSION_STALL: Duration = Duration::from_secs(120);
/// For the hardware encoder's first picture, which takes a second or two. Past it, the software
/// encoder takes over: pictures out prove that the hardware one works.
const FIRST_FRAME: Duration = Duration::from_secs(10);
/// What an encoder is given to end after `SIGTERM`, before `SIGKILL`: 4K takes 0.5 s on an M3.
const GRACE: Duration = Duration::from_secs(1);
/// How long a killed child is waited for: one stuck in the kernel outlives `SIGKILL`.
const REAP: Duration = Duration::from_secs(2);
const CONVERSION_FAILED: &str = "Conversion impossible par FFmpeg";
/// What macOS reads, copied as is.
const KEPT_VIDEO: [&str; 2] = ["h264", "hevc"];
const KEPT_AUDIO: [&str; 2] = ["aac", "mp3"];

/// The FFmpeg and ffprobe processes of the app.
static RUNNING: Registry = Registry::new();
static PARTIALS: AtomicU64 = AtomicU64::new(0);

/// How long a run may stay silent, and last.
#[derive(Clone, Copy)]
struct Limits {
    stall: Duration,
    total: Duration,
}

pub struct Tools {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

pub struct Probe {
    pub duration: Option<Duration>,
    pub video: Option<Video>,
    pub audio: Option<String>,
}

pub struct Video {
    pub codec: String,
    /// As displayed: pixel shape and rotation applied.
    pub size: (u32, u32),
}

/// Looked up at every call, so that installing FFmpeg needs no restart.
pub fn find() -> Option<Tools> {
    find_from(std::env::var_os("IMAGE_MOZ_FFMPEG_DIR"), std::env::var_os("PATH"), &FOLDERS)
}

/// [`find`] without the environment: `only`, when set, replaces the `usual` folders and `path`.
fn find_from(only: Option<OsString>, path: Option<OsString>, usual: &[&str]) -> Option<Tools> {
    if let Some(folder) = only.filter(|d| !d.is_empty()) {
        return find_in(&[PathBuf::from(folder)]);
    }
    let path = path.unwrap_or_default();
    let mut folders: Vec<PathBuf> = usual.iter().map(PathBuf::from).collect();
    // A relative entry would run whatever sits in the current folder.
    folders.extend(std::env::split_paths(&path).filter(|p| p.is_absolute()));
    find_in(&folders)
}

/// The first folder holding both tools.
fn find_in(folders: &[PathBuf]) -> Option<Tools> {
    let runs = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    folders.iter().find_map(|folder| {
        let tools = Tools { ffmpeg: folder.join("ffmpeg"), ffprobe: folder.join("ffprobe") };
        (runs(&tools.ffmpeg) && runs(&tools.ffprobe)).then_some(tools)
    })
}

#[derive(Deserialize)]
struct RawProbe {
    #[serde(default)]
    streams: Vec<RawStream>,
    format: Option<RawFormat>,
}

#[derive(Deserialize)]
struct RawFormat {
    duration: Option<String>,
}

#[derive(Deserialize)]
struct RawStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    sample_aspect_ratio: Option<String>,
    #[serde(default)]
    disposition: RawDisposition,
    #[serde(default)]
    side_data_list: Vec<RawSideData>,
}

#[derive(Deserialize, Default)]
struct RawDisposition {
    #[serde(default)]
    attached_pic: u8,
    #[serde(default)]
    timed_thumbnails: u8,
}

#[derive(Deserialize)]
struct RawSideData {
    rotation: Option<f64>,
}

impl RawStream {
    fn is(&self, kind: &str) -> bool {
        self.codec_type.as_deref() == Some(kind)
    }

    /// The stream `0:V:0` picks: a cover or a thumbnail is not a video.
    fn is_picture(&self) -> bool {
        self.is("video") && self.disposition.attached_pic == 0 && self.disposition.timed_thumbnails == 0
    }

    /// The same size [`frame`] gives: wide or tall pixels stretched, then the rotation.
    fn displayed_size(&self) -> Option<(u32, u32)> {
        let (mut width, mut height) = (f64::from(self.width?), f64::from(self.height?));
        let ratio = self.sample_aspect_ratio.as_deref().and_then(|r| r.split_once(':'));
        if let Some((num, den)) = ratio
            && let (Ok(num), Ok(den)) = (num.parse::<f64>(), den.parse::<f64>())
            && num > 0.0
            && den > 0.0
        {
            let sar = num / den;
            width *= sar.max(1.0);
            height /= sar.min(1.0);
        }
        let turned = self.side_data_list.iter().filter_map(|d| d.rotation).any(|r| (r.abs() % 180.0 - 90.0).abs() < 1.0);
        // `round` here and in the filter of `frame`: `scale` would truncate.
        let (width, height) = (width.round() as u32, height.round() as u32);
        let size = if turned { (height, width) } else { (width, height) };
        (size.0 > 0 && size.1 > 0).then_some(size)
    }
}

fn parse_probe(json: &[u8]) -> Result<Probe, DecodeError> {
    let raw: RawProbe = serde_json::from_slice(json).map_err(|_| unreadable())?;
    let video = match raw.streams.iter().find(|s| s.is_picture()) {
        Some(stream) => Some(Video {
            codec: stream.codec_name.clone().unwrap_or_default(),
            size: stream.displayed_size().ok_or_else(unreadable)?,
        }),
        None => None,
    };
    let audio = raw.streams.iter().find(|s| s.is("audio")).map(|s| s.codec_name.clone().unwrap_or_default());
    if video.is_none() && audio.is_none() {
        return Err(unreadable());
    }
    let seconds = raw.format.and_then(|f| f.duration).and_then(|d| d.parse::<f64>().ok());
    let duration = seconds.and_then(|s| Duration::try_from_secs_f64(s).ok()).filter(|d| !d.is_zero());
    Ok(Probe { duration, video, audio })
}

/// `path` as FFmpeg's `file:` protocol, so that no name reads as an option or another protocol.
fn input(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path);
    url
}

/// What reads `path`, and nothing a file could point FFmpeg to over the network.
fn input_args(before: &[&OsStr], path: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-v", "error", "-protocol_whitelist", "file,crypto,data"].map(Into::into).into();
    args.extend(before.iter().map(|&a| a.to_owned()));
    args.extend(["-i".into(), input(path)]);
    args
}

/// A run of `tool` reading `path`.
fn command(tool: &Path, before: &[&OsStr], path: &Path) -> Command {
    let mut command = Command::new(tool);
    command.args(input_args(before, path));
    command
}

pub fn probe(tools: &Tools, path: &Path) -> Result<Probe, DecodeError> {
    let mut command = command(&tools.ffprobe, &[], path);
    command.args(["-of", "json", "-show_format", "-show_streams"]);
    let (json, done) = collect(&mut command, 16 << 20)?;
    if !done {
        return Err(unreadable());
    }
    parse_probe(&json)
}

/// The picture at `at`, or the first one when there is none there.
pub fn frame(tools: &Tools, path: &Path, at: Duration) -> Result<RgbaImage, DecodeError> {
    let mut picture = picture_at(tools, path, at)?;
    if picture.is_none() && !at.is_zero() {
        picture = picture_at(tools, path, Duration::ZERO)?;
    }
    picture.ok_or_else(unreadable)
}

/// `None` when FFmpeg gave no picture.
fn picture_at(tools: &Tools, path: &Path, at: Duration) -> Result<Option<RgbaImage>, DecodeError> {
    let seek = format!("{:.6}", at.as_secs_f64());
    let before = [OsStr::new("-nostdin"), OsStr::new("-ss"), OsStr::new(&seek)];
    let mut command = command(&tools.ffmpeg, &before, path);
    command.args(["-map", "0:V:0", "-frames:v", "1", "-vf"]);
    // Square pixels, as macOS shows them: the wider side of a pixel is stretched.
    command.arg(r"scale=w=round(iw*max(sar\,1)):h=if(gt(sar\,0)\,round(ih/min(sar\,1))\,ih)");
    command.args(["-pix_fmt", "rgb24", "-f", "image2pipe", "-c:v", "png", "-"]);
    let (png, done) = collect(&mut command, MAX_PIXELS * 4)?;
    if png.is_empty() {
        return Ok(None);
    }
    // A damaged file can fail FFmpeg after a whole picture. A cut PNG misses rows and does not decode.
    match decode_png(&png) {
        Err(_) if !done => Ok(None),
        decoded => decoded.map(Some),
    }
}

fn decode_png(png: &[u8]) -> Result<RgbaImage, DecodeError> {
    let mut reader = ImageReader::with_format(Cursor::new(png), ImageFormat::Png);
    let (width, height) = ImageReader::with_format(Cursor::new(png), ImageFormat::Png).into_dimensions()?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(DecodeError::Media(format!("Image trop grande : {width} × {height}")));
    }
    // Checked just above: the default allocation limit is below `MAX_PIXELS`.
    reader.limits(ImageLimits::no_limits());
    Ok(reader.decode()?.to_rgba8())
}

/// Calls `on` with the first sound stream, mixed to mono, as it is decoded.
pub fn samples(tools: &Tools, path: &Path, mut on: impl FnMut(&[f32])) -> Result<(), DecodeError> {
    let mut command = command(&tools.ffmpeg, &[OsStr::new("-nostdin")], path);
    command.args(["-map", "0:a:0", "-f", "f32le", "-ac", "1", "-"]);
    let (mut carry, mut floats, mut any) = (Vec::new(), Vec::new(), false);
    let done = run(&mut command, LONG, |bytes| {
        carry.extend_from_slice(bytes);
        let (whole, rest) = carry.as_chunks::<4>();
        floats.clear();
        floats.extend(whole.iter().map(|b| f32::from_le_bytes(*b)));
        let used = carry.len() - rest.len();
        carry.drain(..used);
        any |= !floats.is_empty();
        on(&floats);
        Ok(())
    })?;
    match (done, any) {
        (true, _) => Ok(()),
        // As with macOS, what a damaged file gave is drawn; `run` has logged why it stopped.
        (false, true) => Ok(()),
        (false, false) => Err(unreadable()),
    }
}

/// The whole output of `command`, `ceiling` bytes at most, and whether it succeeded.
fn collect(command: &mut Command, ceiling: u64) -> Result<(Vec<u8>, bool), DecodeError> {
    let mut output = Vec::new();
    let done = run(command, QUICK, |bytes| {
        if (output.len() + bytes.len()) as u64 > ceiling {
            return Err(unreadable());
        }
        output.extend_from_slice(bytes);
        Ok(())
    })?;
    Ok((output, done))
}

/// The children that are running, so that quitting the app leaves none. A child is only waited for
/// and killed here, under the lock: none is signalled once its pid is free for another process.
struct Registry {
    children: Mutex<Children>,
    /// How a child is asked to end, then made to: `SIGTERM` and `SIGKILL`, except in the test of one
    /// that survives both.
    ask: fn(&mut Child),
    kill: fn(&mut Child),
}

struct Children {
    /// The app is quitting: nothing starts any more.
    stopped: bool,
    last: u64,
    running: BTreeMap<u64, Tracked>,
}

struct Tracked {
    child: Child,
    /// The file it writes, deleted with it.
    partial: Option<PathBuf>,
    /// Survived its kill: nobody waits for it any more, the next spawn looks again.
    left: bool,
}

fn ask(child: &mut Child) {
    // Not reaped, so the pid is still its own: only this module waits, under the lock.
    if matches!(child.try_wait(), Ok(None)) {
        // SAFETY: `kill` takes two integers and touches no memory.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    }
}

fn kill(child: &mut Child) {
    let _ = child.kill();
}

/// Waits `limit` at most for `children` to end.
fn wait_for(children: &mut BTreeMap<u64, Tracked>, limit: Duration) {
    let deadline = Instant::now() + limit;
    while children.values_mut().any(|t| matches!(t.child.try_wait(), Ok(None))) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
}

impl Registry {
    const fn new() -> Self {
        Self { children: Mutex::new(Children { stopped: false, last: 0, running: BTreeMap::new() }), ask, kill }
    }

    fn lock(&self) -> MutexGuard<'_, Children> {
        self.children.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawn(
        &'static self,
        command: &mut Command,
        partial: Option<PathBuf>,
    ) -> io::Result<(Running, ChildStdout, ChildStderr)> {
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut children = self.lock();
        if children.stopped {
            return Err(io::Error::other("the app is quitting"));
        }
        children.running.retain(|_, t| !t.left || matches!(t.child.try_wait(), Ok(None)));
        let mut child = command.spawn()?;
        let pipes = (child.stdout.take(), child.stderr.take());
        children.last += 1;
        let id = children.last;
        children.running.insert(id, Tracked { child, partial, left: false });
        drop(children);
        let running = Running { registry: self, id };
        match pipes {
            (Some(stdout), Some(stderr)) => Ok((running, stdout, stderr)),
            _ => Err(io::Error::other("no pipe to the child")),
        }
    }

    fn stop_all(&self) {
        let mut children = self.lock();
        children.stopped = true;
        // Encoders, known by the file they write, are asked first: killing one may upset VideoToolbox.
        for tracked in children.running.values_mut() {
            match &tracked.partial {
                Some(partial) => {
                    let _ = std::fs::remove_file(partial);
                    (self.ask)(&mut tracked.child);
                }
                None => (self.kill)(&mut tracked.child),
            }
        }
        wait_for(&mut children.running, GRACE);
        for tracked in children.running.values_mut() {
            (self.kill)(&mut tracked.child);
        }
        // A child stuck in the kernel must not keep the app from quitting.
        wait_for(&mut children.running, REAP);
        for partial in children.running.values().filter_map(|t| t.partial.as_ref()) {
            let _ = std::fs::remove_file(partial);
        }
    }
}

/// Ends every child and deletes the partial files; nothing starts afterwards.
pub fn stop_all() {
    RUNNING.stop_all();
}

/// A registered child: ended, waited for and forgotten when dropped, whatever ended the run.
struct Running {
    registry: &'static Registry,
    id: u64,
}

impl Running {
    fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        match self.registry.lock().running.get_mut(&self.id) {
            Some(tracked) => tracked.child.try_wait(),
            None => Err(io::Error::other("the child is gone")),
        }
    }

    fn send(&self, signal: fn(&mut Child)) {
        if let Some(tracked) = self.registry.lock().running.get_mut(&self.id) {
            signal(&mut tracked.child);
        }
    }

    /// Whether the child ends within `limit`. The lock is released between two looks, for the others.
    fn ends_within(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        while matches!(self.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let partial = self.registry.lock().running.get(&self.id).and_then(|t| t.partial.clone());
        if let Some(partial) = &partial {
            // Unlinked first, so that FFmpeg has nothing left to finish.
            let _ = std::fs::remove_file(partial);
            self.send(self.registry.ask);
        }
        if partial.is_none() || !self.ends_within(GRACE) {
            self.send(self.registry.kill);
            self.ends_within(REAP);
        }
        let mut children = self.registry.lock();
        let Some(tracked) = children.running.get_mut(&self.id) else { return };
        if let Some(partial) = tracked.partial.take() {
            // Already renamed after a success.
            let _ = std::fs::remove_file(partial);
        }
        if matches!(tracked.child.try_wait(), Ok(None)) {
            log::warn!("process {} does not die", tracked.child.id());
            tracked.left = true;
        } else {
            children.running.remove(&self.id);
        }
    }
}

/// Ended from outside, by [`stop_all`] or anyone: what it wrote is a part that looks like a whole.
/// FFmpeg catches `SIGTERM` and `SIGINT` and exits with 255.
fn interrupted(status: ExitStatus) -> bool {
    status.code().is_none_or(|code| code == 255)
}

/// Runs `command`, hands its output to `on` as it comes and says whether it succeeded. Past
/// `limits`, or when `on` fails or panics, the process is killed. An interrupted one is an error.
fn run(
    command: &mut Command,
    limits: Limits,
    mut on: impl FnMut(&[u8]) -> Result<(), DecodeError>,
) -> Result<bool, DecodeError> {
    let start = Instant::now();
    let (child, stdout, stderr) = RUNNING.spawn(command, None)?;
    // Each pipe has its own thread, so that a full one never blocks the other.
    let chunks = read_chunks(stdout)?;
    let errors = read_tail(stderr)?;
    let too_slow = || {
        log::warn!("killed {:?}: too slow", command.get_program());
        DecodeError::Media(LOAD_TIMEOUT_MESSAGE.into())
    };
    loop {
        let left = limits.total.saturating_sub(start.elapsed());
        match chunks.recv_timeout(left.min(limits.stall)) {
            Ok(chunk) if !left.is_zero() => on(&chunk)?,
            Err(RecvTimeoutError::Disconnected) => break,
            Ok(_) | Err(RecvTimeoutError::Timeout) => return Err(too_slow()),
        }
    }
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if start.elapsed() > limits.total {
            return Err(too_slow());
        }
        thread::sleep(Duration::from_millis(2));
    };
    if interrupted(status) {
        log::warn!("{:?} was interrupted ({status})", command.get_program());
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    if !status.success() {
        let tail = errors.recv_timeout(Duration::from_secs(1)).unwrap_or_default();
        log::warn!("{:?} failed ({status}): {}", command.get_program(), String::from_utf8_lossy(&tail).trim());
    }
    Ok(status.success())
}

fn read_chunks(mut pipe: impl Read + Send + 'static) -> std::io::Result<Receiver<Vec<u8>>> {
    let (tx, rx) = mpsc::sync_channel(4);
    thread::Builder::new().name("ffmpeg-out".into()).spawn(move || {
        let mut buffer = vec![0; 1 << 16];
        while let Ok(n @ 1..) = pipe.read(&mut buffer) {
            if tx.send(buffer[..n].to_vec()).is_err() {
                return;
            }
        }
    })?;
    Ok(rx)
}

/// Drains `pipe` and sends its last few kilobytes once it closes.
fn read_tail(mut pipe: impl Read + Send + 'static) -> std::io::Result<Receiver<Vec<u8>>> {
    const KEPT: usize = 4096;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().name("ffmpeg-err".into()).spawn(move || {
        let (mut buffer, mut tail) = ([0; KEPT], Vec::new());
        while let Ok(n @ 1..) = pipe.read(&mut buffer) {
            tail.extend_from_slice(&buffer[..n]);
            tail.drain(..tail.len().saturating_sub(KEPT));
        }
        let _ = tx.send(tail);
    })?;
    Ok(rx)
}

pub enum Progress {
    /// Percent done, 99 at most; 0 while the duration is unknown.
    Running(u8),
    Done(PathBuf),
    Failed(DecodeError),
}

/// One file being converted into the cache. Dropping it stops FFmpeg and deletes what it wrote.
pub struct Conversion {
    registry: &'static Registry,
    ffmpeg: PathBuf,
    source: PathBuf,
    cache: Converted,
    target: PathBuf,
    partial: PathBuf,
    duration: Option<Duration>,
    /// While FFmpeg runs.
    encoder: Option<Encoder>,
    /// The second attempt, with software encoding: its arguments and its own partial file, as the
    /// first FFmpeg may outlive its kill.
    fallback: Option<(Vec<OsString>, PathBuf)>,
    first_frame: Duration,
    stall: Duration,
    percent: u8,
    done: bool,
}

struct Encoder {
    running: Running,
    advance: Arc<Mutex<Advance>>,
    reader: JoinHandle<()>,
    errors: Receiver<Vec<u8>>,
    started: Instant,
}

impl Encoder {
    fn advance(&self) -> MutexGuard<'_, Advance> {
        self.advance.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What FFmpeg last reported, and when that last changed.
struct Advance {
    /// Frames, bytes written and microseconds of output.
    marks: [u64; 3],
    at: Instant,
}

impl Conversion {
    /// Probes `source`, which may take seconds, then starts FFmpeg.
    pub fn start(tools: &Tools, source: &Path, cache: &Converted) -> Result<Self, DecodeError> {
        Self::start_in(&RUNNING, tools, source, cache)
    }

    fn start_in(
        registry: &'static Registry,
        tools: &Tools,
        source: &Path,
        cache: &Converted,
    ) -> Result<Self, DecodeError> {
        // Named before the probe: a source that changes from here on is not renamed to this.
        let target = cache.target(source)?;
        let probe = probe(tools, source)?;
        let partial = partial_of(&target);
        let software = probe.video.as_ref().is_some_and(|v| !KEPT_VIDEO.contains(&v.codec.as_str()));
        let fallback = software.then(|| {
            let partial = partial_of(&target);
            (encoding_args(&probe, source, &partial, true), partial)
        });
        let mut this = Self {
            registry,
            ffmpeg: tools.ffmpeg.clone(),
            source: source.to_path_buf(),
            cache: cache.clone(),
            target,
            fallback,
            first_frame: FIRST_FRAME,
            duration: probe.duration,
            encoder: None,
            stall: CONVERSION_STALL,
            percent: 0,
            done: false,
            partial,
        };
        let args = conversion_args(&probe, source, &this.partial);
        let started = std::fs::create_dir_all(cache.dir()).and_then(|()| this.encode(&args));
        started.map_err(|e| {
            log::warn!("conversion of {} not started: {e}", source.display());
            conversion_failed()
        })?;
        Ok(this)
    }

    fn encode(&mut self, args: &[OsString]) -> io::Result<()> {
        let mut command = Command::new(&self.ffmpeg);
        command.args(args);
        let (running, stdout, stderr) = self.registry.spawn(&mut command, Some(self.partial.clone()))?;
        let advance = Arc::new(Mutex::new(Advance { marks: [0; 3], at: Instant::now() }));
        let (reader, errors) = (read_progress(stdout, advance.clone())?, read_tail(stderr)?);
        self.encoder = Some(Encoder { running, advance, reader, errors, started: Instant::now() });
        Ok(())
    }

    /// Where the conversion is. A stuck FFmpeg is only noticed from here; ending one that does not
    /// die takes [`GRACE`] and [`REAP`], and nothing else waits for it.
    pub fn poll(&mut self) -> Progress {
        if self.done {
            return Progress::Done(self.target.clone());
        }
        let Some(encoder) = &self.encoder else { return Progress::Failed(conversion_failed()) };
        let out_time = Duration::from_micros(encoder.advance().marks[2]);
        if let Some(duration) = self.duration {
            let percent = (out_time.as_secs_f64() / duration.as_secs_f64() * 100.0).min(99.0) as u8;
            self.percent = self.percent.max(percent);
        }
        let status = match encoder.running.try_wait() {
            Ok(Some(status)) => status,
            Ok(None) => {
                return match self.stuck(encoder) {
                    None => Progress::Running(self.percent),
                    Some(why) => self.retry(&why),
                };
            }
            Err(e) => return self.fail(&e.to_string()),
        };
        // Both pipes are read to their end first; they close with the process.
        if !encoder.reader.is_finished() {
            return Progress::Running(self.percent);
        }
        let tail = match encoder.errors.try_recv() {
            Err(TryRecvError::Empty) => return Progress::Running(self.percent),
            tail => tail.unwrap_or_default(),
        };
        if status.success() {
            return self.finish();
        }
        // Counted now that the reader is done: an earlier look may have missed the last report.
        let frames = encoder.advance().marks[0];
        let why = format!("{status}: {}", String::from_utf8_lossy(&tail).trim());
        // Not one picture out: the hardware encoder is missing, or the size is above what it takes.
        if frames == 0 && !interrupted(status) { self.retry(&why) } else { self.fail(&why) }
    }

    /// Why the running attempt counts as hung, if it does.
    fn stuck(&self, encoder: &Encoder) -> Option<String> {
        let (frames, since) = {
            let advance = encoder.advance();
            (advance.marks[0], advance.at.elapsed())
        };
        // Sound may move meanwhile: the first picture is counted from the start.
        if self.fallback.is_some() && frames == 0 {
            let waited = encoder.started.elapsed();
            return (waited > self.first_frame).then(|| format!("no picture for {waited:?}"));
        }
        (since > self.stall).then(|| format!("no progress for {since:?}"))
    }

    /// Starts the software attempt, if it is left; fails otherwise.
    fn retry(&mut self, why: &str) -> Progress {
        let Some((args, partial)) = self.fallback.take() else { return self.fail(why) };
        log::warn!("encoding {} in software after {why}", self.source.display());
        self.encoder = None;
        self.partial = partial;
        // Everything is encoded again.
        self.percent = 0;
        match self.encode(&args) {
            Ok(()) => Progress::Running(self.percent),
            Err(e) => self.fail(&e.to_string()),
        }
    }

    /// Gives the partial file its name, unless the source is no longer what was converted.
    fn finish(&mut self) -> Progress {
        if self.cache.target(&self.source).ok().as_ref() != Some(&self.target) {
            return self.fail("the source changed or vanished during the conversion");
        }
        if !std::fs::metadata(&self.partial).is_ok_and(|m| m.len() > 0) {
            return self.fail("FFmpeg left no file");
        }
        if let Err(e) = std::fs::rename(&self.partial, &self.target) {
            return self.fail(&e.to_string());
        }
        self.encoder = None;
        self.done = true;
        // Last written before a sleep or a slow poll, maybe: made now, for the purges to come.
        let _ = mark_read(&self.target);
        purge_in_background(self.cache.clone(), self.target.clone());
        Progress::Done(self.target.clone())
    }

    fn fail(&mut self, why: &str) -> Progress {
        log::warn!("conversion of {} failed: {why}", self.source.display());
        // Kills FFmpeg if it still runs, and deletes the partial file.
        self.encoder = None;
        self.fallback = None;
        Progress::Failed(conversion_failed())
    }
}

/// A new `{key}.{pid}-{n}.part` beside `target`.
fn partial_of(target: &Path) -> PathBuf {
    let n = PARTIALS.fetch_add(1, Ordering::Relaxed);
    target.with_extension(format!("{}-{n}.part", std::process::id()))
}

pub(super) fn conversion_failed() -> DecodeError {
    DecodeError::Media(CONVERSION_FAILED.into())
}

fn purge_in_background(cache: Converted, made: PathBuf) {
    let purge = move || {
        if let Err(e) = cache.purge(&made) {
            log::warn!("converted files not purged: {e}");
        }
    };
    if let Err(e) = thread::Builder::new().name("media-purge".into()).spawn(purge) {
        log::warn!("converted files not purged: {e}");
    }
}

fn read_progress(pipe: ChildStdout, advance: Arc<Mutex<Advance>>) -> io::Result<JoinHandle<()>> {
    thread::Builder::new().name("ffmpeg-progress".into()).spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            let Some((key, value)) = line.split_once('=') else { continue };
            let Some(mark) = ["frame", "total_size", "out_time_us"].iter().position(|k| *k == key) else { continue };
            let Ok(value) = value.trim().parse::<u64>() else { continue };
            let mut advance = advance.lock().unwrap_or_else(|e| e.into_inner());
            if advance.marks[mark] != value {
                advance.marks[mark] = value;
                advance.at = Instant::now();
            }
        }
    })
}

fn conversion_args(probe: &Probe, source: &Path, partial: &Path) -> Vec<OsString> {
    encoding_args(probe, source, partial, false)
}

/// [`conversion_args`], or with `software` the second attempt: the software encoder of VideoToolbox
/// takes a bit rate and no `-q:v`. Required, not only allowed: a hardware one that hangs stays out.
fn encoding_args(probe: &Probe, source: &Path, partial: &Path, software: bool) -> Vec<OsString> {
    let before = ["-nostdin", "-progress", "pipe:1", "-y"].map(OsStr::new);
    let mut args = input_args(&before, source);
    let mut add = |more: &[&str]| args.extend(more.iter().map(OsString::from));
    add(&["-map", "0:V:0?", "-map", "0:a:0?", "-sn", "-dn"]);
    match &probe.video {
        Some(video) if KEPT_VIDEO.contains(&video.codec.as_str()) => {
            add(&["-c:v", "copy"]);
            // macOS refuses HEVC under the `hev1` tag.
            if video.codec == "hevc" {
                add(&["-tag:v", "hvc1"]);
            }
        }
        Some(video) => {
            add(&["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2", "-pix_fmt", "yuv420p", "-c:v", "h264_videotoolbox"]);
            if software {
                // Four bits a pixel a second, 8 Mbit/s for 1080p, and no more than 12 Mbit/s: plenty
                // for a preview, where two hours of 4K at the same density would weigh 30 GB.
                let rate = (u64::from(video.size.0) * u64::from(video.size.1) * 4).clamp(2_000_000, 12_000_000);
                add(&["-require_sw", "1", "-b:v", &rate.to_string()]);
            } else {
                add(&["-q:v", "65"]);
            }
        }
        None => {}
    }
    match probe.audio.as_deref() {
        Some(codec) if KEPT_AUDIO.contains(&codec) => add(&["-c:a", "copy"]),
        Some(_) => add(&["-c:a", "aac", "-b:a", "192k"]),
        None => {}
    }
    add(&["-movflags", "+faststart", "-f", "mp4"]);
    args.push(input(partial));
    args
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::media::fixture;
    use crate::media::macos::reader::{own_frame, own_waveform};
    use crate::media::macos::watch::{Step, stuck, watched};

    /// Writes `path` with the FFmpeg these tests cannot do without.
    pub fn make(args: &[&str], path: &Path) {
        let tools = find().expect("FFmpeg is needed: brew install ffmpeg");
        let mut command = Command::new(tools.ffmpeg);
        command.args(["-nostdin", "-v", "error", "-y"]).args(args).arg(input(path));
        assert!(command.status().unwrap().success(), "{args:?}");
    }

    fn tool(folder: &Path, name: &str) {
        script(folder, name, "");
    }

    fn script(folder: &Path, name: &str, body: &str) {
        let path = folder.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn both_tools_come_from_one_folder() {
        let dir = tempfile::tempdir().unwrap();
        let [a, b, c] = ["a", "b", "c"].map(|n| dir.path().join(n));
        for folder in [&a, &b, &c] {
            std::fs::create_dir(folder).unwrap();
        }
        tool(&a, "ffmpeg");
        tool(&b, "ffprobe");
        assert!(find_in(&[a.clone(), b.clone(), c.clone()]).is_none());
        tool(&c, "ffmpeg");
        tool(&c, "ffprobe");
        let found = find_in(&[a, b, c.clone()]).unwrap();
        assert_eq!((found.ffmpeg, found.ffprobe), (c.join("ffmpeg"), c.join("ffprobe")));
    }

    #[test]
    fn the_override_replaces_every_folder_and_relative_entries_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let (full, empty) = (dir.path().join("full"), dir.path().join("empty"));
        std::fs::create_dir(&full).unwrap();
        std::fs::create_dir(&empty).unwrap();
        tool(&full, "ffmpeg");
        tool(&full, "ffprobe");
        let path = Some(full.clone().into_os_string());
        let usual = [full.to_str().unwrap()];
        assert!(find_from(None, path.clone(), &[]).is_some());
        assert!(find_from(Some("".into()), path.clone(), &[]).is_some(), "empty is unset");
        assert!(find_from(Some(empty.into_os_string()), path, &usual).is_none());
        assert!(find_from(Some(full.clone().into_os_string()), None, &[]).is_some());

        // The same folder, written from the current one.
        let up: PathBuf = std::env::current_dir().unwrap().components().skip(1).map(|_| "..").collect();
        let relative = up.join(full.strip_prefix("/").unwrap());
        assert!(relative.join("ffmpeg").is_file(), "{}", relative.display());
        assert!(find_from(None, Some(relative.into_os_string()), &[]).is_none());
    }

    #[test]
    fn a_whole_picture_survives_a_failing_ffmpeg_and_a_cut_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        script(dir.path(), "ffmpeg", "cat \"$0.png\"\nexit 1\n");
        let tools = Tools { ffmpeg: dir.path().join("ffmpeg"), ffprobe: PathBuf::new() };
        let noisy = RgbaImage::from_fn(64, 64, |x, y| image::Rgba([(x * 37 + y * 91) as u8, (x * y) as u8, y as u8, 255]));
        let mut png = Vec::new();
        noisy.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        let answer = dir.path().join("ffmpeg.png");
        std::fs::write(&answer, &png).unwrap();
        assert_eq!(frame(&tools, Path::new("/a.mkv"), Duration::ZERO).unwrap(), noisy);
        std::fs::write(&answer, &png[..png.len() / 2]).unwrap();
        assert!(frame(&tools, Path::new("/a.mkv"), Duration::ZERO).is_err());
    }

    #[test]
    fn a_probe_reads_the_streams() {
        let json = br#"{"streams":[{"codec_type":"video","codec_name":"h264","width":160,"height":90},
            {"codec_type":"audio","codec_name":"aac"}],"format":{"duration":"1.500000"}}"#;
        let probe = parse_probe(json).unwrap();
        let video = probe.video.unwrap();
        assert_eq!((video.codec.as_str(), video.size), ("h264", (160, 90)));
        assert_eq!(probe.audio.as_deref(), Some("aac"));
        assert_eq!(probe.duration, Some(Duration::from_millis(1500)));
    }

    #[test]
    fn a_cover_is_not_a_video() {
        let json = br#"{"streams":[{"codec_type":"audio","codec_name":"mp3"},
            {"codec_type":"video","codec_name":"png","width":8,"height":8,"disposition":{"attached_pic":1}}]}"#;
        let probe = parse_probe(json).unwrap();
        assert!(probe.video.is_none() && probe.duration.is_none());
    }

    #[test]
    fn rotation_and_pixel_shape_give_the_displayed_size() {
        let size = |extra: &str| {
            let json = format!(r#"{{"streams":[{{"codec_type":"video","width":160,"height":90{extra}}}]}}"#);
            parse_probe(json.as_bytes()).unwrap().video.unwrap().size
        };
        assert_eq!(size(r#","side_data_list":[{"rotation":-90}]"#), (90, 160));
        assert_eq!(size(r#","side_data_list":[{"rotation":180}]"#), (160, 90));
        assert_eq!(size(r#","sample_aspect_ratio":"2:1""#), (320, 90));
        assert_eq!(size(r#","sample_aspect_ratio":"1:2""#), (160, 180));
        assert_eq!(size(r#","sample_aspect_ratio":"0:1""#), (160, 90));
    }

    #[test]
    fn a_probe_without_anything_to_show_is_an_error() {
        let empty = br#"{"streams":[{"codec_type":"video","width":0,"height":90}]}"#;
        for json in [&b"garbage"[..], b"{}", empty] {
            assert!(parse_probe(json).is_err());
        }
    }

    #[test]
    fn a_picture_above_the_limit_is_refused() {
        let mut png = Vec::new();
        RgbaImage::new(1, 1).write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        assert!(decode_png(&png).is_ok());
        // The header alone says 20000 x 20000, with the checksum to match.
        png[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        let mut crc = flate2::Crc::new();
        crc.update(&png[12..29]);
        png[29..33].copy_from_slice(&crc.sum().to_be_bytes());
        assert!(matches!(decode_png(&png), Err(DecodeError::Media(m)) if m.contains("trop grande")));
    }

    #[test]
    fn an_interrupted_ffmpeg_gives_neither_sound_nor_picture() {
        let dir = tempfile::tempdir().unwrap();
        let mut png = Vec::new();
        RgbaImage::new(8, 8).write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        std::fs::write(dir.path().join("ffmpeg.png"), &png).unwrap();
        let tools = Tools { ffmpeg: dir.path().join("ffmpeg"), ffprobe: PathBuf::new() };
        let interrupted = |e: DecodeError| matches!(e, DecodeError::Io(e) if e.kind() == io::ErrorKind::Interrupted);
        // As `stop_all` ends it, then as FFmpeg answers a `SIGTERM`.
        for end in ["kill -KILL $$", "kill -TERM $$", "exit 255"] {
            script(dir.path(), "ffmpeg", &format!("printf abcdefgh\n{end}\n"));
            let mut heard = 0;
            let outcome = samples(&tools, Path::new("/a.mkv"), |some| heard += some.len());
            assert!(heard == 2 && outcome.is_err_and(interrupted), "{end}: {heard}");
            script(dir.path(), "ffmpeg", &format!("cat \"$0.png\"\n{end}\n"));
            assert!(frame(&tools, Path::new("/a.mkv"), Duration::ZERO).is_err_and(interrupted), "{end}");
        }
        // A damaged file is another matter: what it gave is drawn.
        script(dir.path(), "ffmpeg", "printf abcdefgh\nexit 1\n");
        assert!(samples(&tools, Path::new("/a.mkv"), |_| {}).is_ok());
    }

    fn is_alive(pid: &str) -> bool {
        Command::new("/bin/ps").args(["-p", pid]).stdout(Stdio::null()).status().unwrap().success()
    }

    /// A shell that says its pid, then becomes `then`.
    fn shell(then: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(format!("echo $$; exec {then}"));
        command
    }

    /// Runs `then` under `limits(short)`; `short` doubles until the shell had time to say its pid.
    fn killed_pid(then: &str, limits: fn(Duration) -> Limits) -> String {
        let mut short = Duration::from_millis(500);
        loop {
            let mut said = Vec::new();
            let outcome = run(&mut shell(then), limits(short), |bytes| {
                if said.len() < 32 {
                    said.extend_from_slice(bytes);
                }
                Ok(())
            });
            assert!(matches!(outcome, Err(DecodeError::Media(m)) if m == LOAD_TIMEOUT_MESSAGE), "{then}");
            if let Some((pid, _)) = String::from_utf8_lossy(&said).split_once('\n') {
                return pid.to_owned();
            }
            short *= 2;
            assert!(short < Duration::from_secs(60), "{then}: the shell never said its pid");
        }
    }

    #[test]
    fn a_stuck_process_is_killed_and_waited_for() {
        const NEVER: Duration = Duration::from_secs(600);
        let cases: [(&str, fn(Duration) -> Limits); 3] = [
            // Silent.
            ("/bin/sleep 600", |short| Limits { stall: short, total: NEVER }),
            // Never silent, never done.
            ("/usr/bin/yes", |short| Limits { stall: NEVER, total: short }),
            // Output closed, still running.
            ("/bin/sleep 600 >&- 2>&-", |short| Limits { stall: short, total: short }),
        ];
        for (then, limits) in cases {
            assert!(!is_alive(&killed_pid(then, limits)), "{then}");
        }
    }

    #[test]
    fn a_panic_while_reading_leaves_no_process() {
        let mut pid = String::new();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&mut shell("/usr/bin/yes"), LONG, |bytes| {
                pid = String::from_utf8_lossy(bytes).lines().next().unwrap().to_owned();
                panic!("while reading");
            })
        }));
        assert!(outcome.is_err() && !pid.is_empty());
        assert!(!is_alive(&pid));
    }

    /// Above the first-picture and stall limits of the hardware attempt, then an encoding.
    const WAIT: Duration = Duration::from_secs(60);

    fn cache(dir: &Path) -> Converted {
        Converted::open(dir.join("cache")).unwrap()
    }

    fn files(cache: &Converted) -> Vec<String> {
        let names = std::fs::read_dir(cache.dir()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        names.collect()
    }

    fn finish(conversion: &mut Conversion) -> Progress {
        let start = Instant::now();
        loop {
            match conversion.poll() {
                Progress::Running(percent) => {
                    assert!(percent <= 99, "{percent} %");
                    if start.elapsed() >= WAIT {
                        stuck(&format!("still converting at {percent} % after {WAIT:?}"));
                    }
                }
                end => return end,
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn convert(source: &Path, cache: &Converted) -> PathBuf {
        let tools = find().expect("FFmpeg is needed");
        match finish(&mut Conversion::start(&tools, source, cache).unwrap()) {
            Progress::Done(made) => made,
            Progress::Failed(e) => panic!("{}: {e}", source.display()),
            Progress::Running(_) => unreachable!(),
        }
    }

    fn pid(conversion: &Conversion) -> String {
        let running = &conversion.encoder.as_ref().expect("still running").running;
        running.registry.lock().running[&running.id].child.id().to_string()
    }

    /// The real `ffprobe` with a shell script for FFmpeg; `$out` is the file it is asked to write.
    fn fake(dir: &Path, body: &str) -> Tools {
        script(dir, "ffmpeg", &format!("for last; do :; done\nout=\"${{last#file:}}\"\n{body}\n"));
        Tools { ffmpeg: dir.join("ffmpeg"), ffprobe: find().expect("FFmpeg is needed").ffprobe }
    }

    fn own_copy(dir: &Path) -> PathBuf {
        let source = dir.join("a.mkv");
        std::fs::copy(fixture("h264_aac.mkv"), &source).unwrap();
        source
    }

    fn args(video: Option<&str>, audio: Option<&str>) -> String {
        let video = video.map(|codec| Video { codec: codec.into(), size: (1920, 1080) });
        let probe = Probe { duration: None, video, audio: audio.map(Into::into) };
        let args = conversion_args(&probe, Path::new("/in/-a b.mkv"), Path::new("/out/c.part"));
        args.iter().map(|a| a.to_str().unwrap()).collect::<Vec<_>>().join("|")
    }

    #[test]
    fn what_macos_reads_is_copied_and_the_rest_encoded() {
        let both = args(Some("h264"), Some("aac"));
        assert!(both.contains("|-c:v|copy|") && both.contains("|-c:a|copy|") && !both.contains("-tag:v"), "{both}");
        assert!(both.starts_with("-v|error|-protocol_whitelist|file,crypto,data|-nostdin|-progress|pipe:1|-y|"));
        assert!(both.contains("|-i|file:/in/-a b.mkv|-map|0:V:0?|-map|0:a:0?|-sn|-dn|"), "{both}");
        assert!(both.ends_with("|-movflags|+faststart|-f|mp4|file:/out/c.part"), "{both}");
        let hevc = args(Some("hevc"), Some("mp3"));
        assert!(hevc.contains("|-c:v|copy|-tag:v|hvc1|-c:a|copy|"), "{hevc}");
        let other = args(Some("vp9"), Some("opus"));
        assert!(other.contains("|-vf|pad=ceil(iw/2)*2:ceil(ih/2)*2|-pix_fmt|yuv420p|"), "{other}");
        assert!(other.contains("|-c:v|h264_videotoolbox|-q:v|65|-c:a|aac|-b:a|192k|"), "{other}");
        assert!(!args(Some("vp9"), None).contains("-c:a"));
        let rate = |size| {
            let video = Some(Video { codec: "vp9".into(), size });
            let probe = Probe { duration: None, video, audio: None };
            let args = encoding_args(&probe, Path::new("/a"), Path::new("/b"), true);
            args[args.iter().position(|a| a == "-b:v").unwrap() + 1].clone()
        };
        assert_eq!([rate((320, 180)), rate((1920, 1080)), rate((3840, 2160))], ["2000000", "8294400", "12000000"]);
        assert!(!args(None, Some("vorbis")).contains("-c:v"));
    }

    #[test]
    fn converting_makes_a_file_macos_reads() {
        watched(converting);
    }

    fn converting(step: &Step) {
        let dir = tempfile::tempdir().unwrap();
        let cache = cache(dir.path());
        for name in ["h264_aac.mkv", "audio_only.mkv", "av1_opus.webm", "vp9_opus.webm"] {
            step.at(format!("converting {name}"));
            let made = convert(&fixture(name), &cache);
            assert_eq!(cache.get(&fixture(name)), Some(made.clone()));
            // Without the fallback to FFmpeg of the public readers.
            step.at(format!("reading the sound of {name} converted"));
            assert!(own_waveform(&made).is_ok(), "{name}: sound");
            step.at(format!("reading the picture of {name} converted"));
            if name != "audio_only.mkv" {
                assert_eq!(own_frame(&made).ok().expect(name).0.dimensions(), (160, 90), "{name}");
            }
        }
        assert_eq!(files(&cache).len(), 4, "{:?}", files(&cache));
    }

    #[test]
    fn odd_ten_bit_and_silent_sources_convert() {
        watched(|step| {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("odd.webm");
            // `testsrc2` alone would round the size down to even.
            let picture = "testsrc2=s=162x92:d=0.5,format=yuv444p,crop=161:91";
            step.at("making the source");
            make(&["-f", "lavfi", "-i", picture, "-pix_fmt", "yuv420p10le", "-c:v", "libvpx-vp9"], &source);
            step.at("probing");
            let tools = find().unwrap();
            assert_eq!(probe(&tools, &source).unwrap().video.unwrap().size, (161, 91));
            step.at("converting");
            let made = convert(&source, &cache(dir.path()));
            step.at("reading the picture");
            assert_eq!(own_frame(&made).ok().expect("macOS reads it").0.dimensions(), (162, 92));
        });
    }

    #[test]
    fn only_a_failure_without_any_picture_is_tried_again_in_software() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            // As a Mac without a hardware encoder: only the software arguments give a file.
            let body = "echo run >> \"$0.runs\"\ncase \"$*\" in\n*'-require_sw 1'*) printf whole > \"$out\";;\n\
                        *) if [ -f \"$0.draws\" ]; then echo frame=5; fi; exit 187;;\nesac";
            let tools = fake(dir.path(), body);
            let runs = || std::fs::read_to_string(dir.path().join("ffmpeg.runs")).unwrap().lines().count();
            let source = fixture("vp9_opus.webm");
            let mut first = Conversion::start(&tools, &source, &cache(dir.path())).unwrap();
            assert!(matches!(finish(&mut first), Progress::Done(_)));
            assert_eq!(runs(), 2);
            // A failure after pictures came out is not the encoder's absence.
            std::fs::write(dir.path().join("ffmpeg.draws"), b"").unwrap();
            let other = Converted::open(dir.path().join("other")).unwrap();
            let mut second = Conversion::start(&tools, &source, &other).unwrap();
            assert!(matches!(finish(&mut second), Progress::Failed(_)));
            assert!(runs() == 3 && files(&other).is_empty());
        });
    }

    /// The real software arguments: above 4096 wide, hardware H.264 refuses as a missing one does.
    #[test]
    fn the_software_encoder_takes_what_the_hardware_refuses() {
        watched(|step| {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("wide.mkv");
            step.at("making the source");
            make(&["-f", "lavfi", "-i", "color=s=4400x64:d=0.2", "-c:v", "libvpx-vp9"], &source);
            step.at("converting");
            let made = convert(&source, &cache(dir.path()));
            step.at("reading the picture");
            assert_eq!(own_frame(&made).ok().expect("macOS reads it").0.dimensions(), (4400, 64));
        });
    }

    #[test]
    fn dropping_a_conversion_leaves_nothing() {
        watched(|step| {
            let dir = tempfile::tempdir().unwrap();
            let source = dir.path().join("long.mkv");
            step.at("making the source");
            make(&["-f", "lavfi", "-i", "testsrc2=s=640x360:d=60", "-c:v", "mpeg4"], &source);
            step.at("starting");
            let cache = cache(dir.path());
            let mut conversion = Conversion::start(&find().unwrap(), &source, &cache).unwrap();
            step.at("waiting for bytes");
            let start = Instant::now();
            // Bytes, not only the file: an encoder that fails to open leaves it empty, and is replaced.
            let filled = |name: &String| std::fs::metadata(cache.dir().join(name)).is_ok_and(|m| m.len() > 0);
            let written = || files(&cache).iter().any(filled);
            while !written() {
                assert!(matches!(conversion.poll(), Progress::Running(_)));
                assert!(start.elapsed() < WAIT, "nothing written");
                thread::sleep(Duration::from_millis(2));
            }
            let pid = pid(&conversion);
            assert!(is_alive(&pid));
            step.at("dropping");
            drop(conversion);
            assert!(!is_alive(&pid));
            assert!(files(&cache).is_empty(), "{:?}", files(&cache));
        });
    }

    #[test]
    fn two_conversions_of_one_file_both_finish() {
        watched(|step| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let tools = find().unwrap();
            let source = fixture("vp9_opus.webm");
            let mut both = [(); 2].map(|()| Conversion::start(&tools, &source, &cache).unwrap());
            step.at("converting");
            let made = both.each_mut().map(|c| match finish(c) {
                Progress::Done(made) => made,
                _ => panic!("failed"),
            });
            assert_eq!(made[0], made[1]);
            assert_eq!(files(&cache), [made[0].file_name().unwrap().to_str().unwrap()]);
            assert!(matches!(both[0].poll(), Progress::Done(_)), "asked again");
        });
    }

    #[test]
    fn a_failed_conversion_leaves_nothing() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let source = own_copy(dir.path());
            for body in [
                // A full disk, say.
                "printf part > \"$out\"; exit 1",
                // Success without a file.
                "exit 0",
                // The source changes under FFmpeg, then vanishes.
                "printf whole > \"$out\"; echo more >> \"$(dirname \"$0\")/a.mkv\"",
                "printf whole > \"$out\"; rm \"$(dirname \"$0\")/a.mkv\"",
            ] {
                let tools = fake(dir.path(), body);
                let mut conversion = Conversion::start(&tools, &source, &cache).unwrap();
                let end = finish(&mut conversion);
                assert!(matches!(end, Progress::Failed(DecodeError::Media(m)) if m == CONVERSION_FAILED), "{body}");
                assert!(matches!(conversion.poll(), Progress::Failed(_)), "asked again");
                assert!(files(&cache).is_empty(), "{body}: {:?}", files(&cache));
            }
        });
    }

    #[test]
    fn a_cache_that_cannot_be_written_is_an_error() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let mode = |mode| std::fs::set_permissions(cache.dir(), std::fs::Permissions::from_mode(mode)).unwrap();
            mode(0o500);
            let mut conversion = Conversion::start(&find().unwrap(), &fixture("vp9_opus.webm"), &cache).unwrap();
            let end = finish(&mut conversion);
            mode(0o700);
            assert!(matches!(end, Progress::Failed(_)) && files(&cache).is_empty());
        });
    }

    #[test]
    fn a_conversion_that_stops_moving_is_stopped() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            // Moves once, then keeps saying the same thing.
            let body = "printf part > \"$out\"; while :; do echo out_time_us=500000; sleep 0.05; done";
            let tools = fake(dir.path(), body);
            let mut conversion = Conversion::start(&tools, &fixture("h264_aac.mkv"), &cache).unwrap();
            let pid = pid(&conversion);
            let start = Instant::now();
            while !matches!(conversion.poll(), Progress::Running(1..)) {
                assert!(start.elapsed() < WAIT, "no progress read");
                thread::sleep(Duration::from_millis(5));
            }
            conversion.stall = Duration::from_millis(300);
            assert!(matches!(finish(&mut conversion), Progress::Failed(_)));
            assert!(!is_alive(&pid) && files(&cache).is_empty());
        });
    }

    /// A fake encoder: the software arguments run `software`, the others `hardware`.
    fn two_encoders(dir: &Path, hardware: &str, software: &str) -> Tools {
        let body = format!("case \"$*\" in\n*'-require_sw 1'*) {software};;\n*) {hardware};;\nesac");
        fake(dir, &body)
    }

    /// Starts a conversion that needs encoding, with short limits for the hardware attempt.
    fn hurried(tools: &Tools, cache: &Converted) -> Conversion {
        let mut conversion = Conversion::start(tools, &fixture("vp9_opus.webm"), cache).unwrap();
        conversion.first_frame = Duration::from_millis(500);
        conversion
    }

    #[test]
    fn a_hardware_encoder_that_hangs_is_replaced_by_the_software_one() {
        watched(|step| {
            let hangs = [
                // Nothing at all.
                "exec /bin/sleep 600",
                // Sound moves, never a picture.
                "while :; do echo out_time_us=$((i=i+1)); sleep 0.05; done",
                // Deaf to everything but SIGKILL.
                "trap '' TERM INT HUP QUIT; exec /bin/sleep 600",
            ];
            for hang in hangs {
                step.at(hang);
                let dir = tempfile::tempdir().unwrap();
                let cache = cache(dir.path());
                let mut conversion = hurried(&two_encoders(dir.path(), hang, "printf whole > \"$out\""), &cache);
                let first = pid(&conversion);
                let Progress::Done(made) = finish(&mut conversion) else { panic!("failed: {hang}") };
                assert_eq!(std::fs::read(&made).unwrap(), b"whole", "{hang}");
                assert!(!is_alive(&first), "{hang}");
                assert_eq!(files(&cache).len(), 1, "{hang}: {:?}", files(&cache));
            }
        });
    }

    #[test]
    fn when_both_encoders_hang_the_conversion_fails() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let mut conversion = hurried(&two_encoders(dir.path(), "exec /bin/sleep 600", "exec /bin/sleep 600"), &cache);
            conversion.stall = Duration::from_millis(500);
            assert!(matches!(finish(&mut conversion), Progress::Failed(_)));
            assert!(files(&cache).is_empty());
        });
    }

    #[test]
    fn a_hardware_encoder_that_drew_has_the_common_limit_and_the_percentage_starts_over() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let hardware = "printf part > \"$out\"; echo frame=5; echo out_time_us=500000; exec /bin/sleep 600";
            let tools = two_encoders(dir.path(), hardware, "sleep 1; printf whole > \"$out\"");
            let mut conversion = Conversion::start(&tools, &fixture("vp9_opus.webm"), &cache).unwrap();
            // Past the first-picture limit, were it still to apply. Long for a slow start of the
            // second script, which has drawn nothing when it writes.
            conversion.first_frame = Duration::from_secs(2);
            conversion.stall = Duration::from_secs(5);
            let first = pid(&conversion);
            let start = Instant::now();
            let mut shown = Vec::new();
            while let Progress::Running(percent) = conversion.poll() {
                assert!(start.elapsed() < WAIT, "still converting");
                if shown.last() != Some(&percent) {
                    shown.push(percent);
                }
                thread::sleep(Duration::from_millis(5));
            }
            assert!(matches!(conversion.poll(), Progress::Done(_)), "{shown:?}");
            assert!(start.elapsed() >= Duration::from_secs(5) && !is_alive(&first), "{shown:?}");
            assert!(matches!(shown[..], [.., before, 0] if before > 0), "{shown:?}");
        });
    }

    #[test]
    fn a_child_that_survives_its_kill_is_left_behind() {
        watched(|step| {
            let registry: &'static Registry = Box::leak(Box::new(Registry { ask: |_| {}, kill: |_| {}, ..Registry::new() }));
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let tools = fake(dir.path(), "printf part > \"$out\"; exec /bin/sleep 600");
            let conversion = Conversion::start_in(registry, &tools, &fixture("vp9_opus.webm"), &cache).unwrap();
            let pid = pid(&conversion);
            step.at("waiting for the file");
            let start = Instant::now();
            while files(&cache).is_empty() {
                assert!(start.elapsed() < WAIT, "nothing written");
                thread::sleep(Duration::from_millis(2));
            }
            step.at("dropping");
            let dropped = Instant::now();
            drop(conversion);
            assert!(dropped.elapsed() >= GRACE + REAP && is_alive(&pid) && files(&cache).is_empty());
            assert_eq!(registry.lock().running.len(), 1);
            assert!(Command::new("/bin/kill").args(["-KILL", &pid]).status().unwrap().success());
            // The next spawns take it out, once it is gone.
            step.at("spawning again");
            let start = Instant::now();
            while registry.lock().running.values().any(|t| t.left) {
                assert!(start.elapsed() < WAIT, "never reaped");
                drop(registry.spawn(&mut Command::new("/usr/bin/true"), None).map(|(_, out, err)| (out, err)));
                thread::sleep(Duration::from_millis(20));
            }
        });
    }

    #[test]
    fn an_encoder_is_asked_to_end_before_it_is_killed() {
        watched(|step| {
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let asked = dir.path().join("ffmpeg.asked");
            let obeys = "trap 'echo > \"$0.asked\"; exit 255' TERM; printf part > \"$out\"; while :; do sleep 0.05; done";
            let deaf = "trap '' TERM; printf part > \"$out\"; exec /bin/sleep 600";
            for (body, hears) in [(obeys, true), (deaf, false)] {
                for quitting in [false, true] {
                    step.at(format!("heard: {hears}, quitting: {quitting}"));
                    let registry: &'static Registry = Box::leak(Box::new(Registry::new()));
                    let tools = fake(dir.path(), body);
                    let conversion = Conversion::start_in(registry, &tools, &fixture("vp9_opus.webm"), &cache).unwrap();
                    let pid = pid(&conversion);
                    let start = Instant::now();
                    while files(&cache).is_empty() {
                        assert!(start.elapsed() < WAIT, "nothing written");
                        thread::sleep(Duration::from_millis(2));
                    }
                    if quitting {
                        registry.stop_all();
                    } else {
                        drop(conversion);
                    }
                    assert!(!is_alive(&pid) && files(&cache).is_empty(), "heard: {hears}, quitting: {quitting}");
                    assert_eq!(std::fs::remove_file(&asked).is_ok(), hears, "quitting: {quitting}");
                }
            }
        });
    }

    #[test]
    fn stopping_all_kills_deletes_and_lets_nothing_start() {
        watched(|_| {
            let registry: &'static Registry = Box::leak(Box::new(Registry::new()));
            let dir = tempfile::tempdir().unwrap();
            let cache = cache(dir.path());
            let tools = fake(dir.path(), "printf part > \"$out\"; exec /bin/sleep 600");
            let source = fixture("vp9_opus.webm");
            let mut conversion = Conversion::start_in(registry, &tools, &source, &cache).unwrap();
            let pid = pid(&conversion);
            let start = Instant::now();
            while files(&cache).is_empty() {
                assert!(start.elapsed() < WAIT, "nothing written");
                thread::sleep(Duration::from_millis(2));
            }
            registry.stop_all();
            assert!(!is_alive(&pid) && files(&cache).is_empty());
            // No second attempt in software either.
            assert!(matches!(finish(&mut conversion), Progress::Failed(_)));
            assert!(Conversion::start_in(registry, &tools, &source, &cache).is_err());
            assert!(registry.spawn(&mut Command::new("/usr/bin/true"), None).is_err());
            assert!(files(&cache).is_empty());
        });
    }
}
