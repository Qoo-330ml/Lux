import { LuxButton } from "../../components/ui";

type LibrarySelectionToolbarProps = {
  selectionMode: boolean;
  selectedCount: number;
  confirmNotice?: string;
  confirmErrorMessage?: string;
  canMergeSelectedItems: boolean;
  allSelectedPending: boolean;
  mergePending: boolean;
  confirmPending: boolean;
  onOpenMerge: () => void;
  onConfirmMetadata: () => void;
  onExitSelectionMode: () => void;
};

export function LibrarySelectionToolbar({
  selectionMode,
  selectedCount,
  confirmNotice,
  confirmErrorMessage,
  canMergeSelectedItems,
  allSelectedPending,
  mergePending,
  confirmPending,
  onOpenMerge,
  onConfirmMetadata,
  onExitSelectionMode,
}: LibrarySelectionToolbarProps) {
  return (
    <div className="lux-library-selection-toolbar" aria-label="媒体库批量操作">
      <div className="lux-library-selection-status">
        {selectionMode ? (
          <>
            <span>多选模式</span>
            <strong>{selectedCount > 0 ? `已选 ${selectedCount} 项` : "点击海报勾选条目"}</strong>
          </>
        ) : null}
        {confirmNotice ? <span className="lux-muted-copy" role="status">{confirmNotice}</span> : null}
        {confirmErrorMessage ? <span className="lux-error-copy" role="alert">{confirmErrorMessage}</span> : null}
      </div>
      {selectionMode ? (
        <div className="lux-library-selection-actions">
          {canMergeSelectedItems ? (
            <LuxButton
              tone="primary"
              size="compact"
              type="button"
              data-action="merge-items"
              disabled={mergePending}
              onClick={onOpenMerge}
            >
              {mergePending ? "合并中…" : "合并为其他版本"}
            </LuxButton>
          ) : null}
          {allSelectedPending ? (
            <LuxButton
              tone="primary"
              size="compact"
              type="button"
              data-action="batch-confirm-metadata"
              disabled={confirmPending}
              onClick={onConfirmMetadata}
            >
              {confirmPending ? "确认中…" : "批量确认"}
            </LuxButton>
          ) : null}
          <LuxButton tone="secondary" size="compact" type="button" onClick={onExitSelectionMode}>
            退出多选
          </LuxButton>
        </div>
      ) : null}
    </div>
  );
}
