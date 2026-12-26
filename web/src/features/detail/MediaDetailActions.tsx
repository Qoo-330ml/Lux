import { createContext, lazy, memo, useCallback, useContext, useMemo, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeft, Check, Heart, MessageSquareText, Play } from "lucide-react";
import { Link, useNavigate } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import type { MediaItem, MetadataRefreshMode } from "../../lib/api/types";
import { MediaActionMenu } from "../media/MediaActionMenu";
import { useItemMetadataRefreshMode } from "../media/useItemMetadataRefreshMode";
import { MediaEditorBoundary } from "../media/MediaEditorBoundary";
import { useMediaSource } from "./MediaSourcePanel";
import { MediaEpisodePlayButton } from "./MediaEpisodesSection";
import { defaultStreamIndex, sourceLabel, supportsAudioTrackSelection } from "./media-source";
import { LuxLogo } from "../../components/LuxLogo";
import { useRealtimeConnectionState } from "../../lib/realtime/connection-context";
import { LuxButton , luxButtonClass } from "../../components/ui";

const LazyMetadataEditor = lazy(() => import("../media/MediaMetadataEditor").then((module) => ({ default: module.MediaMetadataEditor })));
const LazyImageEditor = lazy(() => import("../media/MediaImageEditor").then((module) => ({ default: module.MediaImageEditor })));
const LazySubtitleEditor = lazy(() => import("../media/MediaSubtitleEditor").then((module) => ({ default: module.MediaSubtitleEditor })));
const LazyDanmakuDialog = lazy(() => import("../media/MediaDanmakuDialog").then((module) => ({ default: module.MediaDanmakuDialog })));
const LazyIdentifier = lazy(() => import("../media/MediaIdentifier").then((module) => ({ default: module.MediaIdentifier })));
const LazyDeleteDialog = lazy(() => import("../media/MediaDeleteDialog").then((module) => ({ default: module.MediaDeleteDialog })));
const LazyMergeSourcesDialog = lazy(() => import("../media/MediaMergeSourcesDialog").then((module) => ({ default: module.MediaMergeSourcesDialog })));

const MERGEABLE_ITEM_TYPES = new Set(["MOVIE", "SERIES"]);
const SUBTITLE_EDITABLE_ITEM_TYPES = new Set(["MOVIE", "EPISODE", "VIDEO"]);

type EditorKind = "metadata" | "images" | "subtitles" | "danmaku" | "identify" | "merges";
type ActionContextValue = {
  item: MediaItem;
  canManageMedia: boolean;
  canDownloadMedia: boolean;
  sourceId?: string;
  watchHref?: string;
  pendingReview: boolean;
  nextPendingItem?: MediaItem;
  favorite: boolean;
  played: boolean;
  hasResumeProgress: boolean;
  pending: boolean;
  confirmingMetadata: boolean;
  error?: string;
  notice?: string;
  setNotice: (notice?: string) => void;
  setEditor: (editor: EditorKind) => void;
  openDelete: () => void;
  refreshMetadata: () => void;
  metadataRefreshMode?: MetadataRefreshMode;
  scanLibrary: () => void;
  setMetadataLock: (locked: boolean) => void;
  confirmMetadata: () => void;
  updatePlaybackFlag: (kind: "favorite" | "played") => void;
  showMergeSourcesAction: boolean;
  activeMergeCount: number;
};
const ActionContext = createContext<ActionContextValue | undefined>(undefined);

