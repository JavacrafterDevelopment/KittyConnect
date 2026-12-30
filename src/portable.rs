//! Everything KittyConnect writes lives beside the program, so the folder can
//! be carried on a stick or zipped to a friend. Nothing goes in the user
//! profile, except on a Mac when there's nowhere writable beside the app.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The folder holding KittyConnect.exe.
pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Where KittyConnect keeps its data, decided once per run: the first of
/// [`data_candidates`] that can be written to, or a temp folder if none can
/// (a read-only share, a CD).
pub fn data_dir() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        for dir in data_candidates() {
            if std::fs::create_dir_all(&dir).is_ok() && writable(&dir) {
                return dir;
            }
        }
        let tmp = std::env::temp_dir().join("KittyConnect");
        let _ = std::fs::create_dir_all(&tmp);
        tmp
    })
    .clone()
}

/// Windows: `data\` beside KittyConnect.exe.
#[cfg(not(target_os = "macos"))]
fn data_candidates() -> Vec<PathBuf> {
    vec![app_dir().join("data")]
}

#[cfg(target_os = "macos")]
fn data_candidates() -> Vec<PathBuf> {
    mac_data_candidates(
        &std::env::current_exe().unwrap_or_default(),
        std::env::var_os("KITTYCONNECT_DATA_DIR").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

/// macOS, in order:
/// 1. `KITTYCONNECT_DATA_DIR`, which the Javacrafter Launcher sets to
///    `KittyConnectData` beside the app it installed;
/// 2. `KittyConnectData` beside `KittyConnect.app`, so the app and its data
///    move together like the Windows folder. Writing inside the app itself
///    would break its signature. Skipped when macOS runs the app from a
///    read-only copy (App Translocation, for an app opened straight from
///    Downloads);
/// 3. `data` beside the program when it isn't in an app bundle (a dev build);
/// 4. `~/Library/Application Support/KittyConnect`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_data_candidates(exe: &Path, env_dir: Option<PathBuf>, home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = env_dir.filter(|d| d.is_absolute()).into_iter().collect();
    let dir = exe.parent().unwrap_or(Path::new("/"));
    // …/KittyConnect.app/Contents/MacOS/KittyConnect
    let bundle = dir
        .parent()
        .and_then(Path::parent)
        .filter(|b| dir.ends_with("Contents/MacOS") && b.extension().is_some_and(|e| e.eq_ignore_ascii_case("app")));
    match bundle {
        Some(b) if !b.to_string_lossy().contains("/AppTranslocation/") => {
            if let Some(beside) = b.parent() {
                out.push(beside.join("KittyConnectData"));
            }
        }
        Some(_) => {}
        None => out.push(dir.join("data")),
    }
    if let Some(home) = home {
        out.push(home.join("Library/Application Support/KittyConnect"));
    }
    out
}

/// Where KittyConnect saves all received files: always `<data_dir>/downloads`
/// (`data/downloads` beside the app on Windows/Linux, `KittyConnectData/downloads`
/// beside `KittyConnect.app` on macOS).
pub fn downloads_dir() -> PathBuf {
    let dir = data_dir().join("downloads");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Internal swarm metadata, piece manifests, and in-progress `.part` files:
/// `<data_dir>/downloads/.swarm`.
pub fn swarm_dir() -> PathBuf {
    let dir = downloads_dir().join(".swarm");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Downloads folder for a saved VOIP room: `<data_dir>/downloads/rooms/<folder>`.
pub fn room_downloads_dir(room_name: &str, room_id: &str) -> PathBuf {
    let dir = downloads_dir().join("rooms").join(room_folder_name(room_name, room_id));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Safe, human-readable, collision-free folder name for a saved room.
pub fn room_folder_name(room_name: &str, room_id: &str) -> String {
    let clean: String = room_name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect();
    let clean = clean.trim().trim_matches('.').trim();
    let clean: String = clean.chars().take(48).collect();
    let clean = clean.trim().trim_matches('.').trim();
    let short_id: String = room_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    let name = match (clean.is_empty(), short_id.is_empty()) {
        (false, false) => format!("{clean}-{short_id}"),
        (false, true) => clean.to_string(),
        (true, false) => short_id,
        (true, true) => "room".to_string(),
    };
    if is_windows_reserved(&name) {
        format!("room-{name}")
    } else {
        name
    }
}

fn is_windows_reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
            | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9"
            | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9"
    )
}

/// Fixed inbox folder for all KittyConnect downloads (`<data_dir>/downloads`).
pub fn default_inbox() -> PathBuf {
    downloads_dir()
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(".kc-write-test");
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::mac_data_candidates;
    #[cfg(unix)]
    use std::path::{Path, PathBuf};

    // Mac paths, which Windows reads differently; the rule is the Mac's own.
    #[cfg(unix)]
    #[test]
    fn mac_data_goes_beside_the_app() {
        let home = Some(PathBuf::from("/Users/sam"));
        let support = PathBuf::from("/Users/sam/Library/Application Support/KittyConnect");
        let exe = Path::new("/Users/sam/Apps/KittyConnect.app/Contents/MacOS/KittyConnect");
        assert_eq!(mac_data_candidates(exe, None, home.clone()), vec![PathBuf::from("/Users/sam/Apps/KittyConnectData"), support.clone()]);

        // The Launcher says where.
        let launcher = PathBuf::from("/Users/sam/Launcher/portableApplications/KittyConnect/KittyConnectData");
        assert_eq!(mac_data_candidates(exe, Some(launcher.clone()), home.clone())[0], launcher);

        // Opened straight from Downloads: macOS runs a read-only copy.
        let moved = Path::new("/private/var/folders/x/AppTranslocation/ABC/d/KittyConnect.app/Contents/MacOS/KittyConnect");
        assert_eq!(mac_data_candidates(moved, None, home.clone()), vec![support]);

        // A dev build, not in a bundle.
        let dev = Path::new("/Users/sam/src/KittyConnect/target/release/KittyConnect");
        assert_eq!(mac_data_candidates(dev, None, None), vec![PathBuf::from("/Users/sam/src/KittyConnect/target/release/data")]);
    }

    #[test]
    fn downloads_live_inside_data_dir() {
        let d = super::default_inbox();
        assert!(d.is_dir(), "{}", d.display());
        assert_eq!(d, super::data_dir().join("downloads"));
        assert_eq!(super::swarm_dir(), d.join(".swarm"));
        assert_eq!(super::room_folder_name("Raid Night / Squad?", "abcdef123456"), "Raid Night  Squad-abcdef12");
        assert_eq!(super::room_folder_name("...", "1234567890"), "12345678");
        assert_eq!(super::room_folder_name("CON", ""), "room-CON");
        assert_eq!(super::room_folder_name("nul.txt", ""), "room-nul.txt");
    }
}
