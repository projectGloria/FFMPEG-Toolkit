import React, { useEffect } from "react";
import { Check } from "lucide-react";

// Tiny design-system layer so every page shares one look instead of
// re-typing 200-char className strings (the old pages each had their own).

/** Keyboard focus, the same on every control. Inset, so `overflow-hidden` parents don't clip it. */
export const focusRing = "outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-purple-400";

type ButtonVariant = "primary" | "secondary" | "ghost" | "danger";

const VARIANTS: Record<ButtonVariant, string> = {
  primary: "bg-purple-600 hover:bg-purple-500 active:bg-purple-700 text-white",
  secondary: "bg-zinc-800 hover:bg-zinc-700 active:bg-zinc-900 text-zinc-100 border border-zinc-700",
  ghost: "text-zinc-400 hover:text-zinc-100 hover:bg-zinc-800 active:bg-zinc-700",
  danger: "text-rose-400 hover:text-rose-300 hover:bg-rose-500/10 active:bg-rose-500/20",
};

export const Button: React.FC<
  React.ButtonHTMLAttributes<HTMLButtonElement> & {
    variant?: ButtonVariant;
    icon?: React.ReactNode;
    size?: "sm" | "md";
  }
> = ({ variant = "secondary", icon, size = "md", className = "", children, ...rest }) => (
  <button
    {...rest}
    className={`inline-flex items-center justify-center gap-1.5 rounded-md font-medium transition-colors disabled:opacity-40 disabled:pointer-events-none ${focusRing} ${
      size === "sm" ? "h-7 px-2 text-xs" : "h-8 px-3 text-[13px]"
    } ${VARIANTS[variant]} ${className}`}
  >
    {icon}
    {children}
  </button>
);

export const IconButton: React.FC<
  React.ButtonHTMLAttributes<HTMLButtonElement> & { label: string; danger?: boolean }
> = ({ label, danger, className = "", children, ...rest }) => (
  <button
    {...rest}
    title={label}
    aria-label={label}
    className={`inline-flex h-7 w-7 items-center justify-center rounded-md transition-colors disabled:opacity-30 disabled:pointer-events-none ${focusRing} ${
      danger
        ? "text-zinc-500 hover:text-rose-400 hover:bg-rose-500/10 active:bg-rose-500/20"
        : "text-zinc-500 hover:text-zinc-100 hover:bg-zinc-800 active:bg-zinc-700"
    } ${className}`}
  >
    {children}
  </button>
);

export const Toggle: React.FC<{
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  label?: string;
}> = ({ checked, onChange, disabled, label }) => (
  <button
    type="button"
    role="switch"
    aria-checked={checked}
    aria-label={label}
    disabled={disabled}
    onClick={() => onChange(!checked)}
    className={`relative inline-flex h-5 w-9 shrink-0 items-center rounded-full outline-none transition-colors focus-visible:ring-2 focus-visible:ring-purple-300 disabled:pointer-events-none disabled:opacity-40 ${
      checked ? "bg-purple-600 hover:bg-purple-500 active:bg-purple-700" : "bg-zinc-700 hover:bg-zinc-600 active:bg-zinc-800"
    }`}
  >
    <span
      className={`inline-block h-4 w-4 rounded-full bg-white shadow transition-transform ${
        checked ? "translate-x-[18px]" : "translate-x-0.5"
      }`}
    />
  </button>
);

type InputProps = Omit<React.InputHTMLAttributes<HTMLInputElement>, "type">;

const choiceClass =
  "shrink-0 appearance-none border border-zinc-600 bg-zinc-950 outline-none transition-all hover:border-zinc-400 active:border-purple-400 focus-visible:ring-2 focus-visible:ring-purple-400 disabled:opacity-40 disabled:pointer-events-none";

export const Radio: React.FC<InputProps> = ({ className = "", ...rest }) => (
  <input
    {...rest}
    type="radio"
    className={`h-4 w-4 rounded-full checked:border-[5px] checked:border-purple-600 checked:bg-white checked:hover:border-purple-500 ${choiceClass} ${className}`}
  />
);

