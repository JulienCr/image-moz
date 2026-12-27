//! What only macOS needs here: `AVPlayer`'s own ways, and the preview cases that the library
//! tests run on Windows and cannot run here, for lack of a main run loop.

use std::sync::Arc;
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use eframe::egui::{Context, Event, Id, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2, pos2, vec2};
use image_moz::media::{Phase, Player};
use image_moz::preview::{MediaMode, PreviewState};
use image_moz::ui::preview_view::{self, Info};
use image_moz::ui::theme::{self, ThemeChoice};

use super::cases::*;

pub const ALL: &[(&str, fn())] = &[
    ("a_rotated_video_plays_upright", a_rotated_video_plays_upright),
    ("a_finished_video_redraws_and_playing_from_its_end_ends", a_finished_video_redraws_and_playing_from_its_end_ends),
    ("two_players_on_one_file_are_independent", two_players_on_one_file_are_independent),
    ("dropping_never_waits_for_the_main_thread", dropping_never_waits_for_the_main_thread),
    ("preview_shows_a_sound_and_stops_when_its_file_is_deleted", preview_shows_a_sound_and_stops_when_its_file_is_deleted),
    ("preview_treats_a_video_without_picture_as_a_sound", preview_treats_a_video_without_picture_as_a_sound),
    ("preview_reports_an_unreadable_media", preview_reports_an_unreadable_media),
    ("media_bar_clicks_play_and_seek_a_video", media_bar_clicks_play_and_seek_a_video),
    ("clicking_the_waveform_seeks_a_sound", clicking_the_waveform_seeks_a_sound),
    ("media_bar_draws_at_every_window_size", media_bar_draws_at_every_window_size),
];

fn a_rotated_video_plays_upright() {
    let (player, _) = open(&fixture("rot90.mp4"), false);
    ready(&player);
    assert_eq!(player.status().size, Some((90, 160)));
    let frame = frame_where(&player, |_| true);
    assert_eq!(frame.size, [90, 160]);
    assert!(near(rgb(&frame, 45, 40), [255, 0, 0]) && near(rgb(&frame, 45, 120), [0, 0, 255]));
    assert!(near(rgb(&frame, 82, 80), [0, 128, 0]), "the top of the stored picture is on the right");
    player.set_target_size((45, 80));
    assert_eq!(frame_where(&player, |f| f.size[0] != 90).size, [45, 80]);
}

fn a_finished_video_redraws_and_playing_from_its_end_ends() {
    let (player, _) = open(&fixture("h264_aac.mp4"), true);
    ready(&player);
    until("the end", || player.status().ended);
    player.set_target_size((40, 40));
    frame_where(&player, |f| f.size[0] == 40);

    // At the end without having played to it: `play` must not stay "playing" for ever.
    player.seek(Duration::from_millis(200));
    player.seek(player.status().duration);
    std::thread::sleep(Duration::from_millis(300));
    player.play();
    until("the end again", || player.status().ended && !player.status().playing);
}

fn two_players_on_one_file_are_independent() {
    let (first, _) = open(&fixture("tone.wav"), true);
    let (second, _) = open(&fixture("tone.wav"), true);
    ready(&first);
    ready(&second);
    first.pause();
    until("the second one to end", || second.status().ended);
    assert!(!first.status().ended && !first.status().playing);
    drop(second);
    first.play();
    until("the first one to end", || first.status().ended);
}

fn dropping_never_waits_for_the_main_thread() {
    let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let player = Player::open(&fixture("h264_aac.mp4"), SILENT, true, wake.clone());
    ready(&player);
    let busy = Duration::from_secs(2);
    let started = Instant::now();
    DispatchQueue::main().exec_async(move || std::thread::sleep(busy));
    std::thread::sleep(Duration::from_millis(100));
    player.seek(Duration::from_millis(500));
    player.pause();
    drop(player);
    until("the thread to exit", || Arc::strong_count(&wake) == 1);
    assert!(started.elapsed() < busy, "waited for the main thread: {:?}", started.elapsed());
}

fn preview_shows_a_sound_and_stops_when_its_file_is_deleted() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, "tone.ogg");
    assert_eq!(preview.media_mode(), Some(MediaMode::Audio));
    preview_until(&ctx, &mut preview, "the waveform", |p| p.image.is_some());
    preview_until(&ctx, &mut preview, "the player", is_ready);
    preview.mark_deleted();
    assert!(!preview.has_player() && preview.deleted);
}

fn preview_treats_a_video_without_picture_as_a_sound() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, "sound_only.mp4");
    preview_until(&ctx, &mut preview, "the waveform", |p| {
        p.media_mode() == Some(MediaMode::Audio) && p.image.is_some()
    });
    assert!(preview.duration().is_some());
}

