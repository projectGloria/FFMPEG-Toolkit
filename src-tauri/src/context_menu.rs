//! Explorer context menu, generated from the user's commands.
//! Strategy is a full rewrite on every change (delete our keys under every
//! target, then re-create): a few hundred tiny HKCU writes, and it means stale
//! entries for deleted/disabled commands can never linger.

use crate::commands::{can_cut, load_commands, CustomCommand, FileCategory};
use crate::settings::{load_settings, update_settings};
use crate::storage::lock;
use crate::TIMESPAN_ARG;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter};
use winreg::enums::*;
use winreg::RegKey;

/// Whether sub-entries also show the exe icon (the parent always does).
pub const SHOW_SUBENTRY_ICONS: bool = false;

const MENU_KEY_NAME: &str = "FFMPEGToolkit";

#[derive(Debug, Clone, Serialize)]
pub struct ContextMenuStatus {
    pub enabled: bool,
    pub registered_exe_path: Option<String>,
    pub current_exe_path: String,
    pub path_matches: bool,
    /// Number of enabled commands currently written to the registry.
    pub registered_commands: usize,
    /// Why the last rewrite failed; the menu in Explorer may be incomplete.
    pub sync_error: Option<String>,
}

fn current_exe_string() -> Result<String, String> {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| format!("Failed to resolve current executable path: {}", e))
}

fn shell_path(target: &str) -> String {
    format!("Software\\Classes\\SystemFileAssociations\\{}\\shell", target)
}

/// Every top-level key we own under a target's `shell` (`FFMPEGToolkit`,
/// `FFMPEGToolkit_00`, ...). Prefix match also sweeps keys from older builds.
fn our_root_keys(hkcu: &RegKey, target: &str) -> Vec<String> {
    let Ok(shell) = hkcu.open_subkey(shell_path(target)) else {
        return Vec::new();
    };
    shell
        .enum_keys()
        .filter_map(Result::ok)
        .filter(|k| k.starts_with(MENU_KEY_NAME))
        .map(|k| format!("{}\\{}", shell_path(target), k))
        .collect()
}

fn remove_all(hkcu: &RegKey) -> Result<(), String> {
    for cat in FileCategory::ALL {
        for target in cat.registry_targets() {
            for key in our_root_keys(hkcu, target) {
                hkcu.delete_subkey_all(&key)
                    .map_err(|e| format!("Failed to remove registry key {}: {}", key, e))?;
            }
        }
    }
    Ok(())
}

/// Explorer shows at most 16 static (registry) verbs per top-level cascading
/// menu, counted across ALL its nesting levels; the rest are dropped silently.
/// Verified by enumerating the real shell menu: nested `SubCommands` submenus
/// and `ExtendedSubCommandsKey` share the same budget, but separate top-level
/// entries each get their own. So each submenu becomes its own top-level entry.
const MAX_PER_ROOT: usize = 16;

/// Entries a command takes up in that budget: itself, plus the "With timespan"
/// and "Without timespan" below it.
fn menu_cost(cmd: &CustomCommand) -> usize {
    if can_cut(cmd) {
        3
    } else {
        1
    }
}

#[derive(Debug, PartialEq)]
struct MenuRoot<'a> {
    label: String,
    cmds: Vec<&'a CustomCommand>,
}

/// One root per submenu name (in order of first appearance, case-insensitive),
/// ungrouped commands under the plain "FFMPEG-Toolkit" root. Roots over the cap
/// are split into "… (2)", "… (3)" so no configuration can lose an entry.
fn menu_roots<'a>(cmds: &[&'a CustomCommand]) -> Vec<MenuRoot<'a>> {
    let mut groups: Vec<(String, Vec<&'a CustomCommand>)> = Vec::new();
    for &c in cmds {
        match groups.iter_mut().find(|(g, _)| g.eq_ignore_ascii_case(&c.group)) {
            Some((_, list)) => list.push(c),
            None => groups.push((c.group.clone(), vec![c])),
        }
    }
    let mut roots = Vec::new();
    for (group, list) in groups {
        let base = if group.is_empty() { "FFMPEG-Toolkit".to_string() } else { format!("FFMPEG · {}", group) };
        let mut pages: Vec<Vec<&CustomCommand>> = Vec::new();
        let mut used = MAX_PER_ROOT;
        for c in list {
            if used + menu_cost(c) > MAX_PER_ROOT {
                pages.push(Vec::new());
                used = 0;
            }
            used += menu_cost(c);
            pages.last_mut().expect("just added").push(c);
        }
        for (i, cmds) in pages.into_iter().enumerate() {
            let label = if i == 0 { base.clone() } else { format!("{} ({})", base, i + 1) };
            roots.push(MenuRoot { label, cmds });
        }
    }
    roots
}

