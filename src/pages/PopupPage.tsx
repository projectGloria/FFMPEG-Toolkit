import React, { useState } from "react";
import { revealItemInDir } from "@tauri-apps/plugin-opener";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { AlertTriangle, Ban, CheckCircle2, ExternalLink, FolderOpen, Loader2, Scissors, XCircle } from "lucide-react";
import { api, errorText, JobItem, TimespanPrompt } from "../lib/tauri";
import { Button, IconButton, inputClass, ProgressBar } from "../components/ui";
import { TitleBar } from "../components/TitleBar";

interface Props {
  jobs: JobItem[];
  prompt: TimespanPrompt | null;
  missingFfmpegError: string | null;
}

const closePopup = () => getCurrentWindow().close().catch(console.error);
const openMain = (tab: string) => api.openMainWindowFromPopup(tab).catch(console.error);

export const PopupPage: React.FC<Props> = ({ jobs, prompt, missingFfmpegError }) => {
  // Derived each render: running > queued > most recent.
  const job = jobs.find((j) => j.state === "running") ?? jobs.find((j) => j.state === "queued") ?? jobs[jobs.length - 1];
  const done = jobs.filter((j) => j.state === "completed").length;
  const failed = jobs.filter((j) => j.state === "failed").length;
  const finished = job && (job.state === "completed" || job.state === "failed" || job.state === "cancelled");

  if (prompt) {
    // key: the next prompt starts with empty fields.
    return <TimespanForm key={prompt.id} prompt={prompt} />;
  }

  if (missingFfmpegError) {
    return (
      <Shell>
        <div className="flex items-start gap-3">
          <img src="/app-icon.png" alt="" className="h-9 w-9 shrink-0 rounded-lg" />
          <div className="min-w-0">
            <div className="flex items-center gap-1.5 text-sm font-semibold text-rose-400">
              <AlertTriangle className="h-4 w-4" /> FFmpeg not found
            </div>
            <p className="mt-1 line-clamp-3 text-xs text-zinc-400">{missingFfmpegError}</p>
          </div>
        </div>
        <Footer>
          <Button size="sm" variant="ghost" onClick={closePopup}>
            Dismiss
          </Button>
          <Button size="sm" variant="primary" onClick={() => openMain("ffmpeg")}>
            Open FFmpeg setup
          </Button>
        </Footer>
      </Shell>
    );
  }

  return (
    <Shell>
      <div className="flex items-start justify-between gap-3">
        <div className="flex min-w-0 items-center gap-3">
          <img src="/app-icon.png" alt="" className="h-10 w-10 shrink-0 rounded-lg" />
          <div className="min-w-0">
            <div className="flex items-center gap-2">
              <span className="truncate text-xs font-semibold text-purple-300">{job?.command.label ?? "FFMPEG-Toolkit"}</span>
              {jobs.length > 1 && <span className="shrink-0 font-mono text-[11px] text-zinc-500">{done}/{jobs.length}</span>}
              {jobs.length > 1 && failed > 0 && <span className="shrink-0 text-[11px] font-medium text-rose-400">{failed} failed</span>}
            </div>
            <div className="truncate text-sm font-medium text-zinc-100" title={job?.input_path}>
              {job?.file_name ?? "Waiting for a job…"}
            </div>
          </div>
        </div>
        <IconButton label="Open full window" onClick={() => openMain("queue")}>
          <ExternalLink className="h-4 w-4" />
        </IconButton>
      </div>

      {job && (
        <div className="space-y-1.5">
          <div className="flex items-center justify-between gap-2 text-xs">
            <span className="flex min-w-0 items-center gap-1.5 text-zinc-400">
              {job.state === "running" && <Loader2 className="h-3.5 w-3.5 shrink-0 animate-spin text-purple-400" />}
              {job.state === "completed" && <CheckCircle2 className="h-3.5 w-3.5 shrink-0 text-emerald-500" />}
              {job.state === "failed" && <XCircle className="h-3.5 w-3.5 shrink-0 text-rose-500" />}
              <span className="truncate">{job.status_detail}</span>
            </span>
            {job.has_progress && <span className="shrink-0 font-mono tabular-nums text-zinc-300">{job.progress.toFixed(1)}%</span>}
          </div>
          <ProgressBar
            value={job.progress}
            indeterminate={job.state === "running" && !job.has_progress}
            tone={job.state === "completed" ? "success" : job.state === "failed" ? "danger" : job.state === "cancelled" ? "muted" : "accent"}
          />
          {job.error && <div className="truncate text-[11px] text-rose-400">{job.error}</div>}
        </div>
      )}

      <Footer>
        {job && !finished && (
          <Button size="sm" variant="danger" icon={<Ban className="h-3.5 w-3.5" />} onClick={() => api.cancelJob(job.id).catch(console.error)}>
            Cancel
          </Button>
        )}
        {job?.state === "completed" && (
          <Button
            size="sm"
            variant="primary"
            icon={<FolderOpen className="h-3.5 w-3.5" />}
            onClick={() => revealItemInDir(job.output_files[0] ?? job.input_path).catch(console.error)}
          >
            Show in folder
          </Button>
        )}
        {finished && (
          <Button size="sm" variant="ghost" onClick={closePopup}>
            Close
          </Button>
        )}
      </Footer>
    </Shell>
  );
};

