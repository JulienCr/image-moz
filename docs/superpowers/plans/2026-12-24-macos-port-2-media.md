# macOS port, step 2: video and sound — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** On macOS, videos and sounds get a thumbnail and play in the preview, with FFmpeg taking over for the files macOS refuses.

**Architecture:** The macOS backend of `media` (created as a stub in step 1) reads files with AVFoundation: `AVAssetImageGenerator` and `AVAssetReader` for the grid, `AVPlayer` with an `AVPlayerItemVideoOutput` for the preview. When macOS refuses a file, the user's own FFmpeg gives the thumbnail directly, and converts the file into a cached MP4 that the same player opens.

**Tech Stack:** Step 1's stack, plus `objc2-av-foundation`, `objc2-core-media`, `objc2-core-video`, `objc2-core-audio-types` 0.3, `libtest-mimic` 0.8 (dev), FFmpeg from Homebrew (never bundled).

**Spec:** `docs/superpowers/specs/2026-12-24-macos-port-design.md`, section « Étape 2 », and `docs/spec.md` §17.
**Requires:** `docs/superpowers/plans/2026-12-24-macos-port-1-images.md`, complete and accepted by Julien.

## Global Constraints

- Step 1's global constraints still apply. Line numbers below refer to Windows code as it was before step 1 moved it.
- FFmpeg is not bundled. It is looked up in `/opt/homebrew/bin`, `/usr/local/bin`, then `PATH`, every time: installing it needs no restart, only `Cmd+R`. `IMAGE_MOZ_FFMPEG_DIR`, when set, replaces the three places, like the app's other test overrides.
- Missing FFmpeg: « Format non lu par macOS. Installez FFmpeg : `brew install ffmpeg` ».
- During a conversion: « Conversion… 42 % », over the thumbnail.
- MKV and WebM go straight to FFmpeg. For every other format macOS is tried first.
- Copied as is: H.264, H.265, AAC, MP3. Everything else becomes H.264 (`h264_videotoolbox`) and AAC. First video stream and first audio stream only.
- Converted files live in the app's cache folder, 2 GB at most, oldest read first out. Nothing is ever written next to the original.
- Frame of the grid: at 10 % of the duration, 3 s at most. Four videos decoded at once at most (`thumbs/pipeline.rs`, already common).
- Copy and drag always give the original file.
- Tests never make a sound: `Volume { level: 0.0, muted: true }`.

## Review Focus

1. Quitting the app during a conversion: no `ffmpeg` process survives and no partial file stays (Task 6).
2. An MP3 or OGG with cover art is a sound, not a one-frame video (Task 4).
3. A WebM with odd dimensions, 10-bit colour or no sound converts and plays (Task 5).
4. A corrupt MP4 says it is unreadable, and does not tell the user to install FFmpeg (Tasks 4 and 6).
5. The same MKV opened in the preview and in a detached viewer at once: both play, one cached file (Task 5).

## Verified before planning (2026-12-24, macOS 26.5.2, M3)

- `AVPlayer` driven from a background thread loads only while the main run loop turns. Under `cargo test` it stays at `status == unknown` for ever; in the app, winit runs that loop.
- With the loop running: ready in 0.3 to 0.4 s, first frame while paused in about 20 ms, exact seeks while paused in 3 to 7 ms with the right picture.
- `AVPlayerItemVideoOutput` returns `rot90.mp4` as 160×90: the rotation is ours to apply. `presentationSize` is already 90×160.
- `tone.ogg` never gets within 20 ms of its duration: the end must come from `AVPlayerItemDidPlayToEndTime`.
- `AVAssetImageGenerator.copyCGImageAtTime` (rotation applied) and `AVAssetReader` (32-bit float) work without the main run loop.
- Refused with « Cannot Open » or without tracks: `h264_aac.mkv`, `audio_only.mkv`, `av1_opus.webm`, `vp9_opus.webm`. ProRes is read.
- FFmpeg 9.0.1, 20 s of 1080p without sound: 0.06 s to copy an H.264 MKV, 3 s to convert a VP9 WebM.

