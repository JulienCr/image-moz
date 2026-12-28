use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, TryRecvError};
use eframe::egui::{
    self, Context, Frame, IconData, Id, Key, Margin, Modifiers, Pos2, Rect, ViewportBuilder,
    ViewportCommand, ViewportId, pos2, vec2,
};
use eframe::egui_wgpu::RenderState;
use image::RgbaImage;

use crate::config::{Config, FolderSettings, folder_key, MAX_SIZE, MIN_SIZE, WindowBounds};
use crate::formats::{self, DecodeError};
use crate::geometry::{self, BarGeometry, Fitted, PxRect};
use crate::instance::Primary;
use crate::layout::{Dir, LayoutKind};
use crate::library::{Entry, Filter};
use crate::model::gpu::ModelRenderer;
use crate::model::offscreen::build_renderer;
use crate::platform::{self, DragEnd};
use crate::preview::{self, PreviewState};
use crate::scratchpads::{self, CACHE_FILE, ScanRequest};
use crate::shortcuts::{self, fresh_press};
use crate::tab::{FolderIssue, OpenTarget, SCRATCHPADS_ROOT, Tab, WindowState, absolute, wake};
use crate::ui::gallery::{self, Thumbs};
use crate::ui::empty;
use crate::ui::media_bar;
use crate::ui::preview_view;
use crate::ui::scratchpads as scratchpads_ui;
use crate::ui::status::{self, StatusInfo};
use crate::ui::tabbar::{self, DragView};
use crate::ui::theme::{self, ThemeChoice};
use crate::ui::toolbar;
use crate::viewer::Viewer;
use crate::windows::{Change, Placement, ROOT, Step, WindowId, WindowPlan, Windows, session_plan};

const SAVE_INTERVAL: Duration = Duration::from_secs(1);
const SIZE_STEP: f32 = 16.0;
/// How long after a drag out its own files, dropped back on us, are ignored.
const OWN_DROP_FOR: Duration = Duration::from_secs(1);
const TOAST_DURATION: Duration = Duration::from_secs(2);
const APP_NAME: &str = "Image Moz";
const DEFAULT_SIZE: (f32, f32) = (1200.0, 800.0);
const MIN_SIZE_PTS: [f32; 2] = [480.0, 320.0];
/// After a restore, the stored active window is raised once all windows exist, and focus changes
/// the OS makes while they open are not taken for the user's choice, until this much time has passed.
const RESTORE_RAISE_AT: Duration = Duration::from_millis(400);
const RESTORE_FOCUS_FOR: Duration = Duration::from_millis(1000);
const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

struct PendingCopy {
    window: WindowId,
    files: Vec<PathBuf>,
    decoded: Receiver<Result<RgbaImage, DecodeError>>,
}

struct Toast {
    window: WindowId,
    text: String,
    at: Instant,
}

/// Where a released tab would land: a window and the slot among its tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DropTarget {
    window: WindowId,
    index: usize,
}

/// A tab being dragged. The window that started it keeps the mouse capture, so the
/// release is read from the global button state rather than from egui.
struct TabDrag {
    tab_id: u64,
    label: String,
    cursor_px: Pos2,
    target: Option<DropTarget>,
}

#[derive(Debug, PartialEq)]
enum KeyAction {
    Move(Dir, bool),
    CopyFiles,
    CopyPaths,
    Pin,
    Open,
    OpenWindow,
}

#[derive(Debug, PartialEq)]
enum PreviewAction {
    Close,
    Step(isize),
    Refit,
    ToggleUp,
    TogglePlay,
    /// Seconds to move by, negative to go back.
    Seek(i64),
    ToggleMute,
    CopyFiles,
    CopyPaths,
    Detach,
}

/// How far `Maj` + `←` / `→` move a video or sound.
const SEEK_SECONDS: i64 = 5;

#[derive(Debug, PartialEq, Eq)]
enum TabShortcut {
    New,
    Scratchpads,
    CloseActive,
    Cycle(isize),
}

/// What a key press asks of a preview, in a window or detached.
///
/// `media` is true while a video or sound is playing: it takes `Espace`, `Maj` + arrows and `M`.
fn preview_action(i: &mut egui::InputState, media: bool, detachable: bool) -> Option<PreviewAction> {
    if detachable && shortcuts::take_detach(i) {
        return Some(PreviewAction::Detach);
    }
    let m = i.modifiers;
    if m.command {
        // egui-winit turns Ctrl+C into Event::Copy and emits no key event for it.
        let copy = i.events.iter().any(|e| matches!(e, egui::Event::Copy));
        if m.shift || !copy {
            return None;
        }
        return Some(if m.alt { PreviewAction::CopyPaths } else { PreviewAction::CopyFiles });
    }
    if media && m.shift && !m.alt {
        return if i.consume_key(Modifiers::SHIFT, Key::ArrowLeft) {
            Some(PreviewAction::Seek(-SEEK_SECONDS))
        } else if i.consume_key(Modifiers::SHIFT, Key::ArrowRight) {
            Some(PreviewAction::Seek(SEEK_SECONDS))
        } else {
            None
        };
    }
    if m.any() {
        return None;
    }
    let none = Modifiers::NONE;
    let fresh_space = fresh_press(i, Key::Space);
    let space = i.consume_key(none, Key::Space) && fresh_space;
    if i.consume_key(none, Key::Escape) || (space && !media) {
        Some(PreviewAction::Close)
    } else if space {
        Some(PreviewAction::TogglePlay)
    } else if i.consume_key(none, Key::ArrowLeft) {
        Some(PreviewAction::Step(-1))
    } else if i.consume_key(none, Key::ArrowRight) {
        Some(PreviewAction::Step(1))
    } else if i.key_pressed(Key::Num0) {
        Some(PreviewAction::Refit)
    } else if i.key_pressed(Key::U) && fresh_press(i, Key::U) {
        Some(PreviewAction::ToggleUp)
    } else if media && i.key_pressed(Key::M) && fresh_press(i, Key::M) {
        Some(PreviewAction::ToggleMute)
    } else {
        None
    }
}

/// The gallery's action for this frame's keys, none while a text field has them.
fn gallery_keys(ctx: &Context) -> Option<KeyAction> {
    if ctx.egui_wants_keyboard_input() {
        return None;
    }
    ctx.input_mut(|i| {
        if shortcuts::take_detach(i) {
            return Some(KeyAction::OpenWindow);
        }
        let m = i.modifiers;
        if m.command {
            // egui-winit turns Ctrl+C into Event::Copy and emits no key event for it.
            let copy = i.events.iter().any(|e| matches!(e, egui::Event::Copy));
            if m.shift || !copy {
                return None;
            }
            return Some(if m.alt { KeyAction::CopyPaths } else { KeyAction::CopyFiles });
        }
        // `Ctrl` alone is not the command key on a Mac.
        if m.alt || m.ctrl {
            return None;
        }
        for (key, dir) in [
            (Key::ArrowLeft, Dir::Left),
            (Key::ArrowRight, Dir::Right),
            (Key::ArrowUp, Dir::Up),
            (Key::ArrowDown, Dir::Down),
        ] {
            if i.key_pressed(key) {
                i.consume_key(m, key);
                return Some(KeyAction::Move(dir, m.shift));
            }
        }
        let fresh_space = fresh_press(i, Key::Space);
        if !m.shift && i.consume_key(m, Key::Space) && fresh_space {
            return Some(KeyAction::Open);
        }
        (!m.shift && i.key_pressed(Key::P)).then_some(KeyAction::Pin)
    })
}

/// Like [`gallery_keys`], for the preview in a window.
fn preview_keys(ctx: &Context, media: bool) -> Option<PreviewAction> {
    if ctx.egui_wants_keyboard_input() {
        return None;
    }
    ctx.input_mut(|i| preview_action(i, media, true))
}

/// The actions that only touch what is previewed.
fn apply_to_preview(preview: &mut PreviewState, action: PreviewAction) {
    match action {
        PreviewAction::Refit => match &mut preview.model {
            Some(model) => model.reset(),
            None => preview.fitted = true,
        },
        PreviewAction::ToggleUp => {
            if let Some(model) = &mut preview.model {
                model.toggle_up();
            }
        }
        PreviewAction::TogglePlay => preview.toggle_play(),
        PreviewAction::Seek(seconds) => preview.seek_by(seconds),
        _ => {}
    }
}

fn tab_shortcut(i: &mut egui::InputState) -> Option<TabShortcut> {
    let cmd = Modifiers::COMMAND;
    let (fresh_t, fresh_w, fresh_s) = (fresh_press(i, Key::T), fresh_press(i, Key::W), fresh_press(i, Key::S));
    let switch = shortcuts::TAB_SWITCH;
    // consume_key ignores an extra Shift, so the Shift variant has to be tried first.
    if i.consume_key(switch | Modifiers::SHIFT, Key::Tab) {
        Some(TabShortcut::Cycle(-1))
    } else if i.consume_key(switch, Key::Tab) {
        Some(TabShortcut::Cycle(1))
    } else if i.consume_key(cmd | Modifiers::SHIFT, Key::S) && fresh_s {
        Some(TabShortcut::Scratchpads)
    } else if i.consume_key(cmd, Key::T) && fresh_t {
        Some(TabShortcut::New)
    } else if i.consume_key(cmd, Key::W) && fresh_w {
        Some(TabShortcut::CloseActive)
    } else {
        None
    }
}

/// Trackpad travel, in points, that resizes the thumbnails by one step.
const POINTS_PER_ZOOM_STEP: f32 = 40.0;

/// Thumbnail size steps asked by this frame's `Cmd` or `Ctrl` wheel events; `rest` keeps a part step.
fn zoom_steps(events: &[egui::Event], rest: &mut f32) -> i32 {
    let mut steps = 0;
    // Raw events, not zoom_delta(): egui smooths the wheel over several frames.
    for event in events {
        if let egui::Event::MouseWheel { unit, delta, modifiers, .. } = event
            && modifiers.command
            && delta.y != 0.0
        {
            if *unit == egui::MouseWheelUnit::Point {
                let travel = delta.y / POINTS_PER_ZOOM_STEP;
                // A small move back must not first undo the part step left the other way.
                if travel.abs() < 1.0 && travel * *rest < 0.0 {
                    *rest = 0.0;
                }
                *rest += travel;
                steps += rest.trunc() as i32;
                *rest -= rest.trunc();
            } else {
                steps += delta.y.signum() as i32;
            }
        }
    }
    steps
}

/// What a pass does with a secondary window.
#[derive(Debug, PartialEq)]
enum Secondary {
    Show,
    /// It has to be created and cannot be: bring the root back and ask for another pass.
    RestoreRoot,
    /// Still cannot: leave it for a later pass.
    Wait,
}

/// eframe paints a minimized or hidden root without an event loop, and panics if that pass creates a window.
fn secondary_step(exists: bool, root_blocks: bool, restore_asked: bool) -> Secondary {
    match (exists || !root_blocks, restore_asked) {
        (true, _) => Secondary::Show,
        (false, false) => Secondary::RestoreRoot,
        (false, true) => Secondary::Wait,
    }
}

