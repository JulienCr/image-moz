//! HEIC/HEIF and AVIF on macOS: not decoded yet.

use std::path::Path;

use image::RgbaImage;

use super::Codec;
use crate::formats::DecodeError;

fn unavailable() -> DecodeError {
    DecodeError::SystemImage("indisponible sur Mac".into())
}

pub fn dimensions(_path: &Path, _codec: Codec) -> Result<(u32, u32), DecodeError> {
    Err(unavailable())
}

pub fn decode(_path: &Path, _codec: Codec) -> Result<RgbaImage, DecodeError> {
    Err(unavailable())
}
