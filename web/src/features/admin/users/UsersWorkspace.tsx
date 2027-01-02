import "../users-workspace.css";
import { Link, useNavigate } from "react-router-dom";
import type { ReactNode } from "react";

export type UsersViewKey = "users" | "pending" | "invitations" | "groups" | "deleted";

export type PolicySectionKey = "registration" | "mail" | "defaults" | "presets" | "blocklist" | "retention" | "proxy";

const VIEW_TABS: Array<{ key: UsersViewKey; label: string; href: string }> = [
  { key: "users", label: "用户", href: "/admin/users" },
  { key: "pending", label: "待审批", href: "/admin/users?view=pending" },
  { key: "invitations", label: "邀请", href: "/admin/users?view=invitations" },
  { key: "groups", label: "用户组", href: "/admin/users?view=groups" },
  { key: "deleted", label: "回收站", href: "/admin/users?view=deleted" },
];

const POLICY_TABS: Array<{ key: string; label: string; sections: PolicySectionKey[]; href: string }> = [
  { key: "registration", label: "注册与邮件", sections: ["registration", "mail"], href: "/admin/users/settings?section=registration" },
  { key: "defaults", label: "角色与权限", sections: ["defaults", "presets"], href: "/admin/users/settings?section=defaults" },
  { key: "security", label: "安全与保留", sections: ["blocklist", "proxy", "retention"], href: "/admin/users/settings?section=blocklist" },
];

type UsersWorkspaceProps = {
  activeView?: UsersViewKey;
  activeSection?: PolicySectionKey;
  /** 标题行右侧的主操作。 */
  actions?: ReactNode;
  children: ReactNode;
};

/**
 * 「用户与权限」统一外壳：全站标准标题行 + Apple Pill 分段导航（用户 / 待审批 / 邀请 / 用户组 / 回收站 / 策略与安全）。
 * 进入策略与安全页时在主导航下方展示精简后的 3 组策略分段切换。
 */
export function UsersWorkspace({ activeView, activeSection, actions, children }: UsersWorkspaceProps) {
  const navigate = useNavigate();
  const inPolicy = activeSection !== undefined;
  const subtitle = inPolicy
    ? "配置注册审批、账号验证邮件、角色预设、访问安全与数据保留策略。"
    : "统一管理账户、待审批申请、邀请、用户组与访问策略。";

  return (
    <div className="lux-users-shell">
      <header className="lux-admin-page-heading lux-users-heading">
        <div>
          <h1>用户与权限</h1>
          <p>{subtitle}</p>
        </div>
        {actions ? <div className="lux-users-heading-actions">{actions}</div> : null}
      </header>
      <div className="lux-users-nav-stack">
        <nav className="lux-users-tabs" aria-label="用户与权限分区">
          {VIEW_TABS.map(({ key, label, href }) => (
            <button
              key={key}
              type="button"
              aria-current={!inPolicy && activeView === key ? "page" : undefined}
              onClick={() => navigate(href)}
            >
              {label}
            </button>
          ))}
          <span className="lux-users-tabs-divider" aria-hidden="true" />
          <Link
            className="lux-users-tabs-policy"
            to="/admin/users/settings"
            aria-current={inPolicy ? "page" : undefined}
          >
            策略与安全
          </Link>
        </nav>
        {inPolicy ? (
          <nav className="lux-users-subnav" aria-label="策略分组">
            {POLICY_TABS.map(({ key, label, sections, href }) => (
              <button
                key={key}
                type="button"
                aria-pressed={sections.includes(activeSection)}
                onClick={() => navigate(href)}
              >
                {label}
              </button>
            ))}
          </nav>
        ) : null}
      </div>
      <div className="lux-users-pane">{children}</div>
    </div>
  );
}
