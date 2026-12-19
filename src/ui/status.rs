use std::borrow::Cow;
use std::path::Path;
use std::time::{Duration as MediaDuration, SystemTime};

use chrono::{DateTime, Datelike, Duration, Local, NaiveDateTime, TimeZone, Timelike};
use eframe::egui::{Align, Color32, Context, Frame, Label, Layout, Margin, RichText, Sense, Ui, vec2};

use super::theme;

use crate::formats::{self, MediaKind};
use crate::library::Entry;

/// French size text with a decimal comma: `1,5 Ko`, `12,0 Mo`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["Ko", "Mo", "Go", "To"];
    if bytes < 1024 {
        return format!("{bytes} o");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    // Compare the rounded value so 1023.96 Ko becomes "1,0 Mo", not "1024,0 Ko".
    while (value * 10.0).round() >= 10240.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit]).replace('.', ",")
}

const MONTHS: [&str; 12] =
    ["janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.", "déc."];

/// `aujourd'hui 14:32`, `hier 09:10` or `12 nov. 2026 14:32`; absolute for a future date.
pub fn date_text(t: NaiveDateTime, now: NaiveDateTime) -> String {
    let clock = format!("{:02}:{:02}", t.hour(), t.minute());
    match (now.date() - t.date()).num_days() {
        0 => format!("aujourd'hui {clock}"),
        1 => format!("hier {clock}"),
        _ => format!("{} {} {} {clock}", t.day(), MONTHS[t.month0() as usize], t.year()),
    }
}

/// Uppercases the first letter, for a text that starts a line.
pub fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
}

/// [`date_text`] in the local time zone, relative to the current time.
pub fn local_date_text(t: SystemTime) -> String {
    date_text(DateTime::<Local>::from(t).naive_local(), Local::now().naive_local())
}

/// Hour at which a day starts for the "today" filter, so that a late night stays in one day.
const DAY_START_HOUR: u32 = 8;

/// The latest [`DAY_START_HOUR`] at or before `now`.
fn day_start(now: NaiveDateTime) -> NaiveDateTime {
    let date = (now - Duration::hours(DAY_START_HOUR.into())).date();
    date.and_hms_opt(DAY_START_HOUR, 0, 0).unwrap_or_default()
}

/// Local start of the current day, see [`day_start`].
pub fn start_of_today() -> SystemTime {
    let wanted = day_start(Local::now().naive_local());
    // A DST change can skip that time; the next hour is the first valid instant then.
    let start = Local
        .from_local_datetime(&wanted)
        .earliest()
        .or_else(|| Local.from_local_datetime(&(wanted + Duration::hours(1))).earliest());
    start.map_or(SystemTime::UNIX_EPOCH, SystemTime::from)
}

/// (label, date) pairs for the modification and, when known, creation time.
pub fn date_parts(entry: &Entry) -> Vec<(&'static str, String)> {
    let mut parts = vec![("modifié", local_date_text(entry.mtime))];
    parts.extend(entry.created.map(|t| ("créé", local_date_text(t))));
    parts
}

/// `modifié … · créé …`, for text that continues a line.
pub fn dates_text(entry: &Entry) -> String {
    date_parts(entry).iter().map(|(label, date)| format!("{label} {date}")).collect::<Vec<_>>().join(" · ")
}

/// `12 345 triangles` with a narrow no-break space between thousands.
pub fn triangles_text(count: Option<u32>) -> String {
    let Some(n) = count else { return "? triangles".to_string() };
    format!("{} triangle{}", group_thousands(n), if n == 1 { "" } else { "s" })
}

/// `48 212` with a narrow no-break space (U+202F) between thousands.
pub fn group_thousands(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('\u{202F}');
        }
        out.push(c);
    }
    out
}

/// `0:42`, or `1:02:03` from one hour on; whole seconds, rounded down.
pub fn duration_text(duration: MediaDuration) -> String {
    let total = duration.as_secs();
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    if hours > 0 { format!("{hours}:{minutes:02}:{seconds:02}") } else { format!("{minutes}:{seconds:02}") }
}

