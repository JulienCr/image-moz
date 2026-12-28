//! Audio and video on macOS, with AVFoundation, and the user's FFmpeg for what it cannot read.

mod av_player;
mod converted;
mod engine;
mod ffmpeg;
pub(super) mod reader;
mod settle;
#[cfg(test)]
pub(super) mod watch;

use std::fs::File;
use std::path::Path;

pub(super) use engine::{Event, run};

use self::ffmpeg::Tools;
use self::reader::{Refused, UNREADABLE};
use crate::formats::DecodeError;

pub(super) fn stop_all() {
    ffmpeg::stop_all();
}

const INSTALL_FFMPEG: &str = "Format non lu par macOS. Installez FFmpeg : `brew install ffmpeg`";

fn extension_is(path: &Path, any: &[&str]) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| any.iter().any(|a| e.eq_ignore_ascii_case(a)))
}

/// The containers macOS never reads.
fn needs_ffmpeg(path: &Path) -> bool {
    extension_is(path, &["mkv", "webm"])
}

/// What to say of a file macOS does not open, when there is no FFmpeg. macOS 14 reads no Ogg.
fn refusal(path: &Path) -> DecodeError {
    if needs_ffmpeg(path) || extension_is(path, &["ogg"]) {
        DecodeError::Unavailable(INSTALL_FFMPEG.into())
    } else {
        DecodeError::Media(UNREADABLE.into())
    }
}

/// What `native` reads of `path`, or else what `other` makes of it with FFmpeg. A file that cannot
/// be opened stays an I/O error.
fn read_or_fall_back<T>(
    path: &Path,
    tools: impl FnOnce() -> Option<Tools>,
    native: impl FnOnce() -> Result<T, Refused>,
    other: impl FnOnce(&Tools) -> Result<T, DecodeError>,
) -> Result<T, DecodeError> {
    let refused = if needs_ffmpeg(path) {
        File::open(path)?;
        Refused::ByMacos
    } else {
        match native() {
            Ok(read) => return Ok(read),
            Err(Refused::Failed(e @ DecodeError::Io(_))) => return Err(e),
            Err(refused) => refused,
        }
    };
    match (tools(), refused) {
        (Some(tools), _) => other(&tools),
        (None, Refused::ByMacos) => Err(refusal(path)),
        (None, Refused::Failed(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_ffmpeg_only_what_needs_it_asks_for_it() {
        for name in ["a.mkv", "a.WEBM", "a.ogg"] {
            assert!(matches!(refusal(Path::new(name)), DecodeError::Unavailable(m) if m == INSTALL_FFMPEG));
        }
        for name in ["a.mp4", "a.mov", "a.mp3", "a.wav"] {
            assert!(matches!(refusal(Path::new(name)), DecodeError::Media(m) if m == UNREADABLE));
        }
    }

    fn without_ffmpeg(path: &Path, native: Result<(), Refused>) -> Result<(), DecodeError> {
        read_or_fall_back(path, || None, || native, |_| panic!("no FFmpeg to call"))
    }

    #[test]
    fn a_file_that_cannot_be_opened_never_goes_to_ffmpeg() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("a.mkv");
        let outcome = read_or_fall_back(&missing, || panic!("not looked up"), || Ok(()), |_| Ok(()));
        assert!(matches!(outcome, Err(DecodeError::Io(_))));
        let io = Refused::Failed(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into());
        let outcome =
            read_or_fall_back(Path::new("a.mp4"), || panic!("not looked up"), || Err::<(), _>(io), |_| Ok(()));
        assert!(matches!(outcome, Err(DecodeError::Io(_))));
    }

    #[test]
    fn without_ffmpeg_what_macos_opened_keeps_its_own_reason() {
        let failed = Refused::Failed(DecodeError::Media("x".into()));
        assert!(matches!(without_ffmpeg(Path::new("a.mp4"), Err(failed)), Err(DecodeError::Media(m)) if m == "x"));
        let corrupt = without_ffmpeg(Path::new("a.mp4"), Err(Refused::ByMacos));
        assert!(matches!(corrupt, Err(DecodeError::Media(m)) if m == UNREADABLE));
    }
}

