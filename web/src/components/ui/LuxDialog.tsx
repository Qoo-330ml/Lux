import { X } from "lucide-react";
import { createPortal } from "react-dom";
import { useEffect, useId, useLayoutEffect, useRef, type ReactNode } from "react";
import { cx } from "./cx";

let bodyScrollLockCount = 0;
let savedBodyOverflow: string | null = null;
const openDialogStack: HTMLElement[] = [];

const FOCUSABLE_SELECTOR = [
  "a[href]",
  "area[href]",
  "button:not([disabled])",
  'input:not([disabled]):not([type="hidden"])',
  "select:not([disabled])",
  "textarea:not([disabled])",
  "iframe",
  "audio[controls]",
  "video[controls]",
  '[contenteditable]:not([contenteditable="false"])',
  '[tabindex]:not([tabindex="-1"])',
].join(", ");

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

function isElementFocusable(element: HTMLElement, boundary: HTMLElement): boolean {
  if (element.tabIndex < 0) return false;
  if ("disabled" in element && (element as HTMLButtonElement).disabled) return false;
  try {
    if (element.matches(":disabled")) return false;
  } catch {
    // Ignore selector engines without :disabled support.
  }

  let current: HTMLElement | null = element;
  while (current && current !== boundary) {
    if (current.hidden || current.hasAttribute("hidden")) return false;
    if (current.hasAttribute("inert") || (current as HTMLElement & { inert?: boolean }).inert) return false;
    if (current.getAttribute("aria-hidden") === "true") return false;
    if (
      current.parentElement?.tagName === "DETAILS"
      && !(current.parentElement as HTMLDetailsElement).open
      && current.tagName !== "SUMMARY"
    ) {
      return false;
    }
    if (typeof window !== "undefined" && typeof window.getComputedStyle === "function") {
      const style = window.getComputedStyle(current);
      if (style.display === "none" || style.visibility === "hidden" || style.visibility === "collapse") {
        return false;
      }
    }
    current = current.parentElement;
  }

  // Only enforce layout-box presence when the dialog panel itself has layout geometry
  // (jsdom returns empty DOMRectLists for all elements).
  if (boundary.getClientRects().length > 0 && element.getClientRects().length === 0) {
    return false;
  }
  return true;
}

function getFocusableElements(panel: HTMLElement): HTMLElement[] {
  return [...panel.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)].filter((element) =>
    isElementFocusable(element, panel),
  );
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
 * Lux 模态壳：玻璃面板、accent 描边、ESC 关闭、焦点回收。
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
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const previousFocusRef = useRef<Element | null>(typeof document === "undefined" ? null : document.activeElement);
  const baseId = useId();
  const titleId = `${baseId}-title`;
  const descriptionId = description === undefined ? undefined : `${baseId}-description`;

  useLayoutEffect(() => {
    const panel = panelRef.current;
    if (!panel) return;
    openDialogStack.push(panel);
    lockBodyScroll();
    const previous = previousFocusRef.current;
    if (!panel.contains(document.activeElement)) {
      panel.focus();
    }
    return () => {
      const index = openDialogStack.indexOf(panel);
      if (index !== -1) openDialogStack.splice(index, 1);
      unlockBodyScroll();
      const active = document.activeElement;
      const activeInsideRemainingDialog = openDialogStack.some((other) => other.contains(active));
      const anotherDialogMounted = Boolean(document.querySelector('[data-lux-control="dialog"]'));
      const topmostDialog = openDialogStack[openDialogStack.length - 1];
      if (
        !activeInsideRemainingDialog
        && (!anotherDialogMounted || (topmostDialog !== undefined && topmostDialog.contains(previous)))
        && previous instanceof HTMLElement
        && previous.isConnected
        && !panel.contains(previous)
      ) {
        previous.focus();
      }
    };
  }, []);

  useEffect(() => {
    const panel = panelRef.current;
    if (!panel || typeof document === "undefined") return;

    const handleKeyDown = (event: KeyboardEvent) => {
      if (openDialogStack[openDialogStack.length - 1] !== panel) return;
      if (event.defaultPrevented || event.isComposing) return;

      if (event.key === "Escape") {
        if (onCloseRef.current) {
          event.preventDefault();
          event.stopPropagation();
          onCloseRef.current();
        }
        return;
      }

      if (event.key !== "Tab") return;

      const focusable = getFocusableElements(panel);
      if (focusable.length === 0) {
        event.preventDefault();
        panel.focus();
        return;
      }

      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement;
      const activeInsidePanel = active !== null && panel.contains(active);

      if (!activeInsidePanel || active === panel || !focusable.includes(active as HTMLElement)) {
        event.preventDefault();
        (event.shiftKey ? last : first)?.focus();
        return;
      }

      if (event.shiftKey && active === first) {
        event.preventDefault();
        last?.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first?.focus();
      }
    };

    document.addEventListener("keydown", handleKeyDown);
    return () => document.removeEventListener("keydown", handleKeyDown);
  }, []);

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
