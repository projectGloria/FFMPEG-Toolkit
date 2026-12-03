//! User-defined ffmpeg commands: data model, persistence, argv resolution and
//! Markdown export/import. Rust owns this list; the frontend only mirrors it via
//! `get_commands` + the `commands-updated` event.

use crate::actions::next_available_path;
use crate::context_menu::request_sync;
use crate::storage::{load_value, lock, save_value, unix_now};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};
use uuid::Uuid;

const COMMANDS_KEY: &str = "commands";
/// Where a `commands` value that isn't a list at all is kept before replacing it.
const UNREADABLE_KEY: &str = "commands_unreadable";

/// Serializes read-modify-write cycles on the command list. Tauri may run
/// command handlers concurrently, and the store has no compare-and-swap.
static COMMANDS_LOCK: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum FileCategory {
    Video,
    Audio,
    Image,
    Subtitle,
}

impl FileCategory {
    pub const ALL: [FileCategory; 4] = [
        FileCategory::Video,
        FileCategory::Audio,
        FileCategory::Image,
        FileCategory::Subtitle,
    ];

    pub fn label(self) -> &'static str {
        match self {
            FileCategory::Video => "Video",
            FileCategory::Audio => "Audio",
            FileCategory::Image => "Image",
            FileCategory::Subtitle => "Subtitle",
        }
    }

    /// Registry targets under `HKCU\Software\Classes\SystemFileAssociations`.
    /// The perceived type (`video`/`audio`/`image`) catches anything Windows
    /// classifies that way; explicit extensions keep working when a third-party
    /// player hijacks the association. Lists are disjoint so a file never gets
    /// two FFMPEG-Toolkit menus.
    /// `.ts` is deliberately absent: on a dev box it is TypeScript far more often than MPEG-TS.
    pub fn registry_targets(self) -> &'static [&'static str] {
        match self {
            FileCategory::Video => &[
                "video", ".mp4", ".mkv", ".avi", ".mov", ".wmv", ".flv", ".webm", ".m4v", ".mpg",
                ".mpeg", ".3gp", ".mts", ".m2ts", ".ogv",
            ],
            FileCategory::Audio => &[
                "audio", ".mp3", ".wav", ".flac", ".aac", ".m4a", ".ogg", ".opus", ".wma", ".aiff",
                ".ac3",
            ],
            FileCategory::Image => &[
                "image", ".png", ".jpg", ".jpeg", ".webp", ".bmp", ".gif", ".tif", ".tiff", ".avif",
            ],
            FileCategory::Subtitle => &[".srt", ".ass", ".ssa", ".vtt", ".sub"],
        }
    }

    /// Extensions without the dot, used for the "Run on files…" picker filter.
    pub fn extensions(self) -> Vec<String> {
        self.registry_targets()
            .iter()
            .filter_map(|t| t.strip_prefix('.'))
            .map(str::to_string)
            .collect()
    }

    fn from_heading(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().trim_end_matches('s') {
            "video" => Some(FileCategory::Video),
            "audio" => Some(FileCategory::Audio),
            "image" => Some(FileCategory::Image),
            "subtitle" => Some(FileCategory::Subtitle),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CustomCommand {
    pub id: String,
    pub category: FileCategory,
    pub label: String,
    pub args: String,
    pub output_name: String,
    pub output_ext: String,
    pub enabled: bool,
    /// Optional Explorer submenu name ("" = directly under FFMPEG-Toolkit ▶).
    /// `serde(default)` so stores written before this field existed still load.
    #[serde(default)]
    pub group: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CategoryInfo {
    pub id: FileCategory,
    pub label: &'static str,
    pub extensions: Vec<String>,
}

// ---------------------------------------------------------------------------
// Tokenizer + placeholder resolution
// ---------------------------------------------------------------------------

/// Quote-aware argv splitter. Whitespace (incl. newlines) separates tokens,
/// `"..."` and `'...'` group, and backslashes are LITERAL — these are Windows
/// paths, so POSIX shlex semantics (`\` escapes) would mangle `C:\Videos`.
pub fn tokenize(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false; // distinguishes `""` (empty arg) from "no token"
    let mut quote: Option<char> = None;

    for ch in input.chars() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            None => {
                cur.push(ch);
                in_token = true;
            }
        }
    }
    if let Some(q) = quote {
        return Err(format!("Unclosed {} quote in arguments", q));
    }
    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

/// Reads `75`, `1:15`, `0:01:15` or `1:15.5` as seconds.
fn parse_time(text: &str) -> Option<f64> {
    let text = text.trim().replace(',', ".");
    let parts: Vec<&str> = text.split(':').collect();
    let mut total = 0.0;
    for (i, part) in parts.iter().enumerate() {
        let last = i + 1 == parts.len();
        let allowed = |c: char| c.is_ascii_digit() || (last && c == '.');
        if parts.len() > 3 || !part.starts_with(|c: char| c.is_ascii_digit()) || !part.chars().all(allowed) {
            return None;
        }
        let value: f64 = part.parse().ok()?;
        // 90:00 is fine, 1:90 is a typo.
        if i > 0 && value >= 60.0 {
            return None;
        }
        total = total * 60.0 + value;
    }
    Some(total)
}

/// The part of the source a job works on, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timespan {
    pub start: f64,
    /// `None` = to the end of the file.
    pub end: Option<f64>,
}

impl Timespan {
    /// From what the user typed; an empty field means the start or end of the file.
    pub fn parse(start: &str, end: &str) -> Result<Self, String> {
        let read = |name: &str, text: &str| match text.trim() {
            "" => Ok(None),
            t => parse_time(t)
                .map(Some)
                .ok_or_else(|| format!("{} time must look like 1:30 or 0:01:30.", name)),
        };
        let (start, end) = (read("Start", start)?, read("End", end)?);
        if start.is_none() && end.is_none() {
            return Err("Enter a start time, an end time or both.".into());
        }
        let start = start.unwrap_or(0.0);
        if end.is_some_and(|e| e <= start) {
            return Err("End time must be after the start time.".into());
        }
        Ok(Self { start, end })
    }

    /// How much of a file this long (if known) is left.
    pub fn length_in(&self, duration: Option<f64>) -> Option<f64> {
        let end = match (self.end, duration) {
            (Some(e), Some(d)) => e.min(d),
            (e, d) => e.or(d)?,
        };
        Some(end - self.start)
    }
}

/// Position of every `-i` that opens the source file.
fn source_inputs(tokens: &[String]) -> Vec<usize> {
    (1..tokens.len())
        .filter(|&i| tokens[i - 1] == "-i" && tokens[i].contains("{input}"))
        .map(|i| i - 1)
        .collect()
}

/// Whether Explorer offers "With timespan" for this command.
pub fn can_cut(cmd: &CustomCommand) -> bool {
    matches!(cmd.category, FileCategory::Video | FileCategory::Audio)
        && tokenize(&cmd.args).is_ok_and(|t| !source_inputs(&t).is_empty())
}

/// Video that isn't re-encoded can only start at a keyframe.
pub fn copies_video(cmd: &CustomCommand) -> bool {
    let tokens = tokenize(&cmd.args).unwrap_or_default();
    let values = |flags: &'static [&str]| {
        let tokens = &tokens;
        tokens.windows(2).filter(move |w| flags.contains(&w[0].as_str())).map(|w| w[1].as_str())
    };
    let maps: Vec<&str> = values(&["-map"]).collect();
    let has_video = cmd.category == FileCategory::Video
        && !tokens.iter().any(|t| t == "-vn")
        && (maps.is_empty() || maps.iter().any(|m| *m == "0" || m.to_lowercase().starts_with("0:v")));
    has_video && values(&["-c", "-codec", "-c:v", "-codec:v", "-vcodec"]).last() == Some("copy")
}

