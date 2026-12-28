//! Clipboard, drag out, shell, window, cursor and screen helpers on macOS.
//!
//! The desktop unit is the point, origin at the top left of the primary screen, y down.
//! A window handle is its `windowNumber`: a stale one matches nothing.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSDragOperation, NSDraggingContext, NSDraggingItem, NSDraggingSession, NSDraggingSource,
    NSEvent, NSEventType, NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL, NSPasteboardTypePNG,
    NSPasteboardTypeString, NSPasteboardWriting, NSScreen, NSView, NSWindow, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSData, NSObjectProtocol, NSPoint, NSProcessInfo, NSRect, NSSize, NSString, NSURL,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use super::DragEnd;
use crate::geometry::PxRect;

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("indisponible sur Mac")]
    Unavailable,
    #[error("PNG encoding failed: {0}")]
    Png(#[from] image::ImageError),
    #[error("fichiers introuvables")]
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

/// Side of the icon that follows the cursor, in points.
const DRAG_ICON: f64 = 64.0;

/// A dragged file can only be copied, in this app as in any other.
fn drag_operations(_context: NSDraggingContext) -> NSDragOperation {
    NSDragOperation::Copy
}

/// One dragging item per file still there, its icon centred on `at` (view coordinates).
fn dragging_items(files: &[PathBuf], at: NSPoint) -> Vec<Retained<NSDraggingItem>> {
    let workspace = NSWorkspace::sharedWorkspace();
    let size = NSSize::new(DRAG_ICON, DRAG_ICON);
    let frame = NSRect::new(NSPoint::new(at.x - DRAG_ICON / 2.0, at.y - DRAG_ICON / 2.0), size);
    let item = |file: &PathBuf| {
        let url = NSURL::from_file_path(file).filter(|_| file.exists())?;
        let icon = workspace.iconForFile(&*url.path()?);
        icon.setSize(size);
        let writer: &ProtocolObject<dyn NSPasteboardWriting> = ProtocolObject::from_ref(&*url);
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
        // SAFETY: an NSImage is a valid content for a dragging item.
        unsafe { item.setDraggingFrame_contents(frame, Some(&icon)) };
        Some(item)
    };
    let items = files.iter().filter_map(|file| {
        item(file).or_else(|| {
            log::warn!("cannot drag {}", file.display());
            None
        })
    });
    items.collect()
}

/// A left button event at `at` (window coordinates) that AppKit did not send.
fn mouse_event(kind: NSEventType, at: NSPoint, window: isize) -> Option<Retained<NSEvent>> {
    // The held modifiers: winit takes them from every mouse event it gets.
    NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
        kind,
        at,
        NSEvent::modifierFlags_class(),
        NSProcessInfo::processInfo().systemUptime(),
        window,
        None,
        0,
        1,
        1.0,
    )
}

/// `at` held one point inside `bounds`, and whether it had to be moved.
fn release_point(at: NSPoint, bounds: NSRect) -> (NSPoint, bool) {
    // A point of margin: winit drops a `-0.0` left by the conversions as negative.
    // Not `clamp`, which panics on reversed limits: this runs under an AppKit callback.
    let x = at.x.max(bounds.origin.x + 1.0).min(bounds.origin.x + bounds.size.width - 1.0);
    let y = at.y.max(bounds.origin.y + 1.0).min(bounds.origin.y + bounds.size.height - 1.0);
    (NSPoint::new(x, y), x != at.x || y != at.y)
}

/// Tells winit the button is up in the window `number`: the drag session swallowed the release.
fn release_button(number: isize, screen: NSPoint) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(window) = NSApplication::sharedApplication(mtm).windowWithWindowNumber(number) else { return };
    let Some(view) = window.contentView() else { return };
    let cursor = view.convertPoint_fromView(window.convertPointFromScreen(screen), None);
    // Outside the view winit drops the position, and egui the release of a pointer it believes gone.
    let (at, outside) = release_point(cursor, view.bounds());
    let Some(up) = mouse_event(NSEventType::LeftMouseUp, view.convertPoint_toView(at, None), number) else { return };
    // To the view, not through the window, whose routing depends on a mouse down the session took over.
    view.mouseUp(&up);
    if outside {
        view.mouseExited(&up);
    }
}

struct Dragging {
    window: isize,
    end: DragEnd,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements and `DragSource` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ImageMozDragSource"]
    #[ivars = Dragging]
    struct DragSource;

    unsafe impl NSObjectProtocol for DragSource {}

    unsafe impl NSDraggingSource for DragSource {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn operation_mask(&self, _session: &NSDraggingSession, context: NSDraggingContext) -> NSDragOperation {
            drag_operations(context)
        }

        #[unsafe(method(draggingSession:endedAtPoint:operation:))]
        fn ended(&self, _session: &NSDraggingSession, at: NSPoint, _operation: NSDragOperation) {
            let Dragging { window, end } = self.ivars();
            end.finish();
            release_button(*window, at);
        }
    }
);

impl DragSource {
    fn new(mtm: MainThreadMarker, dragging: Dragging) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(dragging);
        // SAFETY: `init` of `NSObject`.
        unsafe { msg_send![super(this), init] }
    }
}

thread_local! {
    /// AppKit does not promise to retain a dragging source: each is kept until its drag has ended.
    static DRAG_SOURCES: RefCell<Vec<Retained<DragSource>>> = const { RefCell::new(Vec::new()) };
}

