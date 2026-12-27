//! The player, then the preview that drives it, through the public API of the crate.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{ColorImage, Context, Vec2};
use image_moz::media::{Phase, Player, Volume};
use image_moz::preview::PreviewState;

/// The player cases keep the names they had in the Windows engine: `ci.yml` skips some by name.
macro_rules! engine {
    ($case:ident) => {
        (concat!("media::windows::engine::tests::", stringify!($case)), $case as fn())
    };
}

pub const ALL: &[(&str, fn())] = &[
    engine!(plays_to_the_end_then_restarts),
    engine!(seeking_back_after_the_end_stays_paused_there),
    engine!(seeking_while_paused_shows_the_new_frame_and_keeps_the_position),
    engine!(target_size_rescales_even_while_paused),
    engine!(names_with_accents_and_url_characters_play),
    engine!(audio_files_play_without_frames),
    engine!(toggle_pauses_and_resumes),
    engine!(broken_files_fail_with_a_french_message),
    engine!(unsupported_codec_fails_or_plays),
    engine!(the_file_stays_writable_while_it_plays),
    engine!(dropping_ends_the_thread_at_any_stage),
    ("preview_plays_a_video", preview_plays_a_video),
    ("preview_reload_restarts_the_file", preview_reload_restarts_the_file),
];

/// Nothing may ever come out of the speakers while the suite runs.
pub(crate) const SILENT: Volume = Volume { level: 0.0, muted: true };
const WAIT: Duration = Duration::from_secs(15);

pub(crate) fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("media").join(name)
}

pub(crate) fn open(path: &Path, autoplay: bool) -> (Player, Arc<AtomicUsize>) {
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = wakes.clone();
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    });
    (Player::open(path, SILENT, autoplay, wake), wakes)
}

pub(crate) fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn ready(player: &Player) {
    until("the player to be ready", || {
        match player.status().phase {
            Phase::Failed(message) => panic!("failed: {message}"),
            phase => phase == Phase::Ready,
        }
    });
}

/// Newest frame once one arrives that satisfies `accept`.
pub(crate) fn frame_where(player: &Player, accept: impl Fn(&ColorImage) -> bool) -> ColorImage {
    let mut found = None;
    until("a matching frame", || {
        found = player.take_frame().filter(|f| accept(f));
        found.is_some()
    });
    found.unwrap()
}

pub(crate) fn rgb(frame: &ColorImage, x: usize, y: usize) -> [u8; 3] {
    let c = frame.pixels[y * frame.size[0] + x];
    [c.r(), c.g(), c.b()]
}

pub(crate) fn near(actual: [u8; 3], expected: [u8; 3]) -> bool {
    (0..3).all(|i| actual[i].abs_diff(expected[i]) <= 60)
}

fn is_red(frame: &ColorImage) -> bool {
    near(rgb(frame, frame.size[0] / 2, frame.size[1] / 2), [255, 0, 0])
}

fn is_blue(frame: &ColorImage) -> bool {
    near(rgb(frame, frame.size[0] / 2, frame.size[1] / 2), [0, 0, 255])
}

fn plays_to_the_end_then_restarts() {
    let (player, wakes) = open(&fixture("h264_aac.mp4"), true);
    player.set_target_size((80, 60));
    ready(&player);
    let status = player.status();
    assert_eq!(status.size, Some((160, 90)));
    assert!((0.9..1.2).contains(&status.duration.as_secs_f32()), "{status:?}");

    let frame = frame_where(&player, |_| true);
    assert_eq!(frame.size, [80, 45], "scaled down, aspect kept");
    assert!(near(rgb(&frame, 10, 30), [255, 0, 0]) && near(rgb(&frame, 70, 30), [0, 0, 255]));
    assert!(frame.pixels.iter().all(|p| p.a() == 255));

    until("the end", || player.status().ended);
    let ended = player.status();
    assert!(!ended.playing && ended.position == ended.duration, "{ended:?}");
    assert!(wakes.load(Ordering::Relaxed) > 2);

    player.play();
    assert!(player.status().playing && !player.status().ended);
    until("the second end", || player.status().ended);
}

