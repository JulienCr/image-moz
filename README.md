<p align="center">
  <img src="assets/icon-256.png" alt="Image Moz icon" width="128">
</p>

# Image Moz

[![CI](https://github.com/JulienCr/image-moz/actions/workflows/ci.yml/badge.svg)](https://github.com/JulienCr/image-moz/actions/workflows/ci.yml)

A folder viewer for Windows. Open a folder and its images, 3D models, videos and
sounds show up in a grid, which updates as soon as a file is added, changed or
removed. It was built to watch the folder where Blender, a script or an agent
drops its renders.

The app is read-only: it never deletes or renames a file. Its interface is in French.

## Features

- Three layouts: grid, justified rows (Flickr style) and bento mosaic.
- Detachable tabs, multiple windows, session restored at launch.
- Recursive mode, with one collapsible section per subfolder.
- Filters by name, by type and for today's files.
- Full-window preview with zoom, or a viewer in its own window.
- Orbit around 3D models, play videos and sounds.
- Copy to Explorer, Discord or Claude with `Ctrl+C` or drag and drop.
- WSL folders are supported, polled every 2 seconds.
- Scratchpads tab: Claude Code's working folders, linked to their sessions.

## Formats

| Type | Formats |
|---|---|
| Images | PNG, JPEG, WebP, BMP, GIF (first frame), TIFF, EXR, HDR, SVG, PSD, HEIC, HEIF, AVIF |
| 3D models | GLB, glTF, OBJ, STL, 3MF, `.blend` (embedded thumbnail) |
| Video | MP4, MOV, WebM, MKV |
| Audio | WAV, MP3, OGG |

HEIC, AVIF, H.265 and AV1 rely on Windows codecs. If one is missing, the error
message names the extension to install from the Microsoft Store.

## Install

Download `image-moz-setup-<version>.exe` from the
[releases page](https://github.com/JulienCr/image-moz/releases). The installer asks
for administrator rights and adds:

- a Start menu shortcut;
- an "Ouvrir dans Image Moz" (open in Image Moz) entry to the right-click menu,
  under "Show more options" on Windows 11;
- the `moz` command to the `PATH`.

Windows N editions need the Media Feature Pack, otherwise the app does not start.

## Usage

```powershell
moz               # open the current folder
moz D:\renders    # open a folder
moz render.png    # open the parent folder and select the file
```

`moz` also works from a WSL shell.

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

You need Windows and Rust with the MSVC toolchain.

```powershell
cargo run -- D:\renders      # run the app on a folder
cargo test                   # unit tests
pwsh tests\e2e\run.ps1       # end-to-end tests, takes over the mouse
./installer/build.ps1        # installer, needs Inno Setup 6 and cargo-about
```

CI skips a few media tests that its machines cannot run: run `cargo test` locally
before changing media playback or AVIF decoding.

These documents are in French:

- [Specification](docs/spec.md): expected behaviour and decisions.
- [Distribution](docs/distribution.md): icon, installer and publishing a version.
- [End-to-end tests](tests/e2e/README.md): requirements and troubleshooting.

Commits follow [Conventional Commits](https://www.conventionalcommits.org/):
release-please derives the version number and the changelog from them.

## License

Image Moz is released under the [GNU General Public License v3.0](LICENSE): you can
use, change and share it, and any version you distribute must stay under the same
license with its source code. The installer ships the licenses of the libraries and
fonts it includes.
