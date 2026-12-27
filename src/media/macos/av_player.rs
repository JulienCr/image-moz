//! The `AVPlayer` of one file, behind a small Rust interface.
//!
//! Made and used on the player thread: the SDK marks what is called here `nonisolated`, and no
//! call waits for the main thread. AVFoundation answers on the main queue, so nothing loads and no
//! seek or end is reported unless the main run loop turns.

use std::path::Path;
use std::ptr::{NonNull, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use block2::RcBlock;
use eframe::egui::{Color32, ColorImage};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, ClassType, msg_send};
use objc2_av_foundation::{
    AVMediaTypeVideo, AVPlayer, AVPlayerActionAtItemEnd, AVPlayerItem,
    AVPlayerItemDidPlayToEndTimeNotification, AVPlayerItemStatus, AVPlayerItemVideoOutput,
    AVPlayerStatus, AVURLAsset,
};
use objc2_core_foundation::{CFString, CGAffineTransform};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{
    NSDictionary, NSNotification, NSNotificationCenter, NSNumber, NSString, NSURL, ns_string,
};

use super::reader::time;
use crate::media::Volume;

pub enum Opening {
    Waiting,
    Ready { duration: Duration, size: Option<(u32, u32)> },
    Refused,
}

/// Clockwise turn from the stored picture to the displayed one.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Rotation {
    None,
    Quarter,
    Half,
    ThreeQuarters,
}

impl Rotation {
    fn of(t: CGAffineTransform) -> Self {
        match (t.a.round() as i32, t.b.round() as i32, t.c.round() as i32, t.d.round() as i32) {
            (0, 1, -1, 0) => Self::Quarter,
            (-1, 0, 0, -1) => Self::Half,
            (0, -1, 1, 0) => Self::ThreeQuarters,
            _ => Self::None,
        }
    }

    /// Swaps the sides on a quarter turn: from a stored size to the displayed one, or back.
    fn turned(self, (width, height): (u32, u32)) -> (u32, u32) {
        match self {
            Self::Quarter | Self::ThreeQuarters => (height, width),
            Self::None | Self::Half => (width, height),
        }
    }
}

pub struct AvPlayer {
    player: Retained<AVPlayer>,
    item: Retained<AVPlayerItem>,
    asset: Retained<AVURLAsset>,
    /// The video output and the stored size it was asked for.
    output: Option<(Retained<AVPlayerItemVideoOutput>, (u32, u32))>,
    rotation: Option<Rotation>,
    end_observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    ended: Arc<AtomicBool>,
    completed: Arc<AtomicU64>,
}

