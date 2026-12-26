import { lazy, useCallback } from "react";
import { createPortal } from "react-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { MediaItem, MediaSource } from "../../lib/api/types";
import { MediaEditorBoundary } from "../media/MediaEditorBoundary";

const MetadataEditor = lazy(() => import("../media/MediaMetadataEditor").then((module) => ({ default: module.MediaMetadataEditor })));
const ImageEditor = lazy(() => import("../media/MediaImageEditor").then((module) => ({ default: module.MediaImageEditor })));
const SubtitleEditor = lazy(() => import("../media/MediaSubtitleEditor").then((module) => ({ default: module.MediaSubtitleEditor })));
const DanmakuDialog = lazy(() => import("../media/MediaDanmakuDialog").then((module) => ({ default: module.MediaDanmakuDialog })));
const Identifier = lazy(() => import("../media/MediaIdentifier").then((module) => ({ default: module.MediaIdentifier })));
const DeleteDialog = lazy(() => import("../media/MediaDeleteDialog").then((module) => ({ default: module.MediaDeleteDialog })));

export type MediaCardEditor = "metadata" | "images" | "subtitles" | "danmaku" | "identify";

type MediaCardEditorsProps = {
  item: MediaItem;
  editor?: MediaCardEditor;
  deleteOpen: boolean;
  onClose: () => void;
  onDanmakuSubmitted?: () => void;
  onDeleteClose: () => void;
  onDeleted: () => void;
  onVersionDeleted?: () => void;
};

function describeMediaSource(source?: MediaSource): string | undefined {
  if (!source) return undefined;
  return [
    source.editionName?.trim(),
    source.qualityLabel?.trim(),
    source.container?.trim().toUpperCase(),
  ].find(Boolean);
}

export function MediaCardEditors({
  item,
  editor,
  deleteOpen,
  onClose,
  onDanmakuSubmitted,
  onDeleteClose,
  onDeleted,
  onVersionDeleted,
}: MediaCardEditorsProps) {
  const queryClient = useQueryClient();
  const isSeries = item.itemType === "SERIES";
  const needsSourceLookup = (deleteOpen || editor === "subtitles") && !isSeries && item.mediaSources === undefined;
  const detailQuery = useQuery({
    queryKey: queryKeys.item(item.id),
    queryFn: () => api.item(item.id),
    enabled: needsSourceLookup,
  });

  const hasHierarchyScope = Boolean(
    item.seriesId || item.parentId || item.itemType === "SERIES" || item.itemType === "SEASON",
  );
  const libraryScopeQueryKey = item.libraryId ? queryKeys.libraryPrefix(item.libraryId) : queryKeys.libraryRoot;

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

  const handleBoundaryClose = useCallback(() => {
    if (deleteOpen) onDeleteClose();
    if (editor) onClose();
  }, [deleteOpen, editor, onClose, onDeleteClose]);

  if (!editor && !deleteOpen) return null;

  const resolvedSources = item.mediaSources ?? detailQuery.data?.mediaSources;
  const targetSource = !isSeries
    ? (resolvedSources?.find((source) => source.isDefault) ?? resolvedSources?.[0])
    : undefined;
  const targetSourceId = !isSeries ? targetSource?.id : undefined;
  const hasMultipleSources = !isSeries && (resolvedSources?.length ?? 0) > 1 && Boolean(targetSourceId);
  const sourceLoadError = needsSourceLookup && detailQuery.error
    ? (detailQuery.error.message || "无法读取视频版本信息，已阻止删除以避免误删其他版本。")
    : undefined;
  const sourceLabel = hasMultipleSources
    ? `${describeMediaSource(targetSource) ?? "默认版本"}（共 ${resolvedSources?.length ?? 0} 个版本，仅删除此版本）`
    : undefined;

  const subtitleItem = detailQuery.data
    ? { ...detailQuery.data, mediaSources: detailQuery.data.mediaSources ?? [] }
    : item;
  const subtitleSourceError = editor === "subtitles" && needsSourceLookup && detailQuery.error
    ? (detailQuery.error.message || "无法读取媒体版本与外挂字幕信息，请重试。")
    : undefined;

  return createPortal(
    <MediaEditorBoundary key={editor ?? (deleteOpen ? "delete" : "none")} onClose={handleBoundaryClose}>
      {editor === "metadata" ? <MetadataEditor item={item} onClose={onClose} onSaved={invalidateItemCaches} /> : null}
      {editor === "images" ? <ImageEditor item={item} onClose={onClose} onSaved={invalidateItemCaches} /> : null}
      {editor === "subtitles" ? (
        <SubtitleEditor
          item={subtitleItem}
          sourcesLoading={needsSourceLookup && detailQuery.isPending}
          sourcesError={subtitleSourceError}
          onRetrySources={() => void detailQuery.refetch()}
          onClose={onClose}
          onSaved={invalidateItemCaches}
        />
      ) : null}
      {editor === "danmaku" ? <DanmakuDialog item={item} onClose={onClose} onSubmitted={onDanmakuSubmitted} /> : null}
      {editor === "identify" ? <Identifier item={item} onClose={onClose} onSaved={invalidateItemCaches} /> : null}
      {deleteOpen ? (
        <DeleteDialog
          item={item}
          loading={needsSourceLookup && detailQuery.isPending}
          loadError={sourceLoadError}
          sourceLabel={sourceLabel}
          onClose={onDeleteClose}
          onConfirm={async () => {
            if (needsSourceLookup && (detailQuery.isPending || detailQuery.error)) {
              throw new Error(sourceLoadError ?? "正在读取视频版本信息，请稍候重试。");
            }
            if (!isSeries && (resolvedSources?.length ?? 0) > 0 && !targetSourceId) {
              throw new Error("无法确定要删除的视频版本，已取消删除。");
            }
            await api.deleteItem(item.id, targetSourceId);
          }}
          onDeleted={() => {
            invalidateDeleteCaches();
            if (hasMultipleSources) {
              onVersionDeleted?.();
            } else {
              onDeleted();
            }
          }}
        />
      ) : null}
    </MediaEditorBoundary>,
    document.body,
  );
}
