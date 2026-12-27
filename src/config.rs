use crate::ignored;
use crate::layout::{BentoRule, LayoutKind};
use crate::library::SortOrder;
use crate::paths::fold;
use crate::media::Volume;
use crate::scratchpads::ScratchpadSettings;
use crate::ui::theme::ThemeChoice;
use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

pub const MIN_SIZE: f32 = 64.0;
pub const MAX_SIZE: f32 = 512.0;
pub const DEFAULT_SIZE: f32 = 192.0;
/// Names a directory holding `config.json` instead of the roaming app data one; used by the end-to-end suite.
pub const CONFIG_DIR_ENV: &str = "IMAGE_MOZ_CONFIG_DIR";

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct FolderState {
    /// Paths relative to the folder, lowercased, '/'-separated.
    pub pins: BTreeSet<String>,
    pub collapsed: BTreeSet<String>,
    pub recursive: bool,
    pub sort: SortOrder,
    pub flat: bool,
}

/// The per-folder view settings a tab edits from the toolbar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderSettings {
    pub recursive: bool,
    pub sort: SortOrder,
    pub flat: bool,
}

/// Outer position and inner size of a window, in physical pixels.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// One window's tabs; a new field here loads from older files through `default`.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct WindowSession {
    pub tabs: Vec<PathBuf>,
    pub active: usize,
    pub bounds: Option<WindowBounds>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Session {
    pub windows: Vec<WindowSession>,
    /// Index in `windows` of the window that was active last.
    pub active_window: usize,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Config {
    pub session: Session,
    /// Where the detached viewer used last was, which is where the next one opens.
    pub viewer_bounds: Option<WindowBounds>,
    pub layout: LayoutKind,
    pub target_size: f32,
    pub bento_rule: BentoRule,
    pub theme: ThemeChoice,
    /// Playback volume of videos and sounds, 0.0 to 1.0.
    pub volume: f32,
    pub muted: bool,
    pub scratchpads: ScratchpadSettings,
    /// Folder tabs opened from a scratchpad: folder key to the session name they are titled with.
    pub scratchpad_tabs: BTreeMap<String, String>,
    pub folders: BTreeMap<String, FolderState>,
    /// Folder name patterns the recursive mode never walks, in every folder; see `ignored`.
    pub ignored_folders: Vec<String>,
    /// Pre-session fields: read once by `migrate_legacy`, never written back.
    #[serde(skip_serializing)]
    last_folder: Option<PathBuf>,
    #[serde(skip_serializing)]
    recursive: Option<bool>,
    #[serde(skip_serializing)]
    sort: Option<SortOrder>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            session: Session::default(),
            viewer_bounds: None,
            layout: LayoutKind::default(),
            target_size: DEFAULT_SIZE,
            bento_rule: BentoRule::default(),
            theme: ThemeChoice::default(),
            volume: 1.0,
            muted: false,
            scratchpads: ScratchpadSettings::default(),
            scratchpad_tabs: BTreeMap::new(),
            folders: BTreeMap::new(),
            ignored_folders: Vec::new(),
            last_folder: None,
            recursive: None,
            sort: None,
        }
    }
}

// No canonicalize(): it yields `\?\` verbatim paths on Windows.
fn absolute_lower(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    PathBuf::from(fold(&abs.to_string_lossy()))
}

pub fn folder_key(folder: &Path) -> String {
    let s = absolute_lower(folder).to_string_lossy().into_owned();
    let trimmed = s.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() { s } else { trimmed.to_string() }
}

