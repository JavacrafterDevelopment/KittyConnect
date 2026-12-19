//! Desktop notifications for mentions and direct messages.
//!
//! The room's chat is end-to-end encrypted, so only each member's own
//! Portside can tell who was mentioned: the page decides, after opening the
//! message, and asks for a notification here. The OS keeps notifications in
//! its notification centre (outside Portside's encryption), so by default
//! they carry only who and where, not the message itself.
//!
//! Windows: the system's own toasts, under Portside's name (registered once,
//! for this user only). Clicking one opens Portside on that conversation.
//! macOS: the Notification Centre, which asks permission the first time;
//! clicking one brings Portside to the front.

use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};

use tao::event_loop::EventLoopProxy;

use crate::UserEvent;

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
pub struct Note {
    pub title: String,
    pub body: String,
    /// Handed back when the notification is clicked (the conversation).
    pub tag: String,
}

/// Notifications are shown from a thread of their own, so a slow OS call
/// never holds up the app.
static WORKER: OnceLock<Mutex<Sender<Note>>> = OnceLock::new();

pub fn show(note: Note, proxy: &EventLoopProxy<UserEvent>) {
    let tx = WORKER.get_or_init(|| {
        let (tx, rx) = channel::<Note>();
        let proxy = proxy.clone();
        let _ = std::thread::Builder::new().name("kc-notify".into()).spawn(move || {
            let mut os = os::Notifier::new(proxy);
            for n in rx {
                os.show(&n);
            }
        });
        Mutex::new(tx)
    });
    if let Ok(tx) = tx.lock() {
        let _ = tx.send(note);
    }
}

/// Text for a notification: one line, at most `max` characters.
pub fn clip(s: &str, max: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        one
    } else {
        format!("{}…", one.chars().take(max.saturating_sub(1)).collect::<String>().trim_end())
    }
}

// ------------------------------------------------------------------ Windows

#[cfg(windows)]
mod os {
    use tao::event_loop::EventLoopProxy;
    use windows::core::{Ref, HSTRING};
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastNotifier};
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    use super::Note;
    use crate::UserEvent;

    /// The name toasts are shown under (Windows needs one for an app that
    /// isn't installed from the Store).
    const APP_ID: &str = "Portside.App";

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
    }

    /// HKCU\Software\Classes\AppUserModelId\Portside.App, DisplayName "Portside".
    fn register() {
        use windows_sys::Win32::System::Registry::{RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ};
        let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let key = w(&format!("Software\\Classes\\AppUserModelId\\{APP_ID}"));
        unsafe {
            let mut h: HKEY = std::ptr::null_mut();
            if RegCreateKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, std::ptr::null(), 0, KEY_SET_VALUE, std::ptr::null(), &mut h, std::ptr::null_mut()) == 0 {
                let name = w("DisplayName");
                let value = w("Portside");
                RegSetValueExW(h, name.as_ptr(), 0, REG_SZ, value.as_ptr() as *const u8, (value.len() * 2) as u32);
                RegCloseKey(h);
            }
        }
    }

    pub struct Notifier {
        notifier: Option<ToastNotifier>,
        proxy: EventLoopProxy<UserEvent>,
        /// The last few toasts, kept so their click handlers stay alive.
        recent: Vec<ToastNotification>,
    }

    impl Notifier {
        pub fn new(proxy: EventLoopProxy<UserEvent>) -> Notifier {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            register();
            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID)).ok();
            Notifier { notifier, proxy, recent: Vec::new() }
        }

        pub fn show(&mut self, n: &Note) {
            let Some(notifier) = &self.notifier else { return };
            let xml = format!(
                "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual><audio silent=\"true\"/></toast>",
                xml_escape(&n.title),
                xml_escape(&n.body)
            );
            let Ok(doc) = XmlDocument::new() else { return };
            if doc.LoadXml(&HSTRING::from(xml)).is_err() {
                return;
            }
            let Ok(toast) = ToastNotification::CreateToastNotification(&doc) else { return };
            let (proxy, tag) = (self.proxy.clone(), n.tag.clone());
            let _ = toast.Activated(&TypedEventHandler::new(move |_: Ref<ToastNotification>, _: Ref<windows::core::IInspectable>| {
                let _ = proxy.send_event(UserEvent::NotifyClick(tag.clone()));
                Ok(())
            }));
            if notifier.Show(&toast).is_ok() {
                self.recent.push(toast);
                if self.recent.len() > 20 {
                    self.recent.remove(0);
                }
            }
        }
    }
}

