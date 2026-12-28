//! Thumbnails and metadata of audio and video files, read by AVFoundation.
//!
//! Safe on any thread: every object is local to the call, inside its own autorelease pool.

use std::fs::File;
use std::path::Path;
use std::ptr::NonNull;
use std::time::Duration;

use image::RgbaImage;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_av_foundation::{
    AVAsset, AVAssetImageGenerator, AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput,
    AVAssetTrack, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo, AVURLAsset,
};
use objc2_avf_audio::{
    AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey, AVLinearPCMIsFloatKey,
    AVLinearPCMIsNonInterleaved,
};
use objc2_core_foundation::CGAffineTransform;
use objc2_core_graphics::CGImage;
use objc2_core_media::CMTime;
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};

use super::ffmpeg::{self, Tools};
use super::read_or_fall_back;
use crate::formats::DecodeError;
use crate::media::peaks::{Peaks, WAVEFORM_SIZE, draw_waveform};
use crate::system_image::to_rgba;

const FRAME_TIME_CAP: Duration = Duration::from_secs(3);
const NO_SOUND: &str = "Ce fichier ne contient pas de piste audio";
pub(super) const UNREADABLE: &str = "Fichier multimédia illisible ou incomplet";
/// `kAudioFormatLinearPCM`.
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");

type Picture = (RgbaImage, Option<Duration>);
type Read = Result<Picture, Refused>;

/// Why AVFoundation gave nothing.
pub enum Refused {
    /// No track could be opened: not a format macOS reads.
    ByMacos,
    Failed(DecodeError),
}

pub(super) fn unreadable() -> DecodeError {
    DecodeError::Media(UNREADABLE.into())
}

fn failed(message: &str) -> Refused {
    Refused::Failed(DecodeError::Media(message.into()))
}

struct Asset {
    asset: Retained<AVURLAsset>,
    video: Option<Retained<AVAssetTrack>>,
    audio: Option<Retained<AVAssetTrack>>,
}

fn open(path: &Path) -> Result<Asset, Refused> {
    // AVFoundation says the same of a missing file and of an unknown format.
    File::open(path).map_err(|e| Refused::Failed(e.into()))?;
    let url = NSURL::from_file_path(path).ok_or(Refused::ByMacos)?;
    let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) };
    // SAFETY: AVFoundation's media type constants are never null on macOS.
    let (video, audio) = unsafe { (AVMediaTypeVideo, AVMediaTypeAudio) };
    let video = first_track(&asset, video.ok_or(Refused::ByMacos)?);
    let audio = first_track(&asset, audio.ok_or(Refused::ByMacos)?);
    if video.is_none() && audio.is_none() {
        return Err(Refused::ByMacos);
    }
    Ok(Asset { asset, video, audio })
}

/// The synchronous call: deprecated, but this thread has nothing else to do while it loads.
#[allow(deprecated)]
fn first_track(asset: &AVAsset, kind: &AVMediaType) -> Option<Retained<AVAssetTrack>> {
    unsafe { asset.tracksWithMediaType(kind) }.firstObject()
}

impl Asset {
    fn duration(&self) -> Option<Duration> {
        let seconds = unsafe { self.asset.duration().seconds() };
        Duration::try_from_secs_f64(seconds).ok().filter(|d| !d.is_zero())
    }
}

/// The size of the track once its rotation is applied.
fn displayed_size(track: &AVAssetTrack) -> (u32, u32) {
    let (size, t) = unsafe { (track.naturalSize(), track.preferredTransform()) };
    let width = (t.a * size.width + t.c * size.height).abs();
    let height = (t.b * size.width + t.d * size.height).abs();
    (width.round() as u32, height.round() as u32)
}

/// Displayed size of the first video stream, or the waveform size when there is none.
pub fn video_dimensions(path: &Path) -> Result<(u32, u32), DecodeError> {
    read_or_fall_back(path, ffmpeg::find, || own_dimensions(path), |tools| {
        Ok(ffmpeg::probe(tools, path)?.video.map_or(WAVEFORM_SIZE, |v| v.size))
    })
}

