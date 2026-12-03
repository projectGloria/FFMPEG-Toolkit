//! The job queue, the ffmpeg runs, and the rules for when windows show and when
//! the app may exit.

use crate::child_guard;
use crate::commands::{
    copies_video, display_argv, load_commands, output_path_for, resolve_with, CustomCommand, FileCategory,
    ResolvedInvocation, Timespan,
};
use crate::context_menu::flush_sync;
use crate::ffmpeg::{for_each_line, is_install_running, locate_ffmpeg, quiet_command};
use crate::settings::{load_settings, LaunchMode};
use crate::storage::lock;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

const MISSING_FFMPEG: &str =
    "FFmpeg is not installed or could not be found. Please install FFmpeg or configure its custom path.";

/// Time for a toast to reach Windows, and for the user to see "Completed".
const LINGER: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobItem {
    pub id: String,
    /// Snapshot taken at enqueue time: editing/deleting the command later must
    /// not change what an already-queued job runs.
    pub command: CustomCommand,
    pub input_path: String,
    /// Only this part of the input, when the user asked for a cut.
    #[serde(skip)]
    pub timespan: Option<Timespan>,
    pub file_name: String,
    pub folder_path: String,
    pub output_files: Vec<String>,
    pub state: JobState,
    pub progress: f64, // 0.0..=100.0
    /// False when the input has no duration (still images) → UI shows an indeterminate bar.
    pub has_progress: bool,
    pub status_detail: String,
    pub error: Option<String>,
    /// Resolved command line, for debugging failed jobs.
    pub command_line: Option<String>,
}

impl JobItem {
    fn new(command: CustomCommand, input_path: String, timespan: Option<Timespan>) -> Self {
        let path = Path::new(&input_path);
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| input_path.clone());
        let folder_path = path.parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        Self {
            id: Uuid::new_v4().to_string(),
            command,
            file_name,
            folder_path,
            input_path,
            timespan,
            output_files: Vec::new(),
            state: JobState::Queued,
            progress: 0.0,
            has_progress: true,
            status_detail: "Queued".into(),
            error: None,
            command_line: None,
        }
    }

    fn apply(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Completed(output) => {
                self.state = JobState::Completed;
                self.progress = 100.0;
                self.has_progress = true;
                self.status_detail = match &output {
                    Some(p) => format!("Completed → {}", file_name(p)),
                    None => "Completed".into(),
                };
                self.output_files = output.iter().map(|p| p.to_string_lossy().to_string()).collect();
            }
            Outcome::Failed { detail, error } => {
                self.state = JobState::Failed;
                self.status_detail = detail;
                self.error = Some(error);
            }
            Outcome::Cancelled => {
                self.state = JobState::Cancelled;
                self.status_detail = "Cancelled by user".into();
            }
        }
    }
}

enum Outcome {
    /// The created file, when there is exactly one we know of.
    Completed(Option<PathBuf>),
    Failed { detail: String, error: String },
    Cancelled,
}

