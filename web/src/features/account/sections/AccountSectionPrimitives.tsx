import { Check } from "lucide-react";
import type { ReactNode } from "react";
import type { Library } from "../../../lib/api/types";

export function SettingsSection({
  id,
  icon,
  title,
  description,
  children,
}: {
  id: string;
  icon: ReactNode;
  title: string;
  description?: string;
  children: ReactNode;
}) {
  return (
    <section id={id} className="lux-account-settings-section">
      <div className="lux-account-settings-section-heading">
        <span className="lux-account-section-icon" aria-hidden="true">{icon}</span>
        <div>
          <h2>{title}</h2>
          {description ? <p>{description}</p> : null}
        </div>
      </div>
      <div className="lux-account-settings-section-body">{children}</div>
    </section>
  );
}

export function ToggleRow({
  title,
  description,
  checked,
  disabled = false,
  onChange,
}: {
  title: string;
  description: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <label className="lux-setting-toggle-row">
      <span><strong>{title}</strong><small>{description}</small></span>
      <input type="checkbox" aria-label={title} checked={checked} disabled={disabled} onChange={(event) => onChange(event.target.checked)} />
      <span className="lux-setting-switch" aria-hidden="true"><span /></span>
    </label>
  );
}

export function AccentOption({
  color,
  label,
  selected,
  disabled = false,
  onSelect,
}: {
  color: string;
  label: string;
  selected: boolean;
  disabled?: boolean;
  onSelect: () => void;
}) {
  return (
    <button
      className={`lux-accent-option is-${color}${selected ? " is-selected" : ""}`}
      type="button"
      aria-label={`选择强调色 ${label}`}
      aria-pressed={selected}
      disabled={disabled}
      onClick={onSelect}
    >
      <span className="lux-accent-swatch" aria-hidden="true">
        {selected ? <Check size={10} strokeWidth={3} aria-hidden="true" /> : null}
      </span>
      <span>{label}</span>
    </button>
  );
}

export function libraryKindLabel(kind: Library["kind"]): string {
  if (kind === "MOVIE") return "电影库";
  if (kind === "SERIES") return "剧集库";
  if (kind === "HOMEVIDEOS") return "其他视频库";
  return "混合媒体库";
}
