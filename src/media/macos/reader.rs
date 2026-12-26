//! Thumbnails and metadata of audio and video files on macOS: not read yet.

use std::path::Path;
use std::time::Duration;

use image::RgbaImage;

use super::NOT_YET;
use crate::formats::DecodeError;

fn not_yet() -> DecodeError {
    DecodeError::Unavailable(NOT_YET.into())
}

pub fn video_dimensions(_path: &Path) -> Result<(u32, u32), DecodeError> {
    Err(not_yet())
}

pub fn video_frame(_path: &Path) -> Result<(RgbaImage, Option<Duration>), DecodeError> {
    Err(not_yet())
}

pub fn waveform(_path: &Path) -> Result<(RgbaImage, Option<Duration>), DecodeError> {
    Err(not_yet())
}
