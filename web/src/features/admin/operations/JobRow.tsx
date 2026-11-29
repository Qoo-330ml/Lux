import { useQuery } from "@tanstack/react-query";
import {
  AlertTriangle,
  CheckCircle2,
  ChevronDown,
  Clock,
  Database,
  FileClock,
  Inbox,
  Info,
  Layers,
  RotateCcw,
  StopCircle,
} from "lucide-react";
import { Fragment, useState } from "react";
import { Link } from "react-router-dom";
import { LuxIconButton, LuxSelect } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminLibrary } from "../../../lib/api/types";
import { formatAdminDate } from "../date";
import {
  ERROR_LABELS,
  formatJobDuration,
  formatJobError,
  formatJobStatus,
  formatJobType,
  formatProcessedMediaCount,
  formatScanJobError,
  isActiveJob,
  isActiveStatus,
  isErrorCode,
  isFullLibraryScan,
  isPostprocessingJob,
  metadataItemIssueText,
  type OperationsJob,
} from "./formatters";

export function RunsSection({
  jobs,
  libraryNames,
  libraryKinds,
  status,
  onStatusChange,
  onCancel,
  onRetry,
  busy,
}: {
  jobs: OperationsJob[];
  libraryNames: ReadonlyMap<string, string>;
  libraryKinds: ReadonlyMap<string, AdminLibrary["kind"]>;
  status: string;
  onStatusChange: (status: string) => void;
  onCancel: (job: OperationsJob) => void;
  onRetry: (job: OperationsJob) => void;
  busy: boolean;
}) {
  return (
    <section className="lux-admin-panel lux-operations-section" aria-labelledby="runs-title">
      <div className="lux-operations-section-heading">
        <div>
          <span className="lux-eyebrow">执行历史</span>
          <h2 id="runs-title">运行记录</h2>
          <p>查看后台任务进度；有问题、失败或取消的任务可以从这里重试。</p>
        </div>
        <LuxSelect
          className="lux-admin-filter-select"
          value={status}
          options={[
            { value: "", label: "全部状态" },
            { value: "PENDING", label: "等待中" },
            { value: "RUNNING", label: "运行中" },
            { value: "COMPLETED_WITH_ISSUES", label: "已完成，有问题" },
            { value: "DEFERRED", label: "已延后" },
            { value: "FAILED", label: "失败" },
            { value: "COMPLETED", label: "已完成" },
            { value: "CANCELLED", label: "已取消" },
          ]}
          onChange={onStatusChange}
          aria-label="运行记录状态"
        />
      </div>
      <div className="lux-operations-runs-note">
        <Info size={14} aria-hidden="true" />
        <span>整库元数据操作会调用所属媒体库的注册刮削任务，低匹配项可从对应媒体库的“待确认”筛选处理。</span>
      </div>
      <div className="lux-admin-job-list">
        {jobs.length === 0 ? (
          <div className="lux-operations-empty" role="status">
            <span className="lux-operations-empty-icon"><Inbox size={22} /></span>
            <div>
              <strong>暂无运行记录</strong>
              <p>手动或计划任务开始执行后，状态会显示在这里。</p>
            </div>
          </div>
        ) : (
          <div className="lux-runs-table-wrap" role="region" aria-labelledby="runs-title" tabIndex={0}>
            <table className="lux-runs-table">
              <thead>
                <tr>
                  <th scope="col">任务</th>
                  <th scope="col">状态</th>
                  <th scope="col">进度 / 规模</th>
                  <th scope="col">耗时 · 完成时间</th>
                  <th scope="col"><span className="lux-visually-hidden">操作</span></th>
                </tr>
              </thead>
              <tbody>
                {jobs.map((job) => (
                  <JobRow
                    key={`${job.kind}-${job.id}`}
                    job={job}
                    libraryNames={libraryNames}
                    libraryKinds={libraryKinds}
                    onCancel={() => onCancel(job)}
                    onRetry={() => onRetry(job)}
                    busy={busy}
                  />
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </section>
  );
}

function JobRow({
  job,
  libraryNames,
  libraryKinds,
  onCancel,
  onRetry,
  busy,
}: {
  job: OperationsJob;
  libraryNames: ReadonlyMap<string, string>;
  libraryKinds: ReadonlyMap<string, AdminLibrary["kind"]>;
  onCancel: () => void;
  onRetry: () => void;
  busy: boolean;
}) {
  const [detailsOpen, setDetailsOpen] = useState(false);
  const active = isActiveJob(job);
  const postprocessing = isPostprocessingJob(job);
  const postprocessingIssues = job.kind === "scan" && Boolean(job.hasPostprocessingIssues) && !postprocessing;
  const cancellable = isActiveStatus(job.status);
  const cancelling = cancellable && job.kind !== "cover" && Boolean(job.cancelRequested);
  const discovering = active && job.kind === "scan" && job.discoveryCompleted === false;
  const fullLibraryScan = isFullLibraryScan(job);
  const progress = fullLibraryScan || discovering
    ? null
    : job.totalCount && job.totalCount > 0
      ? Math.min(100, Math.round(((job.processedCount ?? 0) / job.totalCount) * 100))
      : null;
  const jobContext = job.kind === "strm"
    ? "STRM 媒体信息任务"
    : job.kind === "chapter"
      ? "片头片尾检测任务"
      : job.kind === "danmaku"
        ? "弹幕匹配任务"
        : job.kind === "cover"
          ? "媒体库封面任务"
          : job.kind === "metadata" ? "元数据任务" : "扫描任务";
  const retryable = job.kind === "scan"
    ? job.canRetry ?? (job.status === "FAILED" || job.status === "CANCELLED")
    : job.kind !== "cover" && (job.status === "FAILED" || job.status === "CANCELLED" || job.status === "COMPLETED_WITH_ISSUES" || job.status === "DEFERRED");
  const needsScanErrorCode = job.kind === "scan" && job.status === "FAILED";
  const scanErrorEvents = useQuery({
    queryKey: queryKeys.adminJobEvents(job.id, "ERROR"),
    queryFn: () => api.adminJobEvents(job.id),
    enabled: needsScanErrorCode && !isErrorCode(job.error),
    retry: false,
    staleTime: 5 * 60 * 1000,
  });
  const scanErrorCode = needsScanErrorCode
    ? scanErrorEvents.data?.events?.[0]?.eventCode || (isErrorCode(job.error) ? job.error : null)
    : null;
  const scanIssueEvents = useQuery({
    queryKey: queryKeys.adminJobEvents(job.id, "postprocessing"),
    queryFn: async () => {
      const results = await Promise.allSettled([
        api.adminJobEvents(job.id, "ERROR", { pageSize: 20 }),
        api.adminJobEvents(job.id, "WARN", { pageSize: 20 }),
      ]);
      return {
        events: results.flatMap((result) => result.status === "fulfilled" ? result.value.events ?? [] : []),
        unavailable: results.some((result) => result.status === "rejected"),
      };
    },
    enabled: postprocessingIssues && detailsOpen,
    retry: false,
    staleTime: 0,
  });
  const scanIssueCodes = [...new Set((scanIssueEvents.data?.events ?? [])
    .filter((event) => event.level === "WARN" || event.level === "ERROR")
    .map((event) => event.eventCode).filter(isErrorCode).filter((code) => code !== "POSTPROCESSING_FAILED"))];
  const error = postprocessingIssues
    ? ERROR_LABELS.POSTPROCESSING_FAILED
    : needsScanErrorCode
    ? scanErrorCode
      ? formatScanJobError(scanErrorCode)
      : scanErrorEvents.isPending
        ? "扫描任务失败（正在读取错误码）"
        : scanErrorEvents.isError
          ? "扫描任务失败（错误码读取失败）"
          : "扫描任务失败（未记录错误码）"
    : formatJobError(
        job.error,
        job.kind === "scan" ? "扫描任务失败，具体原因请查看任务错误事件。" : undefined,
      );
  const libraryLabel = job.libraryId ? libraryNames.get(job.libraryId) ?? job.libraryId : "";
  const countLabel = fullLibraryScan
    ? formatProcessedMediaCount(job.processedMediaCount, job.libraryId ? libraryKinds.get(job.libraryId) : undefined)
    : `${job.processedCount ?? 0}${job.totalCount && !discovering ? ` / ${job.totalCount}` : ""}`;
  const pendingCount = job.kind === "metadata" ? job.pendingCount ?? 0 : 0;
  const pendingHref = job.libraryId ? `/libraries/${encodeURIComponent(job.libraryId)}?metadataStatus=pending` : undefined;
  const currentItem = job.kind === "scan" ? job.currentItem : null;
  const details = useQuery({
    queryKey: queryKeys.adminMetadataJobDetails(job.id),
    queryFn: () => api.adminMetadataReidentifyJob(job.id),
    enabled: detailsOpen && job.kind === "metadata",
  });
  const issueItems = details.data?.job.items?.filter((item) => Boolean(item.error)) ?? [];
  const jobLabel = formatJobType(job.jobType);
  const duration = formatJobDuration(job);
  const isWarningTone = postprocessingIssues || job.status === "COMPLETED_WITH_ISSUES" || job.status === "DEFERRED";
  const isFailedTone = job.status === "FAILED";
  const isCompletedTone = job.status === "COMPLETED" && !postprocessing && !postprocessingIssues;
  const iconToneClass = active
    ? " is-active"
    : isWarningTone
      ? " is-warn"
      : isFailedTone
        ? " is-failed"
        : isCompletedTone
          ? " is-completed"
          : "";
  const statusClass = postprocessing
    ? "status-postprocessing"
    : postprocessingIssues
      ? "status-completed-with-issues"
      : `status-${job.status.toLowerCase().replaceAll("_", "-")}`;
  const statusText = postprocessing ? "后处理进行中" : postprocessingIssues ? "已完成，有问题" : formatJobStatus(job.status);
  const contextText = cancelling
    ? "正在停止…"
    : postprocessing
      ? "索引已完成，后处理进行中"
      : postprocessingIssues
        ? "索引已完成，后处理未完成"
        : discovering
          ? "正在发现目录"
          : jobContext;
  const showProgress = active && (fullLibraryScan || postprocessing || progress !== null || discovering);
  const indeterminate = fullLibraryScan || postprocessing || (discovering && progress === null);
  const hasDetailsButton = postprocessingIssues || job.kind === "metadata" || Boolean(error) || needsScanErrorCode;
  const detailsAriaLabel = postprocessingIssues
    ? `${detailsOpen ? "收起" : "查看"}扫描后处理原因`
    : `${detailsOpen ? "收起" : "查看"}${jobLabel}问题详情`;
  const detailsText = detailsOpen ? (postprocessingIssues ? "收起原因" : "收起") : (postprocessingIssues ? "查看原因" : "详情");

  return (
    <Fragment>
      <tr className={`lux-admin-job-row${detailsOpen ? " is-expanded" : ""}`}>
        <td className="lux-runs-col-task">
          <div className="lux-runs-task-cell">
            <div className={`lux-job-icon${iconToneClass}`}>
              {isWarningTone || isFailedTone ? (
                <AlertTriangle size={16} />
              ) : isCompletedTone ? (
                <CheckCircle2 size={16} />
              ) : (
                <FileClock size={16} />
              )}
            </div>
            <div className="lux-runs-task-copy">
              <div className="lux-admin-job-heading">
                <strong>{jobLabel}</strong>
                {pendingCount > 0 ? (
                  pendingHref ? (
                    <Link className="lux-admin-job-attention" to={pendingHref}>低匹配 {pendingCount} 项 · 去处理</Link>
                  ) : (
                    <span className="lux-admin-job-attention">低匹配 {pendingCount} 项</span>
                  )
                ) : null}
              </div>
              <div className="lux-admin-job-meta">
                <span className="lux-admin-job-context">{contextText}</span>
                {libraryLabel ? (
                  <>
                    <span className="lux-admin-job-meta-sep" aria-hidden="true"> · </span>
                    <span className="lux-admin-job-library">
                      <Database size={11} aria-hidden="true" />
                      媒体库：{libraryLabel}
                    </span>
                  </>
                ) : null}
              </div>
              {currentItem ? (
                <div className="lux-admin-job-current-item" title={currentItem}>
                  <span>当前：</span>
                  <code>{currentItem}</code>
                </div>
              ) : null}
            </div>
          </div>
        </td>
        <td className="lux-runs-col-status">
          <span className={`lux-job-status ${statusClass}`}>{statusText}</span>
        </td>
        <td className="lux-runs-col-progress">
          {showProgress ? (
            <div className="lux-runs-progress-cell">
              <div className="lux-admin-job-progress-wrap">
                <div
                  className={`lux-job-progress${indeterminate ? " is-indeterminate" : ""}`}
                  role="progressbar"
                  aria-label={`${jobLabel}进度`}
                  aria-valuemin={0}
                  aria-valuemax={100}
                  aria-valuenow={indeterminate || progress === null ? undefined : progress}
                >
                  <span style={indeterminate || progress === null ? undefined : { width: `${progress}%` }} />
                </div>
                {!indeterminate && progress !== null ? <span className="lux-admin-job-progress-pct">{progress}%</span> : null}
              </div>
              <span className="lux-admin-job-count">
                <Layers size={11} aria-hidden="true" />
                {countLabel}
              </span>
            </div>
          ) : (
            <span className="lux-admin-job-count">
              <Layers size={12} aria-hidden="true" />
              {countLabel}
            </span>
          )}
        </td>
        <td className="lux-runs-col-time">
          <div className="lux-runs-time-cell">
            {duration ? <span className="lux-admin-job-duration">{duration}</span> : null}
            <time className="lux-admin-job-finished-at">
              <Clock size={11} aria-hidden="true" />
              完成时间：{active || job.finishedAt == null ? "未完成" : formatAdminDate(job.finishedAt)}
            </time>
          </div>
        </td>
        <td className="lux-runs-col-actions">
          <div className="lux-admin-job-actions">
            {hasDetailsButton ? (
              <button
                className="lux-admin-job-details-toggle"
                type="button"
                aria-expanded={detailsOpen}
                aria-label={detailsAriaLabel}
                onClick={() => setDetailsOpen((open) => !open)}
              >
                {detailsText}
                <ChevronDown size={14} />
              </button>
            ) : null}
            {cancellable && job.kind !== "cover" ? (
              <LuxIconButton
                className="lux-icon-button-small"
                type="button"
                aria-label={cancelling ? "正在取消任务" : "取消任务"}
                onClick={onCancel}
                disabled={busy || cancelling}
              >
                <StopCircle size={15} />
              </LuxIconButton>
            ) : null}
            {retryable ? (
              <LuxIconButton
                className="lux-icon-button-small"
                type="button"
                aria-label="重试任务"
                onClick={() => {
                  setDetailsOpen(false);
                  onRetry();
                }}
                disabled={busy}
              >
                <RotateCcw size={15} />
              </LuxIconButton>
            ) : null}
          </div>
        </td>
      </tr>
      {detailsOpen && hasDetailsButton ? (
        <tr className="lux-admin-job-detail-row">
          <td colSpan={5}>
            <div className="lux-runs-detail-panel">
              {error ? (
                <div className="lux-admin-job-error" role="alert">
                  <strong>失败原因</strong>
                  <span>{error}</span>
                </div>
              ) : null}
              {postprocessingIssues ? (
                <div className="lux-admin-job-details">
                  {scanIssueEvents.isPending ? (
                    <p role="status">正在读取原因记录…</p>
                  ) : (
                    <>
                      {scanIssueEvents.data?.unavailable ? (
                        <p>原因记录读取失败。</p>
                      ) : !scanIssueCodes.length ? (
                        <p>未找到详细原因记录。</p>
                      ) : null}
                      {scanIssueCodes.length ? (
                        <ul>
                          {scanIssueCodes.map((code) => (
                            <li key={code}>
                              <code>{code}</code>
                              <span>{formatJobError(code)}</span>
                            </li>
                          ))}
                        </ul>
                      ) : null}
                      <p>未完成目标已保留，日志缺失不影响重试。</p>
                    </>
                  )}
                </div>
              ) : null}
              {job.kind === "metadata" ? (
                <div className="lux-admin-job-details">
                  {details.isPending ? <p role="status">正在读取失败详情…</p> : null}
                  {details.error ? <p role="alert">详情读取失败，请稍后重试。</p> : null}
                  {details.data ? (
                    <>
                      <strong>问题条目 {issueItems.length} 个</strong>
                      {issueItems.length ? (
                        <ul>
                          {issueItems.map((item) => (
                            <li key={item.itemId}>
                              <code>{item.itemId}</code>
                              <span>{metadataItemIssueText(item.error, item.candidateCount)}</span>
                            </li>
                          ))}
                        </ul>
                      ) : (
                        <p>没有记录逐条问题。</p>
                      )}
                    </>
                  ) : null}
                </div>
              ) : null}
            </div>
          </td>
        </tr>
      ) : null}
    </Fragment>
  );
}
