//! SVG rasterization through resvg.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use image::RgbaImage;
use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{self, fontdb};

use crate::formats::DecodeError;

/// Longest side of the raster; small drawings are scaled up so previews stay sharp.
const MAX_SIDE: f32 = 2048.0;
const MIN_SIDE: f32 = 1024.0;
const MAX_FILE_BYTES: u64 = 64 << 20;

fn err(e: impl std::fmt::Display) -> DecodeError {
    DecodeError::Svg(e.to_string())
}

fn system_fonts() -> Arc<fontdb::Database> {
    static FONTS: OnceLock<Arc<fontdb::Database>> = OnceLock::new();
    FONTS
        .get_or_init(|| {
            let mut db = fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone()
}

fn read(path: &Path) -> Result<Vec<u8>, DecodeError> {
    if std::fs::metadata(path)?.len() > MAX_FILE_BYTES {
        return Err(err("file too large"));
    }
    Ok(std::fs::read(path)?)
}

/// Raster size for an intrinsic size: longest side clamped to `MIN_SIDE..=MAX_SIDE`.
fn target_size(w: f32, h: f32) -> (u32, u32) {
    let longest = w.max(h);
    let scale = longest.clamp(MIN_SIDE, MAX_SIDE) / longest;
    (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1))
}

/// Raster size without loading fonts: text only affects the content, never the size.
pub fn dimensions(path: &Path) -> Result<(u32, u32), DecodeError> {
    let tree = usvg::Tree::from_data(&read(path)?, &usvg::Options::default()).map_err(err)?;
    Ok(target_size(tree.size().width(), tree.size().height()))
}

pub fn decode(path: &Path) -> Result<RgbaImage, DecodeError> {
    let options = usvg::Options {
        fontdb: system_fonts(),
        resources_dir: path.parent().map(Path::to_path_buf),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(&read(path)?, &options).map_err(err)?;
    let (w, h) = target_size(tree.size().width(), tree.size().height());
    let mut pixmap = Pixmap::new(w, h).ok_or_else(|| err("empty canvas"))?;
    let transform = Transform::from_scale(w as f32 / tree.size().width(), h as f32 / tree.size().height());
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    let mut raw = Vec::with_capacity(pixmap.data().len());
    for px in pixmap.pixels() {
        let c = px.demultiply();
        raw.extend([c.red(), c.green(), c.blue(), c.alpha()]);
    }
    RgbaImage::from_raw(w, h, raw).ok_or_else(|| err("bad raster size"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_images_are_found_next_to_the_svg() {
        let dir = tempfile::tempdir().unwrap();
        let red = image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255]));
        red.save(dir.path().join("photo.png")).unwrap();
        let svg = dir.path().join("a.svg");
        let text = r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="photo.png" width="8" height="8"/></svg>"#;
        std::fs::write(&svg, text).unwrap();
        let out = decode(&svg).unwrap();
        assert_eq!(out.get_pixel(out.width() / 2, out.height() / 2).0, [255, 0, 0, 255]);
    }

    #[test]
    fn sizes_are_clamped_and_keep_aspect() {
        assert_eq!(target_size(24.0, 24.0), (1024, 1024));
        assert_eq!(target_size(1500.0, 750.0), (1500, 750));
        assert_eq!(target_size(4096.0, 1024.0), (2048, 512));
    }
}