pub struct ImageMozApp {
    config: Config,
    config_path: PathBuf,
    config_dirty: bool,
    last_save: Option<Instant>,
    thumbs: Thumbs,
    windows: Windows,
    /// The window whose UI is being built; every per-window method acts on it.
    cur: WindowId,
    drag: Option<TabDrag>,
    /// Files to drag out of a window once its frame is built.
    drag_out: Option<(WindowId, Vec<PathBuf>)>,
    /// What was dragged out last, and when that drag ends.
    dragged_out: Option<(Vec<PathBuf>, DragEnd)>,
    icon: Option<Arc<IconData>>,
    /// Desktop units per point a new window starts with, used to turn stored bounds into points.
    scale: f32,
    /// Desktop units per point of the root window, for placing it after another window replaced it.
    root_scale: f32,
    /// Windows asked to close, possibly by a `logic` pass; emptied by `end_frame`.
    closing: Vec<WindowId>,
    open_requested: bool,
    toast: Option<Toast>,
    /// Theme last sent to each window's native title bar.
    native_theme: HashMap<WindowId, ThemeChoice>,
    /// Whether each window had the focus last frame, to spot a regained focus.
    had_focus: HashMap<WindowId, bool>,
    focus_regained: HashSet<WindowId>,
    pending_copy: Option<PendingCopy>,
    instance: Option<Primary>,
    published_target: isize,
    /// The window of the root viewport, which outlives the content it shows; macOS only.
    root_window: Option<isize>,
    /// The root was asked back to open a window, and has not returned yet.
    root_restore_asked: bool,
    /// Trackpad travel not yet worth a thumbnail size step.
    zoom_rest: f32,
    /// Window to bring forward after a restore, while the OS hands the focus to the last one created.
    restore_focus: Option<(WindowId, Instant)>,
    restore_raised: bool,
    /// eframe's wgpu state and the model pipeline built on its device; models cannot be drawn without both.
    render_state: Option<RenderState>,
    model_renderer: Option<ModelRenderer>,
}

/// Everything decided before the first window exists: the session to restore and the root's placement.
pub struct Startup {
    config: Config,
    plans: Vec<WindowPlan>,
    active_window: usize,
    icon: Option<Arc<IconData>>,
    monitors: Vec<PxRect>,
    scale: f32,
    /// Where the root was asked to open, when its stored position is still on a monitor.
    root_placement: Option<WindowBounds>,
}

fn load_icon() -> Option<Arc<IconData>> {
    // Empty, not `None`: eframe would then set the egui logo.
    if !platform::SETS_WINDOW_ICON {
        return Some(Arc::new(IconData::default()));
    }
    match eframe::icon_data::from_png_bytes(ICON_PNG) {
        Ok(icon) => Some(Arc::new(icon)),
        Err(e) => {
            log::warn!("cannot decode the window icon: {e}");
            None
        }
    }
}

/// `geometry::fit_to_monitors` with the frame of this platform's windows.
fn fit(saved: WindowBounds, work: &[PxRect], scale: f32) -> Fitted {
    geometry::fit_to_monitors(saved, work, scale, platform::window_frame())
}

/// Builder for a window; `fitted` is `None` for the default size and a system-chosen position.
fn window_builder(title: String, fitted: Option<Fitted>, scale: f32, icon: Option<Arc<IconData>>) -> ViewportBuilder {
    let (width, height) = fitted.map_or(DEFAULT_SIZE, |f| (f.size.0 as f32 / scale, f.size.1 as f32 / scale));
    let mut builder = ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([width, height])
        .with_min_inner_size(MIN_SIZE_PTS);
    if let Some((x, y)) = fitted.and_then(|f| f.position) {
        builder = builder.with_position([x as f32 / scale, y as f32 / scale]);
    }
    if let Some(icon) = icon {
        builder = builder.with_icon(icon);
    }
    builder
}

impl Startup {
    pub fn from_config(config: Config) -> Self {
        let (plans, active_window) = session_plan(&config.session, |p| can_restore(&config, p));
        let (monitors, scale) = (platform::monitor_work_areas(), platform::system_scale());
        let root_fit = plans.first().and_then(|p| p.bounds).map(|b| fit(b, &monitors, scale));
        let root_placement = root_fit.and_then(|f| {
            let (x, y) = f.position?;
            Some(WindowBounds { x, y, width: f.size.0, height: f.size.1 })
        });
        Self { config, plans, active_window, icon: load_icon(), monitors, scale, root_placement }
    }

    /// The root viewport, placed where the first stored window was when it is still on a monitor.
    pub fn root_viewport(&self) -> ViewportBuilder {
        let stored = self.plans.first().and_then(|p| p.bounds);
        let fitted = stored.map(|b| fit(b, &self.monitors, self.scale));
        window_builder(APP_NAME.to_string(), fitted, self.scale, self.icon.clone())
    }
}

/// Ordinary folders come back when they exist; the Scratchpads tab always does, and folders
/// opened from it also need their (possibly WSL) location to be reachable without waking it.
fn can_restore(config: &Config, path: &Path) -> bool {
    if path == Path::new(SCRATCHPADS_ROOT) {
        return true;
    }
    if config.scratchpad_tabs.contains_key(&folder_key(path)) { scratchpads::restorable_now(path) } else { path.is_dir() }
}

fn viewport_id(window: WindowId) -> ViewportId {
    if window == ROOT { ViewportId::ROOT } else { ViewportId::from_hash_of(("image-moz-window", window)) }
}

fn px_rect(rect: Rect, scale: f32) -> PxRect {
    let px = |v: f32| (v * scale).round() as i32;
    PxRect { left: px(rect.min.x), top: px(rect.min.y), right: px(rect.max.x), bottom: px(rect.max.y) }
}

/// The folder's own name (also for UNC and WSL paths), then the app name.
fn window_title(root: Option<&Path>) -> String {
    match root {
        Some(root) => {
            let name = root.file_name().map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned());
            format!("{name} — {APP_NAME}")
        }
        None => APP_NAME.to_string(),
    }
}

/// What names the window: the active folder, or the label of a scratchpad tab.
fn window_title_of(state: &WindowState) -> String {
    match state.active_tab() {
        Some(tab) if tab.scratchpads.is_some() || tab.scratchpad_name.is_some() => format!("{} — {APP_NAME}", tab.label()),
        tab => window_title(tab.map(|t| t.root.as_path())),
    }
}

