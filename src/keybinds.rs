//! Keybinds that work from any app: push to talk, toggle mute, toggle deafen.
//!
//! A game is usually in front when these are pressed, so Portside watches
//! the keyboard and mouse buttons system-wide while at least one keybind is
//! set: a low-level hook on Windows, a listen-only event tap on macOS (which
//! asks once for Input Monitoring). Both only listen: every key still goes on
//! to the app in front, nothing is put into any game, and keys typed by
//! remote control never count. With no keybinds set, nothing is watched.
//!
//! Push to talk needs to know when the key is let go, which the OS's
//! ordinary hotkeys can't tell, so all three use the same watcher.
//!
//! Keys are named by where they are (`KeyboardEvent.code`, see
//! [`crate::remote::keys`]), so a keybind holds across keyboard layouts.
//! Mouse buttons are "Mouse3" (middle), "Mouse4" and "Mouse5" (the side buttons).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tao::event_loop::EventLoopProxy;

use crate::remote::keys;
use crate::UserEvent;

/// The mouse buttons a keybind can use, with their labels.
pub const MOUSE: &[(&str, &str)] = &[("Mouse3", "Middle mouse"), ("Mouse4", "Mouse 4"), ("Mouse5", "Mouse 5")];

/// Whether this OS can watch keys system-wide.
pub const SUPPORTED: bool = cfg!(any(windows, target_os = "macos"));
const MAC: bool = cfg!(target_os = "macos");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    PttDown,
    PttUp,
    Mute,
    Deafen,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    /// Hold to talk (with Push to talk switched on in Voice).
    pub ptt: Vec<String>,
    pub mute: Vec<String>,
    pub deafen: Vec<String>,
}

impl Config {
    fn any(&self) -> bool {
        !self.ptt.is_empty() || !self.mute.is_empty() || !self.deafen.is_empty()
    }

    fn get(&self, which: &str) -> Option<&Vec<String>> {
        match which {
            "ptt" => Some(&self.ptt),
            "mute" => Some(&self.mute),
            "deafen" => Some(&self.deafen),
            _ => None,
        }
    }

    fn set(&mut self, which: &str, keys: Vec<String>) {
        match which {
            "ptt" => self.ptt = keys,
            "mute" => self.mute = keys,
            "deafen" => self.deafen = keys,
            _ => {}
        }
    }

    /// Drops anything that isn't a valid keybind (an old or edited file).
    fn checked(mut self) -> Config {
        for w in ["ptt", "mute", "deafen"] {
            let k = self.get(w).cloned().unwrap_or_default();
            self.set(w, if k.is_empty() { k } else { clean(&k).unwrap_or_default() });
        }
        self
    }
}

fn is_mouse(k: &str) -> bool {
    MOUSE.iter().any(|(m, _)| *m == k)
}

/// A keybind, cleaned: modifiers first and generic ("Ctrl" for either Ctrl
/// key), then at most one other key or mouse button; at most four in all.
/// A modifier on its own is fine (hold Alt to talk).
pub fn clean(combo: &[String]) -> Option<Vec<String>> {
    let mut mods: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for k in combo {
        let g = keys::generic(k);
        if keys::MODS.contains(&g) {
            if !mods.iter().any(|m| m == g) {
                mods.push(g.to_string());
            }
        } else if keys::find(g).is_some() || is_mouse(g) {
            if !rest.iter().any(|m| m == g) {
                rest.push(g.to_string());
            }
        } else {
            return None;
        }
    }
    if rest.len() > 1 || mods.is_empty() && rest.is_empty() || mods.len() + rest.len() > 4 {
        return None;
    }
    mods.sort_by_key(|m| keys::MODS.iter().position(|x| x == m));
    mods.extend(rest);
    Some(mods)
}

