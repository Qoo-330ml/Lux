import { useQuery } from "@tanstack/react-query";
import { Activity, RefreshCw, Terminal, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminPlugin } from "../../../lib/api/types";
import { LuxButton, LuxIconButton } from "../../../components/ui";

function formatLogTimestamp(timestamp: number) {
  if (!Number.isFinite(timestamp) || timestamp <= 0) return "--:--:--";
  const date = new Date(timestamp * 1000);
  return date.toLocaleTimeString("zh-CN", {
    hour12: false,
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

function healthStatusTone(status?: string | null) {
  const normalized = typeof status === "string" ? status.trim().toLowerCase() : "";
  if (normalized === "ok" || normalized === "degraded" || normalized === "error") return normalized;
  return "idle";
}

function healthStatusLabel(status?: string | null) {
  const normalized = typeof status === "string" ? status.trim().toLowerCase() : "";
  if (normalized === "ok") return "正常";
  if (normalized === "degraded") return "降级";
  if (normalized === "error") return "异常";
  return typeof status === "string" && status.trim() ? status : "未知";
}

export function PluginDiagnosticsDialog({
  plugin,
  onClose,
}: {
  plugin: AdminPlugin;
  onClose: () => void;
}) {
  const [autoRefresh, setAutoRefresh] = useState(true);
  const closeRef = useRef<HTMLButtonElement>(null);

  const logs = useQuery({
    queryKey: queryKeys.adminPluginLogs(plugin.id),
    queryFn: () => api.adminPluginLogs(plugin.id, 200),
    refetchInterval: autoRefresh ? 3000 : false,
    retry: false,
  });

  const health = useQuery({
    queryKey: queryKeys.adminPluginHealth(plugin.id),
    queryFn: () => api.adminPluginHealth(plugin.id),
    refetchInterval: autoRefresh ? 10000 : false,
    retry: false,
  });

  useEffect(() => {
    closeRef.current?.focus();
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        onClose();
      }
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [onClose]);

  const logEntries = logs.data?.logs ?? [];
  const healthReport = health.data;
  const grantedHostApi = plugin.grantedHostApi ?? [];

  return (
    <div
      className="lux-admin-plugin-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section
        className="lux-admin-plugin-dialog lux-admin-plugin-diagnostics-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={`plugin-diagnostics-title-${plugin.id}`}
      >
        <div className="lux-admin-plugin-dialog-heading">
          <div>
            <span className="lux-admin-plugin-permission-eyebrow">
              <Terminal size={14} aria-hidden="true" /> 运行诊断与日志
            </span>
            <h2 id={`plugin-diagnostics-title-${plugin.id}`}>
              {plugin.name}
            </h2>
            <p className="lux-admin-plugin-dialog-copy">
              ID: <code>{plugin.id}</code> · 协议 v{plugin.apiVersion ?? 1}
              {plugin.version ? ` · v${plugin.version}` : ""}
            </p>
          </div>
          <LuxIconButton
            className="lux-admin-plugin-dialog-close"
            ref={closeRef}
            type="button"
            aria-label={`关闭 ${plugin.name} 日志与健康状态`}
            onClick={onClose}
          >
            <X size={17} />
          </LuxIconButton>
        </div>

        <section className="lux-admin-plugin-health-summary" aria-label="插件健康状态">
          <div className="lux-admin-plugin-health-row">
            <span className="lux-admin-plugin-health-label">
              <Activity size={14} aria-hidden="true" /> 进程与健康检查
            </span>
            <div className="lux-admin-plugin-health-badges">
              <span className={`lux-admin-plugin-health-pill ${healthReport?.running ? "is-ok" : "is-idle"}`}>
                {healthReport?.running ? "进程运行中" : "未启动/空闲"}
              </span>
              {healthReport?.health ? (
                <span className={`lux-admin-plugin-health-pill is-${healthStatusTone(healthReport.health?.status)}`}>
                  健康：{healthStatusLabel(healthReport.health?.status)}
                </span>
              ) : health.isPending ? (
                <span className="lux-admin-plugin-health-pill is-idle">探测中…</span>
              ) : null}
              {healthReport?.hello?.supportsBidirectionalRpc ? (
                <span className="lux-admin-plugin-health-pill is-ok">双向 Host RPC</span>
              ) : null}
              {healthReport?.hello?.supportsConfigReload ? (
                <span className="lux-admin-plugin-health-pill is-ok">配置热重载</span>
              ) : null}
            </div>
          </div>
          {healthReport?.health?.message ? (
            <p className="lux-admin-plugin-health-detail">{healthReport.health.message}</p>
          ) : null}
          {healthReport?.lastError ? (
            <p className="lux-error-copy" role="alert">最近错误：{healthReport.lastError}</p>
          ) : null}
          {health.error ? (
            <p className="lux-error-copy" role="alert">健康探测失败：{health.error.message}</p>
          ) : null}
          {grantedHostApi.length > 0 ? (
            <div className="lux-admin-plugin-permission-extra">
              <span>已授权 Host API</span>
              <div className="lux-admin-plugin-permission-tags">
                {grantedHostApi.map((permission) => (
                  <code key={permission}>{permission}</code>
                ))}
              </div>
            </div>
          ) : null}
        </section>

        <div className="lux-admin-plugin-logs-toolbar">
          <span className="lux-admin-plugin-logs-count">
            最近 stderr 日志（{logEntries.length} 行）
          </span>
          <div className="lux-admin-plugin-logs-controls">
            <label className="lux-admin-plugin-logs-autorefresh">
              <input
                type="checkbox"
                checked={autoRefresh}
                onChange={(event) => setAutoRefresh(event.target.checked)}
              />
              <span>每 3 秒自动刷新</span>
            </label>
            <LuxButton
              tone="secondary"
              size="compact"
              type="button"
              disabled={logs.isFetching || health.isFetching}
              onClick={() => {
                void logs.refetch();
                void health.refetch();
              }}
            >
              <RefreshCw size={13} /> 立即刷新
            </LuxButton>
          </div>
        </div>

        {logs.error ? (
          <p className="lux-error-copy" role="alert">日志加载失败：{logs.error.message}</p>
        ) : (
          <div className="lux-admin-plugin-logs-viewer" role="log" aria-live="polite" aria-label="插件 stderr 输出">
            {logs.isPending ? (
              <p className="lux-admin-plugin-logs-empty">正在读取插件日志…</p>
            ) : logEntries.length === 0 ? (
              <p className="lux-admin-plugin-logs-empty">暂无 stderr 日志输出。插件写入标准错误流的内容会实时显示在这里。</p>
            ) : (
              logEntries.map((entry, index) => (
                <div key={`${entry.timestamp}-${index}`} className="lux-admin-plugin-log-line">
                  <span className="lux-admin-plugin-log-time">{formatLogTimestamp(entry.timestamp)}</span>
                  <span className="lux-admin-plugin-log-stream">[{entry.stream}]</span>
                  <span className="lux-admin-plugin-log-msg">{entry.message}</span>
                </div>
              ))
            )}
          </div>
        )}
      </section>
    </div>
  );
}
