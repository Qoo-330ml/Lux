import { useMutation, useQueryClient } from "@tanstack/react-query";
import { ClipboardList, Pencil, Play, Trash2 } from "lucide-react";
import { LuxButton, LuxIconButton, LuxSwitch, useLuxConfirm } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminLibrary, AdminScheduledTaskPlan } from "../../../lib/api/types";
import { describeCronSchedule } from "./cron-schedule";

export type RunFeedback = {
  planName: string;
  queuedCount: number;
  skippedLibraryNames: string[];
  isGlobal: boolean;
};

export function ScheduledTaskPlanRow({
  plan,
  libraries,
  onEdit,
  onSaved,
  onDeleted,
  onRunSuccess,
}: {
  plan: AdminScheduledTaskPlan;
  libraries: AdminLibrary[];
  onEdit: () => void;
  onSaved: () => void;
  onDeleted: () => void;
  onRunSuccess: (feedback: RunFeedback) => void;
}) {
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const globalPlan = plan.scopeType === "GLOBAL";
  const name = plan.name || plan.taskName || plan.taskType;
  const configured = Boolean(plan.schedule);
  const knownLibraries = (plan.libraries ?? []).length || plan.libraryCount || 0;
  const hasLibraries = globalPlan || knownLibraries > 0;
  const stateLabel = !hasLibraries
    ? "未分配媒体库"
    : plan.isEnabled && configured
      ? "已启用"
      : configured
        ? "已停用"
        : "未配置计划";
  const canDelete = !globalPlan && plan.isDefault !== true;
  const cronInfo = describeCronSchedule(plan.schedule);

  const toggleEnabled = useMutation({
    mutationFn: (nextEnabled: boolean) => api.updateAdminScheduledTaskPlan(plan.id, { isEnabled: nextEnabled }),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      onSaved();
    },
  });

  const runNow = useMutation({
    mutationFn: async () => globalPlan
      ? {
          kind: "global" as const,
          result: await api.runAdminScheduledTask({ ownerType: "GLOBAL", ownerId: "global", taskType: plan.taskType }),
        }
      : {
          kind: "plan" as const,
          result: await api.runAdminScheduledTaskPlan(plan.id),
        },
    onSuccess: (payload) => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminMetadataJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminStrmProbeJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminChapterDetectionJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminDanmakuMatchJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminLibraryCoverJobsRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
      if (payload.kind === "plan") {
        const libNameById = new Map([
          ...libraries.map((lib) => [lib.id, lib.name] as const),
          ...(plan.libraries ?? []).map((lib) => [lib.id, lib.name] as const),
        ]);
        onRunSuccess({
          planName: name,
          queuedCount: payload.result.runs?.length ?? knownLibraries,
          skippedLibraryNames: (payload.result.skippedLibraryIds ?? []).map((id) => libNameById.get(id) ?? id),
          isGlobal: false,
        });
      } else {
        onRunSuccess({
          planName: name,
          queuedCount: 1,
          skippedLibraryNames: [],
          isGlobal: true,
        });
      }
      onSaved();
    },
  });

  const deletePlan = useMutation({
    mutationFn: () => api.deleteAdminScheduledTaskPlan(plan.id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTasksRoot });
      onDeleted();
    },
  });

  const handleDelete = async () => {
    const prompt = knownLibraries === 0
      ? `“${name}”当前未关联任何媒体库，确定删除此空计划吗？`
      : `删除“${name}”后，${knownLibraries} 个媒体库将回到默认计划，并恢复默认 Cron 和启停状态。确定删除吗？`;
    if (!(await confirm(prompt))) {
      return;
    }
    deletePlan.mutate();
  };

  return (
    <article className="lux-registered-task-row lux-registered-plan-row">
      <div className="lux-registered-task-icon"><ClipboardList size={18} /></div>
      <div className="lux-registered-task-copy">
        <div className="lux-registered-task-heading">
          <strong>{name}</strong>
          <span className={`lux-registered-task-status ${hasLibraries && plan.isEnabled && configured ? "is-enabled" : hasLibraries && configured ? "is-disabled" : "is-unconfigured"}`}>
            {stateLabel}
          </span>
        </div>
        <div className="lux-registered-task-meta">
          <span>{globalPlan ? "全局插件计划" : `${knownLibraries} 个媒体库`}</span>
          <span>{plan.isDefault ? "默认计划" : "自定义计划"}</span>
          {plan.sourceType === "PLUGIN"
            ? <span>插件注册{plan.pluginId ? ` · ${plan.pluginId}` : ""}</span>
            : <span>系统注册</span>}
        </div>
        {globalPlan ? null : (
          <div className="lux-registered-plan-libraries">
            {(plan.libraries ?? []).map((library) => <span key={library.id}>{library.name}</span>)}
          </div>
        )}
        <div className="lux-workbench-cron-readout">
          <strong>{cronInfo.human}</strong>
          <small>{cronInfo.sub}</small>
        </div>
      </div>

      <div className="lux-registered-task-actions">
        {globalPlan ? null : (
          <LuxSwitch
            className="lux-admin-toggle lux-workbench-row-switch"
            aria-label={`启停${name}`}
            checked={plan.isEnabled}
            disabled={!hasLibraries || !configured || toggleEnabled.isPending || deletePlan.isPending}
            title={!hasLibraries ? "未分配媒体库，请先分配媒体库" : configured ? "快速启用或停用此计划" : "请先配置 Cron 执行计划"}
            onChange={(event) => toggleEnabled.mutate(event.target.checked)}
          />
        )}
        <LuxButton
          tone="secondary"
          size="compact"
          className="lux-registered-task-run"
          type="button"
          aria-label={`立即执行${name}`}
          onClick={() => runNow.mutate()}
          disabled={!hasLibraries || runNow.isPending || deletePlan.isPending}
          title={!hasLibraries ? "未分配媒体库，无法执行" : undefined}
        >
          <Play size={14} />
          {runNow.isPending ? "执行中…" : "立即执行"}
        </LuxButton>
        <LuxIconButton
          className="lux-icon-button-small lux-registered-task-edit"
          type="button"
          aria-label={`编辑${name}`}
          onClick={onEdit}
          disabled={deletePlan.isPending}
        >
          <Pencil size={15} />
        </LuxIconButton>
        {canDelete ? (
          <LuxIconButton
            danger
            className="lux-icon-button-small"
            type="button"
            aria-label={`删除${name}`}
            onClick={handleDelete}
            disabled={deletePlan.isPending}
            title="删除执行计划"
          >
            <Trash2 size={15} />
          </LuxIconButton>
        ) : null}
      </div>

      {toggleEnabled.error ? <p className="lux-error-copy lux-registered-task-error" role="alert">{toggleEnabled.error.message}</p> : null}
      {runNow.error ? <p className="lux-error-copy lux-registered-task-error" role="alert">{runNow.error.message}</p> : null}
      {deletePlan.error ? <p className="lux-error-copy lux-registered-task-error" role="alert">{deletePlan.error.message}</p> : null}
    </article>
  );
}
