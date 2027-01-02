import { ChevronRight, Database, MessageSquareText, MoreHorizontal, Play, ScanLine, ScanSearch, X } from "lucide-react";
import { QueryClientContext, useQuery, type QueryClient } from "@tanstack/react-query";
import { createPortal } from "react-dom";
import { Link } from "react-router-dom";
import { memo, useCallback, useContext, useMemo, useRef, useState, useSyncExternalStore, type CSSProperties, type MouseEvent, type ReactNode } from "react";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../../lib/api/types";
import type { AuthSession, Library, MediaItem } from "../../lib/api/types";
import { MediaCardEditors } from "./media-card-editors";
import { MediaCardVisual, MediaCardCopy } from "./media-card-visual";
import { useImageVariants } from "../../lib/media/image-variants";
import { MediaCardOverlay } from "./media-card-overlay";
import { useItemMetadataRefreshMode } from "../media/useItemMetadataRefreshMode";
import { positionMediaActionMenuAtPoint } from "../media/MediaActionMenu";
import { usePopoverPosition } from "../media/usePopoverPosition";
import { useLibraryGridKeepAlive } from "../library/LibraryGrid";
import { useTouchLongPress } from "../../lib/hooks/useTouchLongPress";
import type { MediaCardEditor } from "./media-card-editors";
import { EpisodeCount, MediaPlaceholder, Rating, episodeTitle, imageUrl, mediaTitle, mediaTypeLabel, playbackProgress, playbackPositionTicks, remainingRuntimeLabel } from "../../lib/media/display";
export { EpisodeCount, Rating, episodeTitle, imageUrl, mediaTitle, mediaTypeLabel, playbackPositionTicks, playbackProgress, posterUrlWithFallback, remainingRuntimeLabel, runtimeLabel } from "../../lib/media/display";

const NON_DOWNLOADABLE_ITEM_TYPES = new Set(["SERIES", "SEASON", "BOX_SET", "FOLDER"]);