impl Outcome {
    fn failed(detail: &str, error: impl Into<String>) -> Self {
        Self::Failed {
            detail: detail.into(),
            error: error.into(),
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Queue state
// ---------------------------------------------------------------------------

/// A "With timespan" launch waiting for its start and end time.
#[derive(Debug, Clone, Serialize)]
pub struct TimespanPrompt {
    pub id: String,
    pub command_id: String,
    pub label: String,
    /// Explorer starts one process per selected file; they all share one prompt.
    pub files: Vec<String>,
    /// Length of the first file in seconds, once it's known.
    pub duration: Option<f64>,
    /// The video isn't re-encoded, so the cut can't start at an exact frame.
    pub keyframe_start: bool,
}

#[derive(Default)]
struct QueueInner {
    jobs: Vec<JobItem>,
    /// The running job and how to cancel it.
    current: Option<(String, watch::Sender<bool>)>,
    worker_running: bool,
    /// Launches that were accepted but haven't added their jobs yet.
    pending: usize,
    quitting: bool,
    /// A job failed since the worker last started: keep the popup open.
    run_failed: bool,
    missing_ffmpeg_alert: Option<String>,
    /// Asked one after the other, in the popup.
    prompts: Vec<TimespanPrompt>,
    /// The main window is in use (shown, or minimized by the user).
    main_open: bool,
    /// Started with `--tray`: stay alive with no window and no work.
    resident: bool,
    /// Tab the main window should switch to, kept until its page has loaded.
    pending_tab: Option<String>,
}

/// All decisions ("is there work left?", "who starts the worker?") are made
/// under one lock, so a job can't slip in between a check and an exit.
#[derive(Default)]
pub struct AppJobQueue {
    inner: Mutex<QueueInner>,
    /// Keeps `jobs-updated` snapshots in order.
    emit_lock: Mutex<()>,
}

/// Counts as work until dropped, so the app doesn't exit under a launch that is
/// still looking for ffmpeg.
pub struct PendingLaunch(Arc<AppJobQueue>);

impl Drop for PendingLaunch {
    fn drop(&mut self) {
        lock(&self.0.inner).pending -= 1;
    }
}

impl AppJobQueue {
    fn begin_enqueue(self: &Arc<Self>) -> PendingLaunch {
        lock(&self.inner).pending += 1;
        PendingLaunch(self.clone())
    }

    /// Adds jobs. `Ok(true)` means the caller has to start the worker.
    fn push_jobs(&self, jobs: Vec<JobItem>) -> Result<bool, String> {
        let mut q = lock(&self.inner);
        if q.quitting {
            return Err("FFMPEG-Toolkit is closing. Please try again in a moment.".into());
        }
        let start = !q.worker_running && jobs.iter().any(|j| j.state == JobState::Queued);
        if start {
            q.worker_running = true;
            q.run_failed = false;
        }
        q.run_failed |= jobs.iter().any(|j| j.state == JobState::Failed);
        q.jobs.extend(jobs);
        Ok(start)
    }

    /// Claims the next job, or retires the worker when there is none.
    fn take_next(&self) -> Option<(JobItem, watch::Receiver<bool>)> {
        let mut q = lock(&self.inner);
        let Some(job) = q.jobs.iter_mut().find(|j| j.state == JobState::Queued) else {
            q.worker_running = false;
            return None;
        };
        job.state = JobState::Running;
        job.status_detail = "Starting…".into();
        let job = job.clone();
        let (tx, rx) = watch::channel(false);
        q.current = Some((job.id.clone(), tx));
        Some((job, rx))
    }

    fn finish_current(&self, outcome: Outcome) -> Option<JobItem> {
        let mut q = lock(&self.inner);
        q.run_failed |= matches!(outcome, Outcome::Failed { .. });
        let (id, _) = q.current.take()?;
        let job = q.jobs.iter_mut().find(|j| j.id == id)?;
        job.apply(outcome);
        Some(job.clone())
    }

    fn update(&self, id: &str, f: impl FnOnce(&mut JobItem)) {
        if let Some(job) = lock(&self.inner).jobs.iter_mut().find(|j| j.id == id) {
            f(job);
        }
    }

    fn request_cancel(&self, id: &str) {
        let mut q = lock(&self.inner);
        let running = match &q.current {
            Some((current, tx)) if current == id => {
                let _ = tx.send(true);
                true
            }
            _ => false,
        };
        let Some(job) = q.jobs.iter_mut().find(|j| j.id == id) else {
            return;
        };
        if running {
            job.status_detail = "Cancelling…".into();
        } else if job.state == JobState::Queued {
            job.state = JobState::Cancelled;
            job.status_detail = "Cancelled before start".into();
        }
    }

    /// Stops accepting work and cancels everything that's left.
    fn begin_quit(&self) {
        let open: Vec<String> = {
            let mut q = lock(&self.inner);
            q.quitting = true;
            let is_open = |j: &&JobItem| matches!(j.state, JobState::Queued | JobState::Running);
            q.jobs.iter().filter(is_open).map(|j| j.id.clone()).collect()
        };
        open.iter().for_each(|id| self.request_cancel(id));
    }

    fn worker_running(&self) -> bool {
        lock(&self.inner).worker_running
    }

    fn is_idle(&self) -> bool {
        let q = lock(&self.inner);
        q.pending == 0 && !q.worker_running && q.prompts.is_empty()
    }

    /// Opens a prompt, or adds the files to the open one for the same command.
    fn add_prompt(&self, command: &CustomCommand, files: Vec<String>) -> String {
        let mut q = lock(&self.inner);
        if let Some(open) = q.prompts.iter_mut().find(|p| p.command_id == command.id) {
            open.files.extend(files);
            return open.id.clone();
        }
        let id = Uuid::new_v4().to_string();
        q.prompts.push(TimespanPrompt {
            id: id.clone(),
            command_id: command.id.clone(),
            label: command.label.clone(),
            files,
            duration: None,
            keyframe_start: copies_video(command),
        });
        id
    }

    fn take_prompt(&self, id: &str) -> Option<TimespanPrompt> {
        let mut q = lock(&self.inner);
        let i = q.prompts.iter().position(|p| p.id == id)?;
        Some(q.prompts.remove(i))
    }

    fn jobs(&self) -> Vec<JobItem> {
        lock(&self.inner).jobs.clone()
    }

    pub fn set_resident(&self) {
        lock(&self.inner).resident = true;
    }
}

fn queue(app: &AppHandle) -> Arc<AppJobQueue> {
    app.state::<Arc<AppJobQueue>>().inner().clone()
}

fn emit_jobs(app: &AppHandle) {
    let q = queue(app);
    let _order = lock(&q.emit_lock);
    let _ = app.emit("jobs-updated", q.jobs());
}

fn update_job(app: &AppHandle, job_id: &str, f: impl FnOnce(&mut JobItem)) {
    queue(app).update(job_id, f);
    emit_jobs(app);
}

/// Sends the prompt to answer next, or `null`.
fn emit_prompt(app: &AppHandle) {
    let q = queue(app);
    let inner = lock(&q.inner);
    let _ = app.emit("timespan-prompt", inner.prompts.first());
}

/// Tells the windows only when something changed; returns whether it did.
pub fn set_missing_ffmpeg_alert(app: &AppHandle, alert: Option<String>) -> bool {
    let q = queue(app);
    let mut inner = lock(&q.inner);
    if inner.missing_ffmpeg_alert == alert {
        return false;
    }
    let _ = app.emit("missing-ffmpeg-error", &alert);
    inner.missing_ffmpeg_alert = alert;
    true
}

// ---------------------------------------------------------------------------
// Windows, toasts, exit
// ---------------------------------------------------------------------------

fn show_window(app: &AppHandle, label: &str) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

/// Never call this while holding the queue lock: off the main thread it waits
/// for the main thread, which may be waiting for that lock.
fn is_visible(app: &AppHandle, label: &str) -> bool {
    app.get_webview_window(label)
        .is_some_and(|w| w.is_visible().unwrap_or(false))
}

/// Every way of opening the main window goes through here. The page may still be
/// loading, so the tab is stored for `take_pending_tab` and the event is only a nudge.
pub fn show_main(app: &AppHandle, tab: Option<&str>) {
    {
        let q = queue(app);
        let mut inner = lock(&q.inner);
        inner.main_open = true;
        if let Some(tab) = tab {
            inner.pending_tab = Some(tab.to_string());
        }
    }
    show_window(app, "main");
    let _ = app.emit("navigate-tab", ());
}

/// Closing a window only hides it; the app ends once nothing needs it any more.
pub fn on_window_closed(app: &AppHandle, label: &str) {
    if let Some(w) = app.get_webview_window(label) {
        let _ = w.hide();
    }
    if label == "main" {
        lock(&queue(app).inner).main_open = false;
    } else {
        // Closing the popup is a "no" to everything it was asking.
        lock(&queue(app).inner).prompts.clear();
        emit_prompt(app);
    }
    exit_if_unused(app, Duration::ZERO);
}

pub fn send_toast(app: &AppHandle, title: &str, body: &str) {
    let _ = app.notification().builder().title(title).body(body).show();
}

fn is_unused(app: &AppHandle) -> bool {
    let q = queue(app);
    let wanted = {
        let inner = lock(&q.inner);
        inner.main_open || inner.resident || inner.quitting
    };
    !wanted && q.is_idle() && !is_install_running() && !is_visible(app, "popup")
}

/// A menu rewrite cut off halfway would leave Explorer with half a menu.
async fn finish_menu_sync(app: &AppHandle) {
    let app = app.clone();
    let flush = tauri::async_runtime::spawn_blocking(move || flush_sync(&app));
    let _ = timeout(Duration::from_secs(10), flush).await;
}

/// Ends the app after `delay` if it has no work, no open window and wasn't asked
/// to stay in the tray.
pub fn exit_if_unused(app: &AppHandle, delay: Duration) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        sleep(delay).await;
        if is_unused(&app) {
            finish_menu_sync(&app).await;
            // Something may have been launched in the meantime.
            if is_unused(&app) {
                app.exit(0);
            }
        }
    });
}