// -------------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
mod os {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::msg_send;
    use tao::event_loop::EventLoopProxy;

    use super::Note;
    use crate::UserEvent;

    #[link(name = "UserNotifications", kind = "framework")]
    extern "C" {}

    unsafe fn ns_string(s: &str) -> Retained<AnyObject> {
        let c = std::ffi::CString::new(s.replace('\0', "")).unwrap_or_default();
        let cls = AnyClass::get(c"NSString").unwrap();
        msg_send![cls, stringWithUTF8String: c.as_ptr()]
    }

    pub struct Notifier {
        center: Option<Retained<AnyObject>>,
        n: u64,
    }

    impl Notifier {
        pub fn new(_proxy: EventLoopProxy<UserEvent>) -> Notifier {
            unsafe {
                // Only an app bundle can use the Notification Centre (a bare
                // build from cargo would be stopped by macOS).
                let Some(bundle_cls) = AnyClass::get(c"NSBundle") else { return Notifier { center: None, n: 0 } };
                let bundle: *mut AnyObject = msg_send![bundle_cls, mainBundle];
                let id: *mut AnyObject = if bundle.is_null() { std::ptr::null_mut() } else { msg_send![&*bundle, bundleIdentifier] };
                let Some(cls) = AnyClass::get(c"UNUserNotificationCenter").filter(|_| !id.is_null()) else {
                    return Notifier { center: None, n: 0 };
                };
                let center: Option<Retained<AnyObject>> = msg_send![cls, currentNotificationCenter];
                if let Some(c) = &center {
                    // Alert (4) and sound (2); macOS asks the first time.
                    let done = RcBlock::new(|_granted: Bool, _err: *mut AnyObject| {});
                    let _: () = msg_send![&**c, requestAuthorizationWithOptions: 4usize | 2usize, completionHandler: &*done];
                }
                Notifier { center, n: 0 }
            }
        }

        pub fn show(&mut self, note: &Note) {
            let Some(center) = &self.center else { return };
            self.n += 1;
            unsafe {
                let Some(content_cls) = AnyClass::get(c"UNMutableNotificationContent") else { return };
                let Some(req_cls) = AnyClass::get(c"UNNotificationRequest") else { return };
                let content: Retained<AnyObject> = msg_send![content_cls, new];
                let _: () = msg_send![&*content, setTitle: &*ns_string(&note.title)];
                let _: () = msg_send![&*content, setBody: &*ns_string(&note.body)];
                let id = ns_string(&format!("portside-{}-{}", std::process::id(), self.n));
                let trigger: *mut AnyObject = std::ptr::null_mut();
                let req: *mut AnyObject = msg_send![req_cls, requestWithIdentifier: &*id, content: &*content, trigger: trigger];
                if req.is_null() {
                    return;
                }
                let done = RcBlock::new(|_err: *mut AnyObject| {});
                let _: () = msg_send![&**center, addNotificationRequest: req, withCompletionHandler: &*done];
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    use tao::event_loop::EventLoopProxy;

    use super::Note;
    use crate::UserEvent;

    pub struct Notifier;

    impl Notifier {
        pub fn new(_proxy: EventLoopProxy<UserEvent>) -> Notifier {
            Notifier
        }

        pub fn show(&mut self, _n: &Note) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_text_is_one_short_line() {
        assert_eq!(clip("hello\n  there", 40), "hello there");
        assert_eq!(clip("abcdefghij", 5), "abcd…");
        assert_eq!(clip("", 5), "");
    }
}
