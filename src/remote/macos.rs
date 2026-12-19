//! macOS: clicks and keys are posted as Quartz events, and the stop shortcut
//! is watched with an event tap that runs only while someone is in control.
//! Every event Portside posts carries a mark, so the tap only ever counts
//! keys pressed on this Mac's own keyboard.
//!
//! Both need the Accessibility permission (System Settings → Privacy &
//! Security → Accessibility). macOS asks once; until it's given, nothing
//! starts.

use std::ffi::c_void;
use std::sync::Mutex;
use std::time::Instant;

use super::{keys, Input, Screen};

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CGSize {
    w: f64,
    h: f64,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

type Ref = *mut c_void;
type TapCallback = extern "C" fn(proxy: Ref, ty: u32, event: Ref, info: Ref) -> Ref;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGEventSourceCreate(state: i32) -> Ref;
    fn CGEventCreateMouseEvent(source: Ref, ty: u32, at: CGPoint, button: u32) -> Ref;
    fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
    fn CGEventCreateScrollWheelEvent2(source: Ref, units: u32, count: u32, w1: i32, w2: i32, w3: i32) -> Ref;
    fn CGEventPost(tap: u32, event: Ref);
    fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
    fn CGEventGetIntegerValueField(event: Ref, field: u32) -> i64;
    fn CGEventSetFlags(event: Ref, flags: u64);
    fn CGEventGetFlags(event: Ref) -> u64;
    fn CGEventTapCreate(tap: u32, place: u32, options: u32, mask: u64, callback: TapCallback, info: Ref) -> Ref;
    fn CGEventTapEnable(tap: Ref, enable: bool);
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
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

// Event types.
const LEFT_DOWN: u32 = 1;
const LEFT_UP: u32 = 2;
const RIGHT_DOWN: u32 = 3;
const RIGHT_UP: u32 = 4;
const MOVED: u32 = 5;
const LEFT_DRAGGED: u32 = 6;
const RIGHT_DRAGGED: u32 = 7;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const FLAGS_CHANGED: u32 = 12;
const OTHER_DOWN: u32 = 25;
const OTHER_UP: u32 = 26;
const OTHER_DRAGGED: u32 = 27;
const TAP_DISABLED_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_USER: u32 = 0xFFFF_FFFF;
// Fields.
const MOUSE_CLICK_STATE: u32 = 1;
const KEYBOARD_KEYCODE: u32 = 9;
const SOURCE_USER_DATA: u32 = 42;
// Flags.
const FLAG_SHIFT: u64 = 0x2_0000;
const FLAG_CONTROL: u64 = 0x4_0000;
const FLAG_OPTION: u64 = 0x8_0000;
const FLAG_COMMAND: u64 = 0x10_0000;
// Where events go in, and the tap's place.
const HID_TAP: u32 = 0;
const SESSION_TAP: u32 = 1;
const HEAD_INSERT: u32 = 0;
const TAP_DEFAULT: u32 = 0;
const HID_STATE: i32 = 1;

/// Marks what Portside posted.
const MAGIC: i64 = 0x5053_5243; // "PSRC"

/// A shared screen ("screen:<display id>"), in points on the whole desktop.
pub fn screen(source: &str) -> Option<Screen> {
    let id: u32 = source.strip_prefix("screen:")?.parse().ok()?;
    let r = unsafe { CGDisplayBounds(id) };
    (r.size.w > 0.0 && r.size.h > 0.0).then_some(Screen { x: r.origin.x, y: r.origin.y, w: r.size.w, h: r.size.h })
}

/// Portside may post events and watch the keyboard (Accessibility allowed).
pub fn can_inject() -> bool {
    unsafe { AXIsProcessTrusted() || CGPreflightPostEventAccess() }
}

/// macOS's own prompt, and the settings page where Portside is switched on.
pub fn ask_permission() {
    unsafe {
        CGRequestPostEventAccess();
    }
    let _ = std::process::Command::new("open").arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility").spawn();
}

fn modifier_flag(code: &str) -> u64 {
    match keys::generic(code) {
        "Shift" => FLAG_SHIFT,
        "Ctrl" => FLAG_CONTROL,
        "Alt" => FLAG_OPTION,
        "Meta" => FLAG_COMMAND,
        _ => 0,
    }
}

pub struct Injector {
    screen: Screen,
    source: Ref,
    keys: Vec<&'static str>,
    buttons: [bool; 3],
    at: CGPoint,
    /// For double and triple clicks: the last press (button, when, where, count).
    last_press: Option<(u8, Instant, CGPoint, i64)>,
}

// The event source is only used on the main thread, where the Injector lives.
unsafe impl Send for Injector {}

impl Injector {
    pub fn new(screen: Screen) -> Injector {
        let source = unsafe { CGEventSourceCreate(HID_STATE) };
        let (x, y) = screen.at(0.5, 0.5);
        Injector { screen, source, keys: Vec::new(), buttons: [false; 3], at: CGPoint { x, y }, last_press: None }
    }

    /// The modifiers the person in control holds, for each event posted.
    fn flags(&self) -> u64 {
        self.keys.iter().map(|k| modifier_flag(k)).fold(0, |a, b| a | b)
    }

    fn post(&self, ev: Ref, click: Option<i64>) {
        if ev.is_null() {
            return;
        }
        unsafe {
            CGEventSetIntegerValueField(ev, SOURCE_USER_DATA, MAGIC);
            if let Some(n) = click {
                CGEventSetIntegerValueField(ev, MOUSE_CLICK_STATE, n);
            }
            CGEventSetFlags(ev, self.flags());
            CGEventPost(HID_TAP, ev);
            CFRelease(ev);
        }
    }

    fn point(&self, nx: f64, ny: f64) -> CGPoint {
        let (x, y) = self.screen.at(nx, ny);
        CGPoint { x, y }
    }

    fn mouse(&self, ty: u32, button: u32, click: Option<i64>) {
        let ev = unsafe { CGEventCreateMouseEvent(self.source, ty, self.at, button) };
        self.post(ev, click);
    }

    pub fn apply(&mut self, i: &Input) {
        match *i {
            Input::Move { x, y } => {
                self.at = self.point(x, y);
                // With a button held, it's a drag.
                let (ty, button) = if self.buttons[0] {
                    (LEFT_DRAGGED, 0)
                } else if self.buttons[1] {
                    (RIGHT_DRAGGED, 1)
                } else if self.buttons[2] {
                    (OTHER_DRAGGED, 2)
                } else {
                    (MOVED, 0)
                };
                self.mouse(ty, button, None);
            }
            Input::Button { b, down, x, y } => {
                self.at = self.point(x, y);
                let b = b.min(2);
                let ty = match (b, down) {
                    (0, true) => LEFT_DOWN,
                    (0, false) => LEFT_UP,
                    (1, true) => RIGHT_DOWN,
                    (1, false) => RIGHT_UP,
                    (_, true) => OTHER_DOWN,
                    (_, false) => OTHER_UP,
                };
                // macOS counts clicks itself only for real mice: a press soon
                // after one in the same place is a double (or triple) click.
                let count = if down {
                    let n = match self.last_press {
                        Some((lb, t, p, n)) if lb == b && t.elapsed().as_millis() < 500 && (p.x - self.at.x).abs() < 5.0 && (p.y - self.at.y).abs() < 5.0 => (n % 3) + 1,
                        _ => 1,
                    };
                    self.last_press = Some((b, Instant::now(), self.at, n));
                    n
                } else {
                    self.last_press.map(|p| p.3).unwrap_or(1)
                };
                self.buttons[b as usize] = down;
                self.mouse(ty, b as u32, Some(count));
            }
            Input::Wheel { dx, dy } => {
                // Pixel scrolling: up and left are positive on a Mac.
                let ev = unsafe { CGEventCreateScrollWheelEvent2(self.source, 0, 2, (-dy).round() as i32, (-dx).round() as i32, 0) };
                self.post(ev, None);
            }
            Input::Key { code, down } => {
                let Some(k) = keys::find(code) else { return };
                if down {
                    if !self.keys.contains(&code) {
                        self.keys.push(code);
                    }
                } else {
                    self.keys.retain(|c| *c != code);
                }
                let ev = unsafe { CGEventCreateKeyboardEvent(self.source, k.3, down) };
                self.post(ev, None);
            }
        }
    }

    pub fn release_all(&mut self) {
        let held: Vec<&'static str> = std::mem::take(&mut self.keys);
        for code in held.iter().rev() {
            if let Some(k) = keys::find(code) {
                let ev = unsafe { CGEventCreateKeyboardEvent(self.source, k.3, false) };
                self.post(ev, None);
            }
        }
        for b in 0..3u8 {
            if std::mem::take(&mut self.buttons[b as usize]) {
                self.mouse([LEFT_UP, RIGHT_UP, OTHER_UP][b as usize], b as u32, Some(1));
            }
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
        if !self.source.is_null() {
            unsafe { CFRelease(self.source) };
        }
    }
}

// ------------------------------------------------------------ stop shortcut

struct Watch {
    combo: Vec<String>,
    /// Keys held on the real keyboard, by code.
    down: Vec<&'static str>,
    fire: Box<dyn Fn() + Send>,
    tap: Ref,
}

unsafe impl Send for Watch {}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

extern "C" fn tapped(_proxy: Ref, ty: u32, event: Ref, _info: Ref) -> Ref {
    let Ok(mut guard) = WATCH.lock() else { return event };
    let Some(w) = guard.as_mut() else { return event };
    if ty == TAP_DISABLED_TIMEOUT || ty == TAP_DISABLED_USER {
        // macOS switches a slow tap off; it goes straight back on.
        unsafe { CGEventTapEnable(w.tap, true) };
        return event;
    }
    if unsafe { CGEventGetIntegerValueField(event, SOURCE_USER_DATA) } == MAGIC {
        return event;
    }
    let kc = unsafe { CGEventGetIntegerValueField(event, KEYBOARD_KEYCODE) } as u16;
    let Some(name) = keys::from_mac(kc) else { return event };
    match ty {
        KEY_DOWN => {
            if !w.down.contains(&name) {
                w.down.push(name);
            }
            if keys::combo_held(&w.combo, &w.down) && w.combo.iter().any(|c| c == keys::generic(name)) {
                (w.fire)();
                // The key that completes the shortcut doesn't go on to the app in front.
                return std::ptr::null_mut();
            }
        }
        KEY_UP => w.down.retain(|d| *d != name),
        FLAGS_CHANGED => {
            // A modifier went down or up: its flag says which.
            let flag = modifier_flag(name);
            if flag != 0 {
                if unsafe { CGEventGetFlags(event) } & flag != 0 {
                    if !w.down.contains(&name) {
                        w.down.push(name);
                    }
                } else {
                    w.down.retain(|d| keys::generic(d) != keys::generic(name));
                }
            }
        }
        _ => {}
    }
    event
}

/// Watches the real keyboard for the stop shortcut until dropped.
pub struct StopWatch {
    run_loop: usize,
}

impl StopWatch {
    pub fn start(combo: Vec<String>, fire: Box<dyn Fn() + Send>) -> Result<StopWatch, String> {
        if !can_inject() {
            return Err("Portside needs the Accessibility permission.".into());
        }
        *WATCH.lock().unwrap() = Some(Watch { combo, down: Vec::new(), fire, tap: std::ptr::null_mut() });
        let (tx, rx) = std::sync::mpsc::channel::<Result<usize, String>>();
        std::thread::Builder::new()
            .name("kc-remote-stop".into())
            .spawn(move || unsafe {
                let mask = (1u64 << KEY_DOWN) | (1u64 << KEY_UP) | (1u64 << FLAGS_CHANGED);
                let tap = CGEventTapCreate(SESSION_TAP, HEAD_INSERT, TAP_DEFAULT, mask, tapped, std::ptr::null_mut());
                if tap.is_null() {
                    let _ = tx.send(Err("macOS didn't let Portside watch for the stop keys. Check Accessibility in System Settings.".into()));
                    return;
                }
                if let Ok(mut w) = WATCH.lock() {
                    if let Some(w) = w.as_mut() {
                        w.tap = tap;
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
            Ok(Ok(run_loop)) => Ok(StopWatch { run_loop }),
            Ok(Err(e)) => {
                *WATCH.lock().unwrap() = None;
                Err(e)
            }
            Err(_) => {
                *WATCH.lock().unwrap() = None;
                Err("The stop keys couldn't be watched.".into())
            }
        }
    }
}

impl Drop for StopWatch {
    fn drop(&mut self) {
        *WATCH.lock().unwrap() = None;
        unsafe { CFRunLoopStop(self.run_loop as Ref) };
    }
}