/// "Quit" in the tray: cancel what's running, clean up its partial file, exit.
pub fn quit(app: &AppHandle) {
    queue(app).begin_quit();
    emit_jobs(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = timeout(Duration::from_secs(5), async {
            while queue(&app).worker_running() {
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        finish_menu_sync(&app).await;
        app.exit(0);
    });
}

// ---------------------------------------------------------------------------
// Enqueue and worker
// ---------------------------------------------------------------------------

/// Generates a unique output file path without overwriting.
/// E.g., `<dir>/<stem>.<ext>` -> `<dir>/<stem> (1).<ext>` -> `<dir>/<stem> (2).<ext>`
pub fn next_available_path(dir: &Path, stem: &str, ext_without_dot: &str) -> PathBuf {
    let candidate = dir.join(format!("{}.{}", stem, ext_without_dot));
    if !candidate.exists() {
        return candidate;
    }
    let mut counter = 1u32;
    loop {
        let numbered = dir.join(format!("{} ({}).{}", stem, counter, ext_without_dot));
        if !numbered.exists() {
            return numbered;
        }
        counter += 1;
    }
}

/// An Explorer launch, from this process or forwarded by a second one.
/// `timespan`: ask for a start and end time first.
pub fn launch_from_cli(app: &AppHandle, command_id: String, files: Vec<String>, timespan: bool) {
    // Taken before spawning: from here on the app must not exit.
    let pending = queue(app).begin_enqueue();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let to_cut = load_commands(&app).into_iter().find(|c| timespan && c.id == command_id);
        match to_cut {
            Some(command) if locate_ffmpeg(&app).await.is_some() => open_prompt(&app, &command, files).await,
            // A deleted command or missing ffmpeg is reported right away, not
            // after the user typed the times.
            _ => {
                let _ = enqueue_and_run(&app, command_id, files, None, true).await;
            }
        }
        drop(pending);
        exit_if_unused(&app, LINGER);
    });
}

