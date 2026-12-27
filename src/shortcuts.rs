//! The keys, gestures and names that differ between Windows and macOS.

use eframe::egui::{Event, InputState, Key, Modifiers, PointerButton};

const MAC: bool = cfg!(target_os = "macos");

/// Held with `Tab` to switch tabs; macOS keeps `Cmd+Tab` for itself.
pub const TAB_SWITCH: Modifiers = if MAC { Modifiers::CTRL } else { Modifiers::COMMAND };

pub const NEW_TAB: &str = if MAC { "Cmd+T" } else { "Ctrl+T" };
pub const SCRATCHPADS: &str = if MAC { "Cmd+Maj+S" } else { "Ctrl+Maj+S" };
pub const RESCAN: &str = if MAC { "Cmd+R" } else { "F5" };
pub const REVEAL_FILE: &str = if MAC { "Afficher dans le Finder" } else { "Afficher dans l'Explorateur" };
pub const REVEAL_FOLDER: &str = if MAC { "Ouvrir dans le Finder" } else { "Ouvrir dans l'Explorateur" };
pub const OPEN_HINT: &str = if MAC {
    "ou clic droit sur un dossier dans le Finder › Ouvrir dans Image Moz"
} else {
    "ou clic droit sur un dossier dans l'Explorateur › Ouvrir dans Image Moz"
};
pub const ORBIT_GESTURE: &str = if MAC { "Glisser" } else { "Clic milieu" };
pub const WHEEL_GESTURE: &str = if MAC { "Défilement" } else { "Molette" };
pub const PAN_GESTURE: &str = if MAC { "Maj + glisser" } else { "Maj + clic milieu" };

/// Dragging with one of these turns a 3D model, or moves it with `Maj`; a trackpad has no middle button.
pub const MODEL_DRAG: &[PointerButton] =
    if MAC { &[PointerButton::Middle, PointerButton::Primary] } else { &[PointerButton::Middle] };

/// A key press that is not an OS auto-repeat.
pub fn fresh_press(input: &InputState, key: Key) -> bool {
    input.events.iter().any(|e| matches!(e, Event::Key { key: k, pressed: true, repeat: false, .. } if *k == key))
}

/// Takes the key press that opens the detached viewer: `Cmd+Entrée` on a Mac, `Ctrl+Espace` elsewhere.
pub fn take_detach(i: &mut InputState) -> bool {
    let m = i.modifiers;
    let (key, chord) =
        if MAC { (Key::Enter, m.command && !m.alt && !m.ctrl) } else { (Key::Space, m.command && !m.alt) };
    let fresh = fresh_press(i, key);
    chord && !m.shift && i.consume_key(m, key) && fresh
}

/// `F5`, and `Cmd+R` on a Mac.
pub fn rescan_pressed(i: &InputState) -> bool {
    let m = i.modifiers;
    i.key_pressed(Key::F5) || (MAC && m.command && !m.alt && !m.shift && i.key_pressed(Key::R))
}

#[cfg(test)]
mod tests {
    use eframe::egui::{Context, RawInput};

    use super::*;

    fn run<T: Default>(events: Vec<Event>, modifiers: Modifiers, mut read: impl FnMut(&mut InputState) -> T) -> T {
        let mut found = T::default();
        let raw = RawInput { events, modifiers, ..Default::default() };
        let _ = Context::default().run_ui(raw, |ui| found = ui.input_mut(&mut read));
        found
    }

    fn press(key: Key, modifiers: Modifiers) -> Vec<Event> {
        vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]
    }

    #[test]
    fn rescan_is_f5_and_also_cmd_r_on_a_mac() {
        let rescan = |key, m| run(press(key, m), m, |i| rescan_pressed(i));
        assert!(rescan(Key::F5, Modifiers::NONE));
        assert!(!rescan(Key::R, Modifiers::NONE));
        let cmd = Modifiers { mac_cmd: true, command: true, ..Modifiers::NONE };
        assert_eq!(rescan(Key::R, cmd), MAC);
    }
}
