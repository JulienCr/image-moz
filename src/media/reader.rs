//! Thumbnails and metadata of audio and video files, decoded with an `IMFSourceReader`.

use std::path::Path;
use std::time::Duration;

use image::{Rgba, RgbaImage};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFMediaType, IMFSample, IMFSourceReader, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_ROTATION, MF_PD_DURATION, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MFAudioFormat_Float, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromByteStream, MFMediaType_Audio, MFMediaType_Video, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantToUInt64};
use windows::core::GUID;

use super::{MfSession, open_byte_stream};
use crate::formats::DecodeError;

/// Size of the image drawn for an audio file, known without reading the file.
pub const WAVEFORM_SIZE: (u32, u32) = (1024, 512);

/// Mid-tone that stays legible on both the light and the dark tile backgrounds.
const WAVEFORM_COLOR: [u8; 3] = [84, 130, 210];
const FRAME_TIME_CAP: Duration = Duration::from_secs(3);
/// Frames decoded at most between the seek and the kept one.
const MAX_FRAMES: usize = 60;
/// Reads at most, so that a stream of empty ticks cannot spin forever.
const MAX_READS: usize = 600;
/// Samples (not frames) folded into one peak entry at first; doubled when the list grows.
const PEAK_CHUNK: usize = 512;
const PEAK_LIMIT: usize = 1 << 15;
const TICKS_PER_SECOND: u64 = 10_000_000;
const MF_E_INVALIDSTREAMNUMBER: u32 = 0xC00D_36B3;
const MISSING_CODEC_HRESULTS: [u32; 3] = [
    0xC00D_5212, // MF_E_TOPO_CODEC_NOT_FOUND
    0xC00D_36B4, // MF_E_INVALIDMEDIATYPE
    0xC00D_5213, // MF_E_TOPO_UNSUPPORTED
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stream {
    Video,
    Audio,
}

enum OpenError {
    /// The container holds no stream of the wanted kind.
    NoStream,
    Failed(DecodeError),
}

impl From<DecodeError> for OpenError {
    fn from(e: DecodeError) -> Self {
        OpenError::Failed(e)
    }
}

fn generic(e: &windows::core::Error) -> DecodeError {
    DecodeError::Media(format!(
        "Fichier multimédia illisible ou incomplet (erreur {:#010X})",
        e.code().0 as u32
    ))
}

impl From<windows::core::Error> for OpenError {
    fn from(e: windows::core::Error) -> Self {
        OpenError::Failed(generic(&e))
    }
}

const PRORES_CODES: [&str; 6] = ["apco", "apcs", "apcn", "apch", "ap4h", "ap4x"];

fn four_cc(guid: &GUID) -> String {
    let bytes = guid.data1.to_le_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic()) {
        bytes.iter().map(|&b| b as char).collect()
    } else {
        format!("{:#06X}", guid.data1)
    }
}

/// QuickTime tags reach us byte-swapped, so `apcn` shows up as `ncpa`.
fn codec_label(code: &str) -> String {
    let swapped: String = code.chars().rev().collect();
    match PRORES_CODES.iter().find(|c| **c == code || **c == swapped) {
        Some(prores) => format!("ProRes, {prores}"),
        None => code.to_owned(),
    }
}

/// The error for a stream whose codec cannot be used, naming the Store extension when one exists.
pub(crate) fn codec_error(subtype: &GUID, stream: Stream) -> DecodeError {
    let code = four_cc(subtype);
    if stream == Stream::Audio {
        return DecodeError::Media(format!("Codec audio non pris en charge ({})", codec_label(&code)));
    }
    match code.as_str() {
        "HEVC" | "HEVS" | "H265" | "HVC1" | "HEV1" => {
            DecodeError::MissingCodec("Extensions vidéo HEVC")
        }
        "AV01" => DecodeError::MissingCodec("Extension vidéo AV1"),
        "VP90" => DecodeError::MissingCodec("Extensions vidéo VP9"),
        _ => DecodeError::Media(format!("Codec vidéo non pris en charge ({})", codec_label(&code))),
    }
}

