import { X } from "lucide-react";
import { useEffect, useId, useRef, type FormEvent, type RefObject } from "react";
import { LuxButton, LuxIconButton, LuxSwitch, LuxTextField } from "../../../components/ui";

export type CreateUserFormState = {
  username: string;
  displayName: string;
  password: string;
  isAdmin: boolean;
};

const FOCUSABLE_SELECTOR =
  "button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])";

function getFocusableElements(container: HTMLElement | null): HTMLElement[] {
  if (!container) return [];
  return [...container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)].filter(
    (element) => !element.hasAttribute("hidden") && element.getAttribute("aria-hidden") !== "true",
  );
}

export function CreateUserDrawer({
  form,
  formError,
  pending,
  firstFieldRef,
  onChange,
  onClose,
  onSubmit,
}: {
  form: CreateUserFormState;
  formError: string;
  pending: boolean;
  firstFieldRef: RefObject<HTMLInputElement | null>;
  onChange: (next: CreateUserFormState) => void;
  onClose: () => void;
  onSubmit: (event: FormEvent) => void;
}) {
  const drawerRef = useRef<HTMLElement>(null);
  const previousFocusRef = useRef<Element | null>(typeof document === "undefined" ? null : document.activeElement);
  const pendingRef = useRef(pending);
  pendingRef.current = pending;
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;
  const titleId = useId();

  useEffect(() => {
    const drawer = drawerRef.current;
    const previous = previousFocusRef.current;
    if (firstFieldRef.current) {
      firstFieldRef.current.focus();
    } else if (drawer && !drawer.contains(document.activeElement)) {
      drawer.focus();
    }

    function handleKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        if (!pendingRef.current) onCloseRef.current();
        return;
      }
      if (event.key !== "Tab") return;
      const focusable = getFocusableElements(drawerRef.current);
      if (focusable.length === 0) {
        event.preventDefault();
        drawerRef.current?.focus();
        return;
      }
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      const active = document.activeElement;
      if (!drawerRef.current?.contains(active)) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
        return;
      }
      if (event.shiftKey && (active === first || active === drawerRef.current)) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first.focus();
      }
    }

    document.addEventListener("keydown", handleKeyDown);
    return () => {
      document.removeEventListener("keydown", handleKeyDown);
      if (previous instanceof HTMLElement && previous.isConnected && !drawer?.contains(previous)) {
        previous.focus();
      }
    };
  }, [firstFieldRef]);

  function requestClose() {
    if (pending) return;
    onClose();
  }

  return (
    <>
      <div className="lux-users-drawer-scrim" onClick={requestClose} aria-hidden="true" />
      <aside
        ref={drawerRef}
        className="lux-users-drawer"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        tabIndex={-1}
      >
        <div className="lux-users-drawer-head">
          <div><h2 id={titleId}>创建用户</h2><p>创建后可在用户详情里配置权限，或直接应用角色预设。</p></div>
          <LuxIconButton className="lux-icon-button-small" type="button" aria-label="关闭创建用户" onClick={requestClose} disabled={pending}><X size={16} aria-hidden="true" /></LuxIconButton>
        </div>
        <form className="lux-admin-form lux-users-drawer-form" onSubmit={onSubmit} aria-label="创建用户" aria-busy={pending}>
          <div className="lux-users-drawer-body">
            <label>用户名<LuxTextField ref={firstFieldRef} value={form.username} disabled={pending} onChange={(event) => onChange({ ...form, username: event.target.value })} autoComplete="off" /></label>
            <label>显示名称<LuxTextField value={form.displayName} disabled={pending} onChange={(event) => onChange({ ...form, displayName: event.target.value })} /></label>
            <label>初始密码<LuxTextField type="password" value={form.password} disabled={pending} onChange={(event) => onChange({ ...form, password: event.target.value })} autoComplete="new-password" /></label>
            <LuxSwitch className="lux-admin-toggle" checked={form.isAdmin} disabled={pending} onChange={(event) => onChange({ ...form, isAdmin: event.target.checked })} label="服务器管理员" />
            <p className="lux-admin-muted" style={{ margin: 0, fontSize: ".72rem", lineHeight: 1.55 }}>用户名创建后不可修改；初始密码需要用户首次登录后自行更换。</p>
            {formError ? <p className="lux-error-copy" role="alert">{formError}</p> : null}
          </div>
          <div className="lux-users-drawer-foot">
            <LuxButton tone="secondary" type="button" onClick={requestClose} disabled={pending}>取消</LuxButton>
            <LuxButton tone="primary" type="submit" disabled={pending}>{pending ? "创建中…" : "创建用户"}</LuxButton>
          </div>
        </form>
      </aside>
    </>
  );
}