/// Format label of a tile: `MP4 · 0:42` once the length of a media is known.
pub fn badge_text(path: &Path, duration: Option<MediaDuration>) -> Option<Cow<'static, str>> {
    let badge = formats::badge(path)?;
    Some(match duration {
        Some(d) if crate::preview::is_media(path) => Cow::Owned(format!("{badge} · {}", duration_text(d))),
        _ => Cow::Borrowed(badge),
    })
}

/// Empty for `.blend` files, whose size says nothing about the scene.
///
/// A sound has no size in pixels: only its length, when known.
pub fn dims_text(entry: &Entry) -> String {
    let length = entry.duration.map(duration_text);
    match formats::kind(&entry.path) {
        Some(MediaKind::Model) => triangles_text(entry.triangles),
        Some(MediaKind::Blend) => String::new(),
        Some(MediaKind::Audio) => length.unwrap_or_default(),
        _ => {
            let dims = match entry.dims {
                Some((w, h)) => format!("{w} × {h}"),
                None => "? × ?".to_string(),
            };
            match length {
                Some(length) => format!("{dims} · {length}"),
                None => dims,
            }
        }
    }
}

/// Dimensions and size on one line, shared by the tooltip and the status bar.
pub fn meta_text(entry: &Entry) -> String {
    let dims = dims_text(entry);
    if dims.is_empty() {
        format_size(entry.size)
    } else {
        format!("{dims}  ·  {}", format_size(entry.size))
    }
}

pub fn images_text(count: usize) -> String {
    if count == 1 { "1 image".to_string() } else { format!("{count} images") }
}

pub fn selected_text(count: usize) -> String {
    if count > 1 { format!("{count} sélectionnées") } else { format!("{count} sélectionnée") }
}

pub struct StatusInfo<'a> {
    pub entry: Option<&'a Entry>,
    pub recursive: bool,
    pub total: usize,
    /// Images matching the name filter; `None` when no filter is set.
    pub matching: Option<usize>,
    pub selected: usize,
    pub loading: bool,
    /// The folder watcher is running.
    pub live: bool,
    /// Transient notice; replaces the entry summary while set.
    pub message: Option<&'a str>,
}

pub const HEIGHT: f32 = 30.0;
const TEXT_SIZE: f32 = 12.5;
const MONO_SIZE: f32 = 12.0;

pub fn frame(ctx: &Context) -> Frame {
    Frame::NONE.fill(theme::palette(ctx).status_bg).inner_margin(Margin::symmetric(12, 0))
}

pub fn count_text(total: usize, matching: Option<usize>) -> String {
    match matching {
        Some(n) => format!("{n} / {} (filtre)", images_text(total)),
        None => images_text(total),
    }
}

fn text(s: impl Into<String>, color: Color32) -> RichText {
    RichText::new(s.into()).size(TEXT_SIZE).color(color)
}

fn mono(s: impl Into<String>, color: Color32) -> RichText {
    RichText::new(s.into()).monospace().size(MONO_SIZE).color(color)
}

