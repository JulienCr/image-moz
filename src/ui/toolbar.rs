use std::collections::BTreeSet;
use std::time::SystemTime;

use eframe::egui::{
    Align, Align2, Color32, ComboBox, CornerRadius, FontFamily, FontId, Frame, Id, Key, Label, Layout, Margin, Popup,
    PopupCloseBehavior, Rect, Response, RichText, ScrollArea, Sense, Shadow, Stroke, StrokeKind, TextEdit, TextFormat, Tooltip, Ui,
    UiBuilder, epaint::Shape, pos2, style::{ScrollAnimation, ScrollFadeStyle}, text::LayoutJob, vec2,
};

use super::tabbar::sideways_scroll;
use super::theme::{self, Palette, icons};
use crate::shortcuts;
use crate::config::{Config, FolderSettings, MAX_SIZE, MIN_SIZE};
use crate::layout::{BentoRule, LayoutKind};
use crate::library::{Filter, QuickCounts, SortOrder};

pub const HEIGHT: f32 = 44.0;
pub const QUICK_HEIGHT: f32 = 30.0;
const CONTROL: f32 = 28.0;
const CHIP_FADE: f32 = 24.0;

#[derive(Default)]
pub struct ToolbarEvents {
    pub open: bool,
    /// The Scratchpads button was pressed.
    pub scratchpads: bool,
    /// The recursive toggle flipped: the folder must be re-read and re-watched.
    pub recursive_changed: bool,
    /// A global setting changed.
    pub config_changed: bool,
}

/// What the window width allows the toolbar to show.
#[derive(Debug, PartialEq)]
struct Responsive {
    slider_icons: bool,
    filter_width: f32,
    chip_labels: bool,
    bento_prefix: bool,
    sort_label: bool,
    slider_width: f32,
    bento_label: bool,
    slider_visible: bool,
    open_label: bool,
    separators: bool,
}

const SORT_WIDTH: f32 = 100.0;
const SORT_COMPACT_WIDTH: f32 = 52.0;
const BENTO_ICON_WIDTH: f32 = 52.0;
const IGNORED_WIDTH: f32 = 340.0;
/// Past this height the patterns scroll, so that the field stays in the window.
const IGNORED_LIST_HEIGHT: f32 = 280.0;

fn ignored_popup() -> Id {
    Id::new("ignored_popup")
}

/// Opens the popup of ignored folders, which hangs from its toolbar button.
pub fn open_ignored(ctx: &eframe::egui::Context) {
    Popup::open_id(ctx, ignored_popup());
}
/// Free space kept between the left groups and the slider/filter group.
const GROUP_GAP: f32 = 16.0;

/// Spec breakpoints, from the window width alone.
fn responsive(width: f32) -> Responsive {
    Responsive {
        slider_icons: width >= 1100.0,
        filter_width: if width >= 1100.0 { 240.0 } else { 180.0 },
        chip_labels: width >= 960.0,
        bento_prefix: width >= 960.0,
        sort_label: true,
        slider_width: 120.0,
        bento_label: true,
        slider_visible: true,
        open_label: true,
        separators: true,
    }
}

/// Degrades `r` step by step until `required(r)` fits in `available`.
fn fit(mut r: Responsive, available: f32, required: impl Fn(&Responsive) -> f32) -> Responsive {
    let steps: [fn(&mut Responsive); 8] = [
        |r| r.sort_label = false,
        |r| r.slider_width = 80.0,
        |r| r.filter_width = r.filter_width.min(140.0),
        |r| r.bento_label = false,
        |r| r.slider_visible = false,
        |r| r.open_label = false,
        |r| r.filter_width = 100.0,
        |r| r.separators = false,
    ];
    for step in steps {
        if required(&r) <= available {
            break;
        }
        step(&mut r);
    }
    r
}

fn text_width(ui: &Ui, text: &str, font: FontId) -> f32 {
    ui.painter().layout_no_wrap(text.to_owned(), font, Color32::WHITE).size().x
}

fn chip_width(ui: &Ui, icon: &str, icon_size: f32, label: Option<&str>) -> f32 {
    match label {
        Some(l) => 20.0 + text_width(ui, icon, theme::icon_font(icon_size)) + 6.0 + text_width(ui, l, medium()),
        None => CONTROL,
    }
}

fn right_group_width(r: &Responsive) -> f32 {
    if !r.slider_visible {
        return r.filter_width;
    }
    let icons = if r.slider_icons { 16.0 + 8.0 + 8.0 + 12.0 } else { 0.0 };
    r.filter_width + 8.0 + 4.0 + r.slider_width + icons
}

fn bento_width(r: &Responsive) -> f32 {
    if !r.bento_label {
        BENTO_ICON_WIDTH
    } else if r.bento_prefix {
        150.0
    } else {
        90.0
    }
}

/// Width the left groups need with `r` applied, spacing included (measured within 15 px, over).
fn left_group_width(ui: &Ui, r: &Responsive, bento: bool, ignored: &str) -> f32 {
    let label = |text| r.chip_labels.then_some(text);
    let open = if r.open_label {
        20.0 + text_width(ui, icons::FOLDER_OPEN, theme::icon_font(16.0)) + 6.0 + text_width(ui, "Ouvrir", medium())
    } else {
        CONTROL
    };
    let separator = if r.separators { 12.0 + 1.0 + 12.0 } else { 8.0 };
    let segmented = 4.0 + 3.0 * 32.0 + 2.0 * 2.0;
    let sort = if r.sort_label { SORT_WIDTH } else { SORT_COMPACT_WIDTH };
    let gaps = (if bento { 13.0 } else { 12.0 }) - if r.separators { 0.0 } else { 4.0 };
    open + CONTROL + 4.0 + separator
        + chip_width(ui, icons::TREE_STRUCTURE, 14.0, label("Récursif"))
        + chip_width(ui, icons::LIST, 14.0, label("À plat"))
        + chip_width(ui, icons::MINUS, 14.0, r.chip_labels.then_some(ignored))
        + separator
        + segmented
        + 8.0
        + sort
        + if bento { bento_width(r) } else { 0.0 }
        + gaps * 4.0
}