## File Structure

| File | Responsibility |
|---|---|
| `src/media/macos/mod.rs` | choice between macOS and FFmpeg, error texts |
| `src/media/macos/reader.rs` | thumbnails, sizes and waveforms with AVFoundation |
| `src/media/macos/engine.rs` | the player thread |
| `src/media/macos/av_player.rs` | the `AVPlayer` objects behind a small Rust interface |
| `src/media/macos/ffmpeg.rs` | finding, probing, extracting and converting |
| `src/media/macos/converted.rs` | the cache of converted files |
| `src/lru.rs` | purge of a cache folder, shared with `thumbs/cache.rs` |
| `tests/media_player.rs`, `tests/media_player/cases.rs` | player behaviour, on both systems |

## Tasks

### Task 1: Thumbnails, sizes and waveforms from macOS

Suggested agent: `sonnet-medium`.

**Files:** `src/media/macos/{mod,reader}.rs`, `Cargo.toml`, tests of `src/formats.rs`, `src/thumbs/pipeline.rs`.

**Interfaces — Produces:** in `macos/reader.rs`
```rust
pub enum Refused { ByMacos, Failed(DecodeError) }
pub fn video_dimensions(path: &Path) -> Result<(u32, u32), Refused>;
pub fn video_frame(path: &Path) -> Result<(RgbaImage, Option<Duration>), Refused>;
pub fn waveform(path: &Path) -> Result<(RgbaImage, Option<Duration>), Refused>;
```
`ByMacos` means that no track could be opened. `media::reader` keeps its public functions, in `DecodeError`; until Task 4, `ByMacos` maps to `DecodeError::Media("Fichier multimédia illisible ou incomplet".into())`.

- [ ] **Step 1: Bring back the shared tests.** Move the tests of the Windows reader that only use `video_frame`, `video_dimensions` and `waveform` to `src/media/reader.rs`: upright picture in every container, rotation, accents in names, container without video, frame at a tenth, loud then silent halves, unreadable files, truncated streams, file not locked. On macOS, leave MKV and WebM out until Task 4 with a `const READ: &[&str]` per OS. `prores.mov` must decode on macOS. Remove the media `cfg(windows)` gates of step 1 in `formats.rs` and `thumbs/pipeline.rs`, and delete `media_says_it_is_not_available_yet`.
- [ ] **Step 2: Run** `cargo test --lib`. Expected: the moved tests FAIL with « Lecture pas encore disponible sur Mac ».
- [ ] **Step 3: Implement.** Frame: `AVAssetImageGenerator` with `appliesPreferredTrackTransform` and zero tolerances, at `min(duration / 10, 3 s)`, then at 0 when that fails; drawn into sRGB RGBA8, opaque. Reuse the `CGImage` to `RgbaImage` conversion of `system_image/macos.rs` by making it `pub(crate)`. Size: the track's `naturalSize` through `preferredTransform`, rounded. A file with sound only gets its waveform and `WAVEFORM_SIZE`. Waveform: `AVAssetReader`, 32-bit float little-endian interleaved, fed to `peaks::Peaks`. An existing file that cannot be opened for reading (`File::open` fails) is `Failed`.
- [ ] **Step 4: Run** `cargo test --lib`. Expected: PASS.
- [ ] **Step 5: Commit** `feat(macos): thumbnails and waveforms with AVFoundation`.

### Task 2: Player tests that run on both systems

Suggested agent: `sonnet-high`.

**Files:** Create `tests/media_player.rs`, `tests/media_player/cases.rs`; modify `Cargo.toml`, the Windows engine's tests, `src/media/player.rs`, `src/preview.rs`, `src/ui/media_bar.rs`.