export const MediaCard = memo(function MediaCard({ item, landscape = false, metadataAttention = false, detailSearch, selectionMode = false, selected = false, folderHref, detailHref: detailHrefOverride, readOnly = false, artOverlay, onSelectionChange }: { item: MediaItem; landscape?: boolean; metadataAttention?: boolean; detailSearch?: string; selectionMode?: boolean; selected?: boolean; folderHref?: string; detailHref?: string; readOnly?: boolean; artOverlay?: ReactNode; onSelectionChange?: (itemId: string, selected: boolean) => void }) {
  const queryClient = useContext(QueryClientContext);
  const session = useQuery({
    queryKey: queryKeys.me,
    queryFn: () => api.me(),
    enabled: false,
  });
  const currentUser = session.data?.user;
  const canManageMedia = currentUser ? currentUser.canManageServer === true : true;
  const canDownloadMedia = currentUser ? currentUser.canDownload !== false : true;
  const hasContextMenuActions = canManageMedia
    || (canDownloadMedia && !NON_DOWNLOADABLE_ITEM_TYPES.has(item.itemType ?? ""));
  const metadataRefreshMode = useItemMetadataRefreshMode(item, !readOnly && canManageMedia);
  const [editor, setEditor] = useState<MediaCardEditor>();
  const [contextPoint, setContextPoint] = useState<{ x: number; y: number } | null>(null);
  const [actionError, setActionError] = useState<string>();
  const [actionNotice, setActionNotice] = useState<string>();
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [deleted, setDeleted] = useState(false);

  useLibraryGridKeepAlive(item.id, Boolean(editor) || deleteOpen);

  const setMetadataLock = useCallback(async (locked: boolean) => {
    setActionError(undefined);
    setActionNotice(undefined);
    try {
      await api.setItemMetadataLock(item.id, locked);
      setActionNotice(locked ? "已锁定元数据" : "已解锁元数据");
      void queryClient?.invalidateQueries({ queryKey: queryKeys.item(item.id) });
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : "元数据锁定状态更新失败，请重试。");
    }
  }, [item.id, queryClient]);

  const refreshMetadata = useCallback(async () => {
    setActionError(undefined);
    setActionNotice(undefined);
    try {
      await api.startItemMetadataRefresh(item.id, metadataRefreshMode ?? "FILL_MISSING");
      setActionNotice("刷新任务已提交");
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : "元数据刷新任务提交失败，请重试。");
    }
  }, [item.id, metadataRefreshMode]);

  const scanLibrary = useCallback(async () => {
    setActionError(undefined);
    setActionNotice(undefined);
    try {
      await api.startItemFolderScan(item.id);
      setActionNotice("所在文件夹扫描任务已提交");
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : "媒体库扫描任务提交失败，请重试。");
    }
  }, [item.id]);

  const detailHref = detailHrefOverride ?? (isGlobalCollection(item)
    ? `/collections/${encodeURIComponent(item.id)}`
    : `/items/${item.id}${detailSearch ?? ""}`);
  const openEditor = useCallback((next: MediaCardEditor) => setEditor(next), []);
  const openDanmaku = useCallback(() => setEditor("danmaku"), []);
  const openDeleteDialog = useCallback(() => setDeleteOpen(true), []);
  const closeEditor = useCallback(() => setEditor(undefined), []);
  const noteDanmakuSubmitted = useCallback(() => setActionNotice("弹幕匹配任务已提交，可在管理任务中查看进度。"), []);
  const closeDeleteDialog = useCallback(() => setDeleteOpen(false), []);
  const markDeleted = useCallback(() => setDeleted(true), []);
  const noteVersionDeleted = useCallback(() => setActionNotice("已删除默认视频版本"), []);
  const refresh = useCallback(() => void refreshMetadata(), [refreshMetadata]);
  const scan = useCallback(() => void scanLibrary(), [scanLibrary]);
  const lockMetadata = useCallback(() => void setMetadataLock(true), [setMetadataLock]);
  const unlockMetadata = useCallback(() => void setMetadataLock(false), [setMetadataLock]);
  const canTogglePosterSelection = selectionMode && !readOnly && item.itemType !== "FOLDER" && Boolean(onSelectionChange);
  const togglePosterSelection = useCallback(() => {
    onSelectionChange?.(item.id, !selected);
  }, [item.id, onSelectionChange, selected]);
  const visual = useMemo(
    () => (
      <MediaCardVisual
        item={item}
        landscape={landscape}
        href={item.itemType === "FOLDER" ? folderHref : detailHref}
        selectionToggle={canTogglePosterSelection ? { selected, onToggle: togglePosterSelection } : undefined}
      />
    ),
    [canTogglePosterSelection, detailHref, folderHref, item, landscape, selected, togglePosterSelection],
  );
  const canOpenContextMenu = !readOnly && item.itemType !== "FOLDER" && hasContextMenuActions;
  const openContextAtPoint = useCallback((point: { x: number; y: number }) => {
    setContextPoint({ x: point.x, y: point.y });
  }, []);
  const longPress = useTouchLongPress({
    enabled: canOpenContextMenu && !selectionMode,
    onLongPress: openContextAtPoint,
  });

  if (deleted) return null;

  function openContextMenu(event: MouseEvent<HTMLElement>) {
    if (!canOpenContextMenu) return;
    event.preventDefault();
    if (longPress.shouldSuppressContextMenu()) return;
    setContextPoint({ x: event.clientX, y: event.clientY });
  }

  return (
    <>
      <article
        className={[
          landscape ? "lux-media-card lux-media-card-landscape" : "lux-media-card",
          selected ? "is-selected" : "",
          longPress.isPressing ? "is-long-pressing" : "",
        ].filter(Boolean).join(" ")}
        onContextMenu={openContextMenu}
        {...longPress.handlers}
      >
        <MediaCardOverlay item={item} selectionMode={selectionMode} selected={selected} readOnly={readOnly} canManageMedia={canManageMedia} canDownload={canDownloadMedia} artOverlay={artOverlay} onSelectionChange={onSelectionChange} onEditorChange={openEditor} onScrapeDanmaku={openDanmaku} contextPoint={contextPoint} onDelete={openDeleteDialog} onRefreshMetadata={refresh} refreshMode={metadataRefreshMode} onScanFolder={scan} onLockMetadata={lockMetadata} onUnlockMetadata={unlockMetadata}>
          {visual}
        </MediaCardOverlay>
        <MediaCardCopy item={item} metadataAttention={metadataAttention} href={item.itemType === "FOLDER" ? folderHref : detailHref} />
        {actionNotice ? <p className="lux-muted-copy lux-card-action-error" role="status">{actionNotice}</p> : null}
        {actionError ? <p className="lux-editor-error lux-card-action-error" role="alert">{actionError}</p> : null}
      </article>
      <MediaCardEditors item={item} editor={editor} deleteOpen={deleteOpen} onClose={closeEditor} onDanmakuSubmitted={noteDanmakuSubmitted} onDeleteClose={closeDeleteDialog} onDeleted={markDeleted} onVersionDeleted={noteVersionDeleted} />
    </>
  );
});

