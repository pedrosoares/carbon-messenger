//! Push-to-talk (ticket #26).
//!
//! The bound key is captured with the `global-hotkey` crate, which registers a
//! system-wide hotkey: the key works while the app is not focused, so users in
//! a game can talk without alt-tabbing.
//!
//! Platform notes:
//! - Windows: global hotkeys are registered with `RegisterHotKey` and work
//!   regardless of which window has focus.
//! - Linux X11: global hotkeys are registered with the X11 grab API and work
//!   while other windows have focus.
//! - Linux Wayland: the compositor does not expose a global hotkey API, so
//!   registration fails. The app detects this and says so in the UI; push-to-talk
//!   then only works while the Carbonis window is focused (the app also watches
//!   its own key events as a fallback).

use crate::voice::PttControl;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Whether the current session runs under a Wayland compositor.
///
/// Wayland has no global hotkey API, so [`PttHotkeys::new`] fails there. This
/// check is only used to word the UI message; the registration error itself is
/// what the UI shows.
pub fn is_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("XDG_SESSION_TYPE").is_some_and(|v| v == "wayland")
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// The system-wide hotkey registration for the push-to-talk key.
///
/// Wraps the `global-hotkey` manager. The id of the registered hotkey is kept
/// in an atomic so the event-loop thread knows which events belong to it.
pub struct PttHotkeys {
    manager: global_hotkey::GlobalHotKeyManager,
    /// The currently registered hotkey, kept so it can be unregistered when
    /// the binding changes.
    current: Option<HotKey>,
    current_id: Arc<AtomicU32>,
}

/// The message shown when the platform cannot register global hotkeys.
///
/// On Linux the `global-hotkey` crate registers hotkeys through X11, which
/// needs an X11 display (`$DISPLAY`). A pure Wayland session has none, so
/// global hotkeys are unavailable there. Returns `Some(message)` when they are
/// not available, `None` when they are.
fn global_hotkey_unavailable(display: Option<std::ffi::OsString>) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        if display.is_none() {
            return Some(
                "global hotkeys are not available: no X11 display (Wayland does not \
                 allow global hotkeys)"
                    .to_string(),
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = display;
    }
    None
}

impl PttHotkeys {
    /// Creates the manager.
    ///
    /// On Linux the `global-hotkey` crate registers hotkeys through X11. In a
    /// pure Wayland session there is no X11 display, so the crate's background
    /// thread cannot connect and every later registration would block forever.
    /// This returns an error in that case so the UI can explain that global
    /// hotkeys are unavailable, instead of hanging.
    pub fn new() -> Result<Self, String> {
        // The crate connects to X11 using $DISPLAY; without it there is no way
        // to register a system-wide hotkey on Linux.
        if let Some(msg) = global_hotkey_unavailable(std::env::var_os("DISPLAY")) {
            return Err(msg);
        }

        let manager = global_hotkey::GlobalHotKeyManager::new()
            .map_err(|e| format!("global hotkey registration is not available: {e}"))?;
        Ok(Self {
            manager,
            current: None,
            current_id: Arc::new(AtomicU32::new(0)),
        })
    }

    /// The id of the currently registered hotkey, shared with the event loop.
    pub fn current_id(&self) -> Arc<AtomicU32> {
        self.current_id.clone()
    }

    /// Registers `hotkey` as the push-to-talk key, replacing any previous one.
    pub fn set_key(&mut self, hotkey: HotKey) -> Result<(), String> {
        // Unregister the previous binding first, so the old key stops firing.
        if let Some(old) = self.current.take() {
            let _ = self.manager.unregister(old);
        }
        self.current_id.store(hotkey.id(), Ordering::SeqCst);
        self.manager
            .register(hotkey)
            .map_err(|e| format!("could not register the key: {e}"))?;
        self.current = Some(hotkey);
        Ok(())
    }

    /// Removes the current registration, if any.
    pub fn clear(&mut self) {
        if let Some(old) = self.current.take() {
            let _ = self.manager.unregister(old);
        }
        self.current_id.store(0, Ordering::SeqCst);
    }
}

/// Drains global hotkey events and forwards them to the push-to-talk control.
///
/// Runs on its own thread for the lifetime of the app. Only events whose id
/// matches the currently registered hotkey are applied, so a stale event for a
/// previous binding cannot toggle the microphone.
pub fn spawn_event_loop(control: PttControl, current_id: Arc<AtomicU32>) {
    std::thread::spawn(move || {
        while let Ok(event) = global_hotkey::GlobalHotKeyEvent::receiver().recv() {
            if event.id() != current_id.load(Ordering::SeqCst) {
                continue;
            }
            match event.state() {
                global_hotkey::HotKeyState::Pressed => control.set_pressed(true),
                global_hotkey::HotKeyState::Released => control.set_pressed(false),
            }
        }
    });
}

