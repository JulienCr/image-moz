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

use crate::formats::DecodeError;
use crate::media::peaks::{Peaks, WAVEFORM_SIZE, draw_waveform};
use crate::system_image::to_rgba;

const FRAME_TIME_CAP: Duration = Duration::from_secs(3);
pub(super) const UNREADABLE: &str = "Fichier multimédia illisible ou incomplet";
/// `kAudioFormatLinearPCM`.
const LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");

type Read = Result<(RgbaImage, Option<Duration>), Refused>;

/// Why AVFoundation gave nothing.
pub enum Refused {
    /// No track could be opened: not a format macOS reads.
    ByMacos,
    Failed(DecodeError),
}

impl From<Refused> for DecodeError {
    fn from(refused: Refused) -> Self {
        match refused {
            Refused::ByMacos => unreadable(),
            Refused::Failed(e) => e,
        }
    }
}

fn unreadable() -> DecodeError {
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
pub fn video_dimensions(path: &Path) -> Result<(u32, u32), Refused> {
    autoreleasepool(|_| Ok(open(path)?.video.as_deref().map_or(WAVEFORM_SIZE, displayed_size)))
}

/// One representative frame, upright and opaque, with the media duration.
pub fn video_frame(path: &Path) -> Read {
    autoreleasepool(|_| {
        let asset = open(path)?;
        if asset.video.is_none() {
            return envelope(&asset);
        }
        let duration = asset.duration();
        let target = duration.map_or(Duration::ZERO, |d| (d / 10).min(FRAME_TIME_CAP));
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

/// Peak envelope of an audio file as a transparent image of [`WAVEFORM_SIZE`].
pub fn waveform(path: &Path) -> Read {
    autoreleasepool(|_| envelope(&open(path)?))
}

fn envelope(asset: &Asset) -> Read {
    let Some(track) = &asset.audio else {
        return Err(failed("Ce fichier ne contient pas de piste audio"));
    };
    let (reader, output) = pcm_reader(&asset.asset, track).ok_or_else(|| Refused::Failed(unreadable()))?;
    let mut peaks = Peaks::default();
    let mut bytes = Vec::new();
    // One pool per buffer, or a long file piles them all up.
    while autoreleasepool(|_| add_next(&output, &mut bytes, &mut peaks)) {}
    if peaks.is_empty() && unsafe { reader.status() } == AVAssetReaderStatus::Failed {
        return Err(Refused::Failed(unreadable()));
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
    if !bytes.is_empty() && unsafe { block.copy_data_bytes(0, bytes.len(), start.cast()) } == 0 {
        peaks.add(bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)));
    }
    true
}

#[cfg(test)]
pub(crate) mod fixtures {
    /// The containers this OS reads, all holding the same picture.
    pub const READ: &[&str] = &["h264_aac.mp4", "h265_aac.mov"];
    /// A file the video reader opens and finds only sound in.
    pub const SOUND_ONLY: &str = "tone.wav";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::fixture;

    #[test]
    fn prores_is_decoded() {
        let (image, _) = crate::media::reader::video_frame(&fixture("prores.mov")).unwrap();
        assert_eq!(image.dimensions(), (160, 90));
        let [r, g, b, a] = image.get_pixel(80, 45).0;
        assert!(r > 200 && g < 60 && b < 60 && a == 255, "{:?}", [r, g, b, a]);
    }

    #[test]
    fn only_a_format_without_any_track_is_refused_by_macos() {
        for name in ["h264_aac.mkv", "audio_only.mkv", "av1_opus.webm", "vp9_opus.webm"] {
            assert!(matches!(video_frame(&fixture(name)), Err(Refused::ByMacos)), "{name}");
        }
        let missing = video_frame(&fixture("missing.mp4"));
        assert!(matches!(missing, Err(Refused::Failed(DecodeError::Io(_)))));
        assert!(matches!(waveform(&fixture("steps.mp4")), Err(Refused::Failed(_))));
    }

    #[test]
    fn a_file_rewritten_and_renamed_while_read_only_ends_the_reading() {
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
    }
}
