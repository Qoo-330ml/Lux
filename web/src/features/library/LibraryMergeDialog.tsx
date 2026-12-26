import { useEffect, useRef } from "react";
import { createPortal } from "react-dom";
import { LuxButton } from "../../components/ui";
import type { MediaItem } from "../../lib/api/types";
import { mediaTitle } from "../home/media";

type LibraryMergeDialogProps = {
  items: MediaItem[];
  primaryId?: string;
  pending: boolean;
  errorMessage?: string;
  onSelectPrimary: (itemId: string) => void;
  onClose: () => void;
  onConfirm: () => void;
};

export function LibraryMergeDialog({
  items,
  primaryId,
  pending,
  errorMessage,
  onSelectPrimary,
  onClose,
  onConfirm,
}: LibraryMergeDialogProps) {
  const closeButtonRef = useRef<HTMLButtonElement | null>(null);
  const onCloseRef = useRef(onClose);
  const pendingRef = useRef(pending);
  onCloseRef.current = onClose;
  pendingRef.current = pending;

  useEffect(() => {
    const previouslyFocused = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    closeButtonRef.current?.focus();

    function handleKeyDown(event: KeyboardEvent) {
      if (event.key !== "Escape") return;
      event.preventDefault();
      event.stopPropagation();
      if (!pendingRef.current) onCloseRef.current();
    }

    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      document.body.style.overflow = previousOverflow;
      if (previouslyFocused && previouslyFocused.isConnected) {
        previouslyFocused.focus();
      }
    };
  }, []);

  const dialog = (
    <div
      className="lux-library-dialog-backdrop"
      role="presentation"
      onClick={(event) => {
        if (event.target === event.currentTarget && !pending) onClose();
      }}
    >
      <section
        className="lux-library-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="lux-merge-items-title"
      >
        <div className="lux-library-dialog-header">
          <div><span className="lux-eyebrow">媒体库操作</span><h2 id="lux-merge-items-title">选择主条目</h2></div>
          <button
            ref={closeButtonRef}
            className="lux-library-dialog-close"
            type="button"
            aria-label="关闭合并对话框"
            disabled={pending}
            onClick={onClose}
          >
            ×
          </button>
        </div>
        <div className="lux-library-dialog-scroll">
          <p className="lux-muted-copy">主条目会保留为目录入口，其余条目将作为它的其他版本。媒体文件不会被删除。</p>
          <div className="lux-library-dialog-section">
            <div className="lux-library-dialog-root-list">
              {items.map((item) => (
                <label className="lux-library-dialog-root-row" key={item.id}>
                  <span>{mediaTitle(item)}</span>
                  <input
                    type="radio"
                    name="merge-primary-item"
                    value={item.id}
                    aria-label={`将 ${mediaTitle(item)} 设为主条目`}
                    checked={primaryId === item.id}
                    disabled={pending}
                    onChange={() => onSelectPrimary(item.id)}
                  />
                </label>
              ))}
            </div>
          </div>
          {errorMessage ? <p className="lux-error-copy" role="alert">合并失败：{errorMessage}</p> : null}
          <div className="lux-library-dialog-actions">
            <LuxButton tone="secondary" type="button" disabled={pending} onClick={onClose}>取消</LuxButton>
            <LuxButton
              tone="primary"
              type="button"
              data-action="confirm-merge-items"
              disabled={!primaryId || pending}
              onClick={onConfirm}
            >
              {pending ? "合并中…" : "确认合并"}
            </LuxButton>
          </div>
        </div>
      </section>
    </div>
  );

  return typeof document !== "undefined" ? createPortal(dialog, document.body) : dialog;
}