function isGlobalCollection(item: MediaItem) {
  return item.itemType === "BOX_SET" && item.libraryId === GLOBAL_COLLECTION_LIBRARY_ID;
}

export function ContinueWatchingRail({
  items,
  total,
  onRemove,
  removingIds,
  removeError,
}: {
  items: MediaItem[];
  total?: number;
  onRemove?: (item: MediaItem) => void;
  removingIds?: ReadonlySet<string>;
  removeError?: string;
}) {
  if (!items.length) return null;
  const itemCount = total ?? items.length;
  return (
    <section className="lux-section" aria-labelledby="continue-watching-heading">
      <div className="lux-section-heading">
        <h2 id="continue-watching-heading">
          <Link className="lux-section-title-link" to="/history">
            <span>继续观看</span>
            <ChevronRight size={17} className="lux-section-title-chevron" aria-hidden="true" />
          </Link>
        </h2>
        <Link className="lux-section-action-link" to="/history" aria-label={`查看全部继续观看（${itemCount} 项）`}>
          <span>全部</span>
          <span className="lux-visually-hidden">{itemCount} 项</span>
          <ChevronRight size={14} aria-hidden="true" />
        </Link>
      </div>
      {removeError ? <p className="lux-editor-error" role="alert">{removeError}</p> : null}
      <HorizontalScrollRail className="lux-home-rail" ariaLabel="继续观看">
        <div className="lux-media-rail lux-continue-rail">
          {items.map((item) => (
            <ContinueWatchingCard
              item={item}
              key={item.id}
              onRemove={onRemove}
              removing={removingIds?.has(item.id) ?? false}
            />
          ))}
        </div>
      </HorizontalScrollRail>
    </section>
  );
}

