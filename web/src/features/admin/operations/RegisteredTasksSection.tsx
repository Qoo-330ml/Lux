import { useMutation, useQueryClient } from "@tanstack/react-query";
import { ClipboardList, Inbox, Pencil, Play, Save, X } from "lucide-react";
import { useState, type FormEvent } from "react";
import { LuxButton, LuxIconButton, LuxSwitch, LuxTextField } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminScheduledTask } from "../../../lib/api/types";
import {
  isExternallyScheduledTask,
  isRunnableTask,
  isSchedulableTask,
  taskLabel,
} from "./formatters";

export function RegisteredTasksSection({
  tasks,
  page,
  pageSize,
  total,
  onPageChange,
  onRefresh,
}: {
  tasks: AdminScheduledTask[];
  page: number;
  pageSize: number;
  total: number;
  onPageChange: (page: number) => void;
  onRefresh: () => void;
}) {
  return (
    <section className="lux-admin-panel lux-operations-section" aria-labelledby="registered-tasks-title">
      <div className="lux-operations-section-heading"><div><span className="lux-eyebrow">任务注册</span><h2 id="registered-tasks-title">已注册任务</h2><p>每个注册任务都可以立即执行，也可以配置 Cron 定时计划。实时增量扫描仍由文件系统监听触发。</p></div><span className="lux-operations-source-note">注册项自动持久化</span></div>
      {tasks.length === 0 ? <RegisteredTasksEmpty /> : <div className="lux-registered-task-list">{tasks.map((task) => <RegisteredTaskRow key={task.id ?? `${task.ownerType}:${task.ownerId}:${task.taskType}`} task={task} onSaved={onRefresh} />)}</div>}
      {tasks.length > 0 && total > pageSize ? <Pagination page={page} pageSize={pageSize} total={total} onPageChange={onPageChange} /> : null}
    </section>
  );
}

export function Pagination({
  page,
  pageSize,
  total,
  onPageChange,
}: {
  page: number;
  pageSize: number;
  total: number;
  onPageChange: (page: number) => void;
}) {
  const totalPages = Math.max(1, Math.ceil(total / pageSize));
  return <div className="lux-admin-pagination"><span>第 {page} / {totalPages} 页，共 {total} 项</span><div><LuxButton tone="secondary" type="button" onClick={() => onPageChange(Math.max(1, page - 1))} disabled={page === 1}>上一页</LuxButton><LuxButton tone="secondary" type="button" onClick={() => onPageChange(Math.min(totalPages, page + 1))} disabled={page === totalPages}>下一页</LuxButton></div></div>;
}

function RegisteredTasksEmpty() {
  return <div className="lux-operations-empty" role="status"><span className="lux-operations-empty-icon"><Inbox size={22} /></span><div><strong>还没有注册任务</strong><p>当系统功能或插件注册后台工作时，任务会自动出现在这里。</p></div></div>;
}

async function runRegisteredTask(task: AdminScheduledTask) {
  await api.runAdminScheduledTask({
    ownerType: task.ownerType === "GLOBAL" ? "GLOBAL" : "LIBRARY",
    ownerId: task.ownerType === "GLOBAL" ? "global" : task.ownerId,
    taskType: task.taskType,
  });
}

