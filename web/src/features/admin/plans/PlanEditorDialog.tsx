import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Save } from "lucide-react";
import { useMemo, useState, type FormEvent } from "react";
import { LuxButton, LuxCheckbox, LuxDialog, LuxSelect, LuxSwitch, LuxTextField } from "../../../components/ui";
import { api } from "../../../lib/api/client";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminLibrary, AdminScheduledTaskPlan } from "../../../lib/api/types";
import {
  buildCronPresets,
  describeCronSchedule,
  SCHEDULE_TASK_TYPE_OPTIONS,
  taskGroupLabel,
} from "./cron-schedule";

export type PlanDialogState =
  | { mode: "create"; taskType: string; initialLibraryIds: string[]; lockTaskType: boolean }
  | { mode: "edit"; plan: AdminScheduledTaskPlan };

export function PlanEditorDialog({
  dialogState,
  allPlans,
  creatableTaskTypeOptions,
  libraries,
  taskLabel,
  onClose,
  onSaved,
}: {
  dialogState: PlanDialogState;
  allPlans: AdminScheduledTaskPlan[];
  creatableTaskTypeOptions: Array<[string, string]>;
  libraries: AdminLibrary[];
  taskLabel: (taskType: string) => string;
  onClose: () => void;
  onSaved: () => void;
}) {
  const queryClient = useQueryClient();
  const isEdit = dialogState.mode === "edit";
  const editingPlan = dialogState.mode === "edit" ? dialogState.plan : null;
  const isGlobal = editingPlan?.scopeType === "GLOBAL";
  const isDefault = editingPlan?.isDefault === true;

  const [taskType, setTaskType] = useState<string>(
    dialogState.mode === "edit" ? dialogState.plan.taskType : dialogState.taskType,
  );
  const [name, setName] = useState<string>(editingPlan ? editingPlan.name : "");
  const [schedule, setSchedule] = useState<string>(
    editingPlan ? (editingPlan.schedule ?? "") : buildCronPresets(true)[0].cron,
  );
  const [enabled, setEnabled] = useState<boolean>(
    editingPlan ? editingPlan.isEnabled : true,
  );
  const [selectedIds, setSelectedIds] = useState<string[]>(
    dialogState.mode === "edit"
      ? (dialogState.plan.libraries ?? []).map((lib) => lib.id)
      : dialogState.initialLibraryIds,
  );
  const [validationError, setValidationError] = useState<string>("");

  const taskPlans = useMemo(
    () => allPlans.filter((plan) => plan.taskType === taskType),
    [allPlans, taskType],
  );

  // Libraries available for this taskType: registered libraries from plans, falling back to full library list when no plans are cached yet.
  const selectableLibraries = useMemo(() => {
    const libraryNameMap = new Map(libraries.map((lib) => [lib.id, lib.name]));
    const registeredMap = new Map<string, string>();
    for (const plan of taskPlans) {
      for (const lib of plan.libraries ?? []) {
        registeredMap.set(lib.id, libraryNameMap.get(lib.id) ?? lib.name);
      }
    }
    if (registeredMap.size > 0) {
      return [...registeredMap.entries()].map(([id, libName]) => ({ id, name: libName }));
    }
    return libraries.map((lib) => ({ id: lib.id, name: lib.name }));
  }, [libraries, taskPlans]);

  const ownerByLibraryId = useMemo(() => {
    const map = new Map<string, AdminScheduledTaskPlan>();
    for (const plan of taskPlans) {
      for (const lib of plan.libraries ?? []) {
        map.set(lib.id, plan);
      }
    }
    return map;
  }, [taskPlans]);

  const lockedDefaultLibraryIds = useMemo(() => {
    if (!isDefault || !editingPlan) return new Set<string>();
    return new Set((editingPlan.libraries ?? []).map((lib) => lib.id));
  }, [editingPlan, isDefault]);

  const cronPresets = useMemo(() => buildCronPresets(!isGlobal), [isGlobal]);
  const cronInfo = describeCronSchedule(schedule);

  const mutation = useMutation({
    mutationFn: async () => {
      const normalizedSchedule = schedule.trim() || null;
      if (isGlobal && editingPlan) {
        await api.updateAdminScheduledTask({
          ownerType: "GLOBAL",
          ownerId: "global",
          taskType: editingPlan.taskType,
          schedule: normalizedSchedule,
          isEnabled: undefined,
        });
        return;
      }
      if (isEdit && editingPlan) {
        await api.updateAdminScheduledTaskPlan(editingPlan.id, {
          name: name.trim(),
          schedule: normalizedSchedule,
          isEnabled: normalizedSchedule ? enabled : false,
          libraryIds: selectedIds,
        });
        return;
      }
      await api.createAdminScheduledTaskPlan({
        taskType,
        name: name.trim(),
        schedule: normalizedSchedule,
        isEnabled: normalizedSchedule ? enabled : false,
        libraryIds: selectedIds,
      });
    },
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminScheduledTasksRoot });
      onSaved();
    },
  });

  const handleClose = () => {
    if (mutation.isPending) return;
    onClose();
  };

  const handleSubmit = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setValidationError("");
    if (isGlobal && !schedule.trim()) {
      setValidationError("全局插件任务必须保留 Cron 执行计划。");
      return;
    }
    if (!cronInfo.valid) {
      setValidationError(cronInfo.human);
      return;
    }
    if (!isGlobal) {
      if (!name.trim()) {
        setValidationError("请填写计划名称。");
        return;
      }
      if (selectedIds.length === 0) {
        setValidationError("请至少勾选 1 个媒体库。");
        return;
      }
    }
    mutation.mutate();
  };

  const toggleLibrary = (libraryId: string) => {
    if (lockedDefaultLibraryIds.has(libraryId)) return;
    setValidationError("");
    setSelectedIds((prev) =>
      prev.includes(libraryId)
        ? prev.filter((id) => id !== libraryId)
        : [...prev, libraryId],
    );
  };

  const selectAllLibraries = () => {
    setValidationError("");
    setSelectedIds(selectableLibraries.map((lib) => lib.id));
  };

  const currentTaskLabel = taskGroupLabel(taskType, taskLabel);
  const title = isEdit ? `编辑「${editingPlan?.name || currentTaskLabel}」` : `新建「${currentTaskLabel}」执行计划`;
  const description = isGlobal
    ? "全局插件任务：只可修改 Cron 定时（必填），启停与媒体库范围由插件自身配置管理。"
    : isDefault
      ? "默认计划用于兜底未拆分的媒体库；无法直接移除已有媒体库，如需拆分时间请新建自定义计划。"
      : "支持同时修改计划名称、定时与多选媒体库；从其他计划勾选的媒体库将在保存后自动移入。";

  return (
    <LuxDialog title={title} description={description} size="wide" closeOnBackdrop={!mutation.isPending} onClose={handleClose}>
      <form className="lux-plan-dialog-form" onSubmit={handleSubmit}>
        {dialogState.mode === "create" && !dialogState.lockTaskType ? (
          <label className="lux-plan-dialog-field">
            <span>任务类型</span>
            <LuxSelect
              value={taskType}
              options={(creatableTaskTypeOptions.length > 0 ? creatableTaskTypeOptions : SCHEDULE_TASK_TYPE_OPTIONS).map(([value, label]) => ({ value, label }))}
              onChange={(nextType) => {
                setTaskType(nextType);
                setSelectedIds([]);
                setValidationError("");
              }}
              aria-label="执行计划任务类型"
            />
          </label>
        ) : null}

        {isGlobal ? null : (
          <label className="lux-plan-dialog-field">
            <span>计划名称</span>
            <LuxTextField
              aria-label="计划名称"
              value={name}
              onChange={(event) => {
                setName(event.target.value);
                setValidationError("");
              }}
              maxLength={128}
              placeholder="例如：夜间校验"
              required
            />
          </label>
        )}

        <div className="lux-plan-dialog-field">
          <span>常用时间预设（自动换算为 UTC 执行）</span>
          <div className="lux-plan-preset-row">
            {cronPresets.map((preset) => (
              <button
                key={preset.label}
                type="button"
                className={`lux-plan-preset-chip${schedule.trim() === preset.cron ? " is-active" : ""}`}
                onClick={() => {
                  setSchedule(preset.cron);
                  setValidationError("");
                  if (preset.cron && !isEdit) setEnabled(true);
                }}
              >
                {preset.label}
              </button>
            ))}
          </div>
        </div>

        <label className="lux-plan-dialog-field">
          <span>Cron 执行计划（五段式：分 时 日 月 周，按 UTC 执行{isGlobal ? "，必填" : "，留空表示仅手动"}）</span>
          <LuxTextField
            aria-label="Cron 执行计划"
            value={schedule}
            onChange={(event) => {
              setSchedule(event.target.value);
              setValidationError("");
            }}
            maxLength={128}
            placeholder={isGlobal ? "例如 0 3 * * *" : "留空表示仅手动，例如 0 3 * * *"}
            required={isGlobal}
          />
        </label>

        <div className={`lux-plan-cron-preview${cronInfo.valid ? "" : " is-invalid"}`} role="status">
          <strong>{cronInfo.human}</strong>
          <small>{cronInfo.sub}</small>
        </div>

        {isGlobal ? null : (
          <>
            <LuxSwitch
              className="lux-admin-toggle"
              checked={Boolean(schedule.trim()) && enabled}
              disabled={!schedule.trim()}
              onChange={(event) => setEnabled(event.target.checked)}
              label={schedule.trim() ? "启用此定时计划" : "未配置 Cron 时仅支持手动执行"}
            />

            <div className="lux-plan-dialog-field">
              <div className="lux-plan-checklist-head">
                <span>适用媒体库（已选 {selectedIds.length} / {selectableLibraries.length}）</span>
                {!isDefault && selectableLibraries.length > 0 ? (
                  <LuxButton tone="secondary" size="compact" type="button" onClick={selectAllLibraries}>
                    全选 ({selectableLibraries.length})
                  </LuxButton>
                ) : null}
              </div>
              <div className="lux-plan-checklist" role="group" aria-label="选择目标媒体库">
                {selectableLibraries.length === 0 ? (
                  <p className="lux-admin-muted">暂无可选媒体库。</p>
                ) : selectableLibraries.map((library) => {
                  const checked = selectedIds.includes(library.id);
                  const locked = lockedDefaultLibraryIds.has(library.id);
                  const ownerPlan = ownerByLibraryId.get(library.id);
                  const originText = locked
                    ? "默认兜底库（不可直接移除）"
                    : ownerPlan
                      ? ownerPlan.id === editingPlan?.id
                        ? "当前在本计划"
                        : `当前在「${ownerPlan.name}」${checked ? " · 保存后移入" : ""}`
                      : "未归属";
                  return (
                    <div className={`lux-plan-check-row${locked ? " is-locked" : ""}`} key={library.id}>
                      <LuxCheckbox
                        checked={checked}
                        disabled={locked}
                        data-library-id={library.id}
                        aria-label={`选择媒体库 ${library.name}`}
                        label={library.name}
                        onChange={() => toggleLibrary(library.id)}
                      />
                      <span className={`lux-plan-check-origin${ownerPlan && ownerPlan.id !== editingPlan?.id && checked ? " is-move" : ""}`}>
                        {originText}
                      </span>
                    </div>
                  );
                })}
              </div>
            </div>
          </>
        )}

        {validationError ? <p className="lux-error-copy" role="alert">{validationError}</p> : null}
        {mutation.error ? <p className="lux-error-copy" role="alert">{mutation.error.message}</p> : null}

        <div className="lux-plan-dialog-actions">
          <LuxButton tone="secondary" type="button" disabled={mutation.isPending} onClick={handleClose}>取消</LuxButton>
          <LuxButton tone="primary" type="submit" disabled={mutation.isPending}>
            <Save size={15} />
            {mutation.isPending ? "保存中…" : isEdit ? "保存计划" : "创建执行计划"}
          </LuxButton>
        </div>
      </form>
    </LuxDialog>
  );
}