function ContinueWatchingCard({
  item,
  onRemove,
  removing = false,
}: {
  item: MediaItem;
  onRemove?: (item: MediaItem) => void;
  removing?: boolean;
}) {
  const { enabled } = useImageVariants();
  const shellRef = useRef<HTMLDivElement>(null);
  const image = imageUrl(item, "fanart", enabled ? 360 : undefined)
    ?? imageUrl(item, "poster", enabled ? 360 : undefined);
  const [failedImageUrl, setFailedImageUrl] = useState<string | null>(null);
  const [menuAnchor, setMenuAnchor] = useState<{ x: number; y: number } | null>(null);
  const showImage = Boolean(image) && failedImageUrl !== image;
  const progress = playbackProgress(item);
  const remaining = remainingRuntimeLabel(item);
  const title = item.itemType === "EPISODE" && item.seriesName
    ? item.seriesName
    : mediaTitle(item);
  const subtitle = item.itemType === "EPISODE" && item.seriesName
    ? episodeTitle(item).replace(" · ", "·")
    : item.itemType === "MOVIE" && item.productionYear != null
      ? String(item.productionYear)
      : mediaTypeLabel(item.itemType);
  const recency = recentPlaybackLabel(item);
  const metaSummary = [subtitle, remaining ? `还剩 ${remaining}` : undefined].filter(Boolean).join(" · ");
  const accessibleLabel = `继续播放 ${title}，${subtitle}${remaining ? `，还剩 ${remaining}` : ""}${recency ? `，${recency}` : ""}`;
  const canOpenMenu = Boolean(onRemove);
  const menuOpen = menuAnchor !== null && canOpenMenu;

  const { menuRef, position: menuPosition } = usePopoverPosition({
    open: menuOpen,
    repositionKey: menuAnchor ? `${menuAnchor.x},${menuAnchor.y}` : "closed",
    onClose: () => setMenuAnchor(null),
    isInside: (target) => Boolean(shellRef.current?.contains(target)),
    closeOnResize: true,
    closeOnContextMenu: true,
    fallbackMenuSize: { width: 226, height: 120 },
    getPosition: (menu, viewport) => (
      menuAnchor
        ? positionMediaActionMenuAtPoint(menuAnchor, menu, viewport)
        : { left: 16, top: 16 }
    ),
  });

  const openMenuAtPoint = useCallback((point: { x: number; y: number }) => {
    setMenuAnchor({ x: point.x, y: point.y });
  }, []);

  const longPress = useTouchLongPress({
    enabled: canOpenMenu && !removing,
    onLongPress: openMenuAtPoint,
  });

  function handleContextMenu(event: MouseEvent<HTMLElement>) {
    if (!canOpenMenu) return;
    event.preventDefault();
    if (longPress.shouldSuppressContextMenu()) return;
    setMenuAnchor({ x: event.clientX, y: event.clientY });
  }

  return (
    <div
      ref={shellRef}
      className={[
        "lux-continue-card-shell",
        longPress.isPressing ? "is-long-pressing" : "",
      ].filter(Boolean).join(" ")}
      onContextMenu={handleContextMenu}
      {...longPress.handlers}
    >
      <Link className="lux-continue-card" to={`/items/${item.id}`} draggable={false} aria-label={accessibleLabel}>
        <div className="lux-media-art">
          {showImage ? (
            <img
              src={image}
              alt=""
              draggable={false}
              loading="lazy"
              decoding="async"
              onError={() => setFailedImageUrl(image ?? null)}
            />
          ) : <MediaPlaceholder item={item} />}
          {item.rating != null ? <Rating value={item.rating} placement="card" /> : null}
          <EpisodeCount item={item} />
          <span className="lux-media-hover-play" aria-hidden="true"><Play size={14} fill="currentColor" /></span>
          {progress > 0 && progress < 100 ? <span className="lux-progress"><span style={{ width: `${progress}%` }} /></span> : null}
        </div>
        <div className="lux-continue-copy">
          <strong>{title}</strong>
          <small className="lux-continue-context">{metaSummary || recency || subtitle}</small>
        </div>
      </Link>
      {onRemove ? (
        <button
          type="button"
          className="lux-continue-remove"
          aria-label={`从继续观看移除 ${title}`}
          title="从继续观看移除"
          disabled={removing}
          onClick={() => onRemove(item)}
        >
          <span className="lux-continue-remove-icon" aria-hidden="true"><X size={15} /></span>
        </button>
      ) : null}
      {menuOpen && onRemove ? createPortal(
        <div
          ref={menuRef}
          className="lux-media-action-menu lux-continue-action-menu"
          role="menu"
          aria-label={`${title} 操作`}
          onContextMenu={(event) => event.preventDefault()}
          style={{ left: menuPosition.left, top: menuPosition.top, position: "fixed" }}
        >
          <div className="lux-media-action-menu-heading">
            {showImage ? <img src={image} alt="" /> : <span aria-hidden="true"><Play size={14} /></span>}
            <div>
              <strong>{title}</strong>
              <small>{metaSummary || recency || subtitle}</small>
            </div>
          </div>
          <button
            type="button"
            role="menuitem"
            className="lux-media-action"
            data-continue-action="remove"
            disabled={removing}
            onClick={() => {
              setMenuAnchor(null);
              onRemove(item);
            }}
          >
            <X size={16} aria-hidden="true" />
            <span>从继续观看移除</span>
          </button>
        </div>,
        document.body,
      ) : null}
    </div>
  );
}

export function recentPlaybackLabel(item: MediaItem, now = Date.now()) {
  const isEpisode = item.itemType === "EPISODE";
  const position = playbackPositionTicks(item);
  const knownRuntime = remainingRuntimeLabel(item) !== undefined;
  const progress = playbackProgress(item);
  if (isEpisode && position <= 0) return "下一集在等你";
  if (progress >= 90) return "就差一点点了";
  if (knownRuntime && position > 0 && progress < 5) return "刚开了个头";

  const lastPlayedAt = item.userData?.lastPlayedAt;
  if (lastPlayedAt == null || !Number.isSafeInteger(lastPlayedAt) || lastPlayedAt <= 0) return undefined;
  const playedAt = new Date(lastPlayedAt * 1000);
  const elapsed = now - playedAt.getTime();
  if (!Number.isFinite(elapsed) || elapsed < 0) return undefined;

  const minute = 60_000;
  const hour = 60 * minute;
  if (elapsed < 5 * minute) return "刚刚还在看";
  if (elapsed < hour) {
    const minutes = Math.floor(elapsed / minute);
    return minutes >= 28 && minutes <= 32 ? "半小时前停下的" : `${minutes} 分钟前停下的`;
  }

  const today = new Date(now);
  const playedDay = Math.floor(Date.UTC(playedAt.getFullYear(), playedAt.getMonth(), playedAt.getDate()) / 86_400_000);
  const todayDay = Math.floor(Date.UTC(today.getFullYear(), today.getMonth(), today.getDate()) / 86_400_000);
  const daysAgo = todayDay - playedDay;
  const hours = playedAt.getHours();
  const verb = isEpisode ? "追到这里" : "看到这儿";
  if (daysAgo === 0) {
    if (elapsed < 6 * hour) return `${Math.floor(elapsed / hour)} 小时前停下的`;
    return `${hours >= 18 ? "今晚" : hours < 12 ? "今天上午" : "今天下午"}停在这里`;
  }
  if (daysAgo === 1) return `${hours >= 18 ? "昨晚" : hours < 12 ? "昨天上午" : "昨天下午"}${verb}`;
  if (daysAgo === 2) return `前天${verb}`;
  if (daysAgo < 7) return `${daysAgo} 天前停下的`;
  if (daysAgo < 30) return `搁置 ${Math.floor(daysAgo / 7)} 周了`;
  return "好久没看了";
}