/// Asks in the popup whatever the launch mode: there is nothing to run yet.
async fn open_prompt(app: &AppHandle, command: &CustomCommand, files: Vec<String>) {
    set_missing_ffmpeg_alert(app, None);
    let q = queue(app);
    let first = files.first().cloned().unwrap_or_default();
    let id = q.add_prompt(command, files);
    emit_prompt(app);
    show_window(app, "popup");

    // Nice to know, not needed: the prompt doesn't wait for it.
    let Some(ffprobe) = locate_ffmpeg(app).await.and_then(|p| p.ffprobe) else {
        return;
    };
    let duration = probe(&ffprobe, &first).await.and_then(|p| p.duration());
    if let Some(prompt) = lock(&q.inner).prompts.iter_mut().find(|p| p.id == id && p.files[0] == first) {
        prompt.duration = duration;
    }
    emit_prompt(app);
}

/// Single entry point for UI runs and Explorer/CLI launches.
async fn enqueue_and_run(
    app: &AppHandle,
    command_id: String,
    files: Vec<String>,
    timespan: Option<Timespan>,
    from_cli: bool,
) -> Result<Vec<JobItem>, String> {
    let launch_mode = load_settings(app).launch_mode;
    if from_cli {
        match launch_mode {
            LaunchMode::Popup => show_window(app, "popup"),
            LaunchMode::MainWindow => show_main(app, Some("queue")),
            LaunchMode::Background => {}
        }
    }

    let files = files
        .iter()
        .map(|f| f.trim().trim_matches('"').to_string())
        .filter(|f| !f.is_empty());
    let Some(command) = load_commands(app).into_iter().find(|c| c.id == command_id) else {
        return Err(report_unknown_command(app, command_id, files));
    };

    if locate_ffmpeg(app).await.is_none() {
        let is_news = set_missing_ffmpeg_alert(app, Some(MISSING_FFMPEG.into()));
        // The popup shows the alert itself.
        if from_cli && launch_mode != LaunchMode::Popup {
            if launch_mode == LaunchMode::Background && is_news {
                send_toast(
                    app,
                    "FFMPEG-Toolkit: FFmpeg Missing",
                    "FFmpeg is not installed. Open FFMPEG-Toolkit to install it.",
                );
            }
            show_main(app, Some("ffmpeg"));
        }
        return Err(MISSING_FFMPEG.into());
    }
    set_missing_ffmpeg_alert(app, None);

    let q = queue(app);
    let start = q
        .push_jobs(files.map(|f| JobItem::new(command.clone(), f, timespan)).collect())
        .inspect_err(|e| {
            if from_cli {
                send_toast(app, "FFMPEG-Toolkit", e);
            }
        })?;
    emit_jobs(app);
    if start {
        tauri::async_runtime::spawn(process_queue(app.clone()));
    }
    Ok(q.jobs())
}

/// A stale registry entry can point at a deleted command. Instead of a silent
/// no-op, surface failed jobs so the user sees *why* nothing happened.
fn report_unknown_command(app: &AppHandle, command_id: String, files: impl Iterator<Item = String>) -> String {
    let error = format!(
        "Command '{}' no longer exists. Re-enable the context menu in Settings to refresh Explorer entries.",
        command_id
    );
    let command = CustomCommand {
        id: command_id,
        category: FileCategory::Video,
        label: "Unknown command".into(),
        args: String::new(),
        output_name: "{name}".into(),
        output_ext: "mp4".into(),
        enabled: false,
        group: String::new(),
    };
    let jobs = files
        .map(|f| {
            let mut job = JobItem::new(command.clone(), f, None);
            job.apply(Outcome::failed("Unknown command", error.clone()));
            job
        })
        .collect();
    if let Err(closing) = queue(app).push_jobs(jobs) {
        return closing;
    }
    emit_jobs(app);
    send_toast(app, "FFMPEG-Toolkit: Unknown command", &error);
    show_failure_if_hidden(app);
    error
}

