import "./scan-activity.css";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Activity, FileClock, StopCircle } from "lucide-react";
import { createPortal } from "react-dom";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { Link } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminLibrary, AdminTaskActivity } from "../../lib/api/types";

const JOB_TYPE_LABELS: Record<string, string> = {
  RECONCILE_LIBRARY: "全量校验",
  RECONCILIATION_SCAN: "全量校验",
  INCREMENTAL_SCAN: "实时扫描",
  FILL_MISSING: "元数据刮削",
  FULL_REFRESH: "元数据完整刷新",
  REIDENTIFY: "元数据匹配",
  STRM_MEDIA_INFO: "STRM 媒体信息",
  CHAPTER_DETECTION: "片头片尾检测",
  DANMAKU_MATCH: "弹幕匹配",
  AUTO_LIBRARY_COVER: "媒体库封面",
};

const PHASE_LABELS: Record<string, string> = {
  DISCOVERY: "发现目录",
  INDEXING: "处理文件",
  FINALIZING: "收尾同步",
  POSTPROCESSING: "索引已完成，后处理进行中",
  IDLE: "等待调度",
};

export function ScanActivityPopover() {
  const queryClient = useQueryClient();
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const popoverRef = useRef<HTMLDivElement>(null);
  const [open, setOpen] = useState(false);
  const [popoverStyle, setPopoverStyle] = useState<CSSProperties>();
  const activity = useQuery({
    queryKey: queryKeys.adminTaskActivity,
    queryFn: () => api.adminTaskActivity(),
    refetchInterval: open
      ? 5_000
      : (query) => {
          const hasActiveJobs = (query.state.data?.activities ?? []).some((job) =>
            isActiveActivityJob(job),
          );
          return hasActiveJobs ? 15_000 : 30_000;
        },
    refetchIntervalInBackground: false,
  });
  const jobs = useMemo(() => {
    const active = (activity.data?.activities ?? []).filter((job) =>
      isActiveActivityJob(job),
    );
    return active.sort(compareJobs);
  }, [activity.data?.activities]);
  const primary = jobs[0];
  const hasLibraryScopedJob = jobs.some((job) => Boolean(job.libraryId?.trim()));
  const libraries = useQuery({
    queryKey: queryKeys.adminLibraries,
    queryFn: () => api.adminLibraries(),
    enabled: hasLibraryScopedJob,
    staleTime: 60_000,
  });
  const cancel = useMutation({
    mutationFn: (job: AdminTaskActivity) => cancelTask(job),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    },
  });
  const resetCancelRef = useRef(cancel.reset);
  resetCancelRef.current = cancel.reset;
  const resetCancel = useCallback(() => {
    resetCancelRef.current();
  }, []);

  const updatePopoverPosition = useCallback(() => {
    if (typeof window === "undefined") return;
    const isNarrow = typeof window.matchMedia === "function" && window.matchMedia("(max-width: 560px)").matches;
    if (isNarrow) {
      setPopoverStyle(undefined);
      return;
    }
    const trigger = triggerRef.current;
    if (!trigger) return;
    const rect = trigger.getBoundingClientRect();
    if (rect.width === 0 && rect.height === 0 && rect.top === 0 && rect.right === 0) {
      setPopoverStyle(undefined);
      return;
    }
    const visualViewport = window.visualViewport;
    const viewportWidth = visualViewport?.width ?? window.innerWidth;
    const viewportHeight = visualViewport?.height ?? window.innerHeight;
    const top = Math.max(8, Math.min(rect.bottom + 10, Math.max(8, viewportHeight - 120)));
    const right = Math.max(12, viewportWidth - rect.right);
    setPopoverStyle({ top, right });
  }, []);

  useLayoutEffect(() => {
    if (!open) return undefined;
    updatePopoverPosition();
    const handleViewportChange = () => updatePopoverPosition();
    window.addEventListener("resize", handleViewportChange);
    window.addEventListener("scroll", handleViewportChange, { passive: true });
    const visualViewport = window.visualViewport;
    visualViewport?.addEventListener("resize", handleViewportChange);
    visualViewport?.addEventListener("scroll", handleViewportChange);
    return () => {
      window.removeEventListener("resize", handleViewportChange);
      window.removeEventListener("scroll", handleViewportChange);
      visualViewport?.removeEventListener("resize", handleViewportChange);
      visualViewport?.removeEventListener("scroll", handleViewportChange);
    };
  }, [open, updatePopoverPosition]);

  useEffect(() => {
    if (!open) return undefined;
    const closeOnOutsidePointer = (event: PointerEvent) => {
      const target = event.target;
      if (
        target instanceof Node
        && !rootRef.current?.contains(target)
        && !popoverRef.current?.contains(target)
      ) {
        setOpen(false);
        resetCancel();
      }
    };
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.stopPropagation();
      setOpen(false);
      resetCancel();
      triggerRef.current?.focus();
    };
    document.addEventListener("pointerdown", closeOnOutsidePointer);
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("pointerdown", closeOnOutsidePointer);
      document.removeEventListener("keydown", closeOnEscape);
    };
  }, [open, resetCancel]);

  useEffect(() => {
    if (!jobs.length && open) {
      setOpen(false);
      resetCancel();
    }
  }, [jobs.length, open, resetCancel]);

  if (!primary) return null;

  const popover = open ? (
    <div
      ref={popoverRef}
      className="lux-scan-activity-popover"
      role="dialog"
      aria-label="后台任务活动"
      style={popoverStyle}
    >
      <div className="lux-scan-activity-heading">
        <span><FileClock size={16} aria-hidden="true" /> 正在处理</span>
        <strong>{jobs.length || 0}</strong>
      </div>
      {cancel.error ? <p className="lux-error-copy lux-scan-activity-error" role="alert">{cancel.error.message}</p> : null}
      <div className="lux-scan-activity-list">
        {jobs.map((job) => {
          const libName = libraryLabel(job, libraries.data?.libraries);
          const taskLabel = activityLabel(job);
          const progress = progressValue(job);
          const cancelAriaLabel = job.cancelRequested
            ? `停止中：${libName}，${taskLabel}`
            : `取消：${libName}，${taskLabel}`;
          return (
            <article key={job.id} className="lux-scan-activity-row">
              <div className="lux-scan-activity-row-heading">
                <strong title={libName}>{libName}</strong>
                <span>{taskLabel} · {progressLabel(job, libraries.data?.libraries)}</span>
              </div>
              <p>{phaseLabel(job)}{job.currentItem ? ` · ${job.currentItem}` : ""}</p>
              <div
                className="lux-scan-activity-progress"
                role="progressbar"
                aria-label={`${libName} · ${taskLabel}进度`}
                aria-valuemin={0}
                aria-valuemax={100}
                aria-valuenow={progress ?? undefined}
              >
                <span style={progress == null ? undefined : { width: `${progress}%` }} />
              </div>
              <div className="lux-scan-activity-actions">
                <Link to="/admin/jobs" onClick={() => setOpen(false)}>任务与日志</Link>
                {!isPostprocessingActivityJob(job) && job.kind !== "cover" ? <button type="button" aria-label={cancelAriaLabel} disabled={cancel.isPending || job.cancelRequested} onClick={() => cancel.mutate(job)}>
                  <StopCircle size={14} aria-hidden="true" /> {job.cancelRequested ? "停止中" : "取消"}
                </button> : null}
              </div>
            </article>
          );
        })}
      </div>
    </div>
  ) : null;

  return (
    <div ref={rootRef} className="lux-scan-activity">
      <button
        ref={triggerRef}
        className="lux-scan-activity-trigger is-active"
        type="button"
        aria-label={`后台任务活动：${libraryLabel(primary, libraries.data?.libraries)}，${activityLabel(primary)}`}
        aria-expanded={open}
        title="后台任务活动"
        onClick={() => {
          resetCancel();
          setOpen((value) => !value);
        }}
      >
        <Activity size={18} aria-hidden="true" />
        <span className="lux-scan-activity-dot" aria-hidden="true" />
      </button>
      {typeof document === "undefined" || !popover ? null : createPortal(popover, document.body)}
    </div>
  );
}

