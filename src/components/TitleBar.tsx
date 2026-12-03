import React, { useEffect, useState } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Copy, Minus, Square, X } from "lucide-react";
import { focusRing } from "./ui";

/** Replaces the native titlebar. Dragging and double-click maximize come from `data-tauri-drag-region`. */
export const TitleBar: React.FC<{ maximizable?: boolean }> = ({ maximizable }) => {
  const [maximized, setMaximized] = useState(false);

  // Snap and double-click maximize too, so ask the window instead of tracking clicks.
  useEffect(() => {
    if (!maximizable) return;
    const win = getCurrentWindow();
    const sync = () => win.isMaximized().then(setMaximized).catch(console.error);
    sync();
    const un = win.onResized(sync);
    return () => {
      un.then((f) => f());
    };
  }, [maximizable]);

  return (
    <header data-tauri-drag-region className="flex h-9 shrink-0 items-center border-b border-zinc-800 bg-zinc-900">
      <div className="pointer-events-none flex flex-1 items-center gap-2 px-3 text-xs font-medium text-zinc-300">
        <img src="/app-icon.png" alt="" className="h-4 w-4" />
        FFMPEG-Toolkit
      </div>
      <WindowButton label="Minimize" onClick={() => getCurrentWindow().minimize()}>
        <Minus className="h-4 w-4" />
      </WindowButton>
      {maximizable && (
        <WindowButton label={maximized ? "Restore" : "Maximize"} onClick={() => getCurrentWindow().toggleMaximize()}>
          {maximized ? <Copy className="h-3.5 w-3.5 -scale-x-100" /> : <Square className="h-3 w-3" />}
        </WindowButton>
      )}
      <WindowButton label="Close" danger onClick={() => getCurrentWindow().close()}>
        <X className="h-4 w-4" />
      </WindowButton>
    </header>
  );
};

const WindowButton: React.FC<{
  label: string;
  danger?: boolean;
  onClick: () => Promise<void>;
  children: React.ReactNode;
}> = ({ label, danger, onClick, children }) => (
  <button
    type="button"
    aria-label={label}
    title={label}
    onClick={() => onClick().catch(console.error)}
    className={`flex h-full w-11 items-center justify-center text-zinc-400 transition-colors hover:text-white ${focusRing} ${
      danger ? "hover:bg-rose-600 active:bg-rose-700" : "hover:bg-zinc-800 active:bg-zinc-700"
    }`}
  >
    {children}
  </button>
);