/// Maps an egui key to the physical key code used by the hotkey registration.
///
/// Returns `None` for keys that have no physical counterpart (egui's Copy,
/// Cut and Paste are command combinations, not keys) or for keys the hotkey
/// crate does not know.
pub fn egui_key_to_code(key: egui::Key) -> Option<Code> {
    use egui::Key as K;
    Some(match key {
        K::ArrowDown => Code::ArrowDown,
        K::ArrowLeft => Code::ArrowLeft,
        K::ArrowRight => Code::ArrowRight,
        K::ArrowUp => Code::ArrowUp,
        K::Escape => Code::Escape,
        K::Tab => Code::Tab,
        K::Backspace => Code::Backspace,
        K::Enter => Code::Enter,
        K::Space => Code::Space,
        K::Insert => Code::Insert,
        K::Delete => Code::Delete,
        K::Home => Code::Home,
        K::End => Code::End,
        K::PageUp => Code::PageUp,
        K::PageDown => Code::PageDown,
        K::Backtick => Code::Backquote,
        K::Minus => Code::Minus,
        K::Equals => Code::Equal,
        K::Plus => Code::Equal,
        K::Backslash => Code::Backslash,
        K::Colon => Code::Semicolon,
        K::Quote => Code::Quote,
        K::Semicolon => Code::Semicolon,
        K::Slash => Code::Slash,
        K::Questionmark => Code::Slash,
        K::Comma => Code::Comma,
        K::Period => Code::Period,
        K::Num0 => Code::Digit0,
        K::Num1 => Code::Digit1,
        K::Num2 => Code::Digit2,
        K::Num3 => Code::Digit3,
        K::Num4 => Code::Digit4,
        K::Num5 => Code::Digit5,
        K::Num6 => Code::Digit6,
        K::Num7 => Code::Digit7,
        K::Num8 => Code::Digit8,
        K::Num9 => Code::Digit9,
        K::A => Code::KeyA,
        K::B => Code::KeyB,
        K::C => Code::KeyC,
        K::D => Code::KeyD,
        K::E => Code::KeyE,
        K::F => Code::KeyF,
        K::G => Code::KeyG,
        K::H => Code::KeyH,
        K::I => Code::KeyI,
        K::J => Code::KeyJ,
        K::K => Code::KeyK,
        K::L => Code::KeyL,
        K::M => Code::KeyM,
        K::N => Code::KeyN,
        K::O => Code::KeyO,
        K::P => Code::KeyP,
        K::Q => Code::KeyQ,
        K::R => Code::KeyR,
        K::S => Code::KeyS,
        K::T => Code::KeyT,
        K::U => Code::KeyU,
        K::V => Code::KeyV,
        K::W => Code::KeyW,
        K::X => Code::KeyX,
        K::Y => Code::KeyY,
        K::Z => Code::KeyZ,
        K::F1 => Code::F1,
        K::F2 => Code::F2,
        K::F3 => Code::F3,
        K::F4 => Code::F4,
        K::F5 => Code::F5,
        K::F6 => Code::F6,
        K::F7 => Code::F7,
        K::F8 => Code::F8,
        K::F9 => Code::F9,
        K::F10 => Code::F10,
        K::F11 => Code::F11,
        K::F12 => Code::F12,
        K::F13 => Code::F13,
        K::F14 => Code::F14,
        K::F15 => Code::F15,
        K::F16 => Code::F16,
        K::F17 => Code::F17,
        K::F18 => Code::F18,
        K::F19 => Code::F19,
        K::F20 => Code::F20,
        K::F21 => Code::F21,
        K::F22 => Code::F22,
        K::F23 => Code::F23,
        K::F24 => Code::F24,
        K::F25 => Code::F25,
        K::F26 => Code::F26,
        K::F27 => Code::F27,
        K::F28 => Code::F28,
        K::F29 => Code::F29,
        K::F30 => Code::F30,
        K::F31 => Code::F31,
        K::F32 => Code::F32,
        K::F33 => Code::F33,
        K::F34 => Code::F34,
        K::F35 => Code::F35,
        K::MediaPlayPause => Code::MediaPlayPause,
        K::MediaStop => Code::MediaStop,
        K::MediaTrackNext => Code::MediaTrackNext,
        K::MediaTrackPrevious => Code::MediaTrackPrevious,
        K::AudioVolumeDown => Code::AudioVolumeDown,
        K::AudioVolumeMute => Code::AudioVolumeMute,
        K::AudioVolumeUp => Code::AudioVolumeUp,
        K::LaunchApp1 => Code::LaunchApp1,
        K::LaunchApp2 => Code::LaunchApp2,
        K::LaunchMail => Code::LaunchMail,
        K::ShiftLeft => Code::ShiftLeft,
        K::ShiftRight => Code::ShiftRight,
        K::ControlLeft => Code::ControlLeft,
        K::ControlRight => Code::ControlRight,
        K::AltLeft => Code::AltLeft,
        K::AltRight => Code::AltRight,
        K::SuperLeft => Code::MetaLeft,
        K::SuperRight => Code::MetaRight,
        K::CapsLock => Code::CapsLock,
        K::NumLock => Code::NumLock,
        K::ScrollLock => Code::ScrollLock,
        K::PrintScreen => Code::PrintScreen,
        K::Pause => Code::Pause,
        K::Menu => Code::ContextMenu,
        K::Fn => Code::Fn,
        K::Eject => Code::Eject,
        K::Help => Code::Help,
        K::Power => Code::Power,
        K::Sleep => Code::Sleep,
        K::BrowserBack => Code::BrowserBack,
        K::BrowserFavorites => Code::BrowserFavorites,
        K::BrowserForward => Code::BrowserForward,
        K::BrowserHome => Code::BrowserHome,
        K::BrowserRefresh => Code::BrowserRefresh,
        K::BrowserSearch => Code::BrowserSearch,
        K::BrowserStop => Code::BrowserStop,
        K::IntlBackslash => Code::IntlBackslash,
        // egui's command combinations and keys without a physical counterpart
        // cannot be bound.
        K::Copy | K::Cut | K::Paste | K::Clear => return None,
        _ => return None,
    })
}

