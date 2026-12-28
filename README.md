<p align="center">
  <img src="assets/icon-256.png" alt="Image Moz icon" width="128">
</p>

# Image Moz

[![CI](https://github.com/JulienCr/image-moz/actions/workflows/ci.yml/badge.svg)](https://github.com/JulienCr/image-moz/actions/workflows/ci.yml)

A folder viewer for Windows and macOS. Open a folder and its images, 3D models, videos and
sounds show up in a grid, which updates as soon as a file is added, changed or
removed. It was built to watch the folder where Blender, a script or an agent
drops its renders.

The app is read-only: it never deletes or renames a file. Its interface is in French.
On macOS it needs version 14 or later on Apple Silicon.

## Features

- Three layouts: grid, justified rows (Flickr style) and bento mosaic.
- Detachable tabs, multiple windows, session restored at launch.
- Recursive mode, with one collapsible section per subfolder. Images show up while
  the folder is still being read, and folders can be ignored by name pattern
  (`chrome-*`, `profiles/chrome-*`) from the "Ignorés" button or a right click on a
  section header.
- Filters by name, by type and for today's files.
- Full-window preview with zoom, or a viewer in its own window.
- Orbit around 3D models; play videos and sounds.
- Copy to Explorer, the Finder, Discord or Claude with `Ctrl+C` (`Cmd+C`) or drag and drop.
- WSL folders are supported, polled every 2 seconds.
- Scratchpads tab: Claude Code's working folders, linked to their sessions.

## Formats

| Type | Formats |
|---|---|
| Images | PNG, JPEG, WebP, BMP, GIF (first frame), TIFF, EXR, HDR, SVG, PSD, HEIC, HEIF, AVIF |
| 3D models | GLB, glTF, OBJ, STL, 3MF, `.blend` (embedded thumbnail) |
| Video | MP4, MOV, WebM, MKV |
| Audio | WAV, MP3, OGG |

On Windows, HEIC, AVIF, H.265 and AV1 rely on system codecs. If one is missing, the
error message names the extension to install from the Microsoft Store. On macOS,
HEIC and AVIF need nothing to install.

Video and sound are decoded by Windows on Windows and by macOS on a Mac. On a Mac,
MKV, WebM, the other files macOS refuses (OGG on macOS 14) and pictures it cannot
decode (VP9 in an MP4) need your own FFmpeg, which the app does not ship:

```sh
brew install ffmpeg
```

It is optional: everything macOS reads plays without it. With it, those files get a
thumbnail, and opening one converts it into a cache of 2 GB at most. The original is
left untouched.

Known limits on a Mac:

- if the app crashes, a conversion may keep running;
- some HDR videos in WebM may look dull once converted;
- without FFmpeg, a VP9 video in an MP4 is reported as unreadable in the grid, and its
  preview says « Vidéo illisible : Aucune image lisible dans cette vidéo » without
  playing its sound.

## Install

### Windows

Download `image-moz-setup-<version>.exe` from the
[releases page](https://github.com/JulienCr/image-moz/releases). The installer asks
for administrator rights and adds:

- a Start menu shortcut;
- an "Ouvrir dans Image Moz" (open in Image Moz) entry to the right-click menu,
  under "Show more options" on Windows 11;
- the `moz` command to the `PATH`.

Windows N editions need the Media Feature Pack, otherwise the app does not start.

### macOS

There is no download: the app has no notarised signature, so you build it on your own
Mac. You need:

- the Xcode command line tools (`xcode-select --install`);
- [`rustup`](https://rustup.rs) with Rust 1.92 or later;
- `cargo-about` (`cargo install cargo-about --features cli`);
- `librsvg` (`brew install librsvg`).

```sh
./installer/macos/build.sh
```

The script installs `Image Moz.app` in `/Applications` and the `moz` command in
`~/.local/bin`, which must be on your `PATH`. In the Finder, right-click a folder and
choose "Ouvrir dans Image Moz" (possibly under "Services"), or drop it on the Dock
icon. See [Distribution](docs/distribution.md) to uninstall.

## Usage

```sh
moz               # open the current folder
moz renders       # open a folder
moz render.png    # open the parent folder and select the file
```

On Windows, `moz` also works from a WSL shell.

The keys below are the Windows ones. On macOS, `Cmd` replaces `Ctrl`, with these
exceptions:

| Action | Windows | macOS |
|---|---|---|
| next / previous tab | `Ctrl+Tab` / `Ctrl+Shift+Tab` | the same, with `Ctrl` |
| viewer in its own window | `Ctrl+Space` | `Cmd+Enter` |
| rescan the folder | `F5` | `F5` or `Cmd+R` |
| orbit a 3D model | middle-button drag | drag, left or middle button |
| pan a 3D model | `Shift` + middle-button drag | `Shift` + drag |

| Input | Action |
|---|---|
| `Space` | full-window preview, or play / pause |
| `Ctrl+Space` | viewer in its own window |
| `1` `2` `3` | grid, justified rows, bento |
| `Ctrl+wheel` | tile size |
| `Ctrl+C` / `Ctrl+Alt+C` | copy the files / their paths |
| `P` | pin or unpin |
| `Ctrl+T` / `Ctrl+W` | open / close a tab |
| `Ctrl+Shift+S` | Scratchpads tab |
| `F5` | rescan the folder |

The [specification](docs/spec.md) has the full list.

## Development

You need Rust 1.92 or later, with the MSVC toolchain on Windows.

```powershell
cargo run -- renders         # run the app on a folder
cargo test                   # unit tests
pwsh tests\e2e\run.ps1       # end-to-end tests (Windows), takes over the mouse
./installer/build.ps1        # Windows installer, needs Inno Setup 6 and cargo-about
```

On macOS, the media tests also need FFmpeg (`brew install ffmpeg`).

CI skips a few media tests that its machines cannot run: run `cargo test` locally
before changing media playback or AVIF decoding.

These documents are in French:

- [Specification](docs/spec.md): expected behaviour and decisions.
- [Distribution](docs/distribution.md): icon, Windows installer, macOS build and publishing.
- [End-to-end tests](tests/e2e/README.md): requirements and troubleshooting.

Commits follow [Conventional Commits](https://www.conventionalcommits.org/):
release-please derives the version number and the changelog from them.

## License

Image Moz is released under the [GNU General Public License v3.0](LICENSE): you can
use, change and share it, and any version you distribute must stay under the same
license with its source code. The installer ships the licenses of the libraries and
fonts it includes.