impl ImageMozApp {
    pub fn new(cc: &eframe::CreationContext, startup: Startup, cli: Option<OpenTarget>, instance: Option<Primary>) -> Self {
        // Ctrl+= / Ctrl+- resize the thumbnails here, not the whole UI.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        if let Some(instance) = &instance {
            instance.set_wake(wake(&cc.egui_ctx));
        }
        let Startup { config, plans, active_window, icon, monitors, scale, root_placement } = startup;
        let ctx = &cc.egui_ctx;
        theme::install_fonts(ctx);
        theme::apply(ctx, config.theme);
        let mut windows = Windows::default();
        let mut ids = Vec::new();
        for (i, plan) in plans.iter().enumerate() {
            let mut state = WindowState::default();
            for folder in &plan.folders {
                if folder == Path::new(SCRATCHPADS_ROOT) {
                    state.open_scratchpads();
                    continue;
                }
                let index = state.open_folder(ctx, &config, folder.clone());
                state.tabs[index].scratchpad_name = config.scratchpad_tabs.get(&folder_key(folder)).cloned();
            }
            state.activate(plan.active);
            let id = if i == 0 {
                *windows.state_mut(ROOT) = state;
                if let Some(window) = windows.get_mut(ROOT) {
                    window.placement = root_placement.map(Placement::new);
                }
                ROOT
            } else {
                let fitted = plan.bounds.map(|b| fit(b, &monitors, scale));
                windows.add(state, fitted)
            };
            if let Some(window) = windows.get_mut(id) {
                window.bounds = plan.bounds;
            }
            ids.push(id);
        }
        let restore_focus = ids.get(active_window).copied().filter(|_| ids.len() > 1);
        if let Some(id) = restore_focus {
            windows.touch(id);
        }
        let render_state = cc.wgpu_render_state.clone();
        let model_renderer = render_state.as_ref().and_then(|rs| match build_renderer(&rs.device) {
            Ok(renderer) => Some(renderer),
            Err(e) => {
                log::error!("3D preview unavailable: {e}");
                None
            }
        });
        let config_path = Config::default_path();
        let mut app = Self {
            config,
            config_path,
            config_dirty: false,
            last_save: None,
            thumbs: Thumbs::new(ctx),
            windows,
            cur: ROOT,
            drag: None,
            drag_out: None,
            dragged_out: None,
            icon,
            scale,
            root_scale: scale,
            closing: Vec::new(),
            open_requested: false,
            toast: None,
            native_theme: HashMap::new(),
            had_focus: HashMap::new(),
            focus_regained: HashSet::new(),
            pending_copy: None,
            instance,
            published_target: 0,
            root_window: platform::root_window(cc),
            root_restore_asked: false,
            restore_focus: restore_focus.map(|id| (id, Instant::now())),
            restore_raised: false,
            zoom_rest: 0.0,
            render_state,
            model_renderer,
        };
        if cli.is_some() {
            app.open_asked(ctx, cli);
        }
        app
    }

    fn touch_config(&mut self) {
        self.config_dirty = true;
    }

    fn save_config(&mut self) {
        self.config_dirty = false;
        self.last_save = Some(Instant::now());
        if let Err(e) = self.config.save(&self.config_path) {
            log::warn!("cannot save config {}: {e}", self.config_path.display());
        }
    }

    /// Saves at most once per `SAVE_INTERVAL`; the exit path saves unconditionally.
    fn flush_config(&mut self, ctx: &Context) {
        if !self.config_dirty {
            return;
        }
        let wait = self
            .last_save
            .map_or(Duration::ZERO, |t| SAVE_INTERVAL.saturating_sub(t.elapsed()));
        if wait.is_zero() {
            self.save_config();
        } else {
            ctx.request_repaint_after(wait);
        }
    }

    fn sync_session(&mut self) {
        let session = self.windows.session();
        if self.config.session != session {
            self.config.session = session;
            self.touch_config();
        }
        // With only viewers left the stored session is the parked one, whose tab names must survive too.
        if self.windows.grid_window().is_none() {
            return;
        }
        let names: BTreeMap<String, String> =
            self.windows.iter().flat_map(|w| w.state.scratchpad_tab_names()).collect();
        if self.config.scratchpad_tabs != names {
            self.config.scratchpad_tabs = names;
            self.touch_config();
        }
    }

    /// The tab window used last, created when only viewers are left.
    fn grid_destination(&mut self) -> WindowId {
        self.windows.grid_window().unwrap_or_else(|| self.windows.add(WindowState::default(), None))
    }

    /// Opens the folder in a new tab of `dest`, or shows the one that already has it in any window.
    /// Returns the window that now shows the folder.
    fn open_target(&mut self, ctx: &Context, target: OpenTarget, dest: WindowId) -> WindowId {
        let (window, index) = match self.windows.find_folder(&target.folder) {
            Some((window, index)) => {
                self.windows.state_mut(window).activate(index);
                (window, index)
            }
            None => (dest, self.windows.state_mut(dest).open_folder(ctx, &self.config, target.folder)),
        };
        if let Some(path) = target.select {
            self.windows.state_mut(window).tabs[index].select_when_listed(path);
        }
        if window != dest {
            self.raise(ctx, window);
        }
        ctx.request_repaint();
        window
    }

    fn open_path(&mut self, ctx: &Context, path: &Path) {
        if let Some(target) = OpenTarget::from_path(path) {
            self.open_target(ctx, target, self.cur);
        }
    }

    /// Shows the Scratchpads tab wherever it is open, or opens it in the current window; either way it rescans.
    fn open_scratchpads_tab(&mut self, ctx: &Context) {
        let window = match self.windows.find_folder(Path::new(SCRATCHPADS_ROOT)) {
            Some((window, index)) => {
                self.windows.state_mut(window).activate(index);
                window
            }
            None => {
                self.windows.state_mut(self.cur).open_scratchpads();
                self.cur
            }
        };
        if window != self.cur {
            self.raise(ctx, window);
        }
        self.scan_scratchpads(ctx, window);
        ctx.request_repaint();
    }

    /// Starts a scratchpad scan for the Scratchpads tab `window` shows.
    fn scan_scratchpads(&mut self, ctx: &Context, window: WindowId) {
        let request = ScanRequest {
            filter: self.config.scratchpads.sources,
            cache_path: self.config_path.with_file_name(CACHE_FILE),
            wake: wake(ctx),
        };
        if let Some(scanner) = self.windows.state_mut(window).active_tab_mut().and_then(|t| t.scratchpads.as_mut()) {
            scanner.request(request);
        }
    }

    /// Opens a scratchpad folder in a recursive folder tab, or shows the tab that already has it.
    fn open_scratchpad_folder(&mut self, ctx: &Context, folder: PathBuf, name: String) {
        if self.windows.find_folder(&folder).is_none() {
            let settings = FolderSettings { recursive: true, ..self.config.folder_settings(&folder) };
            if self.config.set_folder_settings(&folder, settings) {
                self.touch_config();
            }
        }
        let window = self.open_target(ctx, OpenTarget { folder: folder.clone(), select: None }, self.cur);
        let state = self.windows.state_mut(window);
        if let Some(index) = state.find(&folder) {
            state.tabs[index].scratchpad_name = Some(name);
        }
    }

    /// Retitles the tabs opened from a scratchpad after a scan, so renamed sessions follow.
    fn refresh_scratchpad_names(&mut self) {
        let mut names: HashMap<String, String> = HashMap::new();
        for tab in self.windows.iter_mut().flat_map(|w| w.state.tabs.iter_mut()) {
            if let Some(scanner) = tab.scratchpads.as_mut()
                && std::mem::take(&mut scanner.fresh)
            {
                names.extend(scanner.rows.iter().map(|r| (folder_key(&r.path), r.name())));
            }
        }
        if names.is_empty() {
            return;
        }
        for tab in self.windows.iter_mut().flat_map(|w| w.state.tabs.iter_mut()) {
            if let Some(name) = names.get(&folder_key(&tab.root)).filter(|_| tab.scratchpad_name.is_some()) {
                tab.scratchpad_name = Some(name.clone());
            }
        }
    }

    fn close_tab(&mut self, ctx: &Context, index: usize) {
        self.windows.state_mut(self.cur).close(index);
        ctx.request_repaint();
    }

    /// Brings a window to the front, restoring it when minimized.
    fn raise(&mut self, ctx: &Context, id: WindowId) {
        self.windows.touch(id);
        let Some(window) = self.windows.get(id) else { return };
        match window.hwnd {
            Some(hwnd) => platform::raise_window(hwnd),
            None => {
                let viewport = viewport_id(id);
                ctx.send_viewport_cmd_to(viewport, ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd_to(viewport, ViewportCommand::Focus);
            }
        }
    }

    /// Opens what a launch asks for in the tab window used last; a bare launch asks for nothing.
    /// Returns the window it concerns.
    fn open_asked(&mut self, ctx: &Context, target: Option<OpenTarget>) -> WindowId {
        let shown = match target {
            Some(target) => {
                let dest = self.grid_destination();
                self.open_target(ctx, target, dest)
            }
            None => self.windows.last_active(),
        };
        // A restore still about to bring its window forward must not cover this one.
        if let Some((want, _)) = &mut self.restore_focus {
            *want = shown;
        }
        shown
    }

    /// Opens what another launch forwarded in the window used last and brings it forward.
    fn handle_forwarded(&mut self, ctx: &Context) {
        let forwarded = self.instance.as_ref().map(Primary::try_iter).unwrap_or_default();
        for path in forwarded {
            log::debug!("forwarded from another launch: {path:?}");
            let shown = self.open_asked(ctx, path.as_deref().and_then(OpenTarget::from_path));
            self.raise(ctx, shown);
        }
    }

    /// Tells the pipe thread which window a forwarded launch should raise.
    fn publish_target(&mut self) {
        let last = self.windows.last_active();
        let hwnd = self.windows.get(last).and_then(|w| w.hwnd).unwrap_or(0);
        if hwnd != self.published_target {
            self.published_target = hwnd;
            if let Some(instance) = &self.instance {
                instance.set_target_window(hwnd);
            }
        }
    }

    /// Collects scan results and watcher events of every tab of every window, then thumbnail results.
    fn pump(&mut self, ctx: &Context) {
        for tab in self.windows.iter_mut().flat_map(|w| w.state.tabs.iter_mut()) {
            tab.set_ignored(ctx, &mut self.thumbs, &self.config.ignored_folders);
            tab.pump(ctx, &mut self.thumbs);
        }
        let mut owners: Vec<_> = self
            .windows
            .iter_mut()
            .flat_map(|w| w.state.tabs.iter_mut())
            .map(|t| (&mut t.library, &mut t.gallery))
            .collect();
        self.thumbs.poll(ctx, &mut owners);
        self.refresh_scratchpad_names();
    }

    /// Reads what the viewport reports about its window. Returns where the drawing area sits on screen,
    /// in desktop units, and those per point; `None` while minimized.
    fn observe_window(&mut self, ctx: &Context, id: WindowId) -> Option<(Pos2, f32)> {
        let info = ctx.input(|i| i.viewport().clone());
        let scale = platform::desktop_scale(ctx.pixels_per_point());
        if id == ROOT {
            self.root_scale = scale;
        }
        let focused = info.focused == Some(true);
        if focused && self.had_focus.insert(id, true) != Some(true) {
            self.focus_regained.insert(id);
        } else if !focused {
            self.had_focus.insert(id, false);
        }
        if info.focused == Some(true) {
            let held_by_restore = self.restore_focus.is_some_and(|(want, _)| want != id);
            if !held_by_restore {
                self.windows.touch(id);
            }
            if let Some(hwnd) = platform::foreground_own_window()
                && let Some(window) = self.windows.get_mut(id)
            {
                window.hwnd = Some(hwnd);
            }
        }
        if info.close_requested() && self.windows.len() > 1 {
            // Only the last window may close the app: a root closed while others live is handed over.
            if id == ROOT {
                ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::CancelClose);
            }
            self.closing.push(id);
        }
        let (Some(outer), Some(inner)) = (info.outer_rect, info.inner_rect) else { return None };
        if info.minimized == Some(true) {
            return None;
        }
        let outer_px = px_rect(outer, scale);
        let taken: Vec<isize> = self.windows.iter().filter(|w| w.id != id).filter_map(|w| w.hwnd).collect();
        let window = self.windows.get_mut(id)?;
        let actual = WindowBounds {
            x: outer_px.left,
            y: outer_px.top,
            width: (inner.width() * scale).round().max(1.0) as u32,
            height: (inner.height() * scale).round().max(1.0) as u32,
        };
        window.bounds = Some(actual);
        let step = window.placement.as_mut().map(|p| (p.step(geometry::bounds_match(p.target, actual, 2)), p.target));
        match step {
            Some((Step::Wait, _)) => ctx.request_repaint_after(Duration::from_millis(150)),
            Some((Step::Correct, target)) => {
                log::debug!("placing window {id}: actual {actual:?} wanted {target:?} at scale {scale}");
                let viewport = viewport_id(id);
                let position = pos2(target.x as f32 / scale, target.y as f32 / scale);
                let size = vec2(target.width as f32 / scale, target.height as f32 / scale);
                ctx.send_viewport_cmd_to(viewport, ViewportCommand::OuterPosition(position));
                ctx.send_viewport_cmd_to(viewport, ViewportCommand::InnerSize(size));
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            Some((Step::Done, _)) => window.placement = None,
            None => {}
        }
        if window.hwnd.is_none() {
            window.hwnd = platform::find_own_window(outer_px, &taken);
        }
        Some((pos2(inner.min.x * scale, inner.min.y * scale), scale))
    }

    fn drop_target(&self, cursor: Pos2) -> Option<DropTarget> {
        let bars: Vec<(WindowId, BarGeometry)> =
            self.windows.iter().filter_map(|w| Some((w.id, w.geometry.clone()?))).collect();
        let top = platform::top_level_window_at(cursor.x as i32, cursor.y as i32);
        // A bar covered by another window is not a target; a window with an unknown handle is given the benefit of the doubt.
        let allowed = |id: WindowId| {
            let hwnd = self.windows.get(id).and_then(|w| w.hwnd);
            top.is_none_or(|t| hwnd.is_none_or(|h| h == t))
        };
        let (window, index) = geometry::drop_target(&bars, cursor, allowed)?;
        Some(DropTarget { window, index })
    }

    /// Follows the cursor of a running tab drag and applies it when the button comes up.
    fn update_drag(&mut self, ctx: &Context) {
        let Some(mut drag) = self.drag.take() else { return };
        log::trace!("drag frame");
        if let Some((x, y)) = platform::cursor_pos() {
            drag.cursor_px = pos2(x as f32, y as f32);
        }
        drag.target = self.drop_target(drag.cursor_px);
        if platform::primary_button_down() {
            // Nothing else wakes the other windows while the pointer is held in this one.
            ctx.request_repaint();
            self.drag = Some(drag);
        } else {
            self.finish_drag(ctx, &drag);
        }
    }

    fn finish_drag(&mut self, ctx: &Context, drag: &TabDrag) {
        log::debug!("tab drag released: tab {} target {:?}", drag.tab_id, drag.target);
        let Some((source, _)) = self.windows.locate_tab(drag.tab_id) else { return };
        match drag.target {
            Some(target) if target.window == source => self.windows.reorder(drag.tab_id, target.index),
            Some(target) => {
                let changes = self.windows.move_tab(drag.tab_id, target.window, target.index);
                self.apply_changes(ctx, changes);
                if let Some((holder, _)) = self.windows.locate_tab(drag.tab_id) {
                    self.raise(ctx, holder);
                }
            }
            None => self.detach(drag, source),
        }
        ctx.request_repaint();
    }

    /// Opens the dragged tab in a new window under the cursor, as large as the window it left.
    fn detach(&mut self, drag: &TabDrag, source: WindowId) {
        let from = self.windows.get(source);
        let scale = from.and_then(|w| w.geometry.as_ref()).map_or(self.scale, |g| g.scale);
        let default = ((DEFAULT_SIZE.0 * scale) as u32, (DEFAULT_SIZE.1 * scale) as u32);
        let size = from.and_then(|w| w.bounds).map_or(default, |b| (b.width, b.height));
        let wanted = geometry::detach_bounds((drag.cursor_px.x as i32, drag.cursor_px.y as i32), size, scale);
        let fitted = fit(wanted, &platform::monitor_work_areas(), scale);
        self.windows.detach(drag.tab_id, fitted);
    }

    /// Mirrors structural changes on the native windows. Closed viewports simply stop being shown.
    fn apply_changes(&mut self, ctx: &Context, changes: Vec<Change>) {
        for change in changes {
            let Change::Promoted(bounds) = change else { continue };
            if let Some(b) = bounds {
                let scale = self.root_scale.max(0.5);
                let position = pos2(b.x as f32 / scale, b.y as f32 / scale);
                let size = vec2(b.width as f32 / scale, b.height as f32 / scale);
                ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::OuterPosition(position));
                ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::InnerSize(size));
            }
            self.raise(ctx, ROOT);
        }
    }

    fn run_drag_out(&mut self, ctx: &Context) {
        let Some((window, files)) = self.drag_out.take() else { return };
        let hwnd = self.windows.get(window).and_then(|w| w.hwnd).or_else(platform::foreground_own_window);
        let Some(hwnd) = hwnd.filter(|_| platform::primary_button_down()) else { return };
        match platform::drag_files(hwnd, &files) {
            Ok(end) => self.dragged_out = Some((files, end)),
            Err(e) => self.notify(ctx, window, format!("Glisser impossible : {e}")),
        }
        ctx.request_repaint();
    }

    fn begin_frame(&mut self, ctx: &Context) {
        for window in self.windows.iter_mut() {
            window.geometry = None;
        }
        self.pump(ctx);
        self.poll_copy(ctx);
        self.expire_toast(ctx);
    }

    fn end_frame(&mut self, ctx: &Context) {
        self.update_drag(ctx);
        self.run_drag_out(ctx);
        let mut changes = Vec::new();
        for id in std::mem::take(&mut self.closing) {
            changes.extend(self.windows.close_window(id).unwrap_or_default());
        }
        changes.extend(self.windows.settle());
        self.apply_changes(ctx, changes);
        for window in self.windows.iter_mut() {
            window.state.tabs.iter_mut().for_each(Tab::pause_when_hidden);
        }
        let visible: HashSet<u64> =
            self.windows.iter().filter_map(|w| w.state.active_tab()).map(|t| t.gallery.id()).collect();
        self.thumbs.retain_galleries(|id| visible.contains(&id));
        self.keep_restored_focus(ctx);
        self.publish_target();
        self.sync_session();
        self.flush_config(ctx);
    }

    fn keep_restored_focus(&mut self, ctx: &Context) {
        let Some((want, since)) = self.restore_focus else { return };
        if since.elapsed() > RESTORE_FOCUS_FOR || self.windows.get(want).is_none() {
            self.restore_focus = None;
            return;
        }
        if !self.restore_raised && since.elapsed() >= RESTORE_RAISE_AT {
            self.restore_raised = true;
            self.raise(ctx, want);
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn expire_toast(&mut self, ctx: &Context) {
        let Some(toast) = &self.toast else { return };
        let age = toast.at.elapsed();
        if age >= TOAST_DURATION && self.pending_copy.is_none() {
            self.toast = None;
        } else {
            ctx.request_repaint_after(TOAST_DURATION.saturating_sub(age).max(Duration::from_millis(50)));
        }
    }

    fn handle_input(&mut self, ctx: &Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        for path in dropped {
            if is_own_drop(self.dragged_out.as_ref(), &path) {
                continue;
            }
            self.open_path(ctx, &path);
        }

        if ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::L)) {
            self.cycle_theme(ctx);
        }

        match ctx.input_mut(tab_shortcut) {
            Some(TabShortcut::New) => self.open_requested = true,
            Some(TabShortcut::Scratchpads) => self.open_scratchpads_tab(ctx),
            Some(TabShortcut::CloseActive) => self.close_tab(ctx, self.windows.state(self.cur).active),
            Some(TabShortcut::Cycle(delta)) => {
                // Without `Cmd`, egui reads `Ctrl+Maj+Tab` as `Maj+Tab` and moves its focus too.
                ctx.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
                self.windows.state_mut(self.cur).cycle(delta);
                ctx.request_repaint();
            }
            None => {}
        }

        let typing = ctx.egui_wants_keyboard_input();
        let browsing = self.windows.state(self.cur).active_tab().is_some_and(|t| t.preview.is_none());
        let (layout, rescan, zoom) = ctx.input(|i| {
            let plain = !i.modifiers.any();
            let layout = if typing || !plain || !browsing {
                None
            } else if i.key_pressed(Key::Num1) {
                Some(LayoutKind::Grid)
            } else if i.key_pressed(Key::Num2) {
                Some(LayoutKind::Justified)
            } else if i.key_pressed(Key::Num3) {
                Some(LayoutKind::Bento)
            } else {
                None
            };
            let mut zoom = 0;
            if browsing && i.modifiers.command {
                if i.key_pressed(Key::Equals) || i.key_pressed(Key::Plus) {
                    zoom += 1;
                }
                if i.key_pressed(Key::Minus) {
                    zoom -= 1;
                }
            }
            if browsing {
                zoom += zoom_steps(&i.events, &mut self.zoom_rest);
            }
            (layout, shortcuts::rescan_pressed(i), zoom)
        });
        if let Some(kind) = layout
            && kind != self.config.layout
        {
            self.config.layout = kind;
            self.touch_config();
        }
        if zoom != 0 {
            let size = (self.config.target_size + zoom as f32 * SIZE_STEP).clamp(MIN_SIZE, MAX_SIZE);
            if size != self.config.target_size {
                self.config.target_size = size;
                self.touch_config();
            }
        }
        if rescan && let Some(tab) = self.windows.state_mut(self.cur).active_tab_mut() {
            if let Some(preview) = &mut tab.preview {
                preview.retry_unavailable(ctx);
            }
            if tab.scratchpads.is_some() {
                self.scan_scratchpads(ctx, self.cur);
            } else {
                tab.refresh(&mut self.thumbs);
            }
        }
        self.handle_gallery_keys(ctx);
    }

    fn handle_gallery_keys(&mut self, ctx: &Context) {
        let Some(tab) = self.windows.state(self.cur).active_tab() else { return };
        if tab.preview.is_some() {
            self.handle_preview_keys(ctx);
            return;
        }
        if tab.library.is_empty() || tab.gallery.order().is_empty() {
            return;
        }
        match gallery_keys(ctx) {
            Some(KeyAction::Move(dir, extend)) => {
                if let Some(tab) = self.windows.state_mut(self.cur).active_tab_mut() {
                    tab.move_focus(dir, extend);
                }
            }
            Some(KeyAction::CopyFiles) => self.copy_files(ctx),
            Some(KeyAction::CopyPaths) => self.copy_paths(ctx),
            Some(KeyAction::Pin) => self.toggle_focus_pin(),
            Some(KeyAction::OpenWindow) => self.open_viewer(ctx),
            Some(KeyAction::Open) => {
                if let Some(tab) = self.windows.state_mut(self.cur).active_tab_mut() {
                    tab.open_preview(ctx);
                }
            }
            None => {}
        }
    }

    fn handle_preview_keys(&mut self, ctx: &Context) {
        let media = self
            .windows
            .state(self.cur)
            .active_tab()
            .and_then(|t| t.preview.as_ref())
            .is_some_and(PreviewState::has_player);
        match preview_keys(ctx, media) {
            Some(PreviewAction::CopyFiles) => self.copy_files(ctx),
            Some(PreviewAction::CopyPaths) => self.copy_paths(ctx),
            Some(PreviewAction::Detach) => self.open_viewer(ctx),
            Some(PreviewAction::ToggleMute) => self.toggle_mute(),
            Some(action) => {
                let Some(tab) = self.windows.state_mut(self.cur).active_tab_mut() else { return };
                match action {
                    PreviewAction::Close => tab.preview = None,
                    PreviewAction::Step(delta) => tab.step_preview(ctx, delta),
                    action => {
                        if let Some(preview) = &mut tab.preview {
                            apply_to_preview(preview, action);
                        }
                    }
                }
            }
            None => {}
        }
    }

    /// Opens the focused or previewed file of the current tab in a window of its own.
    fn open_viewer(&mut self, ctx: &Context) {
        let Some(tab) = self.windows.state_mut(self.cur).active_tab_mut() else { return };
        let Some(index) = tab.preview.as_ref().map(|p| p.index).or_else(|| tab.focus_id()) else { return };
        let Some((files, index)) = tab.viewer_files(index) else { return };
        // Dropped before the viewer opens, so that the file is never played twice.
        let previous = tab.preview.take();
        let Some(viewer) = Viewer::open(ctx, files, index) else {
            tab.preview = previous;
            return;
        };
        drop(previous);
        let fitted = self.viewer_placement();
        self.windows.add_viewer(viewer, fitted);
        ctx.request_repaint();
    }

    /// The stored place of the viewer, cascaded off the viewers already there; `None` the first time.
    fn viewer_placement(&self) -> Option<Fitted> {
        let taken: Vec<WindowBounds> =
            self.windows.iter().filter(|w| w.viewer.is_some()).filter_map(|w| w.bounds).collect();
        let wanted = geometry::cascade(self.config.viewer_bounds?, &taken, self.scale);
        Some(fit(wanted, &platform::monitor_work_areas(), self.scale))
    }

    /// Closes the current window; the last one takes the app with it.
    fn close_current(&mut self, ctx: &Context) {
        if self.windows.len() > 1 {
            self.closing.push(self.cur);
            ctx.request_repaint();
        } else {
            ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Close);
        }
    }

    fn handle_viewer_keys(&mut self, ctx: &Context) {
        let media = self
            .windows
            .get(self.cur)
            .and_then(|w| w.viewer.as_ref())
            .is_some_and(|v| v.preview.has_player());
        let Some(action) = ctx.input_mut(|i| preview_action(i, media, false)) else { return };
        match action {
            PreviewAction::CopyFiles => self.copy_files(ctx),
            PreviewAction::CopyPaths => self.copy_paths(ctx),
            PreviewAction::Close => self.close_current(ctx),
            PreviewAction::ToggleMute => self.toggle_mute(),
            PreviewAction::Step(delta) => {
                if let Some(viewer) = self.windows.get_mut(self.cur).and_then(|w| w.viewer.as_mut()) {
                    viewer.step(ctx, delta);
                }
            }
            action => {
                if let Some(viewer) = self.windows.get_mut(self.cur).and_then(|w| w.viewer.as_mut()) {
                    apply_to_preview(&mut viewer.preview, action);
                }
            }
        }
    }

    fn remember_volume(&mut self, volume: crate::media::Volume) {
        if self.config.set_playback_volume(volume) {
            self.touch_config();
        }
    }

    fn toggle_mute(&mut self) {
        self.remember_volume(media_bar::toggle_mute(self.config.playback_volume()));
    }

    /// The whole UI of a viewer window: the preview, and a status line only while it has a message.
    fn show_viewer(&mut self, ui: &mut egui::Ui, id: WindowId) {
        let ctx = ui.ctx().clone();
        self.handle_viewer_keys(&ctx);
        self.remember_viewer_bounds(&ctx, id);
        if let Some(toast) = self.toast.as_ref().filter(|t| t.window == id) {
            let info = StatusInfo {
                entry: None,
                recursive: false,
                total: 0,
                matching: None,
                selected: 0,
                loading: false,
                live: false,
                message: Some(toast.text.as_str()),
            };
            egui::Panel::bottom(Id::new(("status", id)))
                .frame(status::frame(&ctx))
                .exact_size(status::HEIGHT)
                .show(ui, |ui| status::show(ui, &info));
        }
        let gpu = self.render_state.as_ref().zip(self.model_renderer.as_ref());
        let volume = self.config.playback_volume();
        let Some(window) = self.windows.get_mut(id) else { return };
        let Some(viewer) = window.viewer.as_mut() else { return };
        viewer.refresh(&ctx);
        let title = format!("{} — {APP_NAME}", viewer.name());
        if id == ROOT && window.title != title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
        }
        window.title = title;
        let info = viewer_info(viewer);
        let frame = Frame::NONE.fill(theme::palette(&ctx).preview_bg);
        let nav = egui::CentralPanel::default()
            .frame(frame)
            .show(ui, |ui| {
                viewer.preview.set_volume(volume);
                viewer.preview.poll(&ctx);
                preview_view::show(ui, &mut viewer.preview, None, gpu, &info)
            })
            .inner;
        match nav {
            Some(preview_view::Nav::Close) => self.close_current(&ctx),
            Some(preview_view::Nav::Step(delta)) => viewer.step(&ctx, delta),
            Some(preview_view::Nav::DragFile) => self.drag_out = Some((id, vec![absolute(&viewer.preview.path)])),
            Some(preview_view::Nav::Volume(volume)) => self.remember_volume(volume),
            None => {}
        }
    }

    fn remember_viewer_bounds(&mut self, ctx: &Context, id: WindowId) {
        if ctx.input(|i| i.viewport().focused) != Some(true) {
            return;
        }
        let Some(window) = self.windows.get(id).filter(|w| w.placement.is_none()) else { return };
        if window.bounds.is_some() && window.bounds != self.config.viewer_bounds {
            self.config.viewer_bounds = window.bounds;
            self.touch_config();
        }
    }

    fn toggle_focus_pin(&mut self) {
        let Some(tab) = self.windows.state(self.cur).active_tab() else { return };
        let Some(path) = tab.focus_id().map(|i| tab.gallery.order()[i].clone()) else { return };
        if tab.library.get(&path).is_some() && path.exists() {
            self.config.toggle_pin(&tab.root, &path);
            self.touch_config();
        }
    }

    fn cycle_theme(&mut self, ctx: &Context) {
        self.config.theme = self.config.theme.next();
        theme::apply(ctx, self.config.theme);
        self.touch_config();
        self.notify(ctx, self.cur, format!("Thème : {}", self.config.theme.label()));
    }

    fn notify(&mut self, ctx: &Context, window: WindowId, text: String) {
        self.toast = Some(Toast { window, text, at: Instant::now() });
        ctx.request_repaint_after(TOAST_DURATION);
    }

    fn copy_files(&mut self, ctx: &Context) {
        let viewer = self.windows.get(self.cur).and_then(|w| w.viewer.as_ref());
        let tab = self.windows.state(self.cur).active_tab();
        let files = match viewer {
            Some(viewer) => vec![absolute(&viewer.preview.path)],
            None => tab.map(Tab::selected_paths).unwrap_or_default(),
        };
        if files.is_empty() {
            return;
        }
        let focus = tab.and_then(|tab| tab.listed(tab.focus_id()?).cloned());
        let preview = viewer.map(|v| &v.preview).or_else(|| tab?.preview.as_ref());
        match copy_bitmap(preview, focus) {
            CopyBitmap::Ready(bitmap) => self.finish_copy(ctx, self.cur, files, Some(bitmap)),
            CopyBitmap::None => self.finish_copy(ctx, self.cur, files, None),
            CopyBitmap::Decode(focus) => {
                let (tx, rx) = crossbeam_channel::bounded(1);
                let wake = wake(ctx);
                std::thread::spawn(move || {
                    let _ = tx.send(formats::decode(&focus).map(|d| d.image));
                    wake();
                });
                self.pending_copy = Some(PendingCopy { window: self.cur, files, decoded: rx });
                self.notify(ctx, self.cur, "Copie en cours…".to_string());
            }
        }
    }

    fn poll_copy(&mut self, ctx: &Context) {
        let Some(pending) = &self.pending_copy else { return };
        let result = match pending.decoded.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(DecodeError::Unsupported),
        };
        let Some(PendingCopy { window, files, .. }) = self.pending_copy.take() else { return };
        if let Err(e) = &result {
            log::warn!("cannot decode image for the clipboard: {e}");
        }
        self.finish_copy(ctx, window, files, result.ok());
    }

    fn finish_copy(&mut self, ctx: &Context, window: WindowId, files: Vec<PathBuf>, bitmap: Option<RgbaImage>) {
        let text = match platform::copy_files_and_bitmap(&files, bitmap.as_ref()) {
            Ok(()) => format!("Copié : {} fichier(s)", files.len()),
            Err(e) => format!("Copie impossible : {e}"),
        };
        self.notify(ctx, window, text);
    }

    fn copy_paths(&mut self, ctx: &Context) {
        let paths = match self.windows.get(self.cur).and_then(|w| w.viewer.as_ref()) {
            Some(viewer) => vec![absolute(&viewer.preview.path)],
            None => self.windows.state(self.cur).active_tab().map(Tab::selected_paths).unwrap_or_default(),
        };
        if paths.is_empty() {
            return;
        }
        let text = paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(platform::LINE_BREAK);
        let message = match platform::copy_text(&text) {
            Ok(()) => "Chemins copiés".to_string(),
            Err(e) => format!("Copie impossible : {e}"),
        };
        self.notify(ctx, self.cur, message);
    }

    fn pick_folder(&mut self, ctx: &Context) {
        let mut dialog = rfd::FileDialog::new();
        if let Some(tab) = self.windows.state(self.cur).active_tab().filter(|t| t.root.is_dir()) {
            dialog = dialog.set_directory(&tab.root);
        }
        if let Some(folder) = dialog.pick_folder() {
            self.open_target(ctx, OpenTarget { folder, select: None }, self.cur);
        }
    }

    /// Applies toolbar edits of the folder settings to the active tab and the config.
    fn apply_folder_settings(&mut self, ctx: &Context, settings: FolderSettings) {
        let Some(tab) = self.windows.state_mut(self.cur).active_tab_mut() else { return };
        if settings.recursive != tab.recursive {
            tab.reopen(ctx, &mut self.thumbs, settings);
        }
        if settings.flat != tab.flat {
            tab.flat = settings.flat;
            tab.gallery.scroll_to_top();
        }
        tab.sort = settings.sort;
        if self.config.set_folder_settings(&tab.root, settings) {
            self.config_dirty = true;
        }
    }

    fn scratchpads_central(&mut self, ui: &mut egui::Ui) {
        let Some(scanner) = self.windows.state(self.cur).active_tab().and_then(|t| t.scratchpads.as_ref()) else { return };
        let rows = scratchpads::visible(&scanner.rows, &self.config.scratchpads);
        let event = scratchpads_ui::list(ui, &rows, scanner);
        let ctx = ui.ctx().clone();
        match event {
            Some(scratchpads_ui::RowEvent::Open { path, name }) => self.open_scratchpad_folder(&ctx, path, name),
            Some(scratchpads_ui::RowEvent::CopyPath(path)) => {
                let message = match platform::copy_text(&path.display().to_string()) {
                    Ok(()) => "Chemin copié".to_string(),
                    Err(e) => format!("Copie impossible : {e}"),
                };
                self.notify(&ctx, self.cur, message);
            }
            Some(scratchpads_ui::RowEvent::Reveal(path)) => platform::reveal_in_file_manager(&path),
            None => {}
        }
    }

    fn central(&mut self, ui: &mut egui::Ui) {
        if self.windows.state(self.cur).active_tab().is_some_and(|t| t.scratchpads.is_some()) {
            self.scratchpads_central(ui);
            return;
        }
        let win = self.windows.state_mut(self.cur);
        let Some(tab) = win.tabs.get_mut(win.active) else {
            self.open_requested |= empty::show(ui);
            return;
        };
        if let Some(issue) = tab.folder_issue {
            let what = match issue {
                FolderIssue::Missing => "Dossier introuvable",
                FolderIssue::Unreadable => "Dossier inaccessible",
            };
            self.open_requested |= message(ui, &format!("{what} : {}", tab.root.display()), Some("Ouvrir"));
            return;
        }
        if tab.library.is_empty() {
            tab.selection.clear();
            tab.order_snapshot.1.clear();
            // Nothing to select yet, but acting here still gives up on a file asked for.
            tab.resolve_pending_select(ui.ctx());
            if tab.is_scanning() {
                message(ui, "Chargement…", None);
            } else if !tab.recursive || self.config.ignored_folders.is_empty() {
                message(ui, "Aucune image dans ce dossier", None);
            } else if message(ui, "Aucune image en dehors des dossiers ignorés", Some("Voir les dossiers ignorés")) {
                toolbar::open_ignored(ui.ctx());
                ui.ctx().request_repaint();
            }
            return;
        }
        let view = gallery::View {
            library: &tab.library,
            thumbs: &mut self.thumbs,
            config: &mut self.config,
            sort: tab.sort,
            recursive: tab.recursive,
            flat: tab.recursive && tab.flat,
            root: &tab.root,
            selection: &tab.selection,
            scroll_to: tab.scroll_to.take(),
        };
        let out = tab.gallery.show(ui, view);
        if out.hovered != tab.hovered {
            tab.hovered = out.hovered.clone();
            ui.ctx().request_repaint();
        }
        tab.remap_selection(ui.ctx());
        tab.resolve_pending_select(ui.ctx());
        apply_tile_events(tab, &out);
        if out.drag_started.is_some() {
            self.drag_out = Some((self.cur, tab.selected_paths()));
        }
        if out.config_changed {
            self.config_dirty = true;
        }
        if let Some(pattern) = out.ignore
            && self.config.add_ignored(&pattern)
        {
            self.config_dirty = true;
            ui.ctx().request_repaint();
        }
    }
}