/// Where the decoded RGB32 frames sit in memory.
#[derive(Clone, Copy, Debug)]
struct Geometry {
    width: u32,
    height: u32,
    stride: i32,
    /// Visible part of the buffer: x, y, width, height.
    crop: (u32, u32, u32, u32),
}

impl Geometry {
    fn displayed(&self) -> (u32, u32) {
        let (_, _, w, h) = self.crop;
        (w, h)
    }
}

fn geometry(reader: &IMFSourceReader) -> windows::core::Result<Geometry> {
    let current = unsafe { reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)? };
    let packed = unsafe { current.GetUINT64(&MF_MT_FRAME_SIZE)? };
    let (width, height) = ((packed >> 32) as u32, packed as u32);
    let stride = unsafe { current.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map_or(width as i32 * 4, |s| s as i32);
    let crop = aperture(&current).filter(|&(x, y, w, h)| x + w <= width && y + h <= height);
    Ok(Geometry {
        width,
        height,
        stride,
        crop: crop.unwrap_or((0, 0, width, height)),
    })
}

/// `MFVideoArea`: two offsets (fraction u16, value i16) then the size (i32 x 2).
fn aperture(media_type: &IMFMediaType) -> Option<(u32, u32, u32, u32)> {
    let mut blob = [0u8; 16];
    unsafe { media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, None).ok()? };
    let int = |at: usize| i16::from_le_bytes([blob[at], blob[at + 1]]);
    let size = |at: usize| i32::from_le_bytes(blob[at..at + 4].try_into().unwrap());
    let (x, y) = (int(2), int(6));
    let (w, h) = (size(8), size(12));
    (x >= 0 && y >= 0 && w > 0 && h > 0).then_some((x as u32, y as u32, w as u32, h as u32))
}

struct Source {
    reader: IMFSourceReader,
    stream: u32,
    native: IMFMediaType,
    duration: Option<Duration>,
}

/// Media Foundation must be started on the calling thread before any call below.
fn session() -> Result<MfSession, DecodeError> {
    MfSession::new().map_err(|e| generic(&e))
}

fn open(path: &Path, kind: Stream) -> Result<Source, OpenError> {
    let bytes = open_byte_stream(path)?;
    let mut attributes: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attributes, 2)? };
    let attributes = attributes.ok_or(DecodeError::Unsupported)?;
    if kind == Stream::Video {
        // Low latency stops the decoder from queueing frames on every core: 2 to 3 times less memory in 4K.
        unsafe {
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
        }
    }
    let reader = unsafe { MFCreateSourceReaderFromByteStream(&bytes, &attributes)? };
    let stream = match kind {
        Stream::Video => MF_SOURCE_READER_FIRST_VIDEO_STREAM.0,
        Stream::Audio => MF_SOURCE_READER_FIRST_AUDIO_STREAM.0,
    } as u32;
    unsafe { reader.SetStreamSelection(0xFFFF_FFFE, false)? };
    let native = unsafe {
        reader.SetStreamSelection(stream, true).and_then(|()| reader.GetNativeMediaType(stream, 0))
    }
    .map_err(|e| {
        if e.code().0 as u32 == MF_E_INVALIDSTREAMNUMBER { OpenError::NoStream } else { e.into() }
    })?;
    let wanted = unsafe { MFCreateMediaType()? };
    unsafe {
        let (major, sub) = match kind {
            Stream::Video => (MFMediaType_Video, MFVideoFormat_RGB32),
            Stream::Audio => (MFMediaType_Audio, MFAudioFormat_Float),
        };
        wanted.SetGUID(&MF_MT_MAJOR_TYPE, &major)?;
        wanted.SetGUID(&MF_MT_SUBTYPE, &sub)?;
    }
    if kind == Stream::Video {
        let (w, h) = native_display_size(&native);
        unsafe { wanted.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))? };
    }
    if let Err(e) = unsafe { reader.SetCurrentMediaType(stream, None, &wanted) } {
        return Err(unplayable(&native, kind, &e).into());
    }
    let duration = unsafe { reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION) }
        .ok()
        .and_then(|v| ticks_to_duration(&v));
    Ok(Source { reader, stream, native, duration })
}

