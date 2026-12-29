import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowUpRight, ChevronRight, Clock3, Cloud, Compass, Cpu, Database, FileVideo2, MemoryStick, Pencil, Sparkles, Users, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { Link } from "react-router-dom";
import { AdminDashboardActivity } from "./AdminDashboardActivity";
import { AdminDashboardNowPlaying } from "./AdminDashboardNowPlaying";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import type { AdminDashboard } from "../../lib/api/types";
import { LuxTextField } from "../../components/ui";
import { useAdminRealtimeConnectionState } from "./useAdminEvents";

export function AdminDashboardPage() {
  const queryClient = useQueryClient();
  // LUX-898: a connected admin channel must not switch the dashboard off. Uptime, CPU, memory and
  // storage are sampled per request, and the server only publishes the `dashboard` scope on
  // audit/activity events, so a quiet server would freeze them. Stretch the interval instead; the
  // task activity popover and the four job lists do stop, because `jobs` frames cover them.
  const adminRealtimeState = useAdminRealtimeConnectionState();
  const dashboard = useQuery({
    queryKey: queryKeys.adminDashboard,
    queryFn: () => api.adminDashboard(),
    refetchInterval: adminRealtimeState === "connected"
      ? queryRefreshIntervals.liveDashboardConnected
      : queryRefreshIntervals.liveDashboard,
  });
  const hexgateHealth = useQuery({
    queryKey: ["admin", "hexgate", "dashboard-summary"],
    queryFn: async () => {
      const response = await fetch("/api/hex/dashboard", { credentials: "same-origin" });
      if (!response.ok) return null;
      return response.json() as Promise<{
        accounts?: { total?: number; online?: number };
        subscriptions?: { active?: number; total?: number };
        strm?: { tasks?: number; running?: boolean };
        stats?: { movies?: number; episodes?: number; added_last_7_days?: number };
      }>;
    },
    staleTime: 30_000,
    retry: false,
  });
  const [serverName, setServerName] = useState<string | null>(null);
  const [nameEditorOpen, setNameEditorOpen] = useState(false);
  const [draftServerName, setDraftServerName] = useState("");
  const nameEditorTriggerRef = useRef<HTMLButtonElement>(null);
  const nameEditorInputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    if (dashboard.data) setServerName(dashboard.data.server.name);
  }, [dashboard.data]);

  useEffect(() => {
    if (typeof document === "undefined") return;

    const name = (serverName ?? dashboard.data?.server.name)?.trim();
    if (name) document.title = `${name} - Lux`;
  }, [dashboard.data?.server.name, serverName]);

  const saveServerName = useMutation({
    mutationFn: () => api.updateAdminSettings({ serverName: draftServerName.trim() }),
    onSuccess: (settings) => {
      const nextName = settings.serverName?.trim() || draftServerName.trim();
      setServerName(nextName);
      queryClient.setQueryData<AdminDashboard>(queryKeys.adminDashboard, (current) => current
        ? { ...current, server: { ...current.server, name: nextName } }
        : current);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminSettings });
      setNameEditorOpen(false);
      nameEditorTriggerRef.current?.focus();
    },
  });
  const resetSaveServerName = saveServerName.reset;

  const openServerNameEditor = () => {
    resetSaveServerName();
    setDraftServerName((serverName ?? dashboard.data?.server.name ?? "").trim());
    setNameEditorOpen(true);
  };

  const closeServerNameEditor = useCallback(() => {
    if (saveServerName.isPending) return;
    resetSaveServerName();
    setNameEditorOpen(false);
    nameEditorTriggerRef.current?.focus();
  }, [resetSaveServerName, saveServerName.isPending]);

  useEffect(() => {
    if (nameEditorOpen) nameEditorInputRef.current?.focus();
  }, [nameEditorOpen]);

  useEffect(() => {
    if (!nameEditorOpen) return;
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") closeServerNameEditor();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => document.removeEventListener("keydown", closeOnEscape);
  }, [closeServerNameEditor, nameEditorOpen]);

  if (dashboard.isPending) return <AdminState label="正在读取服务器状态…" />;
  if (dashboard.error) return <AdminState label={dashboard.error.message} error />;

  const { health, server, stats, nowPlaying, activity } = dashboard.data;
  const status = health.status === "ok";
  const memoryPercent = memoryUsagePercent(health.resources.memory);
  const totalMediaCount =
    Number.isFinite(stats.movieCount) && Number.isFinite(stats.seriesCount)
      ? Math.max(0, Math.floor(stats.movieCount) + Math.floor(stats.seriesCount))
      : null;
  const recentPlaybackActivity = activity
    .filter((event) => event.eventType !== "AUTH_LOGIN")
    .slice(0, 10);
  return (
    <div className="lux-admin-page lux-admin-dashboard-page">
      <header className="lux-admin-page-heading">
        <div>
          <h1>控制台</h1>
          <p>服务器概况、实时播放与系统资源。</p>
        </div>
      </header>

      <section className="lux-admin-overview-card" aria-labelledby="server-overview-heading">
        <h2 className="lux-sr-only" id="server-overview-heading">服务器概况</h2>

        <div className="lux-kpi-grid" aria-label="服务器概况指标">
          <div className="lux-kpi-card">
            <span className="lux-kpi-label">媒体条目总数</span>
            <strong className="lux-kpi-value lux-admin-overview-metric-value">
              {totalMediaCount !== null ? formatCount(totalMediaCount) : "不可用"}
            </strong>
            <span className="lux-kpi-sub">
              电影 {formatCount(stats.movieCount)} · 剧集 {formatCount(stats.seriesCount)}
            </span>
          </div>

          <div className="lux-kpi-card">
            <span className="lux-kpi-label">当前正在播放</span>
            <strong className="lux-kpi-value lux-admin-overview-metric-value">
              {formatCount(nowPlaying.length)}
            </strong>
            <span className="lux-kpi-sub">
              {nowPlaying.length > 0 ? `${nowPlaying.length} 个活跃会话` : "当前无活跃会话"}
            </span>
          </div>

          <div className="lux-kpi-card">
            <span className="lux-kpi-label">系统内存</span>
            <strong className="lux-kpi-value lux-admin-overview-metric-value">
              {memoryPercent !== null ? `${memoryPercent.toFixed(1)}%` : "不可用"}
            </strong>
            <span className="lux-kpi-sub">{formatMemory(health.resources.memory)}</span>
          </div>

          <div className="lux-kpi-card">
            <span className="lux-kpi-label">用户数量</span>
            <strong className="lux-kpi-value lux-admin-overview-metric-value">
              {formatCount(stats.userCount)}
            </strong>
            <span className="lux-kpi-sub">
              <Users size={12} strokeWidth={2} aria-hidden="true" />
              <span>v{server.version} · {overviewStatus(health.status) || "运行中"}</span>
            </span>
          </div>
        </div>

        <div className="lux-inset-group lux-admin-server-group" aria-label="服务器与系统资源">
          <div className="lux-inset-row lux-inset-server-row">
            <div className="lux-inset-server-identity">
              <div className={`lux-admin-overview-status${status ? " is-online" : " is-alert"}`}>
                {overviewStatus(health.status) ? <><i />{overviewStatus(health.status)}</> : null}
              </div>
              <div className="lux-admin-overview-server-name-row">
                <span className="lux-admin-overview-server-name">{serverName ?? server.name}</span>
                <button
                  ref={nameEditorTriggerRef}
                  className="lux-admin-overview-name-edit"
                  type="button"
                  aria-label="编辑服务器名称"
                  onClick={openServerNameEditor}
                >
                  <Pencil size={15} />
                </button>
              </div>
            </div>
            <div className="lux-inset-server-meta">
              <OverviewInfo className="lux-bento-version" label="版本" value={`v${server.version}`} />
              <OverviewInfo
                className="lux-bento-hero-runtime"
                icon={<Clock3 className="lux-bento-inline-icon" size={14} strokeWidth={1.8} />}
                label="运行时长"
                value={formatRuntime(health.runtime.seconds)}
              />
            </div>
          </div>

          <ResourceMeter
            title="CPU 占用"
            tile={<span className="lux-bento-icon-tile is-cpu" aria-hidden="true"><Cpu size={14} strokeWidth={1.8} /></span>}
            badge={health.resources.cpu.available && health.resources.cpu.usagePercent !== null
              ? <span className="lux-inset-meter-badge is-cpu">{health.resources.cpu.usagePercent.toFixed(1)}%</span>
              : null}
            value={formatCpu(health.resources.cpu)}
            percent={health.resources.cpu.available ? health.resources.cpu.usagePercent : null}
            fillClass="is-cpu"
            progressLabel="CPU 使用率"
          />
          <ResourceMeter
            title="内存占用"
            tile={<span className="lux-bento-icon-tile is-memory" aria-hidden="true"><MemoryStick size={14} strokeWidth={1.8} /></span>}
            badge={memoryPercent !== null
              ? <span className="lux-inset-meter-badge is-memory">{memoryPercent.toFixed(1)}%</span>
              : null}
            value={formatMemory(health.resources.memory)}
            percent={memoryPercent}
            fillClass="is-memory"
            progressLabel="内存使用率"
          />
          <ResourceMeter
            title="存储空间"
            tile={<span className="lux-bento-icon-tile is-storage" aria-hidden="true"><Database size={14} strokeWidth={1.8} /></span>}
            badge={health.resources.mediaStorage.available && health.resources.mediaStorage.usagePercent !== null
              ? <span className="lux-inset-meter-badge is-storage">{health.resources.mediaStorage.usagePercent.toFixed(1)}% 已用</span>
              : null}
            value={formatStorage(health.resources.mediaStorage)}
            percent={health.resources.mediaStorage.available ? health.resources.mediaStorage.usagePercent : null}
            fillClass="is-storage"
            progressLabel="存储空间使用率"
          />
        </div>
      </section>

      {nameEditorOpen ? (
        <div className="lux-server-name-dialog-backdrop" role="presentation" onMouseDown={(event) => { if (event.target === event.currentTarget) closeServerNameEditor(); }}>
          <section className="lux-server-name-dialog" role="dialog" aria-modal="true" aria-labelledby="server-name-dialog-title">
            <button className="lux-server-name-dialog-close" type="button" aria-label="关闭服务器名称编辑" disabled={saveServerName.isPending} onClick={closeServerNameEditor}><X size={20} /></button>
            <form className="lux-server-name-dialog-form" onSubmit={(event) => { event.preventDefault(); if (draftServerName.trim()) saveServerName.mutate(); }}>
              <label id="server-name-dialog-title" htmlFor="server-name-dialog-input">服务器名称</label>
              <LuxTextField ref={nameEditorInputRef} id="server-name-dialog-input" name="serverName" value={draftServerName} maxLength={80} aria-describedby="server-name-dialog-help" onChange={(event) => setDraftServerName(event.target.value)} />
              <p id="server-name-dialog-help">此名称用于标识此服务器。</p>
              {saveServerName.error ? <p className="lux-server-name-dialog-error" role="alert">{saveServerName.error.message}</p> : null}
              <button className="lux-server-name-dialog-save" type="submit" disabled={saveServerName.isPending || !draftServerName.trim()}>{saveServerName.isPending ? "保存中…" : "保存"}</button>
            </form>
          </section>
        </div>
      ) : null}

      <section className="lux-admin-dashboard-monitor-section" aria-labelledby="now-playing-heading">
        <div className="lux-admin-monitor-heading"><div><h2 id="now-playing-heading">正在播放</h2><p>实时查看每个账户的播放状态、播放方式和输出轨道。</p></div><span className="lux-admin-monitor-count">{nowPlaying.length} 个会话</span></div>
        <AdminDashboardNowPlaying sessions={nowPlaying} />
      </section>

      {hexgateHealth.data ? (
        <section className="lux-admin-dashboard-monitor-section" aria-labelledby="hexgate-pipeline-heading">
          <div className="lux-admin-monitor-heading">
            <div>
              <h2 id="hexgate-pipeline-heading">云盘与自动化管线</h2>
              <p>115 号池、自动追更订阅与 STRM 实时入库状态。</p>
            </div>
            <div className="lux-admin-monitor-heading-actions">
              <Link className="lux-admin-monitor-link" to="/admin/cloud">
                打开云盘与管线面板
                <ArrowUpRight size={13} aria-hidden="true" />
              </Link>
            </div>
          </div>
          <div className="lux-inset-group lux-admin-pipeline-group" aria-label="云盘与管线健康指标">
            <Link className="lux-inset-row lux-inset-nav-row" to="/admin/cloud?tab=115">
              <div className="lux-inset-nav-main">
                <span className="lux-bento-icon-tile is-cloud" aria-hidden="true">
                  <Cloud size={14} strokeWidth={1.85} />
                </span>
                <div className="lux-inset-nav-copy">
                  <strong>115 账号池</strong>
                  <span>在线 / 已配置账号</span>
                </div>
              </div>
              <div className="lux-inset-nav-trailing">
                <strong className="lux-inset-nav-value">
                  {formatCount(hexgateHealth.data.accounts?.online ?? 0)} / {formatCount(hexgateHealth.data.accounts?.total ?? 0)}
                </strong>
                <ChevronRight className="lux-inset-chevron" size={16} aria-hidden="true" />
              </div>
            </Link>

            <Link className="lux-inset-row lux-inset-nav-row" to="/admin/discover">
              <div className="lux-inset-nav-main">
                <span className="lux-bento-icon-tile is-subscribe" aria-hidden="true">
                  <Compass size={14} strokeWidth={1.85} />
                </span>
                <div className="lux-inset-nav-copy">
                  <strong>自动订阅</strong>
                  <span>共 {formatCount(hexgateHealth.data.subscriptions?.total ?? 0)} 项订阅任务</span>
                </div>
              </div>
              <div className="lux-inset-nav-trailing">
                <strong className="lux-inset-nav-value">
                  {formatCount(hexgateHealth.data.subscriptions?.active ?? 0)} 项活跃
                </strong>
                <ChevronRight className="lux-inset-chevron" size={16} aria-hidden="true" />
              </div>
            </Link>

            <Link className="lux-inset-row lux-inset-nav-row" to="/admin/cloud?tab=strm">
              <div className="lux-inset-nav-main">
                <span className="lux-bento-icon-tile is-strm" aria-hidden="true">
                  <FileVideo2 size={14} strokeWidth={1.85} />
                </span>
                <div className="lux-inset-nav-copy">
                  <strong>STRM 任务</strong>
                  <span>
                    {hexgateHealth.data.strm?.running ? "正在同步生成中…" : "进程内增量联动已就绪"}
                  </span>
                </div>
              </div>
              <div className="lux-inset-nav-trailing">
                {hexgateHealth.data.strm?.running ? (
                  <span className="lux-status-pill is-direct"><i />同步中</span>
                ) : null}
                <strong className="lux-inset-nav-value">
                  {formatCount(hexgateHealth.data.strm?.tasks ?? 0)} 个任务
                </strong>
                <ChevronRight className="lux-inset-chevron" size={16} aria-hidden="true" />
              </div>
            </Link>

            <Link className="lux-inset-row lux-inset-nav-row" to="/admin/libraries">
              <div className="lux-inset-nav-main">
                <span className="lux-bento-icon-tile is-recent" aria-hidden="true">
                  <Sparkles size={14} strokeWidth={1.85} />
                </span>
                <div className="lux-inset-nav-copy">
                  <strong>近 7 天新增</strong>
                  <span>已直连 Lux 媒体库统计</span>
                </div>
              </div>
              <div className="lux-inset-nav-trailing">
                <strong className="lux-inset-nav-value">
                  +{formatCount(hexgateHealth.data.stats?.added_last_7_days ?? 0)}
                </strong>
                <ChevronRight className="lux-inset-chevron" size={16} aria-hidden="true" />
              </div>
            </Link>
          </div>
        </section>
      ) : null}

      <section className="lux-admin-dashboard-monitor-section lux-admin-activity-section" aria-labelledby="activity-heading">
        <div className="lux-admin-monitor-heading">
          <div><h2 id="activity-heading">活跃状况</h2><p>开始播放、暂停和停止播放会按时间更新。</p></div>
          <div className="lux-admin-monitor-heading-actions">
            <span className="lux-admin-monitor-count">最近 {recentPlaybackActivity.length} 条</span>
            <Link className="lux-admin-monitor-link" to="/admin/playback?tab=realtime">
              完整审计与共享排查
              <ArrowUpRight size={13} aria-hidden="true" />
            </Link>
          </div>
        </div>
        <AdminDashboardActivity events={recentPlaybackActivity} />
      </section>

    </div>
  );
}

