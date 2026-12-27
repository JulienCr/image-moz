//! Thumbnails and metadata of audio and video files, read by the backend of the OS.

use std::path::Path;
use std::time::Duration;

use image::RgbaImage;

use super::backend::reader as backend;
pub use super::peaks::WAVEFORM_SIZE;
use crate::formats::DecodeError;

fn common<T, E: Into<DecodeError>>(read: Result<T, E>) -> Result<T, DecodeError> {
    read.map_err(Into::into)
}

/// Displayed size of the first video stream, or the waveform size when there is none.
pub fn video_dimensions(path: &Path) -> Result<(u32, u32), DecodeError> {
    common(backend::video_dimensions(path))
}

/// One representative frame, upright and opaque, with the media duration.
pub fn video_frame(path: &Path) -> Result<(RgbaImage, Option<Duration>), DecodeError> {
    common(backend::video_frame(path))
}

/// Peak envelope of an audio file as a transparent image of [`WAVEFORM_SIZE`].
pub fn waveform(path: &Path) -> Result<(RgbaImage, Option<Duration>), DecodeError> {
    common(backend::waveform(path))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::backend::fixtures::{READ, SOUND_ONLY};
    use super::*;
    use crate::media::fixture;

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
        for &name in READ {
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
        let path = fixture(SOUND_ONLY);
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
        for &name in READ.iter().chain(&["tone.wav", "tone.mp3", "tone.ogg"]) {
            let bytes = std::fs::read(fixture(name)).unwrap();
            for cut in [bytes.len() / 3, bytes.len() * 3 / 4] {
                let path = dir.path().join(name);
                std::fs::write(&path, &bytes[..cut]).unwrap();
                let audio = name.starts_with("tone");
                within(move || if audio { waveform(&path).map(|_| ()) } else { video_frame(&path).map(|_| ()) }).ok();
            }
        }
    }
}