fn ticks_to_duration(value: &PROPVARIANT) -> Option<Duration> {
    let ticks = unsafe { PropVariantToUInt64(value) }.ok().filter(|&t| t > 0)?;
    Some(Duration::new(ticks / TICKS_PER_SECOND, (ticks % TICKS_PER_SECOND) as u32 * 100))
}

/// Size the decoder should output: the visible aperture, swapped for a rotated video.
fn native_display_size(native: &IMFMediaType) -> (u32, u32) {
    let packed = unsafe { native.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    let (w, h) = aperture(native).map_or(((packed >> 32) as u32, packed as u32), |(_, _, w, h)| (w, h));
    match unsafe { native.GetUINT32(&MF_MT_VIDEO_ROTATION) }.unwrap_or(0) % 360 {
        90 | 270 => (h, w),
        _ => (w, h),
    }
}

/// A failure on a stream that opened fine: a codec problem when Windows says so.
fn unplayable(native: &IMFMediaType, kind: Stream, e: &windows::core::Error) -> DecodeError {
    if MISSING_CODEC_HRESULTS.contains(&(e.code().0 as u32))
        && let Ok(subtype) = unsafe { native.GetGUID(&MF_MT_SUBTYPE) }
    {
        return codec_error(&subtype, kind);
    }
    generic(e)
}

/// What is wrong with a file that Media Foundation refuses to play, in French.
pub(crate) fn failure_message(path: &Path) -> Option<String> {
    let _session = session().ok()?;
    for kind in [Stream::Video, Stream::Audio] {
        if let Err(OpenError::Failed(e)) = open(path, kind) {
            return Some(e.to_string());
        }
    }
    None
}

struct VideoSource {
    source: Source,
    geometry: Geometry,
}

fn open_video(path: &Path) -> Result<VideoSource, OpenError> {
    let source = open(path, Stream::Video)?;
    let geometry = geometry(&source.reader)?;
    Ok(VideoSource { source, geometry })
}

/// Displayed size of the first video stream, or the waveform size when there is none.
pub fn video_dimensions(path: &Path) -> Result<(u32, u32), DecodeError> {
    let _session = session()?;
    match open_video(path) {
        Ok(video) => Ok(video.geometry.displayed()),
        Err(OpenError::NoStream) => Ok(WAVEFORM_SIZE),
        Err(OpenError::Failed(e)) => Err(e),
    }
}

/// One representative frame, upright and opaque, with the media duration.
pub fn video_frame(path: &Path) -> Result<(RgbaImage, Option<Duration>), DecodeError> {
    let _session = session()?;
    let mut video = match open_video(path) {
        Ok(video) => video,
        Err(OpenError::NoStream) => return waveform(path),
        Err(OpenError::Failed(e)) => return Err(e),
    };
    let duration = video.source.duration;
    let target = duration.map_or(Duration::ZERO, |d| (d / 10).min(FRAME_TIME_CAP));
    let sample = match video.read_near(target)? {
        Some(sample) => sample,
        // Some clips cannot seek (single frame, odd index): the first frame is better than none.
        None => video
            .read_near(Duration::ZERO)?
            .ok_or_else(|| DecodeError::Media("Aucune image lisible dans cette vidéo".into()))?,
    };
    let image = video.to_image(&sample)?;
    drop(sample);
    release_in_background(video);
    Ok((image, duration))
}

/// Releasing a reader that decoded HEVC can stall for a second inside Media Foundation.
fn release_in_background(video: VideoSource) {
    struct Handoff(VideoSource);
    // SAFETY: the reader lives in the multithreaded apartment, so any MTA thread may release it.
    unsafe impl Send for Handoff {}
    impl Handoff {
        fn release(self) {
            drop(self.0);
        }
    }
    let handoff = Handoff(video);
    let _ = std::thread::Builder::new().name("media-release".into()).spawn(move || {
        let _session = MfSession::new();
        handoff.release();
    });
}

impl VideoSource {
    fn read_near(&mut self, target: Duration) -> Result<Option<IMFSample>, DecodeError> {
        let reader = &self.source.reader;
        let stream = self.source.stream;
        let target_ticks = target.as_nanos() as i64 / 100;
        let seek = || -> windows::core::Result<()> {
            let position = PROPVARIANT::from(target_ticks);
            unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &position) }
        };
        if let Err(e) = seek()
            && target_ticks > 0
        {
            log::debug!("seek failed: {e}");
            return Ok(None);
        }
        let mut kept = None;
        let mut frames = 0;
        for _ in 0..MAX_READS {
            let (mut flags, mut ts, mut sample) = (0u32, 0i64, None);
            let read = unsafe {
                reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))
            };
            if let Err(e) = read {
                if kept.is_some() {
                    break;
                }
                return Err(unplayable(&self.source.native, Stream::Video, &e));
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                self.geometry = geometry(reader).map_err(|e| generic(&e))?;
            }
            if let Some(sample) = sample {
                kept = Some(sample);
                frames += 1;
                if ts >= target_ticks || frames >= MAX_FRAMES {
                    break;
                }
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
        }
        Ok(kept)
    }

    fn to_image(&self, sample: &IMFSample) -> Result<RgbaImage, DecodeError> {
        let g = self.geometry;
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| generic(&e))?;
        let length = unsafe { buffer.GetCurrentLength() }.map_err(|e| generic(&e))? as usize;
        let (mut start, mut pitch) = (std::ptr::null_mut::<u8>(), g.stride);
        let two_d = windows::core::Interface::cast::<IMF2DBuffer>(&buffer).ok();
        let locked = match &two_d {
            Some(b) => unsafe { b.Lock2D(&mut start, &mut pitch) },
            None => unsafe { buffer.Lock(&mut start, None, None) },
        };
        locked.map_err(|e| generic(&e))?;
        let unlock = || unsafe {
            let _ = match &two_d {
                Some(b) => b.Unlock2D(),
                None => buffer.Unlock(),
            };
        };
        let rows = g.height as usize;
        let (row_bytes, stride) = (g.width as usize * 4, pitch.unsigned_abs() as usize);
        // A 2D buffer reports its unpadded length, so only the plain buffer can be checked against it.
        let short = two_d.is_none() && length < stride * rows.saturating_sub(1) + row_bytes;
        if start.is_null() || stride < row_bytes || short {
            unlock();
            return Err(DecodeError::Media("Image vidéo inattendue".into()));
        }
        // `Lock` gives the first byte in memory, which is the bottom row of a bottom-up image.
        let top = if two_d.is_none() && pitch < 0 {
            unsafe { start.add(pitch.unsigned_abs() as usize * (rows - 1)) }
        } else {
            start
        };
        let (cx, cy, cw, ch) = g.crop;
        let mut raw = Vec::with_capacity(cw as usize * ch as usize * 4);
        for y in cy..cy + ch {
            let row = unsafe {
                std::slice::from_raw_parts(
                    top.offset(y as isize * pitch as isize).add(cx as usize * 4),
                    cw as usize * 4,
                )
            };
            raw.extend(row.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]));
        }
        unlock();
        let image = RgbaImage::from_raw(cw, ch, raw)
            .ok_or_else(|| DecodeError::Media("Image vidéo inattendue".into()))?;
        Ok(image)
    }
}