impl AvPlayer {
    pub fn open(path: &Path, volume: Volume) -> Self {
        // A path no URL can hold is refused like any file that does not load.
        let url = NSURL::from_file_path(path)
            .unwrap_or_else(|| NSURL::fileURLWithPath(ns_string!("/dev/null")));
        let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&url, None) };
        // SAFETY: both may be sent from any thread with an `AVURLAsset`; objc2 asks for a main
        // thread marker because of the class attribute, which only binds Swift.
        let player: Retained<AVPlayer> = unsafe { msg_send![AVPlayer::class(), new] };
        let item: Retained<AVPlayerItem> =
            unsafe { msg_send![AVPlayerItem::class(), playerItemWithAsset: &*asset] };

        let ended = Arc::new(AtomicBool::new(false));
        let flag = ended.clone();
        let reached = RcBlock::new(move |_: NonNull<NSNotification>| flag.store(true, Ordering::Release));
        let end_observer = unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(AVPlayerItemDidPlayToEndTimeNotification),
                Some(&item),
                None,
                &reached,
            )
        };
        let this = Self {
            player,
            item,
            asset,
            output: None,
            rotation: None,
            end_observer,
            ended,
            completed: Arc::default(),
        };
        // Silent before the item is attached, so that nothing can leak out first.
        this.set_volume(volume);
        unsafe {
            this.player.setActionAtItemEnd(AVPlayerActionAtItemEnd::Pause);
            this.player.replaceCurrentItemWithPlayerItem(Some(&this.item));
        }
        this
    }

    pub fn poll_opening(&mut self) -> Opening {
        let (item, player) = unsafe { (self.item.status(), self.player.status()) };
        if item == AVPlayerItemStatus::Failed || player == AVPlayerStatus::Failed {
            let error = unsafe { self.item.error().or_else(|| self.player.error()) };
            log::debug!("AVPlayer refused the file: {error:?}");
            return Opening::Refused;
        }
        if item != AVPlayerItemStatus::ReadyToPlay || player != AVPlayerStatus::ReadyToPlay {
            return Opening::Waiting;
        }
        let seconds = unsafe { self.item.duration().seconds() };
        let shown = unsafe { self.item.presentationSize() };
        let (width, height) = (shown.width.round() as u32, shown.height.round() as u32);
        Opening::Ready {
            duration: Duration::try_from_secs_f64(seconds).unwrap_or_default(),
            size: (width > 0 && height > 0).then_some((width, height)),
        }
    }

    pub fn play(&self) {
        unsafe { self.player.play() };
    }

    pub fn pause(&self) {
        unsafe { self.player.pause() };
    }

    /// Exact to the frame. `seq` shows in [`Self::completed_seek`] once AVFoundation is done.
    pub fn seek(&self, to: Duration, seq: u64) {
        // A seek with a completion handler raises an exception on an item that is not ready.
        if unsafe { self.item.status() } != AVPlayerItemStatus::ReadyToPlay {
            self.completed.fetch_max(seq, Ordering::Release);
            return;
        }
        let completed = self.completed.clone();
        // Also called for a seek that a newer one cut short, whose number is then outdated.
        let done = RcBlock::new(move |_: Bool| {
            completed.fetch_max(seq, Ordering::Release);
        });
        let exact = time(Duration::ZERO);
        unsafe {
            self.player
                .seekToTime_toleranceBefore_toleranceAfter_completionHandler(time(to), exact, exact, &done);
        }
    }

    /// Sequence number of the last seek that completed.
    pub fn completed_seek(&self) -> u64 {
        self.completed.load(Ordering::Acquire)
    }

    pub fn position(&self) -> Duration {
        let seconds = unsafe { self.player.currentTime().seconds() };
        Duration::try_from_secs_f64(seconds).unwrap_or_default()
    }

    /// True once per arrival at the end.
    pub fn take_ended(&self) -> bool {
        self.ended.swap(false, Ordering::AcqRel)
    }

    pub fn set_volume(&self, volume: Volume) {
        unsafe {
            self.player.setVolume(volume.level.clamp(0.0, 1.0));
            self.player.setMuted(volume.muted);
        }
    }

    /// The picture for the current position when it is new, or when `again` is set; upright,
    /// scaled to `size`. Only for a ready item with a video track.
    pub fn frame(&mut self, size: (u32, u32), again: bool) -> Option<ColorImage> {
        let rotation = *self.rotation.get_or_insert_with(|| rotation_of(&self.asset));
        let stored = rotation.turned((size.0.max(1), size.1.max(1)));
        if self.output.as_ref().is_none_or(|(_, asked)| *asked != stored) {
            // The output does the scaling, so another size takes another output.
            if let Some((old, _)) = self.output.take() {
                unsafe { self.item.removeOutput(&old) };
            }
            let output = video_output(stored);
            unsafe { self.item.addOutput(&output) };
            self.output = Some((output, stored));
        }
        let (output, _) = self.output.as_ref()?;
        let at = unsafe { self.player.currentTime() };
        if !again && !unsafe { output.hasNewPixelBufferForItemTime(at) } {
            return None;
        }
        let buffer = unsafe { output.copyPixelBufferForItemTime_itemTimeForDisplay(at, null_mut()) }?;
        picture(&buffer, rotation)
    }
}

impl Drop for AvPlayer {
    fn drop(&mut self) {
        autoreleasepool(|_| unsafe {
            self.player.setMuted(true);
            self.player.pause();
            let observer: &AnyObject = self.end_observer.as_ref();
            NSNotificationCenter::defaultCenter().removeObserver(observer);
            if let Some((output, _)) = self.output.take() {
                self.item.removeOutput(&output);
            }
            self.item.cancelPendingSeeks();
            self.player.replaceCurrentItemWithPlayerItem(None);
            self.asset.cancelLoading();
        });
    }
}

/// The synchronous call: deprecated, but the item is ready, so its tracks are loaded.
#[allow(deprecated)]
fn rotation_of(asset: &AVURLAsset) -> Rotation {
    // SAFETY: AVFoundation's media type constants are never null on macOS.
    let Some(video) = (unsafe { AVMediaTypeVideo }) else { return Rotation::None };
    let track = unsafe { asset.tracksWithMediaType(video) }.firstObject();
    track.map_or(Rotation::None, |track| Rotation::of(unsafe { track.preferredTransform() }))
}

