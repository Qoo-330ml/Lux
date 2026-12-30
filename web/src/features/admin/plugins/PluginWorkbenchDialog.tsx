import { ExternalLink, LayoutPanelTop, RefreshCw, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { AdminPlugin } from "../../../lib/api/types";
import { LuxButton, LuxIconButton } from "../../../components/ui";

export function pluginWorkbenchUrl(plugin: AdminPlugin): string {
  const base = `/api/v1/admin/plugins/${encodeURIComponent(plugin.id)}/ui`;
  const rawEntry = plugin.uiPanel?.entryPath?.trim();
  if (!rawEntry || rawEntry === "/") {
    return `${base}/`;
  }
  const normalized = rawEntry.startsWith("/") ? rawEntry : `/${rawEntry}`;
  return `${base}${normalized}`;
}

export function PluginWorkbenchDialog({
  plugin,
  onClose,
}: {
  plugin: AdminPlugin;
  onClose: () => void;
}) {
  const [reloadNonce, setReloadNonce] = useState(0);
  const closeRef = useRef<HTMLButtonElement>(null);
  const title = plugin.uiPanel?.title?.trim() || `${plugin.name} 工作台`;
  const workbenchUrl = pluginWorkbenchUrl(plugin);

  useEffect(() => {
    closeRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !event.defaultPrevented) {
        event.preventDefault();
        onClose();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [onClose]);

  return (
    <div
      className="lux-admin-plugin-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section
        className="lux-admin-plugin-dialog lux-admin-plugin-workbench-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={`plugin-workbench-title-${plugin.id}`}
      >
        <div className="lux-admin-plugin-dialog-heading lux-admin-plugin-workbench-header">
          <div>
            <span className="lux-admin-plugin-permission-eyebrow">
              <LayoutPanelTop size={14} aria-hidden="true" /> 插件工作台
            </span>
            <h2 id={`plugin-workbench-title-${plugin.id}`}>{title}</h2>
            <p className="lux-admin-plugin-dialog-copy">
              {plugin.name} · <code>{plugin.id}</code>
              {plugin.version ? ` · v${plugin.version}` : ""}
            </p>
          </div>
          <div className="lux-admin-plugin-workbench-tools">
            <LuxButton
              tone="secondary"
              size="compact"
              type="button"
              aria-label={`重新加载 ${title}`}
              onClick={() => setReloadNonce((value) => value + 1)}
            >
              <RefreshCw size={13} aria-hidden="true" /> 刷新
            </LuxButton>
            <a
              className="lux-admin-plugin-workbench-open-link"
              href={workbenchUrl}
              target="_blank"
              rel="noopener noreferrer"
              aria-label={`在新标签页打开 ${title}`}
            >
              <ExternalLink size={13} aria-hidden="true" /> 新标签页
            </a>
            <LuxIconButton
              className="lux-admin-plugin-dialog-close"
              ref={closeRef}
              type="button"
              aria-label={`关闭 ${title}`}
              onClick={onClose}
            >
              <X size={17} />
            </LuxIconButton>
          </div>
        </div>
        <div className="lux-admin-plugin-workbench-body">
          <iframe
            key={reloadNonce}
            className="lux-admin-plugin-workbench-frame"
            title={title}
            src={workbenchUrl}
          />
        </div>
      </section>
    </div>
  );
}
