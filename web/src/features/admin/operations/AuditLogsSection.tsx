import { CalendarDays, Download, FileClock, Inbox, X } from "lucide-react";
import { useState } from "react";
import { LuxButton, LuxIconButton, LuxSelect, LuxTextField } from "../../../components/ui";
import type { AdminAuditEvent } from "../../../lib/api/types";
import { formatAdminDate } from "../date";
import {
  auditLevel,
  formatAuditEvent,
  formatAuditMetadata,
  formatTargetType,
  shortenLogTarget,
} from "./formatters";

export function LogsSection({
  logs,
  libraryNames,
  level,
  search,
  onLevelChange,
  onSearchChange,
  exportFrom,
  exportTo,
  onExportFromChange,
  onExportToChange,
  onExport,
  exporting,
  exportError,
  exportSuccess,
}: {
  logs: AdminAuditEvent[];
  libraryNames: ReadonlyMap<string, string>;
  level: string;
  search: string;
  onLevelChange: (level: string) => void;
  onSearchChange: (search: string) => void;
  exportFrom: string;
  exportTo: string;
  onExportFromChange: (value: string) => void;
  onExportToChange: (value: string) => void;
  onExport: () => void;
  exporting: boolean;
  exportError: string;
  exportSuccess: boolean;
}) {
  return <section className="lux-admin-panel lux-operations-section" aria-labelledby="logs-title">
    <div className="lux-operations-section-heading"><div><span className="lux-eyebrow">审计记录与诊断文件</span><h2 id="logs-title">系统日志</h2><p>管理员操作以脱敏事件形式记录；诊断文件按 UTC 日期保存，可直接下载分析。</p></div><FileClock size={20} className="lux-admin-panel-icon" /></div>
    <div className="lux-log-export-panel">
      <div className="lux-log-export-copy"><CalendarDays size={18} /><div><strong>导出运行日志</strong><span>单日下载原始 .log 文件，跨日自动打包 ZIP，最多选择 31 天。</span></div></div>
      <div className="lux-log-export-controls">
        <label>起始日期<LuxTextField aria-label="日志起始日期" type="date" value={exportFrom} onChange={(event) => onExportFromChange(event.target.value)} /></label>
        <label>结束日期<LuxTextField aria-label="日志结束日期" type="date" value={exportTo} onChange={(event) => onExportToChange(event.target.value)} /></label>
        <LuxButton tone="secondary" type="button" aria-label={exportFrom === exportTo ? "导出日志文件" : "导出日志 ZIP"} onClick={onExport} disabled={exporting}><Download size={15} />{exporting ? "准备中…" : exportFrom === exportTo ? "导出日志文件" : "导出日志 ZIP"}</LuxButton>
      </div>
      {exportError ? <p className="lux-error-copy" role="alert">{exportError}</p> : null}
      {exportSuccess ? <p className="lux-log-export-success" role="status">日志已导出。</p> : null}
    </div>
    <div className="lux-operations-log-toolbar"><LuxTextField aria-label="搜索系统日志" type="search" value={search} onChange={(event) => onSearchChange(event.target.value)} placeholder="搜索事件、操作者或对象" /><LuxSelect value={level} options={[{ value: "", label: "全部级别" }, { value: "INFO", label: "信息" }, { value: "WARN", label: "警告" }, { value: "ERROR", label: "错误" }]} onChange={onLevelChange} aria-label="日志级别" /></div>
    <AuditLogsList logs={logs} libraryNames={libraryNames} />
  </section>;
}

export function AuditLogsList({
  logs,
  libraryNames,
}: {
  logs: AdminAuditEvent[];
  libraryNames: ReadonlyMap<string, string>;
}) {
  return <div className="lux-admin-log-list">{logs.length === 0 ? <div className="lux-operations-empty" role="status"><span className="lux-operations-empty-icon"><Inbox size={22} /></span><div><strong>暂无审计日志</strong><p>系统产生管理员操作或播放记录后，会在这里保留脱敏审计事件。</p></div></div> : logs.map((log) => <LogRow key={log.id} log={log} libraryNames={libraryNames} />)}</div>;
}

function LogRow({ log, libraryNames }: { log: AdminAuditEvent; libraryNames: ReadonlyMap<string, string> }) {
  const [open, setOpen] = useState(false);
  const level = auditLevel(log);
  const metadataRows = formatAuditMetadata(log.metadata ?? {}, libraryNames);
  const targetName = log.targetType === "library" && log.targetId ? libraryNames.get(log.targetId) ?? log.targetId : log.targetId;
  const deviceName = typeof log.metadata?.deviceName === "string" ? log.metadata.deviceName : "";
  const itemTitle = typeof log.metadata?.itemTitle === "string" ? log.metadata.itemTitle : "";
  const displayTarget = itemTitle || (targetName === log.targetId ? shortenLogTarget(targetName ?? "") : targetName);
  return <article className={`lux-operations-log-row is-${level.toLowerCase()}`}><span className="lux-operations-log-level">{level}</span><div className="lux-operations-log-copy"><strong>{formatAuditEvent(log.eventType)}</strong><p>{log.actorUsername || "系统"}{log.targetType ? ` · ${formatTargetType(log.targetType)}` : ""}{displayTarget ? ` · ${displayTarget}` : ""}{deviceName ? ` · 设备 ${deviceName}` : ""}</p>{open && metadataRows.length > 0 ? <ul className="lux-operations-log-details">{metadataRows.map((row) => <li key={row.key}><span>{row.label}</span><strong>{row.value}</strong></li>)}</ul> : null}</div><time>{formatAdminDate(log.createdAt)}</time>{metadataRows.length > 0 ? <LuxIconButton className="lux-icon-button-small" type="button" aria-expanded={open} aria-label={open ? "收起日志详情" : "展开日志详情"} onClick={() => setOpen((current) => !current)}>{open ? <X size={15} /> : <FileClock size={15} />}</LuxIconButton> : null}</article>;
}