interface ResourceMeterProps {
  title: string;
  tile: ReactNode;
  badge?: ReactNode;
  value: string;
  percent?: number | null;
  fillClass?: string;
  progressLabel?: string;
}

function ResourceMeter({ title, tile, badge, value, percent = null, fillClass = "", progressLabel }: ResourceMeterProps) {
  return (
    <div className="lux-inset-row lux-inset-meter-row">
      <div className="lux-inset-meter-head">
        <span className="lux-inset-meter-title">{tile}{title}</span>
        <strong className="lux-inset-meter-value lux-admin-overview-metric-value">{value}</strong>
      </div>
      <div className="lux-inset-meter-bar-wrap">
        {percent !== null ? (
          <div className="lux-inset-progress-track">
            <div
              className={`lux-inset-progress-fill ${fillClass}`.trim()}
              role="progressbar"
              aria-label={progressLabel}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={percent}
              style={{ width: `${Math.min(100, Math.max(0, percent))}%` }}
            />
          </div>
        ) : null}
        {badge}
      </div>
    </div>
  );
}

function OverviewInfo({ label, value, className = "", icon }: { label: string; value?: string; className?: string; icon?: ReactNode }) {
  return <div className={`lux-admin-overview-info ${className}`.trim()} data-overview-value={label}><span>{icon}<small>{label}：</small><strong aria-label={value ? undefined : `${label}数据未提供`}>{value ?? ""}</strong></span></div>;
}