/// Whether `path` comes from our own drag out, still running or just over.
fn is_own_drop(dragged: Option<&(Vec<PathBuf>, DragEnd)>, path: &Path) -> bool {
    dragged.is_some_and(|(files, end)| {
        end.ended_at().is_none_or(|at| at.elapsed() < OWN_DROP_FOR) && files.iter().any(|file| file == path)
    })
}

/// The bitmap that goes on the clipboard next to the files.
enum CopyBitmap {
    None,
    Ready(RgbaImage),
    /// Not available yet: decode this file.
    Decode(PathBuf),
}

/// Videos and sounds travel as files only: a pasted frame or waveform would replace the media itself.
fn copy_bitmap(preview: Option<&PreviewState>, focus: Option<PathBuf>) -> CopyBitmap {
    let Some(preview) = preview else {
        return match focus {
            Some(path) if !preview::is_media(&path) => CopyBitmap::Decode(path),
            _ => CopyBitmap::None,
        };
    };
    if preview::is_media(&preview.path) {
        return CopyBitmap::None;
    }
    let bitmap = match &preview.model {
        Some(model) => model.snapshot(),
        None => preview.decoded_for(&preview.path).map(|img| (*img).clone()),
    };
    bitmap.map_or_else(|| CopyBitmap::Decode(preview.path.clone()), CopyBitmap::Ready)
}

