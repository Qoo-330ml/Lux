import { useMutation, useQueryClient } from "@tanstack/react-query";
import { ArrowRight, CheckCircle2, ClipboardList, Plus, Trash2, X } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { LuxButton, LuxIconButton, LuxSelect, LuxTextField } from "../../components/ui";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminLibrary, AdminScheduledTaskPlan } from "../../lib/api/types";
import {
  describeCronSchedule,
  SCHEDULE_TASK_TYPE_OPTIONS,
  taskGroupLabel,
} from "./plans/cron-schedule";
import { PlanEditorDialog, type PlanDialogState as DialogState } from "./plans/PlanEditorDialog";
import { ScheduledTaskPlanRow, type RunFeedback } from "./plans/ScheduledTaskPlanRow";

export { describeCronSchedule, SCHEDULE_TASK_TYPE_OPTIONS } from "./plans/cron-schedule";

type TaskGroupSummary = {
  taskType: string;
  label: string;
  description: string;
  sourceType?: string;
  pluginId?: string | null;
  scopeType: "GLOBAL" | "LIBRARY";
  visiblePlans: AdminScheduledTaskPlan[];
  allTaskPlans: AdminScheduledTaskPlan[];
  supportedLibraries: Array<{ id: string; name: string }>;
};

export function RegisteredPlansWorkbench({
  plans,
  allPlans,
  baselinePlans,
  libraries,
  page,
  pageSize,
  total,
  search,
  onSearchChange,
  onPageChange,
  onRefresh,
  onOpenRunsTab,
  taskLabel,
  pagination,
}: {
  plans: AdminScheduledTaskPlan[];
  allPlans: AdminScheduledTaskPlan[];
  baselinePlans: AdminScheduledTaskPlan[];
  libraries: AdminLibrary[];
  page: number;
  pageSize: number;
  total: number;
  search: string;
  onSearchChange: (value: string) => void;
  onPageChange: (page: number) => void;
  onRefresh: () => void;
  onOpenRunsTab: () => void;
  taskLabel: (taskType: string) => string;
  pagination: React.ReactNode;
}) {
  const [selectedTaskType, setSelectedTaskType] = useState<string>("");
  const [dialogState, setDialogState] = useState<DialogState | null>(null);
  const [runFeedback, setRunFeedback] = useState<RunFeedback | null>(null);
  const [emptiedPlanNotice, setEmptiedPlanNotice] = useState<{ id: string; name: string } | null>(null);
  const [assignError, setAssignError] = useState<string>("");

  const mergedPlans = useMemo(() => {
    const byId = new Map<string, AdminScheduledTaskPlan>();
    for (const plan of baselinePlans) byId.set(plan.id, plan);
    for (const plan of allPlans) byId.set(plan.id, plan);
    for (const plan of plans) byId.set(plan.id, plan);
    return [...byId.values()];
  }, [allPlans, baselinePlans, plans]);

  const taskGroups = useMemo<TaskGroupSummary[]>(() => {
    const libraryNameMap = new Map(libraries.map((lib) => [lib.id, lib.name]));
    const visibleByType = new Map<string, AdminScheduledTaskPlan[]>();
    const mergedByType = new Map<string, AdminScheduledTaskPlan[]>();

    for (const plan of plans) {
      const list = visibleByType.get(plan.taskType) ?? [];
      list.push(plan);
      visibleByType.set(plan.taskType, list);
    }
    for (const plan of mergedPlans) {
      const list = mergedByType.get(plan.taskType) ?? [];
      list.push(plan);
      mergedByType.set(plan.taskType, list);
    }

    const groups: TaskGroupSummary[] = [];
    for (const [taskType, visiblePlans] of visibleByType.entries()) {
      const allTaskPlans = mergedByType.get(taskType) ?? visiblePlans;
      const representative = visiblePlans[0] ?? allTaskPlans[0];
      const scopeType = representative?.scopeType === "GLOBAL" ? "GLOBAL" : "LIBRARY";
      const supportedMap = new Map<string, string>();
      for (const plan of allTaskPlans) {
        for (const lib of plan.libraries ?? []) {
          supportedMap.set(lib.id, libraryNameMap.get(lib.id) ?? lib.name);
        }
      }
      const supportedLibraries = [...supportedMap.entries()].map(([id, name]) => ({ id, name }));
      groups.push({
        taskType,
        label: taskGroupLabel(taskType, taskLabel),
        description: representative?.description || "由系统或插件注册的后台任务。",
        sourceType: representative?.sourceType,
        pluginId: representative?.pluginId,
        scopeType,
        visiblePlans,
        allTaskPlans,
        supportedLibraries,
      });
    }
    return groups;
  }, [libraries, mergedPlans, plans, taskLabel]);

  const creatableTaskTypeOptions = useMemo(() => {
    const registeredLibraryTaskTypes = new Set<string>();
    for (const plan of mergedPlans) {
      if (plan.scopeType !== "GLOBAL" && (plan.libraries?.length ?? plan.libraryCount ?? 0) > 0) {
        registeredLibraryTaskTypes.add(plan.taskType);
      }
    }
    return SCHEDULE_TASK_TYPE_OPTIONS.filter(([type]) => registeredLibraryTaskTypes.has(type));
  }, [mergedPlans]);

  const activeGroup = useMemo(() => {
    if (taskGroups.length === 0) return null;
    return taskGroups.find((group) => group.taskType === selectedTaskType) ?? taskGroups[0];
  }, [selectedTaskType, taskGroups]);

  useEffect(() => {
    if (activeGroup && activeGroup.taskType !== selectedTaskType) {
      setSelectedTaskType(activeGroup.taskType);
    }
  }, [activeGroup, selectedTaskType]);

  const libraryGroups = taskGroups.filter((group) => group.scopeType === "LIBRARY");
  const globalGroups = taskGroups.filter((group) => group.scopeType === "GLOBAL");

  const supportedIdsForActive = new Set(activeGroup?.supportedLibraries.map((lib) => lib.id) ?? []);
  const unsupportedLibraries = activeGroup && activeGroup.scopeType === "LIBRARY"
    ? libraries.filter((lib) => !supportedIdsForActive.has(lib.id))
    : [];

  const queryClient = useQueryClient();
  const quickAssign = useMutation({
    mutationFn: async ({ targetPlanId, libraryId, taskType }: { targetPlanId: string; libraryId: string; taskType: string }) => {
      const poolById = new Map(mergedPlans.map((plan) => [plan.id, plan]));
      const findTarget = () => poolById.get(targetPlanId);
      const findSource = () => [...poolById.values()].find((plan) =>
        plan.taskType === taskType
        && plan.id !== targetPlanId
        && (plan.libraries ?? []).some((lib) => lib.id === libraryId),
      );
      let targetPlan = findTarget();
      let sourcePlan = findSource();
      if (!targetPlan || (!sourcePlan && total > poolById.size)) {
        let nextPage = 1;
        let maxPages = 1;
        while (nextPage <= maxPages && (!targetPlan || !sourcePlan)) {
          const response = await api.adminScheduledTaskPlans(nextPage, taskType);
          const batch = response.plans ?? [];
          for (const plan of batch) poolById.set(plan.id, plan);
          targetPlan = findTarget();
          sourcePlan = findSource();
          const batchPageSize = response.pageSize || pageSize || 50;
          const batchTotal = response.total ?? batch.length;
          maxPages = Math.max(1, Math.ceil(batchTotal / batchPageSize));
          if (batch.length === 0) break;
          nextPage += 1;
        }
      }
      if (!targetPlan) throw new Error("目标执行计划不存在");
      const currentIds = (targetPlan.libraries ?? []).map((lib) => lib.id);
      const nextIds = currentIds.includes(libraryId) ? currentIds : [...currentIds, libraryId];
      await api.updateAdminScheduledTaskPlan(targetPlanId, { libraryIds: nextIds });
      if (sourcePlan && !sourcePlan.isDefault && (sourcePlan.libraries?.length ?? 0) === 1) {
        return { id: sourcePlan.id, name: sourcePlan.name || taskGroupLabel(sourcePlan.taskType, taskLabel) };
      }
      return null;
    },
    onSuccess: (emptied) => {
      setAssignError("");
      setEmptiedPlanNotice(emptied);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      onRefresh();
    },
    onError: (error: Error) => {
      setAssignError(error.message || "切换媒体库所属计划失败");
    },
  });

  const deleteEmptiedPlan = useMutation({
    mutationFn: (planId: string) => api.deleteAdminScheduledTaskPlan(planId),
    onSuccess: () => {
      setEmptiedPlanNotice(null);
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      onRefresh();
    },
    onError: (error: Error) => {
      setAssignError(error.message || "删除空计划失败");
    },
  });

  const canCreateForActive = Boolean(
    activeGroup
    && activeGroup.scopeType === "LIBRARY"
    && creatableTaskTypeOptions.some(([type]) => type === activeGroup.taskType),
  );

  const openTopCreate = () => {
    if (creatableTaskTypeOptions.length === 0) return;
    const defaultType = canCreateForActive && activeGroup
      ? activeGroup.taskType
      : creatableTaskTypeOptions[0][0];
    setDialogState({
      mode: "create",
      taskType: defaultType,
      initialLibraryIds: [],
      lockTaskType: false,
    });
  };

  return (
    <section className="lux-admin-panel lux-operations-section" aria-labelledby="registered-plans-title">
      <div className="lux-operations-section-heading lux-registered-plans-heading">
        <div>
          <span className="lux-eyebrow">任务注册</span>
          <h2 id="registered-plans-title">已注册任务</h2>
          <p>左侧按任务类型查看覆盖范围；右侧独立配置每个时间档位与媒体库归属，触发后按媒体库排队执行。</p>
        </div>
        <div className="lux-registered-plans-tools">
          <label className="lux-registered-plans-search">
            <span className="lux-sr-only">搜索执行计划或媒体库</span>
            <LuxTextField
              aria-label="搜索执行计划或媒体库"
              type="search"
              value={search}
              onChange={(event) => onSearchChange(event.target.value)}
              placeholder="搜索计划或媒体库"
            />
          </label>
          <LuxButton
            tone="primary"
            size="compact"
            type="button"
            aria-label="新建执行计划"
            disabled={creatableTaskTypeOptions.length === 0}
            title={creatableTaskTypeOptions.length === 0 ? "暂无已注册媒体库任务可创建自定义计划" : undefined}
            onClick={openTopCreate}
          >
            <Plus size={15} />
            新建执行计划
          </LuxButton>
        </div>
      </div>

      {taskGroups.length === 0 ? (
        <div className="lux-operations-empty" role="status">
          <span className="lux-operations-empty-icon"><ClipboardList size={22} /></span>
          <div>
            <strong>{search.trim() ? `没有匹配“${search.trim()}”的执行计划` : "还没有执行计划"}</strong>
            <p>{search.trim() ? "可以修改关键词，或清除筛选查看全部任务。" : "系统功能或插件注册后台工作后，执行计划会显示在这里。"}</p>
          </div>
          {search.trim() ? (
            <LuxButton tone="secondary" size="compact" type="button" onClick={() => onSearchChange("")}>
              清除筛选
            </LuxButton>
          ) : null}
        </div>
      ) : (
        <div className="lux-workbench">
          <aside className="lux-workbench-nav" aria-label="已注册任务列表">
            {libraryGroups.length > 0 ? (
              <div className="lux-workbench-nav-section">
                <div className="lux-workbench-nav-label">媒体库任务（{libraryGroups.length}）</div>
                {libraryGroups.map((group) => (
                  <WorkbenchNavItem
                    key={group.taskType}
                    group={group}
                    totalLibraryCount={libraries.length}
                    selected={activeGroup?.taskType === group.taskType}
                    onSelect={() => {
                      setSelectedTaskType(group.taskType);
                      setAssignError("");
                    }}
                  />
                ))}
              </div>
            ) : null}
            {globalGroups.length > 0 ? (
              <div className="lux-workbench-nav-section">
                <div className="lux-workbench-nav-label">全局插件任务（{globalGroups.length}）</div>
                {globalGroups.map((group) => (
                  <WorkbenchNavItem
                    key={group.taskType}
                    group={group}
                    totalLibraryCount={libraries.length}
                    selected={activeGroup?.taskType === group.taskType}
                    onSelect={() => {
                      setSelectedTaskType(group.taskType);
                      setAssignError("");
                    }}
                  />
                ))}
              </div>
            ) : null}
          </aside>

          {activeGroup ? (
            <div className="lux-workbench-detail">
              <header className="lux-workbench-detail-head">
                <div>
                  <div className="lux-workbench-detail-title">
                    <h3>{activeGroup.label}</h3>
                    <code>{activeGroup.taskType}</code>
                    <span className="lux-workbench-scope-badge">
                      {activeGroup.scopeType === "GLOBAL"
                        ? "全局插件作用域"
                        : `支持 ${activeGroup.supportedLibraries.length} 个媒体库`}
                    </span>
                    <span className="lux-workbench-scope-badge">
                      {activeGroup.sourceType === "PLUGIN"
                        ? `插件注册${activeGroup.pluginId ? ` · ${activeGroup.pluginId}` : ""}`
                        : "系统注册"}
                    </span>
                  </div>
                  <p>{activeGroup.description}</p>
                </div>
                {canCreateForActive ? (
                  <LuxButton
                    tone="secondary"
                    size="compact"
                    type="button"
                    onClick={() => setDialogState({
                      mode: "create",
                      taskType: activeGroup.taskType,
                      initialLibraryIds: [],
                      lockTaskType: true,
                    })}
                  >
                    <Plus size={14} />
                    新建时间档位
                  </LuxButton>
                ) : null}
              </header>

              {runFeedback ? (
                <div className={`lux-workbench-run-feedback${runFeedback.skippedLibraryNames.length > 0 ? " is-warn" : ""}`} role="status">
                  <div className="lux-workbench-run-feedback-copy">
                    <CheckCircle2 size={16} aria-hidden="true" />
                    <div>
                      <strong>
                        {runFeedback.isGlobal
                          ? `已将「${runFeedback.planName}」加入执行队列`
                          : runFeedback.queuedCount > 0
                            ? `已将「${runFeedback.planName}」加入执行队列（${runFeedback.queuedCount} 个媒体库）`
                            : `「${runFeedback.planName}」未能新启动任务`}
                      </strong>
                      {runFeedback.skippedLibraryNames.length > 0 ? (
                        <small>已有同类任务运行中，已跳过：{runFeedback.skippedLibraryNames.join("、")}</small>
                      ) : null}
                    </div>
                  </div>
                  <div className="lux-workbench-run-feedback-actions">
                    <LuxButton tone="secondary" size="compact" type="button" aria-label="前往运行记录" onClick={onOpenRunsTab}>
                      查看运行记录
                      <ArrowRight size={14} />
                    </LuxButton>
                    <LuxIconButton size="small" type="button" aria-label="关闭执行提示" onClick={() => setRunFeedback(null)}>
                      <X size={14} />
                    </LuxIconButton>
                  </div>
                </div>
              ) : null}

              {emptiedPlanNotice ? (
                <div className="lux-workbench-empty-plan-notice" role="status">
                  <span>「{emptiedPlanNotice.name}」已没有关联媒体库，不会执行任何任务，可保留备用或直接删除。</span>
                  <div className="lux-workbench-run-feedback-actions">
                    <LuxButton
                      tone="danger"
                      size="compact"
                      type="button"
                      aria-label={`删除空计划${emptiedPlanNotice.name}`}
                      disabled={deleteEmptiedPlan.isPending}
                      onClick={() => deleteEmptiedPlan.mutate(emptiedPlanNotice.id)}
                    >
                      <Trash2 size={13} />
                      {deleteEmptiedPlan.isPending ? "删除中…" : "删除空计划"}
                    </LuxButton>
                    <LuxIconButton size="small" type="button" aria-label="关闭空计划提醒" onClick={() => setEmptiedPlanNotice(null)}>
                      <X size={14} />
                    </LuxIconButton>
                  </div>
                </div>
              ) : null}

              <section className="lux-workbench-block" aria-label="执行计划列表">
                <div className="lux-workbench-subhead">
                  <h4>{activeGroup.scopeType === "GLOBAL" ? "全局执行配置" : "时间档位 / 执行计划"}</h4>
                  <span>{activeGroup.visiblePlans.length} 个执行计划</span>
                </div>
                <div className="lux-registered-task-list">
                  {activeGroup.visiblePlans.map((plan) => (
                    <ScheduledTaskPlanRow
                      key={plan.id}
                      plan={plan}
                      libraries={libraries}
                      onEdit={() => setDialogState({ mode: "edit", plan })}
                      onSaved={() => {
                        setEmptiedPlanNotice(null);
                        onRefresh();
                      }}
                      onDeleted={() => {
                        setEmptiedPlanNotice(null);
                        const remainingTotal = Math.max(0, total - 1);
                        const lastAvailablePage = Math.max(1, Math.ceil(remainingTotal / pageSize));
                        onPageChange(Math.min(page, lastAvailablePage));
                        onRefresh();
                      }}
                      onRunSuccess={(feedback) => setRunFeedback(feedback)}
                    />
                  ))}
                </div>
              </section>

              {activeGroup.scopeType === "LIBRARY" && activeGroup.supportedLibraries.length > 0 ? (
                <section className="lux-workbench-block" aria-label="按媒体库分配时间">
                  <div className="lux-workbench-subhead">
                    <h4>按媒体库快速调整时间归属（{activeGroup.supportedLibraries.length}）</h4>
                    <span>可直接把某个库切换到其他时间档位，或单独新建时间</span>
                  </div>
                  {assignError ? <p className="lux-error-copy" role="alert">{assignError}</p> : null}
                  <div className="lux-workbench-alloc-grid">
                    {activeGroup.supportedLibraries.map((library) => {
                      const currentPlan = activeGroup.allTaskPlans.find((plan) =>
                        (plan.libraries ?? []).some((member) => member.id === library.id),
                      );
                      const cronInfo = describeCronSchedule(currentPlan?.schedule);
                      const options = [
                        ...activeGroup.allTaskPlans.map((plan) => ({
                          value: plan.id,
                          label: `${plan.name || taskGroupLabel(plan.taskType, taskLabel)} (${describeCronSchedule(plan.schedule).localShort})`,
                        })),
                        ...(canCreateForActive ? [{
                          value: "__NEW__",
                          label: `+ 为「${library.name}」单独新建时间…`,
                        }] : []),
                      ];
                      return (
                        <div className="lux-workbench-alloc-card" key={library.id}>
                          <div className="lux-workbench-alloc-top">
                            <strong>{library.name}</strong>
                            <span className={`lux-registered-task-status ${currentPlan?.isEnabled && currentPlan?.schedule ? "is-enabled" : currentPlan?.schedule ? "is-disabled" : "is-unconfigured"}`}>
                              {cronInfo.localShort}
                            </span>
                          </div>
                          <LuxSelect
                            className="lux-workbench-alloc-select"
                            aria-label={`${library.name} 所属计划`}
                            value={currentPlan?.id ?? ""}
                            options={options}
                            disabled={quickAssign.isPending}
                            onChange={(targetPlanId) => {
                              if (targetPlanId === "__NEW__") {
                                setDialogState({
                                  mode: "create",
                                  taskType: activeGroup.taskType,
                                  initialLibraryIds: [library.id],
                                  lockTaskType: true,
                                });
                                return;
                              }
                              if (targetPlanId && targetPlanId !== currentPlan?.id) {
                                quickAssign.mutate({ targetPlanId, libraryId: library.id, taskType: activeGroup.taskType });
                              }
                            }}
                          />
                        </div>
                      );
                    })}
                  </div>
                </section>
              ) : null}

              {unsupportedLibraries.length > 0 ? (
                <details className="lux-workbench-unsupported">
                  <summary>另有 {unsupportedLibraries.length} 个媒体库未接入「{activeGroup.label}」</summary>
                  <p>
                    这些媒体库尚未注册该任务类型（可在媒体库或对应插件设置中开启）：
                    {unsupportedLibraries.map((lib) => lib.name).join("、")}。
                  </p>
                </details>
              ) : null}
            </div>
          ) : null}
        </div>
      )}

      {plans.length > 0 && total > pageSize ? pagination : null}

      {dialogState ? (
        <PlanEditorDialog
          dialogState={dialogState}
          allPlans={mergedPlans}
          creatableTaskTypeOptions={creatableTaskTypeOptions}
          libraries={libraries}
          taskLabel={taskLabel}
          onClose={() => setDialogState(null)}
          onSaved={() => {
            setEmptiedPlanNotice(null);
            setDialogState(null);
            onRefresh();
          }}
        />
      ) : null}
    </section>
  );
}