fn seeking_back_after_the_end_stays_paused_there() {
    let (player, _) = open(&fixture("steps.mp4"), true);
    ready(&player);
    until("the end", || player.status().ended);
    player.seek(Duration::from_millis(200));
    frame_where(&player, is_red);
    std::thread::sleep(Duration::from_millis(400));
    let status = player.status();
    assert!(!status.playing && !status.ended, "{status:?}");
    assert!(status.position < Duration::from_millis(300), "resumed by itself: {status:?}");
    player.play();
    until("the end again", || player.status().ended);
}

fn seeking_while_paused_shows_the_new_frame_and_keeps_the_position() {
    let (player, _) = open(&fixture("steps.mp4"), false);
    ready(&player);
    let first = frame_where(&player, |_| true);
    assert!(is_red(&first), "paused player still shows its first frame");
    assert!(!player.status().playing);

    player.seek(Duration::from_millis(800));
    assert_eq!(player.status().position, Duration::from_millis(800), "tracks the request at once");
    frame_where(&player, is_blue);
    player.seek(Duration::from_millis(100));
    frame_where(&player, is_red);

    // A burst ends on its last value, and the position never wanders back meanwhile.
    for ms in (0..40).map(|i| 50 + i * 20) {
        player.seek(Duration::from_millis(ms));
    }
    player.seek(Duration::from_millis(900));
    let until_settled = Instant::now() + Duration::from_millis(400);
    while Instant::now() < until_settled {
        let position = player.status().position;
        assert!(position >= Duration::from_millis(850), "{position:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
    frame_where(&player, is_blue);
    assert!(!player.status().playing);
    player.seek(Duration::from_secs(60));
    assert_eq!(player.status().position, player.status().duration, "clamped");
}

fn target_size_rescales_even_while_paused() {
    let (player, _) = open(&fixture("h264_aac.mp4"), false);
    ready(&player);
    assert_eq!(frame_where(&player, |_| true).size, [160, 90], "native until a target is set");
    player.set_target_size((40, 40));
    assert_eq!(frame_where(&player, |f| f.size[0] == 40).size[0], 40);
    player.set_target_size((4000, 4000));
    assert_eq!(frame_where(&player, |f| f.size[0] != 40).size, [160, 90], "never above native");
    assert!(!player.status().playing);
}

fn names_with_accents_and_url_characters_play() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("été #1 100% clip.mp4");
    std::fs::copy(fixture("h264_aac.mp4"), &path).unwrap();
    let (player, _) = open(&path, false);
    ready(&player);
    assert!(frame_where(&player, |_| true).size[0] > 0);
}

fn audio_files_play_without_frames() {
    for name in ["tone.wav", "tone.mp3", "tone.ogg"] {
        let (player, _) = open(&fixture(name), true);
        ready(&player);
        let status = player.status();
        assert_eq!(status.size, None, "{name}");
        assert!(status.duration > Duration::from_millis(800), "{name}: {status:?}");
        until("the end of the audio", || player.status().ended);
        assert!(player.take_frame().is_none(), "{name}");
    }
}

fn toggle_pauses_and_resumes() {
    let (player, _) = open(&fixture("tone.wav"), true);
    ready(&player);
    player.toggle();
    assert!(!player.status().playing);
    player.set_volume(SILENT);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!player.status().ended);
    player.toggle();
    assert!(player.status().playing);
}

fn broken_files_fail_with_a_french_message() {
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("junk.mp4");
    std::fs::write(&junk, b"definitely not a movie, just text pretending").unwrap();
    let cut = dir.path().join("cut.mp4");
    let bytes = std::fs::read(fixture("h264_aac.mp4")).unwrap();
    std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
    for path in [dir.path().join("missing.mp4"), junk, cut] {
        let (player, _) = open(&path, true);
        let mut message = None;
        until("a failure", || match player.status().phase {
            Phase::Failed(m) => {
                message = Some(m);
                true
            }
            Phase::Ready => panic!("{} should not load", path.display()),
            Phase::Loading => false,
        });
        let message = message.unwrap();
        assert!(!message.is_empty() && !player.status().playing, "{message}");
        player.play();
        player.seek(Duration::from_secs(1));
        player.set_target_size((10, 10));
        assert!(matches!(player.status().phase, Phase::Failed(_)));
    }
}

