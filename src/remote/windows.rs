//! Windows: clicks and keys go in with SendInput, and the stop shortcut is
//! watched with a low-level keyboard hook that runs only while someone is in
//! control. Windows marks every key that SendInput typed as injected, so the
//! hook only ever counts keys pressed on this PC's own keyboard.
//!
//! Windows itself keeps any app from typing into an administrator's window
//! or a UAC prompt (unless the app runs as administrator), and from sending
//! Ctrl+Alt+Del. Those stay with the person at the PC.

use std::sync::Mutex;

use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    MAPVK_VK_TO_VSC, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEINPUT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, GetSystemMetrics, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WH_KEYBOARD_LL, WM_KEYDOWN,
    WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use super::{keys, Input, Screen};

/// Marks what Portside typed (besides Windows' own injected flag).
const MAGIC: usize = 0x5053_5243; // "PSRC"

/// A shared screen ("screen:<monitor handle>"), in pixels on the whole desktop.
pub fn screen(source: &str) -> Option<Screen> {
    let n: isize = source.strip_prefix("screen:")?.parse().ok()?;
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..unsafe { std::mem::zeroed() } };
    if unsafe { GetMonitorInfoW(n as _, &mut info) } == 0 {
        return None;
    }
    let r = info.rcMonitor;
    Some(Screen { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 })
}

/// Windows asks nothing first.
pub fn can_inject() -> bool {
    true
}

pub fn ask_permission() {}

fn send(inputs: &[INPUT]) {
    if !inputs.is_empty() {
        unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) };
    }
}

fn mouse(dx: i32, dy: i32, data: u32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx, dy, mouseData: data, dwFlags: flags, time: 0, dwExtraInfo: MAGIC } },
    }
}

fn key(vk: u16, ext: bool, down: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    let flags = if ext { KEYEVENTF_EXTENDEDKEY } else { 0 } | if down { 0 } else { KEYEVENTF_KEYUP };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: MAGIC } },
    }
}

/// Types and clicks for the person in control, and remembers what they hold
/// down so it can all be let go when the session ends.
pub struct Injector {
    screen: Screen,
    keys: Vec<&'static str>,
    buttons: [bool; 3],
}

impl Injector {
    pub fn new(screen: Screen) -> Injector {
        Injector { screen, keys: Vec::new(), buttons: [false; 3] }
    }

    /// A point on the shared screen as SendInput wants it: 0 to 65535 across
    /// the whole desktop (every monitor).
    fn absolute(&self, nx: f64, ny: f64) -> (i32, i32) {
        let (x, y) = self.screen.at(nx, ny);
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
                GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
                (GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64 - 1.0).max(1.0),
                (GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64 - 1.0).max(1.0),
            )
        };
        (((x - vx) * 65535.0 / vw).round() as i32, ((y - vy) * 65535.0 / vh).round() as i32)
    }

    fn move_to(&self, nx: f64, ny: f64) -> INPUT {
        let (ax, ay) = self.absolute(nx, ny);
        mouse(ax, ay, 0, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK)
    }

    pub fn apply(&mut self, i: &Input) {
        match *i {
            Input::Move { x, y } => send(&[self.move_to(x, y)]),
            Input::Button { b, down, x, y } => {
                let flag = match (b, down) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_RIGHTDOWN,
                    (1, false) => MOUSEEVENTF_RIGHTUP,
                    (_, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (_, false) => MOUSEEVENTF_MIDDLEUP,
                };
                self.buttons[b.min(2) as usize] = down;
                send(&[self.move_to(x, y), mouse(0, 0, 0, flag)]);
            }
            Input::Wheel { dx, dy } => {
                // About 100 page pixels a notch; Windows counts 120 a notch, up positive.
                let mut out = Vec::new();
                if dy.abs() >= 1.0 {
                    out.push(mouse(0, 0, (-dy * 1.2).round() as i32 as u32, MOUSEEVENTF_WHEEL));
                }
                if dx.abs() >= 1.0 {
                    out.push(mouse(0, 0, (dx * 1.2).round() as i32 as u32, MOUSEEVENTF_HWHEEL));
                }
                send(&out);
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
                send(&[key(k.1, k.2, down)]);
            }
        }
    }

    /// Lets go of every key and button the person in control was holding.
    pub fn release_all(&mut self) {
        let mut out: Vec<INPUT> = Vec::new();
        for code in self.keys.drain(..) {
            if let Some(k) = keys::find(code) {
                out.push(key(k.1, k.2, false));
            }
        }
        for (b, held) in self.buttons.iter_mut().enumerate() {
            if std::mem::take(held) {
                out.push(mouse(0, 0, 0, [MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_MIDDLEUP][b]));
            }
        }
        send(&out);
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

// ------------------------------------------------------------ stop shortcut

struct Watch {
    combo: Vec<String>,
    /// Keys held on the real keyboard, by code.
    down: Vec<&'static str>,
    fire: Box<dyn Fn() + Send>,
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let k = &*(lparam as *const KBDLLHOOKSTRUCT);
        let injected = k.flags & LLKHF_INJECTED != 0 || k.dwExtraInfo == MAGIC;
        if !injected {
            if let (Some(name), Ok(mut w)) = (keys::from_vk(k.vkCode as u16), WATCH.lock()) {
                if let Some(w) = w.as_mut() {
                    match wparam as u32 {
                        WM_KEYDOWN | WM_SYSKEYDOWN => {
                            if !w.down.contains(&name) {
                                w.down.push(name);
                            }
                            // The key that completes the shortcut: it stops
                            // control, and doesn't go on to the app in front.
                            if keys::combo_held(&w.combo, &w.down) && w.combo.iter().any(|c| c == keys::generic(name)) {
                                (w.fire)();
                                return 1;
                            }
                        }
                        WM_KEYUP | WM_SYSKEYUP => w.down.retain(|d| *d != name),
                        _ => {}
                    }
                }
            }
        }
    }
    CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
}

/// Watches the real keyboard for the stop shortcut until dropped.
pub struct StopWatch {
    thread: u32,
}

impl StopWatch {
    pub fn start(combo: Vec<String>, fire: Box<dyn Fn() + Send>) -> Result<StopWatch, String> {
        *WATCH.lock().unwrap() = Some(Watch { combo, down: Vec::new(), fire });
        let (tx, rx) = std::sync::mpsc::channel::<Result<u32, String>>();
        std::thread::Builder::new()
            .name("kc-remote-stop".into())
            .spawn(move || unsafe {
                // A low-level hook is called on the thread that set it, which needs a message loop.
                let h = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), GetModuleHandleW(std::ptr::null()), 0);
                if h.is_null() {
                    let _ = tx.send(Err("Windows didn't let Portside watch for the stop keys.".into()));
                    return;
                }
                let _ = tx.send(Ok(GetCurrentThreadId()));
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
                UnhookWindowsHookEx(h);
            })
            .map_err(|e| e.to_string())?;
        match rx.recv() {
            Ok(Ok(thread)) => Ok(StopWatch { thread }),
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
        unsafe { PostThreadMessageW(self.thread, WM_QUIT, 0, 0) };
        *WATCH.lock().unwrap() = None;
    }
}
