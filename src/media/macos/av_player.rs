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
    AVAssetTrack, AVMediaTypeVideo, AVPlayer, AVPlayerActionAtItemEnd, AVPlayerItem,
    AVPlayerItemDidPlayToEndTimeNotification, AVPlayerItemFailedToPlayToEndTimeNotification,
    AVPlayerItemStatus, AVPlayerItemVideoOutput, AVPlayerStatus, AVURLAsset,
};
use objc2_core_foundation::{CFString, CGAffineTransform};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{
    NSDictionary, NSNotification, NSNotificationCenter, NSNotificationName, NSNumber, NSString,
    NSURL, ns_string,
};

use super::reader::time;
use crate::media::Volume;

pub enum Opening {
    Waiting,
    Ready { duration: Duration, size: Option<(u32, u32)> },
    Refused,
}

/// How the stored picture is laid out on screen: any quarter turn, mirrored or not.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct Turn {
    /// Rows on screen are columns of the stored picture.
    swap: bool,
    /// The stored columns, or rows, are read from the far end.
    flip_x: bool,
    flip_y: bool,
}

impl Turn {
    fn of(t: CGAffineTransform) -> Self {
        match (t.a.round() as i32, t.b.round() as i32, t.c.round() as i32, t.d.round() as i32) {
            (a @ (-1 | 1), 0, 0, d @ (-1 | 1)) => Self { swap: false, flip_x: a < 0, flip_y: d < 0 },
            (0, b @ (-1 | 1), c @ (-1 | 1), 0) => Self { swap: true, flip_x: b < 0, flip_y: c < 0 },
            _ => Self::default(),
        }
    }

    /// Swaps the sides when rows become columns: from a stored size to the shown one, or back.
    fn turned(self, (width, height): (u32, u32)) -> (u32, u32) {
        if self.swap { (height, width) } else { (width, height) }
    }
}

pub struct AvPlayer {
    player: Retained<AVPlayer>,
    item: Retained<AVPlayerItem>,
    asset: Retained<AVURLAsset>,
    /// The video output and the stored size it was asked for.
    output: Option<(Retained<AVPlayerItemVideoOutput>, (u32, u32))>,
    turn: Option<Turn>,
    /// Of the end and of a failure to reach it.
    observers: [Retained<ProtocolObject<dyn NSObjectProtocol>>; 2],
    ended: Arc<AtomicBool>,
    broken: Arc<AtomicBool>,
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

        let (ended, broken) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        // SAFETY: AVFoundation's notification names are never null.
        let observers = unsafe {
            [
                observe(&item, AVPlayerItemDidPlayToEndTimeNotification, ended.clone()),
                observe(&item, AVPlayerItemFailedToPlayToEndTimeNotification, broken.clone()),
            ]
        };
        let this = Self {
            player,
            item,
            asset,
            output: None,
            turn: None,
            observers,
            ended,
            broken,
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
        if self.broken.load(Ordering::Acquire) {
            return Opening::Refused;
        }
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

    /// Whether the file has a picture track, shown or not. Only for a ready item.
    pub fn has_video_track(&self) -> bool {
        video_track(&self.asset).is_some()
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
        let turn = *self.turn.get_or_insert_with(|| turn_of(&self.asset));
        let stored = turn.turned((size.0.max(1), size.1.max(1)));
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
        picture(&buffer, turn)
    }
}

impl Drop for AvPlayer {
    fn drop(&mut self) {
        autoreleasepool(|_| unsafe {
            self.player.setMuted(true);
            self.player.pause();
            for observer in &self.observers {
                let observer: &AnyObject = observer.as_ref();
                NSNotificationCenter::defaultCenter().removeObserver(observer);
            }
            if let Some((output, _)) = self.output.take() {
                self.item.removeOutput(&output);
            }
            self.item.cancelPendingSeeks();
            self.player.replaceCurrentItemWithPlayerItem(None);
            self.asset.cancelLoading();
        });
    }
}

/// Sets `flag` when `name` is posted about `item`, on whatever thread posts it.
fn observe(
    item: &AVPlayerItem,
    name: &NSNotificationName,
    flag: Arc<AtomicBool>,
) -> Retained<ProtocolObject<dyn NSObjectProtocol>> {
    let posted = RcBlock::new(move |_: NonNull<NSNotification>| flag.store(true, Ordering::Release));
    // SAFETY: the block is `Send`, and only touches an atomic.
    unsafe {
        NSNotificationCenter::defaultCenter()
            .addObserverForName_object_queue_usingBlock(Some(name), Some(item), None, &posted)
    }
}

/// The synchronous call: deprecated, but the item is ready, so its tracks are loaded.
#[allow(deprecated)]
fn video_track(asset: &AVURLAsset) -> Option<Retained<AVAssetTrack>> {
    // SAFETY: AVFoundation's media type constants are never null on macOS.
    let video = unsafe { AVMediaTypeVideo }?;
    unsafe { asset.tracksWithMediaType(video) }.firstObject()
}

fn turn_of(asset: &AVURLAsset) -> Turn {
    video_track(asset).map_or_else(Turn::default, |track| Turn::of(unsafe { track.preferredTransform() }))
}

/// A 32BGRA output scaling to `size`, in the stored orientation: the turn is not applied.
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

fn picture(buffer: &CVPixelBuffer, turn: Turn) -> Option<ColorImage> {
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
        upright(bytes, stride, size, turn)
    });
    unsafe { CVPixelBufferUnlockBaseAddress(buffer, read_only) };
    image
}

