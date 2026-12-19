//! Keys by the name the page gives them (`KeyboardEvent.code`: "KeyA",
//! "ControlLeft"), which is where the key is rather than what it types, so a
//! shortcut works whatever the keyboard layouts on either side. Each has its
//! Windows virtual-key code and its macOS key code.

/// (code, Windows VK, Windows extended key, macOS key code, label)
pub const KEYS: &[(&str, u16, bool, u16, &str)] = &[
    ("KeyA", 0x41, false, 0x00, "A"),
    ("KeyB", 0x42, false, 0x0B, "B"),
    ("KeyC", 0x43, false, 0x08, "C"),
    ("KeyD", 0x44, false, 0x02, "D"),
    ("KeyE", 0x45, false, 0x0E, "E"),
    ("KeyF", 0x46, false, 0x03, "F"),
    ("KeyG", 0x47, false, 0x05, "G"),
    ("KeyH", 0x48, false, 0x04, "H"),
    ("KeyI", 0x49, false, 0x22, "I"),
    ("KeyJ", 0x4A, false, 0x26, "J"),
    ("KeyK", 0x4B, false, 0x28, "K"),
    ("KeyL", 0x4C, false, 0x25, "L"),
    ("KeyM", 0x4D, false, 0x2E, "M"),
    ("KeyN", 0x4E, false, 0x2D, "N"),
    ("KeyO", 0x4F, false, 0x1F, "O"),
    ("KeyP", 0x50, false, 0x23, "P"),
    ("KeyQ", 0x51, false, 0x0C, "Q"),
    ("KeyR", 0x52, false, 0x0F, "R"),
    ("KeyS", 0x53, false, 0x01, "S"),
    ("KeyT", 0x54, false, 0x11, "T"),
    ("KeyU", 0x55, false, 0x20, "U"),
    ("KeyV", 0x56, false, 0x09, "V"),
    ("KeyW", 0x57, false, 0x0D, "W"),
    ("KeyX", 0x58, false, 0x07, "X"),
    ("KeyY", 0x59, false, 0x10, "Y"),
    ("KeyZ", 0x5A, false, 0x06, "Z"),
    ("Digit0", 0x30, false, 0x1D, "0"),
    ("Digit1", 0x31, false, 0x12, "1"),
    ("Digit2", 0x32, false, 0x13, "2"),
    ("Digit3", 0x33, false, 0x14, "3"),
    ("Digit4", 0x34, false, 0x15, "4"),
    ("Digit5", 0x35, false, 0x17, "5"),
    ("Digit6", 0x36, false, 0x16, "6"),
    ("Digit7", 0x37, false, 0x1A, "7"),
    ("Digit8", 0x38, false, 0x1C, "8"),
    ("Digit9", 0x39, false, 0x19, "9"),
    ("F1", 0x70, false, 0x7A, "F1"),
    ("F2", 0x71, false, 0x78, "F2"),
    ("F3", 0x72, false, 0x63, "F3"),
    ("F4", 0x73, false, 0x76, "F4"),
    ("F5", 0x74, false, 0x60, "F5"),
    ("F6", 0x75, false, 0x61, "F6"),
    ("F7", 0x76, false, 0x62, "F7"),
    ("F8", 0x77, false, 0x64, "F8"),
    ("F9", 0x78, false, 0x65, "F9"),
    ("F10", 0x79, false, 0x6D, "F10"),
    ("F11", 0x7A, false, 0x67, "F11"),
    ("F12", 0x7B, false, 0x6F, "F12"),
    ("Escape", 0x1B, false, 0x35, "Esc"),
    ("Tab", 0x09, false, 0x30, "Tab"),
    ("CapsLock", 0x14, false, 0x39, "Caps Lock"),
    ("ShiftLeft", 0xA0, false, 0x38, "Shift"),
    ("ShiftRight", 0xA1, false, 0x3C, "Shift"),
    ("ControlLeft", 0xA2, false, 0x3B, "Ctrl"),
    ("ControlRight", 0xA3, true, 0x3E, "Ctrl"),
    ("AltLeft", 0xA4, false, 0x3A, "Alt"),
    ("AltRight", 0xA5, true, 0x3D, "Alt"),
    ("MetaLeft", 0x5B, true, 0x37, "Win"),
    ("MetaRight", 0x5C, true, 0x36, "Win"),
    ("ContextMenu", 0x5D, true, 0x6E, "Menu"),
    ("Space", 0x20, false, 0x31, "Space"),
    ("Enter", 0x0D, false, 0x24, "Enter"),
    ("Backspace", 0x08, false, 0x33, "Backspace"),
    ("Delete", 0x2E, true, 0x75, "Delete"),
    ("Insert", 0x2D, true, 0x72, "Insert"),
    ("Home", 0x24, true, 0x73, "Home"),
    ("End", 0x23, true, 0x77, "End"),
    ("PageUp", 0x21, true, 0x74, "Page Up"),
    ("PageDown", 0x22, true, 0x79, "Page Down"),
    ("ArrowLeft", 0x25, true, 0x7B, "Left"),
    ("ArrowUp", 0x26, true, 0x7E, "Up"),
    ("ArrowRight", 0x27, true, 0x7C, "Right"),
    ("ArrowDown", 0x28, true, 0x7D, "Down"),
    ("PrintScreen", 0x2C, true, 0x69, "Print Screen"),
    ("ScrollLock", 0x91, false, 0x6B, "Scroll Lock"),
    ("Pause", 0x13, false, 0x71, "Pause"),
    ("NumLock", 0x90, true, 0x47, "Num Lock"),
    ("Numpad0", 0x60, false, 0x52, "Num 0"),
    ("Numpad1", 0x61, false, 0x53, "Num 1"),
    ("Numpad2", 0x62, false, 0x54, "Num 2"),
    ("Numpad3", 0x63, false, 0x55, "Num 3"),
    ("Numpad4", 0x64, false, 0x56, "Num 4"),
    ("Numpad5", 0x65, false, 0x57, "Num 5"),
    ("Numpad6", 0x66, false, 0x58, "Num 6"),
    ("Numpad7", 0x67, false, 0x59, "Num 7"),
    ("Numpad8", 0x68, false, 0x5B, "Num 8"),
    ("Numpad9", 0x69, false, 0x5C, "Num 9"),
    ("NumpadMultiply", 0x6A, false, 0x43, "Num *"),
    ("NumpadAdd", 0x6B, false, 0x45, "Num +"),
    ("NumpadSubtract", 0x6D, false, 0x4E, "Num -"),
    ("NumpadDecimal", 0x6E, false, 0x41, "Num ."),
    ("NumpadDivide", 0x6F, true, 0x4B, "Num /"),
    ("NumpadEnter", 0x0D, true, 0x4C, "Num Enter"),
    ("Minus", 0xBD, false, 0x1B, "-"),
    ("Equal", 0xBB, false, 0x18, "="),
    ("BracketLeft", 0xDB, false, 0x21, "["),
    ("BracketRight", 0xDD, false, 0x1E, "]"),
    ("Backslash", 0xDC, false, 0x2A, "\\"),
    ("Semicolon", 0xBA, false, 0x29, ";"),
    ("Quote", 0xDE, false, 0x27, "'"),
    ("Backquote", 0xC0, false, 0x32, "`"),
    ("Comma", 0xBC, false, 0x2B, ","),
    ("Period", 0xBE, false, 0x2F, "."),
    ("Slash", 0xBF, false, 0x2C, "/"),
    ("IntlBackslash", 0xE2, false, 0x0A, "\\"),
];