function overviewStatus(status: string) {
  if (status === "ok") return "在线";
  if (status === "degraded") return "异常";
  return "";
}

function formatRuntime(seconds: number | null | undefined) {
  if (!Number.isFinite(seconds) || (seconds ?? 0) < 0) return "不可用";
  let remaining = Math.floor(seconds ?? 0);
  const days = Math.floor(remaining / 86_400);
  remaining %= 86_400;
  const hours = Math.floor(remaining / 3_600);
  remaining %= 3_600;
  const minutes = Math.floor(remaining / 60);
  const secs = remaining % 60;
  return [days ? `${days}天` : "", hours ? `${hours}时` : "", minutes ? `${minutes}分` : "", `${secs}秒`]
    .filter(Boolean)
    .join(" ");
}

function formatCpu(cpu: AdminDashboard["health"]["resources"]["cpu"]) {
  if (!cpu.available) return "不可用";
  if (cpu.usageCores === null || cpu.capacityCores === null || cpu.usagePercent === null) return "采样中";
  return `${cpu.usageCores.toFixed(1)} / ${cpu.capacityCores.toFixed(1)} 核`;
}

type MemoryResource = AdminDashboard["health"]["resources"]["memory"];

/** The container limit wins; without one the host's physical memory is the capacity. */
function memoryCapacityBytes(memory: MemoryResource) {
  const capacity = memory.limitBytes ?? memory.hostTotalBytes;
  return capacity !== null && capacity > 0 ? capacity : null;
}