/// "Ctrl + M", "Mouse 4".
pub fn label(combo: &[String], mac: bool) -> String {
    combo
        .iter()
        .map(|k| match MOUSE.iter().find(|(m, _)| m == k) {
            Some((_, l)) => l.to_string(),
            None => keys::label(std::slice::from_ref(k), mac),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Turns presses and releases into actions. Shared by both OSes' watchers.
#[derive(Default)]
#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
pub struct Matcher {
    config: Config,
    /// Keys and buttons held now, by code.
    down: Vec<&'static str>,
    talking: bool,
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
impl Matcher {
    pub fn new(config: Config) -> Matcher {
        Matcher { config, ..Matcher::default() }
    }

    pub fn uses_mouse(&self) -> bool {
        [&self.config.ptt, &self.config.mute, &self.config.deafen].iter().any(|c| c.iter().any(|k| is_mouse(k)))
    }

    /// Forgets keys the OS says are up now. A key let go while Portside
    /// couldn't see it (an admin window in front, the lock screen, Alt+Tab
    /// eating it) would otherwise stay "held", and every later press of it
    /// would look like the key repeating, so its keybind would never fire.
    pub fn forget_released(&mut self, held: impl Fn(&str) -> bool) -> Vec<Action> {
        self.down.retain(|d| held(d));
        if self.talking && !keys::combo_held(&self.config.ptt, &self.down) {
            self.talking = false;
            return vec![Action::PttUp];
        }
        Vec::new()
    }

    /// A key or button went down (true) or up: what that does.
    pub fn key(&mut self, name: &'static str, down: bool) -> Vec<Action> {
        let mut out = Vec::new();
        if down {
            if self.down.contains(&name) {
                return out; // held, repeating
            }
            self.down.push(name);
            let g = keys::generic(name);
            for (combo, act) in [(&self.config.mute, Action::Mute), (&self.config.deafen, Action::Deafen)] {
                // Only the key that completes it, so holding Ctrl doesn't fire Ctrl + M twice.
                if keys::combo_held(combo, &self.down) && combo.iter().any(|c| c == g) {
                    out.push(act);
                }
            }
            if !self.talking && keys::combo_held(&self.config.ptt, &self.down) {
                self.talking = true;
                out.push(Action::PttDown);
            }
        } else {
            // A modifier's flag going off lets go of either side's key.
            let g = keys::generic(name);
            self.down.retain(|d| if keys::MODS.contains(&g) { keys::generic(d) != g } else { *d != name });
            if self.talking && !keys::combo_held(&self.config.ptt, &self.down) {
                self.talking = false;
                out.push(Action::PttUp);
            }
        }
        out
    }
}

/// The keybinds, and the watcher while any is set.
pub struct Keybinds {
    pub config: Config,
    watch: Option<os::Watch>,
    error: String,
    proxy: EventLoopProxy<UserEvent>,
}

fn load() -> Config {
    if cfg!(test) {
        return Config::default();
    }
    serde_json::from_value::<Config>(crate::prefs::load("keybinds")).unwrap_or_default().checked()
}

impl Keybinds {
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Keybinds {
        let mut k = Keybinds { config: load(), watch: None, error: String::new(), proxy };
        k.apply();
        k
    }

    /// Starts, restarts or stops the watcher to match the keybinds.
    fn apply(&mut self) {
        self.watch = None;
        self.error.clear();
        if !self.config.any() || !SUPPORTED {
            return;
        }
        let proxy = self.proxy.clone();
        match os::Watch::start(Matcher::new(self.config.clone()), Box::new(move |a| {
            let _ = proxy.send_event(UserEvent::Keybind(a));
        })) {
            Ok(w) => self.watch = Some(w),
            Err(e) => self.error = e,
        }
    }

    /// `keys.*` commands from the main page.
    pub fn on_page(&mut self, msg: &Value) {
        match msg["cmd"].as_str().unwrap_or("") {
            // {which: "ptt"|"mute"|"deafen", keys: [...]} ([] clears it).
            "keys.set" => {
                let which = msg["which"].as_str().unwrap_or("");
                if self.config.get(which).is_none() {
                    return;
                }
                let wanted: Vec<String> = msg["keys"].as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect()).unwrap_or_default();
                let keys = if wanted.is_empty() {
                    Vec::new()
                } else {
                    match clean(&wanted) {
                        Some(k) => k,
                        None => {
                            self.error = "Use one key or mouse button, with Ctrl, Shift, Alt or Win if you like.".into();
                            return;
                        }
                    }
                };
                if !keys.is_empty() {
                    if let Some(other) = ["ptt", "mute", "deafen"].into_iter().find(|w| *w != which && self.config.get(w) == Some(&keys)) {
                        self.error = format!("{} is already the key for {}.", label(&keys, MAC), name_of(other));
                        return;
                    }
                }
                self.config.set(which, keys);
                if !cfg!(test) {
                    crate::prefs::save("keybinds", json!(self.config));
                }
                self.apply();
            }
            "keys.permission" => {
                os::ask_permission();
                self.apply();
            }
            "keys.retry" => self.apply(),
            _ => {}
        }
    }

    pub fn page_json(&self) -> Value {
        let mac = MAC;
        let labels = |k: &Vec<String>| if k.is_empty() { Value::Null } else { json!(label(k, mac)) };
        json!({
            "type": "keybinds",
            "supported": SUPPORTED,
            "mac": mac,
            "config": self.config,
            "labels": { "ptt": labels(&self.config.ptt), "mute": labels(&self.config.mute), "deafen": labels(&self.config.deafen) },
            // Watching system-wide right now (false: only while Portside is in front).
            "global": self.watch.is_some(),
            "error": self.error,
            "needsPermission": MAC && self.config.any() && self.watch.is_none(),
        })
    }
}

fn name_of(which: &str) -> &'static str {
    match which {
        "ptt" => "push to talk",
        "mute" => "toggle mute",
        _ => "toggle deafen",
    }
}

// ------------------------------------------------------------------ Windows

#[cfg(windows)]
mod os {
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED,
        LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_QUIT,
        WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
    };

    use super::{keys, Action, Matcher};

    type Fire = Box<dyn Fn(Action) + Send>;
    static STATE: Mutex<Option<(Matcher, Fire)>> = Mutex::new(None);

    /// Is this key or button down now, as far as Windows knows? (In the hook,
    /// that's from before the event being handled.)
    fn held_now(name: &str) -> bool {
        let vk = match name {
            "Mouse3" => 0x04,
            "Mouse4" => 0x05,
            "Mouse5" => 0x06,
            n => match keys::find(n) {
                Some(k) => k.1 as i32,
                None => return true,
            },
        };
        unsafe { GetAsyncKeyState(vk) as u16 & 0x8000 != 0 }
    }

    fn feed(name: &'static str, down: bool) {
        if let Ok(mut s) = STATE.lock() {
            if let Some((m, fire)) = s.as_mut() {
                let mut acts = if down { m.forget_released(held_now) } else { Vec::new() };
                acts.extend(m.key(name, down));
                for a in acts {
                    fire(a);
                }
            }
        }
    }

    unsafe extern "system" fn keyboard(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let k = &*(lparam as *const KBDLLHOOKSTRUCT);
            // Keys typed by a program (remote control included) never count.
            if k.flags & LLKHF_INJECTED == 0 {
                if let Some(name) = keys::from_vk(k.vkCode as u16) {
                    match wparam as u32 {
                        WM_KEYDOWN | WM_SYSKEYDOWN => feed(name, true),
                        WM_KEYUP | WM_SYSKEYUP => feed(name, false),
                        _ => {}
                    }
                }
            }
        }
        // Only listening: the key always goes on.
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    unsafe extern "system" fn mouse(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 {
            let m = &*(lparam as *const MSLLHOOKSTRUCT);
            if m.flags & LLMHF_INJECTED == 0 {
                let x = (m.mouseData >> 16) & 0xFFFF;
                let side = if x == 1 { "Mouse4" } else { "Mouse5" };
                match wparam as u32 {
                    WM_MBUTTONDOWN => feed("Mouse3", true),
                    WM_MBUTTONUP => feed("Mouse3", false),
                    WM_XBUTTONDOWN => feed(side, true),
                    WM_XBUTTONUP => feed(side, false),
                    _ => {}
                }
            }
        }
        CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
    }

    pub struct Watch {
        thread: u32,
    }

    impl Watch {
        pub fn start(m: Matcher, fire: Fire) -> Result<Watch, String> {
            // The mouse is only watched when a keybind uses one of its buttons.
            let mouse_too = m.uses_mouse();
            *STATE.lock().unwrap() = Some((m, fire));
            let (tx, rx) = std::sync::mpsc::channel::<Result<u32, String>>();
            std::thread::Builder::new()
                .name("kc-keybinds".into())
                .spawn(move || unsafe {
                    // Low-level hooks are called on the thread that set them, which needs a message loop.
                    let module = GetModuleHandleW(std::ptr::null());
                    let kb = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), module, 0);
                    let ms = if mouse_too { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), module, 0) } else { std::ptr::null_mut() };
                    if kb.is_null() {
                        if !ms.is_null() {
                            UnhookWindowsHookEx(ms);
                        }
                        let _ = tx.send(Err("Windows didn't let Portside watch for your keybinds.".into()));
                        return;
                    }
                    let _ = tx.send(Ok(GetCurrentThreadId()));
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
                    UnhookWindowsHookEx(kb);
                    if !ms.is_null() {
                        UnhookWindowsHookEx(ms);
                    }
                })
                .map_err(|e| e.to_string())?;
            match rx.recv() {
                Ok(Ok(thread)) => Ok(Watch { thread }),
                Ok(Err(e)) => {
                    *STATE.lock().unwrap() = None;
                    Err(e)
                }
                Err(_) => {
                    *STATE.lock().unwrap() = None;
                    Err("Your keybinds couldn't be watched.".into())
                }
            }
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
            *STATE.lock().unwrap() = None;
        }
    }

    pub fn ask_permission() {}
}