export function MediaRail({ title, items, landscape = false, linkTo }: { title: string; items: MediaItem[]; landscape?: boolean; linkTo?: string }) {
  if (!items.length) return null;
  return (
    <section className="lux-section" aria-label={title}>
      <div className="lux-section-heading">
        <h2>
          {linkTo ? (
            <Link className="lux-section-title-link" to={linkTo}>
              <span>{title}</span>
              <ChevronRight size={17} className="lux-section-title-chevron" aria-hidden="true" />
            </Link>
          ) : title}
        </h2>
        {linkTo ? (
          <Link className="lux-section-action-link" to={linkTo}>
            全部
            <ChevronRight size={14} aria-hidden="true" />
          </Link>
        ) : (
          <span className="lux-section-meta-pill">{items.length} 项</span>
        )}
      </div>
      <HorizontalScrollRail className="lux-home-rail" ariaLabel={title}>
        <div className={landscape ? "lux-media-rail lux-media-rail-landscape" : "lux-media-rail"}>
          {items.map((item) => <MediaCard item={item} landscape={landscape} key={item.id} />)}
        </div>
      </HorizontalScrollRail>
    </section>
  );
}

type LibraryAction = "reidentify" | "scan" | "danmaku";

type LibraryMenuPosition = {
  left: number;
  top: number;
};

type LibraryContextAnchor = {
  offsetX: number;
  offsetY: number;
  fallback: LibraryMenuPosition;
};

export function positionLibraryActionMenu(
  point: { left: number; top: number },
  menu: { width: number; height: number },
  viewport: { width: number; height: number },
): LibraryMenuPosition {
  const edge = 12;
  const gap = 8;
  const maxLeft = Math.max(edge, viewport.width - menu.width - edge);
  const maxTop = Math.max(edge, viewport.height - menu.height - edge);
  const left = Math.min(Math.max(edge, point.left), maxLeft);
  const below = point.top + gap;
  const above = point.top - menu.height - gap;
  const top = below + menu.height + edge <= viewport.height || above < edge
    ? Math.min(Math.max(edge, below), maxTop)
    : Math.min(Math.max(edge, above), maxTop);
  return { left, top };
}

export function positionLibraryActionMenuForTrigger(
  trigger: Pick<DOMRect, "top" | "bottom" | "left" | "right">,
  menu: { width: number; height: number },
  viewport: { width: number; height: number },
): LibraryMenuPosition {
  const edge = 12;
  const gap = 8;
  const maxLeft = Math.max(edge, viewport.width - menu.width - edge);
  const maxTop = Math.max(edge, viewport.height - menu.height - edge);
  const left = Math.min(Math.max(edge, trigger.right - menu.width), maxLeft);
  const below = trigger.bottom + gap;
  const above = trigger.top - menu.height - gap;
  const top = below + menu.height + edge <= viewport.height || above < edge
    ? Math.min(Math.max(edge, below), maxTop)
    : Math.min(Math.max(edge, above), maxTop);
  return { left, top };
}

function libraryKindBadgeLabel(library: Library, isSystemCollection: boolean) {
  if (isSystemCollection) return "典藏合集";
  switch (library.kind) {
    case "MOVIE":
      return "电影";
    case "SERIES":
      return "剧集";
    case "HOMEVIDEOS":
      return "家庭视频";
    default:
      return "混合";
  }
}