function WorkbenchNavItem({
  group,
  totalLibraryCount,
  selected,
  onSelect,
}: {
  group: TaskGroupSummary;
  totalLibraryCount: number;
  selected: boolean;
  onSelect: () => void;
}) {
  const isGlobal = group.scopeType === "GLOBAL";
  const enabledCount = group.visiblePlans.filter((plan) => plan.isEnabled && Boolean(plan.schedule)).length;
  const globalPlan = group.visiblePlans[0];
  const scopeText = isGlobal
    ? "全局"
    : totalLibraryCount > 0
      ? `${group.supportedLibraries.length}/${totalLibraryCount} 库`
      : `${group.supportedLibraries.length} 个媒体库`;
  const subText = isGlobal
    ? describeCronSchedule(globalPlan?.schedule).localShort
    : `${group.visiblePlans.length} 个执行计划 · ${enabledCount > 0 ? `${enabledCount} 个定时启用` : "仅手动"}`;

  return (
    <button
      type="button"
      className={`lux-workbench-task-item${selected ? " is-selected" : ""}`}
      data-workbench-task={group.taskType}
      aria-current={selected ? "true" : undefined}
      onClick={onSelect}
    >
      <span className="lux-workbench-task-top">
        <strong>{group.label}</strong>
        <span className="lux-workbench-task-scope">{scopeText}</span>
      </span>
      <span className="lux-workbench-task-sub">{subText}</span>
    </button>
  );
}