/// A 32BGRA output scaling to `size`, in the stored orientation: the rotation is not applied.
fn video_output((width, height): (u32, u32)) -> Retained<AVPlayerItemVideoOutput> {
    // SAFETY: CoreVideo's keys are toll-free bridged to `NSString`.
    let keys: [&NSString; 3] = unsafe {
        [kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelBufferHeightKey]
            .map(|key: &CFString| &*std::ptr::from_ref(key).cast::<NSString>())
    };
    let values = [kCVPixelFormatType_32BGRA, width, height].map(NSNumber::new_u32);
    let values: [&AnyObject; 3] = std::array::from_fn(|i| -> &AnyObject { &values[i] });
    let attributes = NSDictionary::from_slices(&keys, &values);
    unsafe {
        AVPlayerItemVideoOutput::initWithPixelBufferAttributes(
            AVPlayerItemVideoOutput::alloc(),
            Some(&attributes),
        )
    }
}

fn picture(buffer: &CVPixelBuffer, rotation: Rotation) -> Option<ColorImage> {
    let read_only = CVPixelBufferLockFlags::ReadOnly;
    if unsafe { CVPixelBufferLockBaseAddress(buffer, read_only) } != 0 {
        return None;
    }
    let base = CVPixelBufferGetBaseAddress(buffer).cast::<u8>();
    let stride = CVPixelBufferGetBytesPerRow(buffer);
    let size = (CVPixelBufferGetWidth(buffer), CVPixelBufferGetHeight(buffer));
    let image = (!base.is_null() && size.0 > 0 && size.1 > 0 && stride >= size.0 * 4).then(|| {
        // SAFETY: locked for reading; `height` rows of `stride` bytes, the last at least `width * 4`.
        let bytes = unsafe { std::slice::from_raw_parts(base, stride * (size.1 - 1) + size.0 * 4) };
        upright(bytes, stride, size, rotation)
    });
    unsafe { CVPixelBufferUnlockBaseAddress(buffer, read_only) };
    image
}

/// The opaque picture of `width` × `height` BGRA pixels in rows `stride` bytes apart, turned.
fn upright(bytes: &[u8], stride: usize, (width, height): (usize, usize), rotation: Rotation) -> ColorImage {
    let color = |x: usize, y: usize| {
        let at = y * stride + x * 4;
        Color32::from_rgb(bytes[at + 2], bytes[at + 1], bytes[at])
    };
    let size = match rotation {
        Rotation::Quarter | Rotation::ThreeQuarters => [height, width],
        Rotation::None | Rotation::Half => [width, height],
    };
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..size[1] {
        match rotation {
            Rotation::None => {
                let row = &bytes[y * stride..][..width * 4];
                let row = row.as_chunks::<4>().0.iter();
                pixels.extend(row.map(|p| Color32::from_rgb(p[2], p[1], p[0])));
            }
            Rotation::Quarter => pixels.extend((0..size[0]).map(|x| color(y, height - 1 - x))),
            Rotation::Half => pixels.extend((0..size[0]).map(|x| color(width - 1 - x, height - 1 - y))),
            Rotation::ThreeQuarters => pixels.extend((0..size[0]).map(|x| color(width - 1 - y, x))),
        }
    }
    ColorImage::new(size, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 3 × 2 picture whose red channel numbers the pixels, with padding at the end of each row.
    fn turned(rotation: Rotation) -> ([usize; 2], Vec<u8>) {
        let row = |first: u8| (first..first + 3).flat_map(|n| [0, 0, n, 0]).chain([9; 4]);
        let bytes: Vec<u8> = row(1).chain(row(4)).collect();
        let image = upright(&bytes, 16, (3, 2), rotation);
        (image.size, image.pixels.iter().map(|p| p.r()).collect())
    }

    #[test]
    fn pixels_turn_clockwise() {
        assert_eq!(turned(Rotation::None), ([3, 2], vec![1, 2, 3, 4, 5, 6]));
        assert_eq!(turned(Rotation::Quarter), ([2, 3], vec![4, 1, 5, 2, 6, 3]));
        assert_eq!(turned(Rotation::Half), ([3, 2], vec![6, 5, 4, 3, 2, 1]));
        assert_eq!(turned(Rotation::ThreeQuarters), ([2, 3], vec![3, 6, 2, 5, 1, 4]));
    }

    #[test]
    fn the_track_transform_gives_the_turn() {
        let turn = |a, b, c, d| Rotation::of(CGAffineTransform { a, b, c, d, tx: 0.0, ty: 0.0 });
        assert_eq!(turn(1.0, 0.0, 0.0, 1.0), Rotation::None);
        assert_eq!(turn(0.0, 1.0, -1.0, 0.0), Rotation::Quarter);
        assert_eq!(turn(-1.0, 0.0, 0.0, -1.0), Rotation::Half);
        assert_eq!(turn(0.0, -1.0, 1.0, 0.0), Rotation::ThreeQuarters);
        assert_eq!(turn(-1.0, 0.0, 0.0, 1.0), Rotation::None, "a mirror is left as it is");
    }
}