function activityLabel(job: AdminTaskActivity) {
  return JOB_TYPE_LABELS[job.taskType] ?? "后台任务";
}

function libraryLabel(job: AdminTaskActivity, libraries?: Array<{ id: string; name: string }>) {
  if (!job.libraryId?.trim()) return "全局任务";
  if (!libraries) return "媒体库";
  return libraries.find((library) => library.id === job.libraryId)?.name ?? "未知媒体库";
}

function phaseLabel(job: AdminTaskActivity) {
  if (job.status === "PENDING" || job.status === "QUEUED") return "等待调度";
  if (job.kind === "cover") return job.status === "RUNNING" ? "生成封面" : "处理中";
  if (job.scanPhase) return PHASE_LABELS[job.scanPhase] ?? "处理中";
  return "处理中";
}

function progressValue(job: AdminTaskActivity) {
  if (isFullLibraryScan(job)) return null;
  if (isPostprocessingActivityJob(job)) return null;
  if (job.kind === "scan" && job.discoveryCompleted === false) return null;
  if (!job.totalCount || !Number.isFinite(job.totalCount) || job.totalCount <= 0) return null;
  const processed = typeof job.processedCount === "number" && Number.isFinite(job.processedCount)
    ? Math.max(0, job.processedCount)
    : 0;
  return Math.min(100, Math.round((processed / job.totalCount) * 100));
}

