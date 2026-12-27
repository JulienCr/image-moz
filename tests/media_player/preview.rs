//! The preview and its media bar, driving a player through the public API of the crate. The names
//! are those the cases had as library tests: `ci.yml` skips some by name.

use std::time::Duration;

use eframe::egui::{Context, Event, Id, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2, pos2, vec2};
use image_moz::media::Phase;
use image_moz::preview::{MediaMode, PreviewState};
use image_moz::ui::preview_view::{self, Info};
use image_moz::ui::theme::{self, ThemeChoice};

use super::cases::{SILENT, fixture, until};

macro_rules! preview {
    ($case:ident) => {
        (concat!("preview::tests::", stringify!($case)), $case as fn())
    };
}
macro_rules! media_bar {
    ($case:ident) => {
        (concat!("ui::media_bar::tests::", stringify!($case)), $case as fn())
    };
}

pub const ALL: &[(&str, fn())] = &[
    preview!(a_video_plays_into_one_texture_and_stepping_away_drops_the_player),
    preview!(a_reloaded_media_keeps_its_paused_state),
    preview!(a_video_container_without_picture_behaves_as_a_sound),
    preview!(a_sound_shows_its_waveform_and_a_deleted_file_stops_playing),
    preview!(an_unreadable_media_reports_a_french_error_and_drops_its_player),
    media_bar!(the_play_button_and_the_progress_bar_drive_a_video),
    media_bar!(clicking_the_waveform_seeks_a_sound),
    media_bar!(the_bar_draws_at_every_window_size_without_trouble),
];

/// macOS reads no MKV without FFmpeg.
const SOUND_ONLY: &str = if cfg!(target_os = "macos") { "sound_only.mp4" } else { "audio_only.mkv" };

/// A preview of a fixture, muted before the first poll, which is what starts its player.
fn preview_of(ctx: &Context, name: &str) -> PreviewState {
    let mut preview = PreviewState::open(ctx, 0, fixture(name), None);
    preview.set_volume(SILENT);
    preview
}

fn preview_until(ctx: &Context, preview: &mut PreviewState, what: &str, done: impl Fn(&PreviewState) -> bool) {
    until(what, || {
        preview.poll(ctx);
        let done = done(preview);
        assert!(done || preview.error.is_none(), "waiting for {what}: {:?}", preview.error);
        done
    });
}

fn is_ready(preview: &PreviewState) -> bool {
    preview.status().is_some_and(|s| s.phase == Phase::Ready)
}

fn a_video_plays_into_one_texture_and_stepping_away_drops_the_player() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, "h264_aac.mp4");
    assert!(preview.has_player(), "a media is about to play from the moment it is opened");
    preview_until(&ctx, &mut preview, "the first frame", |p| p.image.is_some());
    assert_eq!(preview.media_mode(), Some(MediaMode::Video));
    assert_eq!(preview.display_size, Some(Vec2::new(160.0, 90.0)));
    let texture = preview.image.as_ref().unwrap().id();
    preview_until(&ctx, &mut preview, "playback", |p| p.status().is_some_and(|s| s.position > Duration::ZERO));
    assert_eq!(preview.image.as_ref().unwrap().id(), texture, "one texture is reused for every frame");
    assert!(preview.decoded_for(&fixture("h264_aac.mp4")).is_none(), "a video is not decoded as a whole");

    preview.show(&ctx, 1, "still.png".into(), None);
    assert!(!preview.has_player() && preview.status().is_none() && preview.image.is_none());
}

fn a_reloaded_media_keeps_its_paused_state() {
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

fn a_video_container_without_picture_behaves_as_a_sound() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, SOUND_ONLY);
    preview_until(&ctx, &mut preview, "the waveform", |p| {
        p.media_mode() == Some(MediaMode::Audio) && p.image.is_some()
    });
    assert!(preview.duration().is_some());
}

fn a_sound_shows_its_waveform_and_a_deleted_file_stops_playing() {
    let ctx = Context::default();
    let mut preview = preview_of(&ctx, "tone.ogg");
    assert_eq!(preview.media_mode(), Some(MediaMode::Audio));
    preview_until(&ctx, &mut preview, "the waveform", |p| p.image.is_some());
    preview_until(&ctx, &mut preview, "the player", is_ready);
    preview.mark_deleted();
    assert!(!preview.has_player() && preview.deleted);
}

fn an_unreadable_media_reports_a_french_error_and_drops_its_player() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.mp4");
    std::fs::write(&path, b"this is no video").unwrap();
    let ctx = Context::default();
    let mut preview = PreviewState::open(&ctx, 0, path, None);
    preview.set_volume(SILENT);
    preview_until(&ctx, &mut preview, "the failure", |p| p.error.is_some());
    assert!(!preview.has_player());
    // Windows adds an error code to its message.
    #[cfg(target_os = "macos")]
    assert_eq!(preview.error.as_ref().map(|f| f.message()), Some("Fichier multimédia illisible ou incomplet"));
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

fn the_play_button_and_the_progress_bar_drive_a_video() {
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

fn the_bar_draws_at_every_window_size_without_trouble() {
    for size in [vec2(1600.0, 900.0), vec2(480.0, 320.0), vec2(260.0, 200.0), vec2(120.0, 90.0)] {
        for name in ["h264_aac.mp4", "tone.mp3"] {
            let mut screen = Screen::open(name, size);
            screen.run_until("the player", is_ready);
            screen.frame(vec![]);
        }
    }
}
