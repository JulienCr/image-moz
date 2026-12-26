//! Clipboard, shell, window, cursor and screen helpers on macOS; drag out is not wired up yet.
//!
//! The desktop unit is the point, origin at the top left of the primary screen, y down.
//! A window handle is its `windowNumber`: a stale one matches nothing.

use std::path::{Path, PathBuf};

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSApplication, NSEvent, NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypePNG,
    NSPasteboardTypeString, NSPasteboardWriting, NSScreen, NSView, NSWindow, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSArray, NSData, NSPoint, NSRect, NSSize, NSString, NSURL};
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
    #[error("refusé par le presse-papiers")]
    Refused,
}

/// Between two lines of copied text.
pub const LINE_BREAK: &str = "\n";

/// Replaces `board` with one item per file, the first one also carrying the bitmap as PNG.
fn write_files(
    board: &NSPasteboard,
    files: &[PathBuf],
    bitmap: Option<&image::RgbaImage>,
) -> Result<(), PlatformError> {
    // SAFETY: AppKit constants, never written.
    let (url_type, png_type) = unsafe { (NSPasteboardTypeFileURL, NSPasteboardTypePNG) };
    let mut items = Vec::with_capacity(files.len());
    for path in files {
        let url = NSURL::from_file_path(path).and_then(|url| url.absoluteString());
        let item = NSPasteboardItem::new();
        let url = url.ok_or(PlatformError::FormatMissing)?;
        if !item.setString_forType(&url, url_type) {
            return Err(PlatformError::Refused);
        }
        items.push(item);
    }
    let first = items.first().ok_or(PlatformError::FormatMissing)?;
    if let Some(bitmap) = bitmap {
        let mut png = Vec::new();
        bitmap.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)?;
        if !first.setData_forType(&NSData::with_bytes(&png), png_type) {
            return Err(PlatformError::Refused);
        }
    }
    let objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> =
        items.into_iter().map(ProtocolObject::from_retained).collect();
    board.clearContents();
    board.writeObjects(&NSArray::from_retained_slice(&objects)).then_some(()).ok_or(PlatformError::Refused)
}

fn write_text(board: &NSPasteboard, text: &str) -> Result<(), PlatformError> {
    board.clearContents();
    // SAFETY: an AppKit constant, never written.
    let written = board.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString });
    written.then_some(()).ok_or(PlatformError::Refused)
}

/// Replaces the clipboard with a file list plus, optionally, the bitmap as PNG.
pub fn copy_files_and_bitmap(
    files: &[PathBuf],
    bitmap: Option<&image::RgbaImage>,
) -> Result<(), PlatformError> {
    MainThreadMarker::new().ok_or(PlatformError::Unavailable)?;
    write_files(&NSPasteboard::generalPasteboard(), files, bitmap)
}

pub fn copy_text(text: &str) -> Result<(), PlatformError> {
    MainThreadMarker::new().ok_or(PlatformError::Unavailable)?;
    write_text(&NSPasteboard::generalPasteboard(), text)
}

pub fn drag_files(_hwnd: isize, _files: &[PathBuf]) -> Result<(), PlatformError> {
    Err(PlatformError::Unavailable)
}

/// Opens `path` with its default application; failures are logged, never raised.
pub fn open_default(path: &Path) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    let opened = NSURL::from_file_path(path).is_some_and(|url| NSWorkspace::sharedWorkspace().openURL(&url));
    if !opened {
        log::warn!("cannot open {}", path.display());
    }
}

