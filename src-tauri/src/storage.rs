//! Helpers around the shared `settings.json` store: protecting the file from
//! corruption and saving one key without leaving memory and disk out of step.

use serde_json::Value;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::AppHandle;
use tauri_plugin_store::StoreExt;

pub const STORE_FILENAME: &str = "settings.json";
const BACKUP_FILENAME: &str = "settings.backup.json";

/// A panic in one handler must not disable every later one.
pub fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_value(app: &AppHandle, key: &str) -> Option<Value> {
    app.store(STORE_FILENAME).ok()?.get(key)
}

/// Sets one key and writes the file. If the write fails the old value comes
/// back, so the app never shows something that will be gone after a restart.
pub fn save_value(app: &AppHandle, key: &str, value: Value) -> Result<(), String> {
    let store = app
        .store(STORE_FILENAME)
        .map_err(|e| format!("Failed to open {}: {}", STORE_FILENAME, e))?;
    let old = store.get(key);
    store.set(key, value);
    store.save().map_err(|e| {
        match old {
            Some(v) => store.set(key, v),
            None => {
                store.delete(key);
            }
        }
        format!("Failed to save {}: {}", STORE_FILENAME, e)
    })
}

fn is_valid_store(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|v| v.is_object())
}

/// Must run before the first `app.store()`: the plugin treats an unreadable
/// file as empty and would overwrite it. A good file is copied aside; a broken
/// one is kept under another name and the last good copy restored.
/// Returns a message for the user when something had to be repaired.
pub fn protect_store_file(dir: &Path) -> Option<String> {
    let file = dir.join(STORE_FILENAME);
    let backup = dir.join(BACKUP_FILENAME);
    if !file.exists() {
        return None;
    }
    if is_valid_store(&file) {
        let _ = std::fs::copy(&file, &backup);
        return None;
    }

    let corrupt = format!("settings.corrupt-{}.json", unix_now());
    if let Err(e) = std::fs::rename(&file, dir.join(&corrupt)) {
        return Some(format!("The settings file is damaged and could not be set aside: {}", e));
    }
    let restored = is_valid_store(&backup) && std::fs::copy(&backup, &file).is_ok();
    Some(format!(
        "The settings file was damaged. {} The damaged file was kept as {}.",
        if restored { "The last good copy was restored." } else { "Defaults are in use." },
        corrupt
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_store_is_set_aside_and_restored() {
        let dir = std::env::temp_dir().join(format!("fftk-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(STORE_FILENAME);

        assert_eq!(protect_store_file(&dir), None); // nothing there yet
        assert!(!file.exists());

        std::fs::write(&file, r#"{"commands":[]}"#).unwrap();
        assert_eq!(protect_store_file(&dir), None);

        std::fs::write(&file, r#"{"commands":["#).unwrap();
        assert!(protect_store_file(&dir).unwrap().contains("restored"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), r#"{"commands":[]}"#);
        let kept = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("settings.corrupt-"))
            .count();
        assert_eq!(kept, 1);

        // No usable backup: the file is still set aside, and defaults apply.
        std::fs::remove_file(dir.join(BACKUP_FILENAME)).unwrap();
        std::fs::write(&file, "").unwrap();
        assert!(protect_store_file(&dir).unwrap().contains("Defaults"));
        assert!(!file.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