/// Explorer reads `&` as "underline the next letter" and a leading `@` as a
/// resource reference; both must show up as typed.
fn menu_text(label: &str) -> String {
    let text = label.replace('&', "&&");
    if text.starts_with('@') {
        format!(" {}", text)
    } else {
        text
    }
}

fn write_target(hkcu: &RegKey, target: &str, exe: &str, roots: &[MenuRoot]) -> Result<(), String> {
    let icon = format!("\"{}\",0", exe);
    let err = |what: &str, e: std::io::Error| format!("Registry write failed ({}): {}", what, e);

    for (r, root) in roots.iter().enumerate() {
        // Top-level verbs are ordered by key name too, so the index keeps roots in order.
        let base = format!("{}\\{}_{:02}", shell_path(target), MENU_KEY_NAME, r);
        let (menu, _) = hkcu.create_subkey(&base).map_err(|e| err(&base, e))?;
        menu.set_value("MUIVerb", &menu_text(&root.label)).map_err(|e| err("MUIVerb", e))?;
        // Empty `SubCommands` + a nested `shell` key = cascading menu.
        menu.set_value("SubCommands", &"").map_err(|e| err("SubCommands", e))?;
        menu.set_value("Icon", &icon).map_err(|e| err("Icon", e))?;
        menu.set_value("ExePath", &exe).map_err(|e| err("ExePath", e))?;

        for (i, c) in root.cmds.iter().enumerate() {
            // Explorer sorts sub-verbs by key name, so the NN prefix carries the order.
            let id8: String = c.id.chars().filter(|ch| ch.is_ascii_alphanumeric()).take(8).collect();
            let sub = format!("{}\\shell\\{:02}_{}", base, i, id8);
            let (sub_key, _) = hkcu.create_subkey(&sub).map_err(|e| err(&sub, e))?;
            sub_key.set_value("MUIVerb", &menu_text(&c.label)).map_err(|e| err("MUIVerb", e))?;
            if SHOW_SUBENTRY_ICONS {
                let _ = sub_key.set_value("Icon", &icon);
            }
            let write_command = |key: &str, flag: &str| {
                let (cmd_key, _) = hkcu.create_subkey(format!("{}\\command", key)).map_err(|e| err("command", e))?;
                let line = format!("\"{}\" --cmd {}{} \"%1\"", exe, c.id, flag);
                cmd_key.set_value("", &line).map_err(|e| err("command", e))
            };
            if !can_cut(c) {
                write_command(&sub, "")?;
                continue;
            }
            sub_key.set_value("SubCommands", &"").map_err(|e| err("SubCommands", e))?;
            let with = format!(" {}", TIMESPAN_ARG);
            for (key, text, flag) in [("0", "With timespan…", with.as_str()), ("1", "Without timespan", "")] {
                let choice = format!("{}\\shell\\{}", sub, key);
                let (choice_key, _) = hkcu.create_subkey(&choice).map_err(|e| err(&choice, e))?;
                choice_key.set_value("MUIVerb", &text).map_err(|e| err("MUIVerb", e))?;
                write_command(&choice, flag)?;
            }
        }
    }
    Ok(())
}

/// Rewrites (or removes, when disabled) every registry entry from `cmds`.
fn sync_context_menu(app: &AppHandle, cmds: &[CustomCommand]) -> Result<(), String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    remove_all(&hkcu)?;
    if !load_settings(app).context_menu_enabled {
        return Ok(());
    }
    let exe = current_exe_string()?;
    for cat in FileCategory::ALL {
        let in_cat: Vec<&CustomCommand> =
            cmds.iter().filter(|c| c.category == cat && c.enabled).collect();
        if in_cat.is_empty() {
            continue; // no empty "FFMPEG-Toolkit ▶" submenus
        }
        let roots = menu_roots(&in_cat);
        for target in cat.registry_targets() {
            write_target(&hkcu, target, &exe, &roots)?;
        }
    }
    Ok(())
}

pub fn get_status(app: &AppHandle) -> Result<ContextMenuStatus, String> {
    let current_exe = current_exe_string()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // First category with a registered key tells us which exe the menu points at.
    let registered_exe_path = FileCategory::ALL.iter().find_map(|cat| {
        let root = our_root_keys(&hkcu, cat.registry_targets()[0]).into_iter().next()?;
        hkcu.open_subkey(root).ok()?.get_value::<String, _>("ExePath").ok()
    });
    let path_matches = registered_exe_path
        .as_ref()
        .map(|s| s.eq_ignore_ascii_case(&current_exe))
        .unwrap_or(false);
    let enabled = load_settings(app).context_menu_enabled;
    let registered_commands = if enabled {
        load_commands(app).iter().filter(|c| c.enabled).count()
    } else {
        0
    };

    Ok(ContextMenuStatus {
        enabled,
        registered_exe_path,
        current_exe_path: current_exe,
        path_matches,
        registered_commands,
        sync_error: lock(&LAST_SYNC_ERROR).clone(),
    })
}