**Interfaces — Produces:** `cases::ALL: &[(&str, fn())]`. Names keep their old path (`media::player::tests::plays_to_the_end_then_restarts`), so that `--exact --skip` in `ci.yml` still matches.

`libtest` runs every test off the main thread, where nothing turns the main run loop. Hence a target of our own.

- [ ] **Step 1: Declare the target:** `[[test]] name = "media_player"`, `harness = false`; `libtest-mimic` in dev-dependencies.
- [ ] **Step 2: Move the eleven player tests** and their helpers from the engine to `cases.rs`, on the public API only. `dropping_ends_the_thread_at_any_stage` observes the end of the thread by the last clone of its `wake` closure (`Arc::strong_count(&wake) == 1`), which replaces `Player::shared` and `Shared::exited`: remove both.
- [ ] **Step 3: Write `main`:** build one `Trial` per case and call `libtest_mimic::run` on a worker thread, with `test_threads` 1 on macOS. The main thread runs `CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.01, false)` until the worker is done, then exits with its code. On Windows it just joins the worker.
- [ ] **Step 4: Mark the unit tests** of `preview.rs` and `ui/media_bar.rs` that wait for a player with `#[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]`, and add to `cases.rs` two that cover them through `PreviewState`'s public API: `preview_plays_a_video` (first image, then a position above zero) and `preview_reload_restarts_the_file`.
- [ ] **Step 5: Run** `cargo test --test media_player` on macOS. Expected: the cases FAIL with « Lecture pas encore disponible sur Mac », and the run ends by itself. Type-check Windows as in step 1's Task 1.
- [ ] **Step 6: Commit** `test: run the player tests with a main run loop`. Windows CI must stay green.

### Task 3: Playback with AVPlayer

Suggested agent: `sonnet-high`.

**Files:** `src/media/macos/{engine,av_player}.rs`.

**Interfaces — Produces:** in `av_player.rs`
```rust
pub enum Opening { Waiting, Ready { duration: Duration, size: Option<(u32, u32)> }, Refused }
pub struct AvPlayer { /* AVPlayer, its item, its video output, the end observer */ }
impl AvPlayer {
    pub fn open(path: &Path, volume: Volume) -> Self;
    pub fn poll_opening(&mut self) -> Opening;
    pub fn play(&self);
    pub fn pause(&self);
    pub fn seek(&self, to: Duration, seq: u64);
    /// Sequence number of the last seek that completed.
    pub fn completed_seek(&self) -> u64;
    pub fn position(&self) -> Duration;
    /// True once per arrival at the end.
    pub fn take_ended(&self) -> bool;
    pub fn set_volume(&self, volume: Volume);
    /// The picture for the current position when it is new, or when `again` is set; upright, scaled to `size`.
    pub fn frame(&mut self, size: (u32, u32), again: bool) -> Option<ColorImage>;
}
```

- [ ] **Step 1:** The failing tests are Task 2's. On macOS, `unsupported_codec_fails_or_plays` accepts playing.
- [ ] **Step 2: Implement `AvPlayer`.** Muted before the item is attached. `actionAtItemEnd = Pause`. Seeks with zero tolerance before and after. End from `AVPlayerItemDidPlayToEndTimeNotification`, never from the position. Output in 32BGRA. Rotation from the track's `preferredTransform`, for 0, 90, 180 and 270 degrees. Dropping it pauses, removes the observer and detaches the item.
- [ ] **Step 3: Implement `run`** with the rules of the Windows `Worker`, which are the contract: command batches where a burst of seeks keeps the last; `deferred_seek` before ready; position that follows the request until the seek completes; no resume by itself after the end; frames at the native size until a target is set, never above it; a new target redraws while paused; 20 s loading limit with « Le chargement du fichier prend trop de temps ». Each loop turn runs in an autorelease pool. Move whatever both engines then share word for word (batch handling, output size) to `player.rs` rather than copying it.
- [ ] **Step 4: Failure texts:** a missing or unreadable file gives « Impossible d'ouvrir « {name} » »; `Refused` gives « Fichier multimédia illisible ou incomplet » until Task 6.
- [ ] **Step 5: Run** `cargo test --test media_player` five times. Expected: PASS each time, `seeking_while_paused_shows_the_new_frame_and_keeps_the_position` included.
- [ ] **Step 6: Check by hand:** a video with sound (in sync, volume, mute with `M`, `Maj` + arrows), a portrait phone video, a sound; ten minutes in a loop on a 4K file without memory growth in Activity Monitor.
- [ ] **Step 7: Commit** `feat(macos): play video and sound`.