fn any_window_visible(app: &AppHandle) -> bool {
    is_visible(app, "popup") || is_visible(app, "main")
}

/// A toast is easy to miss, so a failure must also be on screen somewhere.
fn show_failure_if_hidden(app: &AppHandle) {
    if !any_window_visible(app) {
        show_main(app, Some("queue"));
    }
}

/// The one sequential worker; `push_jobs` decides who starts it.
async fn process_queue(app: AppHandle) {
    let q = queue(&app);
    while let Some((job, cancel_rx)) = q.take_next() {
        emit_jobs(&app);
        let outcome = run_job(&app, &job, cancel_rx).await;
        let finished = q.finish_current(outcome);
        emit_jobs(&app);
        if let Some(job) = finished {
            notify_finished(&app, &job);
        }
    }

    sleep(LINGER).await;
    let settings = load_settings(&app);
    let quiet_success = {
        let inner = lock(&q.inner);
        !inner.run_failed && inner.missing_ffmpeg_alert.is_none()
    };
    // A new Explorer launch may have started the worker again meanwhile.
    if q.is_idle() && quiet_success && settings.launch_mode == LaunchMode::Popup && settings.popup_auto_close {
        if let Some(popup) = app.get_webview_window("popup") {
            let _ = popup.hide();
        }
    }
    exit_if_unused(&app, Duration::ZERO);
}