fn sort_label(sort: SortOrder) -> &'static str {
    match sort {
        SortOrder::DateDesc => "Date ↓",
        SortOrder::DateAsc => "Date ↑",
        SortOrder::NameAsc => "Nom A→Z",
        SortOrder::NameDesc => "Nom Z→A",
        SortOrder::SizeDesc => "Taille ↓",
        SortOrder::SizeAsc => "Taille ↑",
    }
}

fn sort_icon(sort: SortOrder) -> &'static str {
    match sort {
        SortOrder::DateDesc | SortOrder::NameDesc | SortOrder::SizeDesc => icons::SORT_DESCENDING,
        SortOrder::DateAsc | SortOrder::NameAsc | SortOrder::SizeAsc => icons::SORT_ASCENDING,
    }
}

fn rule_label(rule: BentoRule) -> &'static str {
    match rule {
        BentoRule::Recent => "Récentes",
        BentoRule::Pinned => "Épinglées",
        BentoRule::Resolution => "Plus grandes",
    }
}

fn medium() -> FontId {
    FontId::new(13.0, FontFamily::Name(theme::MEDIUM.into()))
}

fn separator(ui: &mut Ui, p: &Palette, visible: bool) {
    if !visible {
        ui.add_space(8.0);
        return;
    }
    ui.add_space(12.0);
    let (rect, _) = ui.allocate_exact_size(vec2(1.0, 20.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, p.border);
    ui.add_space(12.0);
}

pub(super) struct Button<'a> {
    pub icon: &'a str,
    pub icon_size: f32,
    pub label: Option<&'a str>,
    pub selected: bool,
    pub filled: bool,
}

/// Ghost button: transparent at rest, `hover_bg` on hover; `filled` gives it a resting fill and border.
pub(super) fn button(ui: &mut Ui, b: Button) -> Response {
    let p = theme::palette(ui.ctx());
    let enabled = ui.is_enabled();
    let color = if b.selected { p.active_text } else if b.filled { p.text } else { p.text_muted };
    let icon = ui.painter().layout_no_wrap(b.icon.to_owned(), theme::icon_font(b.icon_size), color);
    let label = b.label.map(|l| ui.painter().layout_no_wrap(l.to_owned(), medium(), color));
    let gap = if b.icon.is_empty() { 0.0 } else { 6.0 };
    let pad = if label.is_some() { 10.0 } else { (CONTROL - icon.size().x) / 2.0 };
    let width = pad * 2.0 + icon.size().x + label.as_ref().map_or(0.0, |l| gap + l.size().x);
    let (rect, response) = ui.allocate_exact_size(vec2(width, CONTROL), Sense::click());
    let fill = if b.selected {
        p.active_bg
    } else if response.hovered() && enabled {
        p.hover_bg
    } else if b.filled {
        p.button_fill
    } else {
        Color32::TRANSPARENT
    };
    let radius = CornerRadius::same(6);
    ui.painter().rect_filled(rect, radius, fill);
    if b.filled {
        ui.painter().rect_stroke(rect, radius, Stroke::new(1.0, p.border), StrokeKind::Inside);
    }
    let fade = |c: Color32| if enabled { c } else { c.gamma_multiply(0.4) };
    let mut x = rect.left() + pad;
    ui.painter().galley(pos2(x, rect.center().y - icon.size().y / 2.0), icon.clone(), fade(color));
    x += icon.size().x + gap;
    if let Some(label) = label {
        ui.painter().galley(pos2(x, rect.center().y - label.size().y / 2.0), label, fade(color));
    }
    response
}

/// Icon-only segmented control on a `field_bg` rail; returns the index clicked.
fn segmented(ui: &mut Ui, items: &[(&str, &str)], selected: usize) -> Option<usize> {
    let p = theme::palette(ui.ctx());
    let dark = ui.visuals().dark_mode;
    let width = 4.0 + items.len() as f32 * 32.0 + (items.len() - 1) as f32 * 2.0;
    let (rail, _) = ui.allocate_exact_size(vec2(width, CONTROL), Sense::hover());
    ui.painter().rect_filled(rail, CornerRadius::same(8), p.field_bg);
    let mut clicked = None;
    for (i, (icon, tip)) in items.iter().enumerate() {
        let min = rail.min + vec2(2.0 + i as f32 * 34.0, 1.0);
        let rect = Rect::from_min_size(min, vec2(32.0, 26.0));
        let response = ui.interact(rect, Id::new(("layout_segment", i)), Sense::click()).on_hover_text(*tip);
        let radius = CornerRadius::same(6);
        let color = if i == selected {
            let (fill, text) =
                if dark { (p.control_bg, Color32::from_rgb(242, 242, 245)) } else { (Color32::WHITE, p.text) };
            if !dark {
                let shadow = Shadow { offset: [0, 1], blur: 3, spread: 0, color: Color32::from_black_alpha(36) };
                ui.painter().add(Shape::from(shadow.as_shape(rect, radius)));
            }
            ui.painter().rect_filled(rect, radius, fill);
            text
        } else {
            if response.hovered() {
                ui.painter().rect_filled(rect, radius, p.hover_bg);
            }
            p.text_weak
        };
        ui.painter().text(rect.center(), Align2::CENTER_CENTER, *icon, theme::icon_font(16.0), color);
        if response.clicked() {
            clicked = Some(i);
        }
    }
    clicked
}