export function MediaDetailActions({ item, pendingReview, children }: {
  item: MediaItem;
  pendingReview: boolean;
  children: ReactNode;
}) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const { source, selectedAudioStreamIndex, selectedSubtitleStreamIndex } = useMediaSource();
  const realtimeState = useRealtimeConnectionState();
  const refetchInterval = realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface;
  const playback = useQuery({
    queryKey: queryKeys.playback(item.id),
    queryFn: () => api.playback(item.id),
    refetchInterval,
    refetchIntervalInBackground: false,
  });
  const session = useQuery({
    queryKey: queryKeys.me,
    queryFn: () => api.me(),
    retry: false,
    staleTime: 5 * 60 * 1000,
  });
  const currentUser = session.data?.user;
  const canManageMedia = Boolean(currentUser?.canManageServer);
  const canDownloadMedia = Boolean(currentUser && currentUser.canDownload !== false);
  const canManagePendingReview = canManageMedia && pendingReview;
  const pendingItemsQueryKey = queryKeys.library(item.libraryId ?? "", 1, undefined, "Name", "Ascending", "PENDING", 100);
  const pendingItems = useQuery({
    queryKey: pendingItemsQueryKey,
    queryFn: () => api.libraryItems(item.libraryId ?? "", 1, undefined, { metadataStatus: "PENDING", pageSize: 100 }),
    enabled: canManagePendingReview && Boolean(item.libraryId),
  });
  const canManageMerges = canManageMedia
    && MERGEABLE_ITEM_TYPES.has(item.itemType ?? "");
  const mergeRecords = useQuery({
    queryKey: queryKeys.adminItemMerges(item.id),
    queryFn: () => api.adminItemMerges(item.id),
    enabled: canManageMerges,
    staleTime: 30 * 1000,
  });
  const activeMergeCount = (mergeRecords.data?.records ?? []).filter((record) => record.undoneAt == null).length;
  const showMergeSourcesAction = canManageMerges && (activeMergeCount > 0 || mergeRecords.isError);
  const metadataRefreshMode = useItemMetadataRefreshMode(item, canManageMedia);
  const [editor, setEditor] = useState<EditorKind>();
  const [deleteOpen, setDeleteOpen] = useState(false);
  const [error, setError] = useState<string>();
  const [notice, setNotice] = useState<string>();
  const [confirmingMetadata, setConfirmingMetadata] = useState(false);
  const [pendingPlaybackAction, setPendingPlaybackAction] = useState<"favorite" | "played">();
  const pendingReviewItems = canManagePendingReview ? (pendingItems.data?.items ?? []) : [];
  const pendingIndex = pendingReviewItems.findIndex((entry) => entry.id === item.id);
  const nextPendingItem = canManagePendingReview
    ? pendingReviewItems[pendingIndex >= 0 ? pendingIndex + 1 : 0]
    : undefined;
  const watchQuery = source ? new URLSearchParams({ sourceId: source.id }) : undefined;
  const defaultAudioStreamIndex = defaultStreamIndex(source, "AUDIO");
  if (
    watchQuery
    && supportsAudioTrackSelection(source)
    && selectedAudioStreamIndex
    && selectedAudioStreamIndex !== defaultAudioStreamIndex
  ) {
    watchQuery.set("audioStreamIndex", selectedAudioStreamIndex);
  }
  if (watchQuery && selectedSubtitleStreamIndex) watchQuery.set("subtitleStreamIndex", selectedSubtitleStreamIndex);
  const watchHref = source ? `/watch/${item.id}?${watchQuery?.toString()}` : undefined;
  const hasHierarchyScope = Boolean(
    item.seriesId || item.parentId || item.itemType === "SERIES" || item.itemType === "SEASON",
  );
  const libraryScopeQueryKey = item.libraryId ? queryKeys.libraryPrefix(item.libraryId) : queryKeys.libraryRoot;

  async function setMetadataLock(locked: boolean) {
    setError(undefined);
    setNotice(undefined);
    try {
      await api.setItemMetadataLock(item.id, locked);
      await queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "元数据锁定状态更新失败，请重试。");
    }
  }

  async function refreshMetadata() {
    setError(undefined);
    setNotice(undefined);
    try {
      await api.startItemMetadataRefresh(item.id, metadataRefreshMode ?? "FILL_MISSING");
      setNotice("元数据刷新任务已提交，可在管理任务中查看进度。");
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "元数据刷新任务提交失败，请重试。");
    }
  }

  async function scanLibrary() {
    setError(undefined);
    setNotice(undefined);
    try {
      await api.startItemFolderScan(item.id);
      setNotice("所在文件夹扫描任务已提交，可在管理任务中查看进度。");
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "媒体库扫描任务提交失败，请重试。");
    }
  }

  async function confirmMetadata() {
    setError(undefined);
    setNotice(undefined);
    setConfirmingMetadata(true);
    try {
      const result = await api.confirmAdminMetadata([item.id]);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) }),
        queryClient.invalidateQueries({ queryKey: libraryScopeQueryKey }),
        queryClient.invalidateQueries({ queryKey: pendingItemsQueryKey }),
        queryClient.invalidateQueries({ queryKey: queryKeys.home }),
        queryClient.invalidateQueries({ queryKey: queryKeys.favorites }),
        queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory }),
        queryClient.invalidateQueries({ queryKey: queryKeys.collectionRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.personRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.searchRoot }),
        ...(hasHierarchyScope ? [queryClient.invalidateQueries({ queryKey: queryKeys.childrenRoot })] : []),
      ]);
      if (result.failedCount > 0) setError("当前待确认候选确认失败，请重新搜索候选后再试。");
      else setNotice("元数据已确认。");
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "元数据确认失败，请重试。");
    } finally {
      setConfirmingMetadata(false);
    }
  }

  async function updatePlaybackFlag(kind: "favorite" | "played") {
    if (pendingPlaybackAction) return;
    const currentFavorite = Boolean(playback.data?.isFavorite ?? item.userData?.isFavorite);
    const currentPlayed = Boolean(playback.data?.isPlayed ?? item.userData?.isPlayed);
    setError(undefined);
    setNotice(undefined);
    setPendingPlaybackAction(kind);
    try {
      if (kind === "favorite") {
        const nextFavorite = !currentFavorite;
        await api.setFavorite(item.id, nextFavorite);
        queryClient.setQueryData<MediaItem>(queryKeys.item(item.id), (current) => (
          current ? { ...current, userData: { ...current.userData, isFavorite: nextFavorite } } : current
        ));
        setNotice(nextFavorite ? "已加入收藏。" : "已移出收藏。");
      } else {
        const nextPlayed = !currentPlayed;
        await api.setPlayed(item.id, nextPlayed);
        queryClient.setQueryData<MediaItem>(queryKeys.item(item.id), (current) => (
          current ? { ...current, userData: { ...current.userData, isPlayed: nextPlayed } } : current
        ));
        setNotice(nextPlayed ? "已标记为已看。" : "已取消已看标记。");
      }
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: queryKeys.playback(item.id) }),
        queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) }),
        queryClient.invalidateQueries({ queryKey: queryKeys.home }),
        queryClient.invalidateQueries({ queryKey: queryKeys.favorites }),
        queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory }),
        queryClient.invalidateQueries({ queryKey: libraryScopeQueryKey }),
        queryClient.invalidateQueries({ queryKey: queryKeys.collectionRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.personRoot }),
        ...(hasHierarchyScope ? [queryClient.invalidateQueries({ queryKey: queryKeys.childrenRoot })] : []),
      ]);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "播放状态更新失败，请重试。");
    } finally {
      setPendingPlaybackAction(undefined);
    }
  }

  const handlersRef = useRef({
    refreshMetadata,
    scanLibrary,
    setMetadataLock,
    confirmMetadata,
    updatePlaybackFlag,
  });
  handlersRef.current = {
    refreshMetadata,
    scanLibrary,
    setMetadataLock,
    confirmMetadata,
    updatePlaybackFlag,
  };

  const favorite = Boolean(playback.data?.isFavorite ?? item.userData?.isFavorite);
  const played = Boolean(playback.data?.isPlayed ?? item.userData?.isPlayed);
  const resumeTicks = playback.data?.positionTicks ?? item.userData?.positionTicks ?? 0;
  const hasResumeProgress = !played && resumeTicks > 0;
  const pending = pendingPlaybackAction !== undefined;
  const sourceId = source?.id;

  const value = useMemo<ActionContextValue>(() => ({
    item,
    canManageMedia,
    canDownloadMedia,
    sourceId,
    watchHref,
    pendingReview: canManagePendingReview,
    nextPendingItem,
    favorite,
    played,
    hasResumeProgress,
    pending,
    confirmingMetadata,
    error,
    notice,
    setNotice,
    setEditor,
    openDelete: () => setDeleteOpen(true),
    refreshMetadata: () => void handlersRef.current.refreshMetadata(),
    metadataRefreshMode,
    scanLibrary: () => void handlersRef.current.scanLibrary(),
    setMetadataLock: (locked) => void handlersRef.current.setMetadataLock(locked),
    confirmMetadata: () => void handlersRef.current.confirmMetadata(),
    updatePlaybackFlag: (kind) => void handlersRef.current.updatePlaybackFlag(kind),
    showMergeSourcesAction,
    activeMergeCount,
  }), [
    item,
    canManageMedia,
    canDownloadMedia,
    sourceId,
    watchHref,
    canManagePendingReview,
    nextPendingItem,
    favorite,
    played,
    hasResumeProgress,
    pending,
    confirmingMetadata,
    error,
    notice,
    metadataRefreshMode,
    showMergeSourcesAction,
    activeMergeCount,
  ]);

  const invalidateItemCaches = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.itemImages(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    void queryClient.invalidateQueries({ queryKey: queryKeys.favorites });
    void queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory });
    void queryClient.invalidateQueries({ queryKey: libraryScopeQueryKey });
    void queryClient.invalidateQueries({ queryKey: queryKeys.collectionRoot });
    void queryClient.invalidateQueries({ queryKey: queryKeys.personRoot });
    void queryClient.invalidateQueries({ queryKey: queryKeys.searchRoot });
    if (hasHierarchyScope) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.childrenRoot });
    }
  }, [hasHierarchyScope, item.id, libraryScopeQueryKey, queryClient]);

  const invalidateDeleteCaches = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.itemImages(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.playback(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    void queryClient.invalidateQueries({ queryKey: queryKeys.favorites });
    void queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory });
    void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
    void queryClient.invalidateQueries({ queryKey: libraryScopeQueryKey });
    void queryClient.invalidateQueries({ queryKey: queryKeys.collectionRoot });
    void queryClient.invalidateQueries({ queryKey: queryKeys.personRoot });
    void queryClient.invalidateQueries({ queryKey: queryKeys.searchRoot });
    if (hasHierarchyScope) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.childrenRoot });
    }
  }, [hasHierarchyScope, item.id, libraryScopeQueryKey, queryClient]);

  const closeEditor = useCallback(() => {
    setEditor(undefined);
  }, []);

  const closeDelete = useCallback(() => {
    setDeleteOpen(false);
  }, []);

  const closeActiveOverlay = useCallback(() => {
    setEditor(undefined);
    setDeleteOpen(false);
  }, []);

  const itemSources = item.mediaSources ?? [];
  const deleteTargetSource = item.itemType === "SERIES"
    ? undefined
    : (source ?? itemSources.find((entry) => entry.isDefault) ?? itemSources[0]);
  const deleteKeepsRemainingVersions = item.itemType !== "SERIES"
    && itemSources.length > 1
    && Boolean(deleteTargetSource?.id);
  const deleteTargetSourceIndex = deleteTargetSource
    ? Math.max(0, itemSources.findIndex((entry) => entry.id === deleteTargetSource.id))
    : 0;
  const deleteSourceLabel = deleteKeepsRemainingVersions && deleteTargetSource
    ? `${sourceLabel(deleteTargetSource, deleteTargetSourceIndex)}（共 ${itemSources.length} 个版本，仅删除此版本）`
    : undefined;

  return <ActionContext value={value}>
    {children}
    {editor || deleteOpen ? createPortal(
      <MediaEditorBoundary key={editor ?? "delete"} onClose={closeActiveOverlay}>
        {editor === "metadata" ? <LazyMetadataEditor item={item} onClose={closeEditor} onSaved={invalidateItemCaches} /> : null}
        {editor === "images" ? <LazyImageEditor item={item} onClose={closeEditor} onSaved={invalidateItemCaches} /> : null}
        {editor === "subtitles" ? <LazySubtitleEditor item={item} sourceId={source?.id} onClose={closeEditor} onSaved={invalidateItemCaches} /> : null}
        {editor === "danmaku" ? <LazyDanmakuDialog item={item} sourceId={source?.id} onClose={closeEditor} onSubmitted={(job) => setNotice(`弹幕匹配任务已提交 · ${job.totalCount} 项`)} /> : null}
        {deleteOpen ? (
          <LazyDeleteDialog
            item={item}
            sourceLabel={deleteSourceLabel}
            onClose={closeDelete}
            onConfirm={() => api.deleteItem(item.id, deleteTargetSource?.id)}
            onDeleted={() => {
              invalidateDeleteCaches();
              if (deleteKeepsRemainingVersions) {
                setNotice("已删除当前视频版本。");
              } else {
                navigate("/libraries");
              }
            }}
          />
        ) : null}
        {editor === "identify" ? <LazyIdentifier item={item} onClose={closeEditor} onSaved={() => {
          invalidateItemCaches();
          void queryClient.invalidateQueries({ queryKey: pendingItemsQueryKey });
        }} /> : null}
        {editor === "merges" ? <LazyMergeSourcesDialog item={item} onClose={closeEditor} /> : null}
      </MediaEditorBoundary>,
      document.body,
    ) : null}
  </ActionContext>;
}

