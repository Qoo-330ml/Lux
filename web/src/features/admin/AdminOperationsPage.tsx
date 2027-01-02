import "./styles/05-operations-and-logs.css";
import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AlertTriangle, CheckCircle2, ClipboardList, RefreshCw } from "lucide-react";
import { lazy, Suspense, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import { RegisteredPlansWorkbench } from "./RegisteredPlansWorkbench";
import { useAdminRealtimeConnectionState } from "./useAdminEvents";
import { AuditLogsList } from "./operations/AuditLogsSection";
import type { ActiveLogChannelId, AuditLogLevel } from "@/pages/logs/LogFilterHeader";

const AdminHexLogsPanel = lazy(() =>
  import("../hex/AdminHexLogsPanel").then(({ AdminHexLogsPanel }) => ({ default: AdminHexLogsPanel })),
);
import {
  auditLevel,
  compareOperationsJobs,
  defaultLogDateRange,
  formatAuditEvent,
  formatTargetType,
  isActiveJob,
  isEmptyDefaultLibraryPlan,
  isMetadataOnlyJobStatus,
  jobTypeForMetadataJob,
  metadataStatusFilter,
  taskLabel,
  type OperationsJob,
  type OperationsTab,
} from "./operations/formatters";
import { RunsSection } from "./operations/JobRow";
import { Pagination, RegisteredTasksSection } from "./operations/RegisteredTasksSection";

export function AdminOperationsPage() {
  const queryClient = useQueryClient();
  // LUX-898: the four runtime-record lists only *slow down* while the admin channel is connected.
  // Only the scanner and the metadata reidentify service publish `jobs` frames; STRM probe, chapter
  // detection, danmaku matching and library cover write progress to the database without an event,
  // so stopping the timers would leave those rows at RUNNING. The badge counts keep coming from the
  // same queries either way.
  const adminRealtimeState = useAdminRealtimeConnectionState();
  const jobsFallbackInterval = adminRealtimeState === "connected"
    ? queryRefreshIntervals.adminJobsConnected
    : queryRefreshIntervals.adminJobs;
  const realtimeJobsFallbackInterval = adminRealtimeState === "connected"
    ? false
    : queryRefreshIntervals.adminJobs;
  const [searchParams, setSearchParams] = useSearchParams();
  const [tab, setTabState] = useState<OperationsTab>(() => resolveOperationsTab(searchParams.get("tab")));
  useEffect(() => {
    const raw = searchParams.get("tab");
    if (raw === "runs" || raw === "logs" || raw === "hex-logs" || raw === "registered") {
      setTabState(resolveOperationsTab(raw));
    }
  }, [searchParams]);
  const initialLogChannel = resolveLogChannel(searchParams.get("channel"));
  const setTab = (next: OperationsTab) => {
    setTabState(next);
    const nextParams = new URLSearchParams(searchParams);
    if (next === "registered") nextParams.delete("tab");
    else nextParams.set("tab", next);
    setSearchParams(nextParams, { replace: true });
  };
  const [status, setStatus] = useState("");
  const tabsRef = useRef<HTMLElement>(null);

  useEffect(() => {
    const raf = window.requestAnimationFrame(() => {
      const container = tabsRef.current;
      if (!container || container.scrollWidth <= container.clientWidth + 2) return;
      const activeEl = container.querySelector<HTMLElement>('[aria-selected="true"]');
      if (!activeEl) return;
      const cRect = container.getBoundingClientRect();
      const aRect = activeEl.getBoundingClientRect();
      const targetLeft =
        container.scrollLeft + (aRect.left - cRect.left) - (container.clientWidth - aRect.width) / 2;
      const clamped = Math.max(0, Math.min(container.scrollWidth - container.clientWidth, targetLeft));
      if (typeof container.scrollTo === "function") {
        container.scrollTo({ left: clamped, behavior: "auto" });
      } else {
        container.scrollLeft = clamped;
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [tab]);
  const [logLevel, setLogLevel] = useState<AuditLogLevel>("");
  const [logSearch, setLogSearch] = useState("");
  const [logExportFrom, setLogExportFrom] = useState(() => defaultLogDateRange().from);
  const [logExportTo, setLogExportTo] = useState(() => defaultLogDateRange().to);
  const [logExporting, setLogExporting] = useState(false);
  const [logExportError, setLogExportError] = useState("");
  const [logExportSuccess, setLogExportSuccess] = useState(false);
  const [taskPage, setTaskPage] = useState(1);
  const [taskPlanPage, setTaskPlanPage] = useState(1);
  const [taskPlanSearch, setTaskPlanSearch] = useState("");
  const isRegisteredTab = tab === "registered";
  const isRunsTab = tab === "runs";
  const isLogsTab = tab === "logs";
  const tasks = useQuery({
    queryKey: queryKeys.adminScheduledTasks(taskPage),
    queryFn: () => api.adminScheduledTasks(taskPage),
    enabled: isRegisteredTab,
  });
  const taskPlans = useQuery({
    queryKey: queryKeys.adminScheduledTaskPlans(taskPlanPage, "", taskPlanSearch),
    queryFn: () => api.adminScheduledTaskPlans(taskPlanPage, undefined, taskPlanSearch),
    placeholderData: keepPreviousData,
    enabled: isRegisteredTab,
    retry: false,
  });
  const baseTaskPlans = useQuery({
    queryKey: queryKeys.adminScheduledTaskPlans(1, "", ""),
    queryFn: () => api.adminScheduledTaskPlans(1, undefined, ""),
    enabled: isRegisteredTab && Boolean(taskPlans.data),
    retry: false,
  });
  const libraries = useQuery({
    queryKey: queryKeys.adminLibraries,
    queryFn: () => api.adminLibraries(),
    staleTime: 60_000,
  });
  const hasStatusFilter = status !== "";
  // The pending aggregation only feeds the "低匹配 N 项" link on the runtime records rows, so it is
  // requested only while that tab is on screen.
  const includePendingMetadataJobs = isRunsTab;
  const activeRealtimeJobsInterval = isRunsTab ? realtimeJobsFallbackInterval : false;
  const activeJobsInterval = isRunsTab ? jobsFallbackInterval : false;
  const allJobs = useQuery({
    queryKey: queryKeys.adminJobs(""),
    queryFn: () => api.adminJobs(undefined),
    enabled: isRunsTab,
    refetchInterval: activeRealtimeJobsInterval,
  });
  const allMetadataJobs = useQuery({
    queryKey: queryKeys.adminMetadataJobs("", includePendingMetadataJobs && !hasStatusFilter),
    queryFn: () =>
      api.adminMetadataReidentifyJobs(undefined, {
        includePending: includePendingMetadataJobs && !hasStatusFilter,
      }),
    // Switching to the runtime records keeps the rows already on screen while the pending
    // counts arrive, instead of replacing them with a full loading state.
    placeholderData: includePendingMetadataJobs && !hasStatusFilter ? keepPreviousData : undefined,
    enabled: isRunsTab,
    refetchInterval: activeRealtimeJobsInterval,
  });
  const allStrmJobs = useQuery({
    queryKey: queryKeys.adminStrmProbeJobs(""),
    queryFn: () => api.adminStrmProbeJobs(undefined),
    enabled: isRunsTab,
    refetchInterval: activeJobsInterval,
  });
  const allChapterJobs = useQuery({
    queryKey: queryKeys.adminChapterDetectionJobs(""),
    queryFn: () => api.adminChapterDetectionJobs(undefined),
    enabled: isRunsTab,
    refetchInterval: activeJobsInterval,
  });
  const allDanmakuJobs = useQuery({
    queryKey: queryKeys.adminDanmakuMatchJobs(""),
    queryFn: () => api.adminDanmakuMatchJobs(undefined),
    enabled: isRunsTab,
    refetchInterval: activeJobsInterval,
  });
  const allLibraryCoverJobs = useQuery({
    queryKey: queryKeys.adminLibraryCoverJobs(""),
    queryFn: () => api.adminLibraryCoverJobs(undefined),
    enabled: isRunsTab,
    refetchInterval: activeJobsInterval,
  });
  const filteredJobs = useQuery({
    queryKey: hasStatusFilter ? queryKeys.adminJobs(status) : ["admin", "jobs", "filtered-idle"],
    queryFn: () => status === "COMPLETED_WITH_ISSUES"
      ? api.adminJobs(undefined, { hasPostprocessingIssues: true })
      : api.adminJobs(status || undefined),
    enabled: isRunsTab && hasStatusFilter && status !== "DEFERRED",
    refetchInterval: isRunsTab && hasStatusFilter ? realtimeJobsFallbackInterval : false,
  });
  const filteredMetadataJobs = useQuery({
    queryKey: hasStatusFilter
      ? queryKeys.adminMetadataJobs(status, includePendingMetadataJobs)
      : ["admin", "metadata-jobs", "filtered-idle"],
    queryFn: () =>
      api.adminMetadataReidentifyJobs(metadataStatusFilter(status), {
        includePending: includePendingMetadataJobs,
      }),
    placeholderData: hasStatusFilter && includePendingMetadataJobs ? keepPreviousData : undefined,
    enabled: isRunsTab && hasStatusFilter,
    refetchInterval: isRunsTab && hasStatusFilter ? realtimeJobsFallbackInterval : false,
  });
  const filteredStrmJobs = useQuery({
    queryKey: hasStatusFilter ? queryKeys.adminStrmProbeJobs(status) : ["admin", "strm-probe-jobs", "filtered-idle"],
    queryFn: () => api.adminStrmProbeJobs(status || undefined),
    enabled: isRunsTab && hasStatusFilter && !isMetadataOnlyJobStatus(status),
    refetchInterval: isRunsTab && hasStatusFilter ? jobsFallbackInterval : false,
  });
  const filteredChapterJobs = useQuery({
    queryKey: hasStatusFilter ? queryKeys.adminChapterDetectionJobs(status) : ["admin", "chapter-detection-jobs", "filtered-idle"],
    queryFn: () => api.adminChapterDetectionJobs(status || undefined),
    enabled: isRunsTab && hasStatusFilter && !isMetadataOnlyJobStatus(status),
    refetchInterval: isRunsTab && hasStatusFilter ? jobsFallbackInterval : false,
  });
  const filteredDanmakuJobs = useQuery({
    queryKey: hasStatusFilter ? queryKeys.adminDanmakuMatchJobs(status) : ["admin", "danmaku-match-jobs", "filtered-idle"],
    queryFn: () => api.adminDanmakuMatchJobs(status || undefined),
    enabled: isRunsTab && hasStatusFilter && !isMetadataOnlyJobStatus(status),
    refetchInterval: isRunsTab && hasStatusFilter ? jobsFallbackInterval : false,
  });
  const filteredLibraryCoverJobs = useQuery({
    queryKey: hasStatusFilter ? queryKeys.adminLibraryCoverJobs(status) : ["admin", "library-cover-jobs", "filtered-idle"],
    queryFn: () => api.adminLibraryCoverJobs(status || undefined),
    enabled: isRunsTab && hasStatusFilter && !isMetadataOnlyJobStatus(status),
    refetchInterval: isRunsTab && hasStatusFilter ? jobsFallbackInterval : false,
  });
  const logs = useQuery({
    queryKey: queryKeys.adminLogs,
    queryFn: () => api.adminLogs(),
    enabled: isLogsTab,
  });
  const cancel = useMutation({
    mutationFn: (jobId: string) => api.cancelAdminJob(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot }),
  });
  const cancelMetadata = useMutation({
    mutationFn: (jobId: string) => api.cancelMetadataReidentify(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminMetadataJobsRoot }),
  });
  const cancelStrm = useMutation({
    mutationFn: (jobId: string) => api.cancelStrmProbeJob(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminStrmProbeJobsRoot }),
  });
  const retry = useMutation({
    mutationFn: (jobId: string) => api.retryAdminJob(jobId),
    onSuccess: async (_result, jobId) => {
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.adminJobEventsRoot(jobId) }),
      ]);
      queryClient.removeQueries({ queryKey: queryKeys.adminJobEventsRoot(jobId) });
    },
  });
  const retryMetadata = useMutation({
    mutationFn: (jobId: string) => api.retryMetadataReidentify(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminMetadataJobsRoot }),
  });
  const retryStrm = useMutation({
    mutationFn: (jobId: string) => api.retryStrmProbeJob(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminStrmProbeJobsRoot }),
  });
  const cancelChapter = useMutation({
    mutationFn: (jobId: string) => api.cancelChapterDetection(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminChapterDetectionJobsRoot }),
  });
  const retryChapter = useMutation({
    mutationFn: (jobId: string) => api.retryChapterDetection(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminChapterDetectionJobsRoot }),
  });
  const cancelDanmaku = useMutation({
    mutationFn: (jobId: string) => api.cancelDanmakuMatch(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminDanmakuMatchJobsRoot }),
  });
  const retryDanmaku = useMutation({
    mutationFn: (jobId: string) => api.retryDanmakuMatch(jobId),
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: queryKeys.adminDanmakuMatchJobsRoot }),
  });

  const allJobItems: OperationsJob[] = combineOperationsJobs({
    scan: allJobs.data?.jobs,
    metadata: allMetadataJobs.data?.jobs,
    strm: allStrmJobs.data?.jobs,
    chapter: allChapterJobs.data?.jobs,
    danmaku: allDanmakuJobs.data?.jobs,
    cover: allLibraryCoverJobs.data?.jobs,
  });
  const visibleJobItems: OperationsJob[] = hasStatusFilter
    ? combineOperationsJobs({
        scan: status !== "DEFERRED" ? filteredJobs.data?.jobs : undefined,
        metadata: filteredMetadataJobs.data?.jobs,
        strm: !isMetadataOnlyJobStatus(status) ? filteredStrmJobs.data?.jobs : undefined,
        chapter: !isMetadataOnlyJobStatus(status) ? filteredChapterJobs.data?.jobs : undefined,
        danmaku: !isMetadataOnlyJobStatus(status) ? filteredDanmakuJobs.data?.jobs : undefined,
        cover: !isMetadataOnlyJobStatus(status) ? filteredLibraryCoverJobs.data?.jobs : undefined,
      })
    : allJobItems;
  const registeredTasks = tasks.data?.scheduledTasks ?? [];
  const allRegisteredPlans = taskPlans.data?.plans ?? [];
  const registeredPlans = allRegisteredPlans.filter((plan) => !isEmptyDefaultLibraryPlan(plan));
  const hiddenPlanCount = allRegisteredPlans.length - registeredPlans.length;
  const registeredPlanTotal = taskPlans.data?.total == null
    ? registeredPlans.length
    : Math.max(registeredPlans.length, taskPlans.data.total - hiddenPlanCount);
  const libraryNames = useMemo(
    () => new Map((libraries.data?.libraries ?? []).map((library) => [library.id, library.name])),
    [libraries.data?.libraries],
  );
  const logItems = useMemo(() => {
    const query = logSearch.trim().toLowerCase();
    return (logs.data?.events ?? []).filter((log) => {
      const matchesLevel = !logLevel || logLevel === auditLevel(log);
      if (!matchesLevel) return false;
      if (!query) return true;
      const targetLibraryName = log.targetType === "library" && log.targetId
        ? libraryNames.get(log.targetId) ?? ""
        : "";
      const metadataLibraryName = typeof log.metadata?.libraryId === "string"
        ? libraryNames.get(log.metadata.libraryId) ?? log.metadata.libraryId
        : "";
      const itemTitle = typeof log.metadata?.itemTitle === "string" ? log.metadata.itemTitle : "";
      const deviceName = typeof log.metadata?.deviceName === "string" ? log.metadata.deviceName : "";
      const searchable = [
        log.eventType,
        formatAuditEvent(log.eventType),
        log.actorUsername || "系统",
        log.targetType ?? "",
        log.targetType ? formatTargetType(log.targetType) : "",
        log.targetId ?? "",
        targetLibraryName,
        metadataLibraryName,
        itemTitle,
        deviceName,
      ].join(" ").toLowerCase();
      return searchable.includes(query);
    });
  }, [libraryNames, logLevel, logSearch, logs.data?.events]);

  const usingPlans = Boolean(taskPlans.data);
  if (!usingPlans && taskPlans.isLoading && tasks.isLoading) return <AdminOperationsState label="正在读取注册任务…" />;
  if (!usingPlans && !taskPlans.isLoading && tasks.error && !tasks.data) return <AdminOperationsState label={tasks.error.message || "注册任务加载失败"} error />;
  if (!usingPlans && tasks.isLoading) return <AdminOperationsState label="正在读取注册任务…" />;

  const runningCount = allJobItems.filter(isActiveJob).length;
  const failedCount = allJobItems.filter((job) => job.status === "FAILED").length;
  const enabledCount = usingPlans
    ? registeredPlans.filter((plan) => plan.isEnabled && Boolean(plan.schedule)).length
    : registeredTasks.filter((task) => task.isEnabled && Boolean(task.schedule)).length;
  const libraryKinds = new Map((libraries.data?.libraries ?? []).map((library) => [library.id, library.kind]));
  const runtimeLoading = hasStatusFilter
    ? (filteredJobs.isLoading || filteredMetadataJobs.isLoading || filteredStrmJobs.isLoading || filteredChapterJobs.isLoading || filteredDanmakuJobs.isLoading || filteredLibraryCoverJobs.isLoading)
    : (allJobs.isLoading || allMetadataJobs.isLoading || allStrmJobs.isLoading || allChapterJobs.isLoading || allDanmakuJobs.isLoading || allLibraryCoverJobs.isLoading);
  const runtimeError = (hasStatusFilter
    ? (filteredJobs.error || filteredMetadataJobs.error || filteredStrmJobs.error || filteredChapterJobs.error || filteredDanmakuJobs.error || filteredLibraryCoverJobs.error)
    : null)
    || allJobs.error || allMetadataJobs.error || allStrmJobs.error || allChapterJobs.error || allDanmakuJobs.error || allLibraryCoverJobs.error;
  const jobActionError = cancel.error || cancelMetadata.error || cancelStrm.error || cancelChapter.error || cancelDanmaku.error || retry.error || retryMetadata.error || retryStrm.error || retryChapter.error || retryDanmaku.error;
  const logsLoading = logs.isLoading;
  async function exportLogs() {
    setLogExportError("");
    setLogExportSuccess(false);
    if (!logExportFrom || !logExportTo || logExportFrom > logExportTo) {
      setLogExportError("请选择有效的 UTC 起止日期。");
      return;
    }
    setLogExporting(true);
    try {
      const blob = await api.exportAdminLogs(logExportFrom, logExportTo);
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = logExportFrom === logExportTo
        ? `lux.${logExportFrom}.log`
        : `lux-logs-${logExportFrom.replaceAll("-", "")}-${logExportTo.replaceAll("-", "")}.zip`;
      document.body.append(link);
      link.click();
      link.remove();
      window.setTimeout(() => URL.revokeObjectURL(url), 0);
      setLogExportSuccess(true);
    } catch (error) {
      setLogExportError(error instanceof Error ? error.message : "日志导出失败，请重试。");
    } finally {
      setLogExporting(false);
    }
  }
  return (
    <div className="lux-admin-page lux-admin-operations-page">
      <header className="lux-admin-page-heading lux-operations-heading">
        <div><span className="lux-eyebrow">任务总览</span><h1>任务与日志</h1><p>所有后台工作都从系统或插件注册开始。</p></div>
      </header>
      {libraries.isLoading ? <p className="lux-admin-muted" role="status">注册任务已加载，正在读取媒体库名称…</p> : null}
      {libraries.error ? <p className="lux-error-copy" role="alert">媒体库名称加载失败：{libraries.error.message}</p> : null}
      {runtimeError ? <p className="lux-error-copy" role="alert">部分运行记录加载失败：{runtimeError.message}</p> : null}
      {logs.error ? <p className="lux-error-copy" role="alert">系统日志加载失败：{logs.error.message}</p> : null}

      {tab !== "logs" ? (
        <section className="lux-operations-summary" aria-label="任务概览">
          <OperationsStat label="已注册任务" value={usingPlans ? registeredPlanTotal : tasks.data?.total ?? registeredTasks.length} detail="系统与插件提供" icon={<ClipboardList size={18} />} />
          <OperationsStat label="已启用" value={enabledCount} detail="已配置执行计划" icon={<CheckCircle2 size={18} />} />
          <OperationsStat label="正在运行" value={runningCount} detail="实时运行记录" icon={<RefreshCw size={18} />} />
          <OperationsStat label="失败记录" value={failedCount} detail="需要关注" icon={<AlertTriangle size={18} />} tone={failedCount ? "warn" : "default"} />
        </section>
      ) : null}

      <nav ref={tabsRef} className="lux-operations-tabs" aria-label="任务与日志分区" role="tablist">
        <OperationsTabButton active={tab === "registered"} onClick={() => setTab("registered")} label="已注册任务" count={usingPlans ? registeredPlanTotal : tasks.data?.total ?? 0} />
        <OperationsTabButton active={tab === "runs"} onClick={() => setTab("runs")} label="运行记录" count={allJobItems.length} />
        <OperationsTabButton active={tab === "logs"} onClick={() => setTab("logs")} label="日志" />
      </nav>

      {tab === "registered" ? (
        usingPlans ? <RegisteredPlansWorkbench
          plans={registeredPlans}
          allPlans={allRegisteredPlans}
          baselinePlans={baseTaskPlans.data?.plans ?? allRegisteredPlans}
          libraries={libraries.data?.libraries ?? []}
          page={taskPlanPage}
          pageSize={taskPlans.data?.pageSize ?? 50}
          total={registeredPlanTotal}
          search={taskPlanSearch}
          onSearchChange={(value) => { setTaskPlanSearch(value); setTaskPlanPage(1); }}
          onPageChange={setTaskPlanPage}
          onRefresh={() => {
            void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
            void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTasksRoot });
          }}
          onOpenRunsTab={() => setTab("runs")}
          taskLabel={taskLabel}
          pagination={<Pagination page={taskPlanPage} pageSize={taskPlans.data?.pageSize ?? 50} total={registeredPlanTotal} onPageChange={setTaskPlanPage} />}
        /> : <RegisteredTasksSection
          tasks={registeredTasks}
          page={taskPage}
          pageSize={tasks.data?.pageSize ?? 100}
          total={tasks.data?.total ?? 0}
          onPageChange={setTaskPage}
          onRefresh={() => void tasks.refetch()}
        />
      ) : null}
      {tab === "runs" ? (
        runtimeLoading ? <AdminOperationsState label="正在读取运行记录…" /> : <>
        {jobActionError ? <p className="lux-error-copy" role="alert">任务操作失败：{jobActionError.message}</p> : null}
        <RunsSection
          jobs={visibleJobItems}
          libraryNames={libraryNames}
          libraryKinds={libraryKinds}
          status={status}
          onStatusChange={setStatus}
          onCancel={(job) => job.kind === "cover" ? undefined : job.kind === "metadata" ? cancelMetadata.mutate(job.id) : job.kind === "strm" ? cancelStrm.mutate(job.id) : job.kind === "chapter" ? cancelChapter.mutate(job.id) : job.kind === "danmaku" ? cancelDanmaku.mutate(job.id) : cancel.mutate(job.id)}
          onRetry={(job) => job.kind === "cover" ? undefined : job.kind === "metadata" ? retryMetadata.mutate(job.id) : job.kind === "strm" ? retryStrm.mutate(job.id) : job.kind === "chapter" ? retryChapter.mutate(job.id) : job.kind === "danmaku" ? retryDanmaku.mutate(job.id) : retry.mutate(job.id)}
          busy={cancel.isPending || cancelMetadata.isPending || cancelStrm.isPending || cancelChapter.isPending || cancelDanmaku.isPending || retry.isPending || retryMetadata.isPending || retryStrm.isPending || retryChapter.isPending || retryDanmaku.isPending}
        />
        </>
      ) : null}
      {tab === "logs" ? (
        <Suspense fallback={<AdminOperationsState label="正在读取日志…" />}>
          <AdminHexLogsPanel
            initialChannel={initialLogChannel}
            auditChannel={{
              total: logItems.length,
              search: logSearch,
              level: logLevel,
              onSearchChange: setLogSearch,
              onLevelChange: setLogLevel,
              renderBody: () =>
                logsLoading
                  ? <AdminOperationsState label="正在读取管理审计日志…" />
                  : <AuditLogsList logs={logItems} libraryNames={libraryNames} />,
            }}
            hostLogExport={{
              from: logExportFrom,
              to: logExportTo,
              exporting: logExporting,
              error: logExportError,
              success: logExportSuccess,
              onFromChange: setLogExportFrom,
              onToChange: setLogExportTo,
              onExport: () => void exportLogs(),
            }}
          />
        </Suspense>
      ) : null}
    </div>
  );
}

