import { ShieldAlert, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { AdminPlugin } from "../../../lib/api/types";
import { LuxButton, LuxIconButton } from "../../../components/ui";
import { hostApiPermissionInfo } from "./configHelpers";

export function PluginPermissionApprovalDialog({
  plugin,
  submitting,
  error,
  onCancel,
  onApprove,
}: {
  plugin: AdminPlugin;
  submitting: boolean;
  error?: string | null;
  onCancel: () => void;
  onApprove: (approvedHostApi: string[]) => void;
}) {
  const [acknowledged, setAcknowledged] = useState(false);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const declaredHostApi = plugin.permissions?.hostApi ?? [];
  const grantedSet = new Set(plugin.grantedHostApi ?? []);
  const networkHosts = plugin.permissions?.network ?? [];
  const subscribedEvents = plugin.subscribedEvents ?? [];

  useEffect(() => {
    cancelRef.current?.focus();
  }, []);

  useEffect(() => {
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        if (!submitting) onCancel();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [onCancel, submitting]);

  return (
    <div
      className="lux-admin-plugin-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget && !submitting) onCancel();
      }}
    >
      <section
        className="lux-admin-plugin-dialog lux-admin-plugin-permission-dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={`plugin-permission-title-${plugin.id}`}
      >
        <div className="lux-admin-plugin-dialog-heading">
          <div>
            <span className="lux-admin-plugin-permission-eyebrow">
              <ShieldAlert size={14} aria-hidden="true" /> Host API 权限审查
            </span>
            <h2 id={`plugin-permission-title-${plugin.id}`}>
              启用前确认 {plugin.name} 的权限清单
            </h2>
            <p className="lux-admin-plugin-dialog-copy">
              该插件声明通过双向 Host RPC 访问以下宿主受控接口。未授予的权限会被宿主拒绝。
            </p>
          </div>
          <LuxIconButton
            className="lux-admin-plugin-dialog-close"
            type="button"
            aria-label={`关闭 ${plugin.name} 权限确认`}
            disabled={submitting}
            onClick={() => {
              if (!submitting) onCancel();
            }}
          >
            <X size={17} />
          </LuxIconButton>
        </div>

        <ul className="lux-admin-plugin-permission-list" aria-label="声明的 Host API 权限">
          {declaredHostApi.map((permission) => {
            const info = hostApiPermissionInfo(permission);
            const alreadyGranted = grantedSet.has(permission);
            return (
              <li key={permission} className="lux-admin-plugin-permission-item">
                <div className="lux-admin-plugin-permission-item-header">
                  <strong>{info.label}</strong>
                  <span className="lux-admin-plugin-permission-badges">
                    <code>{permission}</code>
                    <span className={`lux-admin-plugin-permission-tier is-${info.tier}`}>
                      {info.tier === "write" ? "受控写入" : "只读"}
                    </span>
                    {!alreadyGranted ? (
                      <span className="lux-admin-plugin-permission-tier is-new">新增请求</span>
                    ) : null}
                  </span>
                </div>
                <p>{info.description}</p>
              </li>
            );
          })}
        </ul>

        {subscribedEvents.length > 0 ? (
          <div className="lux-admin-plugin-permission-extra">
            <span>订阅事件</span>
            <div className="lux-admin-plugin-permission-tags">
              {subscribedEvents.map((eventType) => (
                <code key={eventType}>{eventType}</code>
              ))}
            </div>
          </div>
        ) : null}

        {networkHosts.length > 0 ? (
          <div className="lux-admin-plugin-permission-extra">
            <span>声明网络域名</span>
            <div className="lux-admin-plugin-permission-tags">
              {networkHosts.map((host) => (
                <code key={host}>{host}</code>
              ))}
            </div>
          </div>
        ) : null}

        <label className="lux-admin-plugin-permission-confirm-check">
          <input
            type="checkbox"
            checked={acknowledged}
            disabled={submitting}
            onChange={(event) => setAcknowledged(event.target.checked)}
          />
          <span>我已审查上述 Host API 权限范围，确认授权并启用 {plugin.name}</span>
        </label>

        {error ? <p className="lux-error-copy" role="alert">{error}</p> : null}

        <div className="lux-admin-plugin-dialog-actions">
          <LuxButton
            tone="secondary"
            ref={cancelRef}
            type="button"
            disabled={submitting}
            onClick={() => {
              if (!submitting) onCancel();
            }}
          >
            取消
          </LuxButton>
          <LuxButton
            tone="primary"
            type="button"
            disabled={!acknowledged || submitting}
            onClick={() => onApprove(declaredHostApi)}
          >
            {submitting ? "正在启用…" : "确认授权并启用"}
          </LuxButton>
        </div>
      </section>
    </div>
  );
}