fn caret(ui: &Ui, rect: Rect, color: Color32) {
    let center = rect.center() + vec2(2.0, 0.0);
    ui.painter().text(center, Align2::CENTER_CENTER, icons::CARET_DOWN, theme::icon_font(10.0), color);
}

fn combo<R>(
    ui: &mut Ui,
    id: &str,
    text: impl Into<eframe::egui::WidgetText>,
    width: f32,
    items: impl FnOnce(&mut Ui) -> R,
) -> Response {
    let color = theme::palette(ui.ctx()).text_weak;
    ComboBox::from_id_salt(id)
        .selected_text(text)
        .width(width)
        .icon(move |ui, rect, _, _| caret(ui, rect, color))
        .show_ui(ui, items)
        .response
}

fn small_square(ui: &mut Ui, side: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
    ui.painter().rect_stroke(rect.shrink(1.0), CornerRadius::same(2), Stroke::new(1.5, color), StrokeKind::Inside);
}

/// Filter field with a magnifier and a round clear button; returns whether it holds the focus.
fn filter_field(ui: &mut Ui, filter: &mut String, width: f32) {
    let p = theme::palette(ui.ctx());
    let dark = ui.visuals().dark_mode;
    let id = Id::new("name_filter");
    let focused = ui.memory(|m| m.has_focus(id));
    let (rect, _) = ui.allocate_exact_size(vec2(width, CONTROL), Sense::hover());
    let active = focused || !filter.is_empty();
    let radius = CornerRadius::same(6);
    let fill = if active && !dark { Color32::WHITE } else { p.field_bg };
    if focused && !dark {
        let halo = Stroke::new(3.0, p.accent.gamma_multiply(0.15));
        ui.painter().rect_stroke(rect, radius, halo, StrokeKind::Outside);
    }
    ui.painter().rect_filled(rect, radius, fill);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, if active { p.accent } else { p.border }),
        StrokeKind::Inside,
    );
    let inner = Rect::from_min_max(rect.min + vec2(10.0, 0.0), rect.max - vec2(if filter.is_empty() { 10.0 } else { 6.0 }, 0.0));
    ui.scope_builder(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(RichText::new(icons::MAGNIFYING_GLASS).font(theme::icon_font(14.0)).color(p.text_weak));
        let reserved = if filter.is_empty() { 0.0 } else { 18.0 + 8.0 };
        ui.add(
            TextEdit::singleline(filter)
                .id(id)
                .frame(Frame::NONE)
                .margin(Margin::ZERO)
                .hint_text("Filtrer par nom…")
                .desired_width(ui.available_width() - reserved),
        );
        if !filter.is_empty() {
            let (clear, response) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
            let fill = if dark { Color32::from_rgb(52, 52, 59) } else { Color32::from_rgb(212, 212, 216) };
            ui.painter().circle_filled(clear.center(), 9.0, fill);
            ui.painter().text(clear.center(), Align2::CENTER_CENTER, icons::X, theme::icon_font(8.0), p.text);
            if response.on_hover_text("Effacer le filtre").clicked() {
                filter.clear();
            }
        }
    });
}

const KNOB_RADIUS: f32 = 7.0;
const RAIL_HEIGHT: f32 = 4.0;

/// Maps a pointer x to a whole-pixel value; the knob centre travels `KNOB_RADIUS` inside the rail.
fn value_at(x: f32, left: f32, right: f32, min: f32, max: f32) -> f32 {
    let t = ((x - left - KNOB_RADIUS) / (right - left - 2.0 * KNOB_RADIUS)).clamp(0.0, 1.0);
    (min + t * (max - min)).round()
}

fn knob_x(value: f32, left: f32, right: f32, min: f32, max: f32) -> f32 {
    let t = ((value - min) / (max - min)).clamp(0.0, 1.0);
    left + KNOB_RADIUS + t * (right - left - 2.0 * KNOB_RADIUS)
}

fn size_slider(ui: &mut Ui, config: &mut Config, p: &Palette, width: f32) -> bool {
    let (rect, mut response) = ui.allocate_exact_size(vec2(width, ui.spacing().interact_size.y), Sense::click_and_drag());
    let (left, right) = (rect.left(), rect.right());
    let before = config.target_size;
    if let Some(pos) = response.interact_pointer_pos().filter(|_| response.is_pointer_button_down_on()) {
        config.target_size = value_at(pos.x, left, right, MIN_SIZE, MAX_SIZE);
    }
    if response.has_focus() {
        let step = ui.input(|i| i.key_pressed(Key::ArrowRight) as i8 - i.key_pressed(Key::ArrowLeft) as i8);
        config.target_size = (config.target_size + f32::from(step)).clamp(MIN_SIZE, MAX_SIZE);
    }
    if config.target_size != before {
        response.mark_changed();
    }

    let c = rect.center().y;
    let cx = knob_x(config.target_size, left, right, MIN_SIZE, MAX_SIZE);
    let painter = ui.painter();
    let rail = Rect::from_min_max(pos2(left, c - RAIL_HEIGHT / 2.0), pos2(right, c + RAIL_HEIGHT / 2.0));
    painter.rect_filled(rail, 2.0, p.slider_rail);
    painter.rect_filled(Rect::from_min_max(rail.min, pos2(cx, rail.bottom())), 2.0, p.accent);

    let center = pos2(cx, c);
    let knob = Rect::from_center_size(center, vec2(2.0 * KNOB_RADIUS, 2.0 * KNOB_RADIUS));
    let shadow = Shadow { offset: [0, 1], blur: p.knob_shadow_blur, spread: 0, color: p.knob_shadow };
    painter.add(shadow.as_shape(knob, KNOB_RADIUS));
    painter.circle(center, KNOB_RADIUS, p.knob_fill, Stroke::new(1.0, p.knob_border));
    if response.hovered() || response.dragged() || response.has_focus() {
        painter.circle_stroke(center, KNOB_RADIUS - 0.5, Stroke::new(1.0, p.accent.gamma_multiply(0.6)));
    }

    let text = format!("Taille cible : {} px", config.target_size);
    if response.dragged() {
        Tooltip::always_open(ui.ctx().clone(), response.layer_id, response.id, eframe::egui::PopupAnchor::Pointer)
            .show(|ui| ui.label(text));
    } else {
        response.clone().on_hover_text(text);
    }
    response.changed()
}

