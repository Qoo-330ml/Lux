import { Download, Ellipsis, Image as ImageIcon, Lock, MessageSquareText, Pencil, RefreshCw, ScanLine, ScanSearch, Split, Subtitles, Trash2, Unlock, X } from "lucide-react";
import { createPortal } from "react-dom";
import { useEffect, useRef, useState } from "react";
import type { MediaItem, MetadataRefreshMode } from "../../lib/api/types";
import { usePopoverPosition } from "./usePopoverPosition";

type MediaActionMenuProps = {
  item: MediaItem;
  canDownload?: boolean;
  onEditMetadata?: () => void;
  onEditImages?: () => void;
  onEditSubtitles?: () => void;
  onScrapeDanmaku?: () => void;
  onDelete?: () => void;
  onIdentify?: () => void;
  onLockMetadata?: () => void;
  onUnlockMetadata?: () => void;
  onRefreshMetadata?: () => void;
  refreshMode?: MetadataRefreshMode;
  onScanFolder?: () => void;
  onManageMergeSources?: () => void;
  mergeSourceCount?: number;
  className?: string;
  sourceId?: string;
  showLabel?: boolean;
  contextPoint?: { x: number; y: number } | null;
};

type MediaActionRect = Pick<DOMRect, "top" | "bottom" | "left" | "right">;
type MediaActionSize = Pick<DOMRect, "width" | "height">;
type MediaViewport = Pick<DOMRect, "width" | "height">;

const NON_MEDIA_ITEM_TYPES = new Set(["SEASON", "BOX_SET", "FOLDER"]);
const NON_DOWNLOADABLE_ITEM_TYPES = new Set(["SERIES", "SEASON", "BOX_SET", "FOLDER"]);

export function positionMediaActionMenu(
  trigger: MediaActionRect,
  menu: MediaActionSize,
  viewport: MediaViewport,
) {
  const edge = 16;
  const gap = 8;
  const left = Math.min(
    Math.max(edge, trigger.right - menu.width),
    Math.max(edge, viewport.width - menu.width - edge),
  );
  const below = trigger.bottom + gap;
  const above = trigger.top - menu.height - gap;
  const top = below + menu.height + edge <= viewport.height || above < edge
    ? Math.min(below, Math.max(edge, viewport.height - menu.height - edge))
    : Math.max(edge, above);
  return { left, top };
}

export function positionMediaActionMenuAtPoint(
  point: { x: number; y: number },
  menu: MediaActionSize,
  viewport: MediaViewport,
) {
  const edge = 16;
  const gap = 8;
  const left = Math.min(Math.max(edge, point.x), Math.max(edge, viewport.width - menu.width - edge));
  const below = point.y + gap;
  const above = point.y - menu.height - gap;
  const top = below + menu.height + edge <= viewport.height || above < edge
    ? Math.min(below, Math.max(edge, viewport.height - menu.height - edge))
    : Math.max(edge, above);
  return { left, top };
}

export function mediaDownloadUrl(item: MediaItem, sourceId?: string) {
  const source = sourceId
    ? item.mediaSources?.find((entry) => entry.id === sourceId)
    : item.mediaSources?.find((entry) => entry.isDefault) ?? item.mediaSources?.[0];
  const query = source ? `?sourceId=${encodeURIComponent(source.id)}` : "";
  return `/api/v1/items/${encodeURIComponent(item.id)}/download${query}`;
}

function canDeleteMediaSource(item: MediaItem) {
  return !NON_MEDIA_ITEM_TYPES.has(item.itemType ?? "");
}

