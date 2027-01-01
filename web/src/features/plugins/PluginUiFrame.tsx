import "./plugin-mounts.css";
import { ExternalLink, RefreshCw } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import { LuxButton } from "../../components/ui";
import type { PluginUiMountView } from "../../lib/api/types";
import { resolvePluginMountIcon } from "./plugin-mount-icons";
import { buildPluginMountFrameUrl } from "./plugin-mount-url";

export type PluginUiFrameProps = {
  mount: PluginUiMountView;
  subPath?: string;
  query?: Record<string, string | null | undefined>;
  extraSearch?: string;
  /** Compact embedded mode for detail tabs (e.g. `admin_user_detail_section`). */
  compact?: boolean;
  /** Full-bleed public page mode without host chrome header. */
  publicMode?: boolean;
};

/**
 * Domain-neutral host container that mounts an active plugin's declared UI surface
 * via Lux's scoped same-origin plugin UI proxy.
 */
export function PluginUiFrame({
  mount,
  subPath,
  query,
  extraSearch,
  compact = false,
  publicMode = false,
}: PluginUiFrameProps) {
  const [reloadNonce, setReloadNonce] = useState(0);
  const frameUrl = buildPluginMountFrameUrl(mount, { subPath, query, extraSearch });
  const Icon = resolvePluginMountIcon(mount.icon);
  const { frameRef, frameHeight, handleFrameLoad } = usePluginFrameAutoHeight(`${frameUrl}:${reloadNonce}`);

  if (!frameUrl) {
    return (
      <div className="lux-plugin-mount-empty" role="alert">
        <h2>插件页面地址无效</h2>
        <p>该插件声明的挂载路径未通过宿主安全校验。</p>
      </div>
    );
  }

  return (
    <section
      className={publicMode ? "lux-plugin-mount-page is-public" : "lux-plugin-mount-page"}
      aria-label={mount.label}
    >
      {!publicMode ? (
        <header className="lux-plugin-mount-header">
          <div className="lux-plugin-mount-title-group">
            <Icon size={18} strokeWidth={1.85} aria-hidden="true" />
            <div>
              {compact ? <h2>{mount.label}</h2> : <h1>{mount.label}</h1>}
              <span className="lux-plugin-mount-meta">
                {mount.pluginName} · <code>{mount.pluginId}</code>
              </span>
            </div>
          </div>
          <div className="lux-plugin-mount-tools">
            <LuxButton
              tone="secondary"
              size="compact"
              type="button"
              aria-label={`刷新 ${mount.label}`}
              onClick={() => setReloadNonce((n) => n + 1)}
            >
              <RefreshCw size={13} aria-hidden="true" />
              刷新
            </LuxButton>
            <a
              className="lux-plugin-mount-open-link"
              href={frameUrl}
              target="_blank"
              rel="noopener noreferrer"
              aria-label={`在新标签页打开 ${mount.label}`}
            >
              <ExternalLink size={13} aria-hidden="true" />
              新标签页
            </a>
          </div>
        </header>
      ) : null}
      <div
        className={[
          "lux-plugin-mount-frame-wrap",
          compact ? "is-compact" : "",
          frameHeight !== null ? "is-auto-height" : "",
        ].filter(Boolean).join(" ")}
      >
        <iframe
          key={`${frameUrl}:${reloadNonce}`}
          ref={frameRef}
          className="lux-plugin-mount-frame"
          title={mount.label}
          src={frameUrl}
          data-lux-autosize="true"
          style={frameHeight !== null ? { height: `${frameHeight}px` } : undefined}
          onLoad={handleFrameLoad}
        />
      </div>
    </section>
  );
}

/**
 * Sizes a same-origin plugin frame to its document height when the plugin page opted in through
 * the Lux Plugin UI Kit (`<html data-lux-autosize="true">`), so plugin surfaces scroll with the
 * console instead of inside a nested viewport. Other pages keep the fixed-height frame.
 */
function usePluginFrameAutoHeight(frameKey: string) {
  const frameRef = useRef<HTMLIFrameElement>(null);
  const observerRef = useRef<ResizeObserver | null>(null);
  const [frameHeight, setFrameHeight] = useState<number | null>(null);

  const disconnect = useCallback(() => {
    observerRef.current?.disconnect();
    observerRef.current = null;
  }, []);

  useEffect(() => {
    setFrameHeight(null);
    return disconnect;
  }, [frameKey, disconnect]);

  const handleFrameLoad = useCallback(() => {
    disconnect();
    let doc: Document | null = null;
    try {
      doc = frameRef.current?.contentDocument ?? null;
    } catch {
      doc = null;
    }
    const body = doc?.body;
    if (!doc || !body || doc.documentElement.dataset.luxAutosize !== "true") {
      setFrameHeight(null);
      return;
    }
    const measure = () => {
      const next = Math.ceil(body.getBoundingClientRect().height);
      if (next > 0) setFrameHeight((current) => (current === next ? current : next));
    };
    measure();
    const FrameResizeObserver = doc.defaultView?.ResizeObserver ?? globalThis.ResizeObserver;
    if (typeof FrameResizeObserver === "function") {
      const observer = new FrameResizeObserver(measure);
      observer.observe(body);
      observerRef.current = observer;
    }
  }, [disconnect]);

  return { frameRef, frameHeight, handleFrameLoad };
}