/// Type chips to show: the library's types, plus selected ones that vanished; none when too few kinds.
fn type_chips(counts: &QuickCounts, selected: &BTreeSet<String>) -> Vec<(String, usize)> {
    if counts.types.len() < 2 && selected.is_empty() {
        return Vec::new();
    }
    let mut chips = counts.types.clone();
    chips.extend(selected.iter().filter(|s| !counts.types.iter().any(|(t, _)| t == *s)).map(|s| (s.clone(), 0)));
    chips
}

/// Chip row under the toolbar: today and file types, plus a clear button while one is active.
pub fn quick_row(ui: &mut Ui, filter: &mut Filter, counts: &QuickCounts, since: SystemTime) {
    let p = theme::palette(ui.ctx());
    let full = ui.available_rect_before_wrap();
    let mut clear = false;
    let clear_width = if filter.has_quick() { CONTROL + 8.0 } else { 0.0 };
    if clear_width > 0.0 {
        let rect = Rect::from_min_max(pos2(full.right() - CONTROL, full.top()), full.max);
        ui.scope_builder(UiBuilder::new().max_rect(rect).layout(Layout::right_to_left(Align::Center)), |ui| {
            let x = Button { icon: icons::X, icon_size: 14.0, label: None, selected: false, filled: false };
            clear = button(ui, x).on_hover_text("Effacer les filtres rapides").clicked();
        });
    }
    let left = Rect::from_min_max(full.min, pos2(full.right() - clear_width, full.bottom()));
    ui.scope_builder(UiBuilder::new().max_rect(left).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(left));
        ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
        let label = format!("Aujourd'hui {}", counts.today);
        let today = Button { icon: icons::CLOCK, icon_size: 14.0, label: Some(&label), selected: filter.since.is_some(), filled: false };
        let tip = "Fichiers modifiés ou créés depuis 8 h (la journée va de 8 h à 8 h)";
        if button(ui, today).on_hover_text(tip).clicked() {
            filter.since = if filter.since.is_some() { None } else { Some(since) };
        }
        let chips = type_chips(counts, &filter.types);
        if !chips.is_empty() {
            separator(ui, p, true);
        }
        type_row(ui, &mut filter.types, chips);
    });
    if clear {
        filter.since = None;
        filter.types.clear();
    }
}

/// The type chips, scrolling sideways when the row is too narrow for them.
fn type_row(ui: &mut Ui, types: &mut BTreeSet<String>, chips: Vec<(String, usize)>) {
    // A mouse has no horizontal wheel.
    ui.style_mut().always_scroll_the_only_direction = true;
    ui.spacing_mut().scroll.fade = ScrollFadeStyle { strength: 1.0, size: CHIP_FADE };
    let seen_id = ui.id().with("types_seen");
    // Revealed only when the active set changed elsewhere, so that the user's scrolling is left alone.
    let reveal = ui.data(|d| d.get_temp::<BTreeSet<String>>(seen_id)).as_ref() != Some(types);
    sideways_scroll().auto_shrink(false).show(ui, |ui| {
        let mut reveal = reveal;
        for (name, count) in chips {
            let label = format!("{name} {count}");
            let selected = types.contains(&name);
            let chip = Button { icon: "", icon_size: 14.0, label: Some(&label), selected, filled: false };
            let response = button(ui, chip);
            if response.gained_focus() || (reveal && selected) {
                response.scroll_to_me_animation(None, ScrollAnimation::none());
                reveal = false;
            }
            if response.clicked() && !types.remove(&name) {
                types.insert(name);
            }
        }
    });
    ui.data_mut(|d| d.insert_temp(seen_id, types.clone()));
}

fn ignored_label(count: usize) -> String {
    if count == 0 { "Ignorés".to_owned() } else { format!("Ignorés {count}") }
}