/// One representative frame, upright and opaque, with the media duration.
pub fn video_frame(path: &Path) -> Result<Picture, DecodeError> {
    read_or_fall_back(path, ffmpeg::find, || own_frame(path), |tools| {
        let probe = ffmpeg::probe(tools, path)?;
        if probe.video.is_none() {
            return envelope_by_ffmpeg(tools, path, &probe);
        }
        let at = probe.duration.map_or(Duration::ZERO, frame_time);
        Ok((ffmpeg::frame(tools, path, at)?, probe.duration))
    })
}

/// Peak envelope of an audio file as a transparent image of [`WAVEFORM_SIZE`].
pub fn waveform(path: &Path) -> Result<Picture, DecodeError> {
    read_or_fall_back(path, ffmpeg::find, || own_waveform(path), |tools| {
        envelope_by_ffmpeg(tools, path, &ffmpeg::probe(tools, path)?)
    })
}

fn envelope_by_ffmpeg(tools: &Tools, path: &Path, probe: &ffmpeg::Probe) -> Result<Picture, DecodeError> {
    if probe.audio.is_none() {
        return Err(DecodeError::Media(NO_SOUND.into()));
    }
    let mut peaks = Peaks::default();
    ffmpeg::samples(tools, path, |samples| peaks.add(samples.iter().copied()))?;
    Ok((draw_waveform(&peaks.finish()), probe.duration))
}

fn frame_time(duration: Duration) -> Duration {
    (duration / 10).min(FRAME_TIME_CAP)
}

fn own_dimensions(path: &Path) -> Result<(u32, u32), Refused> {
    autoreleasepool(|_| match open(path)?.video.as_deref().map_or(WAVEFORM_SIZE, displayed_size) {
        (0, _) | (_, 0) => Err(failed("Dimensions de vidéo inconnues")),
        size => Ok(size),
    })
}

pub(super) fn own_frame(path: &Path) -> Read {
    autoreleasepool(|_| {
        let asset = open(path)?;
        if asset.video.is_none() {
            return envelope(&asset);
        }
        let duration = asset.duration();
        let target = duration.map_or(Duration::ZERO, frame_time);
        let generator = unsafe { AVAssetImageGenerator::assetImageGeneratorWithAsset(&asset.asset) };
        unsafe {
            generator.setAppliesPreferredTrackTransform(true);
            generator.setRequestedTimeToleranceBefore(time(Duration::ZERO));
            generator.setRequestedTimeToleranceAfter(time(Duration::ZERO));
        }
        // Some clips cannot seek (single frame, odd index): the first frame is better than none.
        let image = frame_at(&generator, target)
            .or_else(|| frame_at(&generator, Duration::ZERO))
            .ok_or_else(|| failed("Aucune image lisible dans cette vidéo"))?;
        Ok((opaque(&image).ok_or_else(|| failed("Image vidéo inattendue"))?, duration))
    })
}

pub(super) fn time(at: Duration) -> CMTime {
    unsafe { CMTime::new(i64::try_from(at.as_micros()).unwrap_or(i64::MAX), 1_000_000) }
}

/// The synchronous call: deprecated, but it needs neither a block nor a run loop.
#[allow(deprecated)]
fn frame_at(generator: &AVAssetImageGenerator, at: Duration) -> Option<Retained<CGImage>> {
    unsafe { generator.copyCGImageAtTime_actualTime_error(time(at), std::ptr::null_mut()) }
        .inspect_err(|e| log::debug!("no frame at {at:?}: {e}"))
        .ok()
}

fn opaque(image: &CGImage) -> Option<RgbaImage> {
    let size = (u32::try_from(CGImage::width(Some(image))).ok()?, u32::try_from(CGImage::height(Some(image))).ok()?);
    let identity = CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: 0.0, ty: 0.0 };
    let mut frame = to_rgba(image, size, size, identity)?;
    frame.pixels_mut().for_each(|pixel| pixel.0[3] = 255);
    Some(frame)
}

pub(super) fn own_waveform(path: &Path) -> Read {
    autoreleasepool(|_| envelope(&open(path)?))
}

