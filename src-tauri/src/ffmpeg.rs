//! Finding ffmpeg/ffprobe/winget, describing what was found, and the WinGet
//! install. Executables are only ever launched by absolute path: a bare name
//! would let Windows pick up an `ffmpeg.exe` from the current folder, which for
//! an Explorer launch is the folder of the user's media files.

use crate::actions::{exit_if_unused, set_missing_ffmpeg_alert};
use crate::settings::load_settings;
use crate::storage::lock;
use serde::Serialize;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

pub const CREATE_NO_WINDOW: u32 = 0x08000000;

/// A healthy `-version` answers in milliseconds; this only catches a hung exe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// WinGet's APPINSTALLER_CLI_ERROR_UPDATE_NOT_APPLICABLE (0x8A15002B).
const WINGET_NO_UPGRADE: i32 = -1978335189;
const MAX_INSTALL_LINES: usize = 200;

#[derive(Debug, Clone, Serialize)]
pub struct FfmpegStatus {
    pub installed: bool,
    pub version: Option<String>,
    pub raw_first_line: Option<String>,
    pub is_git_build: bool,
    pub executable_path: Option<String>,
    pub ffprobe_available: bool,
    pub ffprobe_path: Option<String>,
    pub source: Option<String>, // "custom" | "path"
    pub winget_available: bool,
    /// The ffmpeg in use belongs to the WinGet package we install, so
    /// `winget upgrade` would actually change it.
    pub winget_managed: bool,
}

// ---------------------------------------------------------------------------
// Child process helpers
// ---------------------------------------------------------------------------

/// A hidden child process with no stdin that dies if we stop waiting for it.
pub fn quiet_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(target_os = "windows")]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Reads to EOF, one line at a time. Lossy on purpose: `AsyncBufReadExt::lines`
/// stops at the first invalid UTF-8 byte, and then the child blocks forever on
/// a full pipe nobody reads.
pub async fn for_each_line<R: AsyncRead + Unpin>(source: R, mut f: impl FnMut(&str)) {
    let mut reader = BufReader::new(source);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(_) => f(String::from_utf8_lossy(&buf).trim_end_matches(['\r', '\n'])),
        }
    }
}

// ---------------------------------------------------------------------------
// Lookup
// ---------------------------------------------------------------------------

/// `winget.exe` is an app-execution alias: a reparse point that can be launched
/// but not opened, so `is_file()` alone may miss it. Symlinks must resolve,
/// which rules out links left behind by an uninstalled WinGet package.
fn is_launchable(path: &Path) -> bool {
    path.is_file()
        || path
            .symlink_metadata()
            .map(|m| !m.is_dir() && !m.file_type().is_symlink())
            .unwrap_or(false)
}

fn find_in(path_var: &OsStr, exe: &str) -> Option<PathBuf> {
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(exe))
        .find(|p| is_launchable(p))
}

fn find_in_path(exe: &str) -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?, exe)
}

/// First output line of `<exe> -version`, or `None` if it doesn't run.
async fn probe_version_line(exe: &Path) -> Option<String> {
    let mut cmd = quiet_command(exe);
    cmd.arg("-version");
    let out = tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Some(stdout.lines().next()?.trim().to_string())
}

#[derive(Debug, Clone)]
pub struct FfmpegPaths {
    pub ffmpeg: PathBuf,
    pub ffprobe: Option<PathBuf>,
    source: &'static str,
}

/// The last custom path that answered `-version`. Failures are not remembered,
/// so fixing the file on disk works without a restart.
static VALID_CUSTOM: Mutex<Option<PathBuf>> = Mutex::new(None);

async fn custom_ffmpeg(app: &AppHandle) -> Option<PathBuf> {
    let configured = load_settings(app).custom_ffmpeg_path?;
    let mut path = PathBuf::from(configured.trim().trim_matches('"'));
    if !path.is_absolute() {
        return None;
    }
    if path.is_dir() {
        path = path.join("ffmpeg.exe");
    }
    if !is_launchable(&path) {
        return None;
    }
    let known = lock(&VALID_CUSTOM).as_ref() == Some(&path);
    if !known {
        probe_version_line(&path).await?;
        *lock(&VALID_CUSTOM) = Some(path.clone());
    }
    Some(path)
}

/// Where ffmpeg is, without running it (except once per custom path). Cheap
/// enough to call for every file of a large Explorer selection.
pub async fn locate_ffmpeg(app: &AppHandle) -> Option<FfmpegPaths> {
    let (ffmpeg, source) = match custom_ffmpeg(app).await {
        Some(p) => (p, "custom"),
        None => (find_in_path("ffmpeg.exe")?, "path"),
    };
    let ffprobe = ffmpeg
        .parent()
        .map(|dir| dir.join("ffprobe.exe"))
        .filter(|p| is_launchable(p))
        .or_else(|| find_in_path("ffprobe.exe"));
    Some(FfmpegPaths { ffmpeg, ffprobe, source })
}

