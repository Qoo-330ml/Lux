import { useEffect, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { LoaderCircle, Split, X } from "lucide-react";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { AdminItemMergeRecord, MediaItem } from "../../lib/api/types";
import { mediaTitle } from "../../lib/media/display";
import { LuxButton } from "../../components/ui";
import "./MediaMergeSourcesDialog.css";

function originLabel(origin: string) {
  return origin === "AUTO" ? "自动合并" : "手动合并";
}

function mergedAtLabel(seconds: number) {
  const date = new Date(seconds * 1000);
  if (!Number.isFinite(date.getTime())) return "";
  return date.toLocaleString("zh-CN", { hour12: false });
}

export type MediaMergeSourcesDialogProps = {
  item: MediaItem;
  onClose: () => void;
};

export function MediaMergeSourcesDialog({ item, onClose }: MediaMergeSourcesDialogProps) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const queryClient = useQueryClient();
  const [confirmingId, setConfirmingId] = useState<string>();
  const [notice, setNotice] = useState<string>();

  const records = useQuery({
    queryKey: queryKeys.adminItemMerges(item.id),
    queryFn: () => api.adminItemMerges(item.id),
    staleTime: 30 * 1000,
  });

  const unmerge = useMutation({
    mutationFn: (record: AdminItemMergeRecord) =>
      api.unmergeAdminItems({ primaryItemId: item.id, mergedItemId: record.mergedItemId }),
    onSuccess: async (result, record) => {
      setConfirmingId(undefined);
      setNotice(`已拆分「${record.mergedItemTitle}」，恢复 ${result.restoredSourceCount} 个媒体源。`);
      await Promise.all([
        queryClient.invalidateQueries({ queryKey: queryKeys.adminItemMerges(item.id) }),
        queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) }),
        queryClient.invalidateQueries({ queryKey: queryKeys.item(record.mergedItemId) }),
        queryClient.invalidateQueries({ queryKey: queryKeys.libraries }),
        queryClient.invalidateQueries({ queryKey: queryKeys.libraryRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.home }),
        queryClient.invalidateQueries({ queryKey: queryKeys.favorites }),
        queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory }),
        queryClient.invalidateQueries({ queryKey: queryKeys.collectionRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.personRoot }),
        queryClient.invalidateQueries({ queryKey: queryKeys.searchRoot }),
        ...(item.itemType === "SERIES" || result.itemType === "SERIES"
          ? [queryClient.invalidateQueries({ queryKey: queryKeys.childrenRoot })]
          : []),
      ]);
    },
  });

  const pendingRef = useRef(unmerge.isPending);
  pendingRef.current = unmerge.isPending;

  useEffect(() => {
    const trigger = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    closeRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      if (!pendingRef.current) onCloseRef.current();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("keydown", closeOnEscape);
      document.body.style.overflow = previousOverflow;
      if (trigger?.isConnected) trigger.focus({ preventScroll: true });
    };
  }, []);

  const activeRecords = (records.data?.records ?? []).filter((record) => record.undoneAt == null);

  return (
    <div
      className="lux-media-editor-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (!unmerge.isPending && event.target === event.currentTarget) onClose();
      }}
    >
      <section
        className="lux-media-editor lux-merge-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="lux-merge-sources-title"
      >
        <header className="lux-media-editor-header">
          <div>
            <h2 id="lux-merge-sources-title">合并来源</h2>
            <p>{mediaTitle(item)} · 拆分后恢复为独立条目，播放进度保留在此条目</p>
          </div>
          <button
            ref={closeRef}
            className="lux-media-editor-close"
            type="button"
            aria-label="关闭合并来源"
            disabled={unmerge.isPending}
            onClick={onClose}
          >
            <X size={18} />
          </button>
        </header>

        <div className="lux-merge-dialog-body">
          {notice ? (
            <p className="lux-merge-dialog-banner is-success" role="status">{notice}</p>
          ) : null}
          {unmerge.error ? (
            <p className="lux-merge-dialog-banner is-error" role="alert">拆分失败：{unmerge.error.message}</p>
          ) : null}

          {records.isPending ? (
            <p className="lux-merge-dialog-empty">
              <LoaderCircle className="lux-spin" size={16} aria-hidden="true" />
              <span>正在读取合并来源…</span>
            </p>
          ) : records.error ? (
            <div className="lux-merge-dialog-banner is-error" role="alert">
              <span>合并来源读取失败：{records.error.message}</span>
              <LuxButton tone="secondary" size="compact" type="button" onClick={() => void records.refetch()}>
                重试
              </LuxButton>
            </div>
          ) : activeRecords.length > 0 ? (
            <ul className="lux-merge-dialog-list">
              {activeRecords.map((record) => {
                const isConfirming = confirmingId === record.id;
                return (
                  <li key={record.id} className={`lux-merge-dialog-item${isConfirming ? " is-confirming" : ""}`}>
                    <div className="lux-merge-dialog-row">
                      <div className="lux-merge-dialog-info">
                        <strong className="lux-merge-dialog-title">{record.mergedItemTitle}</strong>
                        <span className="lux-merge-dialog-meta">
                          <span className="lux-merge-dialog-origin">{originLabel(record.origin)}</span>
                          <span>{record.sourceCount} 个媒体源</span>
                          {record.mergedAt ? <span>{mergedAtLabel(record.mergedAt)}</span> : null}
                        </span>
                      </div>
                      {!isConfirming ? (
                        <LuxButton
                          tone="secondary"
                          size="compact"
                          type="button"
                          data-action="unmerge-item"
                          aria-label={`拆分已合并条目 ${record.mergedItemTitle}`}
                          disabled={unmerge.isPending}
                          onClick={() => {
                            unmerge.reset();
                            setNotice(undefined);
                            setConfirmingId(record.id);
                          }}
                        >
                          <Split size={14} aria-hidden="true" />
                          <span>拆分</span>
                        </LuxButton>
                      ) : null}
                    </div>
                    {isConfirming ? (
                      <div className="lux-merge-dialog-confirm">
                        <span className="lux-merge-dialog-confirm-copy">
                          拆分后恢复为独立条目，播放进度保留在此条目。
                        </span>
                        <div className="lux-merge-dialog-confirm-actions">
                          <LuxButton
                            tone="secondary"
                            size="compact"
                            type="button"
                            disabled={unmerge.isPending}
                            onClick={() => setConfirmingId(undefined)}
                          >
                            取消
                          </LuxButton>
                          <LuxButton
                            tone="primary"
                            size="compact"
                            type="button"
                            data-action="confirm-unmerge"
                            disabled={unmerge.isPending}
                            onClick={() => unmerge.mutate(record)}
                          >
                            {unmerge.isPending ? <LoaderCircle className="lux-spin" size={14} aria-hidden="true" /> : null}
                            {unmerge.isPending ? "拆分中…" : "确认拆分"}
                          </LuxButton>
                        </div>
                      </div>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          ) : (
            <p className="lux-merge-dialog-empty">当前没有可拆分的合并来源。</p>
          )}
        </div>

        <footer className="lux-merge-dialog-footer">
          <span>{activeRecords.length > 0 ? `共 ${activeRecords.length} 个合并来源` : "已无合并来源"}</span>
          <LuxButton tone="secondary" size="compact" type="button" disabled={unmerge.isPending} onClick={onClose}>
            关闭
          </LuxButton>
        </footer>
      </section>
    </div>
  );
}