/// Peak envelope of an audio file as a transparent image of [`WAVEFORM_SIZE`].
pub fn waveform(path: &Path) -> Result<(RgbaImage, Option<Duration>), DecodeError> {
    let _session = session()?;
    let source = match open(path, Stream::Audio) {
        Ok(source) => source,
        Err(OpenError::NoStream) => {
            return Err(DecodeError::Media("Ce fichier ne contient pas de piste audio".into()));
        }
        Err(OpenError::Failed(e)) => return Err(e),
    };
    let mut peaks = Peaks::default();
    loop {
        let (mut flags, mut sample) = (0u32, None);
        let read = unsafe {
            source.reader.ReadSample(source.stream, 0, None, Some(&mut flags), None, Some(&mut sample))
        };
        if let Err(e) = read {
            if peaks.is_empty() {
                return Err(unplayable(&source.native, Stream::Audio, &e));
            }
            break;
        }
        if let Some(sample) = sample {
            peaks.add_sample(&sample)?;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
    }
    Ok((draw_waveform(&peaks.finish()), source.duration))
}

/// Running (min, max) over fixed-size runs of samples, compacted as the file grows.
struct Peaks {
    runs: Vec<(f32, f32)>,
    run_len: usize,
    open: (f32, f32),
    filled: usize,
}

impl Default for Peaks {
    fn default() -> Self {
        Self { runs: Vec::new(), run_len: PEAK_CHUNK, open: (0.0, 0.0), filled: 0 }
    }
}

impl Peaks {
    fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.filled == 0
    }

    fn add_sample(&mut self, sample: &IMFSample) -> Result<(), DecodeError> {
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }.map_err(|e| generic(&e))?;
        let (mut data, mut length) = (std::ptr::null_mut::<u8>(), 0u32);
        unsafe { buffer.Lock(&mut data, None, Some(&mut length)) }.map_err(|e| generic(&e))?;
        if !data.is_null() {
            let bytes = unsafe { std::slice::from_raw_parts(data, length as usize) };
            self.add(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
        }
        unsafe {
            let _ = buffer.Unlock();
        }
        Ok(())
    }

    fn add(&mut self, samples: impl Iterator<Item = f32>) {
        for value in samples.filter(|v| v.is_finite()) {
            let value = value.clamp(-1.0, 1.0);
            self.open = if self.filled == 0 { (value, value) } else { (self.open.0.min(value), self.open.1.max(value)) };
            self.filled += 1;
            if self.filled == self.run_len {
                self.close_run();
            }
        }
    }

    fn close_run(&mut self) {
        self.runs.push(self.open);
        self.filled = 0;
        if self.runs.len() >= PEAK_LIMIT {
            self.runs = self.runs.chunks(2).map(|p| p.iter().fold(p[0], |a, b| (a.0.min(b.0), a.1.max(b.1)))).collect();
            self.run_len *= 2;
        }
    }

    fn finish(mut self) -> Vec<(f32, f32)> {
        if self.filled > 0 {
            self.close_run();
        }
        self.runs
    }
}

