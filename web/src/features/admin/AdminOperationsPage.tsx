import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { AlertTriangle, CheckCircle2, ClipboardList, RefreshCw } from "lucide-react";
import { useMemo, useState, type ReactNode } from "react";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import { RegisteredPlansWorkbench } from "./RegisteredPlansWorkbench";
import { useAdminRealtimeConnectionState } from "./useAdminEvents";
import { LogsSection } from "./operations/AuditLogsSection";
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
  const [tab, setTab] = useState<OperationsTab>("registered");
  const [status, setStatus] = useState("");
  const [logLevel, setLogLevel] = useState("");
  const [logSearch, setLogSearch] = useState("");
  const [logExportFrom, setLogExportFrom] = useState(() => defaultLogDateRange().from);
  const [logExportTo, setLogExportTo] = useState(() => defaultLogDateRange().to);
  const [logExporting, setLogExporting] = useState(false);
  const [logExportError, setLogExportError] = useState("");
  const [logExportSuccess, setLogExportSuccess] = useState(false);
  const [taskPage, setTaskPage] = useState(1);
  const [taskPlanPage, setTaskPlanPage] = useState(1);
  const [taskPlanSearch, setTaskPlanSearch] = useState("");
  const tasks = useQuery({
    queryKey: queryKeys.adminScheduledTasks(taskPage),
    queryFn: () => api.adminScheduledTasks(taskPage),
  });
  const taskPlans = useQuery({
    queryKey: queryKeys.adminScheduledTaskPlans(taskPlanPage, "", taskPlanSearch),
    queryFn: () => api.adminScheduledTaskPlans(taskPlanPage, undefined, taskPlanSearch),
    placeholderData: keepPreviousData,
    retry: false,
  });
  const baseTaskPlans = useQuery({
    queryKey: queryKeys.adminScheduledTaskPlans(1, "", ""),
    queryFn: () => api.adminScheduledTaskPlans(1, undefined, ""),
    enabled: Boolean(taskPlans.data),
    retry: false,
  });
  const libraries = useQuery({
    queryKey: queryKeys.adminLibraries,
    queryFn: () => api.adminLibraries(),
  });
  const jobs = useQuery({
    queryKey: queryKeys.adminJobs(status),
    queryFn: () => status === "COMPLETED_WITH_ISSUES"
      ? api.adminJobs(undefined, { hasPostprocessingIssues: true })
      : api.adminJobs(status || undefined),
    enabled: status !== "DEFERRED",
    refetchInterval: realtimeJobsFallbackInterval,
  });
  // The pending aggregation only feeds the "低匹配 N 项" link on the runtime records rows, so it is
  // requested only while that tab is on screen; the badge counts need no pending number.
  const includePendingMetadataJobs = tab === "runs";
  const metadataJobs = useQuery({
    queryKey: queryKeys.adminMetadataJobs(status, includePendingMetadataJobs),
    queryFn: () =>
      api.adminMetadataReidentifyJobs(metadataStatusFilter(status), {
        includePending: includePendingMetadataJobs,
      }),
    // Switching to the runtime records keeps the rows already on screen while the pending
    // counts arrive, instead of replacing them with a full loading state.
    placeholderData: includePendingMetadataJobs ? keepPreviousData : undefined,
    refetchInterval: realtimeJobsFallbackInterval,
  });
  const strmJobs = useQuery({
    queryKey: queryKeys.adminStrmProbeJobs(status),
    queryFn: () => api.adminStrmProbeJobs(status || undefined),
    enabled: !isMetadataOnlyJobStatus(status),
    refetchInterval: jobsFallbackInterval,
  });
  const chapterJobs = useQuery({
    queryKey: queryKeys.adminChapterDetectionJobs(status),
    queryFn: () => api.adminChapterDetectionJobs(status || undefined),
    enabled: !isMetadataOnlyJobStatus(status),
    refetchInterval: jobsFallbackInterval,
  });
  const danmakuJobs = useQuery({
    queryKey: queryKeys.adminDanmakuMatchJobs(status),
    queryFn: () => api.adminDanmakuMatchJobs(status || undefined),
    enabled: !isMetadataOnlyJobStatus(status),
    refetchInterval: jobsFallbackInterval,
  });
  const libraryCoverJobs = useQuery({
    queryKey: queryKeys.adminLibraryCoverJobs(status),
    queryFn: () => api.adminLibraryCoverJobs(status || undefined),
    enabled: !isMetadataOnlyJobStatus(status),
    refetchInterval: jobsFallbackInterval,
  });
  const logs = useQuery({ queryKey: queryKeys.adminLogs, queryFn: () => api.adminLogs() });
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

  const jobItems: OperationsJob[] = [
    ...(jobs.data?.jobs ?? []).map((job): OperationsJob => ({ ...job, kind: "scan", jobType: job.jobType })),
    ...(metadataJobs.data?.jobs ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "metadata",
      jobType: jobTypeForMetadataJob(job),
    })),
    ...(strmJobs.data?.jobs ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "strm",
      jobType: "STRM_MEDIA_INFO",
    })),
    ...(chapterJobs.data?.jobs ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "chapter",
      jobType: "CHAPTER_DETECTION",
    })),
    ...(danmakuJobs.data?.jobs ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "danmaku",
      jobType: "DANMAKU_MATCH",
    })),
    ...(libraryCoverJobs.data?.jobs ?? []).map((job): OperationsJob => ({
      ...job,
      kind: "cover",
      jobType: "AUTO_LIBRARY_COVER",
    })),
  ].sort(compareOperationsJobs);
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

  const runningCount = jobItems.filter(isActiveJob).length;
  const failedCount = jobItems.filter((job) => job.status === "FAILED").length;
  const enabledCount = usingPlans
    ? registeredPlans.filter((plan) => plan.isEnabled && Boolean(plan.schedule)).length
    : registeredTasks.filter((task) => task.isEnabled && Boolean(task.schedule)).length;
  const libraryKinds = new Map((libraries.data?.libraries ?? []).map((library) => [library.id, library.kind]));
  const runtimeLoading = jobs.isLoading || metadataJobs.isLoading || strmJobs.isLoading || chapterJobs.isLoading || danmakuJobs.isLoading || libraryCoverJobs.isLoading;
  const runtimeError = jobs.error || metadataJobs.error || strmJobs.error || chapterJobs.error || danmakuJobs.error || libraryCoverJobs.error;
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

      <section className="lux-operations-summary" aria-label="任务概览">
        <OperationsStat label="已注册任务" value={usingPlans ? registeredPlanTotal : tasks.data?.total ?? registeredTasks.length} detail="系统与插件提供" icon={<ClipboardList size={18} />} />
        <OperationsStat label="已启用" value={enabledCount} detail="已配置执行计划" icon={<CheckCircle2 size={18} />} />
        <OperationsStat label="正在运行" value={runningCount} detail="实时运行记录" icon={<RefreshCw size={18} />} />
        <OperationsStat label="失败记录" value={failedCount} detail="需要关注" icon={<AlertTriangle size={18} />} tone={failedCount ? "warn" : "default"} />
      </section>

      <nav className="lux-operations-tabs" aria-label="任务与日志分区" role="tablist">
        <OperationsTabButton active={tab === "registered"} onClick={() => setTab("registered")} label="已注册任务" count={usingPlans ? registeredPlanTotal : tasks.data?.total ?? 0} />
        <OperationsTabButton active={tab === "runs"} onClick={() => setTab("runs")} label="运行记录" count={jobItems.length} />
        <OperationsTabButton active={tab === "logs"} onClick={() => setTab("logs")} label="系统日志" count={logItems.length} />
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
          onRefresh={() => { void taskPlans.refetch(); void baseTaskPlans.refetch(); void tasks.refetch(); }}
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
          jobs={jobItems}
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
        logsLoading ? <AdminOperationsState label="正在读取系统日志…" /> : <LogsSection
          logs={logItems}
          libraryNames={libraryNames}
          level={logLevel}
          search={logSearch}
          onLevelChange={setLogLevel}
          onSearchChange={setLogSearch}
          exportFrom={logExportFrom}
          exportTo={logExportTo}
          onExportFromChange={setLogExportFrom}
          onExportToChange={setLogExportTo}
          onExport={() => void exportLogs()}
          exporting={logExporting}
          exportError={logExportError}
          exportSuccess={logExportSuccess}
        />
      ) : null}
    </div>
  );
}

function OperationsStat({ label, value, detail, icon, tone = "default" }: { label: string; value: number; detail: string; icon: ReactNode; tone?: "default" | "warn" }) {
  return <div className={`lux-operations-stat${tone === "warn" ? " is-warn" : ""}`}><span className="lux-operations-stat-icon">{icon}</span><div><small>{label}</small><strong>{value.toLocaleString("zh-CN")}</strong><p>{detail}</p></div></div>;
}

function OperationsTabButton({ active, label, count, onClick }: { active: boolean; label: string; count: number; onClick: () => void }) {
  return <button className={`lux-operations-tab${active ? " is-active" : ""}`} type="button" role="tab" aria-selected={active} onClick={onClick}><span>{label}</span><small>{count}</small></button>;
}

function AdminOperationsState({ label, error = false }: { label: string; error?: boolean }) {
  return <section className="lux-admin-page-state" role={error ? "alert" : "status"} aria-busy={!error}>
    {!error ? <div className="lux-spinner" aria-hidden="true" /> : null}
    <h1>{error ? "任务数据加载失败" : "正在加载任务"}</h1>
    <p>{label}</p>
  </section>;
}
