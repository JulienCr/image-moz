//! Window, cursor and screen helpers on macOS; clipboard, drag out and shell are not wired up yet.
//!
//! The desktop unit is the point, origin at the top left of the primary screen, y down.
//! A window handle is its `windowNumber`: a stale one matches nothing.

use std::path::{Path, PathBuf};

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSEvent, NSScreen, NSView, NSWindow, NSWindowStyleMask};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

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

/// An AppKit rectangle (origin bottom left of the primary screen, y up) in desktop space.
pub fn flip(rect: NSRect, primary_height: f64) -> PxRect {
    let unit = |v: f64| v.round() as i32;
    PxRect {
        left: unit(rect.origin.x),
        top: unit(primary_height - rect.origin.y - rect.size.height),
        right: unit(rect.origin.x + rect.size.width),
        bottom: unit(primary_height - rect.origin.y),
    }
}

/// What AppKit's y axis is flipped against: the height of the primary screen, first of the list.
fn primary_height(mtm: MainThreadMarker) -> Option<f64> {
    Some(NSScreen::screens(mtm).firstObject()?.frame().size.height)
}

fn bring_forward(app: &NSApplication, window: &NSWindow) {
    if window.isMiniaturized() {
        window.deminiaturize(None);
    }
    window.makeKeyAndOrderFront(None);
    app.activate();
}

/// The number of the window eframe was created with: the root viewport's, as long as the app runs.
pub fn root_window(cc: &eframe::CreationContext) -> Option<isize> {
    MainThreadMarker::new()?;
    let RawWindowHandle::AppKit(handle) = cc.window_handle().ok()?.as_raw() else { return None };
    // SAFETY: the handle carries the live NSView of the root window, and this is the main thread.
    let view: &NSView = unsafe { handle.ns_view.cast().as_ref() };
    Some(view.window()?.windowNumber())
}

/// Whether eframe would panic creating a window while `root` is as it is: minimized or hidden.
pub fn blocks_window_creation(root: isize) -> bool {
    let Some(mtm) = MainThreadMarker::new() else { return false };
    let app = NSApplication::sharedApplication(mtm);
    app.windowWithWindowNumber(root).is_some_and(|window| app.isHidden() || window.isMiniaturized())
}

/// What a titled window adds around its content: the title bar, whose height varies with macOS.
pub fn window_frame() -> (i32, i32) {
    let Some(mtm) = MainThreadMarker::new() else { return (0, 0) };
    let content = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(100.0, 100.0));
    let frame = NSWindow::frameRectForContentRect_styleMask(content, NSWindowStyleMask::Titled, mtm);
    ((frame.size.width - 100.0).round() as i32, (frame.size.height - 100.0).round() as i32)
}

/// Restores and raises a window; safe from any thread.
pub fn raise_window(hwnd: isize) {
    let Some(mtm) = MainThreadMarker::new() else {
        DispatchQueue::main().exec_async(move || raise_window(hwnd));
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    if let Some(window) = app.windowWithWindowNumber(hwnd) {
        bring_forward(&app, &window);
    }
}

/// Raises the front window of this process; for when no window has been identified yet.
pub fn raise_any_own_window() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let app = NSApplication::sharedApplication(mtm);
    if let Some(window) = app.orderedWindows().firstObject() {
        bring_forward(&app, &window);
    }
}

/// The window of this process that has the keyboard focus, if any.
pub fn foreground_own_window() -> Option<isize> {
    let mtm = MainThreadMarker::new()?;
    NSApplication::sharedApplication(mtm).keyWindow().map(|window| window.windowNumber())
}

/// A visible window of this process, other than `taken`, whose outer rectangle is `rect` (within 2 points).
pub fn find_own_window(rect: PxRect, taken: &[isize]) -> Option<isize> {
    let mtm = MainThreadMarker::new()?;
    let height = primary_height(mtm)?;
    let close = |window: &Retained<NSWindow>| {
        let r = flip(window.frame(), height);
        [r.left - rect.left, r.top - rect.top, r.right - rect.right, r.bottom - rect.bottom]
            .iter()
            .all(|d| d.abs() <= 2)
    };
    NSApplication::sharedApplication(mtm)
        .windows()
        .iter()
        .filter(|window| window.isVisible() && !taken.contains(&window.windowNumber()))
        .find(close)
        .map(|window| window.windowNumber())
}

/// The window under a desktop point, of any process.
pub fn top_level_window_at(x: i32, y: i32) -> Option<isize> {
    let mtm = MainThreadMarker::new()?;
    let point = NSPoint::new(f64::from(x), primary_height(mtm)? - f64::from(y));
    let number = NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, 0, mtm);
    (number > 0).then_some(number)
}

/// Cursor position in desktop points.
pub fn cursor_pos() -> Option<(i32, i32)> {
    let mtm = MainThreadMarker::new()?;
    let height = primary_height(mtm)?;
    let at = NSEvent::mouseLocation();
    Some((at.x.round() as i32, (height - at.y).round() as i32))
}

/// Whether the main mouse button is held, whichever window has the capture.
pub fn primary_button_down() -> bool {
    MainThreadMarker::new().is_some() && NSEvent::pressedMouseButtons() & 1 != 0
}

/// Whether hidden windows are kept alive by hand, see `ImageMozApp::keep_hidden_windows`.
pub const KEEPS_HIDDEN_WINDOWS: bool = true;

pub fn enable_dpi_awareness() {}

/// Desktop units per egui point: winit already converts to points, the desktop unit here.
pub fn desktop_scale(_pixels_per_point: f32) -> f32 {
    1.0
}

/// Desktop units per egui point a freshly created window starts with.
pub fn system_scale() -> f32 {
    1.0
}

/// Visible frames of the screens (menu bar and Dock excluded), the primary one first.
pub fn monitor_work_areas() -> Vec<PxRect> {
    let Some(mtm) = MainThreadMarker::new() else { return Vec::new() };
    let Some(height) = primary_height(mtm) else { return Vec::new() };
    NSScreen::screens(mtm).iter().map(|screen| flip(screen.visibleFrame(), height)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appkit_rectangles_are_flipped_from_the_primary_screen() {
        let rect = NSRect::new(NSPoint::new(100.0, 50.0), NSSize::new(300.0, 200.0));
        assert_eq!(flip(rect, 900.0), PxRect { left: 100, top: 650, right: 400, bottom: 850 });
        // A screen above the primary one has negative coordinates once flipped.
        let above = NSRect::new(NSPoint::new(0.0, 900.0), NSSize::new(1000.0, 500.0));
        assert_eq!(flip(above, 900.0), PxRect { left: 0, top: -500, right: 1000, bottom: 0 });
    }

    #[test]
    fn off_the_main_thread_everything_is_empty() {
        assert_eq!(cursor_pos(), None);
        assert!(monitor_work_areas().is_empty());
        assert_eq!(window_frame(), (0, 0));
        assert_eq!(foreground_own_window(), None);
    }

    #[test]
    fn the_desktop_unit_is_the_point() {
        assert_eq!(super::super::desktop_scale(2.0), 1.0);
    }
}
