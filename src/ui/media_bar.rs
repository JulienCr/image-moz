//! Play/pause, progress, time and volume bar at the bottom of a video or sound preview.

use std::time::Duration;

use eframe::egui::{Align2, Color32, CornerRadius, CursorIcon, Id, Rect, Response, Sense, Ui, pos2, vec2};

use super::preview_chrome::{
    BANNER_BG, BUTTON, Content, HELP_FADE_SECS, Layout, SEPARATOR, STRONG, TEXT, help_visible, hovered_fill, mono,
};
use super::preview_view::Nav;
use super::status::duration_text;
use super::theme::{self, icons};
use crate::media::{Status, Volume};
use crate::preview::PreviewState;

pub const BAR_H: f32 = 48.0;
pub const BAR_MARGIN: f32 = 16.0;
const BAR_MAX_W: f32 = 760.0;
const PAD: f32 = 10.0;
const GAP: f32 = 10.0;
const PLAY_SIZE: f32 = 32.0;
const SPEAKER_W: f32 = 28.0;
const VOLUME_W: f32 = 84.0;
const MIN_PROGRESS_W: f32 = 96.0;
/// Room left on each side of a slider track for its knob.
const KNOB: f32 = 6.0;
/// Ends of the volume slider snap to silence and full volume within this fraction.
const VOLUME_SNAP: f32 = 0.03;

/// Where the bar goes in the preview area.
pub fn bar_rect(area: Rect) -> Rect {
    let width = (area.width() - 2.0 * BAR_MARGIN).clamp(0.0, BAR_MAX_W);
    Rect::from_min_size(pos2(area.center().x - width / 2.0, area.max.y - BAR_MARGIN - BAR_H), vec2(width, BAR_H))
}

/// The area a media view may use without going under the bar.
pub fn above_bar(area: Rect) -> Rect {
    let mut area = area;
    area.max.y = (area.max.y - BAR_H - BAR_MARGIN).max(area.min.y);
    area
}

/// Unmutes when muted or at zero, mutes otherwise; shared by the speaker button and the `M` key.
pub fn toggle_mute(volume: Volume) -> Volume {
    if volume.muted || volume.level <= 0.0 {
        Volume { level: if volume.level <= 0.0 { 1.0 } else { volume.level }, muted: false }
    } else {
        Volume { muted: true, ..volume }
    }
}

fn is_silent(volume: Volume) -> bool {
    volume.muted || volume.level <= 0.0
}

/// A video's bar stays while paused, ended or used, and otherwise follows the pointer like the help pill.
pub fn visible_while(now: f64, moved_at: f64, status: &Status, in_use: bool) -> bool {
    help_visible(now, moved_at) || !status.playing || status.ended || in_use
}

/// Opacity of the bar; call once per frame after the help pill advanced `pointer_moved_at`.
pub fn alpha(ui: &Ui, state: &PreviewState, content: Content, area: Rect) -> f32 {
    let Some(status) = state.status().filter(|_| content.is_media()) else { return 0.0 };
    if content == Content::Audio {
        return 1.0;
    }
    let (now, pointer) = ui.input(|i| (i.time, i.pointer.hover_pos()));
    let in_use = state.bar.dragging || pointer.is_some_and(|p| bar_rect(area).contains(p));
    let ctx = ui.ctx();
    let visible = visible_while(now, state.pointer_moved_at, status, in_use);
    ctx.animate_bool_with_time(Id::new(("preview-bar", ctx.viewport_id())), visible, HELP_FADE_SECS)
}

/// Which optional parts fit in `width`, as (time, volume); the volume goes first, then the time.
fn parts_that_fit(width: f32, time_w: f32) -> (bool, bool) {
    let needed = |time: bool, volume: bool| {
        let widths = [PLAY_SIZE, MIN_PROGRESS_W, SPEAKER_W]
            .into_iter()
            .chain(time.then_some(time_w))
            .chain(volume.then_some(VOLUME_W));
        let (sum, count) = widths.fold((0.0, 0), |(sum, count), w| (sum + w, count + 1));
        sum + GAP * (count - 1) as f32
    };
    [(true, true), (true, false)]
        .into_iter()
        .find(|&(time, volume)| needed(time, volume) <= width)
        .unwrap_or((false, false))
}

