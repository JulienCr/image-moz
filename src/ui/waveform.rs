//! A sound shown as its waveform: the played part lit, a playhead, and click or drag to seek.

use std::time::Duration;

use eframe::egui::{Align2, Color32, CornerRadius, FontId, Id, Rect, Sense, TextureHandle, Ui, pos2, vec2};

use super::media_bar::scrub_fraction;
use super::preview_chrome::STRONG;
use super::preview_view::notice;
use crate::preview::PreviewState;

const MAX_WIDTH: f32 = 960.0;
const MAX_HEIGHT: f32 = 240.0;
const MIN_HEIGHT: f32 = 48.0;
/// Share of the area the waveform takes in height.
const HEIGHT_SHARE: f32 = 0.6;
/// Opacity of the part not played yet.
const UNPLAYED: f32 = 0.35;

/// The centred rectangle the waveform is drawn in, or `None` when `area` is too small for it.
pub fn wave_rect(area: Rect) -> Option<Rect> {
    let size = vec2(area.width().min(MAX_WIDTH), (area.height() * HEIGHT_SHARE).min(MAX_HEIGHT));
    (size.x > 0.0 && size.y >= MIN_HEIGHT).then(|| Rect::from_center_size(area.center(), size))
}

pub fn show(ui: &mut Ui, state: &mut PreviewState, thumb: Option<&TextureHandle>, area: Rect) {
    let Some(wave) = wave_rect(area) else { return };
    let painter = ui.painter();
    painter.rect_filled(wave.expand(8.0), CornerRadius::same(10), Color32::from_white_alpha(8));
    let Some(texture) = state.image.as_ref().or(thumb) else {
        let font = FontId::proportional(14.0);
        painter.text(wave.center(), Align2::CENTER_CENTER, state.loading_text(), font, Color32::GRAY);
        return;
    };
    let (position, duration) = state.status().map_or((Duration::ZERO, Duration::ZERO), |s| (s.position, s.duration));
    let played = if duration.is_zero() { 0.0 } else { (position.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0) };
    let split = wave.min.x + wave.width() * played;
    for (x, uv_x, tint) in [
        ((wave.min.x, split), (0.0, played), Color32::WHITE),
        ((split, wave.max.x), (played, 1.0), Color32::WHITE.gamma_multiply(UNPLAYED)),
    ] {
        let part = Rect::from_min_max(pos2(x.0, wave.min.y), pos2(x.1, wave.max.y));
        let uv = Rect::from_min_max(pos2(uv_x.0, 0.0), pos2(uv_x.1, 1.0));
        if part.width() > 0.0 {
            ui.painter().image(texture.id(), part, uv, tint);
        }
    }
    let line = Rect::from_min_max(pos2(split - 1.0, wave.min.y - 6.0), pos2(split + 1.0, wave.max.y + 6.0));
    ui.painter().rect_filled(line, CornerRadius::same(1), STRONG);
    // After the playhead, which would cross it.
    if state.is_preparing() {
        notice(ui.painter(), wave.center(), state.loading_text());
    }

    let response = ui.interact(wave, Id::new(("media", "waveform")), Sense::click_and_drag());
    if let Some(fraction) = scrub_fraction(state, &response, wave).filter(|_| !duration.is_zero()) {
        state.seek_to(Duration::from_secs_f32(duration.as_secs_f32() * fraction));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_waveform_is_centred_and_capped() {
        let area = Rect::from_min_size(pos2(0.0, 0.0), vec2(2000.0, 1000.0));
        let wave = wave_rect(area).unwrap();
        assert_eq!(wave.center(), area.center());
        assert_eq!((wave.width(), wave.height()), (MAX_WIDTH, MAX_HEIGHT));
        let small = wave_rect(Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0))).unwrap();
        assert_eq!((small.width(), small.height()), (300.0, 120.0));
    }

    #[test]
    fn a_squat_area_gets_no_waveform() {
        assert!(wave_rect(Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 60.0))).is_none());
    }
}