/// Starts a copy-only drag of `files` from the window `hwnd` and returns at once.
///
/// Call it while the button is held; the returned [`DragEnd`] finishes when the drag does.
pub fn drag_files(hwnd: isize, files: &[PathBuf]) -> Result<DragEnd, PlatformError> {
    if files.is_empty() {
        return Err(PlatformError::FormatMissing);
    }
    let mtm = MainThreadMarker::new().ok_or(PlatformError::Unavailable)?;
    let window = NSApplication::sharedApplication(mtm).windowWithWindowNumber(hwnd);
    let window = window.ok_or(PlatformError::Unavailable)?;
    let view = window.contentView().ok_or(PlatformError::Unavailable)?;
    let at = window.convertPointFromScreen(NSEvent::mouseLocation());
    let items = dragging_items(files, view.convertPoint_fromView(at, None));
    if items.is_empty() {
        return Err(PlatformError::FormatMissing);
    }
    // The frame is not drawn inside a mouse event, and a session has to start from one.
    let event = mouse_event(NSEventType::LeftMouseDragged, at, hwnd).ok_or(PlatformError::Unavailable)?;
    let end = DragEnd::default();
    let source = DragSource::new(mtm, Dragging { window: hwnd, end: end.clone() });
    view.beginDraggingSessionWithItems_event_source(
        &NSArray::from_retained_slice(&items),
        &event,
        ProtocolObject::from_ref(&*source),
    );
    DRAG_SOURCES.with_borrow_mut(|sources| {
        sources.retain(|source| source.ivars().end.ended_at().is_none());
        sources.push(source);
    });
    Ok(end)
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

/// Off: eframe would replace the bundle's Dock icon with it.
pub const SETS_WINDOW_ICON: bool = false;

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
    use objc2::{ClassType, sel};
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
    fn a_dragged_file_can_only_be_copied() {
        for context in [NSDraggingContext::OutsideApplication, NSDraggingContext::WithinApplication] {
            assert_eq!(drag_operations(context), NSDragOperation::Copy);
        }
    }

    /// A debug build also rejects, at registration, a selector the protocol does not have.
    #[test]
    fn the_dragging_source_answers_both_questions_appkit_asks() {
        let class = DragSource::class();
        assert!(class.instance_method(sel!(draggingSession:sourceOperationMaskForDraggingContext:)).is_some());
        assert!(class.instance_method(sel!(draggingSession:endedAtPoint:operation:)).is_some());
    }

    #[test]
    fn dragging_items_leave_missing_files_out_and_give_back_the_same_paths() {
        let dir = tempfile::tempdir().unwrap();
        let board = Board::new();
        let mut asked = files(dir.path(), &["\u{e9} a.png", "b #2 100%.png"]);
        let present = asked.clone();
        asked.insert(1, dir.path().join("gone.png"));
        let items = dragging_items(&asked, NSPoint::new(100.0, 50.0));
        assert_eq!(items.len(), 2);
        let frame = NSRect::new(NSPoint::new(68.0, 18.0), NSSize::new(64.0, 64.0));
        assert!(items.iter().all(|item| item.draggingFrame() == frame));
        let writers: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = items
            .iter()
            .map(|item| ProtocolObject::from_retained(item.item().downcast::<NSURL>().unwrap()))
            .collect();
        assert!(board.0.writeObjects(&NSArray::from_retained_slice(&writers)));
        // What winit reads on a drop; the paths must match byte for byte for `is_own_drop`.
        // SAFETY: an AppKit constant, never written.
        #[allow(deprecated)]
        let kind = unsafe { objc2_app_kit::NSFilenamesPboardType };
        let names = board.0.propertyListForType(kind).unwrap().downcast::<NSArray>().unwrap();
        let dropped: Vec<PathBuf> =
            names.iter().map(|name| PathBuf::from(name.downcast::<NSString>().unwrap().to_string())).collect();
        assert_eq!(dropped, present);
    }

    #[test]
    fn nothing_to_drag_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(dragging_items(&[dir.path().join("gone.png")], NSPoint::new(0.0, 0.0)).is_empty());
        assert!(matches!(drag_files(0, &[]), Err(PlatformError::FormatMissing)));
    }

    #[test]
    fn a_synthesized_event_is_a_left_button_one_of_its_window() {
        let event = mouse_event(NSEventType::LeftMouseUp, NSPoint::new(12.0, 34.0), 7).unwrap();
        assert_eq!(event.r#type(), NSEventType::LeftMouseUp);
        assert_eq!(event.windowNumber(), 7);
        assert_eq!(event.buttonNumber(), 0);
        assert_eq!(event.locationInWindow(), NSPoint::new(12.0, 34.0));
    }

    #[test]
    fn a_release_outside_the_view_is_reported_on_its_edge() {
        let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(800.0, 600.0));
        let inside = NSPoint::new(10.0, 599.0);
        assert_eq!(release_point(inside, bounds), (inside, false));
        assert_eq!(release_point(NSPoint::new(-5.0, 700.0), bounds), (NSPoint::new(1.0, 599.0), true));
        assert_eq!(release_point(NSPoint::new(900.0, -0.0), bounds), (NSPoint::new(799.0, 1.0), true));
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