struct Slots {
    play: Rect,
    progress: Rect,
    time: Option<Rect>,
    speaker: Rect,
    volume: Option<Rect>,
}

fn slots(bar: Rect, time_w: f32) -> Slots {
    let inner = bar.shrink2(vec2(PAD, 0.0));
    let (with_time, with_volume) = parts_that_fit(inner.width(), time_w);
    let cy = bar.center().y;
    let tall = |x: f32, w: f32| Rect::from_min_size(pos2(x, bar.min.y + 4.0), vec2(w, BAR_H - 8.0));
    let fixed = PLAY_SIZE + SPEAKER_W
        + if with_time { time_w } else { 0.0 }
        + if with_volume { VOLUME_W } else { 0.0 };
    let count = 3 + usize::from(with_time) + usize::from(with_volume);
    let progress_w = (inner.width() - fixed - GAP * (count - 1) as f32).max(0.0);

    let mut x = inner.min.x;
    let play = Rect::from_min_size(pos2(x, cy - PLAY_SIZE / 2.0), vec2(PLAY_SIZE, PLAY_SIZE));
    x += PLAY_SIZE + GAP;
    let progress = tall(x, progress_w);
    x += progress_w + GAP;
    let time = with_time.then(|| {
        let rect = Rect::from_min_size(pos2(x, cy - 10.0), vec2(time_w, 20.0));
        x += time_w + GAP;
        rect
    });
    let speaker = Rect::from_min_size(pos2(x, cy - 14.0), vec2(SPEAKER_W, 28.0));
    x += SPEAKER_W + GAP;
    let volume = with_volume.then(|| tall(x, VOLUME_W));
    Slots { play, progress, time, speaker, volume }
}

fn clock_text(status: &Status) -> String {
    format!("{} / {}", duration_text(status.position), duration_text(status.duration))
}

pub fn show(ui: &mut Ui, state: &mut PreviewState, layout: &Layout) -> Option<Nav> {
    let t = layout.bar_t;
    if t <= 0.0 || !layout.content.is_media() {
        return None;
    }
    let status = state.status()?.clone();
    if !ui.input(|i| i.pointer.any_down()) {
        state.bar.dragging = false;
        state.bar.last_x = None;
    }
    ui.painter().rect_filled(layout.bar, CornerRadius::same(12), BANNER_BG.gamma_multiply(t));
    let time_text = clock_text(&status);
    let time_w = ui.painter().layout_no_wrap(time_text.clone(), mono(12.0), TEXT).size().x.ceil();
    let slots = slots(layout.bar, time_w);

    play_button(ui, state, slots.play, &status, t);
    progress(ui, state, slots.progress, &status, t);
    if let Some(rect) = slots.time {
        let galley = ui.painter().layout_no_wrap(time_text, mono(12.0), TEXT.gamma_multiply(t));
        ui.painter().galley(pos2(rect.min.x, rect.center().y - galley.size().y / 2.0), galley, Color32::PLACEHOLDER);
    }
    let mut change = speaker_button(ui, slots.speaker, state.volume(), t);
    if let Some(rect) = slots.volume {
        change = volume_slider(ui, state, rect, t).or(change);
    }
    change.map(|volume| {
        state.set_volume(volume);
        Nav::Volume(volume)
    })
}

fn play_button(ui: &mut Ui, state: &mut PreviewState, rect: Rect, status: &Status, t: f32) {
    let response = ui.interact(rect, Id::new(("media-bar", "play")), Sense::click());
    let fill = if response.hovered() { hovered_fill(BUTTON) } else { BUTTON };
    ui.painter().rect_filled(rect, CornerRadius::same(8), fill.gamma_multiply(t));
    let (glyph, tip) = if status.ended {
        (icons::ARROW_COUNTER_CLOCKWISE, "Relire (Espace)")
    } else if status.playing {
        (icons::PAUSE, "Pause (Espace)")
    } else {
        (icons::PLAY, "Lecture (Espace)")
    };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, theme::icon_font(16.0), STRONG.gamma_multiply(t));
    if response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip).clicked() {
        state.toggle_play();
    }
}