function memoryUsagePercent(memory: MemoryResource) {
  const capacity = memoryCapacityBytes(memory);
  if (!memory.available || memory.usedBytes === null || capacity === null) return null;
  return Math.min(100, (memory.usedBytes * 100) / capacity);
}

function formatMemory(memory: MemoryResource) {
  if (!memory.available || memory.usedBytes === null) return "不可用";
  const capacity = memoryCapacityBytes(memory);
  return capacity === null ? formatBytes(memory.usedBytes) : `${formatBytes(memory.usedBytes)} / ${formatBytes(capacity)}`;
}

function formatStorage(storage: AdminDashboard["health"]["resources"]["mediaStorage"]) {
  if (!storage.available || storage.usedBytes === null || storage.totalBytes === null) return "不可用";
  return `${formatBytes(storage.usedBytes)} / ${formatBytes(storage.totalBytes)}`;
}

function formatCount(count: number) {
  if (!Number.isFinite(count) || count < 0) return "不可用";
  return Math.floor(count).toLocaleString("zh-CN");
}

function formatBytes(bytes: number) {
  if (!Number.isFinite(bytes) || bytes < 0) return "不可用";
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value.toFixed(unit === 0 ? 0 : 1)} ${units[unit]}`;
}

function AdminState({ label, error = false }: { label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"}><h1>{error ? "控制台暂时不可用" : "正在加载控制台"}</h1><p>{label}</p></section>;
}