fn envelope(asset: &Asset) -> Read {
    let Some(track) = &asset.audio else {
        return Err(failed(NO_SOUND));
    };
    let (reader, output) = pcm_reader(&asset.asset, track).ok_or_else(|| Refused::Failed(unreadable()))?;
    let mut peaks = Peaks::default();
    let mut bytes = Vec::new();
    // One pool per buffer, or a long file piles them all up.
    while autoreleasepool(|_| add_next(&output, &mut bytes, &mut peaks)) {}
    if unsafe { reader.status() } == AVAssetReaderStatus::Failed {
        // What was read before the damage is still drawn.
        log::warn!("sound only partly read: {:?}", unsafe { reader.error() });
        if peaks.is_empty() {
            return Err(Refused::Failed(unreadable()));
        }
    }
    Ok((draw_waveform(&peaks.finish()), asset.duration()))
}

/// A started reader giving `track` as interleaved 32-bit little-endian floats.
fn pcm_reader(
    asset: &AVAsset,
    track: &AVAssetTrack,
) -> Option<(Retained<AVAssetReader>, Retained<AVAssetReaderTrackOutput>)> {
    // SAFETY: AVFAudio's setting keys are never null on macOS.
    let keys: [&NSString; 5] = unsafe {
        [
            AVFormatIDKey?,
            AVLinearPCMBitDepthKey?,
            AVLinearPCMIsFloatKey?,
            AVLinearPCMIsBigEndianKey?,
            AVLinearPCMIsNonInterleaved?,
        ]
    };
    let values = [
        NSNumber::new_u32(LINEAR_PCM),
        NSNumber::new_u32(32),
        NSNumber::new_bool(true),
        NSNumber::new_bool(false),
        NSNumber::new_bool(false),
    ];
    let values: [&AnyObject; 5] = std::array::from_fn(|i| -> &AnyObject { &values[i] });
    let settings = NSDictionary::from_slices(&keys, &values);
    let reader = unsafe { AVAssetReader::initWithAsset_error(AVAssetReader::alloc(), asset) }.ok()?;
    let output = unsafe {
        AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(track, Some(&settings))
    };
    // Adding an output the reader cannot take raises an exception, which would abort.
    if !unsafe { reader.canAddOutput(&output) } {
        return None;
    }
    unsafe { reader.addOutput(&output) };
    unsafe { reader.startReading() }.then_some((reader, output))
}

/// Adds the next decoded buffer to `peaks`; false once the reader has nothing more.
fn add_next(output: &AVAssetReaderTrackOutput, bytes: &mut Vec<u8>, peaks: &mut Peaks) -> bool {
    let Some(sample) = (unsafe { output.copyNextSampleBuffer() }) else { return false };
    let Some(block) = (unsafe { sample.data_buffer() }) else { return true };
    bytes.resize(unsafe { block.data_length() }, 0);
    let Some(start) = NonNull::new(bytes.as_mut_ptr()) else { return true };
    // SAFETY: `bytes` holds exactly the length asked for.
    if bytes.is_empty() {
        return true;
    }
    match unsafe { block.copy_data_bytes(0, bytes.len(), start.cast()) } {
        0 => peaks.add(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b))),
        status => log::warn!("a buffer of sound was not copied: error {status}"),
    }
    true
}

#[cfg(test)]
pub(crate) mod fixtures {
    /// The containers this OS reads, all holding the same picture.
    pub const READ: &[&str] = &["h264_aac.mp4", "h265_aac.mov", "h264_aac.mkv", "av1_opus.webm", "vp9_opus.webm"];
    /// A file the video reader opens and finds only sound in.
    pub const SOUND_ONLY: &str = "sound_only.mp4";
    pub const SOUNDS: &[&str] = &["tone.wav", "tone.mp3", "tone.ogg", "audio_only.mkv"];
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::macos::ffmpeg::tests::make;
    use crate::media::macos::watch::watched;
    use crate::media::fixture;

    const VP9: [&str; 8] =
        ["-f", "lavfi", "-i", "color=c=red:s=160x90:r=30:d=1", "-c:v", "libvpx-vp9", "-pix_fmt", "yuv420p"];

