import { X } from "lucide-react";
import { createPortal } from "react-dom";
import { useEffect, useId, useRef, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from "react";
import { cx } from "./cx";

let bodyScrollLockCount = 0;
let savedBodyOverflow: string | null = null;

function lockBodyScroll() {
  if (typeof document === "undefined") return;
  if (bodyScrollLockCount === 0) {
    savedBodyOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
  }
  bodyScrollLockCount += 1;
}

function unlockBodyScroll() {
  if (typeof document === "undefined" || bodyScrollLockCount === 0) return;
  bodyScrollLockCount -= 1;
  if (bodyScrollLockCount === 0) {
    document.body.style.overflow = savedBodyOverflow ?? "";
    savedBodyOverflow = null;
  }
}

export type LuxDialogProps = {
  title: ReactNode;
  description?: ReactNode;
  children?: ReactNode;
  footer?: ReactNode;
  onClose?: () => void;
  /** 危险操作使用 alertdialog 语义。 */
  role?: "dialog" | "alertdialog";
  size?: "default" | "wide";
  /** 点击遮罩关闭，默认允许。 */
  closeOnBackdrop?: boolean;
  labelledBy?: string;
  className?: string;
};

/**
 * Lux 模态壳：玻璃面板、accnet 描边、ESC 关闭、焦点回收。
 * 保持 role="dialog"/"alertdialog" + aria-modal，替代各页面手写的 backdrop。
 */
export function LuxDialog({
  title,
  description,
  children,
  footer,
  onClose,
  role = "dialog",
  size = "default",
  closeOnBackdrop = true,
  labelledBy,
  className,
}: LuxDialogProps) {
  const panelRef = useRef<HTMLDivElement>(null);
  const previousFocusRef = useRef<Element | null>(typeof document === "undefined" ? null : document.activeElement);
  const baseId = useId();
  const titleId = `${baseId}-title`;
  const descriptionId = description === undefined ? undefined : `${baseId}-description`;

  useEffect(() => {
    const panel = panelRef.current;
    const previous = previousFocusRef.current;
    if (panel && !panel.contains(document.activeElement)) {
      panel.focus();
    }
    lockBodyScroll();
    return () => {
      unlockBodyScroll();
      if (previous instanceof HTMLElement && previous.isConnected && !panel?.contains(previous)) {
        previous.focus();
      }
    };
  }, []);

  const handleKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.key === "Escape") {
      event.stopPropagation();
      onClose?.();
      return;
    }
    if (event.key !== "Tab") return;
    const panel = panelRef.current;
    const focusable = panel?.querySelectorAll<HTMLElement>(
      "button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])",
    );
    if (!focusable || focusable.length === 0) {
      event.preventDefault();
      panel?.focus();
      return;
    }
    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    const active = document.activeElement;
    if (event.shiftKey && (active === first || active === panel)) {
      event.preventDefault();
      last?.focus();
    } else if (!event.shiftKey && active === last) {
      event.preventDefault();
      first?.focus();
    }
  };

  const dialog = (
    <div
      className="lux-dialog-backdrop"
      role="presentation"
      onMouseDown={(event) => {
        if (event.target !== event.currentTarget) return;
        if (!closeOnBackdrop) {
          event.preventDefault();
          return;
        }
        onClose?.();
      }}
    >
      <div
        ref={panelRef}
        className={cx("lux-dialog", size === "wide" && "lux-dialog-wide", className)}
        role={role}
        aria-modal="true"
        aria-labelledby={labelledBy ?? titleId}
        aria-describedby={descriptionId}
        tabIndex={-1}
        onKeyDown={handleKeyDown}
        data-lux-control="dialog"
      >
        <header className="lux-dialog-header">
          <div className="lux-dialog-heading">
            <h2 id={titleId} className="lux-dialog-title">{title}</h2>
            {description === undefined ? null : <p id={descriptionId} className="lux-dialog-description">{description}</p>}
          </div>
          {onClose ? (
            <button type="button" className="lux-icon-button lux-icon-button-small lux-dialog-close" aria-label="关闭" title="关闭" onClick={onClose}>
              <X size={16} aria-hidden="true" />
            </button>
          ) : null}
        </header>
        {children === undefined ? null : <div className="lux-dialog-body">{children}</div>}
        {footer === undefined ? null : <footer className="lux-dialog-footer">{footer}</footer>}
      </div>
    </div>
  );

  return typeof document === "undefined" ? dialog : createPortal(dialog, document.body);
}