fn live_dot(ui: &mut Ui, live: bool) {
    let p = theme::palette(ui.ctx());
    let color = if live { p.arrival } else { p.text_weak.gamma_multiply(0.5) };
    ui.spacing_mut().item_spacing.x = 6.0;
    let (rect, _) = ui.allocate_exact_size(vec2(7.0, 7.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
    ui.label(text("En direct", p.text_weak));
}

fn divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(1.0, 14.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, theme::palette(ui.ctx()).border);
}

fn entry_info(ui: &mut Ui, entry: &Entry, recursive: bool) {
    let p = theme::palette(ui.ctx());
    ui.add(Label::new(text(&entry.name, p.text).strong()).truncate());
    let dims = dims_text(entry);
    if !dims.is_empty() {
        ui.label(mono(dims, p.text_muted));
    }
    ui.label(mono(format_size(entry.size), p.text_muted));
    for (label, date) in date_parts(entry) {
        ui.label(text(format!("{label} {date}"), p.text_weak));
    }
    if recursive && !entry.rel_dir.is_empty() {
        ui.label(text(&entry.rel_dir, p.text_weak));
    }
    if entry.error {
        ui.label(text(format!("{} illisible", theme::icons::WARNING), p.error));
    }
}

pub fn show(ui: &mut Ui, info: &StatusInfo) {
    let p = theme::palette(ui.ctx());
    ui.set_height(HEIGHT);
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        live_dot(ui, info.live);
        divider(ui);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(text(concat!("v", env!("CARGO_PKG_VERSION")), p.text_weak));
            if info.selected > 0 {
                ui.label(text(selected_text(info.selected), p.accent));
            }
            ui.label(text(count_text(info.total, info.matching), p.text_muted));
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                if let Some(message) = info.message {
                    ui.add(Label::new(text(message, p.text)).truncate());
                } else if let Some(entry) = info.entry {
                    entry_info(ui, entry, info.recursive);
                } else if info.loading {
                    ui.label(text("Chargement…", p.text_weak));
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_runs_from_eight_to_eight() {
        let at = |d: u32, h: u32, m: u32| chrono::NaiveDate::from_ymd_opt(2026, 12, d).unwrap().and_hms_opt(h, m, 0).unwrap();
        assert_eq!(day_start(at(7, 7, 59)), at(6, 8, 0));
        assert_eq!(day_start(at(7, 8, 0)), at(7, 8, 0));
        assert_eq!(day_start(at(7, 23, 30)), at(7, 8, 0));
    }
    use std::path::PathBuf;

    fn entry(size: u64, dims: Option<(u32, u32)>, rel_dir: &str) -> Entry {
        Entry {
            path: PathBuf::from("a.png"),
            rel_dir: rel_dir.to_string(),
            name: "a.png".to_string(),
            mtime: SystemTime::UNIX_EPOCH,
            created: None,
            size,
            dims,
            triangles: None,
            duration: None,
            no_preview: false,
            error: false,
            arrived_at: None,
        }
    }

    #[test]
    fn sizes_use_french_decimal_comma() {
        assert_eq!(format_size(0), "0 o");
        assert_eq!(format_size(1023), "1023 o");
        assert_eq!(format_size(1024), "1,0 Ko");
        assert_eq!(format_size(1536), "1,5 Ko");
        assert_eq!(format_size(5 * 1024 * 1024 + 512 * 1024), "5,5 Mo");
        assert_eq!(format_size(1024 * 1024 - 1), "1,0 Mo");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3,0 Go");
    }

    #[test]
    fn triangle_text() {
        assert_eq!(triangles_text(Some(12345)), "12\u{202F}345 triangles");
        assert_eq!(triangles_text(Some(1)), "1 triangle");
        assert_eq!(triangles_text(None), "? triangles");
    }

    #[test]
    fn blend_meta_has_no_dims() {
        let mut e = entry(2048, None, "");
        e.name = "a.blend".to_string();
        e.path = PathBuf::from("a.blend");
        assert_eq!(meta_text(&e), "2,0 Ko");
    }

    #[test]
    fn durations_read_as_a_clock() {
        let secs = |s: u64| MediaDuration::from_secs(s);
        assert_eq!(duration_text(MediaDuration::from_millis(900)), "0:00");
        assert_eq!(duration_text(secs(12)), "0:12");
        assert_eq!(duration_text(secs(107)), "1:47");
        assert_eq!(duration_text(secs(3599)), "59:59");
        assert_eq!(duration_text(secs(3723)), "1:02:03");
    }

    #[test]
    fn media_meta_has_the_length_and_a_sound_never_a_size_in_pixels() {
        let mut video = entry(2048, Some((1920, 1080)), "");
        video.path = PathBuf::from("a.mp4");
        assert_eq!(meta_text(&video), "1920 × 1080  ·  2,0 Ko");
        video.duration = Some(MediaDuration::from_secs(42));
        assert_eq!(meta_text(&video), "1920 × 1080 · 0:42  ·  2,0 Ko");

        let mut sound = entry(2048, Some((1024, 512)), "");
        sound.path = PathBuf::from("a.mp3");
        assert_eq!(meta_text(&sound), "2,0 Ko");
        sound.duration = Some(MediaDuration::from_secs(42));
        assert_eq!(meta_text(&sound), "0:42  ·  2,0 Ko");
        assert!(!dims_text(&sound).contains("1024"));
    }

    #[test]
    fn the_badge_gains_the_length_of_a_media_only() {
        let length = Some(MediaDuration::from_secs(42));
        assert_eq!(badge_text(Path::new("a.mp4"), length).as_deref(), Some("MP4 · 0:42"));
        assert_eq!(badge_text(Path::new("a.mp4"), None).as_deref(), Some("MP4"));
        assert_eq!(badge_text(Path::new("a.glb"), length).as_deref(), Some("GLB"));
        assert_eq!(badge_text(Path::new("a.png"), length), None);
    }

    #[test]
    fn model_meta_shows_triangles() {
        let mut e = entry(2048, Some((1024, 1024)), "");
        e.path = PathBuf::from("a.glb");
        e.triangles = Some(12);
        assert_eq!(meta_text(&e), "12 triangles  ·  2,0 Ko");
    }

    #[test]
    fn count_text_marks_the_filter() {
        assert_eq!(count_text(328, None), "328 images");
        assert_eq!(count_text(48, Some(17)), "17 / 48 images (filtre)");
    }

    #[test]
    fn counts_agree_in_number() {
        assert_eq!(images_text(1), "1 image");
        assert_eq!(images_text(12), "12 images");
        assert_eq!(selected_text(0), "0 sélectionnée");
        assert_eq!(selected_text(3), "3 sélectionnées");
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, mo, d).unwrap().and_hms_opt(h, mi, 0).unwrap()
    }

    #[test]
    fn dates_are_relative_when_recent() {
        let now = at(2026, 11, 20, 15, 0);
        assert_eq!(date_text(at(2026, 11, 20, 14, 32), now), "aujourd'hui 14:32");
        assert_eq!(date_text(at(2026, 11, 19, 9, 10), now), "hier 09:10");
        assert_eq!(date_text(at(2026, 11, 12, 14, 32), now), "12 nov. 2026 14:32");
    }

    #[test]
    fn dates_follow_calendar_days_not_24_hours() {
        let now = at(2026, 11, 20, 0, 1);
        assert_eq!(date_text(at(2026, 11, 19, 23, 59), now), "hier 23:59");
        assert_eq!(date_text(at(2026, 11, 20, 0, 1), now), "aujourd'hui 00:01");
        assert_eq!(date_text(at(2026, 11, 18, 23, 59), now), "18 nov. 2026 23:59");
    }

    #[test]
    fn older_dates_show_the_year_and_future_dates_are_absolute() {
        let now = at(2026, 1, 1, 10, 0);
        assert_eq!(date_text(at(2025, 12, 31, 8, 5), now), "hier 08:05");
        assert_eq!(date_text(at(2024, 8, 3, 8, 5), now), "3 août 2024 08:05");
        assert_eq!(date_text(at(2026, 1, 2, 8, 5), now), "2 janv. 2026 08:05");
        assert_eq!(date_text(at(2026, 3, 2, 8, 5), now), "2 mars 2026 08:05");
    }

    #[test]
    fn capitalized_handles_accents_and_empty() {
        assert_eq!(capitalized("aujourd'hui 14:32"), "Aujourd'hui 14:32");
        assert_eq!(capitalized("été"), "Été");
        assert_eq!(capitalized(""), "");
    }
}