function useDetailActions() {
  const value = useContext(ActionContext);
  if (!value) throw new Error("Media detail actions require MediaDetailActions");
  return value;
}

export const MediaDetailMobileHeader = memo(function MediaDetailMobileHeader() {
  const navigate = useNavigate();
  return <div className="lux-detail-mobile-header">
    <button className="lux-detail-mobile-back" type="button" aria-label="返回上一页" onClick={() => navigate(-1)}>
      <ArrowLeft size={21} />
    </button>
    <Link className="lux-detail-mobile-brand" to="/" aria-label="Lux 首页">
      <LuxLogo className="lux-detail-mobile-brand-logo" />
      <span>Lux</span>
    </Link>
    <MediaDetailActionMenu className="lux-detail-mobile-menu" />
  </div>;
});

export const MediaDetailActionMenu = memo(function MediaDetailActionMenu({ className, showLabel }: {
  className: string;
  showLabel?: boolean;
}) {
  const actions = useDetailActions();
  const { item, canManageMedia, canDownloadMedia } = actions;
  const canEditSubtitles = canManageMedia && SUBTITLE_EDITABLE_ITEM_TYPES.has(item.itemType ?? "");
  return <MediaActionMenu
    item={item}
    className={className}
    showLabel={showLabel}
    sourceId={actions.sourceId}
    canDownload={canDownloadMedia}
    onEditMetadata={canManageMedia ? () => actions.setEditor("metadata") : undefined}
    onEditImages={canManageMedia ? () => actions.setEditor("images") : undefined}
    onEditSubtitles={canEditSubtitles ? () => actions.setEditor("subtitles") : undefined}
    onScrapeDanmaku={canManageMedia ? () => actions.setEditor("danmaku") : undefined}
    onDelete={canManageMedia ? actions.openDelete : undefined}
    onIdentify={canManageMedia ? () => actions.setEditor("identify") : undefined}
    onRefreshMetadata={canManageMedia ? actions.refreshMetadata : undefined}
    refreshMode={actions.metadataRefreshMode}
    onScanFolder={canManageMedia ? actions.scanLibrary : undefined}
    onLockMetadata={canManageMedia ? () => actions.setMetadataLock(true) : undefined}
    onUnlockMetadata={canManageMedia ? () => actions.setMetadataLock(false) : undefined}
    onManageMergeSources={actions.showMergeSourcesAction ? () => actions.setEditor("merges") : undefined}
    mergeSourceCount={actions.activeMergeCount}
  />;
});