/// The opaque picture of `width` × `height` BGRA pixels in rows `stride` bytes apart, turned.
fn upright(bytes: &[u8], stride: usize, (width, height): (usize, usize), turn: Turn) -> ColorImage {
    let size = if turn.swap { [height, width] } else { [width, height] };
    let mut pixels = Vec::with_capacity(width * height);
    for y in 0..size[1] {
        if turn == Turn::default() {
            let row = &bytes[y * stride..][..width * 4];
            pixels.extend(row.as_chunks::<4>().0.iter().map(|p| Color32::from_rgb(p[2], p[1], p[0])));
            continue;
        }
        pixels.extend((0..size[0]).map(|x| {
            let (x, y) = if turn.swap { (y, x) } else { (x, y) };
            let x = if turn.flip_x { width - 1 - x } else { x };
            let y = if turn.flip_y { height - 1 - y } else { y };
            let at = y * stride + x * 4;
            Color32::from_rgb(bytes[at + 2], bytes[at + 1], bytes[at])
        }));
    }
    ColorImage::new(size, pixels)
}

#[cfg(test)]
mod tests {
    use objc2::Message;

    use super::*;

    /// Lays a 3 × 2 picture of numbered pixels out as `[a, b, c, d]` says, the way Core Graphics
    /// does: the pixel at (x, y) goes to (a x + c y, b x + d y), moved back into view.
    fn laid_out([a, b, c, d]: [i32; 4]) -> ([usize; 2], Vec<u8>) {
        let place = |x: i32, y: i32| (a * x + c * y, b * x + d * y);
        let cells = || (0..2).flat_map(|y| (0..3).map(move |x| (x, y)));
        let left = cells().map(|(x, y)| place(x, y).0).min().unwrap();
        let top = cells().map(|(x, y)| place(x, y).1).min().unwrap();
        let size = if a == 0 { [2, 3] } else { [3, 2] };
        let mut shown = vec![0; 6];
        for (x, y) in cells() {
            let (to_x, to_y) = place(x, y);
            shown[((to_y - top) * size[0] as i32 + to_x - left) as usize] = (y * 3 + x + 1) as u8;
        }
        (size, shown)
    }

    #[test]
    fn every_track_transform_shows_the_picture_it_describes() {
        // Rows of 3 pixels numbered from 1 in the red channel, with 4 bytes of padding.
        let row = |first: u8| (first..first + 3).flat_map(|n| [0, 0, n, 0]).chain([9; 4]);
        let bytes: Vec<u8> = row(1).chain(row(4)).collect();
        let turns = [[1, 0, 0, 1], [-1, 0, 0, 1], [1, 0, 0, -1], [-1, 0, 0, -1]];
        let swaps = [[0, 1, -1, 0], [0, -1, 1, 0], [0, 1, 1, 0], [0, -1, -1, 0]];
        for matrix in turns.into_iter().chain(swaps) {
            let [a, b, c, d] = matrix.map(f64::from);
            let turn = Turn::of(CGAffineTransform { a, b, c, d, tx: 0.0, ty: 0.0 });
            let image = upright(&bytes, 16, (3, 2), turn);
            let shown = (image.size, image.pixels.iter().map(|p| p.r()).collect());
            assert_eq!(shown, laid_out(matrix), "{matrix:?}");
            assert_eq!(turn.turned((3, 2)), (image.size[0] as u32, image.size[1] as u32), "{matrix:?}");
        }
    }

    #[test]
    fn a_failure_to_reach_the_end_refuses_the_file() {
        // Never played, so silent; no run loop is needed for a notification posted here.
        let silent = Volume { level: 0.0, muted: true };
        let mut player = AvPlayer::open(&crate::media::fixture("h264_aac.mp4"), silent);
        let item = player.item.retain();
        let post = |name| unsafe {
            NSNotificationCenter::defaultCenter().postNotificationName_object(name, Some(&item));
        };
        assert!(!matches!(player.poll_opening(), Opening::Refused));
        post(unsafe { AVPlayerItemDidPlayToEndTimeNotification });
        assert!(player.take_ended() && !player.take_ended());
        post(unsafe { AVPlayerItemFailedToPlayToEndTimeNotification });
        assert!(matches!(player.poll_opening(), Opening::Refused));
    }
}