/// Shows `path` selected in the Finder; failures are logged, never raised.
pub fn reveal_in_file_manager(path: &Path) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    // The Finder says nothing about a path it cannot select.
    match NSURL::from_file_path(path).filter(|_| path.exists()) {
        Some(url) => NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url])),
        None => log::warn!("cannot reveal {}", path.display()),
    }
}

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
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use image::{Rgba, RgbaImage};
    use objc2_app_kit::NSPasteboardTypeFileURL;

    use super::*;

    /// A pasteboard of its own, never the user's; AppKit's are used by one test at a time.
    struct Board(Retained<NSPasteboard>, #[allow(dead_code)] MutexGuard<'static, ()>);

    impl Board {
        fn new() -> Self {
            static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
            let guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
            Self(NSPasteboard::pasteboardWithUniqueName(), guard)
        }
    }

    impl Drop for Board {
        fn drop(&mut self) {
            // SAFETY: no argument and no result; objc2 leaves this method out of its bindings.
            let () = unsafe { objc2::msg_send![&*self.0, releaseGlobally] };
        }
    }

    fn read_files(board: &NSPasteboard) -> Vec<PathBuf> {
        let Some(items) = board.pasteboardItems() else { return Vec::new() };
        // SAFETY: an AppKit constant, never written.
        let kind = unsafe { NSPasteboardTypeFileURL };
        items
            .iter()
            .filter_map(|item| NSURL::URLWithString(&*item.stringForType(kind)?)?.to_file_path())
            .collect()
    }

    fn png_of(board: &NSPasteboard) -> Option<Vec<u8>> {
        // SAFETY: an AppKit constant, never written.
        board.dataForType(unsafe { NSPasteboardTypePNG }).map(|data| data.to_vec())
    }

    fn picture() -> RgbaImage {
        RgbaImage::from_pixel(4, 4, Rgba([10, 20, 30, 255]))
    }

    /// Empty files, under names a URL has to escape.
    fn files(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|name| {
                let path = dir.join(name);
                std::fs::write(&path, b"").unwrap();
                path
            })
            .collect()
    }

    fn canonical(paths: &[PathBuf]) -> Vec<PathBuf> {
        paths.iter().map(|path| path.canonicalize().unwrap()).collect()
    }

    #[test]
    fn files_and_the_focused_picture_share_the_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new();
        let two = files(dir.path(), &["é a.png", "b #2 100%.png"]);
        write_files(&board.0, &two, Some(&picture())).unwrap();
        assert_eq!(canonical(&read_files(&board.0)), canonical(&two));
        let png = png_of(&board.0).unwrap();
        assert_eq!(image::load_from_memory(&png).unwrap().to_rgba8(), picture());
        write_files(&board.0, &two[..1], None).unwrap();
        assert_eq!(canonical(&read_files(&board.0)), canonical(&two[..1]));
        assert!(png_of(&board.0).is_none(), "the earlier picture is gone");
    }

    #[test]
    fn one_file_with_its_picture_is_a_single_item() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new();
        let one = files(dir.path(), &["a.png"]);
        write_files(&board.0, &one, Some(&picture())).unwrap();
        assert_eq!(board.0.pasteboardItems().unwrap().len(), 1);
        assert_eq!(canonical(&read_files(&board.0)), canonical(&one));
        assert!(png_of(&board.0).is_some());
    }

    #[test]
    fn three_files_without_a_picture() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new();
        let three = files(dir.path(), &["a.png", "b.png", "c.png"]);
        write_files(&board.0, &three, None).unwrap();
        assert_eq!(canonical(&read_files(&board.0)), canonical(&three));
        assert!(png_of(&board.0).is_none());
    }

    #[test]
    fn a_file_that_no_longer_exists_is_still_listed() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new();
        let gone = vec![dir.path().join("gone.png")];
        write_files(&board.0, &gone, None).unwrap();
        assert_eq!(read_files(&board.0), gone);
    }

    #[test]
    fn several_paths_are_plain_text_only() {
        let board = Board::new();
        let text = ["/tmp/é a.png", "/tmp/b.png"].join(LINE_BREAK);
        write_text(&board.0, &text).unwrap();
        // SAFETY: an AppKit constant, never written.
        let read = board.0.stringForType(unsafe { NSPasteboardTypeString }).unwrap();
        assert_eq!(read.to_string(), "/tmp/é a.png\n/tmp/b.png");
        assert!(read_files(&board.0).is_empty());
    }

    #[test]
    fn an_empty_file_list_leaves_the_clipboard_alone() {
        let board = Board::new();
        write_text(&board.0, "kept").unwrap();
        assert!(matches!(write_files(&board.0, &[], None), Err(PlatformError::FormatMissing)));
        // SAFETY: an AppKit constant, never written.
        let read = board.0.stringForType(unsafe { NSPasteboardTypeString }).unwrap();
        assert_eq!(read.to_string(), "kept");
    }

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