// -------------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
mod os {
    use std::ffi::c_void;
    use std::sync::Mutex;

    use super::{keys, Action, Matcher};

    type Ref = *mut c_void;
    type TapCallback = extern "C" fn(proxy: Ref, ty: u32, event: Ref, info: Ref) -> Ref;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventTapCreate(tap: u32, place: u32, options: u32, mask: u64, callback: TapCallback, info: Ref) -> Ref;
        fn CGEventTapEnable(tap: Ref, enable: bool);
        fn CGEventGetIntegerValueField(event: Ref, field: u32) -> i64;
        fn CGEventGetFlags(event: Ref) -> u64;
        fn CGPreflightListenEventAccess() -> bool;
        fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
        fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
        fn CGRequestListenEventAccess() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: Ref;
        fn CFRelease(r: Ref);
        fn CFMachPortCreateRunLoopSource(alloc: Ref, port: Ref, order: isize) -> Ref;
        fn CFRunLoopGetCurrent() -> Ref;
        fn CFRunLoopAddSource(rl: Ref, source: Ref, mode: Ref);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: Ref);
        fn CFMachPortInvalidate(port: Ref);
    }

    const KEY_DOWN: u32 = 10;
    const KEY_UP: u32 = 11;
    const FLAGS_CHANGED: u32 = 12;
    const OTHER_DOWN: u32 = 25;
    const OTHER_UP: u32 = 26;
    const TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
    const TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;
    const MOUSE_BUTTON_NUMBER: u32 = 3;
    const KEYBOARD_KEYCODE: u32 = 9;
    const SOURCE_USER_DATA: u32 = 42;
    const SESSION_TAP: u32 = 1;
    const HEAD_INSERT: u32 = 0;
    const LISTEN_ONLY: u32 = 1;
    /// Marks what Portside's remote control posted.
    const MAGIC: i64 = 0x5053_5243;

    fn modifier_flag(code: &str) -> u64 {
        match keys::generic(code) {
            "Shift" => 0x2_0000,
            "Ctrl" => 0x4_0000,
            "Alt" => 0x8_0000,
            "Meta" => 0x10_0000,
            _ => 0,
        }
    }

    type Fire = Box<dyn Fn(Action) + Send>;
    struct State {
        m: Matcher,
        fire: Fire,
        tap: Ref,
    }
    unsafe impl Send for State {}
    static STATE: Mutex<Option<State>> = Mutex::new(None);

    /// Is this key or button down now, as macOS's hardware state has it?
    fn held_now(name: &str) -> bool {
        const HID_STATE: i32 = 1;
        match name {
            "Mouse3" => unsafe { CGEventSourceButtonState(HID_STATE, 2) },
            "Mouse4" => unsafe { CGEventSourceButtonState(HID_STATE, 3) },
            "Mouse5" => unsafe { CGEventSourceButtonState(HID_STATE, 4) },
            n => match keys::find(n) {
                Some(k) => unsafe { CGEventSourceKeyState(HID_STATE, k.3) },
                None => true,
            },
        }
    }

    extern "C" fn tapped(_proxy: Ref, ty: u32, event: Ref, _info: Ref) -> Ref {
        let Ok(mut guard) = STATE.lock() else { return event };
        let Some(s) = guard.as_mut() else { return event };
        if ty == TAP_DISABLED_TIMEOUT || ty == TAP_DISABLED_USER {
            unsafe { CGEventTapEnable(s.tap, true) };
            return event;
        }
        if unsafe { CGEventGetIntegerValueField(event, SOURCE_USER_DATA) } == MAGIC {
            return event;
        }
        // Keys let go while the tap couldn't see them don't stay held.
        let mut acts = if matches!(ty, KEY_DOWN | OTHER_DOWN) { s.m.forget_released(held_now) } else { Vec::new() };
        match ty {
            KEY_DOWN | KEY_UP => {
                let kc = unsafe { CGEventGetIntegerValueField(event, KEYBOARD_KEYCODE) } as u16;
                if let Some(name) = keys::from_mac(kc) {
                    acts.extend(s.m.key(name, ty == KEY_DOWN));
                }
            }
            FLAGS_CHANGED => {
                let kc = unsafe { CGEventGetIntegerValueField(event, KEYBOARD_KEYCODE) } as u16;
                if let Some(name) = keys::from_mac(kc) {
                    let flag = modifier_flag(name);
                    if flag != 0 {
                        acts.extend(s.m.key(name, unsafe { CGEventGetFlags(event) } & flag != 0));
                    }
                }
            }
            OTHER_DOWN | OTHER_UP => {
                let name = match unsafe { CGEventGetIntegerValueField(event, MOUSE_BUTTON_NUMBER) } {
                    2 => Some("Mouse3"),
                    3 => Some("Mouse4"),
                    4 => Some("Mouse5"),
                    _ => None,
                };
                if let Some(name) = name {
                    acts.extend(s.m.key(name, ty == OTHER_DOWN));
                }
            }
            _ => {}
        }
        for a in acts {
            (s.fire)(a);
        }
        event
    }

    pub struct Watch {
        run_loop: usize,
    }

    impl Watch {
        pub fn start(m: Matcher, fire: Fire) -> Result<Watch, String> {
            if !unsafe { CGPreflightListenEventAccess() } {
                return Err("Keybinds from other apps need Input Monitoring. Until it's on, they work while Portside is in front.".into());
            }
            *STATE.lock().unwrap() = Some(State { m, fire, tap: std::ptr::null_mut() });
            let (tx, rx) = std::sync::mpsc::channel::<Result<usize, String>>();
            std::thread::Builder::new()
                .name("kc-keybinds".into())
                .spawn(move || unsafe {
                    let mask = (1u64 << KEY_DOWN) | (1u64 << KEY_UP) | (1u64 << FLAGS_CHANGED) | (1u64 << OTHER_DOWN) | (1u64 << OTHER_UP);
                    let tap = CGEventTapCreate(SESSION_TAP, HEAD_INSERT, LISTEN_ONLY, mask, tapped, std::ptr::null_mut());
                    if tap.is_null() {
                        let _ = tx.send(Err("macOS didn't let Portside watch for your keybinds. Check Input Monitoring in System Settings.".into()));
                        return;
                    }
                    if let Ok(mut s) = STATE.lock() {
                        if let Some(s) = s.as_mut() {
                            s.tap = tap;
                        }
                    }
                    let src = CFMachPortCreateRunLoopSource(std::ptr::null_mut(), tap, 0);
                    let rl = CFRunLoopGetCurrent();
                    CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap, true);
                    let _ = tx.send(Ok(rl as usize));
                    CFRunLoopRun();
                    CGEventTapEnable(tap, false);
                    CFMachPortInvalidate(tap);
                    CFRelease(src);
                    CFRelease(tap);
                })
                .map_err(|e| e.to_string())?;
            match rx.recv() {
                Ok(Ok(run_loop)) => Ok(Watch { run_loop }),
                Ok(Err(e)) => {
                    *STATE.lock().unwrap() = None;
                    Err(e)
                }
                Err(_) => {
                    *STATE.lock().unwrap() = None;
                    Err("Your keybinds couldn't be watched.".into())
                }
            }
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            *STATE.lock().unwrap() = None;
            unsafe { CFRunLoopStop(self.run_loop as Ref) };
        }
    }

    /// macOS's own prompt for Input Monitoring, and its settings page.
    pub fn ask_permission() {
        unsafe {
            CGRequestListenEventAccess();
        }
        let _ = std::process::Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent").spawn();
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    use super::{Action, Matcher};

    pub struct Watch;

    impl Watch {
        pub fn start(_m: Matcher, _fire: Box<dyn Fn(Action) + Send>) -> Result<Watch, String> {
            Err("Keybinds from other apps work on Windows and macOS. Here they work while Portside is in front.".into())
        }
    }

    pub fn ask_permission() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn keybinds_are_cleaned_and_labelled() {
        assert_eq!(clean(&s(&["KeyM", "ControlRight"])), Some(s(&["Ctrl", "KeyM"])));
        assert_eq!(clean(&s(&["Mouse4"])), Some(s(&["Mouse4"])));
        assert_eq!(clean(&s(&["AltLeft"])), Some(s(&["Alt"])), "a modifier alone is fine for push to talk");
        assert_eq!(clean(&s(&["KeyM", "KeyN"])), None, "one key that isn't a modifier");
        assert_eq!(clean(&s(&["Nope"])), None);
        assert_eq!(clean(&s(&[])), None);
        assert_eq!(label(&s(&["Ctrl", "KeyM"]), false), "Ctrl + M");
        assert_eq!(label(&s(&["Shift", "Mouse5"]), true), "Shift + Mouse 5");
        // A saved file with junk in it keeps only what's valid.
        let c = Config { ptt: s(&["Mouse4"]), mute: s(&["Bogus"]), deafen: s(&[]) }.checked();
        assert_eq!(c, Config { ptt: s(&["Mouse4"]), mute: Vec::new(), deafen: Vec::new() });
    }

    #[test]
    fn presses_become_actions() {
        let mut m = Matcher::new(Config { ptt: s(&["Mouse4"]), mute: s(&["Ctrl", "KeyM"]), deafen: s(&["Alt"]) });
        // Push to talk: down while held, up when let go; repeats don't count.
        assert_eq!(m.key("Mouse4", true), vec![Action::PttDown]);
        assert_eq!(m.key("Mouse4", true), vec![]);
        assert_eq!(m.key("Mouse4", false), vec![Action::PttUp]);
        // Toggle mute fires once, on the key that completes it.
        assert_eq!(m.key("ControlLeft", true), vec![]);
        assert_eq!(m.key("KeyM", true), vec![Action::Mute]);
        assert_eq!(m.key("KeyM", true), vec![], "held");
        assert_eq!(m.key("KeyM", false), vec![]);
        assert_eq!(m.key("ControlLeft", false), vec![]);
        assert_eq!(m.key("KeyM", true), vec![], "M alone isn't Ctrl + M");
        m.key("KeyM", false);
        // A modifier on its own.
        assert_eq!(m.key("AltRight", true), vec![Action::Deafen]);
        assert_eq!(m.key("AltRight", false), vec![]);
        assert!(m.uses_mouse());
        assert!(!Matcher::new(Config { mute: s(&["KeyM"]), ..Config::default() }).uses_mouse());

        // A key whose release was missed doesn't block its keybind for good.
        let mut m = Matcher::new(Config { mute: s(&["F8"]), ptt: s(&["Mouse4"]), ..Config::default() });
        assert_eq!(m.key("F8", true), vec![Action::Mute]);
        assert_eq!(m.key("F8", true), vec![], "a held key repeating isn't another press");
        assert_eq!(m.key("Mouse4", true), vec![Action::PttDown]);
        // F8 and Mouse 4 were let go where we couldn't see.
        assert_eq!(m.forget_released(|_| false), vec![Action::PttUp]);
        assert_eq!(m.key("F8", true), vec![Action::Mute]);
    }

    #[test]
    fn config_sets_each_keybind() {
        let mut c = Config::default();
        c.set("mute", s(&["Ctrl", "KeyM"]));
        assert_eq!(c.get("mute"), Some(&s(&["Ctrl", "KeyM"])));
        assert!(c.any());
        assert_eq!(name_of("ptt"), "push to talk");
    }
}