function RegisteredTaskRow({ task, onSaved }: { task: AdminScheduledTask; onSaved: () => void }) {
  const queryClient = useQueryClient();
  const [editing, setEditing] = useState(false);
  const [schedule, setSchedule] = useState(task.schedule ?? "");
  const [enabled, setEnabled] = useState(task.isEnabled);
  const pluginSchedule = isExternallyScheduledTask(task);
  const update = useMutation({
    mutationFn: () => api.updateAdminScheduledTask({
      ownerType: task.ownerType === "GLOBAL" ? "GLOBAL" : "LIBRARY",
      ownerId: task.ownerType === "GLOBAL" ? "global" : task.ownerId,
      taskType: task.taskType,
      schedule: schedule.trim() || null,
      isEnabled: pluginSchedule ? undefined : enabled && Boolean(schedule.trim()),
    }),
    onSuccess: () => {
      setEditing(false);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTasksRoot });
      onSaved();
    },
  });
  const runNow = useMutation({
    mutationFn: () => runRegisteredTask(task),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminMetadataJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminStrmProbeJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminChapterDetectionJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminDanmakuMatchJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraryCoverJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLogs });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraries });
      onSaved();
    },
  });
  const name = task.name || taskLabel(task.taskType);
  const taskDomId = task.id ?? `${task.ownerType}:${task.ownerId}:${task.taskType}`;
  const configured = Boolean(task.schedule);
  const stateLabel = task.isEnabled && configured ? "已启用" : configured ? "已停用" : "未配置计划";
  const canRunNow = isRunnableTask(task);
  const canEdit = isSchedulableTask(task);

  const beginEditing = () => {
    update.reset();
    runNow.reset();
    setSchedule(task.schedule ?? "");
    setEnabled(task.isEnabled);
    setEditing(true);
  };
  const cancelEditing = () => {
    update.reset();
    setEditing(false);
  };
  const submit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    runNow.reset();
    update.mutate();
  };
  const triggerRunNow = () => {
    update.reset();
    runNow.mutate();
  };

  return (
    <article className={`lux-registered-task-row${editing ? " is-editing" : ""}`}>
      <div className="lux-registered-task-icon"><ClipboardList size={18} /></div>
      <div className="lux-registered-task-copy">
        <div className="lux-registered-task-heading"><strong>{name}</strong><span className={`lux-registered-task-status ${task.isEnabled && configured ? "is-enabled" : configured ? "is-disabled" : "is-unconfigured"}`}>{stateLabel}</span></div>
        <p>{task.description || "由后台注册的任务。"}</p>
        <div className="lux-registered-task-meta"><span>{task.ownerName || (task.ownerType === "GLOBAL" ? "全局" : "指定媒体库")}</span><span>{task.sourceType === "PLUGIN" ? `插件注册${task.pluginId ? ` · ${task.pluginId}` : ""}` : "系统注册"}</span><code>{task.taskType}</code></div>
        {editing ? <form className="lux-registered-task-editor" onSubmit={submit}><label htmlFor={`schedule-${taskDomId}`}>Cron 执行计划<LuxTextField id={`schedule-${taskDomId}`} value={schedule} onChange={(event) => { if (update.error) update.reset(); setSchedule(event.target.value); }} placeholder="例如 0 3 * * *" maxLength={128} required={pluginSchedule} /></label>{pluginSchedule ? null : <LuxSwitch className="lux-admin-toggle" id={`enabled-${taskDomId}`} checked={enabled} onChange={(event) => { if (update.error) update.reset(); setEnabled(event.target.checked); }} label="启用此任务" />}<div className="lux-registered-task-editor-actions"><LuxButton tone="secondary" type="submit" disabled={update.isPending}><Save size={15} />{update.isPending ? "保存中…" : "保存"}</LuxButton><LuxIconButton className="lux-icon-button-small" type="button" aria-label="取消编辑任务" onClick={cancelEditing}><X size={16} /></LuxIconButton></div><small className="lux-registered-task-editor-help">标准五段式：分 时 日 月 周，按 UTC 执行</small>{update.error ? <p className="lux-error-copy" role="alert">{update.error.message}</p> : null}</form> : <span className="lux-registered-task-schedule">{task.schedule || "尚未配置执行计划"}</span>}
      </div>
      {!editing ? <div className="lux-registered-task-actions">
        {canRunNow ? <LuxButton tone="secondary" size="compact" className="lux-registered-task-run" type="button" aria-label={`立即执行${name}`} onClick={triggerRunNow} disabled={runNow.isPending}><Play size={14} />{runNow.isPending ? "执行中…" : "立即执行"}</LuxButton> : null}
        {canEdit ? <LuxIconButton className="lux-icon-button-small lux-registered-task-edit" type="button" aria-label={`编辑${name}`} onClick={beginEditing}><Pencil size={15} /></LuxIconButton> : null}
      </div> : null}
      {runNow.error ? <p className="lux-error-copy lux-registered-task-error" role="alert">{runNow.error.message}</p> : null}
    </article>
  );
}