/// `entry` with the length the player reports, which is known before the thumbnail's.
fn with_player_length(entry: &Entry, preview: &PreviewState) -> Entry {
    let mut entry = entry.clone();
    entry.duration = preview.duration().or(entry.duration);
    entry
}

fn preview_info(tab: &Tab) -> Option<preview_view::Info> {
    let preview = tab.preview.as_ref()?;
    let entry = &with_player_length(tab.library.get(&preview.path)?, preview);
    Some(preview_view::Info {
        name: entry.name.clone(),
        meta: [status::dims_text(entry), status::format_size(entry.size)]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" · "),
        dates: status::dates_text(entry),
        rel_dir: entry.rel_dir.clone(),
        triangles: entry.triangles,
        position: (preview.index + 1, tab.gallery.order().len()),
        detached: false,
    })
}

fn viewer_info(viewer: &Viewer) -> preview_view::Info {
    let entry = viewer.entry.clone().map(|mut entry| {
        entry.dims = viewer.preview.display_size.map(|s| (s.x as u32, s.y as u32));
        entry.triangles = viewer.preview.model.as_ref().map(|m| m.triangle_count());
        entry.duration = viewer.preview.duration();
        entry
    });
    let entry = entry.as_ref();
    preview_view::Info {
        name: viewer.name(),
        meta: entry.map_or_else(String::new, |e| {
            let parts = [status::dims_text(e), status::format_size(e.size)];
            parts.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")
        }),
        dates: entry.map_or_else(String::new, status::dates_text),
        rel_dir: entry.map_or_else(String::new, |e| e.rel_dir.clone()),
        triangles: entry.and_then(|e| e.triangles),
        position: (viewer.preview.index + 1, viewer.len()),
        detached: true,
    }
}

fn apply_tile_events(tab: &mut Tab, out: &gallery::Output) {
    if let Some(c) = &out.clicked {
        if c.modifiers.command {
            tab.selection.ctrl_click(c.id);
        } else if c.modifiers.shift {
            tab.selection.shift_click(c.id);
        } else {
            tab.selection.click(c.id);
        }
    }
    if let Some(id) = out.drag_started
        && !tab.selection.contains(id)
    {
        tab.selection.click(id);
    }
    if let Some(id) = out.double_clicked {
        tab.selection.click(id);
        if let Some(path) = tab.listed(id) {
            platform::open_default(&absolute(path));
        }
    }
    if let Some(id) = out.right_clicked
        && !tab.selection.contains(id)
    {
        tab.selection.click(id);
    }
    if let Some(id) = out.reveal
        && let Some(path) = tab.listed(id)
    {
        platform::reveal_in_file_manager(&absolute(path));
    }
}

/// A centred line, with a button under it when `action` names one; true when it was pressed.
fn message(ui: &mut egui::Ui, text: &str, action: Option<&str>) -> bool {
    let mut pressed = false;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() / 3.0).max(0.0));
        ui.heading(text);
        if let Some(action) = action {
            ui.add_space(12.0);
            pressed = ui.button(action).clicked();
        }
    });
    pressed
}

