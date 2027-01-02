import { useEffect, useRef, useState, type ReactNode } from "react";

const ICONS = {
  device: "M7 7h10v10H7zM10 2v3M14 2v3M10 19v3M14 19v3M2 10h3M2 14h3M19 10h3M19 14h3",
  project: "M3 6.5A1.5 1.5 0 0 1 4.5 5h4l2 2.5h9A1.5 1.5 0 0 1 21 9v8.5a1.5 1.5 0 0 1-1.5 1.5h-15A1.5 1.5 0 0 1 3 17.5z",
  debug: "M3 12h4l2.5-6 5 12 2.5-6h4",
  recording: "M12 7v5l3.5 2M4 12a8 8 0 1 0 2.5-5.8M4 4.5v4h4",
  settings:
    "M4 7h9M17 7h3M4 17h3M11 17h9M13 4.5v5M7 14.5v5",
  build: "M14.5 5.5a4 4 0 0 0-5 5L4 16l4 4 5.5-5.5a4 4 0 0 0 5-5L16 12l-2.5-.5L13 9z",
  flash: "M12 3v11M7.5 9.5 12 14l4.5-4.5M5 20h14",
  close: "M6 6l12 12M18 6 6 18",
  more: "M6 9l6 6 6-6",
  check: "M5 12.5l4.5 4.5L19 7.5",
} as const;

export function Icon({ name, size = 16 }: { name: keyof typeof ICONS; size?: number }) {
  return (
    <svg
      className="icon"
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d={ICONS[name]} />
    </svg>
  );
}

/** 面板里的一组设置。 */
export function Section({ title, actions, children, id }: {
  title: string;
  actions?: ReactNode;
  children: ReactNode;
  id?: string;
}) {
  return (
    <section className="section" id={id}>
      <div className="section-head">
        <h3>{title}</h3>
        {actions && <div className="row">{actions}</div>}
      </div>
      {children}
    </section>
  );
}

/** 平时用不到的设置收起来，标题后面说明里面有什么。 */
export function More({ title, hint, children }: { title: string; hint?: string; children: ReactNode }) {
  return (
    <details className="more">
      <summary>
        <Icon name="more" size={14} />
        <span>{title}</span>
        {hint && <span className="hint">{hint}</span>}
      </summary>
      <div className="more-body">{children}</div>
    </details>
  );
}

export function Field({ label, id, hint, children }: {
  label: string;
  id: string;
  hint?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="field">
      <label htmlFor={id}>{label}</label>
      {children}
      {hint && <div className="hint">{hint}</div>}
    </div>
  );
}

export function Check({ id, label, hint, checked, disabled, onChange }: {
  id: string;
  label: string;
  hint?: ReactNode;
  checked: boolean;
  disabled?: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <div className="check">
      <input
        id={id}
        type="checkbox"
        checked={checked}
        disabled={disabled}
        onChange={(e) => onChange(e.target.checked)}
      />
      <div>
        <label htmlFor={id}>{label}</label>
        {hint && <div className="hint">{hint}</div>}
      </div>
    </div>
  );
}

export function TabList<T extends string>({ label, tabs, value, onChange }: {
  label: string;
  tabs: readonly (readonly [T, string])[];
  value: T;
  onChange: (value: T) => void;
}) {
  return (
    <div className="tablist" role="tablist" aria-label={label}>
      {tabs.map(([k, text]) => (
        <button key={k} type="button" role="tab" aria-selected={value === k} onClick={() => onChange(k)}>
          {text}
        </button>
      ))}
    </div>
  );
}

async function copyTextSafe(text: string): Promise<boolean> {
  if (!text) return false;
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const previousFocus = document.activeElement as HTMLElement | null;
    const field = document.createElement("textarea");
    field.value = text;
    field.setAttribute("readonly", "");
    field.style.cssText = "position:fixed;inset-block-start:0;opacity:0";
    document.body.append(field);
    field.select();
    try {
      return document.execCommand("copy");
    } catch {
      return false;
    } finally {
      field.remove();
      previousFocus?.focus({ preventScroll: true });
    }
  }
}

export function CopyButton({
  label,
  ariaLabel,
  getText,
  className = "btn",
}: {
  label: string;
  ariaLabel: string;
  getText: () => string;
  className?: string;
}) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  const timerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    []
  );

  const handleClick = async () => {
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    const ok = await copyTextSafe(getText());
    setState(ok ? "copied" : "failed");
    timerRef.current = window.setTimeout(() => setState("idle"), 1800);
  };

  return (
    <span className="copy-wrap">
      <button
        type="button"
        className={`${className} copy-btn`}
        aria-label={ariaLabel}
        data-copied={state === "copied" ? "" : undefined}
        data-failed={state === "failed" ? "" : undefined}
        onClick={() => void handleClick()}
      >
        {label}
      </button>
      <span className="copy-tip" role="status">
        {state === "copied" ? "已复制" : state === "failed" ? "复制失败" : ""}
      </span>
    </span>
  );
}
