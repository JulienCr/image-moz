//! Photoshop documents: the flattened composite stored in the file.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use image::RgbaImage;
use psd::{ColorMode, Psd, PsdDepth};

use crate::formats::DecodeError;

const MAX_FILE_BYTES: u64 = 2 << 30;

fn err(msg: impl Into<String>) -> DecodeError {
    DecodeError::Psd(msg.into())
}

/// Width and height from the file header, without parsing the layers.
pub fn dimensions(head: &[u8]) -> Result<(u32, u32), DecodeError> {
    let field = |at: usize| head.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    match (head.starts_with(b"8BPS"), field(18), field(14)) {
        (true, Some(w), Some(h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => Err(err("invalid header")),
    }
}

pub fn decode(path: &Path) -> Result<RgbaImage, DecodeError> {
    if std::fs::metadata(path)?.len() > MAX_FILE_BYTES {
        return Err(err("file too large"));
    }
    let bytes = std::fs::read(path)?;
    // The crate panics (`unimplemented!`, `unwrap`) on unsupported compression and some malformed files.
    let parsed = catch_unwind(AssertUnwindSafe(|| {
        let psd = Psd::from_bytes(&bytes).map_err(|e| err(format!("{e:?}")))?;
        if psd.color_mode() != ColorMode::Rgb || psd.depth() != PsdDepth::Eight {
            return Err(err("only 8-bit RGB documents are supported"));
        }
        Ok((psd.width(), psd.height(), psd.rgba()))
    }))
    .map_err(|_| err("unsupported or corrupt document"))??;
    let (w, h, raw) = parsed;
    RgbaImage::from_raw(w, h, raw).ok_or_else(|| err("bad pixel buffer"))
}