/// The popup of ignored folders: one line per pattern and a field to add one; true when the list changed.
fn ignored_list(ui: &mut Ui, config: &mut Config) -> bool {
    let p = theme::palette(ui.ctx());
    ui.set_width(IGNORED_WIDTH);
    // Passes are counted per window, so is the last one the popup was shown in.
    let shown = Id::new(("ignored_shown", ui.ctx().viewport_id()));
    let pass = ui.ctx().cumulative_pass_nr();
    let just_opened = ui.data_mut(|d| d.get_temp::<u64>(shown)).is_none_or(|last| pass > last + 1);
    ui.data_mut(|d| d.insert_temp(shown, pass));
    let mut removed = None;
    ScrollArea::vertical().max_height(IGNORED_LIST_HEIGHT).show(ui, |ui| {
        for (i, pattern) in config.ignored_folders.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let x = Button { icon: icons::X, icon_size: 12.0, label: None, selected: false, filled: false };
                    if button(ui, x).on_hover_text("Retirer").clicked() {
                        removed = Some(i);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(Label::new(RichText::new(pattern).color(p.text)).truncate());
                    });
                });
            });
        }
    });
    let mut changed = removed.map(|i| config.ignored_folders.remove(i)).is_some();
    let id = Id::new("ignored_draft");
    // What was refused the last time the popup was open would be completed by the next typing.
    let kept = if just_opened { None } else { ui.data_mut(|d| d.get_temp(id)) };
    let mut draft: String = kept.unwrap_or_default();
    let field = ui.add(
        TextEdit::singleline(&mut draft)
            // Fixed: an added pattern shifts automatic ids, and the field would lose the focus.
            .id(Id::new("ignored_field"))
            .hint_text("Nom de dossier, ex. : chrome-* ou profiles/chrome-*")
            .desired_width(IGNORED_WIDTH - 8.0),
    );
    if field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
        // A refused pattern stays in the field, to be corrected.
        if config.add_ignored(&draft) {
            draft.clear();
            changed = true;
        }
        field.request_focus();
    }
    // A click on a remove button took the focus too.
    if just_opened || removed.is_some() {
        field.request_focus();
    }
    ui.data_mut(|d| d.insert_temp(id, draft));
    changed
}

/// `folder` holds the active tab's settings; its controls are disabled when no tab is open.
pub fn show(
    ui: &mut Ui,
    config: &mut Config,
    folder: &mut FolderSettings,
    filter: &mut String,
    has_tab: bool,
) -> ToolbarEvents {
    let mut events = ToolbarEvents::default();
    let p = theme::palette(ui.ctx());
    let bento = config.layout == LayoutKind::Bento;
    let ignored = ignored_label(config.ignored_folders.len());
    let narrow = fit(responsive(ui.ctx().viewport_rect().width()), ui.available_width(), |r| {
        left_group_width(ui, r, bento, &ignored) + GROUP_GAP + right_group_width(r)
    });
    let full = ui.available_rect_before_wrap();
    let right_rect = Rect::from_min_max(pos2(full.right() - right_group_width(&narrow), full.top()), full.max);
    let left_rect = Rect::from_min_max(full.min, pos2(right_rect.left() - GROUP_GAP / 2.0, full.bottom()));
    ui.scope_builder(UiBuilder::new().max_rect(right_rect).layout(Layout::right_to_left(Align::Center)), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add_enabled_ui(has_tab, |ui| filter_field(ui, filter, narrow.filter_width));
        ui.add_space(4.0);
        ui.scope(|ui| {
            if !narrow.slider_visible {
                return;
            }
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Right to left: the large icon is added first, so the order below is reversed.
                if narrow.slider_icons {
                    small_square(ui, 16.0, p.text_weak);
                    ui.add_space(8.0);
                }
                events.config_changed |= size_slider(ui, config, p, narrow.slider_width);
                if narrow.slider_icons {
                    ui.add_space(8.0);
                    small_square(ui, 12.0, p.text_weak);
                }
            });
        });
    });
    ui.scope_builder(UiBuilder::new().max_rect(left_rect).layout(Layout::left_to_right(Align::Center)), |ui| {
        ui.set_clip_rect(ui.clip_rect().intersect(left_rect));
        ui.spacing_mut().item_spacing = vec2(4.0, 0.0);
        let open = Button { icon: icons::FOLDER_OPEN, icon_size: 16.0, label: narrow.open_label.then_some("Ouvrir"), selected: false, filled: true };
        if button(ui, open).on_hover_text("Ouvrir un dossier").clicked() {
            events.open = true;
        }
        let pads = Button { icon: icons::NOTE_PENCIL, icon_size: 16.0, label: None, selected: false, filled: false };
        if button(ui, pads).on_hover_text(format!("Scratchpads de Claude Code ({})", shortcuts::SCRATCHPADS)).clicked() {
            events.scratchpads = true;
        }
        separator(ui, p, narrow.separators);

        ui.add_enabled_ui(has_tab, |ui| {
            let label = |text| narrow.chip_labels.then_some(text);
            let recursive = Button {
                icon: icons::TREE_STRUCTURE,
                icon_size: 14.0,
                label: label("Récursif"),
                selected: folder.recursive,
                filled: false,
            };
            if button(ui, recursive).on_hover_text("Récursif").clicked() {
                folder.recursive = !folder.recursive;
                events.recursive_changed = true;
            }
            ui.add_enabled_ui(folder.recursive, |ui| {
                let flat =
                    Button { icon: icons::LIST, icon_size: 14.0, label: label("À plat"), selected: folder.flat, filled: false };
                if button(ui, flat).on_hover_text("À plat : une seule liste, sans regroupement par dossier").clicked() {
                    folder.flat = !folder.flat;
                }
                let label = narrow.chip_labels.then_some(ignored.as_str());
                let chip = Button { icon: icons::MINUS, icon_size: 14.0, label, selected: false, filled: false };
                let response = button(ui, chip).on_hover_text("Dossiers ignorés");
                let popup = Popup::menu(&response).id(ignored_popup());
                popup.close_behavior(PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
                    events.config_changed |= ignored_list(ui, config);
                });
            });
        });
        separator(ui, p, narrow.separators);

        let kinds = [LayoutKind::Grid, LayoutKind::Justified, LayoutKind::Bento];
        let items = [
            (icons::GRID_FOUR, "Grille (1)"),
            (icons::ROWS, "Justifié (2)"),
            (icons::LAYOUT, "Bento (3)"),
        ];
        let current = kinds.iter().position(|k| *k == config.layout).unwrap_or(0);
        if let Some(i) = segmented(ui, &items, current)
            && kinds[i] != config.layout
        {
            config.layout = kinds[i];
            events.config_changed = true;
        }
        ui.add_space(8.0);

        ui.add_enabled_ui(has_tab, |ui| {
            let mut job = LayoutJob::default();
            let color = p.text_muted;
            job.append(sort_icon(folder.sort), 0.0, TextFormat::simple(theme::icon_font(14.0), color));
            if narrow.sort_label {
                job.append(sort_label(folder.sort), 6.0, TextFormat::simple(medium(), color));
            }
            let width = if narrow.sort_label { SORT_WIDTH } else { SORT_COMPACT_WIDTH };
            let response = combo(ui, "sort_order", job, width, |ui| {
                for sort in [SortOrder::DateDesc, SortOrder::DateAsc, SortOrder::NameAsc, SortOrder::NameDesc, SortOrder::SizeDesc, SortOrder::SizeAsc] {
                    ui.selectable_value(&mut folder.sort, sort, sort_label(sort));
                }
            });
            if !narrow.sort_label {
                response.on_hover_text(format!("Tri : {}", sort_label(folder.sort)));
            }
        });
        if config.layout == LayoutKind::Bento {
            let mut job = LayoutJob::default();
            let regular = FontId::proportional(13.0);
            if !narrow.bento_label {
                job.append(icons::ARROWS_OUT, 0.0, TextFormat::simple(theme::icon_font(14.0), p.text_weak));
            } else {
                if narrow.bento_prefix {
                    job.append("Grandes : ", 0.0, TextFormat::simple(regular, p.text_weak));
                }
                job.append(rule_label(config.bento_rule), 0.0, TextFormat::simple(medium(), p.text));
            }
            let response = combo(ui, "bento_rule", job, bento_width(&narrow), |ui| {
                for rule in [BentoRule::Recent, BentoRule::Pinned, BentoRule::Resolution] {
                    events.config_changed |= ui.selectable_value(&mut config.bento_rule, rule, rule_label(rule)).changed();
                }
            });
            if !narrow.bento_label {
                response.on_hover_text(format!("Grandes : {}", rule_label(config.bento_rule)));
            }
        }

    });
    events
}

