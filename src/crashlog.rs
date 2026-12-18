//! A note of the last crash: if Portside hits an internal error (a panic),
//! what happened and where is written to `crash.log` in the data folder
//! before it closes. The next start shows it, with a Copy button, so a crash
//! can be reported and fixed from one message. Crashes inside the system's
//! own libraries (a segfault) can't be caught this way; the system's own
//! crash report has those.

use std::path::PathBuf;

fn file() -> PathBuf {
    crate::portable::data_dir().join("crash.log")
}

/// Writes the note on any panic, then lets the usual handling go on.
pub fn install() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let when = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let note = format!(
            "Portside {} ({} {})\nTime: {when} (seconds since 1970)\nThread: {thread}\n{info}\n\n{}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::backtrace::Backtrace::force_capture(),
        );
        let _ = std::fs::create_dir_all(crate::portable::data_dir());
        let _ = std::fs::write(file(), note);
        before(info);
    }));
}

/// The last crash's note, if there is one.
pub fn last() -> Option<String> {
    std::fs::read_to_string(file()).ok().filter(|s| !s.trim().is_empty()).map(|s| s.chars().take(20_000).collect())
}

/// The note has been seen: it goes.
pub fn dismiss() {
    let _ = std::fs::remove_file(file());
}
