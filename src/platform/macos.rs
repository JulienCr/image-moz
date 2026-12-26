//! Clipboard, drag out, shell and window helpers on macOS: nothing is wired up yet.

use std::path::{Path, PathBuf};

use crate::geometry::PxRect;

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("indisponible sur Mac")]
    Unavailable,
    #[error("PNG encoding failed: {0}")]
    Png(#[from] image::ImageError),
    #[error("clipboard format not available")]
    FormatMissing,
}

pub fn copy_files_and_bitmap(
    _files: &[PathBuf],
    _bitmap: Option<&image::RgbaImage>,
) -> Result<(), PlatformError> {
    Err(PlatformError::Unavailable)
}

pub fn copy_text(_text: &str) -> Result<(), PlatformError> {
    Err(PlatformError::Unavailable)
}

pub fn clipboard_has_png() -> bool {
    false
}

pub fn clipboard_has_dib() -> bool {
    false
}

pub fn read_file_list() -> Result<Vec<PathBuf>, PlatformError> {
    Err(PlatformError::Unavailable)
}

pub fn read_text() -> Result<String, PlatformError> {
    Err(PlatformError::Unavailable)
}

pub fn drag_files(_hwnd: isize, _files: &[PathBuf]) -> Result<(), PlatformError> {
    Err(PlatformError::Unavailable)
}

pub fn open_default(_path: &Path) {}

pub fn reveal_in_file_manager(_path: &Path) {}

pub fn raise_window(_hwnd: isize) {}

pub fn raise_any_own_window() {}

pub fn foreground_own_window() -> Option<isize> {
    None
}

pub fn find_own_window(_rect: PxRect, _taken: &[isize]) -> Option<isize> {
    None
}

pub fn top_level_window_at(_x: i32, _y: i32) -> Option<isize> {
    None
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    None
}

pub fn primary_button_down() -> bool {
    false
}

pub fn enable_dpi_awareness() {}

pub fn system_scale() -> f32 {
    1.0
}

pub fn monitor_work_areas() -> Vec<PxRect> {
    Vec::new()
}