function libraryMosaicMeta(library: Library, isSystemCollection: boolean) {
  if (isSystemCollection) {
    return { title: "合集", subtitle: "Collections", tone: "collection" };
  }
  switch (library.kind) {
    case "MOVIE":
      return { title: library.name, subtitle: "Cinema", tone: "movie" };
    case "SERIES":
      return { title: library.name, subtitle: "Series", tone: "series" };
    case "HOMEVIDEOS":
      return { title: library.name, subtitle: "Archive", tone: "home" };
    default:
      return { title: library.name, subtitle: "Library", tone: "mixed" };
  }
}

function useOptionalSessionUser(queryClient: QueryClient | undefined) {
  return useSyncExternalStore(
    (onStoreChange) => (queryClient ? queryClient.getQueryCache().subscribe(onStoreChange) : () => {}),
    () => queryClient?.getQueryData<AuthSession>(queryKeys.me)?.user,
    () => queryClient?.getQueryData<AuthSession>(queryKeys.me)?.user,
  );
}

export function LibraryCard({
  library,
  coverItems,
  onPrefetch,
  variant = "compact",
  subtitle,
}: {
  library: Library;
  coverItems?: MediaItem[];
  onPrefetch?: () => void;
  variant?: "compact" | "gallery";
  subtitle?: string;
}) {
  const queryClient = useContext(QueryClientContext);
  const currentUser = useOptionalSessionUser(queryClient);
  const canManageLibraries = currentUser ? currentUser.canManageServer === true : true;
  const isSystemCollection = library.id === GLOBAL_COLLECTION_LIBRARY_ID;
  const canOpenMenu = !isSystemCollection && canManageLibraries;
  const isGallery = variant === "gallery";
  const cardRef = useRef<HTMLElement>(null);
  const menuTriggerRef = useRef<HTMLButtonElement>(null);
  const [menuOpen, setMenuOpen] = useState(false);
  const [contextAnchor, setContextAnchor] = useState<LibraryContextAnchor | null>(null);
  const [failedCoverUrl, setFailedCoverUrl] = useState<string | null>(null);
  const [pendingAction, setPendingAction] = useState<LibraryAction>();
  const [actionNotice, setActionNotice] = useState<string>();
  const [actionError, setActionError] = useState<string>();

  const { menuRef, position: menuPosition } = usePopoverPosition({
    open: menuOpen && canOpenMenu,
    repositionKey: contextAnchor
      ? `ctx:${contextAnchor.fallback.left},${contextAnchor.fallback.top}`
      : "trigger",
    onClose: (reason) => {
      setMenuOpen(false);
      setContextAnchor(null);
      if (reason === "escape") {
        menuTriggerRef.current?.focus();
      }
    },
    isInside: (target) => Boolean(cardRef.current?.contains(target)),
    closeOnResize: true,
    closeOnContextMenu: true,
    fallbackMenuSize: { width: 240, height: 160 },
    getPosition: (menu, viewport) => {
      if (contextAnchor) {
        const cardRect = cardRef.current?.getBoundingClientRect();
        const point = cardRect
          ? { left: cardRect.left + contextAnchor.offsetX, top: cardRect.top + contextAnchor.offsetY }
          : contextAnchor.fallback;
        return positionLibraryActionMenu(point, menu, viewport);
      }
      const triggerRect = menuTriggerRef.current?.getBoundingClientRect();
      return triggerRect
        ? positionLibraryActionMenuForTrigger(triggerRect, menu, viewport)
        : { left: 12, top: 12 };
    },
  });

  const openContextMenuAt = useCallback((clientX: number, clientY: number) => {
    setActionError(undefined);
    setActionNotice(undefined);
    const cardRect = cardRef.current?.getBoundingClientRect();
    setContextAnchor({
      offsetX: cardRect ? clientX - cardRect.left : clientX,
      offsetY: cardRect ? clientY - cardRect.top : clientY,
      fallback: { left: clientX, top: clientY },
    });
    setMenuOpen(true);
  }, []);

  const longPress = useTouchLongPress({
    enabled: canOpenMenu,
    onLongPress: ({ x, y }) => openContextMenuAt(x, y),
  });

  function handleContextMenu(event: MouseEvent<HTMLElement>) {
    if (!canOpenMenu) return;
    event.preventDefault();
    if (longPress.shouldSuppressContextMenu()) return;
    openContextMenuAt(event.clientX, event.clientY);
  }

  function handleTriggerClick(event: MouseEvent<HTMLButtonElement>) {
    event.preventDefault();
    event.stopPropagation();
    if (!canOpenMenu) return;
    if (menuOpen) {
      setMenuOpen(false);
      setContextAnchor(null);
      return;
    }
    setActionError(undefined);
    setActionNotice(undefined);
    setContextAnchor(null);
    setMenuOpen(true);
  }

  async function runAction(action: LibraryAction) {
    setPendingAction(action);
    setActionError(undefined);
    setActionNotice(undefined);
    setMenuOpen(false);
    try {
      if (action === "reidentify") {
        const task = await api.startLibraryMetadataReidentify(library.id);
        setActionNotice(`整库元数据匹配任务已提交 · ${task.totalCount} 项，单个后台任务处理中`);
      } else if (action === "danmaku") {
        const task = await api.startLibraryDanmakuMatch(library.id, { overwrite: false });
        setActionNotice(`整库弹幕匹配任务已提交 · ${task.job.totalCount} 项`);
      } else {
        await api.startAdminScan(library.id);
        setActionNotice("扫描媒体库文件任务已提交");
      }
      void queryClient?.invalidateQueries({ queryKey: queryKeys.adminTaskActivity });
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : "媒体库操作提交失败，请重试。");
    } finally {
      setPendingAction(undefined);
    }
  }

  const coverImageUrl = library.coverImageUrl && failedCoverUrl !== library.coverImageUrl
    ? library.coverImageUrl
    : undefined;
  const hasCoverMosaic = !coverImageUrl && (isSystemCollection || (isGallery && Boolean(coverItems?.length)));
  const kindBadgeLabel = libraryKindBadgeLabel(library, isSystemCollection);
  const mosaicMeta = libraryMosaicMeta(library, isSystemCollection);

  return (
    <article
      ref={cardRef}
      className={[
        "lux-library-card",
        isGallery ? "lux-library-card-gallery" : "lux-library-card-tile",
        `is-tone-${mosaicMeta.tone}`,
        longPress.isPressing ? "is-long-pressing" : "",
      ].filter(Boolean).join(" ")}
      onContextMenu={handleContextMenu}
      {...longPress.handlers}
    >
      <div className="lux-library-card-cover-shell">
        <Link className={isGallery ? "lux-library-card-cover-link" : "lux-library-card-cover-link lux-library-card-copy-link"} to={`/libraries/${library.id}`} draggable={false} onMouseEnter={isSystemCollection ? undefined : onPrefetch} onFocus={isSystemCollection ? undefined : onPrefetch}>
          <span className="lux-library-card-cover">
            {coverImageUrl ? (
              <img
                className="lux-library-cover lux-library-cover-full"
                src={coverImageUrl}
                alt=""
                draggable={false}
                loading="lazy"
                decoding="async"
                onError={() => setFailedCoverUrl(coverImageUrl)}
              />
            ) : hasCoverMosaic ? (
              <LibraryPosterMosaicCover
                items={coverItems ?? []}
                title={mosaicMeta.title}
                subtitle={mosaicMeta.subtitle}
                tone={mosaicMeta.tone}
                showFallbackCards={isSystemCollection}
                showTitle={isGallery}
              />
            ) : (
              <span className="lux-library-tile-glow" aria-hidden="true" />
            )}
            {!isGallery ? (
              <span className="lux-library-tile-overlay">
                <small className="lux-library-card-kind-meta">
                  {library.itemCount != null
                    ? `${library.itemCount.toLocaleString("zh-CN")} 项 · ${kindBadgeLabel}`
                    : mosaicMeta.subtitle}
                </small>
                <strong>{library.name}</strong>
              </span>
            ) : null}
          </span>
        </Link>
        {isGallery ? (
          <span className={`lux-library-kind-badge${isSystemCollection ? " is-collection" : ""}`}>
            {kindBadgeLabel}
          </span>
        ) : null}
        {canOpenMenu ? <button
          ref={menuTriggerRef}
          className="lux-library-card-menu-trigger"
          type="button"
          aria-label={`打开 ${library.name} 操作菜单`}
          aria-haspopup="menu"
          aria-expanded={menuOpen}
          onClick={handleTriggerClick}
        >
          <span className="lux-library-card-menu-trigger-icon" aria-hidden="true"><MoreHorizontal size={16} /></span>
        </button> : null}
      </div>
      {isGallery ? (
        <Link className="lux-library-card-copy-link" to={`/libraries/${library.id}`} draggable={false} onMouseEnter={isSystemCollection ? undefined : onPrefetch} onFocus={isSystemCollection ? undefined : onPrefetch}>
          <span className="lux-library-card-copy">
            <strong>{library.name}</strong>
            {subtitle ? <small className="lux-library-card-subtitle">{subtitle}</small> : null}
          </span>
        </Link>
      ) : null}
      {actionNotice ? <p className="lux-library-card-action-feedback" role="status">{actionNotice}</p> : null}
      {actionError ? <p className="lux-library-card-action-feedback is-error" role="alert">{actionError}</p> : null}
      {pendingAction ? <span className="lux-visually-hidden" role="status">{pendingAction === "reidentify" ? "正在提交整库元数据匹配任务" : pendingAction === "danmaku" ? "正在提交整库弹幕匹配任务" : "正在提交扫描任务"}</span> : null}
      {menuOpen && canOpenMenu ? createPortal(
        <div
          ref={menuRef}
          className="lux-library-action-menu is-context"
          role="menu"
          aria-label={`${library.name} 操作`}
          onContextMenu={(event) => event.preventDefault()}
          style={{
            "--lux-menu-left": `${menuPosition.left}px`,
            "--lux-menu-top": `${menuPosition.top}px`,
          } as CSSProperties}
        >
          <div className="lux-library-action-menu-heading">
            {coverImageUrl ? (
              <img src={coverImageUrl} alt="" onError={() => setFailedCoverUrl(coverImageUrl)} />
            ) : (
              <span aria-hidden="true"><Database size={16} /></span>
            )}
            <strong>{library.name}</strong>
          </div>
          <button type="button" role="menuitem" data-library-action="reidentify" disabled={Boolean(pendingAction)} onClick={() => void runAction("reidentify")}>
            <ScanSearch size={18} aria-hidden="true" />
            <span>{pendingAction === "reidentify" ? "提交元数据匹配中…" : "元数据匹配"}</span>
          </button>
          <button type="button" role="menuitem" data-library-action="scan" disabled={Boolean(pendingAction)} onClick={() => void runAction("scan")}>
            <ScanLine size={18} aria-hidden="true" />
            <span>{pendingAction === "scan" ? "提交扫描中…" : "扫描媒体库文件"}</span>
          </button>
          <button type="button" role="menuitem" data-library-action="danmaku" disabled={Boolean(pendingAction)} onClick={() => void runAction("danmaku")}>
            <MessageSquareText size={18} aria-hidden="true" />
            <span>{pendingAction === "danmaku" ? "提交弹幕刮削中…" : "刮削弹幕"}</span>
          </button>
        </div>,
        document.body,
      ) : null}
    </article>
  );
}