/// One rewrite at a time; two interleaved ones would delete each other's keys.
static SYNC_LOCK: Mutex<()> = Mutex::new(());
static SYNC_NEEDED: AtomicBool = AtomicBool::new(false);
static LAST_SYNC_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// Rewrites the menu in the background. Several quick edits collapse into one
/// rewrite, which always uses the latest commands and settings.
pub fn request_sync(app: &AppHandle) {
    SYNC_NEEDED.store(true, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || flush_sync(&app));
}

/// Runs a pending rewrite now, waiting for one already in progress. Call before
/// exiting. Returns the outcome of the latest rewrite.
pub fn flush_sync(app: &AppHandle) -> Result<(), String> {
    let _guard = lock(&SYNC_LOCK);
    if SYNC_NEEDED.swap(false, Ordering::SeqCst) {
        let error = sync_context_menu(app, &load_commands(app)).err();
        if let Some(e) = &error {
            let _ = app.emit("menu-sync-error", e);
        }
        *lock(&LAST_SYNC_ERROR) = error;
    }
    lock(&LAST_SYNC_ERROR).clone().map_or(Ok(()), Err)
}

/// Startup: always re-sync. Repairs a moved/updated exe, and also wipes legacy
/// `--action` entries from pre-custom-command builds when the menu is disabled.
pub fn sync_on_startup(app: &AppHandle) {
    request_sync(app);
}

fn set_enabled(app: &AppHandle, enabled: bool) -> Result<ContextMenuStatus, String> {
    let before = load_settings(app).context_menu_enabled;
    update_settings(app, |s| s.context_menu_enabled = enabled)?;
    SYNC_NEEDED.store(true, Ordering::SeqCst);
    if let Err(e) = flush_sync(app) {
        let _ = update_settings(app, |s| s.context_menu_enabled = before);
        request_sync(app);
        return Err(e);
    }
    get_status(app)
}

#[tauri::command]
pub async fn context_menu_status(app: AppHandle) -> Result<ContextMenuStatus, String> {
    tauri::async_runtime::spawn_blocking(move || get_status(&app))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn set_context_menu_enabled(app: AppHandle, enabled: bool) -> Result<ContextMenuStatus, String> {
    tauri::async_runtime::spawn_blocking(move || set_enabled(&app, enabled))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presets::presets_for;

    #[test]
    fn video_presets_become_one_root_per_submenu() {
        let cmds = presets_for(FileCategory::Video);
        let refs: Vec<_> = cmds.iter().collect();
        let roots = menu_roots(&refs);
        let labels: Vec<_> = roots.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "FFMPEG · Convert video",
                "FFMPEG · Convert video (2)",
                "FFMPEG · Convert video (3)",
                "FFMPEG · Extract audio",
                "FFMPEG · Extract audio (2)",
                "FFMPEG · Extract subtitles",
            ]
        );
        assert!(roots.iter().all(|r| r.cmds.iter().map(|c| menu_cost(c)).sum::<usize>() <= MAX_PER_ROOT));
        assert_eq!(roots.iter().map(|r| r.cmds.len()).sum::<usize>(), cmds.len());
    }

    #[test]
    fn oversized_root_is_split_without_losing_entries() {
        let mut cmds = presets_for(FileCategory::Image);
        while cmds.len() < 50 {
            cmds.extend(presets_for(FileCategory::Image)); // 1 entry each
        }
        cmds.truncate(50);
        let refs: Vec<_> = cmds.iter().collect();
        let roots = menu_roots(&refs);
        let labels: Vec<_> = roots.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(labels, ["FFMPEG-Toolkit", "FFMPEG-Toolkit (2)", "FFMPEG-Toolkit (3)", "FFMPEG-Toolkit (4)"]);
        assert!(roots.iter().all(|r| r.cmds.len() <= MAX_PER_ROOT));
        assert_eq!(roots.iter().map(|r| r.cmds.len()).sum::<usize>(), cmds.len());
    }

    #[test]
    fn menu_text_shows_up_as_typed() {
        assert_eq!(menu_text("Cut & paste"), "Cut && paste");
        assert_eq!(menu_text("@home"), " @home");
        assert_eq!(menu_text("a@b"), "a@b");
    }
}
