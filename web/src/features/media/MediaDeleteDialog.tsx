import { LoaderCircle, Trash2, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import type { MediaItem } from "../../lib/api/types";
import { mediaTitle } from "../../lib/media/display";
import "./MediaDeleteDialog.css";
import { LuxButton } from "../../components/ui";

type MediaDeleteDialogProps = {
  item: MediaItem;
  onClose: () => void;
  onConfirm: () => Promise<void>;
  onDeleted?: () => void;
  loading?: boolean;
  loadError?: string;
  sourceLabel?: string;
  isStrmSource?: boolean;
};

export function MediaDeleteDialog({
  item,
  onClose,
  onConfirm,
  onDeleted,
  loading = false,
  loadError,
  sourceLabel,
  isStrmSource = false,
}: MediaDeleteDialogProps) {
  const closeRef = useRef<HTMLButtonElement>(null);
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const [deleting, setDeleting] = useState(false);
  const deletingRef = useRef(deleting);
  deletingRef.current = deleting;
  const [error, setError] = useState<string>();
  const isSeries = item.itemType === "SERIES";

  useEffect(() => {
    const trigger = document.activeElement instanceof HTMLElement ? document.activeElement : undefined;
    closeRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      if (!deletingRef.current) onCloseRef.current();
    };
    document.addEventListener("keydown", closeOnEscape);
    return () => {
      document.removeEventListener("keydown", closeOnEscape);
      document.body.style.overflow = previousOverflow;
      if (trigger?.isConnected) trigger.focus({ preventScroll: true });
    };
  }, []);

  async function confirm() {
    if (deleting || loading || loadError) return;
    setDeleting(true);
    setError(undefined);
    try {
      await onConfirm();
      onDeleted?.();
      onClose();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "删除失败，请重试。");
    } finally {
      setDeleting(false);
    }
  }

  const displayError = error ?? loadError;

  return (
    <div className="lux-media-editor-backdrop" role="presentation" onMouseDown={(event) => { if (!deleting && event.target === event.currentTarget) onClose(); }}>
      <section className="lux-media-editor lux-delete-dialog" role="alertdialog" aria-modal="true" aria-labelledby="lux-delete-title" aria-describedby="lux-delete-description">
        <header className="lux-media-editor-header">
          <div>
            <h2 id="lux-delete-title">删除媒体</h2>
          </div>
          <button ref={closeRef} className="lux-media-editor-close" type="button" aria-label="关闭删除确认" disabled={deleting} onClick={onClose}><X size={18} /></button>
        </header>
        <div className="lux-delete-dialog-body">
          <div className="lux-delete-dialog-icon" aria-hidden="true"><Trash2 size={26} /></div>
          <p id="lux-delete-description">
            {isSeries ? `确定要删除“${mediaTitle(item)}”整部剧及所有分集吗？` : `确定要删除“${mediaTitle(item)}”的当前视频版本吗？`}
          </p>
          {!isSeries && sourceLabel ? <p className="lux-muted-copy">将删除版本：{sourceLabel}</p> : null}
          <small>
            {isStrmSource
              ? "将删除本地 .strm 与同名旁车文件并清理关联缓存；云盘原文件默认保留（仅在 Hexgate 显式启用远端删除时才会入队回收）。此操作无法撤销。"
              : isSeries
                ? "整部剧下所有季度和分集的视频文件，以及同名的字幕、NFO 和图片旁车文件都会被删除。这个操作无法撤销。"
                : "视频文件以及同名的字幕、NFO 和图片旁车文件都会被删除。这个操作无法撤销。"}
          </small>
          {loading ? <p className="lux-muted-copy" role="status">正在读取视频版本信息…</p> : null}
          {displayError ? <p className="lux-editor-error" role="alert">{displayError}</p> : null}
          <div className="lux-delete-dialog-actions">
            <LuxButton tone="secondary" type="button" disabled={deleting} onClick={onClose}>取消</LuxButton>
            <LuxButton tone="danger" data-action="delete-confirm" type="button" disabled={deleting || loading || Boolean(loadError)} onClick={() => void confirm()}>
              {deleting ? <LoaderCircle className="lux-spin" size={16} /> : <Trash2 size={16} />}
              {deleting ? "删除中…" : "确认删除"}
            </LuxButton>
          </div>
        </div>
      </section>
    </div>
  );
}