/// Whether `key` is a bare modifier, which cannot be a push-to-talk key on its
/// own (the user must press a real key together with it).
pub fn is_modifier_key(key: egui::Key) -> bool {
    matches!(
        key,
        egui::Key::ShiftLeft
            | egui::Key::ShiftRight
            | egui::Key::ControlLeft
            | egui::Key::ControlRight
            | egui::Key::AltLeft
            | egui::Key::AltRight
            | egui::Key::SuperLeft
            | egui::Key::SuperRight
    )
}

/// Converts egui's modifier state to the hotkey crate's modifier set.
pub fn egui_modifiers(mods: egui::Modifiers) -> Option<Modifiers> {
    let mut out = Modifiers::empty();
    if mods.shift {
        out |= Modifiers::SHIFT;
    }
    if mods.ctrl {
        out |= Modifiers::CONTROL;
    }
    if mods.alt {
        out |= Modifiers::ALT;
    }
    if mods.command && !mods.ctrl {
        // egui's `command` is Ctrl on Windows/Linux and Cmd on macOS; the
        // hotkey crate has no separate Meta flag for the fallback path, and
        // the global registration uses the same mapping.
        out |= Modifiers::META;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Formats a stored hotkey string for display, e.g. `control+KeyB` becomes
/// `Ctrl + B`. Falls back to the raw string when it cannot be parsed.
pub fn format_hotkey(stored: &str) -> String {
    let Ok(hotkey) = stored.parse::<HotKey>() else {
        return stored.to_string();
    };
    let mut parts = Vec::new();
    if hotkey.mods.contains(Modifiers::SHIFT) {
        parts.push("Shift");
    }
    if hotkey.mods.contains(Modifiers::CONTROL) {
        parts.push("Ctrl");
    }
    if hotkey.mods.contains(Modifiers::ALT) {
        parts.push("Alt");
    }
    if hotkey.mods.contains(Modifiers::META) {
        parts.push("Meta");
    }
    parts.push(key_code_label(hotkey.key));
    parts.join(" + ")
}

/// A short human label for a physical key code.
pub fn key_code_label(code: Code) -> &'static str {
    match code {
        Code::KeyA => "A",
        Code::KeyB => "B",
        Code::KeyC => "C",
        Code::KeyD => "D",
        Code::KeyE => "E",
        Code::KeyF => "F",
        Code::KeyG => "G",
        Code::KeyH => "H",
        Code::KeyI => "I",
        Code::KeyJ => "J",
        Code::KeyK => "K",
        Code::KeyL => "L",
        Code::KeyM => "M",
        Code::KeyN => "N",
        Code::KeyO => "O",
        Code::KeyP => "P",
        Code::KeyQ => "Q",
        Code::KeyR => "R",
        Code::KeyS => "S",
        Code::KeyT => "T",
        Code::KeyU => "U",
        Code::KeyV => "V",
        Code::KeyW => "W",
        Code::KeyX => "X",
        Code::KeyY => "Y",
        Code::KeyZ => "Z",
        Code::Digit0 => "0",
        Code::Digit1 => "1",
        Code::Digit2 => "2",
        Code::Digit3 => "3",
        Code::Digit4 => "4",
        Code::Digit5 => "5",
        Code::Digit6 => "6",
        Code::Digit7 => "7",
        Code::Digit8 => "8",
        Code::Digit9 => "9",
        Code::Escape => "Esc",
        Code::Space => "Space",
        Code::Tab => "Tab",
        Code::Enter => "Enter",
        Code::Backspace => "Backspace",
        Code::Insert => "Insert",
        Code::Delete => "Delete",
        Code::Home => "Home",
        Code::End => "End",
        Code::PageUp => "Page Up",
        Code::PageDown => "Page Down",
        Code::ArrowUp => "Up",
        Code::ArrowDown => "Down",
        Code::ArrowLeft => "Left",
        Code::ArrowRight => "Right",
        Code::Minus => "-",
        Code::Equal => "=",
        Code::Backslash => "\\",
        Code::Semicolon => ";",
        Code::Quote => "'",
        Code::Slash => "/",
        Code::Comma => ",",
        Code::Period => ".",
        Code::Backquote => "`",
        Code::BracketLeft => "[",
        Code::BracketRight => "]",
        Code::F1 => "F1",
        Code::F2 => "F2",
        Code::F3 => "F3",
        Code::F4 => "F4",
        Code::F5 => "F5",
        Code::F6 => "F6",
        Code::F7 => "F7",
        Code::F8 => "F8",
        Code::F9 => "F9",
        Code::F10 => "F10",
        Code::F11 => "F11",
        Code::F12 => "F12",
        Code::ShiftLeft => "Left Shift",
        Code::ShiftRight => "Right Shift",
        Code::ControlLeft => "Left Ctrl",
        Code::ControlRight => "Right Ctrl",
        Code::AltLeft => "Left Alt",
        Code::AltRight => "Left Alt",
        Code::MetaLeft => "Meta",
        Code::MetaRight => "Meta",
        _ => "Key",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letters_and_digits() {
        assert_eq!(egui_key_to_code(egui::Key::B), Some(Code::KeyB));
        assert_eq!(egui_key_to_code(egui::Key::Num7), Some(Code::Digit7));
        assert_eq!(egui_key_to_code(egui::Key::Space), Some(Code::Space));
    }

    #[test]
    fn command_keys_are_not_bindable() {
        assert_eq!(egui_key_to_code(egui::Key::Copy), None);
        assert_eq!(egui_key_to_code(egui::Key::Paste), None);
    }

    #[test]
    fn modifiers_are_recognised() {
        assert!(is_modifier_key(egui::Key::ShiftLeft));
        assert!(is_modifier_key(egui::Key::ControlRight));
        assert!(!is_modifier_key(egui::Key::B));
    }

    #[test]
    fn egui_modifiers_convert() {
        let mods = egui::Modifiers {
            shift: true,
            ctrl: true,
            ..Default::default()
        };
        let converted = egui_modifiers(mods).unwrap();
        assert!(converted.contains(Modifiers::SHIFT));
        assert!(converted.contains(Modifiers::CONTROL));
        assert!(!converted.contains(Modifiers::ALT));
    }

    #[test]
    fn stored_hotkey_round_trips() {
        let hotkey = HotKey::new(Some(Modifiers::CONTROL), Code::KeyB);
        let stored = hotkey.to_string();
        assert_eq!(stored, "control+KeyB");
        let parsed: HotKey = stored.parse().unwrap();
        assert_eq!(parsed.key, Code::KeyB);
        assert!(parsed.mods.contains(Modifiers::CONTROL));
        assert_eq!(format_hotkey(&stored), "Ctrl + B");
    }

    #[test]
    fn unparseable_hotkey_shows_raw() {
        assert_eq!(format_hotkey("not-a-hotkey"), "not-a-hotkey");
    }

    #[test]
    fn wayland_without_x11_display_has_no_global_hotkeys() {
        // On Linux a missing $DISPLAY (a pure Wayland session) means global
        // hotkeys are unavailable; with one they are.
        #[cfg(target_os = "linux")]
        {
            assert!(global_hotkey_unavailable(None).is_some());
            assert!(
                global_hotkey_unavailable(Some(std::ffi::OsString::from(":0"))).is_none(),
                "an X11 display must allow global hotkeys"
            );
        }
    }
}
