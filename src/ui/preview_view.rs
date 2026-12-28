use std::path::Path;

use eframe::egui::{
    Align2, Color32, CornerRadius, CursorIcon, Event, FontId, MouseWheelUnit, Painter, Pos2, Rect, Response,
    Sense, TextureHandle, Ui, Vec2, pos2,
};
use eframe::egui_wgpu::RenderState;

use super::preview_chrome as chrome;
use super::theme;
use super::{media_bar, waveform};
use crate::formats::{self, MediaKind};
use crate::media::{Failure, Volume};
use crate::model::gpu::ModelRenderer;
use crate::preview::{MediaMode, PreviewState, ViewTransform, fit_area};
use crate::shortcuts;

/// Space kept around a fitted image, below the banner.
pub(super) const FIT_MARGIN: f32 = 8.0;
const FULL_UV: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
pub(super) const NOTCH_FACTOR: f32 = 1.1;
/// Touchpads report points; this many make one wheel notch.
const POINTS_PER_NOTCH: f32 = 40.0;

/// What a 3D model needs to be drawn on eframe's device.
pub type Gpu<'a> = Option<(&'a RenderState, &'a ModelRenderer)>;

/// What the chrome prints about the previewed file.
pub struct Info {
    pub name: String,
    /// "2048 × 1365 · 1,9 Mo".
    pub meta: String,
    /// "modifié hier 09:10 · créé 12 nov. 2026 14:32".
    pub dates: String,
    pub rel_dir: String,
    /// Fallback for a model whose scene is not loaded yet.
    pub triangles: Option<u32>,
    /// 1-based position in the gallery order, and the order's length.
    pub position: (usize, usize),
    /// In a window of its own: leaving closes the window instead of returning to the gallery.
    pub detached: bool,
}

/// What the chrome asks the tab to do.
pub enum Nav {
    Close,
    Step(isize),
    /// The file name in the banner is being dragged out.
    DragFile,
    /// The volume was changed from the media bar.
    Volume(Volume),
}

/// Draws the preview in the remaining space; `thumb` stands in until the original is decoded.
pub fn show(ui: &mut Ui, state: &mut PreviewState, thumb: Option<&TextureHandle>, gpu: Gpu, info: &Info) -> Option<Nav> {
    let rect = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(rect, Sense::click_and_drag());
    let help_t = chrome::help_alpha(ui, state);
    let content = chrome::Content::of(state);
    let bar_t = media_bar::alpha(ui, state, content, rect);
    let layout = chrome::Layout::new(ui, rect, content, help_t, bar_t);
    let blocked = layout.pointer_over(ui);
    // Registered after the image response, these sit on top and swallow presses meant for pan or zoom.
    layout.block_input(ui, response.id);
    paint_content(ui, &response, rect, state, thumb, gpu, blocked);
    chrome::show(ui, state, info, &layout)
}

fn paint_content(
    ui: &mut Ui,
    response: &Response,
    rect: Rect,
    state: &mut PreviewState,
    thumb: Option<&TextureHandle>,
    gpu: Gpu,
    blocked: bool,
) {
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme::palette(ui.ctx()).preview_bg);

    let texture = state.image.clone().or_else(|| thumb.cloned());
    if state.deleted {
        painter.text(rect.center(), Align2::CENTER_CENTER, "Fichier supprimé", FontId::proportional(16.0), Color32::GRAY);
        return;
    }
    if let Some(failure) = &state.error {
        let text = error_text(&state.path, failure);
        painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(16.0), Color32::GRAY);
        return;
    }
    if state.model.is_some() {
        show_model(ui, response, rect, state, gpu, blocked);
        return;
    }
    if state.media_mode() == Some(MediaMode::Audio) {
        let area = media_bar::above_bar(fit_area(rect, chrome::BANNER_H, FIT_MARGIN));
        waveform::show(ui, state, thumb, area);
        return;
    }
    let Some(size) = state.display_size.or_else(|| texture.as_ref().map(TextureHandle::size_vec2)) else {
        let text = state.loading_text();
        painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(16.0), Color32::GRAY);
        return;
    };

    let mut transform = match state.transform {
        Some(t) if !state.fitted => t,
        _ => ViewTransform::fit(size, fit_area(rect, chrome::BANNER_H, FIT_MARGIN)),
    };
    if let Some(cursor) = response.hover_pos().or(ui.input(|i| i.pointer.hover_pos())) {
        let factor = ui.input(|i| wheel_factor(&i.events));
        if factor != 1.0 && rect.contains(cursor) && !blocked {
            transform.zoom_at(factor, cursor);
            state.fitted = false;
        }
    }
    if response.dragged() {
        transform.pan(response.drag_delta());
        state.fitted = false;
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    }
    state.transform = Some(transform);
    if state.media_mode() == Some(MediaMode::Video) {
        let shown = transform.image_rect(size).size() * ui.pixels_per_point();
        state.want_pixels(ui.ctx(), shown);
    }

    if let Some(texture) = &texture {
        painter.image(texture.id(), transform.image_rect(size), FULL_UV, Color32::WHITE);
    }
    // A reloaded media keeps its last picture while it is converted again.
    if state.image.is_none() || state.is_preparing() {
        let bottom = if state.has_player() { media_bar::above_bar(rect) } else { rect };
        let pos = bottom.center_bottom() - Vec2::new(0.0, 24.0);
        if state.is_preparing() {
            notice(&painter, pos, state.loading_text());
        } else {
            painter.text(pos, Align2::CENTER_CENTER, state.loading_text(), FontId::proportional(14.0), Color32::GRAY);
        }
    }
}

