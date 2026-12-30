import { useState, type RefObject } from "react";
import { LuxButton, LuxSelectField, LuxTextField } from "../../../components/ui";
import type { AdminUserPermissionPreset } from "../../../lib/api/types";

export type BatchMembershipActionInput =
  | { kind: "add_days"; days: number }
  | { kind: "set_date"; date: string }
  | { kind: "never_expire" }
  | { kind: "clear_expiry" }
  | { kind: "ip_threshold"; threshold: number };

type UserSelectionBarProps = {
  selectedCount: number;
  batchPanelHeadingRef: RefObject<HTMLHeadingElement | null>;
  preferenceCopyButtonRef?: RefObject<HTMLButtonElement | null>;
  permissionCopyButtonRef: RefObject<HTMLButtonElement | null>;
  batchActionPending: boolean;
  anyCopyDialogOpen: boolean;
  updatingStatusTo: boolean | undefined;
  applyingPreset: boolean;
  updatingMembership: boolean;
  presetsPending: boolean;
  presetsErrorMessage?: string;
  presets: readonly AdminUserPermissionPreset[];
  batchPresetId: string;
  batchError: string;
  batchStatusError: string;
  batchMembershipError: string;
  onChangeBatchPresetId: (presetId: string) => void;
  onConfirmBatchStatus: (isDisabled: boolean) => void;
  onConfirmBatchMembership: (action: BatchMembershipActionInput) => void;
  onOpenCopyPreference: () => void;
  onOpenCopyPermission: () => void;
  onConfirmBatchPreset: () => void;
  onClearSelection: () => void;
};

