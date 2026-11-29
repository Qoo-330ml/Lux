import { X } from "lucide-react";
import type { FormEvent, RefObject } from "react";
import { LuxButton, LuxIconButton, LuxSwitch, LuxTextField } from "../../../components/ui";

export type CreateUserFormState = {
  username: string;
  displayName: string;
  password: string;
  isAdmin: boolean;
};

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
  return (
    <>
      <div className="lux-users-drawer-scrim" onClick={onClose} aria-hidden="true" />
      <aside className="lux-users-drawer" role="dialog" aria-modal="true" aria-label="创建用户">
        <div className="lux-users-drawer-head">
          <div><h2>创建用户</h2><p>创建后可在用户详情里配置权限，或直接应用角色预设。</p></div>
          <LuxIconButton className="lux-icon-button-small" type="button" aria-label="关闭创建用户" onClick={onClose}><X size={16} aria-hidden="true" /></LuxIconButton>
        </div>
        <form className="lux-admin-form lux-users-drawer-form" onSubmit={onSubmit} aria-label="创建用户">
          <div className="lux-users-drawer-body">
            <label>用户名<LuxTextField ref={firstFieldRef} value={form.username} onChange={(event) => onChange({ ...form, username: event.target.value })} autoComplete="off" /></label>
            <label>显示名称<LuxTextField value={form.displayName} onChange={(event) => onChange({ ...form, displayName: event.target.value })} /></label>
            <label>初始密码<LuxTextField type="password" value={form.password} onChange={(event) => onChange({ ...form, password: event.target.value })} autoComplete="new-password" /></label>
            <LuxSwitch className="lux-admin-toggle" checked={form.isAdmin} onChange={(event) => onChange({ ...form, isAdmin: event.target.checked })} label="服务器管理员" />
            <p className="lux-admin-muted" style={{ margin: 0, fontSize: ".72rem", lineHeight: 1.55 }}>用户名创建后不可修改；初始密码需要用户首次登录后自行更换。</p>
            {formError ? <p className="lux-error-copy" role="alert">{formError}</p> : null}
          </div>
          <div className="lux-users-drawer-foot">
            <LuxButton tone="secondary" type="button" onClick={onClose}>取消</LuxButton>
            <LuxButton tone="primary" type="submit" disabled={pending}>{pending ? "创建中…" : "创建用户"}</LuxButton>
          </div>
        </form>
      </aside>
    </>
  );
}
