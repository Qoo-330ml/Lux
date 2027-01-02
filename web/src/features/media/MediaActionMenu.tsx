import { Download, Ellipsis, Image as ImageIcon, Lock, MessageSquareText, Pencil, RefreshCw, ScanLine, ScanSearch, Split, Subtitles, Trash2, Unlock, X } from "lucide-react";
import { QueryClientContext } from "@tanstack/react-query";
import { createPortal } from "react-dom";
import { useCallback, useContext, useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import type { MediaItem, MetadataRefreshMode } from "../../lib/api/types";
import { imageUrl } from "../../lib/media/display";
import { useItemMetadataRefreshMode } from "./useItemMetadataRefreshMode";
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
  onRefreshMetadata?: (mode?: MetadataRefreshMode) => void;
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
  const maxTop = Math.max(edge, viewport.height - menu.height - edge);
  const top = below + menu.height + edge <= viewport.height || above < edge
    ? Math.min(Math.max(edge, below), maxTop)
    : Math.min(Math.max(edge, above), maxTop);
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
  const maxTop = Math.max(edge, viewport.height - menu.height - edge);
  const top = below + menu.height + edge <= viewport.height || above < edge
    ? Math.min(Math.max(edge, below), maxTop)
    : Math.min(Math.max(edge, above), maxTop);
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
  const openFocusRef = useRef<"first" | "last" | null>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);

  const restoreFocusToTrigger = useCallback((usePreviousForContext: boolean) => {
    const target = usePreviousForContext && previousFocusRef.current?.isConnected
      ? previousFocusRef.current
      : triggerRef.current;
    previousFocusRef.current = null;
    if (target?.isConnected) {
      target.focus();
    }
  }, []);

  const closeMenu = useCallback((restoreFocus: boolean) => {
    const wasContextMenu = anchorPoint !== null;
    openFocusRef.current = null;
    setOpen(false);
    setAnchorPoint(null);
    if (restoreFocus) {
      restoreFocusToTrigger(wasContextMenu);
    } else {
      previousFocusRef.current = null;
    }
  }, [anchorPoint, restoreFocusToTrigger]);

  const { menuRef, position: menuPosition } = usePopoverPosition({
    open,
    repositionKey: anchorPoint ? `${anchorPoint.x},${anchorPoint.y}` : "trigger",
    onClose: (reason) => {
      closeMenu(reason === "escape");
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

  const getMenuItems = useCallback(() => {
    const menu = menuRef.current;
    if (!menu) return [];
    return [...menu.querySelectorAll<HTMLElement>('[role="menuitem"]')]
      .filter((element) => !("disabled" in element && (element as HTMLButtonElement).disabled)
        && element.getAttribute("aria-disabled") !== "true");
  }, [menuRef]);

  const focusMenuItem = useCallback((position: "first" | "last") => {
    const items = getMenuItems();
    if (!items.length) return;
    const target = position === "first" ? items[0] : items[items.length - 1];
    target?.focus();
  }, [getMenuItems]);

  const runMenuAction = useCallback((action: () => void) => {
    closeMenu(true);
    action();
  }, [closeMenu]);

  useEffect(() => {
    if (!open || !openFocusRef.current) return;
    const target = openFocusRef.current;
    openFocusRef.current = null;
    focusMenuItem(target);
  }, [focusMenuItem, open]);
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
  const posterUrl = imageUrl(item, "poster");
  const downloadUrl = mediaDownloadUrl(item, sourceId);
  const hasQueryClient = Boolean(useContext(QueryClientContext));

  useEffect(() => {
    if (!contextPoint || isFolder || !hasAnyAction) return;
    previousFocusRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setAnchorPoint(contextPoint);
    setOpen(true);
  }, [contextPoint, hasAnyAction, isFolder]);

  function handleTriggerKeyDown(event: ReactKeyboardEvent<HTMLButtonElement>) {
    if (event.key === "ArrowDown") {
      event.preventDefault();
      if (open) {
        focusMenuItem("first");
      } else {
        previousFocusRef.current = triggerRef.current;
        openFocusRef.current = "first";
        setAnchorPoint(null);
        setOpen(true);
      }
      return;
    }
    if (event.key === "ArrowUp") {
      event.preventDefault();
      if (open) {
        focusMenuItem("last");
      } else {
        previousFocusRef.current = triggerRef.current;
        openFocusRef.current = "last";
        setAnchorPoint(null);
        setOpen(true);
      }
      return;
    }
    if (open && event.key === "Home") {
      event.preventDefault();
      focusMenuItem("first");
      return;
    }
    if (open && event.key === "End") {
      event.preventDefault();
      focusMenuItem("last");
      return;
    }
    if (!open && (event.key === "Enter" || event.key === " ")) {
      previousFocusRef.current = triggerRef.current;
      openFocusRef.current = "first";
    }
  }

  function handleMenuKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    if (event.key === "Tab") {
      closeMenu(false);
      return;
    }
    if (!["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) return;
    const items = getMenuItems();
    if (!items.length) return;
    event.preventDefault();
    const currentIndex = items.findIndex((element) => element === document.activeElement);
    let nextIndex = 0;
    if (event.key === "Home") {
      nextIndex = 0;
    } else if (event.key === "End") {
      nextIndex = items.length - 1;
    } else if (event.key === "ArrowDown") {
      nextIndex = currentIndex >= 0 ? (currentIndex + 1) % items.length : 0;
    } else if (event.key === "ArrowUp") {
      nextIndex = currentIndex >= 0 ? (currentIndex - 1 + items.length) % items.length : items.length - 1;
    }
    items[nextIndex]?.focus();
  }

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
        onKeyDown={handleTriggerKeyDown}
        onClick={(event) => {
          event.preventDefault();
          event.stopPropagation();
          setAnchorPoint(null);
          setOpen((value) => {
            if (value) {
              openFocusRef.current = null;
              return false;
            }
            previousFocusRef.current = triggerRef.current;
            return true;
          });
        }}
      >
        <span className="lux-media-actions-trigger-icon" aria-hidden="true">{open ? <X size={18} /> : <Ellipsis size={19} />}</span>
        {showLabel ? <span className="lux-media-actions-trigger-label">更多</span> : null}
      </button>
      {open ? createPortal(
        <div ref={menuRef} className="lux-media-action-menu" role="menu" aria-label={`${title} 操作`} style={{ left: menuPosition.left, top: menuPosition.top, position: "fixed" }} onKeyDown={handleMenuKeyDown}>
          <div className="lux-media-action-menu-heading">
            {posterUrl ? <img src={posterUrl} alt="" /> : <span aria-hidden="true">{title.slice(0, 1)}</span>}
            <div>
              <strong>{title}</strong>
              {item.productionYear ? <small>{item.productionYear}</small> : null}
            </div>
          </div>
          {showDownload ? (
            <a className="lux-media-action" data-action="download" role="menuitem" href={downloadUrl} download onClick={() => closeMenu(true)}>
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
              onClick={() => runMenuAction(onEditMetadata)}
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
              onClick={() => runMenuAction(onEditImages)}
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
              onClick={() => runMenuAction(onEditSubtitles)}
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
              onClick={() => runMenuAction(onScrapeDanmaku)}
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
              onClick={() => runMenuAction(onDelete)}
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
              onClick={() => runMenuAction(onIdentify)}
            >
              <ScanSearch size={17} aria-hidden="true" />
              <span>元数据匹配</span>
            </button>
          ) : null}
          {onRefreshMetadata && !isVideo ? (
            hasQueryClient && refreshMode === undefined ? (
              <LazyRefreshMetadataMenuItem
                item={item}
                onTrigger={(mode) => runMenuAction(() => onRefreshMetadata(mode))}
              />
            ) : (
              <RefreshMetadataMenuButton
                refreshMode={refreshMode}
                onClick={() => runMenuAction(() => onRefreshMetadata(refreshMode))}
              />
            )
          ) : null}
          {onScanFolder ? (
            <button
              className="lux-media-action"
              data-action="scan-folder"
              type="button"
              role="menuitem"
              onClick={() => runMenuAction(onScanFolder)}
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
              onClick={() => runMenuAction(onLockMetadata)}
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
              onClick={() => runMenuAction(onUnlockMetadata)}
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
              onClick={() => runMenuAction(onManageMergeSources)}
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

function LazyRefreshMetadataMenuItem({
  item,
  onTrigger,
}: {
  item: MediaItem;
  onTrigger: (mode?: MetadataRefreshMode) => void;
}) {
  const resolvedMode = useItemMetadataRefreshMode(item, true);
  return (
    <RefreshMetadataMenuButton
      refreshMode={resolvedMode}
      onClick={() => onTrigger(resolvedMode)}
    />
  );
}

function RefreshMetadataMenuButton({
  refreshMode,
  onClick,
}: {
  refreshMode?: MetadataRefreshMode;
  onClick: () => void;
}) {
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

  return (
    <button
      className="lux-media-action"
      data-action="refresh-metadata"
      type="button"
      role="menuitem"
      title={refreshTitle}
      onClick={onClick}
    >
      <RefreshCw size={17} aria-hidden="true" />
      <span>{refreshLabel}</span>
    </button>
  );
}
