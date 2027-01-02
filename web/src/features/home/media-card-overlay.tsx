import { memo, type ReactNode } from "react";
import type { MediaItem, MetadataRefreshMode } from "../../lib/api/types";
import { MediaActionMenu } from "../media/MediaActionMenu";
import type { MediaCardEditor } from "./media-card-editors";
import { mediaTitle } from "../../lib/media/display";

const SUBTITLE_EDITABLE_ITEM_TYPES = new Set(["MOVIE", "EPISODE", "VIDEO"]);

type MediaCardOverlayProps = {
  item: MediaItem;
  selectionMode: boolean;
  selected: boolean;
  readOnly: boolean;
  canManageMedia?: boolean;
  canDownload?: boolean;
  children: ReactNode;
  artOverlay?: ReactNode;
  onSelectionChange?: (itemId: string, selected: boolean) => void;
  onEditorChange: (editor: MediaCardEditor) => void;
  onScrapeDanmaku: () => void;
  contextPoint?: { x: number; y: number } | null;
  onDelete: () => void;
  onRefreshMetadata: (mode?: MetadataRefreshMode) => void;
  refreshMode?: MetadataRefreshMode;
  onScanFolder: () => void;
  onLockMetadata: () => void;
  onUnlockMetadata: () => void;
};

export const MediaCardOverlay = memo(function MediaCardOverlay({
  item,
  selectionMode,
  selected,
  readOnly,
  canManageMedia = true,
  canDownload = true,
  children,
  artOverlay,
  onSelectionChange,
  onEditorChange,
  onScrapeDanmaku,
  contextPoint,
  onDelete,
  onRefreshMetadata,
  refreshMode,
  onScanFolder,
  onLockMetadata,
  onUnlockMetadata,
}: MediaCardOverlayProps) {
  const canInteract = !readOnly && item.itemType !== "FOLDER";
  const canEditSubtitles = canManageMedia && SUBTITLE_EDITABLE_ITEM_TYPES.has(item.itemType ?? "");
  return (
    <div className="lux-media-art-shell">
      {selectionMode && canInteract ? (
        <label className="lux-media-selection-control">
          <input className="lux-media-selection-checkbox" type="checkbox" aria-label={`选择 ${mediaTitle(item)}`} checked={selected} onChange={(event) => onSelectionChange?.(item.id, event.target.checked)} onClick={(event) => event.stopPropagation()} />
          <span aria-hidden="true" />
        </label>
      ) : null}
      {children}
      {artOverlay}
      {canInteract ? (
        <MediaActionMenu
          item={item}
          canDownload={canDownload}
          contextPoint={contextPoint}
          onEditMetadata={canManageMedia ? () => onEditorChange("metadata") : undefined}
          onEditImages={canManageMedia ? () => onEditorChange("images") : undefined}
          onEditSubtitles={canEditSubtitles ? () => onEditorChange("subtitles") : undefined}
          onScrapeDanmaku={canManageMedia ? onScrapeDanmaku : undefined}
          onIdentify={canManageMedia ? () => onEditorChange("identify") : undefined}
          onDelete={canManageMedia ? onDelete : undefined}
          onRefreshMetadata={canManageMedia ? onRefreshMetadata : undefined}
          refreshMode={refreshMode}
          onScanFolder={canManageMedia ? onScanFolder : undefined}
          onLockMetadata={canManageMedia ? onLockMetadata : undefined}
          onUnlockMetadata={canManageMedia ? onUnlockMetadata : undefined}
        />
      ) : null}
    </div>
  );
});
