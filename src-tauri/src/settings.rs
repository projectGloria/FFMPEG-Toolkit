use crate::storage::{load_value, lock, save_value};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::Mutex;
use tauri::AppHandle;

const SETTINGS_KEY: &str = "app_settings";

/// Serializes read-modify-write cycles: two commands own different fields.
static SETTINGS_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    #[default]
    Popup,
    MainWindow,
    Background,
}

// `serde(default)`: a store written by an older build (missing new fields, or
// carrying removed ones like `crf`) still deserializes instead of silently
// resetting every setting to defaults.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    pub custom_ffmpeg_path: Option<String>,
    pub launch_mode: LaunchMode,
    pub popup_auto_close: bool,
    pub notify_on_finish: bool,
    pub start_with_windows: bool,
    /// Owned by `set_context_menu_enabled`; `set_settings` never changes it.
    pub context_menu_enabled: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            custom_ffmpeg_path: None,
            launch_mode: LaunchMode::Popup,
            popup_auto_close: true,
            notify_on_finish: true,
            start_with_windows: false,
            context_menu_enabled: false,
        }
    }
}

/// One unreadable field (say, a launch mode from a newer build) costs only that
/// field, not the whole object.
fn parse_settings(stored: Value) -> AppSettings {
    let Value::Object(stored) = stored else {
        return AppSettings::default();
    };
    let parse = |fields: &Map<String, Value>| serde_json::from_value::<AppSettings>(Value::Object(fields.clone()));
    let mut good = Map::new();
    for (key, value) in stored {
        good.insert(key.clone(), value);
        if parse(&good).is_err() {
            good.remove(&key);
        }
    }
    parse(&good).unwrap_or_default()
}

pub fn load_settings(app: &AppHandle) -> AppSettings {
    load_value(app, SETTINGS_KEY).map(parse_settings).unwrap_or_default()
}

fn save_settings(app: &AppHandle, settings: &AppSettings) -> Result<(), String> {
    let value = serde_json::to_value(settings).map_err(|e| format!("Failed to serialize settings: {}", e))?;
    save_value(app, SETTINGS_KEY, value)
}

/// Changes single fields on top of whatever is stored right now.
pub fn update_settings(app: &AppHandle, f: impl FnOnce(&mut AppSettings)) -> Result<(), String> {
    let _guard = lock(&SETTINGS_LOCK);
    let mut settings = load_settings(app);
    f(&mut settings);
    save_settings(app, &settings)
}

/// `--tray` starts hidden, so signing in to Windows doesn't open a window.
fn apply_start_with_windows(enable: bool) -> Result<(), String> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    const VALUE: &str = "FFMPEG-Toolkit";

    let write = || -> std::io::Result<()> {
        let (run_key, _) =
            RegKey::predef(HKEY_CURRENT_USER).create_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Run")?;
        if enable {
            let exe = std::env::current_exe()?;
            return run_key.set_value(VALUE, &format!("\"{}\" --tray", exe.to_string_lossy()));
        }
        match run_key.delete_value(VALUE) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    };
    write().map_err(|e| format!("Could not change the Windows startup entry: {}", e))
}

/// Repairs the startup entry after the exe was moved or updated. A dev build
/// must not take over the installed app's entry.
pub fn refresh_start_with_windows(app: &AppHandle) {
    if !cfg!(debug_assertions) && load_settings(app).start_with_windows {
        let _ = apply_start_with_windows(true);
    }
}

#[tauri::command]
pub fn get_settings(app: AppHandle) -> Result<AppSettings, String> {
    Ok(load_settings(&app))
}

#[tauri::command]
pub fn set_settings(app: AppHandle, settings: AppSettings) -> Result<AppSettings, String> {
    let _guard = lock(&SETTINGS_LOCK);
    let old = load_settings(&app);
    let mut settings = settings;
    // The frontend's copy may be stale for this flag (toggled via a separate
    // command), so the stored value always wins.
    settings.context_menu_enabled = old.context_menu_enabled;
    settings.custom_ffmpeg_path = settings
        .custom_ffmpeg_path
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty());

    let startup_changed = settings.start_with_windows != old.start_with_windows;
    if startup_changed {
        apply_start_with_windows(settings.start_with_windows)?;
    }
    if let Err(e) = save_settings(&app, &settings) {
        if startup_changed {
            let _ = apply_start_with_windows(old.start_with_windows);
        }
        return Err(e);
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_bad_field_keeps_the_others() {
        let s = parse_settings(json!({
            "custom_ffmpeg_path": "C:\\ff\\ffmpeg.exe",
            "launch_mode": "hologram",
            "popup_auto_close": "yes",
            "notify_on_finish": false,
            "context_menu_enabled": true,
            "crf": 18
        }));
        assert_eq!(
            s,
            AppSettings {
                custom_ffmpeg_path: Some("C:\\ff\\ffmpeg.exe".into()),
                notify_on_finish: false,
                context_menu_enabled: true,
                ..AppSettings::default()
            }
        );
        assert_eq!(parse_settings(json!([1, 2])), AppSettings::default());
    }
}
