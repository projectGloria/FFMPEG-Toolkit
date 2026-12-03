import React, { useState } from "react";
import { api, errorText } from "../lib/tauri";
import { Button, Modal } from "./ui";

interface Props {
  path: string;
  hasExisting: boolean;
  onClose: () => void;
  onDone: (message: string, error?: boolean) => void;
}

export const ImportDialog: React.FC<Props> = ({ path, hasExisting, onClose, onDone }) => {
  const [busy, setBusy] = useState(false);
  // Two-step, like deleting a command: the first click arms, the second replaces.
  const [armed, setArmed] = useState(false);

  const doImport = async (replace: boolean) => {
    setBusy(true);
    try {
      const r = await api.importCommandsMd(path, replace);
      const parts = [`Imported ${r.imported}`];
      if (r.skipped) parts.push(`${r.skipped} duplicate${r.skipped === 1 ? "" : "s"} skipped`);
      if (r.invalid.length) parts.push(`${r.invalid.length} invalid: ${r.invalid.join("; ")}`);
      if (r.backup_path) parts.push(`previous commands saved to ${r.backup_path}`);
      onDone(parts.join(" · "), r.invalid.length > 0);
    } catch (e) {
      onDone(errorText(e), true);
    }
  };

  return (
    <Modal label="Import commands" onClose={() => !busy && onClose()}>
      <div className="w-full max-w-md rounded-lg border border-zinc-700 bg-zinc-900 p-5 shadow-2xl">
        <h2 className="text-sm font-semibold text-zinc-50">Import commands</h2>
        <p className="mt-1 break-all font-mono text-xs text-zinc-500">{path}</p>
        <p className="mt-3 text-[13px] text-zinc-300">
          {hasExisting
            ? "Merge adds the file's commands to yours and skips exact duplicates. Replace swaps all your current commands, in every category, for the ones in the file (a backup is saved first)."
            : "Commands from this file will be added."}
        </p>
        <div className="mt-5 flex justify-end gap-2">
          <Button variant="ghost" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          {hasExisting && (
            <Button variant="danger" onClick={() => (armed ? doImport(true) : setArmed(true))} onBlur={() => setArmed(false)} disabled={busy}>
              {armed ? "Really replace all?" : "Replace all"}
            </Button>
          )}
          <Button variant="primary" onClick={() => doImport(false)} disabled={busy}>
            {hasExisting ? "Merge" : "Import"}
          </Button>
        </div>
      </div>
    </Modal>
  );
};