/// Fraction (0 to 1) of `track` under the pointer while it presses `response`, once per new pointer x.
pub(super) fn scrub_fraction(state: &mut PreviewState, response: &Response, track: Rect) -> Option<f32> {
    if !response.is_pointer_button_down_on() {
        return None;
    }
    state.bar.dragging = true;
    let x = response.interact_pointer_pos()?.x;
    if state.bar.last_x == Some(x) {
        return None;
    }
    state.bar.last_x = Some(x);
    Some(((x - track.min.x) / track.width().max(1.0)).clamp(0.0, 1.0))
}

/// A thin horizontal track filled up to `fraction`, with a knob while hovered or dragged.
fn paint_track(ui: &Ui, track: Rect, fraction: f32, active: bool, t: f32) {
    let height = if active { 6.0 } else { 4.0 };
    let bar = Rect::from_center_size(track.center(), vec2(track.width(), height));
    let painter = ui.painter();
    painter.rect_filled(bar, CornerRadius::same(3), SEPARATOR.gamma_multiply(t));
    let x = bar.min.x + bar.width() * fraction.clamp(0.0, 1.0);
    painter.rect_filled(bar.with_max_x(x), CornerRadius::same(3), STRONG.gamma_multiply(t));
    if active {
        painter.circle_filled(pos2(x, bar.center().y), KNOB, STRONG.gamma_multiply(t));
    }
}

fn progress(ui: &mut Ui, state: &mut PreviewState, hit: Rect, status: &Status, t: f32) {
    let response = ui.interact(hit, Id::new(("media-bar", "progress")), Sense::click_and_drag());
    let track = hit.shrink2(vec2(KNOB, 0.0));
    let fraction = if status.duration.is_zero() {
        0.0
    } else {
        (status.position.as_secs_f32() / status.duration.as_secs_f32()).clamp(0.0, 1.0)
    };
    let active = response.hovered() || state.bar.dragging;
    paint_track(ui, track, fraction, active, t);
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    if let Some(fraction) = scrub_fraction(state, &response, track).filter(|_| !status.duration.is_zero()) {
        state.seek_to(Duration::from_secs_f32(status.duration.as_secs_f32() * fraction));
    }
}

fn speaker_button(ui: &mut Ui, rect: Rect, volume: Volume, t: f32) -> Option<Volume> {
    let response = ui.interact(rect, Id::new(("media-bar", "speaker")), Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(5), Color32::from_white_alpha(22).gamma_multiply(t));
    }
    let silent = is_silent(volume);
    let glyph = if silent { icons::SPEAKER_X } else { icons::SPEAKER_HIGH };
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, theme::icon_font(16.0), TEXT.gamma_multiply(t));
    let tip = if silent { "Rétablir le son (M)" } else { "Couper le son (M)" };
    let clicked = response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(tip).clicked();
    clicked.then(|| toggle_mute(volume))
}

fn volume_slider(ui: &mut Ui, state: &mut PreviewState, hit: Rect, t: f32) -> Option<Volume> {
    let response = ui.interact(hit, Id::new(("media-bar", "volume")), Sense::click_and_drag());
    let track = hit.shrink2(vec2(KNOB, 0.0));
    let volume = state.volume();
    let shown = if volume.muted { 0.0 } else { volume.level };
    paint_track(ui, track, shown, response.hovered() || state.bar.dragging, t);
    let response = response
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(format!("Volume : {} %", (shown * 100.0).round()));
    let fraction = scrub_fraction(state, &response, track)?;
    Some(volume_at(fraction))
}