fn preview_reports_an_unreadable_media() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.mp4");
    std::fs::write(&path, b"this is no video").unwrap();
    let ctx = Context::default();
    let mut preview = PreviewState::open(&ctx, 0, path, None);
    preview.set_volume(SILENT);
    until("the failure", || {
        preview.poll(&ctx);
        preview.error.is_some()
    });
    assert_eq!(preview.error.as_deref(), Some("Fichier multimédia illisible ou incomplet"));
    assert!(!preview.has_player());
}

/// A preview drawn frame by frame in an off-screen context, with an unseen pointer driven by events.
struct Screen {
    ctx: Context,
    state: PreviewState,
    size: Vec2,
}

impl Screen {
    fn open(name: &str, size: Vec2) -> Self {
        let ctx = Context::default();
        theme::install_fonts(&ctx);
        theme::apply(&ctx, ThemeChoice::Dark);
        let state = preview_of(&ctx, name);
        Self { ctx, state, size }
    }

    fn frame(&mut self, events: Vec<Event>) {
        let screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), self.size));
        let raw = RawInput { screen_rect, events, ..Default::default() };
        let info = Info {
            name: String::new(),
            meta: String::new(),
            dates: String::new(),
            rel_dir: String::new(),
            triangles: None,
            position: (1, 1),
            detached: false,
        };
        let (ctx, state) = (&self.ctx, &mut self.state);
        let _ = ctx.run_ui(raw, |ui| {
            state.poll(ui.ctx());
            preview_view::show(ui, state, None, None, &info);
        });
    }

    fn run_until(&mut self, what: &str, done: impl Fn(&PreviewState) -> bool) {
        until(what, || {
            self.frame(vec![]);
            done(&self.state)
        });
    }

    /// Where the widget known as `id` was last drawn.
    fn widget(&self, id: (&str, &str)) -> Rect {
        self.ctx.read_response(Id::new(id)).unwrap_or_else(|| panic!("{id:?} is not on screen")).rect
    }

    /// Moves to `at`, presses, then releases on later frames, so that each is seen by the hit test.
    fn click(&mut self, at: Pos2) {
        let button = |pressed| Event::PointerButton {
            pos: at,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![Event::PointerMoved(at)]);
        self.frame(vec![button(true)]);
        self.frame(vec![button(false)]);
        self.frame(vec![]);
    }

    /// How far in the media the position shown is, from 0 to 1.
    fn progress(&self) -> f32 {
        let status = self.state.status().unwrap();
        status.position.as_secs_f32() / status.duration.as_secs_f32()
    }
}

fn media_bar_clicks_play_and_seek_a_video() {
    let mut screen = Screen::open("h264_aac.mp4", vec2(800.0, 500.0));
    screen.run_until("the first frame", |p| p.image.is_some());
    screen.state.pause();
    screen.run_until("the pause", |p| p.status().is_some_and(|s| !s.playing));

    let play = screen.widget(("media-bar", "play")).center();
    screen.click(play);
    assert_eq!(screen.state.is_playing(), Some(true), "the play button starts it");
    screen.click(play);
    assert_eq!(screen.state.is_playing(), Some(false), "and pauses it again");

    // The knob's room on each side of the track shifts a click at three quarters only slightly.
    let bar = screen.widget(("media-bar", "progress"));
    screen.click(pos2(bar.min.x + bar.width() * 0.75, bar.center().y));
    let at = screen.progress();
    assert!((at - 0.75).abs() < 0.05, "the click seeks to its place: {at}");
    assert_eq!(screen.state.is_playing(), Some(false), "seeking does not play");
}

fn clicking_the_waveform_seeks_a_sound() {
    let mut screen = Screen::open("tone.wav", vec2(900.0, 500.0));
    screen.run_until("the waveform and the duration", |p| p.image.is_some() && p.duration().is_some());
    screen.state.pause();
    screen.run_until("the pause", |p| p.status().is_some_and(|s| !s.playing));
    let wave = screen.widget(("media", "waveform"));
    screen.click(wave.center());
    let at = screen.progress();
    assert!((at - 0.5).abs() < 0.05, "{at}");
}

fn media_bar_draws_at_every_window_size() {
    for size in [vec2(1600.0, 900.0), vec2(480.0, 320.0), vec2(260.0, 200.0), vec2(120.0, 90.0)] {
        for name in ["h264_aac.mp4", "tone.mp3"] {
            let mut screen = Screen::open(name, size);
            screen.run_until("the player", |p| p.status().is_some_and(|s| s.phase == Phase::Ready));
            screen.frame(vec![]);
        }
    }
}
