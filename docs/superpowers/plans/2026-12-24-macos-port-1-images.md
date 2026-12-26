# macOS port, step 1: images, 3D and tabs — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Image Moz runs daily on Julien's Mac for images, 3D models, tabs and scratchpads, installed as a `.app`, with Windows unchanged.

**Architecture:** Each OS-bound module (`platform`, `instance`, `wic` → `system_image`, `media`) becomes a folder with one backend per OS behind one public interface. macOS backends call AppKit and ImageIO through `objc2`. Paths reach the app through the `odoc` Apple event, never through a replaced app delegate.

**Tech Stack:** Rust ≥ 1.92, egui/eframe 0.35, winit 0.30.13, `objc2` 0.6, `objc2-app-kit`/`objc2-foundation`/`objc2-image-io`/`objc2-core-graphics` 0.3, `block2` 0.6, `dispatch2` 0.3, `unicode-normalization` 0.1.

**Spec:** `docs/superpowers/specs/2026-12-24-macos-port-design.md`
**Next:** `docs/superpowers/plans/2026-12-24-macos-port-2-media.md`

## Global Constraints

- Work in a git worktree of its own, on a branch cut from `master`. Other sessions may use the main checkout: never touch it.
- Windows behaviour does not change. The code move (Task 1) is its own commit, without edits to the moved bodies.
- The app stays read-only: it never writes to, renames or deletes a user file. Drag out is copy only.
- `windows`, `windows-core` are dependencies of `cfg(windows)`; `objc2-*`, `block2`, `dispatch2` of `cfg(target_os = "macos")`.
- `cfg` per OS only in the backend folders, `src/shortcuts.rs`, `src/paths.rs`, and the three isolated spots of the spec (`watcher.rs`, `scratchpads.rs`, `ui/theme.rs`).
- AppKit is called on the main thread only. Any `platform` function called without a `MainThreadMarker` returns its empty value, except `raise_window`, which dispatches to the main queue.
- Code, comments, commits in English. UI strings in French, exactly as quoted here. Comments: 3 lines at most, docstrings 10; check with `~/.claude/scripts/comment-budget.sh master`.
- macOS 14 or later, Apple Silicon only. No signing identity, no `.dmg`.
- Never `git push` without Julien's go-ahead.

## Review Focus

1. A folder whose name has an accent (`dossier é`), opened from the Finder then with `Cmd+T`: one tab, not two (Task 7).
2. A render rewritten in place or replaced by an atomic rename while its folder is shown: the tile updates and never disappears (Task 8).
3. A folder opened through a symlink (`/tmp/x`, real path `/private/tmp/x`): new files still appear (Task 8).
4. Quitting with `Cmd+Q`: tabs and settings are saved like when the last window is closed (Task 15, manual).
5. `Cmd` + trackpad scroll in the grid: thumbnails grow step by step, not all at once (Task 11).

## Verified before planning (2026-12-24, macOS 26.5.2, M3)