const formatTime = (seconds: number) => {
  const s = Math.floor(seconds);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${Math.floor(s / 3600)}:${pad(Math.floor(s / 60) % 60)}:${pad(s % 60)}`;
};

const TimespanForm: React.FC<{ prompt: TimespanPrompt }> = ({ prompt }) => {
  const [start, setStart] = useState("");
  const [end, setEnd] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const single = prompt.files.length === 1;
  const duration = single ? prompt.duration : null;

  const answer = async (cancel: boolean) => {
    setBusy(true);
    try {
      await api.answerTimespan(prompt.id, start, end, cancel);
    } catch (e) {
      setError(errorText(e));
    }
    setBusy(false);
  };

  const field = (label: string, placeholder: string, value: string, set: (v: string) => void, first = false) => (
    <label className="min-w-0 flex-1 space-y-1">
      <span className="text-xs text-zinc-400">{label}</span>
      <input
        className={`${inputClass} font-mono tabular-nums`}
        value={value}
        placeholder={placeholder}
        autoFocus={first}
        spellCheck={false}
        onChange={(e) => {
          set(e.target.value);
          setError(null);
        }}
      />
    </label>
  );

  return (
    <Shell>
      <form
        className="flex min-h-0 flex-1 flex-col justify-between"
        onSubmit={(e) => {
          e.preventDefault();
          if (!busy) answer(false);
        }}
        onKeyDown={(e) => {
          if (e.key === "Escape" && !busy) answer(true);
        }}
      >
        <div className="flex min-w-0 items-center gap-3">
          <img src="/app-icon.png" alt="" className="h-10 w-10 shrink-0 rounded-lg" />
          <div className="min-w-0">
            <div className="truncate text-xs font-semibold text-purple-300">{prompt.label}</div>
            <div className="truncate text-sm font-medium text-zinc-100" title={prompt.files.join("\n")}>
              {single ? prompt.files[0].split(/[\\/]/).pop() : `${prompt.files.length} files, same times for each`}
            </div>
          </div>
        </div>
        <div className="space-y-1.5">
          <div className="flex gap-3">
            {field("Start time", "0:00:00", start, setStart, true)}
            {field("End time", duration === null ? "End of file" : formatTime(duration), end, setEnd)}
          </div>
          {error ? (
            <p role="alert" className="text-[11px] text-rose-400">{error}</p>
          ) : (
            <p className="text-[11px] text-zinc-500">
              {prompt.keyframe_start
                ? "This command doesn't re-encode, so the cut may start a few seconds early, at the previous keyframe."
                : "Like 1:30, 0:01:30 or 90. Leave one empty for the start or end of the file."}
            </p>
          )}
        </div>
        <Footer>
          <Button size="sm" variant="ghost" type="button" disabled={busy} onClick={() => answer(true)}>
            Cancel
          </Button>
          <Button size="sm" variant="primary" type="submit" disabled={busy} icon={<Scissors className="h-3.5 w-3.5" />}>
            Cut and run
          </Button>
        </Footer>
      </form>
    </Shell>
  );
};

const Shell: React.FC<{ children: React.ReactNode }> = ({ children }) => (
  <div className="flex h-screen w-screen flex-col overflow-hidden bg-zinc-950">
    <TitleBar />
    <div className="flex min-h-0 flex-1 flex-col justify-between p-4">{children}</div>
  </div>
);

const Footer: React.FC<{ children: React.ReactNode }> = ({ children }) => (
  <div className="flex items-center justify-end gap-2 border-t border-zinc-800 pt-3">{children}</div>
);