const ILLEGAL_FILENAME_CHARS: &[char] = &['/', '\\', ':', '*', '?', '"', '<', '>', '|'];

pub fn validate(cmd: &CustomCommand) -> Result<(), String> {
    if cmd.label.trim().is_empty() {
        return Err("Menu text cannot be empty.".into());
    }
    if cmd.label.contains(char::is_control) {
        return Err("Menu text must be a single line without control characters.".into());
    }
    if cmd.group.contains(char::is_control) {
        return Err("Submenu name must be a single line without control characters.".into());
    }
    let tokens = tokenize(&cmd.args)?;
    if !tokens.iter().any(|t| t.contains("{input}")) {
        return Err("Arguments must contain {input}.".into());
    }
    if cmd.output_ext.is_empty() || !cmd.output_ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err("Output extension must be letters/digits only (e.g. mp4).".into());
    }
    if cmd.output_name.trim().is_empty() {
        return Err("Output name cannot be empty (use {name} for the source name).".into());
    }
    if cmd.output_name.contains(ILLEGAL_FILENAME_CHARS) || cmd.output_name.contains(char::is_control) {
        return Err("Output name contains characters not allowed in file names.".into());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ResolvedInvocation {
    /// User argv after placeholder substitution (no ffmpeg binary, no progress flags).
    pub argv: Vec<String>,
    /// `Some` only when the args reference `{output}`.
    pub output_path: Option<String>,
    /// The file ffmpeg is told to write. Differs from `output_path` only when
    /// that name would be read as a frame-number pattern; rename it afterwards.
    pub write_path: Option<String>,
    /// A successful run must leave a file at `write_path`.
    pub expect_output: bool,
    pub warnings: Vec<String>,
}

fn stem_of(input: &Path) -> String {
    input
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "output".into())
}