### Task 4: Thumbnails through FFmpeg

Suggested agent: `sonnet-medium`.

**Files:** `src/media/macos/{mod,ffmpeg}.rs`.

**Interfaces — Produces:** in `ffmpeg.rs`
```rust
pub struct Tools { pub ffmpeg: PathBuf, pub ffprobe: PathBuf }
pub struct Probe { pub duration: Option<Duration>, pub video: Option<Video>, pub audio: Option<String> }
pub struct Video { pub codec: String, pub size: (u32, u32) }   // displayed, after rotation
pub fn find() -> Option<Tools>;
fn find_in(folders: &[PathBuf]) -> Option<Tools>;              // both tools, same folder
fn parse_probe(json: &[u8]) -> Result<Probe, DecodeError>;
pub fn probe(tools: &Tools, path: &Path) -> Result<Probe, DecodeError>;
pub fn frame(tools: &Tools, path: &Path, at: Duration) -> Result<RgbaImage, DecodeError>;
pub fn samples(tools: &Tools, path: &Path, on: impl FnMut(&[f32])) -> Result<(), DecodeError>;
```
and in `macos/mod.rs`, `fn needs_ffmpeg(path: &Path) -> bool` (extensions `mkv`, `webm`) and `fn refusal(path: &Path) -> DecodeError`.

- [ ] **Step 1: Write the failing tests.** `find_in` wants both tools in one folder. `parse_probe` on literal JSON: a Matroska with `h264` and `aac`; an MP3 whose only video stream has `disposition.attached_pic` 1 gives `video: None`; a rotation of -90 in `side_data_list` swaps the size; garbage is an error. `refusal`: with no tools, `a.mkv`, `a.webm` and `a.ogg` give the installation text as `DecodeError::Unavailable` (step 1, Task 12), `a.mp4`, `a.mov`, `a.mp3` and `a.wav` give « Fichier multimédia illisible ou incomplet ». Put the MKV and WebM fixtures back in the shared reader tests, and `audio_only.mkv` gets a waveform.
- [ ] **Step 2: Run** `cargo test media`. Expected: FAIL.
- [ ] **Step 3: Implement.** `ffprobe -v error -of json -show_format -show_streams`. Frame: `-ss {at}` before `-i`, `-map 0:V:0 -frames:v 1 -f image2pipe -c:v png -`, retried at 0 when empty. Samples: `-map 0:a:0 -f f32le -ac 1 -`, read as a stream. Every call has `-nostdin -v error`, a null stdin, and reads stderr on its own thread so that a full pipe cannot block. Dispatch in the readers: FFmpeg first when `needs_ffmpeg`, else after `Refused::ByMacos`; a probe that fails is « Fichier multimédia illisible ou incomplet ».
- [ ] **Step 4: Run** `cargo test --lib`. Expected: PASS. Tests that need FFmpeg fail, not skip, when it is missing on macOS.
- [ ] **Step 5: Commit** `feat(macos): thumbnails of MKV and WebM through FFmpeg`.

### Task 5: Conversion and its cache

Suggested agent: `sonnet-high`.

**Files:** Create `src/media/macos/converted.rs`, `src/lru.rs`; modify `ffmpeg.rs`, `src/thumbs/cache.rs:87-112`.