export function UserSelectionBar({
  selectedCount,
  batchPanelHeadingRef,
  preferenceCopyButtonRef,
  permissionCopyButtonRef,
  batchActionPending,
  anyCopyDialogOpen,
  updatingStatusTo,
  applyingPreset,
  updatingMembership,
  presetsPending,
  presetsErrorMessage,
  presets,
  batchPresetId,
  batchError,
  batchStatusError,
  batchMembershipError,
  onChangeBatchPresetId,
  onConfirmBatchStatus,
  onConfirmBatchMembership,
  onOpenCopyPreference,
  onOpenCopyPermission,
  onConfirmBatchPreset,
  onClearSelection,
}: UserSelectionBarProps) {
  const [daysInput, setDaysInput] = useState("");
  const [dateInput, setDateInput] = useState("");
  const [ipInput, setIpInput] = useState("");
  const [localError, setLocalError] = useState("");

  const controlsDisabled = batchActionPending || anyCopyDialogOpen;
  const presetValid = Boolean(batchPresetId) && presets.some((preset) => preset.id === batchPresetId);

  function submitAddDays() {
    const days = Math.trunc(Number(daysInput));
    if (!Number.isFinite(days) || days === 0) {
      setLocalError("请输入非零的增加天数（正数延期，负数扣减）。");
      return;
    }
    setLocalError("");
    onConfirmBatchMembership({ kind: "add_days", days });
  }

  function submitSetDate() {
    const clean = dateInput.trim();
    if (!clean) {
      setLocalError("请选择要设置的到期日期。");
      return;
    }
    setLocalError("");
    onConfirmBatchMembership({ kind: "set_date", date: clean });
  }

  function submitIpThreshold() {
    const raw = ipInput.trim();
    const threshold = raw === "" ? 0 : Number(raw);
    if (!Number.isInteger(threshold) || threshold < 0 || threshold === 1) {
      setLocalError("并发 IP 阈值至少为 2；留空表示恢复系统默认阈值。");
      return;
    }
    setLocalError("");
    onConfirmBatchMembership({ kind: "ip_threshold", threshold });
  }

  return (
    <section className="lux-users-selection" role="region" aria-label="批量操作" aria-labelledby="lux-users-batch-title">
      <strong id="lux-users-batch-title" ref={batchPanelHeadingRef} tabIndex={-1}>当前页已选 {selectedCount} 人</strong>
      <span className="lux-users-selection-hint">仅对当前页勾选的用户操作，换页或筛选后清空</span>
      <div className="lux-users-selection-divider" aria-hidden="true" />
      <LuxButton tone="secondary" size="compact" type="button" aria-label="批量启用用户" onClick={() => onConfirmBatchStatus(false)} disabled={controlsDisabled}>
        {updatingStatusTo === false ? "启用中…" : "批量启用"}
      </LuxButton>
      <LuxButton tone="secondary" size="compact" type="button" aria-label="批量禁用用户" onClick={() => onConfirmBatchStatus(true)} disabled={controlsDisabled}>
        {updatingStatusTo === true ? "禁用中…" : "批量禁用"}
      </LuxButton>
      <LuxButton tone="secondary" size="compact" ref={preferenceCopyButtonRef} type="button" aria-label="复制偏好" onClick={onOpenCopyPreference} disabled={controlsDisabled}>
        复制偏好
      </LuxButton>
      <LuxButton tone="secondary" size="compact" ref={permissionCopyButtonRef} type="button" aria-label="复制权限" onClick={onOpenCopyPermission} disabled={controlsDisabled}>
        复制权限
      </LuxButton>
      <label>角色预设
        <LuxSelectField
          aria-label="批量角色预设"
          value={batchPresetId}
          onChange={(event) => onChangeBatchPresetId(event.target.value)}
          disabled={presetsPending || controlsDisabled}
        >
          <option value="">选择角色预设</option>
          {presets.map((preset) => <option key={preset.id} value={preset.id}>{preset.name}</option>)}
        </LuxSelectField>
      </label>
      <LuxButton tone="primary" size="compact" type="button" aria-label="批量应用角色预设" onClick={onConfirmBatchPreset} disabled={!presetValid || controlsDisabled}>
        {applyingPreset ? "应用中…" : "应用预设"}
      </LuxButton>
      <span className="lux-users-selection-spacer" />
      <LuxButton tone="secondary" size="compact" type="button" onClick={onClearSelection} disabled={controlsDisabled}>清除选择</LuxButton>

      <div className="lux-users-selection-membership" aria-label="批量到期与 IP 阈值">
        <span className="lux-users-selection-group-label">到期与 IP</span>
        <LuxButton
          tone="secondary"
          size="compact"
          type="button"
          aria-label="批量设为永不过期"
          disabled={controlsDisabled}
          onClick={() => {
            setLocalError("");
            onConfirmBatchMembership({ kind: "never_expire" });
          }}
        >
          {updatingMembership ? "处理中…" : "永不过期"}
        </LuxButton>
        <LuxButton
          tone="secondary"
          size="compact"
          type="button"
          aria-label="批量清除到期"
          disabled={controlsDisabled}
          onClick={() => {
            setLocalError("");
            onConfirmBatchMembership({ kind: "clear_expiry" });
          }}
        >
          清除到期
        </LuxButton>
        <div className="lux-users-selection-inline">
          <LuxTextField
            type="number"
            step={1}
            aria-label="批量增加到期天数"
            placeholder="加天数"
            value={daysInput}
            disabled={controlsDisabled}
            onChange={(event) => setDaysInput(event.target.value)}
          />
          <LuxButton tone="secondary" size="compact" type="button" aria-label="应用批量增加到期天数" disabled={controlsDisabled} onClick={submitAddDays}>
            加天数
          </LuxButton>
        </div>
        <div className="lux-users-selection-inline">
          <LuxTextField
            type="date"
            aria-label="批量设置到期日期"
            value={dateInput}
            disabled={controlsDisabled}
            onChange={(event) => setDateInput(event.target.value)}
          />
          <LuxButton tone="secondary" size="compact" type="button" aria-label="应用批量到期日期" disabled={controlsDisabled} onClick={submitSetDate}>
            设到期
          </LuxButton>
        </div>
        <div className="lux-users-selection-inline">
          <LuxTextField
            type="number"
            min={2}
            step={1}
            aria-label="批量设置 IP 阈值"
            placeholder="IP 阈值（留空默认）"
            value={ipInput}
            disabled={controlsDisabled}
            onChange={(event) => setIpInput(event.target.value)}
          />
          <LuxButton tone="secondary" size="compact" type="button" aria-label="应用批量 IP 阈值" disabled={controlsDisabled} onClick={submitIpThreshold}>
            设 IP
          </LuxButton>
        </div>
      </div>

      {presetsErrorMessage ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>角色预设加载失败：{presetsErrorMessage}</p> : null}
      {batchError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量应用失败：{batchError}</p> : null}
      {batchStatusError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量状态更新失败：{batchStatusError}</p> : null}
      {localError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>{localError}</p> : null}
      {batchMembershipError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量到期/IP 更新失败：{batchMembershipError}</p> : null}
    </section>
  );
}
