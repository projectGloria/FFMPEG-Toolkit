#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod actions;
mod child_guard;
mod commands;
mod context_menu;
mod ffmpeg;
mod presets;
mod settings;
mod storage;
mod update;

use actions::{
    answer_timespan, cancel_job, clear_finished_jobs, get_jobs, get_missing_ffmpeg_alert, get_timespan_prompt, launch_from_cli, on_window_closed,
    open_main_window_from_popup, quit, run_command, send_toast, show_main, take_pending_tab, AppJobQueue,
};
use commands::{
    add_presets, delete_command, export_commands_md, get_categories, get_commands, import_commands_md, move_command,
    preview_command, save_command, seed_presets_on_first_run, upgrade_presets_on_startup,
};
use context_menu::{context_menu_status, set_context_menu_enabled, sync_on_startup};
use ffmpeg::{check_ffmpeg, get_install_state, install_or_update_ffmpeg};
use settings::{get_settings, refresh_start_with_windows, set_settings};
use std::sync::Arc;
use storage::protect_store_file;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager, WindowEvent,
};
use update::check_update;

/// Passed by the Windows startup entry: start in the tray, without a window.
const TRAY_ARG: &str = "--tray";

/// Ask for a start and end time before running.
pub const TIMESPAN_ARG: &str = "--timespan";

#[derive(Debug, PartialEq)]
struct CliLaunch {
    command_id: String,
    files: Vec<String>,
    timespan: bool,
}

/// Parses `--cmd <command-id> [--timespan] <file1> [file2 ...]` (also `--cmd=<id>`),
/// which is what the registry entries written by `context_menu.rs` invoke.
fn parse_cli_args(args: &[String]) -> Option<CliLaunch> {
    let mut command_id: Option<String> = None;
    let mut files: Vec<String> = Vec::new();

    let mut i = 1; // skip executable path at index 0
    while i < args.len() {
        let arg = args[i].trim();
        if arg == "--cmd" {
            command_id = args.get(i + 1).map(|s| s.trim().to_string());
            i += 2;
            continue;
        } else if let Some(val) = arg.strip_prefix("--cmd=") {
            command_id = Some(val.trim().to_string());
        } else if !arg.starts_with("--") && !arg.is_empty() {
            files.push(arg.to_string());
        }
        i += 1;
    }

    match command_id {
        Some(command_id) if !command_id.is_empty() && !files.is_empty() => Some(CliLaunch {
            command_id,
            files,
            timespan: args.iter().any(|a| a == TIMESPAN_ARG),
        }),
        _ => None,
    }
}

fn setup_system_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open_main", "Open FFMPEG-Toolkit", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit_app", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open_item, &quit_item])?;

    let mut tray_builder = TrayIconBuilder::new()
        .menu(&menu)
        .tooltip("FFMPEG-Toolkit")
        .show_menu_on_left_click(false)
        .on_menu_event(|app_handle, event| match event.id.as_ref() {
            "open_main" => show_main(app_handle, None),
            "quit_app" => quit(app_handle),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle(), None);
            }
        });

    // Load tray icon from the bundled icon (`app.default_window_icon()`), not from a separate file
    if let Some(default_icon) = app.default_window_icon() {
        tray_builder = tray_builder.icon(default_icon.clone());
    }

    let _ = tray_builder.build(app)?;
    Ok(())
}

/// What a launch should do, for the first instance and for forwarded ones.
/// Explorer starts one process per selected file; `single-instance` forwards
/// their argv here.
fn handle_launch(app: &AppHandle, args: &[String]) {
    if let Some(launch) = parse_cli_args(args) {
        launch_from_cli(app, launch.command_id, launch.files, launch.timespan);
    } else if !args.iter().any(|a| a == TRAY_ARG) {
        show_main(app, None);
    }
}

fn main() {
    tauri::Builder::default()
        .manage(Arc::new(AppJobQueue::default()))
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| handle_launch(app, &argv)))
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let app = app.handle();

            // Before anything opens the store: an unreadable file would count as
            // empty and be overwritten.
            if let Some(problem) = app.path().app_data_dir().ok().and_then(|dir| protect_store_file(&dir)) {
                send_toast(app, "FFMPEG-Toolkit: settings repaired", &problem);
            }
            // Brand-new install: populate the built-in presets (no-op afterwards).
            seed_presets_on_first_run(app);
            upgrade_presets_on_startup(app);
            sync_on_startup(app);
            refresh_start_with_windows(app);

            let _ = setup_system_tray(app);

            // Closing hides: the webviews are reused for the next launch.
            for label in ["main", "popup"] {
                if let Some(window) = app.get_webview_window(label) {
                    let app = app.clone();
                    window.on_window_event(move |event| {
                        if let WindowEvent::CloseRequested { api, .. } = event {
                            api.prevent_close();
                            on_window_closed(&app, label);
                        }
                    });
                }
            }

            let args: Vec<String> = std::env::args().collect();
            if args.iter().any(|a| a == TRAY_ARG) {
                app.state::<Arc<AppJobQueue>>().set_resident();
            }
            handle_launch(app, &args);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            check_ffmpeg,
            check_update,
            install_or_update_ffmpeg,
            get_install_state,
            set_context_menu_enabled,
            context_menu_status,
            get_categories,
            get_commands,
            save_command,
            delete_command,
            move_command,
            preview_command,
            export_commands_md,
            import_commands_md,
            add_presets,
            run_command,
            get_timespan_prompt,
            answer_timespan,
            cancel_job,
            get_jobs,
            clear_finished_jobs,
            get_missing_ffmpeg_alert,
            open_main_window_from_popup,
            take_pending_tab,
            get_settings,
            set_settings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running FFMPEG-Toolkit");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Option<CliLaunch> {
        let args: Vec<String> = std::iter::once("app.exe").chain(args.iter().copied()).map(String::from).collect();
        parse_cli_args(&args)
    }

    #[test]
    fn cli_args() {
        let want = |timespan| {
            Some(CliLaunch { command_id: "id".into(), files: vec![r"C:\a b.mkv".into()], timespan })
        };
        assert_eq!(parse(&["--cmd", "id", r"C:\a b.mkv"]), want(false));
        assert_eq!(parse(&["--cmd=id", r"C:\a b.mkv"]), want(false));
        assert_eq!(parse(&["--cmd", "id", TIMESPAN_ARG, r"C:\a b.mkv"]), want(true));
        assert_eq!(parse(&["--cmd", "id"]), None);
        assert_eq!(parse(&["--cmd"]), None);
        assert_eq!(parse(&[r"C:\a b.mkv"]), None);
        assert_eq!(parse(&[TRAY_ARG]), None);
        assert_eq!(parse(&[]), None);
    }
}