**Interfaces — Produces:**
```rust
// lru.rs — today's DiskCache::purge_to, which now calls it with the extension "imz"
pub fn purge(dir: &Path, extension: &str, ceiling: u64) -> io::Result<u64>;
// converted.rs
pub const CEILING: u64 = 2 << 30;
#[derive(Clone)] pub struct Converted { dir: PathBuf }
impl Converted {
    pub fn default_dir() -> PathBuf;                  // ~/Library/Caches/image-moz/media, or IMAGE_MOZ_MEDIA_CACHE_DIR
    pub fn open(dir: PathBuf) -> io::Result<Self>;    // also deletes *.part older than one hour
    pub fn get(&self, source: &Path) -> Option<PathBuf>;   // refreshes the modification time
    fn target(&self, source: &Path) -> io::Result<PathBuf>; // {thumbs::key_for(path, mtime, size):016x}.mp4
}
// ffmpeg.rs
pub enum Progress { Running(u8), Done(PathBuf), Failed(DecodeError) }
pub struct Conversion { /* child, partial file, final file */ }
impl Conversion {
    pub fn start(tools: &Tools, source: &Path, cache: &Converted) -> Result<Self, DecodeError>;
    pub fn poll(&mut self) -> Progress;               // never blocks
}
pub fn stop_all();                                     // kills every running conversion and deletes its partial file
fn conversion_args(probe: &Probe, source: &Path, partial: &Path) -> Vec<OsString>;
```

- [ ] **Step 1: Write the failing tests.**
  - `conversion_args`: `h264` + `aac` contains `-c:v copy` and `-c:a copy`; `hevc` adds `-tag:v hvc1`, without which macOS refuses the file; `vp9` + `opus` contains `h264_videotoolbox`, `yuv420p` and `aac`; no audio stream, no `-c:a`.
  - `converting_makes_a_file_macos_reads`: for the two MKV and the two WebM fixtures, `reader::waveform` or `reader::video_frame` of the result succeeds.
  - `odd_ten_bit_and_silent_sources_convert`: a 161×91 `yuv420p10le` VP9 clip without sound, made by the test with FFmpeg's `testsrc2`, gives a readable 162×92 file.
  - `dropping_a_conversion_leaves_nothing`: dropped while running on a 60 s clip, the child has exited and the folder is empty.
  - `two_conversions_of_one_file_both_finish`: both `Done` with the same path, one `.mp4` in the folder.
  - `a_rewritten_source_is_converted_again`: `get` returns `None` after the source changes.
  - `the_least_recently_read_goes_first`: moved from `thumbs/cache.rs` to `lru.rs`, plus a file with another extension left alone.
- [ ] **Step 2: Run** `cargo test --lib`. Expected: the new tests FAIL.
- [ ] **Step 3: Implement.** Common arguments: `-nostdin -v error -progress pipe:1 -y -i {source} -map 0:V:0? -map 0:a:0? -sn -dn -movflags +faststart -f mp4 {partial}`. Encoding adds `-vf pad=ceil(iw/2)*2:ceil(ih/2)*2 -pix_fmt yuv420p -q:v 65`, and `-b:a 192k`. The partial file is `{key}.{pid}-{n}.part`, renamed when FFmpeg exits with 0. Progress is `out_time_us` over the probed duration, 99 at most until the rename. On failure, log the last lines of stderr and show « Conversion impossible par FFmpeg ». `Drop` kills, waits, deletes. `stop_all` works from a static registry of running children. After a success, purge to `CEILING` on a thread, never removing the file just made.
- [ ] **Step 4: Run** `cargo test --lib`. Expected: PASS, and `pgrep ffmpeg` prints nothing afterwards.
- [ ] **Step 5: Commit** `feat(macos): convert refused files with FFmpeg into a bounded cache`.

### Task 6: Playing converted files