/// The four modifiers, as a stop shortcut names them (either side's key counts).
pub const MODS: &[&str] = &["Ctrl", "Shift", "Alt", "Meta"];

pub fn find(code: &str) -> Option<&'static (&'static str, u16, bool, u16, &'static str)> {
    KEYS.iter().find(|k| k.0 == code)
}

/// A key's code as a stop shortcut holds it: "Ctrl" for either Control key, and so on.
pub fn generic(code: &str) -> &str {
    match code {
        "ControlLeft" | "ControlRight" | "Ctrl" => "Ctrl",
        "ShiftLeft" | "ShiftRight" | "Shift" => "Shift",
        "AltLeft" | "AltRight" | "Alt" => "Alt",
        "MetaLeft" | "MetaRight" | "Meta" => "Meta",
        other => other,
    }
}

/// Windows: the code for a virtual key from a keyboard hook (left and right
/// modifiers come apart there; Enter and Num Enter share one, which doesn't
/// matter for a shortcut).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn from_vk(vk: u16) -> Option<&'static str> {
    match vk {
        0x10 => Some("ShiftLeft"),
        0x11 => Some("ControlLeft"),
        0x12 => Some("AltLeft"),
        _ => KEYS.iter().find(|k| k.1 == vk).map(|k| k.0),
    }
}

