import { memo, type ReactNode } from "react";
import type { MediaItem, MetadataRefreshMode } from "../../lib/api/types";
import { MediaActionMenu } from "../media/MediaActionMenu";
import type { MediaCardEditor } from "./media-card-editors";
import { mediaTitle } from "../../lib/media/display";

type MediaCardOverlayProps = {
  item: MediaItem;
  selectionMode: boolean;
  selected: boolean;
  readOnly: boolean;
  children: ReactNode;
  artOverlay?: ReactNode;
  onSelectionChange?: (itemId: string, selected: boolean) => void;
  onEditorChange: (editor: MediaCardEditor) => void;
  onScrapeDanmaku: () => void;
  contextPoint?: { x: number; y: number } | null;
  onDelete: () => void;
  onRefreshMetadata: () => void;
  refreshMode?: MetadataRefreshMode;
  onScanFolder: () => void;
  onLockMetadata: () => void;
  onUnlockMetadata: () => void;
};

export const MediaCardOverlay = memo(function MediaCardOverlay({ item, selectionMode, selected, readOnly, children, artOverlay, onSelectionChange, onEditorChange, onScrapeDanmaku, contextPoint, ...actions }: MediaCardOverlayProps) {
  const canInteract = !readOnly && item.itemType !== "FOLDER";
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
      {canInteract ? <MediaActionMenu item={item} contextPoint={contextPoint} onEditMetadata={() => onEditorChange("metadata")} onEditImages={() => onEditorChange("images")} onEditSubtitles={() => onEditorChange("subtitles")} onScrapeDanmaku={onScrapeDanmaku} onIdentify={() => onEditorChange("identify")} {...actions} /> : null}
    </div>
  );
});