function LibraryPosterMosaicCover({
  items,
  title,
  subtitle,
  tone,
  showFallbackCards,
  showTitle = true,
}: {
  items: MediaItem[];
  title: string;
  subtitle: string;
  tone: string;
  showFallbackCards: boolean;
  showTitle?: boolean;
}) {
  const { enabled } = useImageVariants();
  const [failedPosters, setFailedPosters] = useState<ReadonlySet<string>>(() => new Set());
  const posterItems = [
    ...items.filter((item) => item.posterItemId === item.id),
    ...items.filter((item) => item.posterItemId !== item.id),
  ];
  const posters = posterItems
    .map((item) => ({ id: item.id, src: imageUrl(item, "poster", enabled ? 360 : undefined) }))
    .filter((poster): poster is { id: string; src: string } => typeof poster.src === "string" && poster.src.length > 0 && !failedPosters.has(poster.src))
    .slice(0, 5);

  return (
    <span className="lux-global-collection-library-cover" data-mosaic-tone={tone} aria-hidden="true">
      {showTitle ? (
        <span className="lux-global-collection-library-cover-title">
          <strong>{title}</strong>
          <span>{subtitle}</span>
        </span>
      ) : null}
      <span className="lux-global-collection-library-cover-posters">
        {posters.length ? posters.map((poster, index) => (
          <img
            key={poster.id}
            className={`lux-global-collection-library-poster is-${index}`}
            src={poster.src}
            alt=""
            draggable={false}
            loading="lazy"
            decoding="async"
            onError={() => {
              setFailedPosters((current) => {
                if (current.has(poster.src)) return current;
                const next = new Set(current);
                next.add(poster.src);
                return next;
              });
            }}
          />
        )) : showFallbackCards ? Array.from({ length: 5 }, (_, index) => (
          <span key={index} className={`lux-global-collection-library-poster is-${index} is-fallback`} />
        )) : null}
      </span>
    </span>
  );
}