- winit 0.30.13 installs `WinitApplicationDelegate` and panics when it finds another one, despite its own docs.
- An `NSAppleEventManager` handler for `aevt`/`odoc`, installed from an `NSApplicationWillFinishLaunchingNotification` observer registered before the event loop exists, receives paths cold (before winit's `resumed`) and warm, in one process. Paths come back decomposed: `"e\u{301}"` for `é`.
- `Cmd+Q` reaches eframe's `exiting` → `save_and_destroy` → `on_exit` (read in the sources, not run).
- egui-winit multiplies viewport positions by the window's scale and winit divides them by it: in egui points, positions are macOS global points, origin at the top left of the primary screen.

## File Structure

| File | Responsibility |
|---|---|
| `src/platform/{mod,windows,macos}.rs` | clipboard, drag out, open/reveal, windows, cursor, monitors |
| `src/instance/{mod,windows,macos}.rs` | who runs, and paths sent to the running app |
| `src/system_image/{mod,windows,macos}.rs` | HEIC/HEIF/AVIF; `mod.rs` keeps `Codec` and `sniff` |
| `src/media/{mod,player,reader,peaks}.rs` | common front, waveform drawing |
| `src/media/windows/{mod,reader,engine}.rs` | Media Foundation |
| `src/media/macos/{mod,reader,engine}.rs` | "not yet" backend, replaced in step 2 |
| `src/paths.rs` | `fold`: how paths and names are compared |
| `src/shortcuts.rs` | per-OS shortcuts and the labels that name them |
| `installer/macos/{build.sh,Info.plist,moz,about.toml}` | bundle, install, launcher |

## Tasks

### Task 1: Compile on macOS

Suggested agent: `sonnet-high`.

**Files:** all of the table above except `paths.rs`, `shortcuts.rs`, `installer/macos`; `Cargo.toml`, `build.rs`, `src/lib.rs`, `src/main.rs`, `src/formats.rs`, `src/watcher.rs:96-115`.

**Interfaces — Produces:**
- `platform`: every current `pub fn` with its current signature, `reveal_in_explorer` renamed `reveal_in_file_manager`. `PlatformError` gets per-OS variants; both keep `Png` and `FormatMissing`.
- `instance`: `pub type Forwarded = Option<PathBuf>`, `Primary { set_wake, set_target_window, try_iter }`, and
  `pub enum Claim { Run(Option<Primary>), Handed }`, `pub fn claim(cli: Option<&Path>) -> Claim`. The Windows `claim` is today's `main.rs::claim_instance`; `main` returns on `Handed`.
- `system_image`: `Codec`, `Codec::sniff`, `dimensions(&Path, Codec)`, `decode(&Path, Codec)`. `DecodeError::Wic` becomes `DecodeError::SystemImage`, `Source::Wic` becomes `Source::System`.
- `media::peaks`: `WAVEFORM_SIZE`, `Peaks { default, is_empty, add, finish }`, `draw_waveform(&[(f32, f32)]) -> RgbaImage`. `add_sample(&IMFSample)` stays in the Windows reader as a free function.
- `media::player`: the front (`Volume`, `Phase`, `Status`, `Shared`, `Msg`, `Player`, `fail`, `Job`) is common. `Msg::Event` carries `backend::Event`. Each backend's `engine.rs` provides `pub(super) fn run(job: Job)` and `pub(super) type Event`.
- `media::reader`: re-exports the backend's `video_dimensions`, `video_frame`, `waveform`.

- [ ] **Step 1: Update Rust.** Run `rustup update stable && rustc --version`. Expected: 1.92 or later.
- [ ] **Step 2: Split `Cargo.toml` dependencies** by target. In `build.rs`, also return early with a `cargo:warning` when the *host* is not Windows, so the Windows target can be type-checked from the Mac.
- [ ] **Step 3: Move the Windows code** into the folders with `git mv`. Only imports, visibility and the renames above change. `mapped_remote` in `watcher.rs` gets a `cfg(not(windows))` twin returning `None`.
- [ ] **Step 4: Check Windows from the Mac.** Run `rustup target add x86_64-pc-windows-msvc && cargo check --locked --target x86_64-pc-windows-msvc --all-targets`. Expected: no error. If a dependency's build script needs a C compiler, record its name and rely on Windows CI (Step 9) instead.
- [ ] **Step 5: Commit** `refactor: isolate Windows code behind per-OS backends`.
- [ ] **Step 6: Add the macOS backends as stubs.** `platform` returns `None`, `Vec::new()`, `false`, `1.0` for `system_scale`, or `Err(PlatformError::Unavailable)` whose message is `« indisponible sur Mac »`; `claim` returns `Run(None)`; `system_image` returns `DecodeError::SystemImage`. `media::macos`: the readers return `DecodeError::Media("Lecture pas encore disponible sur Mac".into())`, and `run` calls `fail` with the same text.
- [ ] **Step 7: Gate the tests** that need Media Foundation, WIC or the pipe with `cfg(windows)`: they move with the backends; in `formats.rs`, `preview.rs`, `ui/media_bar.rs`, `tab.rs`, `thumbs/pipeline.rs` gate only the tests that decode or play a media fixture. Add in `src/media/macos/mod.rs`:

```rust
#[test]
fn media_says_it_is_not_available_yet() {
    let error = crate::formats::decode(&fixture("h264_aac.mp4")).unwrap_err();
    assert_eq!(error.to_string(), "Lecture pas encore disponible sur Mac");
}
```

- [ ] **Step 8: Run** `cargo test --locked`. Expected: PASS. A failure caused by a path separator or `\r\n` in a test is fixed in the test; a failure in the code under test is reported before fixing. Known one: `watcher` tests on temp folders fail until Task 8; list them in the commit body and mark them `#[cfg_attr(target_os = "macos", ignore = "fixed in the watcher task")]`.
- [ ] **Step 9: Commit** `feat(macos): compile with stub backends`. Then ask Julien before pushing a draft PR, which runs Windows CI. Windows CI must be green before Task 3.

### Task 2: Checkpoint — the app opens and draws 3D

Suggested agent: none, done by the orchestrator with Julien's Mac.

- [ ] **Step 1:** Run `cargo run --release -- tests/fixtures/3d`. Expected: a window, `cube.glb` rendered as a tile, and `Espace` shows it in the preview.
- [ ] **Step 2:** Read the log with `RUST_LOG=info,wgpu=warn`. Expected: no `3D preview unavailable`, no wgpu validation error.
- [ ] **Step 3:** If either fails, stop and report to Julien, as the spec asks.

### Task 3: Bundle, `moz`, and paths from the Finder

Suggested agent: `sonnet-high`.

**Files:** Create `installer/macos/{build.sh,Info.plist,moz,about.toml}`; modify `src/instance/macos.rs`, `src/formats.rs`, `.gitignore` if the bundle is built outside `target/`.

**Interfaces — Produces:** `formats::extensions() -> impl Iterator<Item = &'static str>`, every supported extension; `instance::macos::file_paths(urls: &NSArray<NSURL>) -> Vec<PathBuf>`.

- [ ] **Step 1: Write the failing tests.** In `src/formats.rs`, `the_bundle_declares_every_format`: for each `extensions()`, `installer/macos/Info.plist` contains `<string>{ext}</string>`. In `src/instance/macos.rs`:

```rust
#[test]
fn only_file_urls_become_paths() {
    let urls = [file_url("/tmp/dossier é/a.png"), web_url("https://example.com/a.png")];
    let paths = file_paths(&NSArray::from_retained_slice(&urls));
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].file_name().unwrap(), "a.png");
}

#[test]
fn paths_received_before_the_ui_exists_are_kept() {
    let (tx, primary) = channel();
    tx.send(Some(PathBuf::from("/a"))).unwrap();
    assert_eq!(primary.try_iter(), [Some(PathBuf::from("/a"))]);
}
```

`channel()` builds a `Primary` and its sender without registering anything with macOS; `file_url` and `web_url` build an `NSURL`.

- [ ] **Step 2: Run** `cargo test instance` and `cargo test formats`. Expected: FAIL.
- [ ] **Step 3: Implement `instance/macos.rs`.** `claim` always returns `Run(Some(primary))`: LaunchServices guarantees the single instance. It registers an `NSApplicationWillFinishLaunchingNotification` observer that (a) sets an `NSAppleEventManager` handler for class `aevt` (0x61657674), id `odoc` (0x6f646f63), reading the direct object `----` (0x2d2d2d2d) item by item through `fileURLValue`; (b) calls `NSApp.setServicesProvider` with an object answering `openFolder:userData:error:`, which reads the file URLs of the pasteboard. Both send one `Some(path)` per item, then call `wake`. `set_target_window` does nothing: macOS brings the app forward. Keep the observer token and the handler object in the `Primary`.
- [ ] **Step 4: Write `Info.plist`** with these values: `CFBundleName` and `CFBundleDisplayName` `Image Moz`; `CFBundleIdentifier` `io.github.juliencr.image-moz`; `CFBundleExecutable` `image-moz`; `CFBundleIconFile` `icon`; versions `@VERSION@`; `LSMinimumSystemVersion` `14.0`; `NSHighResolutionCapable` true; one document type for `public.folder`, one listing the extensions through `CFBundleTypeExtensions`, both `CFBundleTypeRole` `Viewer` and `LSHandlerRank` `Alternate`; one `NSServices` entry with `NSMessage` `openFolder`, `NSPortName` `Image Moz`, menu item `Ouvrir dans Image Moz`, `NSSendFileTypes` `public.folder`.
- [ ] **Step 5: Write `moz`:**

```sh
#!/bin/sh
# Opens a folder or a file in Image Moz; the current folder by default.
target=$(realpath "${1:-.}") || exit 1
exec open -a "Image Moz" "$target"
```

- [ ] **Step 6: Write `build.sh`** (`set -euo pipefail`; the user's shell aliases `cp`, `mv`, `rm` to `-i`, so use `command cp`/`command rm`). In order: read the version from `Cargo.toml`; stop with `Image Moz tourne : quitte l'app puis relance ce script.` when `pgrep -f "^/Applications/Image Moz.app/Contents/MacOS/image-moz"` finds it; `cargo build --release --locked`; `cargo about generate --locked --fail -c installer/macos/about.toml about.hbs` plus the three font licences, as `installer/build.ps1` does, and the same hint when `cargo-about` is missing; build `icon.icns` from `assets/icon.svg` with `rsvg-convert` and `iconutil` (16 to 512, `@2x` included); assemble under `target/macos/Image Moz.app` with `LICENSE` and the notices in `Resources`; `plutil -lint`; `codesign --force -s -`; replace `/Applications/Image Moz.app`; install `moz` in `~/.local/bin`, refusing to overwrite a `moz` that does not contain `Image Moz`; warn if `~/.local/bin` is not in `PATH`; run `lsregister -f` on the app and `/System/Library/CoreServices/pbs -update`. `about.toml` is a copy of the root one with `targets = ["aarch64-apple-darwin"]`; a licence it rejects is checked against GPL-3.0 before being added.
- [ ] **Step 7: Run** `cargo test && ./installer/macos/build.sh`. Expected: PASS, then the app in `/Applications`.
- [ ] **Step 8: Checkpoint, by hand, app closed then already open:** `moz ~/dev2`; `moz` alone in a folder; right click on a folder in the Finder → `Ouvrir dans Image Moz` (in the menu or under Services); right click on a PNG → Ouvrir avec → Image Moz; a folder dropped on the Dock icon; three files of two folders opened together (two tabs, the last file of each folder selected). `pgrep -f MacOS/image-moz | wc -l` prints 1 throughout. If a path never arrives, stop and report to Julien.
- [ ] **Step 9: Commit** `feat(macos): app bundle, moz launcher and Finder integration`.

### Task 4: Windows, cursor and screens

Suggested agent: `sonnet-high`.

**Files:** `src/platform/{mod,macos,windows}.rs`, `src/app.rs` (`observe_window`, `Startup::from_config`), `src/geometry.rs` (doc comments).

**Interfaces — Produces:** `platform::desktop_scale(pixels_per_point: f32) -> f32`: desktop units per egui point. Windows returns its argument, macOS returns `1.0`. `platform::macos::flip(rect: NSRect, primary_height: f64) -> PxRect`.

Decision: on macOS the desktop unit of `PxRect`, `WindowBounds`, `BarGeometry::scale` and `cursor_pos` is the point. `observe_window` replaces `ctx.pixels_per_point()` by `platform::desktop_scale(ctx.pixels_per_point())` for everything it computes and returns; `system_scale()` returns `1.0` on macOS. Window handles are `NSWindow.windowNumber` as `isize`: unlike a pointer, a stale one is harmless.

- [ ] **Step 1: Write the failing tests** in `src/platform/macos.rs`:

```rust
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
    assert_eq!(foreground_own_window(), None);
}

#[test]
fn the_desktop_unit_is_the_point() {
    assert_eq!(super::super::desktop_scale(2.0), 1.0);
}
```

- [ ] **Step 2: Run** `cargo test platform`. Expected: FAIL.
- [ ] **Step 3: Implement**, with these sources: `monitor_work_areas` from `NSScreen.screens` `visibleFrame` (index 0 is the primary); `cursor_pos` from `NSEvent.mouseLocation`; `primary_button_down` from `NSEvent.pressedMouseButtons & 1`; `foreground_own_window` from `NSApp.keyWindow`; `top_level_window_at` from `NSWindow.windowNumberAtPoint:belowWindowWithWindowNumber:0`, unflipping the point; `find_own_window` over visible `NSApp.windows`, 2-unit tolerance; `raise_window` deminiaturizes, `makeKeyAndOrderFront`, then activates the app; `raise_any_own_window` takes the first of `NSApp.orderedWindows`. `enable_dpi_awareness` does nothing.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS, `app::tests::a_stored_window_opens_at_its_pixels_whatever_the_scale` included.
- [ ] **Step 5: Check by hand:** detach a tab by dragging it off the bar (the window opens under the cursor); drag it back into the other window's bar; drop it on a bar covered by another app's window (nothing is inserted there); quit and reopen (windows come back in place). Repeat across two screens of different scales if one is available, else say so in the report.
- [ ] **Step 6: Commit** `feat(macos): window placement, tab detaching and focus`.

### Task 5: Clipboard, open and reveal

Suggested agent: `sonnet-medium`.

**Files:** `src/platform/macos.rs`; `src/app.rs:1234` (`"\r\n"` joins paths: use `platform::LINE_BREAK`).

**Interfaces — Produces:** `platform::LINE_BREAK: &str` (`"\r\n"` on Windows, `"\n"` on macOS); `macos::write_files(board: &NSPasteboard, files: &[PathBuf], bitmap: Option<&RgbaImage>) -> Result<(), PlatformError>`.

- [ ] **Step 1: Write the failing test**, on `NSPasteboard::pasteboardWithUniqueName()` so that the user's clipboard is never touched:

```rust
#[test]
fn files_and_the_focused_picture_share_the_clipboard() {
    let board = NSPasteboard::pasteboardWithUniqueName();
    let bitmap = RgbaImage::from_pixel(4, 4, Rgba([10, 20, 30, 255]));
    write_files(&board, &[a.clone(), b.clone()], Some(&bitmap)).unwrap();
    assert_eq!(read_files(&board), [a.clone(), b]);
    assert_eq!(image::load_from_memory(&png_of(&board).unwrap()).unwrap().to_rgba8(), bitmap);
    write_files(&board, &[a.clone()], None).unwrap();
    assert!(png_of(&board).is_none(), "the earlier picture is gone");
}
```

`a` is named `é a.png`. `read_files` and `png_of` are test helpers; compare paths through `canonicalize`.

- [ ] **Step 2: Run** `cargo test platform`. Expected: FAIL.
- [ ] **Step 3: Implement.** `clearContents`, then `writeObjects` with one `NSPasteboardItem` per file (`public.file-url`), the first one also carrying `public.png`. `copy_files_and_bitmap` and `copy_text` use `generalPasteboard`. `open_default` uses `NSWorkspace.openURL`, `reveal_in_file_manager` uses `activateFileViewerSelectingURLs`; failures are logged, never raised.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Check by hand:** `Cmd+C` on one then three tiles, pasted in the Finder (files) and in Discord (one tile: the picture or the file, no error); `Cmd+Option+C` pasted in a text editor; double click; `Afficher dans le Finder`.
- [ ] **Step 6: Commit** `feat(macos): clipboard, default app and Finder reveal`.

### Task 6: Drag files out

Suggested agent: `sonnet-high`.

**Files:** `src/platform/{mod,windows,macos}.rs`, `src/app.rs` (`dragged_out`, `run_drag_out`, `handle_input`).

**Interfaces — Produces:** in `platform/mod.rs`, `#[derive(Clone, Default)] pub struct DragEnd(Arc<OnceLock<Instant>>)` with `finish(&self)` and `ended_at(&self) -> Option<Instant>`; `drag_files(hwnd: isize, files: &[PathBuf]) -> Result<DragEnd, PlatformError>`. In `app.rs`, `fn is_own_drop(dragged: Option<&(Vec<PathBuf>, DragEnd)>, path: &Path) -> bool`.

- [ ] **Step 1: Write the failing test** in `src/app.rs`:

```rust
#[test]
fn our_own_files_are_ignored_while_and_just_after_they_are_dragged() {
    let (file, other) = (PathBuf::from("/a.png"), Path::new("/b.png"));
    let dragged = (vec![file.clone()], DragEnd::default());
    assert!(is_own_drop(Some(&dragged), &file), "the drop comes before the end of the drag");
    assert!(!is_own_drop(Some(&dragged), other));
    dragged.1.finish();
    assert!(is_own_drop(Some(&dragged), &file));
    assert!(!is_own_drop(None, &file));
}
```

- [ ] **Step 2: Run** `cargo test our_own_files`. Expected: FAIL.
- [ ] **Step 3: Implement.** Windows calls `finish()` before returning, since its loop is modal: the 1 s `OWN_DROP_FOR` window is unchanged. macOS starts `beginDraggingSessionWithItems:event:source:` on the content view, with one `NSDraggingItem` per existing file (`NSURL` writer, 64 pt `NSWorkspace.iconForFile` image), and a synthesized `LeftMouseDragged` event at the cursor, because the frame is not drawn inside a mouse event. The `NSDraggingSource` allows `NSDragOperationCopy` only, inside and outside the app. Its `draggingSession:endedAtPoint:operation:` calls `finish()` and sends the window a synthesized `LeftMouseUp`, without which egui believes the button is still held. An empty file list is `Err(PlatformError::FormatMissing)`.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Check by hand:** drag one tile, then a selection of three, to the Finder (copies; the originals stay), to Discord, and onto Image Moz itself (nothing opens). Cancel one with `Échap`. After each, a simple click selects normally: no stuck button. Drag from the preview's banner.
- [ ] **Step 6: Commit** `feat(macos): drag files out`.

### Task 7: Names compare the same whatever their accents

Suggested agent: `sonnet-low`.

**Files:** Create `src/paths.rs`; modify `src/config.rs:110-120`, `src/library.rs:82,97,260`, `src/thumbs/mod.rs:25`, `src/lib.rs`.

**Interfaces — Produces:** `paths::fold(text: &str) -> String`: lowercase; on macOS also Unicode NFC.

- [ ] **Step 1: Write the failing tests** (`cfg(target_os = "macos")`): in `config.rs`, `folder_key(Path::new("/a/dossier e\u{301}")) == folder_key(Path::new("/a/dossier é"))`; in `library.rs`, a library holding `e\u{301}te\u{301}.png` filtered by the text `été` returns it; in `windows.rs`, a tab opened on one form is found by `find_folder` with the other.
- [ ] **Step 2: Run** `cargo test`. Expected: the three FAIL.
- [ ] **Step 3: Implement** `fold` and use it at the listed lines, which lowercase today. Displayed names and paths given to the system stay untouched.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Commit** `fix(macos): treat composed and decomposed names as equal`.

### Task 8: Watching folders

Suggested agent: `sonnet-medium`.

**Files:** `src/watcher.rs`.

**Interfaces — Produces:** `fn rebase(path: &Path, real: &Path, root: &Path) -> PathBuf`: `path` with the prefix `real` replaced by `root`, unchanged when it is elsewhere.

- [ ] **Step 1: Write the failing tests.** `rebase("/private/tmp/x/a.png", "/private/tmp/x", "/tmp/x") == "/tmp/x/a.png"`, and `/other/a.png` unchanged. With the module's existing watcher test helpers, macOS only: a folder watched through a symlink reports a new `é.png` as `root.join("é.png")`; a file replaced by `fs::rename` from a temporary file, and one rewritten in place, end with an update and never with a final `FsChange::Remove`.
- [ ] **Step 2: Run** `cargo test watcher`. Expected: FAIL.
- [ ] **Step 3: Implement.** On macOS, canonicalize `root` once in `start` and rebase every event path before `handle_batch`. In `removed`, on macOS, a supported path that still exists goes to `touch` instead of `FsChange::Remove`: FSEvents merges create, rename and remove flags of one path. Remove the `ignore` attributes added in Task 1.
- [ ] **Step 4: Run** `cargo test watcher` five times. Expected: PASS each time.
- [ ] **Step 5: Commit** `fix(macos): map watcher events to the opened folder`.

### Task 9: HEIC, HEIF and AVIF

Suggested agent: `sonnet-medium`.

**Files:** `src/system_image/macos.rs`, `src/formats.rs` (tests), fixture `tests/fixtures/img/tiny.heic`.

- [ ] **Step 1: Make the fixture:** `sips -s format heic` on a 16×16 PNG, left half red, right half blue.
- [ ] **Step 2: Write the failing tests.** In `formats.rs`, `decode_avif_when_the_codec_is_installed` must not take its "skipped" branch on macOS; its twin for `tiny.heic` expects 16×16, red at (2, 8), blue at (13, 8), tolerance 40. In `system_image/macos.rs`, `orientation_is_applied`: write a 16×8 HEIC with `CGImageDestination` and `kCGImagePropertyOrientation` 6, expect `dimensions` and `decode` to both give (8, 16). `corrupt_heif_…` accepts `DecodeError::SystemImage`.
- [ ] **Step 3: Run** `cargo test`. Expected: FAIL.
- [ ] **Step 4: Implement** with ImageIO: `dimensions` from the source's `PixelWidth`/`PixelHeight`, swapped for orientations 5 to 8; `decode` through `CGImageSourceCreateThumbnailAtIndex` with `CreateThumbnailFromImageAlways`, `CreateThumbnailWithTransform` and the long side as maximum size, drawn into an sRGB RGBA8 premultiplied `CGBitmapContext`, then unpremultiplied. Refuse more than `1 << 28` pixels, like Windows. The error text is `Image illisible par macOS`.
- [ ] **Step 5: Run** `cargo test`. Expected: PASS.
- [ ] **Step 6: Commit** `feat(macos): decode HEIC and AVIF with ImageIO`.

### Task 10: Scratchpads

Suggested agent: `sonnet-low`.

**Files:** `src/scratchpads.rs`, `src/ui/scratchpads.rs`.

**Interfaces — Produces:** `Origin::Mac` (macOS only); `scratchpads::HAS_SOURCES: bool`, false on macOS.

- [ ] **Step 1: Write the failing test**, macOS only: `discover(SourceFilter::Wsl)` returns one source of origin `Mac`, whose `temp_dirs` is `/private/tmp/claude-<uid>` and whose `project_dirs` is `~/.claude/projects`; the stored filter has no effect.
- [ ] **Step 2: Run** `cargo test scratchpads`. Expected: FAIL.
- [ ] **Step 3: Implement.** The uid is the owner of the home folder (`std::os::unix::fs::MetadataExt::uid`). `CLAUDE_CONFIG_DIR` is honoured, as today. `restorable_now` never looks for `wsl.exe`. In the UI, when `HAS_SOURCES` is false, hide the separator, the `Sources` label, the three radio buttons and the origin badge, and give the badge's width to the title. The stored setting is neither read nor reset.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Check by hand:** every non-empty scratchpad with a session is listed; `Avancé` adds the others.
- [ ] **Step 6: Commit** `feat(macos): list this Mac's scratchpads`.

### Task 11: Shortcuts, labels, trackpad and symbols

Suggested agent: `sonnet-medium`.

**Files:** Create `src/shortcuts.rs`; modify `src/app.rs:127-133,192-210,891-901,938-942`, `src/ui/preview_view.rs:146-164`, `src/ui/{tabbar,empty,gallery,scratchpads,toolbar,theme}.rs`, `src/tab.rs:220`.

**Interfaces — Produces**, in `shortcuts`:

| Item | Windows | macOS |
|---|---|---|
| `TAB_SWITCH: Modifiers` | `COMMAND` | `CTRL` |
| `take_detach(&mut InputState) -> bool`, fresh `Espace` without `Maj` | with `Ctrl`, no `Alt` | with `Option`, no `Cmd` |
| `rescan_pressed(&InputState) -> bool` | `F5` | `F5` or `Cmd+R` |
| `NEW_TAB` | `Ctrl+T` | `Cmd+T` |
| `SCRATCHPADS` | `Ctrl+Maj+S` | `Cmd+Maj+S` |
| `RESCAN` | `F5` | `Cmd+R` |
| `REVEAL_FILE` | `Afficher dans l'Explorateur` | `Afficher dans le Finder` |
| `REVEAL_FOLDER` | `Ouvrir dans l'Explorateur` | `Ouvrir dans le Finder` |
| `OPEN_HINT` | `ou clic droit sur un dossier dans l'Explorateur › Ouvrir dans Image Moz` | `ou clic droit sur un dossier dans le Finder › Ouvrir dans Image Moz` |

and in `app.rs`, `fn zoom_steps(events: &[egui::Event], rest: &mut f32) -> i32`.

- [ ] **Step 1: Write the failing tests** in `app.rs`. `tab_shortcuts_need_ctrl_and_tell_shift_apart` and `only_a_window_preview_detaches_with_ctrl_space` build their modifiers per OS from the table; on macOS also assert that `Cmd+Tab` and `Cmd+Espace` do nothing. For the wheel:

```rust
#[test]
fn a_trackpad_zooms_one_step_per_notch() {
    let mut rest = 0.0;
    let points = |y| wheel(MouseWheelUnit::Point, y, Modifiers::COMMAND);
    assert_eq!(zoom_steps(&[points(15.0)], &mut rest), 0);
    assert_eq!(zoom_steps(&[points(15.0), points(15.0)], &mut rest), 1);
    assert_eq!(zoom_steps(&[points(-120.0)], &mut rest), -2);
    let mut rest = 0.0;
    assert_eq!(zoom_steps(&[wheel(MouseWheelUnit::Line, 3.0, Modifiers::COMMAND)], &mut rest), 1);
    assert_eq!(zoom_steps(&[wheel(MouseWheelUnit::Line, 3.0, Modifiers::NONE)], &mut rest), 0);
}
```

- [ ] **Step 2: Run** `cargo test`. Expected: FAIL.
- [ ] **Step 3: Implement.** `zoom_steps`: a `Line` or `Page` event counts one step by its sign, as today; `Point` events add `delta.y / 40.0` to `rest`, and whole steps are taken out of it, truncating towards zero. The remainder lives in `ImageMozApp`. In `show_model`, macOS also accepts the primary button for orbit, and `Maj` + primary for pan; the middle button keeps working. `install_fonts` reads `/System/Library/Fonts/Apple Symbols.ttf` on macOS. Replace every listed label by its constant: `rg "Ctrl|Explorateur|F5" src --type rust` then only matches `shortcuts.rs`, comments and test names.
- [ ] **Step 4: Run** `cargo test`. Expected: PASS.
- [ ] **Step 5: Check by hand:** every shortcut of the spec's table; `Option+Espace` in the grid and in the preview; a GLB turned, panned and zoomed on the trackpad; no empty square in place of a symbol, in both themes.
- [ ] **Step 6: Commit** `feat(macos): native shortcuts, labels and trackpad gestures`.

### Task 12: A tile says why it has no thumbnail

Suggested agent: `sonnet-low`.

**Files:** `src/formats.rs`, `src/thumbs/{mod,pipeline}.rs`, `src/library.rs`, `src/ui/gallery.rs`, `src/media/macos/reader.rs`.

**Interfaces — Produces:** `DecodeError::Unavailable(String)`, displayed as its text; `ThumbOutcome::Unavailable(String)`; `Entry::unavailable: Option<String>`; `Placeholder::Unavailable`. Step 2 uses it for the FFmpeg installation text. A tile in error only says « Illisible » today.

- [ ] **Step 1: Write the failing tests.** In `pipeline.rs`, `an_unavailable_format_keeps_its_reason`: a decoder returning `DecodeError::Unavailable("x".into())` gives `ThumbOutcome::Unavailable("x")`, for a thumbnail and for a probe. In `gallery.rs`, next to `retry_failed_gives_broken_files_another_attempt`: `retry_failed` also clears `unavailable`.
- [ ] **Step 2: Run** `cargo test`. Expected: those tests FAIL.
- [ ] **Step 3: Implement.** Draw it like `Placeholder::NoPreview`, with the reason as text, wrapped to the tile's width, and the full reason as the tile's tooltip. It does not count as « illisible » in the status bar. The macOS media stub returns it for « Lecture pas encore disponible sur Mac ».
- [ ] **Step 4: Run** `cargo test`. Expected: PASS. Look at a video and a sound in the three layouts, smallest and largest tile size.
- [ ] **Step 5: Commit** `feat(ui): say why a file has no thumbnail`.

### Task 13: CI

Suggested agent: `sonnet-low`.

**Files:** `.github/workflows/ci.yml`.

- [ ] **Step 1:** Add two jobs on `macos-latest`, same steps and timeouts as the Windows ones, with no artifact: `test-macos` (`cargo test --locked`) and `clippy-macos`. Do not rename the Windows jobs.
- [ ] **Step 2:** With Julien's go-ahead, push and read the run. A test that needs a screen, a GPU or audio missing from the runner is skipped by its full name, with the reason in the comment above the list, as on Windows. Any other failure is fixed.
- [ ] **Step 3: Commit** `ci: build and test on macOS`.

### Task 14: Documentation

Suggested agent: `sonnet-low`.

**Files:** `README.md` (English), `docs/spec.md`, `docs/distribution.md` (French).

- [ ] **Step 1:** README: Windows and macOS; install on macOS with `./installer/macos/build.sh` and its tools (`rustup`, `cargo-about`, `librsvg`); videos and sounds not played yet on macOS; shortcuts that differ. `docs/spec.md`: a macOS section with the decisions of the design doc, by reference rather than copied. `docs/distribution.md`: what `build.sh` writes and where, how to uninstall (the app, `~/.local/bin/moz`, `~/Library/Application Support/image-moz`), and the folder access prompts after an update.
- [ ] **Step 2:** Run `node ~/.claude/skills/anti-slop/scripts/slop.mjs docs/distribution.md --profile doc`. Expected: no new error.
- [ ] **Step 3: Commit** `docs: macOS install and behaviour`.

### Task 15: Acceptance

Suggested agent: none, with Julien.

- [ ] **Step 1:** Reinstall with `build.sh` and go through the spec's step 1 acceptance list, app closed then open.
- [ ] **Step 2:** Change the layout, open three tabs, quit with `Cmd+Q`, reopen: the layout and the tabs are back. Same by closing the last window.
- [ ] **Step 3:** With a folder shown, run a script that writes, replaces and deletes a PNG once a second for a minute. Expected: the grid follows, no tile is lost or doubled.
- [ ] **Step 4:** A video and a sound show their name, their badge and `Lecture pas encore disponible sur Mac`; copy, drag and double click work on them.
- [ ] **Step 5:** `cargo test --locked`, `cargo clippy --locked --all-targets`, Windows CI green, `comment-budget.sh master` silent. Report what could not be tested, the second screen in particular.