pub fn rel_key(folder: &Path, file: &Path) -> Option<String> {
    let rel = absolute_lower(file)
        .strip_prefix(absolute_lower(folder))
        .ok()?
        .to_path_buf();
    let parts: Vec<_> = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

impl Config {
    pub fn default_path() -> PathBuf {
        Self::path_with_override(std::env::var_os(CONFIG_DIR_ENV))
    }

    fn path_with_override(dir: Option<std::ffi::OsString>) -> PathBuf {
        if let Some(dir) = dir.filter(|d| !d.is_empty()) {
            return PathBuf::from(dir).join("config.json");
        }
        let base = BaseDirs::new()
            .map(|d| d.config_dir().to_path_buf())
            .unwrap_or_default();
        base.join("image-moz").join("config.json")
    }

    pub fn load(path: &Path) -> Config {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    log::warn!("cannot read config {}: {e}", path.display());
                }
                return Config::default();
            }
        };
        match serde_json::from_str::<Config>(&text) {
            Ok(mut cfg) => {
                cfg.target_size = if cfg.target_size.is_finite() {
                    cfg.target_size.clamp(MIN_SIZE, MAX_SIZE)
                } else {
                    DEFAULT_SIZE
                };
                cfg.volume = if cfg.volume.is_finite() { cfg.volume.clamp(0.0, 1.0) } else { 1.0 };
                cfg.migrate_legacy();
                cfg
            }
            Err(e) => {
                log::warn!("corrupt config {}: {e}", path.display());
                Config::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let json = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)
    }

    /// `last_folder` becomes the single tab of a session-less file; its global view settings follow it.
    fn migrate_legacy(&mut self) {
        let (folder, recursive, sort) = (self.last_folder.take(), self.recursive.take(), self.sort.take());
        let Some(folder) = folder.filter(|_| self.session.windows.is_empty()) else { return };
        let state = self.folder_mut(&folder);
        state.recursive = recursive.unwrap_or(state.recursive);
        state.sort = sort.unwrap_or(state.sort);
        self.session.windows.push(WindowSession { tabs: vec![folder], active: 0, bounds: None });
    }

    /// Adds a typed pattern to the ignore list; false when it is empty or already there.
    pub fn add_ignored(&mut self, text: &str) -> bool {
        let Some(pattern) = ignored::normalize(text) else { return false };
        if self.ignored_folders.iter().any(|p| ignored::same(p, &pattern)) {
            return false;
        }
        self.ignored_folders.push(pattern);
        true
    }

    pub fn playback_volume(&self) -> Volume {
        Volume { level: self.volume, muted: self.muted }
    }

    /// Returns true when the stored volume changed.
    pub fn set_playback_volume(&mut self, volume: Volume) -> bool {
        let changed = self.playback_volume() != volume;
        self.volume = volume.level.clamp(0.0, 1.0);
        self.muted = volume.muted;
        changed
    }

    pub fn folder_settings(&self, folder: &Path) -> FolderSettings {
        self.folder(folder)
            .map_or_else(FolderSettings::default, |s| FolderSettings { recursive: s.recursive, sort: s.sort, flat: s.flat })
    }

    /// Returns true when the stored settings changed.
    pub fn set_folder_settings(&mut self, folder: &Path, settings: FolderSettings) -> bool {
        if self.folder_settings(folder) == settings {
            return false;
        }
        let state = self.folder_mut(folder);
        state.recursive = settings.recursive;
        state.sort = settings.sort;
        state.flat = settings.flat;
        true
    }

    pub fn folder(&self, folder: &Path) -> Option<&FolderState> {
        self.folders.get(&folder_key(folder))
    }

    pub fn folder_mut(&mut self, folder: &Path) -> &mut FolderState {
        self.folders.entry(folder_key(folder)).or_default()
    }

    /// Returns the new pinned state; false when the file is outside the folder.
    pub fn toggle_pin(&mut self, folder: &Path, file: &Path) -> bool {
        let Some(rel) = rel_key(folder, file) else {
            return false;
        };
        let pins = &mut self.folder_mut(folder).pins;
        if pins.remove(&rel) {
            false
        } else {
            pins.insert(rel);
            true
        }
    }

    pub fn is_pinned(&self, folder: &Path, file: &Path) -> bool {
        match (self.folder(folder), rel_key(folder, file)) {
            (Some(state), Some(rel)) => state.pins.contains(&rel),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_save_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("config.json");
        let mut cfg = Config { target_size: 300.0, ..Config::default() };
        cfg.session.windows = vec![
            WindowSession {
                tabs: vec![PathBuf::from(r"D:\Pics"), PathBuf::from(r"D:\Other")],
                active: 1,
                bounds: Some(WindowBounds { x: -1200, y: 40, width: 1100, height: 700 }),
            },
            WindowSession { tabs: vec![PathBuf::from(r"E:\Renders")], active: 0, bounds: None },
        ];
        cfg.session.active_window = 1;
        cfg.set_folder_settings(
            Path::new(r"D:\Pics"),
            FolderSettings { recursive: true, sort: SortOrder::SizeDesc, flat: true },
        );
        cfg.toggle_pin(Path::new(r"D:\Pics"), Path::new(r"D:\Pics\a.png"));
        cfg.save(&path).unwrap();
        assert!(!path.with_file_name("config.json.tmp").exists());
        assert_eq!(Config::load(&path), cfg);
    }

    #[test]
    fn volume_round_trips_and_an_old_config_gets_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"layout":"Bento"}"#).unwrap();
        let old = Config::load(&path);
        assert_eq!(old.playback_volume(), Volume { level: 1.0, muted: false });

        let mut cfg = Config::default();
        assert!(cfg.set_playback_volume(Volume { level: 0.25, muted: true }));
        assert!(!cfg.set_playback_volume(Volume { level: 0.25, muted: true }));
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).playback_volume(), Volume { level: 0.25, muted: true });
    }

    #[test]
    fn an_absurd_stored_volume_is_clamped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"volume":7.5}"#).unwrap();
        assert_eq!(Config::load(&path).volume, 1.0);
        std::fs::write(&path, r#"{"volume":-2}"#).unwrap();
        assert_eq!(Config::load(&path).volume, 0.0);
    }

    #[test]
    fn load_missing_is_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(&dir.path().join("nope.json")), Config::default());
    }

    #[test]
    fn load_corrupt_config_falls_back_to_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Config::load(&path), Config::default());
    }

    #[test]
    fn unknown_and_missing_fields_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"layout":"Bento","future":1}"#).unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.layout, LayoutKind::Bento);
        assert_eq!(cfg.target_size, DEFAULT_SIZE);
        assert!(cfg.session.windows.is_empty());
    }

    #[test]
    fn pre_session_config_becomes_a_single_tab() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let old = r#"{
            "last_folder": "D:\\Pics",
            "layout": "Justified",
            "target_size": 240.0,
            "sort": "NameAsc",
            "recursive": true,
            "bento_rule": "Pinned",
            "folders": { "d:\\pics": { "pins": ["a.png"], "collapsed": ["sub"] } }
        }"#;
        std::fs::write(&path, old).unwrap();
        let cfg = Config::load(&path);
        let expected = WindowSession { tabs: vec![PathBuf::from(r"D:\Pics")], active: 0, bounds: None };
        assert_eq!(cfg.session.windows, [expected]);
        assert_eq!(
            cfg.folder_settings(Path::new(r"D:\Pics")),
            FolderSettings { recursive: true, sort: SortOrder::NameAsc, flat: false }
        );
        assert_eq!(cfg.layout, LayoutKind::Justified);
        // The stored folder keys are Windows paths: they only resolve there.
        if cfg!(windows) {
            assert!(cfg.is_pinned(Path::new(r"D:\Pics"), Path::new(r"D:\Pics\a.png")));
        }

        cfg.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("last_folder"));
        assert_eq!(Config::load(&path), cfg);
    }

    #[test]
    fn a_session_written_before_window_bounds_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let json = r#"{"session":{"windows":[{"tabs":["D:\\A"],"active":0},{"tabs":["D:\\B"],"active":0}]}}"#;
        std::fs::write(&path, json).unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.session.windows.len(), 2);
        assert!(cfg.session.windows.iter().all(|w| w.bounds.is_none()));
        assert_eq!(cfg.session.active_window, 0);
    }

    #[test]
    fn legacy_folder_does_not_override_a_stored_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let json = r#"{"last_folder":"D:\\Old","session":{"windows":[{"tabs":[],"active":0}]}}"#;
        std::fs::write(&path, json).unwrap();
        let cfg = Config::load(&path);
        assert_eq!(cfg.session.windows, [WindowSession::default()]);
    }

    #[test]
    fn unseen_folder_gets_default_settings() {
        let mut cfg = Config::default();
        let folder = Path::new(r"D:\New");
        assert_eq!(cfg.folder_settings(folder), FolderSettings { recursive: false, sort: SortOrder::DateDesc, flat: false });
        assert!(cfg.set_folder_settings(folder, FolderSettings { recursive: true, ..Default::default() }));
        assert!(!cfg.set_folder_settings(folder, FolderSettings { recursive: true, ..Default::default() }));
        assert!(cfg.folder_settings(Path::new(r"d:\new\")).recursive);
        assert!(!cfg.folder_settings(Path::new(r"D:\Other")).recursive);
    }

    /// A path written the Windows way, with the separators of this OS.
    fn native(path: &str) -> PathBuf {
        PathBuf::from(path.replace('\\', std::path::MAIN_SEPARATOR_STR))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn folder_key_ignores_how_accents_are_composed() {
        assert_eq!(folder_key(Path::new("/a/dossier e\u{301}")), folder_key(Path::new("/a/dossier \u{e9}")));
    }

    #[test]
    fn folder_key_is_case_insensitive() {
        assert_eq!(folder_key(Path::new(r"D:\Dev\X")), folder_key(Path::new(r"d:\dev\x\")));
        assert_eq!(
            folder_key(Path::new(r"\\WSL.localhost\Ubuntu\Tmp\Pics\")),
            folder_key(Path::new(r"\\wsl.localhost\ubuntu\tmp\pics"))
        );
        let mut cfg = Config::default();
        assert!(cfg.toggle_pin(&native(r"D:\Dev\X"), &native(r"D:\Dev\X\Render.PNG")));
        assert!(cfg.is_pinned(&native(r"d:\dev\x\"), &native(r"d:\dev\x\render.png")));
        assert!(!cfg.toggle_pin(&native(r"d:\dev\x\"), &native(r"d:\dev\x\render.png")));
        assert!(!cfg.is_pinned(&native(r"D:\Dev\X"), &native(r"D:\Dev\X\Render.PNG")));
    }

    #[test]
    fn rel_key_is_relative_slash_separated() {
        assert_eq!(
            rel_key(&native(r"D:\Dev\X"), &native(r"d:\dev\x\Sub\Render.PNG")).as_deref(),
            Some("sub/render.png")
        );
        assert_eq!(rel_key(&native(r"D:\Dev\X"), &native(r"D:\Other\a.png")), None);
    }

    #[test]
    fn ignored_folders_survive_a_save_and_refuse_blanks_and_twins() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"target_size":200}"#).unwrap();
        let mut cfg = Config::load(&path);
        assert!(cfg.ignored_folders.is_empty(), "an older config still loads");
        assert!(cfg.add_ignored(" profiles/chrome-*/ "));
        assert!(!cfg.add_ignored("Profiles/Chrome-*"));
        assert!(!cfg.add_ignored("  "));
        assert!(cfg.add_ignored("cache"));
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).ignored_folders, ["profiles/chrome-*", "cache"]);
    }

    #[test]
    fn target_size_clamped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, r#"{"target_size":9999}"#).unwrap();
        assert_eq!(Config::load(&path).target_size, MAX_SIZE);
        std::fs::write(&path, r#"{"target_size":1}"#).unwrap();
        assert_eq!(Config::load(&path).target_size, MIN_SIZE);
    }

    #[test]
    fn the_config_dir_can_be_redirected() {
        let path = Config::path_with_override(Some(r"D:\sandbox".into()));
        assert_eq!(path, Path::new(r"D:\sandbox").join("config.json"));
        assert!(Config::path_with_override(Some("".into())).ends_with(native(r"image-moz\config.json")));
    }

    #[test]
    fn default_path_ends_with_app_dir() {
        assert!(Config::default_path().ends_with(native(r"image-moz\config.json")));
    }
}