/// Parses the version token from the first line of `ffmpeg -version`.
/// Returns the version and whether it's a git/dated build, which can't be
/// compared with release numbers:
/// - `ffmpeg version 7.1-full_build-www.gyan.dev Copyright (c) ...` -> ("7.1", false)
/// - `ffmpeg version n7.1 Copyright ...` -> ("7.1", false)
/// - `ffmpeg version N-117452-gabcdef1234 Copyright ...` -> ("N-117452-gabcdef1234", true)
/// - `ffmpeg version 2024-11-03-git-abcdef-full_build ...` -> (the whole token, true)
pub fn parse_ffmpeg_version(first_line: &str) -> (String, bool) {
    let token = first_line.split_whitespace().nth(2).unwrap_or("unknown");
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("n-") || lower.starts_with("git") || lower.contains("-git") {
        return (token.to_string(), true);
    }

    // Drop vendor suffixes (`-full_build-…`) and the `n`/`v` tag prefix.
    let base = token.split('-').next().unwrap_or(token).trim_start_matches(['n', 'v']);
    if base.contains('.') && is_dotted_number(base) {
        (base.to_string(), false)
    } else {
        (token.to_string(), true)
    }
}

/// `7`, `7.1`, `7.0.2`: digits separated by single dots, nothing else.
pub fn is_dotted_number(s: &str) -> bool {
    s.split('.').all(|part| part.parse::<u64>().is_ok() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// Version of the ffmpeg jobs would use, plus the git-build flag.
pub async fn installed_version(app: &AppHandle) -> Option<(String, bool)> {
    let paths = locate_ffmpeg(app).await?;
    Some(parse_ffmpeg_version(&probe_version_line(&paths.ffmpeg).await?))
}

/// WinGet unpacks to `…\WinGet\Packages\Gyan.FFmpeg_<source>\…` and puts links on PATH.
fn is_winget_managed(ffmpeg: &Path) -> bool {
    std::fs::canonicalize(ffmpeg)
        .map(|p| p.to_string_lossy().to_ascii_lowercase().contains(r"\gyan.ffmpeg_"))
        .unwrap_or(false)
}

async fn detect_ffmpeg(app: &AppHandle) -> FfmpegStatus {
    let paths = locate_ffmpeg(app).await;
    let ffmpeg = paths.as_ref().map(|p| p.ffmpeg.clone());
    let ffprobe = paths.as_ref().and_then(|p| p.ffprobe.clone());

    let probe = |exe: Option<PathBuf>| async move {
        match exe {
            Some(p) => probe_version_line(&p).await,
            None => None,
        }
    };
    let (ffmpeg_line, ffprobe_line) = tokio::join!(probe(ffmpeg.clone()), probe(ffprobe.clone()));

    let installed = ffmpeg_line.is_some();
    let ffprobe_available = installed && ffprobe_line.is_some();
    let version = ffmpeg_line.as_deref().map(parse_ffmpeg_version);
    let text = |p: PathBuf| p.to_string_lossy().to_string();
    FfmpegStatus {
        installed,
        is_git_build: version.as_ref().is_some_and(|(_, git)| *git),
        version: version.map(|(v, _)| v),
        raw_first_line: ffmpeg_line,
        winget_managed: installed && ffmpeg.as_deref().is_some_and(is_winget_managed),
        executable_path: ffmpeg.filter(|_| installed).map(text),
        ffprobe_available,
        ffprobe_path: ffprobe.filter(|_| ffprobe_available).map(text),
        source: paths.filter(|_| installed).map(|p| p.source.to_string()),
        winget_available: find_in_path("winget.exe").is_some(),
    }
}

#[tauri::command]
pub async fn check_ffmpeg(app: AppHandle) -> Result<FfmpegStatus, String> {
    let status = detect_ffmpeg(&app).await;
    if status.installed {
        set_missing_ffmpeg_alert(&app, None);
    }
    Ok(status)
}

// ---------------------------------------------------------------------------
// WinGet install / update
// ---------------------------------------------------------------------------

/// Lives in Rust so the log and the running flag survive page navigation.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InstallState {
    pub running: bool,
    pub lines: Vec<String>,
    /// `None` until a run has finished.
    pub success: Option<bool>,
}

static INSTALL: Mutex<InstallState> = Mutex::new(InstallState {
    running: false,
    lines: Vec::new(),
    success: None,
});

pub fn is_install_running() -> bool {
    lock(&INSTALL).running
}

/// Applies a change and broadcasts the whole state. Emitting under the lock
/// keeps events in order (`emit` only queues work for the event loop).
fn update_install(app: &AppHandle, f: impl FnOnce(&mut InstallState)) {
    let mut state = lock(&INSTALL);
    f(&mut state);
    let excess = state.lines.len().saturating_sub(MAX_INSTALL_LINES);
    state.lines.drain(..excess);
    let _ = app.emit("ffmpeg-install-state", &*state);
}

/// WinGet redraws its spinner and progress bar with `\r`; keep what would be
/// left on screen and drop lines that are only decoration.
fn clean_winget_line(line: &str) -> Option<&str> {
    let visible = line.rsplit('\r').next().unwrap_or(line).trim();
    visible.chars().any(char::is_alphanumeric).then_some(visible)
}

async fn run_winget(app: &AppHandle, winget: &Path, args: &[&str]) -> Result<String, String> {
    let mut child = quiet_command(winget)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to launch WinGet: {}", e))?;

    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let log = |line: &str| {
        if let Some(l) = clean_winget_line(line) {
            update_install(app, |s| s.lines.push(l.to_string()));
        }
    };
    let read_out = async {
        if let Some(out) = stdout {
            for_each_line(out, log).await;
        }
    };
    let read_err = async {
        if let Some(err) = stderr {
            for_each_line(err, log).await;
        }
    };
    let (status, _, _) = tokio::join!(child.wait(), read_out, read_err);
    let status = status.map_err(|e| format!("Failed while waiting for WinGet: {}", e))?;

    if status.success() {
        Ok("Done. If FFmpeg was just installed, restart FFMPEG-Toolkit so it sees the new PATH.".into())
    } else if status.code() == Some(WINGET_NO_UPGRADE) {
        Ok("FFmpeg is already up to date in WinGet.".into())
    } else {
        Err(format!("WinGet failed (exit code {}).", status.code().unwrap_or(-1)))
    }
}

#[tauri::command]
pub fn get_install_state() -> InstallState {
    lock(&INSTALL).clone()
}

#[tauri::command]
pub async fn install_or_update_ffmpeg(app: AppHandle, is_update: bool) -> Result<bool, String> {
    let winget = find_in_path("winget.exe")
        .ok_or("WinGet is not available on this system. Please download FFmpeg from gyan.dev.")?;
    let args = [
        if is_update { "upgrade" } else { "install" },
        "--id",
        "Gyan.FFmpeg",
        "-e",
        "--accept-source-agreements",
        "--accept-package-agreements",
    ];

    let mut already_running = false;
    update_install(&app, |s| {
        already_running = s.running;
        if !s.running {
            *s = InstallState {
                running: true,
                lines: vec![format!("> winget {}", args.join(" "))],
                success: None,
            };
        }
    });
    if already_running {
        return Err("WinGet is already running.".into());
    }

    let result = run_winget(&app, &winget, &args).await;
    let ok = result.is_ok();
    let message = result.unwrap_or_else(|e| e);
    update_install(&app, |s| {
        s.running = false;
        s.lines.push(message);
        s.success = Some(ok);
    });
    // The window may have been closed while WinGet kept the app alive.
    exit_if_unused(&app, Duration::ZERO);
    Ok(ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_and_git_versions() {
        let cases = [
            ("ffmpeg version 7.1-full_build-www.gyan.dev Copyright (c) 2000-2024", "7.1", false),
            ("ffmpeg version 7.0.2 Copyright", "7.0.2", false),
            ("ffmpeg version n7.1-3-g123456 Copyright", "7.1", false),
            ("ffmpeg version N-117452-gabcdef1234 Copyright", "N-117452-gabcdef1234", true),
            ("ffmpeg version 2024-11-03-git-abcdef-full_build Copyright", "2024-11-03-git-abcdef-full_build", true),
            ("garbage", "unknown", true),
        ];
        for (line, version, git) in cases {
            assert_eq!(parse_ffmpeg_version(line), (version.to_string(), git), "{line}");
        }
    }

    #[test]
    fn dotted_numbers_only() {
        for ok in ["7", "7.1", "7.0.2"] {
            assert!(is_dotted_number(ok), "{ok}");
        }
        for bad in ["", ".", "7.", "7..1", "7.1-rc", "+7.1", "<html>"] {
            assert!(!is_dotted_number(bad), "{bad}");
        }
    }

    #[test]
    fn path_lookup_skips_relative_dirs_and_folders() {
        let root = std::env::temp_dir().join(format!("fftk-path-{}", uuid::Uuid::new_v4()));
        let (a, b) = (root.join("a"), root.join("b"));
        std::fs::create_dir_all(a.join("tool.exe")).unwrap(); // a folder with the exe's name
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("tool.exe"), "").unwrap();

        let var = std::env::join_paths([Path::new("."), &a, &b]).unwrap();
        assert_eq!(find_in(&var, "tool.exe"), Some(b.join("tool.exe")));
        assert_eq!(find_in(&var, "missing.exe"), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn winget_lines_keep_only_visible_text() {
        assert_eq!(clean_winget_line("  - \r  \\ \r  Found FFmpeg [Gyan.FFmpeg]"), Some("Found FFmpeg [Gyan.FFmpeg]"));
        assert_eq!(clean_winget_line("  - \r  | "), None);
        assert_eq!(clean_winget_line("-----"), None);
    }

    #[tokio::test]
    async fn line_reader_survives_invalid_utf8() {
        let mut lines = Vec::new();
        for_each_line(&b"one\r\n\xff\xfe two\nthree"[..], |l| lines.push(l.to_string())).await;
        assert_eq!(lines.len(), 3);
        assert_eq!((lines[0].as_str(), lines[2].as_str()), ("one", "three"));
    }
}
