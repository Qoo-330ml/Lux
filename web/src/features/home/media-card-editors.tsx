import { lazy, Suspense, useCallback } from "react";
import { createPortal } from "react-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { MediaItem, MediaSource } from "../../lib/api/types";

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
  const needsSourceLookup = deleteOpen && !isSeries && item.mediaSources === undefined;
  const detailQuery = useQuery({
    queryKey: queryKeys.item(item.id),
    queryFn: () => api.item(item.id),
    enabled: needsSourceLookup,
  });

  const invalidateItemCaches = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.itemImages(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    if (item.libraryId) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryPrefix(item.libraryId) });
    }
  }, [item.id, item.libraryId, queryClient]);

  const invalidateDeleteCaches = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.itemImages(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.playback(item.id) });
    void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    void queryClient.invalidateQueries({ queryKey: queryKeys.favorites });
    void queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory });
    void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
    void queryClient.invalidateQueries({
      queryKey: item.libraryId ? queryKeys.libraryPrefix(item.libraryId) : queryKeys.libraryRoot,
    });
    void queryClient.invalidateQueries({ queryKey: queryKeys.collectionRoot });
    void queryClient.invalidateQueries({ queryKey: queryKeys.personRoot });
    if (item.seriesId || item.parentId) {
      void queryClient.invalidateQueries({ queryKey: queryKeys.childrenRoot });
    }
  }, [item.id, item.libraryId, item.parentId, item.seriesId, queryClient]);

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

  return createPortal(
    <Suspense fallback={null}>
      {editor === "metadata" ? <MetadataEditor item={item} onClose={onClose} onSaved={invalidateItemCaches} /> : null}
      {editor === "images" ? <ImageEditor item={item} onClose={onClose} onSaved={invalidateItemCaches} /> : null}
      {editor === "subtitles" ? <SubtitleEditor item={item} onClose={onClose} onSaved={invalidateItemCaches} /> : null}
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
    </Suspense>,
    document.body,
  );
}