Suggested agent: `sonnet-medium`.

**Files:** `src/media/player.rs` (`Phase`), `src/media/mod.rs`, `src/media/macos/engine.rs`, `src/preview.rs` (`poll_media`), `src/ui/preview_view.rs:100,132`, `src/ui/waveform.rs:31`, `src/app.rs` (`on_exit`), `tests/media_player/cases.rs`.

**Interfaces — Produces:** `Phase::Converting(u8)`; `media::shutdown()`, which calls `ffmpeg::stop_all` on macOS and does nothing on Windows; `PreviewState::loading_text(&self) -> String`: `Conversion… {n} %` while converting, else `Chargement…`.

- [ ] **Step 1: Write the failing tests.** In `cases.rs`, macOS only, with `IMAGE_MOZ_MEDIA_CACHE_DIR` set to a temporary folder by `main`: `an_mkv_converts_then_plays` for the MKV and WebM fixtures (goes through `Converting`, ends `Ready` with size 160×90, then a red and blue frame); `a_second_opening_uses_the_cache` (never `Converting`); `switching_files_stops_the_conversion` (a 60 s clip dropped while converting: no `.part` within 2 s); `a_corrupt_mp4_is_unreadable` (« illisible », not « Installez »). In `preview.rs`, `loading_text` for both phases.
- [ ] **Step 2: Run** `cargo test --test media_player`. Expected: FAIL.
- [ ] **Step 3: Implement.** The worker starts with the cached file if there is one; else with the conversion when `needs_ffmpeg`; else with `AVPlayer`, then the conversion if it is `Refused` and the probe succeeds. It never converts twice for one opening. The 20 s limit covers `AVPlayer` only. Commands received while converting wait as they do while loading: volume, seek and pause apply once ready. The three « Chargement… » of the preview use `loading_text`, and the thumbnail stays underneath. `ImageMozApp::on_exit` calls `media::shutdown()`.
- [ ] **Step 4: Run** `cargo test --locked`. Expected: PASS.
- [ ] **Step 5: Check by hand:** a long WebM shows its percentage over its thumbnail; an arrow key during the conversion moves on at once and `pgrep ffmpeg` is empty; `Cmd+Q` during a conversion leaves no process and no `.part`; the same MKV in the preview then with `Option+Espace`; `Cmd+C` on it copies the MKV. Then start the app with `IMAGE_MOZ_FFMPEG_DIR=/nonexistent`: the installation text shows, everything else works.
- [ ] **Step 6: Commit** `feat(macos): play MKV and WebM once converted`.

### Task 7: CI, documentation, acceptance

Suggested agent: `sonnet-low`, then Julien for Step 4.

**Files:** `.github/workflows/ci.yml`, `README.md`, `docs/spec.md`, `docs/distribution.md`.

- [ ] **Step 1: CI.** `brew install ffmpeg` in `test-macos`. With Julien's go-ahead, push and read the run; skip by full name only what needs an audio device or a hardware encoder the runner lacks, with the reason.
- [ ] **Step 2: Documentation.** README: formats per system, FFmpeg optional for MKV and WebM. `docs/spec.md` §17: decoding by macOS, FFmpeg fallback, cache and its limit; its « sans FFmpeg embarqué » stays true. `docs/distribution.md`: the cache folder in the uninstall list. Lint the French files with `anti-slop`'s `--profile doc`.
- [ ] **Step 3: Commit** `docs: video and sound on macOS`.
- [ ] **Step 4: Acceptance.** Reinstall with `installer/macos/build.sh`, open the app from the Finder, not from a terminal, since only then is Homebrew missing from its `PATH`. Every file of `tests/fixtures/media` has a thumbnail and plays, with sound when it has some. Go through the spec's step 2 list. `cargo test --locked`, `cargo clippy --locked --all-targets` and Windows CI pass, and `comment-budget.sh master` is silent.
