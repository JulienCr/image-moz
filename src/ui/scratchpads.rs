//! The Scratchpads tab: a header with refresh and advanced settings, then one row per scratchpad.

use std::path::PathBuf;

use eframe::egui::{
    Align, Color32, CornerRadius, FontFamily, FontId, Layout, Popup, PopupCloseBehavior, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, UiBuilder, pos2, vec2,
};

use super::status;
use super::theme::{self, icons};
use super::toolbar::{Button, button};
use crate::shortcuts;
use crate::scratchpads::{HAS_SOURCES, Scratchpad, ScratchpadSettings, Scanner, SourceFilter};

const ROW_HEIGHT: f32 = 54.0;
const PAD: f32 = 16.0;
const BADGE_WIDTH: f32 = 66.0;
const GAP: f32 = 12.0;
/// Wide enough for the longest date text, so badges line up whatever the date.
const DATE_WIDTH: f32 = 150.0;

#[derive(Default)]
pub struct HeaderEvents {
    pub refresh: bool,
    pub settings_changed: bool,
    /// The sources changed, so the scan itself must be redone.
    pub sources_changed: bool,
}

pub enum RowEvent {
    Open { path: PathBuf, name: String },
    CopyPath(PathBuf),
    Reveal(PathBuf),
}

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(theme::SEMIBOLD.into()))
}

pub fn header(ui: &mut Ui, settings: &mut ScratchpadSettings, scanner: &Scanner, shown: usize) -> HeaderEvents {
    let mut events = HeaderEvents::default();
    let p = theme::palette(ui.ctx());
    let full = ui.available_rect_before_wrap();
    let right = Rect::from_min_max(pos2(full.right() - 230.0, full.top()), full.max);
    ui.scope_builder(UiBuilder::new().max_rect(right).layout(Layout::right_to_left(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let refresh = Button { icon: icons::ARROW_CLOCKWISE, icon_size: 14.0, label: Some("Rafraîchir"), selected: false, filled: true };
        events.refresh = button(ui, refresh).on_hover_text(format!("Relire les scratchpads ({})", shortcuts::RESCAN)).clicked();
        let advanced = Button { icon: icons::DOTS_THREE, icon_size: 16.0, label: Some("Avancé"), selected: false, filled: false };
        let response = button(ui, advanced);
        let before = *settings;
        Popup::menu(&response).close_behavior(PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
            ui.set_min_width(260.0);
            ui.checkbox(&mut settings.show_empty, "Afficher les scratchpads vides");
            ui.checkbox(&mut settings.show_sessionless, "Afficher les dossiers sans session identifiée");
            if HAS_SOURCES {
                ui.separator();
                ui.label(RichText::new("Sources").color(p.text_weak));
                ui.radio_value(&mut settings.sources, SourceFilter::Both, "Windows et WSL");
                ui.radio_value(&mut settings.sources, SourceFilter::Windows, "Windows seulement");
                ui.radio_value(&mut settings.sources, SourceFilter::Wsl, "WSL seulement");
            }
        });
        events.settings_changed = *settings != before;
        events.sources_changed = settings.sources != before.sources;
    });
    let left = Rect::from_min_max(full.min, pos2(right.left(), full.bottom()));
    ui.scope_builder(UiBuilder::new().max_rect(left).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(left));
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add_space(2.0);
        ui.label(RichText::new(icons::NOTE_PENCIL).font(theme::icon_font(16.0)).color(p.text_muted));
        ui.label(RichText::new("Scratchpads de Claude Code").font(semibold(14.0)).color(p.text));
        let state = if scanner.is_loading() {
            "Lecture en cours…".to_owned()
        } else {
            format!("{shown} sur {}", scanner.rows.len())
        };
        ui.label(RichText::new(state).color(p.text_weak));
    });
    events
}