/// macOS: the code for a key code from an event tap.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn from_mac(kc: u16) -> Option<&'static str> {
    KEYS.iter().find(|k| k.3 == kc).map(|k| k.0)
}

/// A stop shortcut, cleaned: known keys only, modifiers first and generic,
/// no repeats, at least one key that isn't a modifier, at most four keys.
pub fn clean_combo(keys: &[String]) -> Option<Vec<String>> {
    let mut mods: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for k in keys {
        let g = generic(k);
        if MODS.contains(&g) {
            if !mods.iter().any(|m| m == g) {
                mods.push(g.to_string());
            }
        } else if find(g).is_some() {
            if !rest.iter().any(|m| m == g) {
                rest.push(g.to_string());
            }
        } else {
            return None;
        }
    }
    if rest.is_empty() || mods.len() + rest.len() > 4 {
        return None;
    }
    mods.sort_by_key(|m| MODS.iter().position(|x| x == m));
    mods.extend(rest);
    Some(mods)
}

/// "Ctrl + Shift + Y" (⌃ ⇧ and so on are left to the page on a Mac: it gets the OS).
pub fn label(combo: &[String], mac: bool) -> String {
    combo
        .iter()
        .map(|k| match (k.as_str(), mac) {
            ("Ctrl", true) => "Control".to_string(),
            ("Alt", true) => "Option".to_string(),
            ("Meta", true) => "Command".to_string(),
            ("Meta", false) => "Win".to_string(),
            (k, _) => find(k).map(|f| f.4.to_string()).unwrap_or_else(|| k.to_string()),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
/// Is the shortcut held now? `down` holds the codes of the keys held (generic or not).
pub fn combo_held(combo: &[String], down: &[&str]) -> bool {
    !combo.is_empty() && combo.iter().all(|k| down.iter().any(|d| generic(d) == k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_unique_and_complete() {
        for (i, k) in KEYS.iter().enumerate() {
            assert!(KEYS[..i].iter().all(|o| o.0 != k.0), "{} twice", k.0);
            assert!(KEYS[..i].iter().all(|o| o.3 != k.3), "mac code of {} twice", k.0);
        }
        assert_eq!(from_vk(0xA2), Some("ControlLeft"));
        assert_eq!(from_vk(0x11), Some("ControlLeft"));
        assert_eq!(from_mac(0x08), Some("KeyC"));
    }

    #[test]
    fn combos_are_cleaned() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(clean_combo(&s(&["KeyY", "ShiftLeft", "ControlRight"])), Some(s(&["Ctrl", "Shift", "KeyY"])));
        assert_eq!(clean_combo(&s(&["Ctrl", "KeyC"])), Some(s(&["Ctrl", "KeyC"])));
        assert_eq!(clean_combo(&s(&["Ctrl", "Shift"])), None, "needs a key that isn't a modifier");
        assert_eq!(clean_combo(&s(&["Ctrl", "Nope"])), None);
        assert_eq!(clean_combo(&s(&["Ctrl", "Shift", "Alt", "Meta", "KeyQ"])), None, "at most four");
        assert_eq!(label(&s(&["Ctrl", "Shift", "KeyY"]), false), "Ctrl + Shift + Y");
        assert_eq!(label(&s(&["Meta", "Escape"]), true), "Command + Esc");
        assert!(combo_held(&s(&["Ctrl", "KeyC"]), &["ControlRight", "KeyC"]));
        assert!(!combo_held(&s(&["Ctrl", "Shift", "KeyY"]), &["ControlLeft", "KeyY"]));
    }
}