fn notify_finished(app: &AppHandle, job: &JobItem) {
    let title = format!("{} — {}", job.command.label, job.file_name);
    match job.state {
        JobState::Completed => {
            let settings = load_settings(app);
            let in_background = settings.launch_mode == LaunchMode::Background && !any_window_visible(app);
            if settings.notify_on_finish || in_background {
                let summary = match job.output_files.first() {
                    Some(p) => format!("Output: {}", file_name(Path::new(p))),
                    None => job.status_detail.clone(),
                };
                send_toast(app, &title, &summary);
            }
        }
        JobState::Failed => {
            // Errors are always surfaced, even in background mode.
            let error = job.error.as_deref().unwrap_or("Unknown error occurred");
            send_toast(app, &format!("Failed: {}", title), error);
            show_failure_if_hidden(app);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// One ffmpeg run
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProbeOutput {
    format: ProbeFormat,
    streams: Vec<ProbeStream>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProbeFormat {
    duration: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ProbeStream {
    codec_type: String,
    codec_name: String,
}

impl ProbeOutput {
    /// Seconds, used as the denominator for progress.
    fn duration(&self) -> Option<f64> {
        self.format.duration.as_ref()?.parse().ok().filter(|&d: &f64| d > 0.0)
    }

    fn subtitle_codecs(&self) -> Vec<String> {
        self.streams
            .iter()
            .filter(|s| s.codec_type == "subtitle")
            .map(|s| s.codec_name.clone())
            .collect()
    }
}

async fn probe(ffprobe: &Path, input: &str) -> Option<ProbeOutput> {
    let mut cmd = quiet_command(ffprobe);
    cmd.args(["-v", "quiet", "-print_format", "json"])
        .args(["-show_entries", "format=duration:stream=codec_type,codec_name", "-i", input]);
    // A dead network share must not hold up the queue forever.
    let output = timeout(Duration::from_secs(30), cmd.output()).await.ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

async fn cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&c| c).await;
}

async fn run_job(app: &AppHandle, job: &JobItem, mut cancel_rx: watch::Receiver<bool>) -> Outcome {
    if !Path::new(&job.input_path).exists() {
        return Outcome::failed("Failed", format!("Source file does not exist: {}", job.input_path));
    }
    let Some(paths) = locate_ffmpeg(app).await else {
        return Outcome::failed("FFmpeg missing", "FFmpeg executable could not be found.");
    };

    update_job(app, &job.id, |j| j.status_detail = "Reading file info…".into());
    let probed = match &paths.ffprobe {
        Some(ffprobe) => tokio::select! {
            p = probe(ffprobe, &job.input_path) => p,
            _ = cancelled(&mut cancel_rx) => return Outcome::Cancelled,
        },
        None => None,
    };
    let duration = probed.as_ref().and_then(ProbeOutput::duration);
    let sub_codecs = probed.as_ref().map(ProbeOutput::subtitle_codecs);
    // ffmpeg would "succeed" with an empty file.
    if job.timespan.zip(duration).is_some_and(|(span, d)| span.start >= d) {
        return Outcome::failed("Nothing to cut", "The start time is past the end of this file.");
    }
    let duration = match job.timespan {
        Some(span) => span.length_in(duration),
        None => duration,
    };

    // Resolve right before running (not at enqueue): `next_available_path` must
    // see outputs produced by earlier jobs in the same batch.
    let resolved = match resolve_with(&job.command, &job.input_path, sub_codecs.as_deref(), job.timespan) {
        Ok(r) => r,
        Err(e) => return Outcome::failed("Invalid command", e),
    };
    update_job(app, &job.id, |j| {
        j.has_progress = duration.is_some();
        j.command_line = Some(format!("ffmpeg {}", display_argv(&resolved.argv)));
        // Don't paint over "Cancelling…".
        if !*cancel_rx.borrow() {
            j.status_detail = "Running ffmpeg...".into();
        }
    });

    run_ffmpeg(&paths.ffmpeg, job, &resolved, cancel_rx, |line| {
        let Some(percent) = duration.and_then(|d| progress_percent(line, d)) else {
            return;
        };
        let changed = {
            let q = queue(app);
            let inner = lock(&q.inner);
            inner.jobs.iter().any(|j| j.id == job.id && j.progress != percent)
        };
        if changed {
            update_job(app, &job.id, |j| j.progress = percent);
        }
    })
    .await
}

/// Reads one line of ffmpeg's `-progress` output.
fn progress_percent(line: &str, duration: f64) -> Option<f64> {
    let line = line.trim();
    if line == "progress=end" {
        return Some(100.0);
    }
    // ffmpeg's `out_time_ms` is actually microseconds too (historical bug).
    let us: f64 = line
        .strip_prefix("out_time_us=")
        .or_else(|| line.strip_prefix("out_time_ms="))?
        .trim()
        .parse()
        .ok()
        .filter(|&us| us >= 0.0)?;
    let percent = (us / 1_000_000.0 / duration * 100.0).clamp(0.0, 99.5);
    Some((percent * 10.0).round() / 10.0)
}

async fn run_ffmpeg(
    ffmpeg: &Path,
    job: &JobItem,
    resolved: &ResolvedInvocation,
    mut cancel_rx: watch::Receiver<bool>,
    on_progress_line: impl FnMut(&str),
) -> Outcome {
    let mut cmd = quiet_command(ffmpeg);
    // Global options go before the user's args (ffmpeg accepts them anywhere
    // before the first output). `-nostdin` makes an unexpected overwrite prompt
    // fail fast instead of hanging forever on a pipe nobody writes to.
    cmd.args(["-hide_banner", "-nostdin", "-progress", "pipe:1", "-nostats"])
        .args(&resolved.argv)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Outcome::failed("Failed to spawn FFmpeg", format!("Failed to start FFmpeg process: {}", e)),
    };
    child_guard::end_with_app(&child);

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let read_progress = async {
        if let Some(out) = stdout {
            for_each_line(out, on_progress_line).await;
        }
    };
    // Keep only the stderr tail: ffmpeg is chatty and the error is at the end.
    let mut tail: VecDeque<String> = VecDeque::new();
    let read_errors = async {
        if let Some(err) = stderr {
            for_each_line(err, |line| {
                if tail.len() == 35 {
                    tail.pop_front();
                }
                tail.push_back(line.to_string());
            })
            .await;
        }
    };
    let wait = async {
        let result = tokio::select! {
            res = child.wait() => Some(res),
            _ = cancelled(&mut cancel_rx) => None,
        };
        if !matches!(result, Some(Ok(_))) {
            let _ = child.kill().await;
        }
        result
    };
    let (result, _, _) = tokio::join!(wait, read_progress, read_errors);
    let stderr_log = Vec::from(tail).join("\n");

    let write_path = resolved.write_path.as_ref().map(PathBuf::from);
    let remove_partial = || {
        // ffmpeg refused to touch a file that appeared meanwhile: not ours.
        if let Some(p) = write_path.as_ref().filter(|_| !stderr_log.contains("already exists")) {
            let _ = std::fs::remove_file(p);
        }
    };
    match result {
        None => {
            remove_partial();
            Outcome::Cancelled
        }
        Some(Err(e)) => {
            remove_partial();
            Outcome::failed("Process error", format!("Error waiting for FFmpeg: {}", e))
        }
        Some(Ok(status)) if !status.success() => {
            remove_partial();
            let code = status.code().map(|c| c.to_string()).unwrap_or_else(|| "unknown".into());
            Outcome::failed("FFmpeg failed", format!("FFmpeg exited with code {}.\n{}", code, stderr_log))
        }
        Some(Ok(_)) => match write_path.filter(|p| p.exists()) {
            Some(written) => Outcome::Completed(Some(move_to_final_name(job, resolved, written))),
            None if resolved.expect_output => Outcome::failed(
                "No output file",
                format!("FFmpeg reported success but did not create the output file.\n{}", stderr_log),
            ),
            None => Outcome::Completed(None),
        },
    }
}

/// Gives a file written under a temporary name (see `write_path`) its real one.
/// If that fails the result is still there, so report it where it is.
fn move_to_final_name(job: &JobItem, resolved: &ResolvedInvocation, written: PathBuf) -> PathBuf {
    if resolved.write_path == resolved.output_path {
        return written;
    }
    let target = output_path_for(&job.command, Path::new(&job.input_path));
    match std::fs::rename(&written, &target) {
        Ok(()) => target,
        Err(_) => written,
    }
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn run_command(app: AppHandle, command_id: String, files: Vec<String>) -> Result<Vec<JobItem>, String> {
    let _pending = queue(&app).begin_enqueue();
    enqueue_and_run(&app, command_id, files, None, false).await
}

#[tauri::command]
pub fn get_timespan_prompt(app: AppHandle) -> Option<TimespanPrompt> {
    lock(&queue(&app).inner).prompts.first().cloned()
}

/// Runs the prompt's files with the typed times, or drops them on `cancel`.
/// An error leaves the prompt open.
#[tauri::command]
pub async fn answer_timespan(
    app: AppHandle,
    prompt_id: String,
    start: String,
    end: String,
    cancel: bool,
) -> Result<(), String> {
    let q = queue(&app);
    let span = if cancel { None } else { Some(Timespan::parse(&start, &end)?) };
    if let Some(span) = span {
        let too_late = lock(&q.inner)
            .prompts
            .iter()
            .any(|p| p.id == prompt_id && p.files.len() == 1 && p.duration.is_some_and(|d| span.start >= d));
        if too_late {
            return Err("Start time is past the end of this file.".into());
        }
    }
    let pending = q.begin_enqueue();
    // Gone = answered twice or closed.
    let Some(prompt) = q.take_prompt(&prompt_id) else {
        return Ok(());
    };
    if span.is_some() {
        // Problems are shown the same way as for any other Explorer launch.
        let _ = enqueue_and_run(&app, prompt.command_id, prompt.files, span, true).await;
    }
    emit_prompt(&app);

    let popup_busy = {
        let inner = lock(&q.inner);
        let shows_jobs = span.is_some() || inner.worker_running;
        !inner.prompts.is_empty() || (shows_jobs && load_settings(&app).launch_mode == LaunchMode::Popup)
    };
    if !popup_busy {
        if let Some(popup) = app.get_webview_window("popup") {
            let _ = popup.hide();
        }
    }
    drop(pending);
    exit_if_unused(&app, LINGER);
    Ok(())
}

#[tauri::command]
pub fn cancel_job(app: AppHandle, job_id: String) {
    queue(&app).request_cancel(&job_id);
    emit_jobs(&app);
}

#[tauri::command]
pub fn get_jobs(app: AppHandle) -> Vec<JobItem> {
    queue(&app).jobs()
}

#[tauri::command]
pub fn clear_finished_jobs(app: AppHandle) -> Vec<JobItem> {
    let q = queue(&app);
    lock(&q.inner)
        .jobs
        .retain(|j| matches!(j.state, JobState::Queued | JobState::Running));
    emit_jobs(&app);
    q.jobs()
}

#[tauri::command]
pub fn get_missing_ffmpeg_alert(app: AppHandle) -> Option<String> {
    lock(&queue(&app).inner).missing_ffmpeg_alert.clone()
}

/// The tab requested while the main window was opening, handed out once.
#[tauri::command]
pub fn take_pending_tab(app: AppHandle) -> Option<String> {
    lock(&queue(&app).inner).pending_tab.take()
}

#[tauri::command]
pub fn open_main_window_from_popup(app: AppHandle, tab: Option<String>) {
    show_main(&app, tab.as_deref());
    if !lock(&queue(&app).inner).prompts.is_empty() {
        return;
    }
    if let Some(popup) = app.get_webview_window("popup") {
        let _ = popup.hide();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(path: &str) -> JobItem {
        let command = crate::presets::presets_for(FileCategory::Video).remove(0);
        JobItem::new(command, path.into(), None)
    }

    #[test]
    fn only_one_worker_is_started_and_it_retires() {
        let q = AppJobQueue::default();
        assert_eq!(q.push_jobs(vec![job("a")]), Ok(true));
        assert_eq!(q.push_jobs(vec![job("b")]), Ok(false));
        for name in ["a", "b"] {
            let (j, _) = q.take_next().unwrap();
            assert_eq!((j.input_path.as_str(), j.state), (name, JobState::Running));
            assert!(!q.is_idle());
            q.finish_current(Outcome::Completed(None));
        }
        assert!(q.take_next().is_none());
        assert!(q.is_idle());
        assert_eq!(q.push_jobs(vec![job("c")]), Ok(true));
    }

    #[test]
    fn cancel_reaches_running_and_queued_jobs() {
        let q = AppJobQueue::default();
        q.push_jobs(vec![job("a"), job("b"), job("c")]).unwrap();
        let (a, rx) = q.take_next().unwrap();
        let b = q.jobs()[1].id.clone();
        q.request_cancel(&b);
        assert!(!*rx.borrow());
        q.request_cancel(&a.id);
        assert!(*rx.borrow());
        q.finish_current(Outcome::Cancelled);
        assert_eq!(q.take_next().unwrap().0.input_path, "c");
        q.finish_current(Outcome::Completed(None));
        // Too late: the result stands.
        q.request_cancel(&a.id);
        let states: Vec<_> = q.jobs().iter().map(|j| j.state).collect();
        assert_eq!(states, [JobState::Cancelled, JobState::Cancelled, JobState::Completed]);
    }

    #[test]
    fn files_of_one_selection_share_a_prompt() {
        let q = AppJobQueue::default();
        let cmds = crate::presets::presets_for(FileCategory::Video);
        let a = q.add_prompt(&cmds[0], vec!["1".into()]);
        assert_eq!(q.add_prompt(&cmds[0], vec!["2".into()]), a);
        let b = q.add_prompt(&cmds[1], vec!["3".into()]);
        assert_ne!(a, b);
        assert!(!q.is_idle());
        assert_eq!(q.take_prompt(&a).unwrap().files, ["1", "2"]);
        assert!(q.take_prompt(&a).is_none());
        q.take_prompt(&b).unwrap();
        assert!(q.is_idle());
    }

    #[test]
    fn a_pending_launch_counts_as_work() {
        let q = Arc::new(AppJobQueue::default());
        let pending = q.begin_enqueue();
        assert!(!q.is_idle());
        drop(pending);
        assert!(q.is_idle());
    }

    #[test]
    fn quitting_cancels_everything_and_refuses_new_jobs() {
        let q = AppJobQueue::default();
        q.push_jobs(vec![job("a"), job("b")]).unwrap();
        let (_, rx) = q.take_next().unwrap();
        q.begin_quit();
        assert!(*rx.borrow());
        assert!(q.push_jobs(vec![job("c")]).is_err());
        q.finish_current(Outcome::Cancelled);
        assert!(q.take_next().is_none());
    }

    #[test]
    fn failures_are_remembered_until_the_next_run() {
        let q = AppJobQueue::default();
        q.push_jobs(vec![job("a")]).unwrap();
        q.take_next().unwrap();
        q.finish_current(Outcome::failed("x", "y"));
        assert!(q.take_next().is_none());
        assert!(lock(&q.inner).run_failed);
        q.push_jobs(vec![job("b")]).unwrap();
        assert!(!lock(&q.inner).run_failed);
    }

    #[test]
    fn progress_lines() {
        assert_eq!(progress_percent("out_time_us=5000000", 10.0), Some(50.0));
        assert_eq!(progress_percent("out_time_ms=5000000", 10.0), Some(50.0));
        assert_eq!(progress_percent("out_time_us=99000000", 10.0), Some(99.5));
        assert_eq!(progress_percent("out_time_us=N/A", 10.0), None);
        assert_eq!(progress_percent("out_time_us=-1", 10.0), None);
        assert_eq!(progress_percent("progress=end", 10.0), Some(100.0));
        assert_eq!(progress_percent("fps=30", 10.0), None);
    }

    #[test]
    fn probe_output_is_read_leniently() {
        let p: ProbeOutput = serde_json::from_str(
            r#"{"streams":[{"codec_type":"video","codec_name":"h264"},{"codec_type":"subtitle","codec_name":"mov_text"},
                {"codec_type":"data"}],"format":{"duration":"12.5"}}"#,
        )
        .unwrap();
        assert_eq!(p.duration(), Some(12.5));
        assert_eq!(p.subtitle_codecs(), ["mov_text"]);
        assert_eq!(serde_json::from_str::<ProbeOutput>("{}").unwrap().duration(), None);
    }
}