impl ImageMozApp {
    fn sync_title(&mut self, ctx: &Context, id: WindowId) {
        let title = window_title_of(self.windows.state(id));
        let Some(window) = self.windows.get_mut(id) else { return };
        // Other windows get their title through their viewport builder.
        if id == ROOT && window.title != title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
        }
        window.title = title;
    }

    fn start_drag(&mut self, id: WindowId, index: usize) {
        if let Some(tab) = self.windows.state(id).tabs.get(index) {
            self.drag = Some(TabDrag { tab_id: tab.id, label: tab.label(), cursor_px: Pos2::ZERO, target: None });
        }
    }

    /// A label that follows the cursor, drawn by whichever window the cursor is over.
    fn paint_drag_ghost(&self, ctx: &Context, screen: Option<(Pos2, f32)>) {
        let (Some(drag), Some((origin, scale))) = (&self.drag, screen) else { return };
        let at = geometry::to_local(drag.cursor_px, origin, scale);
        if !ctx.viewport_rect().contains(at) {
            return;
        }
        let kind = match drag.target {
            Some(t) if self.windows.locate_tab(drag.tab_id).is_some_and(|(source, _)| source == t.window) => {
                tabbar::GhostKind::Reorder
            }
            Some(t) => {
                let number = self.windows.ids().iter().position(|w| *w == t.window).map_or(1, |i| i + 1);
                tabbar::GhostKind::OtherWindow(number)
            }
            None => tabbar::GhostKind::NewWindow,
        };
        tabbar::paint_ghost(ctx, at, &drag.label, &kind);
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    }

    /// The whole UI of one window: tab bar, toolbar, gallery or preview, status bar.
    fn show_window(&mut self, ui: &mut egui::Ui, id: WindowId) {
        self.cur = id;
        let ctx = ui.ctx().clone();
        let screen = self.observe_window(&ctx, id);
        let viewing = self.windows.get(id).is_some_and(|w| w.viewer.is_some());
        if !viewing {
            self.handle_input(&ctx);
        }
        if self.native_theme.insert(id, self.config.theme) != Some(self.config.theme) {
            theme::sync_native(&ctx, ctx.viewport_id(), self.config.theme);
        }
        if viewing {
            self.show_viewer(ui, id);
            return;
        }
        self.sync_title(&ctx, id);
        if let Some(tab) = self.windows.state_mut(id).active_tab_mut() {
            tab.sync_preview(&ctx);
        }

        let drag_view = DragView {
            dragged: self.drag.as_ref().map(|d| d.tab_id),
            marker: self.drag.as_ref().and_then(|d| d.target).filter(|t| t.window == id).map(|t| t.index),
        };
        let win = self.windows.state(id);
        let (tab_events, bar_rect) = {
            let p = theme::palette(&ctx);
            let frame = Frame::NONE.fill(p.chrome_bg).inner_margin(Margin::symmetric(8, 0));
            let bar = egui::Panel::top(Id::new(("tabs", id)))
                .frame(frame)
                .exact_size(tabbar::HEIGHT)
                .show_separator_line(false)
                .show(ui, |ui| tabbar::show(ui, &win.tabs, win.active, drag_view));
            (bar.inner, Some(bar.response.rect))
        };
        let previewing = win.active_tab().is_some_and(|t| t.preview.is_some());
        let mut settings = win
            .active_tab()
            .map_or_else(FolderSettings::default, |t| FolderSettings { recursive: t.recursive, sort: t.sort, flat: t.flat });
        let since = status::start_of_today();
        let mut filter = win.active_tab().map_or_else(Filter::default, |t| t.gallery.filter().clone());
        if let Some(start) = &mut filter.since {
            *start = since;
        }
        let has_tab = win.active_tab().is_some_and(|t| t.scratchpads.is_none());
        let on_scratchpads = win.active_tab().is_some_and(|t| t.scratchpads.is_some());
        let mut pads_events = scratchpads_ui::HeaderEvents::default();
        let events = if on_scratchpads {
            let frame = Frame::NONE.fill(theme::palette(&ctx).toolbar_bg).inner_margin(Margin::symmetric(10, 0));
            let scanner = win.active_tab().and_then(|t| t.scratchpads.as_ref());
            if let Some(scanner) = scanner {
                let shown = scratchpads::visible(&scanner.rows, &self.config.scratchpads).len();
                let settings = &mut self.config.scratchpads;
                pads_events = egui::Panel::top(Id::new(("toolbar", id)))
                    .frame(frame)
                    .exact_size(toolbar::HEIGHT)
                    .show(ui, |ui| scratchpads_ui::header(ui, settings, scanner, shown))
                    .inner;
            }
            toolbar::ToolbarEvents::default()
        } else if previewing || win.tabs.is_empty() {
            toolbar::ToolbarEvents::default()
        } else {
            let frame = Frame::NONE.fill(theme::palette(&ctx).toolbar_bg).inner_margin(Margin::symmetric(10, 0));
            egui::Panel::top(Id::new(("toolbar", id)))
                .frame(frame)
                .exact_size(toolbar::HEIGHT)
                .show(ui, |ui| toolbar::show(ui, &mut self.config, &mut settings, &mut filter.text, has_tab))
                .inner
        };
        if has_tab && !previewing {
            let counts = self.windows.state_mut(id).active_tab_mut().map(|t| t.gallery.quick_counts(&t.library, since).clone());
            let frame = Frame::NONE.fill(theme::palette(&ctx).toolbar_bg).inner_margin(Margin::symmetric(10, 0));
            egui::Panel::top(Id::new(("quick-filters", id)))
                .frame(frame)
                .exact_size(toolbar::QUICK_HEIGHT)
                .show(ui, |ui| toolbar::quick_row(ui, &mut filter, &counts.unwrap_or_default(), since));
        }
        if !previewing
            && let Some(tab) = self.windows.state_mut(id).active_tab_mut()
            && *tab.gallery.filter() != filter
        {
            tab.gallery.set_filter(filter);
            ctx.request_repaint();
        }
        let tab = self.windows.state(id).active_tab();
        let entry = tab.and_then(|tab| {
            tab.preview
                .as_ref()
                .map(|p| p.path.as_path())
                .or(tab.hovered.as_deref())
                .or_else(|| tab.selection.focus().and_then(|i| tab.gallery.order().get(i)).map(PathBuf::as_path))
                .and_then(|p| tab.library.get(p))
        });
        let info = StatusInfo {
            entry,
            recursive: tab.is_some_and(|t| t.recursive),
            total: tab.map_or(0, |t| t.library.len()),
            matching: tab.and_then(|t| t.gallery.match_count()),
            selected: tab.map_or(0, |t| t.selection.len()),
            loading: tab.is_some_and(Tab::is_scanning),
            live: tab.is_some_and(Tab::is_live),
            message: self.toast.as_ref().filter(|t| t.window == id).map(|t| t.text.as_str()),
        };
        if has_tab {
            egui::Panel::bottom(Id::new(("status", id)))
                .frame(status::frame(&ctx))
                .exact_size(status::HEIGHT)
                .show(ui, |ui| status::show(ui, &info));
        }
        if previewing {
            let win = self.windows.state_mut(id);
            if let Some(tab) = win.tabs.get_mut(win.active) {
                let thumb = tab.preview.as_ref().and_then(|p| tab.gallery.thumbnail(&mut self.thumbs, p.index));
                let gpu = self.render_state.as_ref().zip(self.model_renderer.as_ref());
                let frame = Frame::NONE.fill(theme::palette(&ctx).preview_bg);
                let info = preview_info(tab);
                let volume = self.config.playback_volume();
                let nav = egui::CentralPanel::default()
                    .frame(frame)
                    .show(ui, |ui| {
                        let (preview, info) = (tab.preview.as_mut()?, info?);
                        preview.set_volume(volume);
                        preview.poll(&ctx);
                        preview_view::show(ui, preview, thumb.as_ref(), gpu, &info)
                    })
                    .inner;
                match nav {
                    Some(preview_view::Nav::Close) => tab.preview = None,
                    Some(preview_view::Nav::Step(delta)) => tab.step_preview(&ctx, delta),
                    Some(preview_view::Nav::DragFile) => self.drag_out = Some((id, tab.selected_paths())),
                    Some(preview_view::Nav::Volume(volume)) => {
                        self.config_dirty |= self.config.set_playback_volume(volume);
                    }
                    None => {}
                }
            }
        } else {
            let frame = Frame::NONE.fill(theme::palette(&ctx).gallery_bg);
            egui::CentralPanel::default().frame(frame).show(ui, |ui| self.central(ui));
        }

        if events.config_changed || pads_events.settings_changed {
            self.touch_config();
            // A new ignore list reaches the tabs at the start of the next frame.
            ctx.request_repaint();
        }
        if pads_events.refresh || pads_events.sources_changed || (self.focus_regained.remove(&id) && on_scratchpads) {
            self.scan_scratchpads(&ctx, id);
        }
        let unloaded = self.windows.state(id).active_tab().and_then(|t| t.scratchpads.as_ref()).is_some_and(|s| !s.loaded && !s.is_loading());
        if unloaded {
            self.scan_scratchpads(&ctx, id);
        }
        if events.scratchpads {
            self.open_scratchpads_tab(&ctx);
        }
        // Before the tab events: the toolbar edited the tab that was active when it was drawn.
        if has_tab {
            self.apply_folder_settings(&ctx, settings);
        }
        if let Some(index) = tab_events.activate {
            self.windows.state_mut(id).activate(index);
            ctx.request_repaint();
        }
        if let Some(index) = tab_events.drag_started {
            self.start_drag(id, index);
        }
        if let Some(index) = tab_events.close {
            self.close_tab(&ctx, index);
        }
        self.open_requested |= tab_events.new_tab;
        if events.open || std::mem::take(&mut self.open_requested) {
            self.pick_folder(&ctx);
        }
        if let (Some(bar), Some((origin_px, scale))) = (bar_rect, screen)
            && let Some(window) = self.windows.get_mut(id)
        {
            window.geometry = Some(BarGeometry { bar, tabs: tab_events.tab_rects, origin_px, scale });
        }
        self.log_tab_layout(id);
        self.paint_drag_ghost(&ctx, screen);
    }

    /// Debug log of where each tab sits on screen (desktop units), whenever it changes.
    /// The end-to-end suite reads it because secondary windows are not reachable through UI Automation.
    fn log_tab_layout(&mut self, id: WindowId) {
        if !log::log_enabled!(log::Level::Debug) {
            return;
        }
        let Some(window) = self.windows.get(id) else { return };
        let (Some(geometry), Some(bounds)) = (&window.geometry, window.bounds) else { return };
        let (origin, scale) = (geometry.origin_px, geometry.scale);
        let tabs: Vec<String> = window
            .state
            .tabs
            .iter()
            .zip(&geometry.tabs)
            .map(|(tab, r)| {
                let (left, right) = ((origin.x + r.min.x * scale).round(), (origin.x + r.max.x * scale).round());
                let (top, bottom) = ((origin.y + r.min.y * scale).round(), (origin.y + r.max.y * scale).round());
                format!("{}:{left}:{right}:{top}:{bottom}", tabbar::title(tab))
            })
            .collect();
        let line = format!("tabbar outer={},{} tabs={}", bounds.x, bounds.y, tabs.join("|"));
        if let Some(window) = self.windows.get_mut(id)
            && window.logged_tabs != line
        {
            log::debug!("{line}");
            window.logged_tabs = line;
        }
    }

    /// eframe skips `ui` when no window is visible, then closes every window that pass did not show,
    /// so they are shown from `logic`.
    fn keep_hidden_windows(&mut self, ctx: &Context) {
        let unseen = ctx.input(|i| i.raw.viewports.values().all(|v| v.visible() == Some(false)));
        if !platform::KEEPS_HIDDEN_WINDOWS || !unseen {
            return;
        }
        for id in self.windows.ids().into_iter().filter(|id| *id != ROOT) {
            self.show_secondary(ctx, id);
        }
    }

    fn show_secondary(&mut self, ctx: &Context, id: WindowId) {
        let exists = ctx.input(|i| i.raw.viewports.contains_key(&viewport_id(id)));
        let root_blocks = self.root_window.is_some_and(platform::blocks_window_creation);
        self.root_restore_asked &= root_blocks;
        match secondary_step(exists, root_blocks, self.root_restore_asked) {
            Secondary::Show => {}
            Secondary::RestoreRoot => {
                self.root_restore_asked = true;
                if let Some(root) = self.root_window {
                    platform::raise_window(root);
                }
                ctx.request_repaint();
                return;
            }
            Secondary::Wait => return,
        }
        let Some(window) = self.windows.get(id) else { return };
        let title = match &window.viewer {
            Some(viewer) => format!("{} — {APP_NAME}", viewer.name()),
            None => window_title_of(&window.state),
        };
        let builder = window_builder(title, window.initial, self.scale, self.icon.clone());
        ctx.show_viewport_immediate(viewport_id(id), builder, |ui, _class| self.show_window(ui, id));
    }
}