/// The volume at `fraction` of the slider; dragging a slider always unmutes.
fn volume_at(fraction: f32) -> Volume {
    let level = if fraction < VOLUME_SNAP {
        0.0
    } else if fraction > 1.0 - VOLUME_SNAP {
        1.0
    } else {
        fraction
    };
    Volume { level, muted: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(playing: bool, ended: bool) -> Status {
        Status {
            phase: crate::media::Phase::Ready,
            playing,
            ended,
            position: Duration::ZERO,
            duration: Duration::from_secs(60),
            size: Some((16, 9)),
        }
    }

    #[test]
    fn a_playing_video_hides_its_bar_once_the_pointer_rests() {
        let playing = status(true, false);
        assert!(visible_while(10.5, 10.0, &playing, false));
        assert!(!visible_while(13.0, 10.0, &playing, false));
        assert!(visible_while(13.0, 10.0, &playing, true), "hovered or dragged");
        assert!(visible_while(13.0, 10.0, &status(false, false), false), "paused");
        assert!(visible_while(13.0, 10.0, &status(false, true), false), "ended");
    }

    #[test]
    fn a_narrow_bar_loses_the_volume_slider_then_the_time() {
        let time_w = 80.0;
        assert_eq!(parts_that_fit(700.0, time_w), (true, true));
        assert_eq!(parts_that_fit(300.0, time_w), (true, false));
        assert_eq!(parts_that_fit(200.0, time_w), (false, false));
        assert_eq!(parts_that_fit(0.0, time_w), (false, false));
    }

    #[test]
    fn every_part_stays_inside_the_bar_and_the_progress_keeps_a_usable_width() {
        for width in [200.0, 220.0, 320.0, 448.0, 760.0] {
            let bar = Rect::from_min_size(pos2(0.0, 0.0), vec2(width, BAR_H));
            let s = slots(bar, 80.0);
            assert!(s.progress.width() >= MIN_PROGRESS_W, "{width}: {}", s.progress.width());
            let parts = [Some(s.play), Some(s.progress), s.time, Some(s.speaker), s.volume];
            for rect in parts.into_iter().flatten() {
                assert!(bar.expand(0.01).contains_rect(rect), "{width}: {rect:?} sticks out of {bar:?}");
            }
        }
    }

    #[test]
    fn the_volume_slider_snaps_to_its_ends_and_unmutes() {
        assert_eq!(volume_at(0.01), Volume { level: 0.0, muted: false });
        assert_eq!(volume_at(0.99), Volume { level: 1.0, muted: false });
        assert_eq!(volume_at(0.4), Volume { level: 0.4, muted: false });
    }

    /// A preview drawn frame by frame in an off-screen context, with an unseen pointer driven by events.
    struct Screen {
        ctx: eframe::egui::Context,
        state: PreviewState,
        size: eframe::egui::Vec2,
    }

    impl Screen {
        /// Always muted: nothing may come out of the speakers while the suite runs.
        const MUTED: Volume = Volume { level: 0.0, muted: true };

        fn open(name: &str, size: eframe::egui::Vec2) -> Self {
            let ctx = eframe::egui::Context::default();
            theme::install_fonts(&ctx);
            theme::apply(&ctx, theme::ThemeChoice::Dark);
            let state = PreviewState::open(&ctx, 0, crate::media::fixture(name), None);
            Self { ctx, state, size }
        }

        fn area(&self) -> Rect {
            Rect::from_min_size(pos2(0.0, 0.0), self.size)
        }

        fn frame(&mut self, events: Vec<eframe::egui::Event>) -> Option<Nav> {
            let raw = eframe::egui::RawInput { screen_rect: Some(self.area()), events, ..Default::default() };
            let info = super::super::preview_view::Info {
                name: String::new(),
                meta: String::new(),
                dates: String::new(),
                rel_dir: String::new(),
                triangles: None,
                position: (1, 1),
                detached: false,
            };
            let (ctx, state) = (&self.ctx, &mut self.state);
            let mut nav = None;
            let _ = ctx.run_ui(raw, |ui| {
                state.set_volume(Self::MUTED);
                state.poll(ui.ctx());
                nav = super::super::preview_view::show(ui, state, None, None, &info);
            });
            nav
        }

        fn run_until(&mut self, what: &str, done: impl Fn(&PreviewState) -> bool) {
            let start = std::time::Instant::now();
            while !done(&self.state) {
                assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
                self.frame(vec![]);
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// Moves to `at`, presses, then releases on later frames, so that each is seen by the hit test.
        fn click(&mut self, at: eframe::egui::Pos2) {
            use eframe::egui::{Event, Modifiers, PointerButton};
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

        fn time_width(&self) -> f32 {
            let mut width = 0.0;
            let _ = self.ctx.run_ui(Default::default(), |ui| {
                width = ui.painter().layout_no_wrap("0:00 / 0:01".into(), mono(12.0), TEXT).size().x.ceil();
            });
            width
        }
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn the_play_button_and_the_progress_bar_drive_a_video() {
        let mut screen = Screen::open("h264_aac.mp4", vec2(800.0, 500.0));
        screen.run_until("the first frame", |p| p.image.is_some());
        screen.state.pause();
        let slots = slots(bar_rect(screen.area()), screen.time_width());

        screen.click(slots.play.center());
        assert_eq!(screen.state.is_playing(), Some(true), "the play button starts it");
        screen.click(slots.play.center());
        assert_eq!(screen.state.is_playing(), Some(false), "and pauses it again");

        let three_quarters = slots.progress.min.x + KNOB + (slots.progress.width() - 2.0 * KNOB) * 0.75;
        screen.click(pos2(three_quarters, slots.progress.center().y));
        let status = screen.state.status().unwrap();
        let seconds = status.position.as_secs_f32() / status.duration.as_secs_f32();
        assert!((seconds - 0.75).abs() < 0.05, "the click seeks to its place: {seconds}");
        assert_eq!(screen.state.is_playing(), Some(false), "seeking does not play");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn clicking_the_waveform_seeks_a_sound() {
        let mut screen = Screen::open("tone.wav", vec2(900.0, 500.0));
        screen.run_until("the waveform and the duration", |p| p.image.is_some() && p.duration().is_some());
        screen.state.pause();
        let area = above_bar(screen.area().with_min_y(super::super::preview_chrome::BANNER_H).shrink(8.0));
        let wave = super::super::waveform::wave_rect(area).expect("room for the waveform");
        screen.click(pos2(wave.min.x + wave.width() * 0.5, wave.center().y));
        let status = screen.state.status().unwrap();
        let seconds = status.position.as_secs_f32() / status.duration.as_secs_f32();
        assert!((seconds - 0.5).abs() < 0.05, "{seconds}");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "AVPlayer needs the main run loop, see tests/media_player.rs")]
    fn the_bar_draws_at_every_window_size_without_trouble() {
        for size in [vec2(1600.0, 900.0), vec2(480.0, 320.0), vec2(260.0, 200.0), vec2(120.0, 90.0)] {
            for name in ["h264_aac.mp4", "tone.mp3"] {
                let mut screen = Screen::open(name, size);
                screen.run_until("the player", |p| p.status().is_some_and(|s| s.phase == crate::media::Phase::Ready));
                screen.frame(vec![]);
            }
        }
    }

    #[test]
    fn muting_toggles_and_unmutes_a_zero_level() {
        let full = Volume { level: 0.6, muted: false };
        assert_eq!(toggle_mute(full), Volume { level: 0.6, muted: true });
        assert_eq!(toggle_mute(toggle_mute(full)), full);
        assert_eq!(toggle_mute(Volume { level: 0.0, muted: false }), Volume { level: 1.0, muted: false });
    }

    #[test]
    fn the_bar_sits_at_the_bottom_and_never_wider_than_the_area() {
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(2000.0, 800.0));
        let bar = bar_rect(area);
        assert_eq!(bar.width(), BAR_MAX_W);
        assert_eq!(bar.max.y, 800.0 - BAR_MARGIN);
        assert_eq!(bar_rect(Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 300.0))).width(), 400.0 - 2.0 * BAR_MARGIN);
        assert_eq!(above_bar(area).max.y, bar.min.y);
    }
}