export const Checkbox: React.FC<InputProps> = ({ className = "", ...rest }) => (
  <span className={`relative inline-flex ${className}`}>
    <input
      {...rest}
      type="checkbox"
      className={`peer h-4 w-4 rounded checked:border-purple-600 checked:bg-purple-600 checked:hover:border-purple-500 checked:hover:bg-purple-500 ${choiceClass}`}
    />
    <Check
      strokeWidth={3}
      className="pointer-events-none absolute inset-0 m-auto h-3 w-3 text-white opacity-0 transition-opacity peer-checked:opacity-100"
    />
  </span>
);

/** Dimmed backdrop below the titlebar, so the window can still be moved. Esc and a press outside call `onClose`. */
export const Modal: React.FC<{ label: string; onClose: () => void; children: React.ReactNode }> = ({ label, onClose, children }) => {
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && !e.repeat && onClose();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);
  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-label={label}
      className="fixed inset-x-0 bottom-0 top-9 z-50 flex items-center justify-center bg-black/60 p-6"
      // mousedown (not click), so a text selection that ends outside doesn't close it
      onMouseDown={(e) => e.target === e.currentTarget && onClose()}
    >
      {children}
    </div>
  );
};

export const PageHeader: React.FC<{
  title: string;
  subtitle?: React.ReactNode;
  actions?: React.ReactNode;
}> = ({ title, subtitle, actions }) => (
  <div className="flex items-end justify-between gap-4 border-b border-zinc-800 px-6 pb-4 pt-5">
    <div className="min-w-0">
      <h1 className="text-lg font-semibold text-zinc-50">{title}</h1>
      {subtitle && <p className="mt-0.5 text-[13px] text-zinc-400">{subtitle}</p>}
    </div>
    {actions && <div className="flex shrink-0 items-center gap-2">{actions}</div>}
  </div>
);

export const Section: React.FC<{
  title: string;
  description?: React.ReactNode;
  children: React.ReactNode;
  actions?: React.ReactNode;
}> = ({ title, description, children, actions }) => (
  <section className="rounded-lg border border-zinc-800 bg-zinc-900/60">
    <div className="flex items-start justify-between gap-4 border-b border-zinc-800 px-4 py-3">
      <div>
        <h2 className="text-sm font-semibold text-zinc-100">{title}</h2>
        {description && <p className="mt-0.5 text-xs text-zinc-400">{description}</p>}
      </div>
      {actions && <div className="flex shrink-0 items-center gap-2">{actions}</div>}
    </div>
    <div className="divide-y divide-zinc-800">{children}</div>
  </section>
);

/** One label/description + control row inside a Section. */
export const Row: React.FC<{
  label: string;
  description?: React.ReactNode;
  children: React.ReactNode;
}> = ({ label, description, children }) => (
  <div className="flex items-center justify-between gap-6 px-4 py-3">
    <div className="min-w-0">
      <div className="text-[13px] font-medium text-zinc-200">{label}</div>
      {description && <div className="mt-0.5 text-xs text-zinc-500">{description}</div>}
    </div>
    <div className="shrink-0">{children}</div>
  </div>
);

export const ProgressBar: React.FC<{
  value: number;
  indeterminate?: boolean;
  tone?: "accent" | "success" | "danger" | "muted";
}> = ({ value, indeterminate, tone = "accent" }) => {
  const color = {
    accent: "bg-purple-500",
    success: "bg-emerald-500",
    danger: "bg-rose-500",
    muted: "bg-zinc-600",
  }[tone];
  return (
    <div className="h-1.5 w-full overflow-hidden rounded-full bg-zinc-800">
      {indeterminate ? (
        <div className={`h-full w-1/3 animate-indeterminate rounded-full ${color}`} />
      ) : (
        <div
          className={`h-full rounded-full transition-[width] duration-200 ${color}`}
          style={{ width: `${Math.min(100, Math.max(0, value))}%` }}
        />
      )}
    </div>
  );
};

export const inputClass =
  "w-full rounded-md border border-zinc-700 bg-zinc-950 px-2.5 py-1.5 text-[13px] text-zinc-100 placeholder:text-zinc-600 transition-colors hover:border-zinc-600 disabled:opacity-40 focus:border-purple-500 focus:outline-none focus:ring-1 focus:ring-purple-500";