impl eframe::App for ImageMozApp {
    /// Runs even when no window is drawn (minimized, other desktop): an open request must bring it back.
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.handle_forwarded(ctx);
        // After the forwarded paths, which may have added a window.
        self.keep_hidden_windows(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.begin_frame(&ctx);
        for id in self.windows.ids() {
            if id == ROOT {
                self.show_window(ui, ROOT);
            } else {
                self.show_secondary(&ctx, id);
            }
        }
        self.end_frame(&ctx);
    }

    fn on_exit(&mut self) {
        log::debug!("exiting with {} window(s)", self.windows.len());
        self.sync_session();
        if self.config_dirty {
            self.save_config();
        }
        crate::media::stop_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space_down() -> egui::Event {
        egui::Event::Key {
            key: Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// egui recomputes `repeat` from the keys already held, so it takes two passes to get one.
    fn fresh_space_per_pass(passes: usize) -> Vec<bool> {
        let ctx = Context::default();
        (0..passes)
            .map(|_| {
                let raw = egui::RawInput { events: vec![space_down()], ..Default::default() };
                let mut fresh = false;
                let _ = ctx.run_ui(raw, |ui| fresh = ui.input(|i| fresh_press(i, Key::Space)));
                fresh
            })
            .collect()
    }

    #[test]
    fn auto_repeat_is_not_a_fresh_press() {
        assert_eq!(fresh_space_per_pass(3), [true, false, false]);
    }

    fn key_event(key: Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    /// The action of `key` pressed once with `modifiers`, as `media` and `detachable` previews see it.
    fn action_for(key: Key, modifiers: Modifiers, media: bool, detachable: bool) -> Option<PreviewAction> {
        let ctx = Context::default();
        let raw = egui::RawInput { events: vec![key_event(key, modifiers)], modifiers, ..Default::default() };
        let mut action = None;
        let _ = ctx.run_ui(raw, |ui| action = ui.ctx().input_mut(|i| preview_action(i, media, detachable)));
        action
    }

    #[test]
    fn space_closes_an_image_and_plays_a_media() {
        let none = Modifiers::NONE;
        for media in [false, true] {
            assert_eq!(action_for(Key::Escape, none, media, true), Some(PreviewAction::Close));
            assert_eq!(action_for(Key::ArrowLeft, none, media, true), Some(PreviewAction::Step(-1)));
            assert_eq!(action_for(Key::ArrowRight, none, media, false), Some(PreviewAction::Step(1)));
            assert_eq!(action_for(Key::Num0, none, media, true), Some(PreviewAction::Refit));
        }
        assert_eq!(action_for(Key::Space, none, false, true), Some(PreviewAction::Close));
        assert_eq!(action_for(Key::Space, none, true, true), Some(PreviewAction::TogglePlay));
        assert_eq!(action_for(Key::Space, none, true, false), Some(PreviewAction::TogglePlay));
    }

    #[test]
    fn seeking_and_muting_belong_to_media_only() {
        let (none, shift) = (Modifiers::NONE, Modifiers::SHIFT);
        assert_eq!(action_for(Key::ArrowLeft, shift, true, true), Some(PreviewAction::Seek(-5)));
        assert_eq!(action_for(Key::ArrowRight, shift, true, false), Some(PreviewAction::Seek(5)));
        assert_eq!(action_for(Key::M, none, true, true), Some(PreviewAction::ToggleMute));
        for key in [Key::ArrowLeft, Key::ArrowRight] {
            assert_eq!(action_for(key, shift, false, true), None, "images do not seek");
        }
        assert_eq!(action_for(Key::M, none, false, true), None);
        assert_eq!(action_for(Key::U, none, true, true), Some(PreviewAction::ToggleUp));
    }

    /// The keys that open the detached viewer on this system.
    fn detach_chord() -> (Key, Modifiers) {
        if cfg!(target_os = "macos") { (Key::Enter, platform_cmd()) } else { (Key::Space, platform_ctrl()) }
    }

    #[test]
    fn only_a_window_preview_detaches_with_its_chord() {
        let ((key, detach), shift) = (detach_chord(), Modifiers::SHIFT);
        for media in [false, true] {
            assert_eq!(action_for(key, detach, media, true), Some(PreviewAction::Detach));
            assert_eq!(action_for(key, detach, media, false), None);
            assert_eq!(action_for(key, detach | shift, media, true), None);
            if cfg!(target_os = "macos") {
                let (cmd, ctrl) = (platform_cmd(), platform_ctrl());
                for (key, taken) in [
                    (Key::Enter, Modifiers::NONE),
                    (Key::Enter, ctrl),
                    (Key::Enter, cmd | Modifiers::ALT),
                    (Key::Enter, cmd | ctrl),
                    (Key::Space, Modifiers::ALT),
                    (Key::Space, cmd),
                    (Key::Space, ctrl),
                ] {
                    assert_eq!(action_for(key, taken, media, true), None, "{taken:?} {key:?}");
                }
            }
        }
    }

    /// What egui-winit reports for the Ctrl key and for the Windows or Cmd one.
    fn platform_ctrl() -> Modifiers {
        let command = !cfg!(target_os = "macos");
        Modifiers { ctrl: true, command, ..Modifiers::NONE }
    }

    fn platform_cmd() -> Modifiers {
        if cfg!(target_os = "macos") { Modifiers { mac_cmd: true, command: true, ..Modifiers::NONE } } else { platform_ctrl() }
    }

    /// What the gallery and a preview make of the detach chord, a field holding the focus or not.
    fn detach_keys(typing: bool) -> (Option<KeyAction>, Option<PreviewAction>) {
        let ctx = Context::default();
        let mut text = String::new();
        let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
            let field = ui.text_edit_singleline(&mut text);
            if typing {
                field.request_focus();
            }
        });
        let (key, modifiers) = detach_chord();
        let events = vec![key_event(key, modifiers)];
        let mut found = (None, None);
        let _ = ctx.run_ui(egui::RawInput { events, modifiers, ..Default::default() }, |ui| {
            found = (gallery_keys(ui.ctx()), preview_keys(ui.ctx(), false));
            ui.text_edit_singleline(&mut text);
        });
        found
    }

    #[test]
    fn no_viewer_opens_while_a_field_has_the_focus() {
        assert_eq!(detach_keys(false).0, Some(KeyAction::OpenWindow));
        assert_eq!(detach_keys(true), (None, None));
    }

    #[test]
    fn option_space_opens_nothing_in_the_gallery_on_a_mac() {
        let alt = Modifiers::ALT;
        let raw = egui::RawInput { events: vec![key_event(Key::Space, alt)], modifiers: alt, ..Default::default() };
        let mut action = None;
        let _ = Context::default().run_ui(raw, |ui| action = gallery_keys(ui.ctx()));
        assert_eq!(action, None);
    }

    #[test]
    fn ctrl_alone_opens_nothing_in_the_gallery() {
        let ctrl = platform_ctrl();
        for key in [Key::Space, Key::ArrowRight, Key::P] {
            let raw = egui::RawInput { events: vec![key_event(key, ctrl)], modifiers: ctrl, ..Default::default() };
            let mut action = None;
            let _ = Context::default().run_ui(raw, |ui| action = gallery_keys(ui.ctx()));
            let detach = key == Key::Space && !cfg!(target_os = "macos");
            assert_eq!(action, detach.then_some(KeyAction::OpenWindow), "Ctrl+{key:?}");
        }
    }

    #[test]
    fn a_held_space_does_not_toggle_playback() {
        let ctx = Context::default();
        let actions: Vec<_> = (0..2)
            .map(|_| {
                let raw = egui::RawInput { events: vec![space_down()], ..Default::default() };
                let mut action = None;
                let _ = ctx.run_ui(raw, |ui| action = ui.ctx().input_mut(|i| preview_action(i, true, true)));
                action
            })
            .collect();
        assert_eq!(actions, [Some(PreviewAction::TogglePlay), None]);
    }

    fn preview_of(name: &str) -> PreviewState {
        PreviewState::open(&Context::default(), 0, PathBuf::from(name), None)
    }

    #[test]
    fn a_video_or_sound_is_copied_as_a_file_without_decoding_anything() {
        for name in ["a.mp4", "a.mkv", "a.mp3", "a.wav"] {
            assert!(matches!(copy_bitmap(None, Some(PathBuf::from(name))), CopyBitmap::None), "{name} from the gallery");
            assert!(matches!(copy_bitmap(Some(&preview_of(name)), None), CopyBitmap::None), "{name} from the preview");
        }
        assert!(matches!(copy_bitmap(None, Some(PathBuf::from("a.png"))), CopyBitmap::Decode(_)));
        assert!(matches!(copy_bitmap(Some(&preview_of("a.png")), None), CopyBitmap::Decode(_)));
        assert!(matches!(copy_bitmap(None, None), CopyBitmap::None));
    }

    #[test]
    fn a_sound_never_shows_its_synthetic_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp3");
        std::fs::write(&path, b"x").unwrap();
        let mut viewer = Viewer::open(&Context::default(), vec![(path, String::new())], 0).unwrap();
        viewer.preview.display_size = Some(vec2(1024.0, 512.0));
        let info = viewer_info(&viewer);
        assert!(!info.meta.contains("1024") && !info.meta.contains('×'), "{}", info.meta);
    }

    fn shortcut_with(key: Key, modifiers: Modifiers) -> Option<TabShortcut> {
        let event = egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
        let raw = egui::RawInput { events: vec![event], modifiers, ..Default::default() };
        let mut found = None;
        let _ = Context::default().run_ui(raw, |ui| found = ui.input_mut(tab_shortcut));
        found
    }

    #[test]
    fn tab_shortcuts_need_ctrl_and_tell_shift_apart() {
        let (cmd, shift) = (platform_cmd(), Modifiers::SHIFT);
        let switch = if cfg!(target_os = "macos") { platform_ctrl() } else { cmd };
        assert_eq!(shortcut_with(Key::Tab, switch), Some(TabShortcut::Cycle(1)));
        assert_eq!(shortcut_with(Key::Tab, switch | shift), Some(TabShortcut::Cycle(-1)));
        assert_eq!(shortcut_with(Key::T, cmd), Some(TabShortcut::New));
        assert_eq!(shortcut_with(Key::W, cmd), Some(TabShortcut::CloseActive));
        assert_eq!(shortcut_with(Key::S, cmd | shift), Some(TabShortcut::Scratchpads));
        assert_eq!(shortcut_with(Key::S, cmd), None);
        for key in [Key::Tab, Key::T, Key::W, Key::Num1, Key::P, Key::Space] {
            assert_eq!(shortcut_with(key, Modifiers::NONE), None, "{key:?} without Ctrl");
        }
        assert_eq!(shortcut_with(Key::P, cmd), None);
        if cfg!(target_os = "macos") {
            assert_eq!(shortcut_with(Key::Tab, cmd), None, "Cmd+Tab switches apps");
            assert_eq!(shortcut_with(Key::Space, cmd), None);
            for key in [Key::T, Key::W] {
                assert_eq!(shortcut_with(key, platform_ctrl()), None, "Ctrl+{key:?} belongs to text fields");
            }
        }
    }

    fn wheel(unit: egui::MouseWheelUnit, y: f32, modifiers: Modifiers) -> egui::Event {
        egui::Event::MouseWheel { unit, delta: vec2(0.0, y), phase: egui::TouchPhase::Move, modifiers }
    }

    #[test]
    fn a_trackpad_zooms_one_step_per_notch() {
        use egui::MouseWheelUnit::{Line, Point};
        let mut rest = 0.0;
        let points = |y| wheel(Point, y, Modifiers::COMMAND);
        assert_eq!(zoom_steps(&[points(15.0)], &mut rest), 0);
        assert_eq!(zoom_steps(&[points(15.0), points(15.0)], &mut rest), 1);
        assert_eq!(zoom_steps(&[points(-120.0)], &mut rest), -2);
        let mut rest = 0.0;
        assert_eq!(zoom_steps(&[wheel(Line, 3.0, Modifiers::COMMAND)], &mut rest), 1);
        assert_eq!(zoom_steps(&[wheel(Line, 3.0, Modifiers::NONE)], &mut rest), 0);
    }

    #[test]
    fn a_reversed_trackpad_zoom_drops_the_part_step() {
        let mut rest = 0.0;
        let mut points = |y| zoom_steps(&[wheel(egui::MouseWheelUnit::Point, y, Modifiers::COMMAND)], &mut rest);
        assert_eq!([points(36.0), points(-30.0), points(-10.0)], [0, 0, -1]);
    }

    #[test]
    fn a_window_is_not_created_while_the_root_cannot_open_one() {
        assert_eq!(secondary_step(false, true, false), Secondary::RestoreRoot);
        // Asked once: a root that does not come back must not be asked on every pass.
        assert_eq!(secondary_step(false, true, true), Secondary::Wait);
        assert_eq!(secondary_step(true, true, false), Secondary::Show);
        assert_eq!(secondary_step(false, false, false), Secondary::Show);
    }

    #[test]
    fn a_stored_window_opens_at_its_pixels_whatever_the_scale() {
        let fitted = Fitted { position: Some((300, 150)), size: (1500, 900) };
        let builder = window_builder("t".into(), Some(fitted), 1.5, None);
        assert_eq!(builder.position, Some(pos2(200.0, 100.0)));
        assert_eq!(builder.inner_size, Some(vec2(1000.0, 600.0)));
        let default = window_builder("t".into(), None, 1.5, None);
        assert_eq!((default.position, default.inner_size), (None, Some(vec2(1200.0, 800.0))));
    }

    #[test]
    fn our_own_files_are_ignored_while_and_just_after_they_are_dragged() {
        let (file, other) = (PathBuf::from("/a.png"), Path::new("/b.png"));
        let dragged = (vec![file.clone()], DragEnd::default());
        assert!(is_own_drop(Some(&dragged), &file), "the drop comes before the end of the drag");
        assert!(!is_own_drop(Some(&dragged), other));
        dragged.1.finish();
        assert!(is_own_drop(Some(&dragged), &file));
        assert!(!is_own_drop(None, &file));
    }

    /// The app without any native window; its config and thumbnail cache live under `dir`.
    fn app_in(ctx: &Context, dir: &Path) -> ImageMozApp {
        let cache = crate::thumbs::DiskCache::open(dir.join("cache")).unwrap();
        ImageMozApp {
            config: Config::default(),
            config_path: dir.join("config.json"),
            config_dirty: false,
            last_save: None,
            thumbs: Thumbs::with_cache(ctx, cache),
            windows: Windows::default(),
            cur: ROOT,
            drag: None,
            drag_out: None,
            dragged_out: None,
            icon: None,
            scale: 1.0,
            root_scale: 1.0,
            closing: Vec::new(),
            open_requested: false,
            toast: None,
            native_theme: HashMap::new(),
            had_focus: HashMap::new(),
            focus_regained: HashSet::new(),
            pending_copy: None,
            instance: None,
            published_target: 0,
            root_window: None,
            root_restore_asked: false,
            zoom_rest: 0.0,
            restore_focus: None,
            restore_raised: false,
            render_state: None,
            model_renderer: None,
        }
    }

    #[test]
    fn acting_on_an_empty_folder_gives_up_on_the_file_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("empty");
        std::fs::create_dir(&folder).unwrap();
        let ctx = Context::default();
        theme::install_fonts(&ctx);
        let _ = ctx.run_ui(Default::default(), |_| {});
        let mut app = app_in(&ctx, dir.path());
        app.windows.state_mut(ROOT).open_folder(&ctx, &app.config, folder.clone());
        while app.windows.state(ROOT).tabs[0].is_scanning() {
            app.pump(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        // Asked for, written, and not yet reported by the watcher.
        let late = folder.join("late.png");
        std::fs::write(&late, b"x").unwrap();
        app.windows.state_mut(ROOT).tabs[0].select_when_listed(late.clone());
        let wheel = wheel(egui::MouseWheelUnit::Point, 50.0, Modifiers::NONE);
        let raw = egui::RawInput { events: vec![wheel], ..Default::default() };
        let _ = ctx.run_ui(raw, |ui| app.central(ui));

        while app.windows.state(ROOT).tabs[0].library.is_empty() {
            app.pump(&ctx);
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..3 {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| app.central(ui));
        }
        assert_eq!(app.windows.state(ROOT).tabs[0].selection.focus(), None);
    }

    #[test]
    fn a_restore_does_not_cover_the_window_of_the_folder_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let folders = ["a", "b"].map(|name| dir.path().join(name));
        folders.iter().for_each(|f| std::fs::create_dir(f).unwrap());
        let ctx = Context::default();
        let mut app = app_in(&ctx, dir.path());
        app.windows.state_mut(ROOT).open_folder(&ctx, &app.config, folders[0].clone());
        let mut other = WindowState::default();
        other.open_folder(&ctx, &app.config, folders[1].clone());
        let active = app.windows.add(other, None);
        app.restore_focus = Some((active, Instant::now()));

        let shown = app.open_asked(&ctx, OpenTarget::from_path(&folders[0]));
        assert_eq!((shown, app.windows.last_active()), (ROOT, ROOT));
        assert_eq!(app.restore_focus.map(|(want, _)| want), Some(ROOT));
    }

    #[test]
    fn a_window_closed_while_none_is_drawn_closes_once_with_the_next_frame() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context::default();
        let mut app = app_in(&ctx, dir.path());
        app.windows.state_mut(ROOT).open_scratchpads();
        let [closed, kept] = [(); 2].map(|_| {
            let mut state = WindowState::default();
            state.open_scratchpads();
            app.windows.add(state, None)
        });
        // What two `logic` passes leave behind, each having seen the same request.
        app.closing = vec![closed, closed];
        app.begin_frame(&ctx);
        app.end_frame(&ctx);
        assert_eq!(app.windows.ids(), [ROOT, kept]);
    }