export const MediaDetailActionControls = memo(function MediaDetailActionControls() {
  const actions = useDetailActions();
  const isEpisodeContainer = actions.item.itemType === "SERIES" || actions.item.itemType === "SEASON";
  const showDanmakuAction = actions.canManageMedia
    && (actions.item.itemType === "MOVIE" || actions.item.itemType === "EPISODE");
  return <>
    <div className="lux-hero-actions">
      {actions.watchHref ? (
        <Link className={luxButtonClass({ tone: "primary", size: "large" })} to={actions.watchHref}>
          <Play size={17} fill="currentColor" /> {actions.hasResumeProgress ? "继续播放" : "播放"}
        </Link>
      ) : isEpisodeContainer ? (
        <MediaEpisodePlayButton item={actions.item} onNotice={actions.setNotice} />
      ) : (
        <LuxButton
          tone="primary"
          size="large"
          type="button"
          onClick={() => actions.setNotice("暂无可播放的媒体源。")}
        >
          <Play size={17} fill="currentColor" /> 播放
        </LuxButton>
      )}
      <LuxButton tone="glass" size="large" className="lux-detail-action-control" type="button" data-action="toggle-favorite" aria-pressed={actions.favorite} disabled={actions.pending} onClick={() => actions.updatePlaybackFlag("favorite")}>
        <span className="lux-detail-action-icon"><Heart size={17} fill={actions.favorite ? "currentColor" : "none"} /></span>
        <span className="lux-detail-action-label">{actions.favorite ? "已收藏" : "收藏"}</span>
      </LuxButton>
      {actions.canManageMedia && (actions.item.metadataPending || actions.pendingReview) ? <LuxButton tone="glass" size="large" type="button" data-action="confirm-metadata" disabled={actions.confirmingMetadata} onClick={actions.confirmMetadata}>
        <Check size={17} /> {actions.confirmingMetadata ? "确认中…" : "确认元数据"}
      </LuxButton> : null}
      <button className={`lux-detail-watched-status${actions.played ? " is-played" : ""}`} type="button" data-action="toggle-played" aria-pressed={actions.played} aria-label={actions.played ? "已看" : "标记为已看"} title={actions.played ? "取消已看" : "标记为已看"} disabled={actions.pending} onClick={() => actions.updatePlaybackFlag("played")}>
        <span className="lux-detail-action-icon"><Check size={17} strokeWidth={2.4} /></span>
        <span className="lux-detail-action-label">{actions.played ? "已看" : "标记已看"}</span>
      </button>
      {showDanmakuAction ? (
        <LuxButton tone="glass" size="large" className="lux-detail-action-control lux-detail-danmaku-control" type="button" data-action="scrape-danmaku" onClick={() => actions.setEditor("danmaku")}>
          <span className="lux-detail-action-icon"><MessageSquareText size={16} /></span>
          <span className="lux-detail-action-label">匹配弹幕</span>
        </LuxButton>
      ) : null}
      <MediaDetailActionMenu className="lux-detail-inline-menu" showLabel />
      {actions.canManageMedia && actions.pendingReview && actions.nextPendingItem ? <Link className={luxButtonClass({ tone: "glass", size: "large", className: "lux-detail-next-pending" })} data-action="next-pending" to={`/items/${actions.nextPendingItem.id}?metadataStatus=pending`}>下一个待确认</Link> : null}
    </div>
    {actions.error ? <p className="lux-editor-error lux-detail-action-error" role="alert">{actions.error}</p> : null}
    {actions.notice ? <p className="lux-muted-copy lux-detail-action-error" role="status">{actions.notice}</p> : null}
  </>;
});
