import type { RefObject } from "react";
import { LuxButton, LuxSelectField } from "../../../components/ui";
import type { AdminUserPermissionPreset } from "../../../lib/api/types";

type UserSelectionBarProps = {
  selectedCount: number;
  batchPanelHeadingRef: RefObject<HTMLHeadingElement | null>;
  preferenceCopyButtonRef?: RefObject<HTMLButtonElement | null>;
  permissionCopyButtonRef: RefObject<HTMLButtonElement | null>;
  batchActionPending: boolean;
  anyCopyDialogOpen: boolean;
  updatingStatusTo: boolean | undefined;
  applyingPreset: boolean;
  presetsPending: boolean;
  presetsErrorMessage?: string;
  presets: readonly AdminUserPermissionPreset[];
  batchPresetId: string;
  batchError: string;
  batchStatusError: string;
  onChangeBatchPresetId: (presetId: string) => void;
  onConfirmBatchStatus: (isDisabled: boolean) => void;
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
  presetsPending,
  presetsErrorMessage,
  presets,
  batchPresetId,
  batchError,
  batchStatusError,
  onChangeBatchPresetId,
  onConfirmBatchStatus,
  onOpenCopyPreference,
  onOpenCopyPermission,
  onConfirmBatchPreset,
  onClearSelection,
}: UserSelectionBarProps) {
  const controlsDisabled = batchActionPending || anyCopyDialogOpen;
  const presetValid = Boolean(batchPresetId) && presets.some((preset) => preset.id === batchPresetId);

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
      {presetsErrorMessage ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>角色预设加载失败：{presetsErrorMessage}</p> : null}
      {batchError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量应用失败：{batchError}</p> : null}
      {batchStatusError ? <p className="lux-error-copy" role="alert" style={{ flexBasis: "100%" }}>批量状态更新失败：{batchStatusError}</p> : null}
    </section>
  );
}