/// A line of text on a backdrop of its own, readable over any picture or waveform.
pub(super) fn notice(painter: &Painter, center: Pos2, text: String) {
    let galley = painter.layout_no_wrap(text, FontId::proportional(14.0), chrome::STRONG);
    let rect = Align2::CENTER_CENTER.anchor_size(center, galley.size());
    painter.rect_filled(rect.expand2(Vec2::new(12.0, 6.0)), CornerRadius::same(12), chrome::BANNER_BG);
    painter.galley(rect.min, galley, chrome::STRONG);
}

fn error_text(path: &Path, failure: &Failure) -> String {
    let message = match failure {
        Failure::Unavailable(reason) => return reason.clone(),
        Failure::Unreadable(message) => message,
    };
    let what = match formats::kind(path) {
        Some(MediaKind::Model) => "Modèle",
        Some(MediaKind::Video) => "Vidéo",
        Some(MediaKind::Audio) => "Son",
        _ => "Image",
    };
    format!("{what} illisible : {message}")
}

/// A drag with a [`shortcuts::MODEL_DRAG`] button orbits, or pans with Shift; the wheel dollies.
fn show_model(ui: &mut Ui, response: &Response, rect: Rect, state: &mut PreviewState, gpu: Gpu, blocked: bool) {
    let painter = ui.painter_at(rect);
    let Some((rs, renderer)) = gpu else {
        let text = "Rendu 3D indisponible";
        painter.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(16.0), Color32::GRAY);
        return;
    };
    let Some(model) = &mut state.model else { return };
    let view = fit_area(rect, chrome::BANNER_H, 0.0);
    if shortcuts::MODEL_DRAG.iter().any(|&button| response.dragged_by(button)) {
        let shift = ui.input(|i| i.modifiers.shift);
        let delta = response.drag_delta();
        if shift {
            model.pan(delta, view.size());
        } else {
            model.orbit(delta);
        }
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    }
    let over_view = response.hover_pos().or(ui.input(|i| i.pointer.hover_pos())).is_some_and(|p| rect.contains(p));
    let notches = if over_view && !blocked { ui.input(|i| wheel_notches(&i.events)) } else { 0.0 };
    if notches != 0.0 {
        model.dolly(notches);
    }
    model.paint(ui, view, rs, renderer);
}

/// Wheel travel of this frame in notches, whatever unit the device reports.
fn wheel_notches(events: &[Event]) -> f32 {
    events
        .iter()
        .filter_map(|e| match e {
            Event::MouseWheel { unit, delta, .. } => Some(match unit {
                MouseWheelUnit::Line => delta.y,
                MouseWheelUnit::Point => delta.y / POINTS_PER_NOTCH,
                MouseWheelUnit::Page => delta.y * 10.0,
            }),
            _ => None,
        })
        .sum()
}

/// Combined zoom factor of this frame's wheel events: 1.1 per notch.
fn wheel_factor(events: &[Event]) -> f32 {
    NOTCH_FACTOR.powf(wheel_notches(events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Modifiers, TouchPhase, vec2};

    fn wheel(unit: MouseWheelUnit, y: f32) -> Event {
        Event::MouseWheel { unit, delta: vec2(0.0, y), phase: TouchPhase::Move, modifiers: Modifiers::NONE }
    }

    #[test]
    fn error_text_names_what_could_not_be_read() {
        let bad = Failure::Unreadable("bad".into());
        assert_eq!(error_text(Path::new("a.glb"), &bad), "Modèle illisible : bad");
        assert_eq!(error_text(Path::new("a.png"), &bad), "Image illisible : bad");
        assert_eq!(error_text(Path::new("a.mp4"), &bad), "Vidéo illisible : bad");
        assert_eq!(error_text(Path::new("a.wav"), &bad), "Son illisible : bad");
    }

    #[test]
    fn what_is_missing_is_not_called_unreadable() {
        let missing = Failure::Unavailable("Installez FFmpeg".into());
        for path in ["a.mkv", "a.ogg"] {
            assert_eq!(error_text(Path::new(path), &missing), "Installez FFmpeg");
        }
    }

    #[test]
    fn wheel_notches_units() {
        assert_eq!(wheel_notches(&[wheel(MouseWheelUnit::Line, 2.0)]), 2.0);
        assert_eq!(wheel_notches(&[wheel(MouseWheelUnit::Point, 80.0)]), 2.0);
        assert_eq!(wheel_notches(&[wheel(MouseWheelUnit::Page, 1.0)]), 10.0);
        let both = [wheel(MouseWheelUnit::Line, 1.0), wheel(MouseWheelUnit::Line, -3.0), Event::Copy];
        assert_eq!(wheel_notches(&both), -2.0);
    }
}