function resolveOperationsTab(raw: string | null): OperationsTab {
  if (raw === "runs") return "runs";
  if (raw === "logs" || raw === "hex-logs") return "logs";
  return "registered";
}

function resolveLogChannel(raw: string | null): ActiveLogChannelId {
  switch (raw) {
    case "pipeline":
    case "subscription":
    case "emby":
    case "storage":
    case "system":
    case "audit":
      return raw;
    default:
      return "all";
  }
}

function OperationsStat({ label, value, detail, icon, tone = "default" }: { label: string; value: number; detail: string; icon: ReactNode; tone?: "default" | "warn" }) {
  return <div className={`lux-operations-stat${tone === "warn" ? " is-warn" : ""}`}><span className="lux-operations-stat-icon">{icon}</span><div><small>{label}</small><strong>{value.toLocaleString("zh-CN")}</strong><p>{detail}</p></div></div>;
}

function OperationsTabButton({ active, label, count, onClick }: { active: boolean; label: string; count?: number; onClick: () => void }) {
  return <button className={`lux-operations-tab${active ? " is-active" : ""}`} type="button" role="tab" aria-selected={active} onClick={onClick}><span>{label}</span>{count !== undefined ? <small>{count}</small> : null}</button>;
}

function combineOperationsJobs({
  scan,
  metadata,
  strm,
  chapter,
  danmaku,
  cover,
}: {
  scan?: Array<Extract<OperationsJob, { kind: "scan" }> extends infer T ? Omit<T, "kind" | "jobType"> & { jobType: string } : never>;
  metadata?: Array<Omit<Extract<OperationsJob, { kind: "metadata" }>, "kind" | "jobType">>;
  strm?: Array<Omit<Extract<OperationsJob, { kind: "strm" }>, "kind" | "jobType">>;
  chapter?: Array<Omit<Extract<OperationsJob, { kind: "chapter" }>, "kind" | "jobType">>;
  danmaku?: Array<Omit<Extract<OperationsJob, { kind: "danmaku" }>, "kind" | "jobType">>;
  cover?: Array<Omit<Extract<OperationsJob, { kind: "cover" }>, "kind" | "jobType">>;
}): OperationsJob[] {
  return [
    ...(scan ?? []).map((job): OperationsJob => ({ ...job, kind: "scan", jobType: job.jobType })),
    ...(metadata ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "metadata",
      jobType: jobTypeForMetadataJob(job),
    })),
    ...(strm ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "strm",
      jobType: "STRM_MEDIA_INFO",
    })),
    ...(chapter ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "chapter",
      jobType: "CHAPTER_DETECTION",
    })),
    ...(danmaku ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "danmaku",
      jobType: "DANMAKU_MATCH",
    })),
    ...(cover ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "cover",
      jobType: "AUTO_LIBRARY_COVER",
    })),
  ].sort(compareOperationsJobs);
}

function AdminOperationsState({ label, error = false }: { label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"} aria-busy={!error}>
    {!error ? <div className="lux-spinner" aria-hidden="true" /> : null}
    <h1>{error ? "任务数据加载失败" : "正在加载任务"}</h1>
    <p>{label}</p>
  </section>;
}