#[cfg(test)]
mod tests {
    use eframe::egui::ViewportId;

    use super::*;

    /// The quick row in a narrow or wide window, as the application shows it.
    struct Row {
        ctx: eframe::egui::Context,
        width: f32,
        counts: QuickCounts,
        filter: Filter,
    }

    impl Row {
        fn new(width: f32, types: usize) -> Self {
            let ctx = eframe::egui::Context::default();
            theme::install_fonts(&ctx);
            let types = (0..types).map(|i| (format!("T{i:02}"), 1)).collect();
            let counts = QuickCounts { types, ..QuickCounts::default() };
            Self { ctx, width, counts, filter: Filter::default() }
        }

        /// Where each text was drawn and seen, and how many fades were painted.
        fn frame(&mut self, events: Vec<eframe::egui::Event>) -> (Vec<(String, Rect, bool)>, usize) {
            let raw = eframe::egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(self.width, 200.0))),
                events,
                ..Default::default()
            };
            let out = self.ctx.run_ui(raw, |ui| {
                eframe::egui::Panel::top("row")
                    .frame(Frame::NONE.fill(Color32::BLACK))
                    .exact_size(QUICK_HEIGHT)
                    .show(ui, |ui| quick_row(ui, &mut self.filter, &self.counts, SystemTime::UNIX_EPOCH));
            });
            let mut texts = Vec::new();
            let mut fades = 0;
            for clipped in out.shapes {
                match clipped.shape {
                    Shape::Text(t) => {
                        let rect = t.galley.rect.translate(t.pos.to_vec2());
                        let seen = clipped.clip_rect.contains_rect(rect);
                        texts.push((t.galley.text().to_owned(), rect, seen));
                    }
                    Shape::Mesh(_) => fades += 1,
                    _ => {}
                }
            }
            (texts, fades)
        }

        fn settle(&mut self) -> (Vec<(String, Rect, bool)>, usize) {
            for _ in 0..60 {
                self.frame(Vec::new());
            }
            self.frame(Vec::new())
        }

        fn wheel(&mut self, delta: f32) {
            self.frame(vec![
                eframe::egui::Event::PointerMoved(pos2(self.width / 2.0, QUICK_HEIGHT / 2.0)),
                eframe::egui::Event::MouseWheel {
                    unit: eframe::egui::MouseWheelUnit::Line,
                    delta: vec2(0.0, delta),
                    phase: eframe::egui::TouchPhase::Move,
                    modifiers: Default::default(),
                },
            ]);
        }

        fn click(&mut self, pos: eframe::egui::Pos2) {
            let button = |pressed| eframe::egui::Event::PointerButton {
                pos,
                button: eframe::egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            self.frame(vec![eframe::egui::Event::PointerMoved(pos)]);
            self.frame(vec![button(true)]);
            self.frame(vec![button(false)]);
        }
    }

    fn text<'a>(texts: &'a [(String, Rect, bool)], wanted: &str) -> &'a (String, Rect, bool) {
        texts.iter().find(|t| t.0 == wanted).expect(wanted)
    }

    #[test]
    fn a_vertical_wheel_brings_the_last_type_into_view_where_a_click_selects_it() {
        let mut row = Row::new(400.0, 15);
        let (before, fades) = row.settle();
        assert!(!before.iter().any(|t| t.0 == "T14 1" && t.2));
        assert_eq!(fades, 1, "the right side only");
        row.wheel(-100.0);
        let (after, fades) = row.settle();
        assert_eq!(fades, 1, "the left side only");
        assert_eq!(text(&after, "Aujourd'hui 0").1, text(&before, "Aujourd'hui 0").1);
        let last = text(&after, "T14 1");
        assert!(last.2);
        row.click(last.1.center());
        assert_eq!(row.filter.types, BTreeSet::from(["T14".to_owned()]));
        let (cleared, _) = row.settle();
        assert_eq!(text(&cleared, icons::X).1.center().x, 400.0 - CONTROL / 2.0);
    }

    #[test]
    fn a_row_that_fits_neither_scrolls_nor_fades() {
        let mut row = Row::new(900.0, 3);
        let (before, fades) = row.settle();
        assert_eq!(fades, 0);
        row.wheel(-100.0);
        assert_eq!(row.settle(), (before, 0));
    }

    #[test]
    fn an_active_type_is_revealed_once_and_the_user_may_scroll_away_from_it() {
        let mut row = Row::new(400.0, 15);
        row.filter.types.insert("T14".to_owned());
        let (texts, _) = row.settle();
        assert!(text(&texts, "T14 1").2);
        let clear = text(&texts, icons::X).1;
        row.wheel(100.0);
        let (texts, _) = row.settle();
        assert!(text(&texts, "T00 1").2);
        assert!(!texts.iter().any(|t| t.0 == "T14 1" && t.2));
        assert_eq!(text(&texts, icons::X).1, clear);
    }

    #[test]
    fn the_ignored_popup_takes_the_keys_as_it_opens_and_keeps_them_after_each_addition() {
        let ctx = eframe::egui::Context::default();
        theme::install_fonts(&ctx);
        let mut config = Config::default();
        let mut settings = FolderSettings { recursive: true, ..FolderSettings::default() };
        let mut frame = |events: Vec<eframe::egui::Event>| {
            let raw = eframe::egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1400.0, 900.0))),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(raw, |ui| {
                show(ui, &mut config, &mut settings, &mut String::new(), true);
            });
            (config.ignored_folders.clone(), ctx.egui_wants_keyboard_input())
        };
        let enter = || eframe::egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let typed = |text: &str| eframe::egui::Event::Text(text.to_owned());
        frame(Vec::new());
        open_ignored(&ctx);
        frame(Vec::new());
        assert!(frame(Vec::new()).1, "the field has the focus as the popup opens");
        for pattern in ["chrome-*", "cache"] {
            frame(vec![typed(pattern)]);
            frame(vec![enter()]);
            frame(Vec::new());
        }
        assert_eq!(frame(Vec::new()), (vec!["chrome-*".to_owned(), "cache".to_owned()], true));
    }

    #[test]
    fn the_ignored_popup_takes_the_keys_in_a_second_window_too() {
        let ctx = eframe::egui::Context::default();
        theme::install_fonts(&ctx);
        let mut config = Config::default();
        let mut settings = FolderSettings { recursive: true, ..FolderSettings::default() };
        let mut frame = |viewport: ViewportId, open: bool| {
            let raw = eframe::egui::RawInput {
                viewport_id: viewport,
                viewports: std::iter::once((viewport, Default::default())).collect(),
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1400.0, 900.0))),
                ..Default::default()
            };
            let mut typing = false;
            let _ = ctx.run_ui(raw, |ui| {
                typing = ui.ctx().egui_wants_keyboard_input();
                show(ui, &mut config, &mut settings, &mut String::new(), true);
                if open {
                    open_ignored(ui.ctx());
                }
            });
            typing
        };
        // Many passes in the first window, its popup open, then a second window that is younger.
        frame(ViewportId::ROOT, true);
        for _ in 0..20 {
            frame(ViewportId::ROOT, false);
        }
        assert!(frame(ViewportId::ROOT, false));
        let second = ViewportId::from_hash_of("second");
        frame(second, false);
        frame(second, true);
        frame(second, false);
        assert!(frame(second, false), "the field has the focus there as well");
    }

    #[test]
    fn a_refused_pattern_does_not_outlive_the_popup_it_was_typed_in() {
        let ctx = eframe::egui::Context::default();
        theme::install_fonts(&ctx);
        let mut config = Config::default();
        config.add_ignored("cache");
        let mut settings = FolderSettings { recursive: true, ..FolderSettings::default() };
        let mut frame = |events: Vec<eframe::egui::Event>| {
            let raw = eframe::egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1400.0, 900.0))),
                events,
                ..Default::default()
            };
            let _ = ctx.run_ui(raw, |ui| {
                show(ui, &mut config, &mut settings, &mut String::new(), true);
            });
            config.ignored_folders.clone()
        };
        let key = |key| eframe::egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        let typed = |text: &str| eframe::egui::Event::Text(text.to_owned());
        let open = |frame: &mut dyn FnMut(Vec<eframe::egui::Event>) -> Vec<String>| {
            open_ignored(&ctx);
            frame(Vec::new());
            frame(Vec::new());
        };
        frame(Vec::new());
        open(&mut frame);
        // A duplicate is refused and stays, to be corrected.
        frame(vec![typed("cache")]);
        frame(vec![key(Key::Enter)]);
        frame(vec![typed("-2")]);
        frame(vec![key(Key::Enter)]);
        assert_eq!(frame(Vec::new()), ["cache", "cache-2"]);
        frame(vec![typed("cache")]);
        frame(vec![key(Key::Enter)]);
        frame(vec![key(Key::Escape)]);
        frame(Vec::new());
        frame(Vec::new());

        open(&mut frame);
        frame(vec![typed("tmp")]);
        frame(vec![key(Key::Enter)]);
        assert_eq!(frame(Vec::new()), ["cache", "cache-2", "tmp"]);
    }

    #[test]
    fn slider_value_and_knob_position_round_trip() {
        assert_eq!(value_at(0.0, 0.0, 120.0, 64.0, 512.0), 64.0);
        assert_eq!(value_at(500.0, 0.0, 120.0, 64.0, 512.0), 512.0);
        for v in [64.0, 170.0, 300.0, 512.0] {
            let x = knob_x(v, 10.0, 130.0, 64.0, 512.0);
            assert!((value_at(x, 10.0, 130.0, 64.0, 512.0) - v).abs() <= 4.0);
        }
    }

    #[test]
    fn breakpoints_follow_the_spec() {
        let wide = responsive(1280.0);
        assert!(wide.slider_icons && wide.chip_labels && wide.bento_prefix);
        assert_eq!(wide.filter_width, 240.0);

        let medium = responsive(1000.0);
        assert!(!medium.slider_icons && medium.chip_labels);
        assert_eq!(medium.filter_width, 180.0);

        let small = responsive(900.0);
        assert!(!small.chip_labels && !small.bento_prefix);
    }

    #[test]
    fn breakpoints_are_inclusive_at_the_threshold() {
        assert!(responsive(1100.0).slider_icons);
        assert!(!responsive(1099.0).slider_icons);
        assert!(responsive(960.0).chip_labels);
        assert!(!responsive(959.0).chip_labels);
    }

    /// Required width of a fake toolbar: each degradation step frees exactly 20 px.
    fn fake_required(r: &Responsive) -> f32 {
        100.0
            + if r.sort_label { 20.0 } else { 0.0 }
            + if r.slider_width > 80.0 { 20.0 } else { 0.0 }
            + if r.filter_width > 140.0 { 20.0 } else { 0.0 }
            + if r.bento_label { 20.0 } else { 0.0 }
    }

    #[test]
    fn nothing_degrades_when_everything_fits() {
        let r = fit(responsive(1280.0), 1000.0, fake_required);
        assert!(r.sort_label && r.bento_label);
        assert_eq!((r.slider_width, r.filter_width), (120.0, 240.0));
    }

    #[test]
    fn steps_apply_in_order_and_stop_once_it_fits() {
        let r = fit(responsive(1000.0), 179.0, fake_required);
        assert!(!r.sort_label && r.slider_width == 120.0);

        let r = fit(responsive(1000.0), 159.0, fake_required);
        assert!(!r.sort_label && r.slider_width == 80.0 && r.filter_width == 180.0);

        let r = fit(responsive(1000.0), 139.0, fake_required);
        assert!(r.filter_width == 140.0 && r.bento_label);

        let r = fit(responsive(1000.0), 100.0, fake_required);
        assert!(!r.sort_label && !r.bento_label && r.slider_width == 80.0 && r.filter_width == 140.0);
    }

    #[test]
    fn late_steps_hide_the_slider_then_shrink_open_filter_and_separators() {
        let need = |r: &Responsive| {
            100.0
                + if r.slider_visible { 20.0 } else { 0.0 }
                + if r.open_label { 20.0 } else { 0.0 }
                + if r.filter_width > 100.0 { 20.0 } else { 0.0 }
                + if r.separators { 20.0 } else { 0.0 }
        };
        let base = || {
            let mut r = responsive(900.0);
            (r.sort_label, r.slider_width, r.bento_label) = (false, 80.0, false);
            r.filter_width = 140.0;
            r
        };
        let r = fit(base(), 160.0, need);
        assert!(!r.slider_visible && r.open_label && r.filter_width == 140.0 && r.separators);
        let r = fit(base(), 140.0, need);
        assert!(!r.open_label && r.filter_width == 140.0);
        let r = fit(base(), 120.0, need);
        assert!(r.filter_width == 100.0 && r.separators);
        let r = fit(base(), 100.0, need);
        assert!(!r.separators && !r.slider_visible && !r.open_label && r.filter_width == 100.0);
    }

    #[test]
    fn the_filter_never_grows_when_it_shrinks() {
        let r = fit(responsive(1280.0), 0.0, fake_required);
        assert_eq!(r.filter_width, 100.0);
        let r = fit(responsive(600.0), 0.0, fake_required);
        assert_eq!(r.filter_width, 100.0);
    }

    fn counts(types: &[(&str, usize)]) -> QuickCounts {
        QuickCounts { today: 0, types: types.iter().map(|(n, c)| ((*n).to_owned(), *c)).collect() }
    }

    #[test]
    fn type_chips_hide_for_a_single_type_unless_one_is_selected() {
        let one = counts(&[("PNG", 4)]);
        assert!(type_chips(&one, &BTreeSet::new()).is_empty());
        assert_eq!(type_chips(&one, &["PNG".to_owned()].into()), [("PNG".to_owned(), 4)]);
        assert!(type_chips(&counts(&[]), &BTreeSet::new()).is_empty());
        let two = counts(&[("PNG", 4), ("JPG", 1)]);
        assert_eq!(type_chips(&two, &BTreeSet::new()).len(), 2);
    }

    #[test]
    fn type_chips_keep_a_selected_type_that_left_the_folder() {
        let two = counts(&[("PNG", 4), ("JPG", 1)]);
        let chips = type_chips(&two, &["GLB".to_owned()].into());
        assert_eq!(chips.last(), Some(&("GLB".to_owned(), 0)));
    }
}