/// Origin pill, centred on `rect`.
fn badge(ui: &Ui, rect: Rect, text: &str) {
    let p = theme::palette(ui.ctx());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(11.5, FontFamily::Name(theme::MEDIUM.into())), p.text_muted);
    let pill = Rect::from_center_size(rect.center(), vec2(BADGE_WIDTH, 20.0));
    ui.painter().rect_filled(pill, CornerRadius::same(10), p.field_bg);
    ui.painter().rect_stroke(pill, CornerRadius::same(10), Stroke::new(1.0, p.border), StrokeKind::Inside);
    ui.painter().galley(pill.center() - galley.size() / 2.0, galley, Color32::PLACEHOLDER);
}

fn subtitle(row: &Scratchpad) -> String {
    let files = match row.entries {
        0 => "vide".to_owned(),
        1 => "1 fichier".to_owned(),
        n => format!("{n} fichiers"),
    };
    match &row.session {
        Some(session) => match session.project.as_deref() {
            Some(project) => format!("{project} · {files}"),
            None => files,
        },
        None => format!("Session non identifiée · {files}"),
    }
}

/// A row per scratchpad; returns what the user asked for on one of them.
pub fn list(ui: &mut Ui, rows: &[&Scratchpad], scanner: &Scanner) -> Option<RowEvent> {
    let p = theme::palette(ui.ctx());
    if rows.is_empty() {
        let text = if !scanner.loaded {
            "Chargement…"
        } else if scanner.rows.is_empty() {
            "Aucun scratchpad trouvé"
        } else {
            "Aucun scratchpad à afficher avec ces réglages"
        };
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() / 3.0).max(0.0));
            ui.heading(text);
        });
        return None;
    }
    let mut event = None;
    ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW_HEIGHT, rows.len(), |ui, range| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for row in &rows[range] {
            let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
            if response.hovered() {
                ui.painter().rect_filled(rect, 0.0, p.hover_bg);
            }
            ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, p.border.gamma_multiply(0.5)));
            let weak = row.session.is_none();
            let title_color = if weak { p.text_weak } else { p.text };
            let title = ui.painter().layout_no_wrap(row.name(), semibold(14.0), title_color);
            let sub = ui.painter().layout_no_wrap(subtitle(row), FontId::proportional(12.0), p.text_weak);
            let block = title.size().y + 2.0 + sub.size().y;
            let top = rect.center().y - block / 2.0;
            let date = status::local_date_text(row.modified);
            let date = ui.painter().layout_no_wrap(date, FontId::proportional(12.5), p.text_muted);
            let date_x = rect.right() - PAD - date.size().x;
            let mut text_right = rect.right() - PAD - DATE_WIDTH - GAP;
            if HAS_SOURCES {
                let badge_left = text_right - BADGE_WIDTH;
                badge(ui, Rect::from_min_size(pos2(badge_left, rect.top()), vec2(BADGE_WIDTH, ROW_HEIGHT)), row.origin.label());
                text_right = badge_left - GAP;
            }
            let text_clip = Rect::from_min_max(rect.min, pos2(text_right, rect.bottom()));
            let painter = ui.painter().with_clip_rect(text_clip.intersect(ui.clip_rect()));
            painter.galley(pos2(rect.left() + PAD, top), title, Color32::PLACEHOLDER);
            painter.galley(pos2(rect.left() + PAD, top + block - sub.size().y), sub, Color32::PLACEHOLDER);
            ui.painter().galley(pos2(date_x, rect.center().y - date.size().y / 2.0), date.clone(), Color32::PLACEHOLDER);

            let response = response.on_hover_text(row.path.display().to_string());
            if response.clicked() {
                event = Some(RowEvent::Open { path: row.path.clone(), name: row.name() });
            }
            response.context_menu(|ui| {
                if ui.button("Copier le chemin").clicked() {
                    event = Some(RowEvent::CopyPath(row.path.clone()));
                    ui.close();
                }
                if ui.button(shortcuts::REVEAL_FOLDER).clicked() {
                    event = Some(RowEvent::Reveal(row.path.clone()));
                    ui.close();
                }
            });
        }
    });
    event
}