export function MediaActionMenu({ item, canDownload = true, onEditMetadata, onEditImages, onEditSubtitles, onScrapeDanmaku, onDelete, onIdentify, onLockMetadata, onUnlockMetadata, onRefreshMetadata, refreshMode, onScanFolder, onManageMergeSources, mergeSourceCount, className = "", sourceId, showLabel = false, contextPoint = null }: MediaActionMenuProps) {
  const [open, setOpen] = useState(false);
  const [anchorPoint, setAnchorPoint] = useState<{ x: number; y: number } | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const { menuRef, position: menuPosition } = usePopoverPosition({
    open,
    repositionKey: anchorPoint ? `${anchorPoint.x},${anchorPoint.y}` : "trigger",
    onClose: () => {
      setOpen(false);
      setAnchorPoint(null);
    },
    isInside: (target) => Boolean(rootRef.current?.contains(target)),
    fallbackMenuSize: { width: 246, height: 360 },
    getPosition: (menu, viewport) => {
      if (anchorPoint) return positionMediaActionMenuAtPoint(anchorPoint, menu, viewport);
      const trigger = triggerRef.current?.getBoundingClientRect();
      return trigger
        ? positionMediaActionMenu(trigger, menu, viewport)
        : { left: 16, top: 16 };
    },
  });
  const title = item.title || item.name || "媒体";
  const isFolder = item.itemType === "FOLDER";
  const isVideo = item.itemType === "VIDEO";
  const showDownload = canDownload && !NON_DOWNLOADABLE_ITEM_TYPES.has(item.itemType ?? "");
  const showScrapeDanmaku = Boolean(onScrapeDanmaku && (item.itemType === "MOVIE" || item.itemType === "EPISODE"));
  const showDelete = Boolean(onDelete && canDeleteMediaSource(item));
  const showIdentify = Boolean(onIdentify && !isVideo);
  const showRefreshMetadata = Boolean(onRefreshMetadata && !isVideo);
  const hasAnyAction = showDownload
    || Boolean(onEditMetadata)
    || Boolean(onEditImages)
    || Boolean(onEditSubtitles)
    || showScrapeDanmaku
    || showDelete
    || showIdentify
    || showRefreshMetadata
    || Boolean(onScanFolder)
    || Boolean(onLockMetadata)
    || Boolean(onUnlockMetadata)
    || Boolean(onManageMergeSources);
  const posterUrl = item.imageTags?.poster
    ? `/api/v1/items/${encodeURIComponent(item.id)}/images/poster`
    : undefined;
  const downloadUrl = mediaDownloadUrl(item, sourceId);
  const refreshLabel = refreshMode === "FULL_REFRESH"
    ? "全量刷新元数据"
    : refreshMode === "FILL_MISSING"
      ? "补全缺失元数据"
      : "刷新元数据";
  const refreshTitle = refreshMode === "FULL_REFRESH"
    ? "重新获取并覆盖未锁定的元数据和图片"
    : refreshMode === "FILL_MISSING"
      ? "只补全缺失的元数据和图片"
      : undefined;

  useEffect(() => {
    if (!contextPoint || isFolder || !hasAnyAction) return;
    setAnchorPoint(contextPoint);
    setOpen(true);
  }, [contextPoint, hasAnyAction, isFolder]);

  if (isFolder || !hasAnyAction) return null;

  return (
    <div ref={rootRef} className={`lux-media-actions ${className}`.trim()}>
      <button
        ref={triggerRef}
        className="lux-media-actions-trigger"
        type="button"
        aria-label={showLabel ? "更多" : `打开 ${title} 操作菜单`}
        aria-haspopup="menu"
        aria-expanded={open}
        onClick={(event) => {
          event.preventDefault();
          event.stopPropagation();
          setAnchorPoint(null);
          setOpen((value) => !value);
        }}
      >
        <span className="lux-media-actions-trigger-icon" aria-hidden="true">{open ? <X size={18} /> : <Ellipsis size={19} />}</span>
        {showLabel ? <span className="lux-media-actions-trigger-label">更多</span> : null}
      </button>
      {open ? createPortal(
        <div ref={menuRef} className="lux-media-action-menu" role="menu" aria-label={`${title} 操作`} style={{ left: menuPosition.left, top: menuPosition.top, position: "fixed" }}>
          <div className="lux-media-action-menu-heading">
            {posterUrl ? <img src={posterUrl} alt="" /> : <span aria-hidden="true">{title.slice(0, 1)}</span>}
            <div>
              <strong>{title}</strong>
              {item.productionYear ? <small>{item.productionYear}</small> : null}
            </div>
          </div>
          {showDownload ? (
            <a className="lux-media-action" data-action="download" role="menuitem" href={downloadUrl} download onClick={() => setOpen(false)}>
              <Download size={17} aria-hidden="true" />
              <span>下载</span>
            </a>
          ) : null}
          {onEditMetadata ? (
            <button
              className="lux-media-action"
              data-action="edit-metadata"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onEditMetadata();
              }}
            >
              <Pencil size={17} aria-hidden="true" />
              <span>编辑元数据</span>
            </button>
          ) : null}
          {onEditImages ? (
            <button
              className="lux-media-action"
              data-action="edit-images"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onEditImages();
              }}
            >
              <ImageIcon size={17} aria-hidden="true" />
              <span>编辑图像</span>
            </button>
          ) : null}
          {onEditSubtitles ? (
            <button
              className="lux-media-action"
              data-action="edit-subtitles"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onEditSubtitles();
              }}
            >
              <Subtitles size={17} aria-hidden="true" />
              <span>编辑字幕</span>
            </button>
          ) : null}
          {onScrapeDanmaku && (item.itemType === "MOVIE" || item.itemType === "EPISODE") ? (
            <button
              className="lux-media-action"
              data-action="scrape-danmaku"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onScrapeDanmaku();
              }}
            >
              <MessageSquareText size={17} aria-hidden="true" />
              <span>刮削弹幕</span>
            </button>
          ) : null}
          {onDelete && canDeleteMediaSource(item) ? (
            <button
              className="lux-media-action lux-media-action-danger"
              data-action="delete"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onDelete();
              }}
            >
              <Trash2 size={17} aria-hidden="true" />
              <span>删除</span>
            </button>
          ) : null}
          {onIdentify && !isVideo ? (
            <button
              className="lux-media-action"
              data-action="identify"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onIdentify();
              }}
            >
              <ScanSearch size={17} aria-hidden="true" />
              <span>元数据匹配</span>
            </button>
          ) : null}
          {onRefreshMetadata && !isVideo ? (
            <button
              className="lux-media-action"
              data-action="refresh-metadata"
              type="button"
              role="menuitem"
              title={refreshTitle}
              onClick={() => {
                setOpen(false);
                onRefreshMetadata();
              }}
            >
              <RefreshCw size={17} aria-hidden="true" />
              <span>{refreshLabel}</span>
            </button>
          ) : null}
          {onScanFolder ? (
            <button
              className="lux-media-action"
              data-action="scan-folder"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onScanFolder();
              }}
            >
              <ScanLine size={17} aria-hidden="true" />
              <span>扫描所在文件夹</span>
            </button>
          ) : null}
          {onLockMetadata ? (
            <button
              className="lux-media-action"
              data-action="lock-metadata"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onLockMetadata();
              }}
            >
              <Lock size={17} aria-hidden="true" />
              <span>锁定元数据</span>
            </button>
          ) : null}
          {onUnlockMetadata ? (
            <button
              className="lux-media-action"
              data-action="unlock-metadata"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onUnlockMetadata();
              }}
            >
              <Unlock size={17} aria-hidden="true" />
              <span>解锁元数据</span>
            </button>
          ) : null}
          {onManageMergeSources ? (
            <button
              className="lux-media-action"
              data-action="merge-sources"
              type="button"
              role="menuitem"
              onClick={() => {
                setOpen(false);
                onManageMergeSources();
              }}
            >
              <Split size={17} aria-hidden="true" />
              <span>{mergeSourceCount && mergeSourceCount > 0 ? `合并来源（${mergeSourceCount}）` : "合并来源"}</span>
            </button>
          ) : null}
        </div>,
        document.body,
      ) : null}
    </div>
  );
}