    #[test]
    fn rescanning_retries_a_preview_that_lacked_a_tool_and_no_other() {
        use crate::media::Failure;

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("shown");
        std::fs::create_dir(&folder).unwrap();
        // An image: a media preview would start a player.
        let file = folder.join("a.png");
        image::RgbaImage::new(2, 2).save(&file).unwrap();
        let ctx = Context::default();
        theme::install_fonts(&ctx);
        let _ = ctx.run_ui(Default::default(), |_| {});
        let mut app = app_in(&ctx, dir.path());
        app.windows.state_mut(ROOT).open_folder(&ctx, &app.config, folder);
        // Listed and drawn, or the tab closes the preview of a file it does not show.
        while app.windows.state(ROOT).tabs[0].gallery.order().is_empty() {
            app.pump(&ctx);
            let _ = ctx.run_ui(Default::default(), |ui| app.show_window(ui, ROOT));
            std::thread::sleep(Duration::from_millis(5));
        }
        app.windows.state_mut(ROOT).tabs[0].preview = Some(PreviewState::open(&ctx, 0, file, None));
        let cases = [(Failure::Unreadable("x".into()), false), (Failure::Unavailable("x".into()), true)];
        for (failure, retried) in cases {
            let preview = app.windows.state_mut(ROOT).tabs[0].preview.as_mut().unwrap();
            preview.error = Some(failure);
            let loads = preview.loads();
            let events = vec![key_event(Key::F5, Modifiers::NONE)];
            let _ = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| app.show_window(ui, ROOT));
            let preview = app.windows.state(ROOT).tabs[0].preview.as_ref().unwrap();
            assert_eq!((preview.loads() > loads, preview.error.is_none()), (retried, retried), "{retried}");
        }
    }

    #[test]
    fn switching_tabs_leaves_the_keyboard_focus_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let folders = ["a", "b"].map(|name| dir.path().join(name));
        for folder in &folders {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("x.png"), b"x").unwrap();
        }
        let ctx = Context::default();
        theme::install_fonts(&ctx);
        let _ = ctx.run_ui(Default::default(), |_| {});
        let mut app = app_in(&ctx, dir.path());
        for folder in &folders {
            app.windows.state_mut(ROOT).open_folder(&ctx, &app.config, folder.clone());
        }
        let frame = |app: &mut ImageMozApp, events: Vec<egui::Event>, modifiers| {
            app.pump(&ctx);
            let screen_rect = Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(1400.0, 900.0)));
            let raw = egui::RawInput { events, modifiers, screen_rect, ..Default::default() };
            let _ = ctx.run_ui(raw, |ui| app.show_window(ui, ROOT));
        };
        let press = |app: &mut ImageMozApp, key, modifiers| {
            frame(app, vec![key_event(key, modifiers)], modifiers);
            let mut release = key_event(key, modifiers);
            if let egui::Event::Key { pressed, .. } = &mut release {
                *pressed = false;
            }
            frame(app, vec![release], modifiers);
            frame(app, Vec::new(), Modifiers::NONE);
        };
        while app.windows.state(ROOT).tabs.iter().any(|t| t.is_scanning()) {
            frame(&mut app, Vec::new(), Modifiers::NONE);
            std::thread::sleep(Duration::from_millis(5));
        }
        frame(&mut app, Vec::new(), Modifiers::NONE);

        let forward = if cfg!(target_os = "macos") { platform_ctrl() } else { platform_cmd() };
        let back = forward | Modifiers::SHIFT;
        for switches in [&[forward, back][..], &[back], &[back, back], &[forward, forward]] {
            for &modifiers in switches {
                press(&mut app, Key::Tab, modifiers);
                assert_eq!(ctx.memory(|m| m.focused()), None, "{switches:?}");
            }
        }
        press(&mut app, Key::ArrowRight, Modifiers::NONE);
        assert_eq!(app.windows.state(ROOT).active_tab().unwrap().selection.focus(), Some(0));

        // A focused widget keeps the focus, and Tab alone still walks on from it.
        press(&mut app, Key::Tab, Modifiers::NONE);
        let first = ctx.memory(|m| m.focused());
        assert!(first.is_some());
        press(&mut app, Key::Tab, back);
        assert_eq!(ctx.memory(|m| m.focused()), first);
        press(&mut app, Key::Tab, Modifiers::NONE);
        assert!(ctx.memory(|m| m.focused()).is_some_and(|id| Some(id) != first));
    }

    #[test]
    fn title_names_the_app_and_the_active_folder() {
        assert_eq!(window_title(None), "Image Moz");
        let native = |path: &str| PathBuf::from(path.replace('\\', std::path::MAIN_SEPARATOR_STR));
        assert_eq!(window_title(Some(&native(r"D:\Pics"))), "Pics — Image Moz");
        assert_eq!(window_title(Some(&native(r"\\wsl.localhost\Ubuntu\home\me\img"))), "img — Image Moz");
    }
}