fn unsupported_codec_fails_or_plays() {
    let (player, _) = open(&fixture("prores.mov"), false);
    until("an outcome", || player.status().phase != Phase::Loading);
    if let Phase::Failed(message) = player.status().phase {
        assert!(message.contains("ProRes"), "{message}");
    }
}

fn the_file_stays_writable_while_it_plays() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("render.mp4");
    std::fs::copy(fixture("h264_aac.mp4"), &path).unwrap();
    let (player, _) = open(&path, false);
    ready(&player);
    frame_where(&player, |_| true);
    std::fs::write(&path, b"overwritten by the next render").unwrap();
    let moved = dir.path().join("old.mp4");
    std::fs::rename(&path, &moved).unwrap();
    std::fs::remove_file(&moved).unwrap();
    assert!(player.status().phase == Phase::Ready);
}

/// A thread holds a clone of `wake` for as long as it runs: the last one left means it ended.
fn dropping_ends_the_thread_at_any_stage() {
    let wakes: [Arc<dyn Fn() + Send + Sync>; 3] = std::array::from_fn(|_| {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        wake
    });
    let open = |path: &Path, wake: usize| Player::open(path, SILENT, true, wakes[wake].clone());
    let loading = open(&fixture("h264_aac.mp4"), 0);
    let playing = open(&fixture("h264_aac.mp4"), 1);
    let failed = open(Path::new("missing.mp4"), 2);
    ready(&playing);
    until("a failure", || matches!(failed.status().phase, Phase::Failed(_)));
    assert!(Arc::strong_count(&wakes[1]) > 1, "a running thread holds its wake");
    let started = Instant::now();
    drop((loading, playing, failed));
    assert!(started.elapsed() < Duration::from_millis(100), "drop must not block");
    for wake in &wakes {
        until("the thread to exit", || Arc::strong_count(wake) == 1);
    }
}

/// A preview of a fixture, muted before the first poll, which is what starts its player.
pub(crate) fn preview_of(ctx: &Context, name: &str) -> PreviewState {
    let mut preview = PreviewState::open(ctx, 0, fixture(name), None);
    preview.set_volume(SILENT);
    preview
}

pub(crate) fn preview_until(ctx: &Context, preview: &mut PreviewState, what: &str, done: impl Fn(&PreviewState) -> bool) {
    until(what, || {
        preview.poll(ctx);
        if let Some(error) = &preview.error {
            panic!("failed: {error}");
        }
        done(preview)
    });
}

pub(crate) fn is_ready(preview: &PreviewState) -> bool {
    preview.status().is_some_and(|s| s.phase == Phase::Ready)
}

fn preview_plays_a_video() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, "h264_aac.mp4");
    preview_until(&ctx, &mut preview, "the first frame", |p| p.image.is_some());
    preview_until(&ctx, &mut preview, "playback", |p| p.status().is_some_and(|s| s.position > Duration::ZERO));
    assert_eq!(preview.display_size, Some(Vec2::new(160.0, 90.0)));
}

fn preview_reload_restarts_the_file() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, "h264_aac.mp4");
    preview_until(&ctx, &mut preview, "the first frame", |p| p.image.is_some());
    preview.pause();
    preview_until(&ctx, &mut preview, "the player", is_ready);
    preview.seek_to(Duration::from_millis(800));
    preview.poll(&ctx);
    assert_eq!(preview.status().unwrap().position, Duration::from_millis(800), "where a reload leaves from");

    preview.reload(&ctx);
    assert!(preview.image.is_some(), "what is on screen stays until the new content arrives");
    preview_until(&ctx, &mut preview, "the new player", is_ready);
    assert_eq!(preview.is_playing(), Some(false), "a paused media stays paused");
    let position = preview.status().unwrap().position;
    assert!(position < Duration::from_millis(100), "from the beginning: {position:?}");

    preview.toggle_play();
    preview.reload(&ctx);
    preview_until(&ctx, &mut preview, "the new player", is_ready);
    assert_eq!(preview.is_playing(), Some(true), "a playing one keeps playing");
}
