//! The user's own FFmpeg, for what macOS does not read.

use std::ffi::{OsStr, OsString};
use std::io::{Cursor, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use image::{ImageFormat, ImageReader, Limits as ImageLimits, RgbaImage};
use serde::Deserialize;

use super::reader::unreadable;
use crate::formats::{DecodeError, MAX_PIXELS};
use crate::media::player::{LOAD_TIMEOUT, LOAD_TIMEOUT_MESSAGE};

const FOLDERS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// For an answer expected at once: a probe or one picture.
const QUICK: Limits = Limits { stall: LOAD_TIMEOUT, total: LOAD_TIMEOUT };
/// A whole sound: an hour of AAC decodes in 2 s on an M3, so 120 s leaves room for slow disks.
const LONG: Limits = Limits { stall: LOAD_TIMEOUT, total: Duration::from_secs(120) };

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
    #[allow(dead_code, reason = "read by the conversion, not written yet")]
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

/// A run of `tool` reading `path`, and nothing a file could point it to over the network.
fn command(tool: &Path, before: &[&OsStr], path: &Path) -> Command {
    let mut command = Command::new(tool);
    command.args(["-v", "error", "-protocol_whitelist", "file,crypto,data"]);
    command.args(before).arg("-i").arg(input(path));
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

/// Killed and waited for when dropped, whatever ended the run.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `command`, hands its output to `on` as it comes and says whether it succeeded. Past
/// `limits`, or when `on` fails or panics, the process is killed.
fn run(
    command: &mut Command,
    limits: Limits,
    mut on: impl FnMut(&[u8]) -> Result<(), DecodeError>,
) -> Result<bool, DecodeError> {
    let start = Instant::now();
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = Running(command.spawn()?);
    let (Some(stdout), Some(stderr)) = (child.0.stdout.take(), child.0.stderr.take()) else {
        return Err(unreadable());
    };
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
        if let Some(status) = child.0.try_wait()? {
            break status;
        }
        if start.elapsed() > limits.total {
            return Err(too_slow());
        }
        thread::sleep(Duration::from_millis(2));
    };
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

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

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
}