/// Mirrored bars, one per column; a thin line stays at the centre where it is silent.
fn draw_waveform(runs: &[(f32, f32)]) -> RgbaImage {
    let (width, height) = WAVEFORM_SIZE;
    let [r, g, b] = WAVEFORM_COLOR;
    // Same colour at alpha 0, so that scaling the image down does not darken the edges.
    let mut image = RgbaImage::from_pixel(width, height, Rgba([r, g, b, 0]));
    let centre = height / 2;
    for x in 0..width {
        let first = x as usize * runs.len() / width as usize;
        let last = ((x as usize + 1) * runs.len() / width as usize).max(first + 1).min(runs.len());
        let peak = runs
            .get(first..last)
            .unwrap_or(&[])
            .iter()
            .fold(0.0f32, |acc, (lo, hi)| acc.max(lo.abs()).max(hi.abs()));
        let half = ((peak * (centre - 2) as f32).round() as u32).clamp(1, centre - 1);
        for y in centre - half..centre + half {
            image.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::fixture;
    use std::sync::mpsc;
    use windows::Win32::Media::MediaFoundation::{MFVideoFormat_AV1, MFVideoFormat_HEVC, MFVideoFormat_VP90};

    const RED: [u8; 3] = [255, 0, 0];
    const BLUE: [u8; 3] = [0, 0, 255];
    const GREEN: [u8; 3] = [0, 128, 0];

    fn is_close(image: &RgbaImage, (x, y): (u32, u32), expected: [u8; 3]) -> bool {
        let px = image.get_pixel(x, y).0;
        px[3] == 255 && (0..3).all(|i| (i32::from(px[i]) - i32::from(expected[i])).abs() <= 60)
    }

    /// Runs `f` on its own thread and fails the test instead of hanging with it.
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(30)).expect("media call did not finish")
    }

    type Frame = (RgbaImage, Option<Duration>);

    /// `None` when the machine lacks the Store codec, as the AVIF test does.
    fn frame_or_skip(name: &str) -> Option<Frame> {
        match video_frame(&fixture(name)) {
            Err(DecodeError::MissingCodec(codec)) => {
                eprintln!("skipped {name}: {codec}");
                None
            }
            other => Some(other.unwrap_or_else(|e| panic!("{name}: {e}"))),
        }
    }

    #[test]
    fn every_container_decodes_the_same_upright_picture() {
        for name in ["h264_aac.mp4", "h265_aac.mov", "av1_opus.webm", "h264_aac.mkv", "vp9_opus.webm"] {
            let Some((image, duration)) = frame_or_skip(name) else { continue };
            assert_eq!(image.dimensions(), (160, 90), "{name}");
            let seconds = duration.unwrap_or_default().as_secs_f32();
            assert!((0.9..1.2).contains(&seconds), "{name}: {duration:?}");
            assert!(is_close(&image, (40, 60), RED), "{name} left");
            assert!(is_close(&image, (120, 60), BLUE), "{name} right");
            assert!(is_close(&image, (80, 4), GREEN), "{name} top");
            // 90 lines is not a multiple of 16: the last ones must be picture, not padding.
            assert!(is_close(&image, (40, 89), RED), "{name} last row");
            assert!(is_close(&image, (120, 89), BLUE), "{name} last row");
            assert_eq!(video_dimensions(&fixture(name)).unwrap(), (160, 90), "{name}");
        }
    }

    #[test]
    fn rotation_metadata_is_applied_once() {
        let (image, _) = video_frame(&fixture("rot90.mp4")).unwrap();
        assert_eq!(image.dimensions(), (90, 160));
        assert_eq!(video_dimensions(&fixture("rot90.mp4")).unwrap(), (90, 160));
        assert!(is_close(&image, (30, 20), RED));
        assert!(is_close(&image, (30, 140), BLUE));
        assert!(is_close(&image, (86, 80), GREEN));
    }

    #[test]
    fn names_with_accents_and_url_characters_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("été #1 100% clip.mp4");
        std::fs::copy(fixture("h264_aac.mp4"), &path).unwrap();
        assert_eq!(video_frame(&path).unwrap().0.dimensions(), (160, 90));
    }

    #[test]
    fn a_video_container_without_video_gets_a_waveform() {
        let path = fixture("audio_only.mkv");
        assert_eq!(video_dimensions(&path).unwrap(), WAVEFORM_SIZE);
        let (image, duration) = video_frame(&path).unwrap();
        assert_eq!(image.dimensions(), WAVEFORM_SIZE);
        assert!(duration.is_some());
    }

    #[test]
    fn frame_comes_from_the_tenth_of_the_clip() {
        let (image, duration) = video_frame(&fixture("steps.mp4")).unwrap();
        assert!(duration.unwrap() >= Duration::from_millis(950));
        assert!(is_close(&image, (80, 45), RED));
    }

    #[test]
    fn missing_codec_names_the_store_extension() {
        let name = |guid| match codec_error(&guid, Stream::Video) {
            DecodeError::MissingCodec(name) => name,
            other => panic!("{other}"),
        };
        assert_eq!(name(MFVideoFormat_HEVC), "Extensions vidéo HEVC");
        assert_eq!(name(MFVideoFormat_AV1), "Extension vidéo AV1");
        assert_eq!(name(MFVideoFormat_VP90), "Extensions vidéo VP9");
        let prores = GUID::from_u128(u128::from(u32::from_le_bytes(*b"apcn")) << 96 | 0x0010_8000_00aa_0038_9b71);
        let message = codec_error(&prores, Stream::Video).to_string();
        assert!(message.contains("apcn"), "{message}");
    }

    #[test]
    fn prores_is_reported_or_decoded() {
        match video_frame(&fixture("prores.mov")) {
            Ok((image, _)) => assert_eq!(image.dimensions(), (160, 90)),
            Err(DecodeError::Media(message)) => assert!(message.contains("apcn"), "{message}"),
            Err(other) => panic!("{other}"),
        }
    }

    #[test]
    fn waveform_draws_loud_then_silent_halves() {
        for name in ["tone.wav", "tone.mp3", "tone.ogg"] {
            let (image, duration) = within(move || waveform(&fixture(name)).unwrap());
            assert_eq!(image.dimensions(), WAVEFORM_SIZE, "{name}");
            let seconds = duration.unwrap_or_default().as_secs_f32();
            assert!((0.9..1.3).contains(&seconds), "{name}: {duration:?}");
            let alpha = |x, y| image.get_pixel(x, y).0[3];
            assert_eq!(alpha(200, 230), 255, "{name}: loud part is a tall bar");
            assert_eq!(alpha(200, 150), 0, "{name}: but not full height");
            assert_eq!(alpha(850, 255), 255, "{name}: silence keeps a centre line");
            assert_eq!(alpha(850, 256), 255, "{name}");
            assert_eq!(alpha(850, 230), 0, "{name}");
            assert_eq!(alpha(0, 0), 0, "{name}: transparent background");
        }
    }

    #[test]
    fn silence_and_empty_input_still_draw_a_line() {
        for runs in [&[][..], &[(0.0, 0.0)][..]] {
            let image = draw_waveform(runs);
            for x in [0, 511, 1023] {
                let opaque: Vec<u32> = (0..WAVEFORM_SIZE.1).filter(|&y| image.get_pixel(x, y).0[3] == 255).collect();
                assert_eq!(opaque, [255, 256]);
            }
        }
    }

    #[test]
    fn peaks_stay_bounded_and_keep_the_loudest_sample() {
        let mut peaks = Peaks::default();
        let total = PEAK_CHUNK * PEAK_LIMIT * 3;
        peaks.add((0..total).map(|i| if i == total / 3 { 0.9 } else { 0.1 }));
        let runs = peaks.finish();
        assert!(runs.len() < PEAK_LIMIT);
        assert!(runs.iter().any(|r| r.1 == 0.9));
    }

    #[test]
    fn unreadable_files_are_errors_that_return() {
        let dir = tempfile::tempdir().unwrap();
        let junk = dir.path().join("junk.mp4");
        std::fs::write(&junk, b"definitely not a movie, just text pretending").unwrap();
        let empty = dir.path().join("empty.mkv");
        std::fs::write(&empty, b"").unwrap();
        let cut = dir.path().join("cut.mp4");
        let bytes = std::fs::read(fixture("h264_aac.mp4")).unwrap();
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        for path in [dir.path().join("missing.mp4"), junk, empty, cut] {
            let shown = path.clone();
            let outcome = within(move || (video_frame(&path).map(|_| ()), video_dimensions(&path).map(|_| ())));
            assert!(outcome.0.is_err() && outcome.1.is_err(), "{}", shown.display());
        }
        let junk_audio = dir.path().join("junk.mp3");
        std::fs::write(&junk_audio, [0x55u8; 4000]).unwrap();
        assert!(within(move || waveform(&junk_audio)).is_err());
    }

    #[test]
    fn truncated_streams_never_hang() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["h264_aac.mkv", "av1_opus.webm", "tone.wav", "tone.mp3", "tone.ogg"] {
            let bytes = std::fs::read(fixture(name)).unwrap();
            for cut in [bytes.len() / 3, bytes.len() * 3 / 4] {
                let path = dir.path().join(name);
                std::fs::write(&path, &bytes[..cut]).unwrap();
                let audio = name.starts_with("tone");
                within(move || if audio { waveform(&path).map(|_| ()) } else { video_frame(&path).map(|_| ()) }).ok();
            }
        }
    }

    #[test]
    fn an_open_reader_does_not_lock_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::copy(fixture("h264_aac.mp4"), &path).unwrap();
        let _session = session().unwrap();
        let video = open_video(&path).ok().expect("opens");
        std::fs::write(&path, b"rewritten by a render tool").unwrap();
        let moved = dir.path().join("b.mp4");
        std::fs::rename(&path, &moved).unwrap();
        drop(video);
    }
}
