//! One section of `settings.json` (in the data folder), read and written on
//! its own so each part of Portside keeps its own settings without touching
//! the others'.

use serde_json::{json, Value};

fn path() -> std::path::PathBuf {
    crate::portable::data_dir().join("settings.json")
}

/// The section `key` as saved last time (Null if none).
pub fn load(key: &str) -> Value {
    std::fs::read(path()).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|v| v[key].clone()).unwrap_or(Value::Null)
}

/// Saves the section `key`, keeping every other section as it is.
pub fn save(key: &str, value: Value) {
    let path = path();
    let mut v = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).filter(Value::is_object).unwrap_or(json!({}));
    v[key] = value;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.part");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}