/// The first free output path for this command next to `input`.
pub fn output_path_for(cmd: &CustomCommand, input: &Path) -> PathBuf {
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    next_available_path(dir, &cmd.output_name.replace("{name}", &stem_of(input)), &cmd.output_ext)
}

/// Replaces placeholders in one pass, so a file that is itself called
/// `{ext}.mp4` isn't expanded a second time.
fn substitute(token: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(token.len());
    let mut rest = token;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        match vars.iter().find(|(key, _)| rest.starts_with(key)) {
            Some((key, value)) => {
                out.push_str(value);
                rest = &rest[key.len()..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// ffmpeg's image writer reads `%d` / `%03d` in a file name as a frame number,
/// and `My%20diagram` contains one.
fn has_frame_pattern(name: &str) -> bool {
    name.split('%')
        .skip(1)
        .any(|after| after.trim_start_matches(|c: char| c.is_ascii_digit()).starts_with('d'))
}

/// Codec for copying subtitles into MKV: everything can be copied except the
/// MP4 text format. Without probe data the container decides.
fn mkv_sub_codec(in_ext: &str, sub_codecs: Option<&[String]>) -> &'static str {
    let has_mov_text = match sub_codecs {
        Some(codecs) => codecs.iter().any(|c| c == "mov_text"),
        None => ["mp4", "m4v", "mov", "3gp"].iter().any(|e| in_ext.eq_ignore_ascii_case(e)),
    };
    if has_mov_text {
        "srt"
    } else {
        "copy"
    }
}

pub fn resolve(cmd: &CustomCommand, input_path: &str) -> Result<ResolvedInvocation, String> {
    resolve_with(cmd, input_path, None, None)
}

/// Resolves a command against a concrete input file. Tokenize FIRST, substitute
/// SECOND: a path with spaces then stays a single argv entry with zero quoting,
/// because we spawn ffmpeg directly (no shell re-splits it).
/// `sub_codecs` are the input's subtitle codecs, when it has been probed.
/// `span` limits the run to a part of the source.
pub fn resolve_with(
    cmd: &CustomCommand,
    input_path: &str,
    sub_codecs: Option<&[String]>,
    span: Option<Timespan>,
) -> Result<ResolvedInvocation, String> {
    validate(cmd)?;
    let input = Path::new(input_path);
    let dir = input.parent().unwrap_or_else(|| Path::new("."));
    let stem = stem_of(input);
    let in_ext = input
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();

    let mut tokens = tokenize(&cmd.args)?;
    // Forgive users who paste the whole line including the binary name.
    if tokens
        .first()
        .map(|t| t.eq_ignore_ascii_case("ffmpeg") || t.eq_ignore_ascii_case("ffmpeg.exe"))
        .unwrap_or(false)
    {
        tokens.remove(0);
    }
    if let Some(span) = span {
        let inputs = source_inputs(&tokens);
        if inputs.is_empty() {
            return Err("This command can't be cut: its arguments have no `-i {input}`.".into());
        }
        // As input options: the seek is fast, re-encodes still start on the exact
        // frame, and filters only see the chosen part. Last to first, so the
        // positions stay valid; right before `-i`, so they win over the user's.
        for i in inputs.into_iter().rev() {
            let mut cut = vec!["-ss".to_string(), span.start.to_string()];
            if let Some(end) = span.end {
                // `-t`, because ffmpeg lets a user's own `-t` beat `-to`.
                let length = ((end - span.start) * 1e6).round() / 1e6;
                cut.extend(["-t".to_string(), length.to_string()]);
            }
            tokens.splice(i..i, cut);
        }
    }

    let mut warnings = Vec::new();
    let mut output_path = None;
    let mut write_path = None;
    if tokens.iter().any(|t| t.contains("{output}")) {
        let output = output_path_for(cmd, input);
        let name = output.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        // A `%` in the template is the user asking for an image sequence.
        let write = if has_frame_pattern(&name) && !cmd.output_name.contains('%') {
            let id = Uuid::new_v4().simple().to_string();
            dir.join(format!("fftk-{}.{}", &id[..8], cmd.output_ext))
        } else {
            output.clone()
        };
        output_path = Some(output.to_string_lossy().to_string());
        write_path = Some(write.to_string_lossy().to_string());
    } else {
        warnings.push(
            "Arguments don't contain {output}; the output file won't be tracked or protected from overwrite."
                .into(),
        );
    }
    let expect_output = tokens.iter().any(|t| t == "{output}")
        && !cmd.output_name.contains('%')
        && !tokens.windows(2).any(|w| w[0] == "-f" && w[1] == "null");

    let dir_s = dir.to_string_lossy();
    let vars = [
        ("{input}", input_path),
        ("{output}", write_path.as_deref().unwrap_or_default()),
        ("{dir}", &*dir_s),
        ("{name}", &*stem),
        ("{ext}", &*in_ext),
        ("{sub_codec}", mkv_sub_codec(&in_ext, sub_codecs)),
    ];
    let argv = tokens.iter().map(|t| substitute(t, &vars)).collect();

    Ok(ResolvedInvocation {
        argv,
        output_path,
        write_path,
        expect_output,
        warnings,
    })
}

/// Human-readable command line for previews / error reports.
pub fn display_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.is_empty() || a.contains(char::is_whitespace) {
                format!("\"{}\"", a)
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// Markdown export / import
// ---------------------------------------------------------------------------

pub fn render_markdown(cmds: &[CustomCommand]) -> String {
    let mut out = String::from("# FFMPEG-Toolkit Commands\n");
    for cat in FileCategory::ALL {
        let in_cat: Vec<_> = cmds.iter().filter(|c| c.category == cat).collect();
        if in_cat.is_empty() {
            continue;
        }
        out.push_str(&format!("\n## {}\n", cat.label()));
        for c in in_cat {
            // Only written when set, so exports of ungrouped commands look as before.
            let group = if c.group.is_empty() { String::new() } else { format!("- Submenu: {}\n", c.group) };
            out.push_str(&format!(
                "\n### {}\n- Output: `{}.{}`\n{}- Enabled: {}\n\n```ffmpeg\n{}\n```\n",
                c.label.trim(),
                c.output_name,
                c.output_ext,
                group,
                if c.enabled { "yes" } else { "no" },
                c.args.trim_end()
            ));
        }
    }
    out
}

/// Line-based state machine. Unknown lines are ignored so hand-written notes in
/// the .md survive an import. Every parsed command gets a fresh id.
pub fn parse_markdown(md: &str) -> Vec<CustomCommand> {
    let mut result = Vec::new();
    let mut category: Option<FileCategory> = None;
    let mut current: Option<CustomCommand> = None;
    let mut in_fence = false;
    let mut fence_buf: Vec<&str> = Vec::new();

    let flush = |current: &mut Option<CustomCommand>, result: &mut Vec<CustomCommand>| {
        if let Some(c) = current.take() {
            if !c.args.trim().is_empty() {
                result.push(c);
            }
        }
    };

    // Notepad and PowerShell like to add a byte-order mark.
    for line in md.trim_start_matches('\u{feff}').lines() {
        if in_fence {
            if line.trim_start().starts_with("```") {
                in_fence = false;
                if let Some(c) = current.as_mut() {
                    c.args = fence_buf.join("\n").trim().to_string();
                }
                fence_buf.clear();
            } else {
                fence_buf.push(line);
            }
            continue;
        }

        let t = line.trim();
        if let Some(h) = t.strip_prefix("### ") {
            flush(&mut current, &mut result);
            if let Some(cat) = category {
                current = Some(CustomCommand {
                    id: Uuid::new_v4().to_string(),
                    category: cat,
                    label: h.trim().to_string(),
                    args: String::new(),
                    output_name: "{name}".into(),
                    output_ext: "mp4".into(),
                    enabled: true,
                    group: String::new(),
                });
            }
        } else if let Some(h) = t.strip_prefix("## ") {
            flush(&mut current, &mut result);
            category = FileCategory::from_heading(h);
        } else if t.starts_with("```") {
            in_fence = true;
        } else if let Some(c) = current.as_mut() {
            if let Some(v) = t.strip_prefix("- Output:") {
                let v = v.trim().trim_matches('`');
                if let Some((name, ext)) = v.rsplit_once('.') {
                    c.output_name = name.to_string();
                    c.output_ext = ext.to_string();
                }
            } else if let Some(v) = t.strip_prefix("- Submenu:") {
                c.group = v.trim().to_string();
            } else if let Some(v) = t.strip_prefix("- Enabled:") {
                c.enabled = !matches!(v.trim().to_ascii_lowercase().as_str(), "no" | "false");
            }
        }
    }
    // A forgotten closing fence at the end of the file still counts.
    if let (true, Some(c)) = (in_fence, current.as_mut()) {
        c.args = fence_buf.join("\n").trim().to_string();
    }
    flush(&mut current, &mut result);
    result
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// Splits the stored list into commands we understand and items we don't (a
/// category from a newer build, a hand edit). The latter are carried along on
/// every save instead of one bad item emptying the whole list.
fn parse_stored(value: Value) -> (Vec<CustomCommand>, Vec<Value>) {
    let mut cmds = Vec::new();
    let mut unreadable = Vec::new();
    if let Value::Array(items) = value {
        for item in items {
            match CustomCommand::deserialize(&item) {
                Ok(c) => cmds.push(c),
                Err(_) => unreadable.push(item),
            }
        }
    }
    (cmds, unreadable)
}

pub fn load_commands(app: &AppHandle) -> Vec<CustomCommand> {
    load_value(app, COMMANDS_KEY).map(|v| parse_stored(v).0).unwrap_or_default()
}

/// Persist, broadcast, and schedule a registry sync. Caller must hold
/// `COMMANDS_LOCK`. Sync problems are reported by `context_menu`, not here: the
/// command itself was saved.
fn commit(app: &AppHandle, cmds: Vec<CustomCommand>) -> Result<Vec<CustomCommand>, String> {
    let stored = load_value(app, COMMANDS_KEY);
    if let Some(v) = stored.as_ref().filter(|v| !v.is_array() && !v.is_null()) {
        save_value(app, UNREADABLE_KEY, v.clone())?;
    }
    let mut items = Vec::with_capacity(cmds.len());
    for c in &cmds {
        items.push(serde_json::to_value(c).map_err(|e| e.to_string())?);
    }
    items.extend(stored.map(|v| parse_stored(v).1).unwrap_or_default());
    save_value(app, COMMANDS_KEY, Value::Array(items))?;

    let _ = app.emit("commands-updated", &cmds);
    request_sync(app);
    Ok(cmds)
}

fn with_commands<F>(app: &AppHandle, f: F) -> Result<Vec<CustomCommand>, String>
where
    F: FnOnce(&mut Vec<CustomCommand>) -> Result<(), String>,
{
    let _guard = lock(&COMMANDS_LOCK);
    let mut cmds = load_commands(app);
    f(&mut cmds)?;
    commit(app, cmds)
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn get_categories() -> Vec<CategoryInfo> {
    FileCategory::ALL
        .iter()
        .map(|&c| CategoryInfo {
            id: c,
            label: c.label(),
            extensions: c.extensions(),
        })
        .collect()
}

#[tauri::command]
pub fn get_commands(app: AppHandle) -> Vec<CustomCommand> {
    load_commands(&app)
}

#[tauri::command]
pub fn save_command(app: AppHandle, command: CustomCommand) -> Result<Vec<CustomCommand>, String> {
    let mut command = command;
    command.label = command.label.trim().to_string();
    command.group = command.group.trim().to_string();
    command.output_ext = command.output_ext.trim().trim_start_matches('.').to_lowercase();
    validate(&command)?;
    with_commands(&app, move |cmds| {
        if command.id.is_empty() {
            command.id = Uuid::new_v4().to_string();
        }
        match cmds.iter_mut().find(|c| c.id == command.id) {
            Some(existing) => *existing = command,
            None => cmds.push(command),
        }
        Ok(())
    })
}

#[tauri::command]
pub fn delete_command(app: AppHandle, id: String) -> Result<Vec<CustomCommand>, String> {
    with_commands(&app, |cmds| {
        cmds.retain(|c| c.id != id);
        Ok(())
    })
}

/// Moves a command up/down among commands of the SAME category (the Vec is
/// global, so we swap with the nearest same-category neighbour).
#[tauri::command]
pub fn move_command(app: AppHandle, id: String, up: bool) -> Result<Vec<CustomCommand>, String> {
    with_commands(&app, |cmds| {
        let Some(i) = cmds.iter().position(|c| c.id == id) else {
            return Ok(());
        };
        let cat = cmds[i].category;
        let neighbour = if up {
            (0..i).rev().find(|&j| cmds[j].category == cat)
        } else {
            (i + 1..cmds.len()).find(|&j| cmds[j].category == cat)
        };
        if let Some(j) = neighbour {
            cmds.swap(i, j);
        }
        Ok(())
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandPreview {
    pub command_line: Option<String>,
    pub output_path: Option<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
}

#[tauri::command]
pub fn preview_command(command: CustomCommand, sample_path: String) -> CommandPreview {
    match resolve(&command, &sample_path) {
        Ok(r) => CommandPreview {
            command_line: Some(format!("ffmpeg {}", display_argv(&r.argv))),
            output_path: r.output_path,
            warnings: r.warnings,
            error: None,
        },
        Err(e) => CommandPreview {
            command_line: None,
            output_path: None,
            warnings: Vec::new(),
            error: Some(e),
        },
    }
}

#[tauri::command]
pub fn export_commands_md(app: AppHandle, path: String) -> Result<usize, String> {
    let cmds = load_commands(&app);
    std::fs::write(&path, render_markdown(&cmds))
        .map_err(|e| format!("Failed to write {}: {}", path, e))?;
    Ok(cmds.len())
}

/// First run only: if the store has never held a `commands` key, install every
/// preset. Checking key *presence* (not emptiness) matters: a user who deleted
/// all commands has an empty list and must not get the presets back.
pub fn seed_presets_on_first_run(app: &AppHandle) {
    let _guard = lock(&COMMANDS_LOCK);
    if load_value(app, COMMANDS_KEY).is_none() {
        let _ = commit(app, crate::presets::all_presets());
    }
}

/// Startup: fixes presets that older versions installed with args that fail.
pub fn upgrade_presets_on_startup(app: &AppHandle) {
    let _guard = lock(&COMMANDS_LOCK);
    let mut cmds = load_commands(app);
    if crate::presets::upgrade_legacy_presets(&mut cmds) > 0 {
        let _ = commit(app, cmds);
    }
}

/// Adds the category's presets that aren't already present (matched by label,
/// so a preset the user tweaked isn't re-added as a twin). Returns how many were added.
#[tauri::command]
pub fn add_presets(app: AppHandle, category: FileCategory) -> Result<usize, String> {
    let mut added = 0;
    with_commands(&app, |cmds| {
        for p in crate::presets::presets_for(category) {
            if !cmds.iter().any(|c| c.category == category && c.label == p.label) {
                cmds.push(p);
                added += 1;
            }
        }
        Ok(())
    })?;
    Ok(added)
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportResult {
    pub imported: usize,
    pub skipped: usize,
    pub invalid: Vec<String>,
    /// "Replace all" writes the old list here first.
    pub backup_path: Option<String>,
}

/// Merges parsed commands into `cmds`. With `replace`, the list is only cleared
/// when there is something valid to put in its place.
fn apply_import(
    cmds: &mut Vec<CustomCommand>,
    parsed: Vec<CustomCommand>,
    replace: bool,
) -> Result<ImportResult, String> {
    let mut res = ImportResult {
        imported: 0,
        skipped: 0,
        invalid: Vec::new(),
        backup_path: None,
    };
    let mut valid = Vec::new();
    for c in parsed {
        match validate(&c) {
            Ok(()) => valid.push(c),
            Err(e) => res.invalid.push(format!("{}: {}", c.label, e)),
        }
    }
    if replace {
        if valid.is_empty() {
            return Err(match res.invalid.first() {
                Some(e) => format!("Nothing was replaced: the file has no valid commands ({}).", e),
                None => "Nothing was replaced: the file has no commands.".into(),
            });
        }
        cmds.clear();
    }
    for c in valid {
        let dup = cmds
            .iter()
            .any(|e| e.category == c.category && e.label == c.label && e.args == c.args);
        if dup {
            res.skipped += 1;
        } else {
            cmds.push(c);
            res.imported += 1;
        }
    }
    Ok(res)
}

fn write_backup(app: &AppHandle, cmds: &[CustomCommand]) -> Result<String, String> {
    let write = |dir: PathBuf| -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&dir)?;
        let path = next_available_path(&dir, &format!("commands-before-import-{}", unix_now()), "md");
        std::fs::write(&path, render_markdown(cmds))?;
        Ok(path)
    };
    app.path()
        .app_data_dir()
        .map_err(|e| e.to_string())
        .and_then(|dir| write(dir.join("backups")).map_err(|e| e.to_string()))
        .map(|p| p.to_string_lossy().to_string())
        .map_err(|e| format!("Nothing was replaced: the current commands could not be backed up ({}).", e))
}

#[tauri::command]
pub fn import_commands_md(app: AppHandle, path: String, replace: bool) -> Result<ImportResult, String> {
    let md = std::fs::read_to_string(&path).map_err(|e| format!("Failed to read {}: {}", path, e))?;
    let parsed = parse_markdown(&md);
    let mut result = None;
    with_commands(&app, |cmds| {
        let before = cmds.clone();
        let mut res = apply_import(cmds, parsed, replace)?;
        if replace && !before.is_empty() {
            res.backup_path = Some(write_backup(&app, &before)?);
        }
        result = Some(res);
        Ok(())
    })?;
    result.ok_or_else(|| "Import did not run.".into())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(args: &str) -> CustomCommand {
        CustomCommand {
            id: "x".into(),
            category: FileCategory::Video,
            label: "WhatsApp".into(),
            args: args.into(),
            output_name: "{name}_wa".into(),
            output_ext: "mp4".into(),
            enabled: true,
            group: String::new(),
        }
    }

    #[test]
    fn tokenize_quotes_and_backslashes() {
        let t = tokenize(r#"-i {input} -vf "scale=-2:720, fps=30" -metadata title='a b' C:\out\x.mp4"#)
            .unwrap();
        assert_eq!(
            t,
            vec!["-i", "{input}", "-vf", "scale=-2:720, fps=30", "-metadata", "title=a b", r"C:\out\x.mp4"]
        );
    }

    #[test]
    fn tokenize_empty_quoted_arg_and_newlines() {
        assert_eq!(tokenize("-a \"\"\n  -b").unwrap(), vec!["-a", "", "-b"]);
        assert!(tokenize("-vf \"oops").is_err());
    }

    #[test]
    fn resolve_keeps_spaced_paths_as_one_token() {
        let r = resolve(&cmd("ffmpeg -i {input} -c:v libx264 {output}"), r"C:\My Videos\clip one.mkv").unwrap();
        assert_eq!(r.argv[0], "-i"); // leading "ffmpeg" stripped
        assert_eq!(r.argv[1], r"C:\My Videos\clip one.mkv");
        assert_eq!(r.argv.last().unwrap(), r"C:\My Videos\clip one_wa.mp4");
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn times_are_read_as_typed() {
        for (text, want) in [("75", 75.0), ("1:15", 75.0), ("0:01:15", 75.0), (" 1:15.5 ", 75.5), ("1:15,5", 75.5), ("90:00", 5400.0), ("1:00:00", 3600.0)] {
            assert_eq!(parse_time(text), Some(want), "{text}");
        }
        for text in ["", "abc", "1:", ":15", "1:75", "1:75:00", "-5", "1.5:00", "1e5", "inf", "1:2:3:4", "1.2.3"] {
            assert_eq!(parse_time(text), None, "{text}");
        }
    }

    #[test]
    fn timespan_needs_a_sensible_range() {
        assert_eq!(Timespan::parse("10", "1:00"), Ok(Timespan { start: 10.0, end: Some(60.0) }));
        assert_eq!(Timespan::parse("10", " "), Ok(Timespan { start: 10.0, end: None }));
        assert_eq!(Timespan::parse("", "5"), Ok(Timespan { start: 0.0, end: Some(5.0) }));
        for (start, end) in [("", ""), ("10", "10"), ("10", "5"), ("", "0"), ("x", "5"), ("1", "y")] {
            assert!(Timespan::parse(start, end).is_err(), "{start}-{end}");
        }
        let span = Timespan { start: 10.0, end: Some(60.0) };
        assert_eq!(span.length_in(Some(30.0)), Some(20.0));
        assert_eq!(span.length_in(None), Some(50.0));
        assert_eq!(Timespan { start: 10.0, end: None }.length_in(None), None);
    }

    #[test]
    fn timespan_goes_right_before_the_source() {
        let cut = |args: &str, end| {
            resolve_with(&cmd(args), r"C:\a b.mkv", None, Some(Timespan { start: 1.5, end })).map(|r| r.argv)
        };
        let argv = cut("ffmpeg -ss 3 -i {input} -i logo.png -c copy out.mkv", Some(20.0)).unwrap();
        assert_eq!(argv[..10], ["-ss", "3", "-ss", "1.5", "-t", "18.5", "-i", r"C:\a b.mkv", "-i", "logo.png"]);
        let argv = cut("-i {input} -i {input} x.mp4", None).unwrap();
        assert_eq!(argv[..8], ["-ss", "1.5", "-i", r"C:\a b.mkv", "-ss", "1.5", "-i", r"C:\a b.mkv"]);
        assert!(cut("-f lavfi -i movie={dir}/x -metadata t={input} x.mp4", None).is_err());
    }

    #[test]
    fn only_kept_video_counts_as_copied() {
        use crate::presets::presets_for;
        let video = presets_for(FileCategory::Video);
        assert!(video.iter().all(can_cut));
        assert!(presets_for(FileCategory::Audio).iter().all(can_cut));
        assert!(!presets_for(FileCategory::Image).iter().any(can_cut));
        let copied: Vec<_> = video.iter().filter(|c| copies_video(c)).map(|c| c.label.as_str()).collect();
        assert_eq!(copied, ["Remux to MP4 (no re-encode · lossless)", "Remux to MKV (no re-encode · lossless)"]);
    }

    #[test]
    fn resolve_without_output_warns() {
        let r = resolve(&cmd("-i {input} {dir}\\{name}_%03d.png"), r"C:\v\a.mkv").unwrap();
        assert_eq!(r.argv[2], r"C:\v\a_%03d.png");
        assert!(r.output_path.is_none());
        assert_eq!(r.warnings.len(), 1);
    }

    #[test]
    fn validate_rejects_missing_input_and_control_characters() {
        assert!(validate(&cmd("-c copy {output}")).is_err());
        let good = cmd("-i {input} {output}");
        assert!(validate(&good).is_ok());
        for bad in ["a\nb", "a\rb", "a\0b", "a\tb"] {
            assert!(validate(&CustomCommand { label: bad.into(), ..good.clone() }).is_err());
            assert!(validate(&CustomCommand { group: bad.into(), ..good.clone() }).is_err());
            assert!(validate(&CustomCommand { output_name: bad.into(), ..good.clone() }).is_err());
        }
    }

    #[test]
    fn file_names_that_look_like_placeholders_stay_literal() {
        let r = resolve(&cmd("-i {input} -metadata title={name} {x} {output}"), r"C:\v\{ext} {dir}.mkv").unwrap();
        assert_eq!(
            r.argv,
            ["-i", r"C:\v\{ext} {dir}.mkv", "-metadata", "title={ext} {dir}", "{x}", r"C:\v\{ext} {dir}_wa.mp4"]
        );
    }

    #[test]
    fn percent_names_are_written_to_a_safe_name_first() {
        let c = cmd("-i {input} {output}");
        let r = resolve(&c, r"C:\v\My%20diagram.png").unwrap();
        assert_eq!(r.output_path.as_deref(), Some(r"C:\v\My%20diagram_wa.mp4"));
        let write = r.write_path.unwrap();
        assert!(write.starts_with(r"C:\v\fftk-") && write.ends_with(".mp4") && !write.contains('%'), "{write}");
        assert_eq!(r.argv.last(), Some(&write));
        assert!(r.expect_output);

        // Not a pattern, so no detour.
        let r = resolve(&c, r"C:\v\100% real.png").unwrap();
        assert_eq!(r.output_path, r.write_path);

        // The user asked for a sequence: many files, none with the literal name.
        let seq = CustomCommand { output_name: "{name}_%03d".into(), ..c };
        let r = resolve(&seq, r"C:\v\a.mkv").unwrap();
        assert_eq!(r.write_path.as_deref(), Some(r"C:\v\a_%03d.mp4"));
        assert!(!r.expect_output);
    }

    #[test]
    fn null_muxer_is_not_expected_to_write_a_file() {
        assert!(!resolve(&cmd("-i {input} -f null {output}"), r"C:\v\a.mkv").unwrap().expect_output);
    }

    #[test]
    fn sub_codec_converts_only_mp4_text() {
        let c = cmd("-i {input} -c copy -c:s {sub_codec} {output}");
        let codec = |path: &str, probed: Option<&[String]>| resolve_with(&c, path, probed, None).unwrap().argv[5].clone();
        let (text, ass) = (["mov_text".to_string()], ["ass".to_string()]);
        assert_eq!(codec(r"C:\a.mp4", Some(&text)), "srt");
        assert_eq!(codec(r"C:\a.mkv", Some(&ass)), "copy");
        assert_eq!(codec(r"C:\a.mp4", Some(&[])), "copy");
        assert_eq!(codec(r"C:\a.MP4", None), "srt");
        assert_eq!(codec(r"C:\a.mkv", None), "copy");
    }

    #[test]
    fn unreadable_items_do_not_empty_the_list() {
        let good = serde_json::to_value(cmd("-i {input} {output}")).unwrap();
        let mut future = good.clone();
        future["category"] = "hologram".into();
        let (cmds, unreadable) = parse_stored(Value::Array(vec![future.clone(), good]));
        assert_eq!(cmds, [cmd("-i {input} {output}")]);
        assert_eq!(unreadable, [future]);
    }

    #[test]
    fn replace_needs_something_valid_and_merge_skips_duplicates() {
        let (a, b, bad) = (cmd("-i {input} {output}"), cmd("-i {input} -vn {output}"), cmd("oops"));
        let mut list = vec![a.clone()];
        assert!(apply_import(&mut list, vec![], true).is_err());
        assert!(apply_import(&mut list, vec![bad.clone()], true).is_err());
        assert_eq!(list, [a.clone()]);

        let r = apply_import(&mut list, vec![a.clone(), b.clone(), bad], false).unwrap();
        assert_eq!((r.imported, r.skipped, r.invalid.len()), (1, 1, 1));
        assert_eq!(list, [a, b.clone()]);

        apply_import(&mut list, vec![b.clone()], true).unwrap();
        assert_eq!(list, [b]);
    }

    #[test]
    fn markdown_tolerates_bom_and_unclosed_fence() {
        let p = parse_markdown("\u{feff}## Video\r\n### A\r\n```ffmpeg\r\n-i {input} {output}\r\n");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].args, "-i {input} {output}");
    }

    #[test]
    fn markdown_round_trip() {
        let mut a = cmd(r#"-i {input} -vf "scale=-2:720" -c:a aac {output}"#);
        a.label = "Convert to WhatsApp video".into();
        let mut b = cmd("-i {input} -vn -c:a libmp3lame -q:a 2 {output}");
        b.category = FileCategory::Audio;
        b.label = "To MP3".into();
        b.output_ext = "mp3".into();
        b.enabled = false;
        b.group = "Extract audio".into();
        let md = render_markdown(&[a.clone(), b.clone()]);
        let parsed = parse_markdown(&md);
        assert_eq!(parsed.len(), 2);
        for (orig, got) in [a, b].iter().zip(parsed.iter()) {
            assert_eq!(
                (&orig.category, &orig.label, &orig.args, &orig.output_name, &orig.output_ext, orig.enabled, &orig.group),
                (&got.category, &got.label, &got.args, &got.output_name, &got.output_ext, got.enabled, &got.group)
            );
        }
    }

    #[test]
    fn markdown_ignores_notes() {
        let md = "# x\nsome note\n## Images\n### Thumb\nblah\n- Output: `{name}_t.jpg`\n```ffmpeg\n-i {input}\n  -frames:v 1 {output}\n```\n";
        let p = parse_markdown(md);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].category, FileCategory::Image);
        assert_eq!(p[0].output_ext, "jpg");
        assert_eq!(p[0].args, "-i {input}\n  -frames:v 1 {output}");
    }
}