    #[test]
    fn a_picture_macos_cannot_decode_comes_from_ffmpeg() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vp9.mp4");
            make(&VP9, &path);
            assert!(matches!(own_frame(&path), Err(Refused::Failed(DecodeError::Media(_)))));
            let (image, duration) = video_frame(&path).unwrap();
            assert_eq!(image.dimensions(), (160, 90));
            let [r, g, b, a] = image.get_pixel(80, 45).0;
            assert!(r > 200 && g < 60 && b < 60 && a == 255, "{:?}", [r, g, b, a]);
            assert!(duration.is_some());
            assert_eq!(video_dimensions(&path).unwrap(), (160, 90));
        });
    }

    #[test]
    fn any_file_name_reaches_ffmpeg_as_a_file() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            for name in ["-y.mkv", "a:b.mkv", "100% %d.mkv", "l'été.mkv", "concat:x|y.mkv", "http:x.webm"] {
                let path = dir.path().join(name);
                let source = if name.ends_with("webm") { "vp9_opus.webm" } else { "h264_aac.mkv" };
                std::fs::copy(fixture(source), &path).unwrap();
                assert_eq!(video_frame(&path).unwrap().0.dimensions(), (160, 90), "{name}");
                assert_eq!(waveform(&path).unwrap().0.dimensions(), WAVEFORM_SIZE, "{name}");
            }
        });
    }

    #[test]
    fn wide_pixels_and_rotation_match_what_is_announced() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let wide = dir.path().join("wide.mkv");
            make(&["-f", "lavfi", "-i", "color=s=160x90:d=0.2,setsar=2", "-c:v", "libx264"], &wide);
            let turned = dir.path().join("turned.mkv");
            make(&["-display_rotation", "-90", "-i", wide.to_str().unwrap(), "-c", "copy"], &turned);
            // Fractions of a pixel: 872.7 wide, 1166.7 tall.
            let fraction = |name: &str, source: &str| {
                let path = dir.path().join(name);
                make(&["-f", "lavfi", "-i", source, "-c:v", "libx264"], &path);
                path
            };
            let broad = fraction("broad.mkv", "color=s=720x576:d=0.2,setsar=40/33");
            let narrow = fraction("narrow.mkv", "color=s=1000x500:d=0.2,setsar=3/7");
            for (path, size) in [(wide, (320, 90)), (turned, (90, 320)), (broad, (873, 576)), (narrow, (1000, 1167))] {
                assert_eq!(video_dimensions(&path).unwrap(), size);
                assert_eq!(video_frame(&path).unwrap().0.dimensions(), size);
            }
        });
    }

    #[test]
    fn prores_is_decoded() {
        watched(|_| {
            let (image, _) = crate::media::reader::video_frame(&fixture("prores.mov")).unwrap();
            assert_eq!(image.dimensions(), (160, 90));
            let [r, g, b, a] = image.get_pixel(80, 45).0;
            assert!(r > 200 && g < 60 && b < 60 && a == 255, "{:?}", [r, g, b, a]);
        });
    }

    #[test]
    fn only_a_format_without_any_track_is_refused_by_macos() {
        watched(|_| {
            for name in ["h264_aac.mkv", "audio_only.mkv", "av1_opus.webm", "vp9_opus.webm"] {
                assert!(matches!(own_frame(&fixture(name)), Err(Refused::ByMacos)), "{name}");
            }
            let missing = own_frame(&fixture("missing.mp4"));
            assert!(matches!(missing, Err(Refused::Failed(DecodeError::Io(_)))));
            assert!(matches!(own_waveform(&fixture("steps.mp4")), Err(Refused::Failed(_))));
        });
    }

    #[test]
    fn a_file_rewritten_and_renamed_while_read_only_ends_the_reading() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("a.wav");
            std::fs::copy(fixture("tone.wav"), &path).unwrap();
            let asset = open(&path).ok().expect("opens");
            let track = asset.audio.as_deref().expect("has sound");
            let (_reader, output) = pcm_reader(&asset.asset, track).expect("reads");
            std::fs::write(&path, b"rewritten by a render tool").unwrap();
            std::fs::rename(&path, dir.path().join("b.wav")).unwrap();
            let (mut bytes, mut peaks) = (Vec::new(), Peaks::default());
            while add_next(&output, &mut bytes, &mut peaks) {}
        });
    }

    fn dominant(image: &RgbaImage, x: u32, y: u32) -> char {
        match image.get_pixel(x, y).0 {
            [r, g, b, _] if r > 180 && g < 80 && b < 80 => 'r',
            [r, g, b, _] if b > 180 && r < 80 && g < 80 => 'b',
            [r, g, b, _] if g > 80 && r < 80 && b < 80 => 'g',
            _ => '?',
        }
    }

    #[test]
    fn half_turns_three_quarter_turns_and_mirrors_are_applied() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let source = fixture("h264_aac.mp4");
            // Stored: red on the left, blue on the right, a green band on top. Points are (x, y, colour).
            let cases = [
                ("-display_rotation", "180", (160, 90), [(40, 30, 'b'), (120, 30, 'r'), (80, 86, 'g')]),
                ("-display_rotation", "90", (90, 160), [(60, 20, 'b'), (60, 140, 'r'), (4, 80, 'g')]),
                ("-display_hflip", "", (160, 90), [(40, 60, 'b'), (120, 60, 'r'), (80, 4, 'g')]),
            ];
            for (option, value, size, points) in cases {
                let path = dir.path().join(format!("turned{value}.mp4"));
                let mut args = vec![option];
                args.extend((!value.is_empty()).then_some(value));
                args.extend(["-i", source.to_str().unwrap(), "-c", "copy"]);
                make(&args, &path);
                let (image, _) = own_frame(&path).ok().expect("macOS reads it");
                assert_eq!((image.dimensions(), own_dimensions(&path).ok()), (size, Some(size)), "{option} {value}");
                for (x, y, colour) in points {
                    assert_eq!(dominant(&image, x, y), colour, "{option} {value} at {x},{y}");
                }
            }
        });
    }

    /// Red after two green frames, three seconds long, with the index at the front.
    fn late_red(path: &Path) {
        let filter = "color=c=red:s=160x90:r=30:d=3,drawbox=w=iw:h=ih:color=green:t=fill:enable='lt(n,2)',\
                      noise=alls=12:allf=t";
        let args = ["-f", "lavfi", "-i", filter, "-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "90", "-bf", "0"];
        make(&[&args[..], &["-movflags", "+faststart"]].concat(), path);
    }

    #[test]
    fn the_picture_is_not_the_first_one() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("late.mp4");
            late_red(&path);
            let (image, _) = own_frame(&path).ok().expect("macOS reads it");
            assert_eq!(dominant(&image, 80, 45), 'r');
        });
    }

    #[test]
    fn a_clip_cut_before_the_tenth_gives_its_first_picture() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cut.mp4");
            late_red(&path);
            let bytes = std::fs::read(&path).unwrap();
            // The tenth is frame 9 of 90: keep the header and about four frames.
            std::fs::write(&path, &bytes[..bytes.len() / 20]).unwrap();
            let (image, _) = own_frame(&path).ok().expect("the first picture");
            assert_eq!(dominant(&image, 80, 45), 'g');
        });
    }

    #[test]
    fn ffmpeg_takes_the_tenth_and_falls_back_to_the_first_picture() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("late.mkv");
            late_red(&path);
            assert_eq!(dominant(&video_frame(&path).unwrap().0, 80, 45), 'r');
            let tools = ffmpeg::find().expect("FFmpeg is needed");
            let past_the_end = ffmpeg::frame(&tools, &path, Duration::from_secs(60)).unwrap();
            assert_eq!(dominant(&past_the_end, 80, 45), 'g');
        });
    }

    #[test]
    fn a_video_with_a_track_of_no_size_gets_it_from_ffmpeg() {
        watched(|_| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sizeless.mp4");
            let mut bytes = std::fs::read(fixture("h264_aac.mp4")).unwrap();
            let tracks: Vec<usize> = (4..bytes.len() - 4).filter(|&i| &bytes[i..i + 4] == b"tkhd").collect();
            for name in tracks {
                // Width and height close the box.
                let size = u32::from_be_bytes(bytes[name - 4..name].try_into().unwrap()) as usize;
                bytes[name - 4 + size - 8..name - 4 + size].fill(0);
            }
            std::fs::write(&path, bytes).unwrap();
            assert!(matches!(own_dimensions(&path), Err(Refused::Failed(DecodeError::Media(_)))));
            assert_eq!(video_dimensions(&path).unwrap(), (160, 90));
        });
    }
}