function progressLabel(job: AdminTaskActivity, libraries?: Array<{ id: string; kind?: AdminLibrary["kind"] }>) {
  if (isFullLibraryScan(job)) {
    const kind = libraries?.find((library) => library.id === job.libraryId)?.kind;
    return formatProcessedMediaCount(job.processedMediaCount, kind);
  }
  if (isPostprocessingActivityJob(job)) return "索引完成，后处理进行中";
  if (job.kind === "scan" && job.discoveryCompleted === false) return "发现中";
  const total = job.totalCount ?? 0;
  return total > 0 ? `${job.processedCount ?? 0}/${total}` : "发现中";
}

function isFullLibraryScan(job: AdminTaskActivity) {
  return job.kind === "scan"
    && (job.taskType === "RECONCILE_LIBRARY" || job.taskType === "RECONCILIATION_SCAN");
}

function formatProcessedMediaCount(count: number | null | undefined, kind?: AdminLibrary["kind"]) {
  if (count == null) return "媒体进度不可用";
  const formattedCount = count.toLocaleString("zh-CN");
  if (kind === "MOVIE") return `已处理 ${formattedCount} 部电影`;
  if (kind === "SERIES") return `已处理 ${formattedCount} 部剧`;
  return `已处理 ${formattedCount} 项媒体`;
}

function jobStatusRank(job: AdminTaskActivity): number {
  if (job.status === "RUNNING") return 0;
  if (isPostprocessingActivityJob(job)) return 1;
  if (job.status === "PENDING" || job.status === "QUEUED") return 2;
  return 3;
}

function parseCreatedAtMs(value: AdminTaskActivity["createdAt"]): number {
  if (typeof value === "number") return Number.isFinite(value) ? value : 0;
  if (typeof value === "string" && value.trim().length > 0) {
    const numeric = Number(value);
    if (Number.isFinite(numeric)) return numeric;
    const parsed = Date.parse(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return 0;
}

function compareJobs(left: AdminTaskActivity, right: AdminTaskActivity) {
  const rankDiff = jobStatusRank(left) - jobStatusRank(right);
  if (rankDiff !== 0) return rankDiff;
  const timeDiff = parseCreatedAtMs(right.createdAt) - parseCreatedAtMs(left.createdAt);
  if (timeDiff !== 0) return timeDiff;
  return left.id.localeCompare(right.id) || left.kind.localeCompare(right.kind);
}

function isPostprocessingActivityJob(job: AdminTaskActivity) {
  return job.kind === "scan" && job.scanPhase === "POSTPROCESSING";
}

function isActiveActivityJob(job: AdminTaskActivity) {
  return job.status === "RUNNING"
    || job.status === "PENDING"
    || job.status === "QUEUED"
    || isPostprocessingActivityJob(job);
}

function cancelTask(job: AdminTaskActivity) {
  switch (job.kind) {
    case "scan": return api.cancelAdminJob(job.id);
    case "metadata": return api.cancelMetadataReidentify(job.id);
    case "strm": return api.cancelStrmProbeJob(job.id);
    case "chapter": return api.cancelChapterDetection(job.id);
    case "danmaku": return api.cancelDanmakuMatch(job.id);
    default: return Promise.reject(new Error("该任务暂不支持取消"));
  }
}
