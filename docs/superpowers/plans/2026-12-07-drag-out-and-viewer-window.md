# Drag-out and detached viewer Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: superpowers:executing-plans (native execution in this session).

**Goal:** Drag files out of Image Moz, and open images in independent viewer windows with Ctrl+Space.

**Architecture:** A viewer is an `AppWindow` with `viewer: Some(Viewer)` and no tabs, so placement,
closing and root succession are shared with grid windows. Drag-out uses the shell's own data object and
drop source (`SHDoDragDrop`, copy effect only).

**Tech Stack:** Rust, egui/eframe 0.35, `windows` 0.62.

**Spec:** `docs/superpowers/specs/2026-12-07-drag-out-and-viewer-window-design.md`

## Global Constraints

- Drag is copy only; the app stays read-only.
- Code and comments in English, UI strings in French.
- No new dependency.

## Review Focus

- Closing the grid while a viewer lives must not lose the saved session.
- A forwarded launch with only viewers open must still open a grid window.
- A drop of our own drag onto Image Moz does nothing.
- Closing the last tab of the only grid window keeps it open and empty, viewers or not.
- A deleted or rewritten file in a viewer.

## Task 1: `Windows` knows viewers

Files: `src/windows.rs`, `src/viewer.rs` (new), `src/lib.rs`.
Produces: `Viewer::open(ctx, files, index)`, `Viewer::step(ctx, delta)`, `Viewer::refresh(ctx)`,
`Windows::add_viewer(viewer, fitted) -> WindowId`, `Windows::grid_window() -> Option<WindowId>`.
Tests in `windows.rs` (session excludes viewers and keeps the closed grid; root succession; emptied grid
root stays) and `viewer.rs` (stepping skips deleted files). `cargo test`, commit.

## Task 2: Viewer window UI and Ctrl+Space

Files: `src/app.rs`, `src/config.rs` (`viewer_bounds: Option<WindowBounds>`), `src/preview.rs`
(`reload`, `deleted`), `src/ui/preview_view.rs`, `src/geometry.rs` (`cascade`).
Tests: `cascade` offsets an occupied position; e2e scenario `15-viewer.ps1`. Commit.

## Task 3: Drag-out

Files: `src/platform.rs` (`drag_files(hwnd, &[PathBuf])`), `src/ui/gallery.rs` (`Output::drag_started`),
`src/ui/preview_chrome.rs` (`Nav::DragFile` from the banner name), `src/app.rs`, `Cargo.toml`.
Manual check in a real drop target. Update `docs/spec.md`. Commit.
