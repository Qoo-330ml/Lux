import { useEffect, useId, useLayoutEffect, useRef, useState, type CSSProperties, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { Ban, Coins, KeyRound, ShieldCheck, Trash2, UserCheck } from "lucide-react";
import { Link } from "react-router-dom";
import type { AdminUser, AdminUserSortBy } from "../../../lib/api/types";
import { LuxButton, LuxIconButton, luxButtonClass } from "../../../components/ui";
import { formatRelativeTime } from "./format";
import { formatHexExpiry, formatHexIpThreshold, resolveUserDisabledState, type HexAdminUserSummary } from "./hex-membership";

function getEnabledMenuItems(menu: HTMLElement | null): HTMLElement[] {
  if (!menu) return [];
  return [...menu.querySelectorAll<HTMLElement>('[role="menuitem"]')].filter(
    (item) => !item.hasAttribute("disabled") && item.getAttribute("aria-disabled") !== "true",
  );
}

export function ActiveUserRow({ user, membership, sortBy = "lastActivityAt", graceDays, selected, isCurrentUser = false, disabled, menuOpen, onSelect, onToggleMenu, onCloseMenu, onDisable, onEnable, onDelete, onCopyPermission, onCopyPreference }: {
  user: AdminUser;
  membership?: HexAdminUserSummary;
  sortBy?: AdminUserSortBy;
  graceDays?: number;
  selected: boolean;
  isCurrentUser?: boolean;
  disabled: boolean;
  menuOpen: boolean;
  onSelect: (selected: boolean) => void;
  onToggleMenu: () => void;
  onCloseMenu: () => void;
  onDisable: () => void;
  onEnable: () => void;
  onDelete: () => void;
  onCopyPermission: (trigger?: HTMLButtonElement | null) => void;
  onCopyPreference: (trigger?: HTMLButtonElement | null) => void;
}) {
  const displayName = user.displayName || user.usernameNormalized;
  const detailHref = `/admin/users/${encodeURIComponent(user.id)}`;
  const { isDisabled } = resolveUserDisabledState(user, membership);
  const timestamp = sortBy === "lastLoginAt"
    ? user.lastLoginAt
    : sortBy === "createdAt"
      ? user.createdAt
      : user.lastActivityAt;
  return (
    <tr className={`lux-users-row${selected ? " is-selected" : ""}${isDisabled ? " is-disabled" : ""}`}>
      <td className="lux-users-col-check">
        <label className="lux-admin-user-select" title={isCurrentUser ? "当前登录账号不可参与批量操作" : undefined}>
          <input
            type="checkbox"
            aria-label={isCurrentUser ? `当前登录账号${displayName}不可批量选择` : `选择${displayName}`}
            checked={selected}
            disabled={disabled || isCurrentUser}
            onChange={(event) => onSelect(event.target.checked)}
          />
          <span className="lux-visually-hidden">选择账户参与当前页批量操作</span>
        </label>
      </td>
      <td>
        <div className="lux-users-account">
          <Link className="lux-users-avatar" to={detailHref} tabIndex={-1} aria-hidden="true">{avatarInitial(user)}</Link>
          <div className="lux-users-account-copy">
            <div className="lux-users-account-head">
              <Link className="lux-users-account-name" to={detailHref}>{displayName}</Link>
              {membership?.groups?.map((groupName) => (
                <span key={groupName} className="lux-users-tag is-group">{groupName}</span>
              ))}
            </div>
            <span className="lux-users-account-meta"><Link className="lux-users-account-username" to={detailHref} tabIndex={-1} aria-hidden="true">@{user.usernameNormalized}</Link>{user.email ? ` · ${user.email}` : ""}</span>
          </div>
        </div>
      </td>
      <td className="lux-users-col-access">
        <div className="lux-users-tags">{accessTags(user)}</div>
      </td>
      <td className="lux-users-col-membership">
        <Link className="lux-users-membership-cell" to={`${detailHref}?section=membership`}>
          {membership ? (() => {
            const expiry = formatHexExpiry(membership);
            const ip = formatHexIpThreshold(membership);
            return (
              <>
                <span className="lux-users-membership-top">
                  <span className="lux-users-membership-points">
                    <Coins size={13} aria-hidden="true" />
                    {(membership.granules ?? 0).toLocaleString("zh-CN")} 积分
                  </span>
                  <span className={`lux-users-ip-pill${ip.isCustom ? " is-custom" : ""}`} title={`并发 IP 阈值：${ip.label}`}>
                    {ip.label}
                  </span>
                </span>
                <span className={`lux-users-membership-sub is-${expiry.tone}`}>
                  {expiry.label}
                  {(membership.checkin_streak ?? 0) > 0 ? ` · 连签 ${membership.checkin_streak} 天` : ""}
                </span>
              </>
            );
          })() : (
            <span className="lux-users-membership-sub">—</span>
          )}
        </Link>
      </td>
      <td><RelativeTime value={timestamp} /></td>
      <td><UserStatusBadge user={user} membership={membership} isCurrentUser={isCurrentUser} /></td>
      <td className="lux-users-col-actions">
        {isDisabled && !isCurrentUser ? (
          <LuxButton
            tone="primary"
            size="compact"
            type="button"
            className="lux-users-row-unban"
            aria-label={`快捷启用${displayName}`}
            disabled={disabled}
            onClick={onEnable}
          >
            <UserCheck size={14} aria-hidden="true" />
            启用
          </LuxButton>
        ) : null}
        <Link className={luxButtonClass({ tone: "secondary", size: "compact" })} to={`/admin/users/${encodeURIComponent(user.id)}`}>管理</Link>
        <UserMenu
          user={user}
          membership={membership}
          graceDays={graceDays}
          isCurrentUser={isCurrentUser}
          open={menuOpen}
          disabled={disabled}
          onToggle={onToggleMenu}
          onClose={onCloseMenu}
          onDisable={onDisable}
          onEnable={onEnable}
          onDelete={onDelete}
          onCopyPermission={onCopyPermission}
          onCopyPreference={onCopyPreference}
        />
      </td>
    </tr>
  );
}

export function UserMenu({ user, membership, graceDays, isCurrentUser = false, open, disabled, onToggle, onClose, onDisable, onEnable, onDelete, onCopyPermission, onCopyPreference }: {
  user: AdminUser;
  membership?: HexAdminUserSummary;
  graceDays?: number;
  isCurrentUser?: boolean;
  open: boolean;
  disabled: boolean;
  onToggle: () => void;
  onClose: () => void;
  onDisable: () => void;
  onEnable: () => void;
  onDelete: () => void;
  onCopyPermission: (trigger?: HTMLButtonElement | null) => void;
  onCopyPreference: (trigger?: HTMLButtonElement | null) => void;
}) {
  const displayName = user.displayName || user.usernameNormalized;
  const { isDisabled } = resolveUserDisabledState(user, membership);
  const wrapRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const pendingFocusRef = useRef<"first" | "last">("first");
  const menuId = useId();
  const [menuStyle, setMenuStyle] = useState<CSSProperties | undefined>(undefined);

  useEffect(() => {
    if (!open) return;
    const items = getEnabledMenuItems(menuRef.current);
    const target = pendingFocusRef.current === "last" ? items[items.length - 1] : items[0];
    pendingFocusRef.current = "first";
    target?.focus();
  }, [open]);

  useLayoutEffect(() => {
    if (!open) {
      setMenuStyle(undefined);
      return;
    }
    const updatePosition = () => {
      const trigger = triggerRef.current ?? wrapRef.current?.querySelector("button");
      if (!trigger) return;
      const rect = trigger.getBoundingClientRect();
      if (rect.width === 0 && rect.height === 0) return;
      const menuWidth = 196;
      const estimatedHeight = 224;
      const gap = 6;
      const viewportWidth = window.innerWidth || document.documentElement.clientWidth || 1280;
      const viewportHeight = window.innerHeight || document.documentElement.clientHeight || 800;
      const left = Math.min(Math.max(8, rect.right - menuWidth), Math.max(8, viewportWidth - menuWidth - 8));
      const openUp = rect.bottom + gap + estimatedHeight > viewportHeight && rect.top - gap - estimatedHeight > 8;
      setMenuStyle(
        openUp
          ? { position: "fixed", left, bottom: Math.max(8, viewportHeight - rect.top + gap), top: "auto", right: "auto" }
          : { position: "fixed", left, top: Math.min(rect.bottom + gap, Math.max(8, viewportHeight - estimatedHeight - 8)), right: "auto", bottom: "auto" },
      );
    };
    updatePosition();
    window.addEventListener("resize", updatePosition);
    window.addEventListener("scroll", updatePosition, true);
    return () => {
      window.removeEventListener("resize", updatePosition);
      window.removeEventListener("scroll", updatePosition, true);
    };
  }, [open]);

  function handleTriggerKeyDown(event: ReactKeyboardEvent<HTMLButtonElement>) {
    if (disabled) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      if (open) {
        getEnabledMenuItems(menuRef.current)[0]?.focus();
      } else {
        pendingFocusRef.current = "first";
        onToggle();
      }
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      if (open) {
        const items = getEnabledMenuItems(menuRef.current);
        items[items.length - 1]?.focus();
      } else {
        pendingFocusRef.current = "last";
        onToggle();
      }
    } else if (event.key === "Escape" && open) {
      event.preventDefault();
      event.stopPropagation();
      onClose();
      triggerRef.current?.focus();
    }
  }

  function handleMenuKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      onClose();
      triggerRef.current?.focus();
      return;
    }
    if (event.key === "Tab") {
      onClose();
      return;
    }
    const items = getEnabledMenuItems(menuRef.current);
    if (!items.length) return;
    const currentIndex = items.indexOf(document.activeElement as HTMLElement);
    if (event.key === "ArrowDown") {
      event.preventDefault();
      items[currentIndex < 0 ? 0 : (currentIndex + 1) % items.length]?.focus();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      items[currentIndex < 0 ? items.length - 1 : (currentIndex - 1 + items.length) % items.length]?.focus();
    } else if (event.key === "Home") {
      event.preventDefault();
      items[0]?.focus();
    } else if (event.key === "End") {
      event.preventDefault();
      items[items.length - 1]?.focus();
    }
  }

  function runMenuAction(action: () => void) {
    onClose();
    action();
  }

  return (
    <div ref={wrapRef} className="lux-users-menu-wrap" data-user-menu>
      <LuxIconButton
        ref={triggerRef}
        className="lux-icon-button-small"
        type="button"
        aria-label={`更多操作：${displayName}`}
        aria-expanded={open}
        aria-haspopup="menu"
        aria-controls={open ? menuId : undefined}
        onClick={onToggle}
        onKeyDown={handleTriggerKeyDown}
        disabled={disabled}
      >
        <MenuDots />
      </LuxIconButton>
      {open ? (
        <div ref={menuRef} id={menuId} className="lux-users-menu" role="menu" style={menuStyle} onKeyDown={handleMenuKeyDown}>
          <Link role="menuitem" to={`/admin/users/${encodeURIComponent(user.id)}`} onClick={onClose}>查看详情</Link>
          <Link role="menuitem" to={`/admin/users/${encodeURIComponent(user.id)}?section=membership`} onClick={onClose}><Coins size={14} aria-hidden="true" />会员与积分</Link>
          <button role="menuitem" type="button" onClick={() => runMenuAction(() => onCopyPermission(triggerRef.current))}><ShieldCheck size={14} aria-hidden="true" />复制权限…</button>
          <button role="menuitem" type="button" onClick={() => runMenuAction(() => onCopyPreference(triggerRef.current))}><KeyRound size={14} aria-hidden="true" />复制偏好…</button>
          <div className="lux-users-menu-divider" role="separator" />
          {isDisabled ? (
            <button role="menuitem" type="button" aria-label={`启用${displayName}账户`} onClick={() => runMenuAction(onEnable)}><UserCheck size={14} aria-hidden="true" />启用用户</button>
          ) : (
            <button
              role="menuitem"
              type="button"
              aria-label={`禁用${displayName}账户`}
              disabled={isCurrentUser}
              title={isCurrentUser ? "不能禁用当前登录的管理员账号" : undefined}
              onClick={() => runMenuAction(onDisable)}
            >
              <Ban size={14} aria-hidden="true" />禁用用户
            </button>
          )}
          <button
            role="menuitem"
            className="is-danger"
            type="button"
            aria-label={`删除${displayName}账户`}
            disabled={isCurrentUser}
            title={isCurrentUser ? "不能将当前登录的管理员账号移入回收站" : graceDays === undefined ? "按当前服务端设置移入回收站" : `移入回收站，保留 ${graceDays} 天`}
            onClick={() => runMenuAction(onDelete)}
          >
            <Trash2 size={14} aria-hidden="true" />移入回收站
          </button>
        </div>
      ) : null}
    </div>
  );
}

export function UserStatusBadge({ user, membership, isCurrentUser = false }: { user: AdminUser; membership?: HexAdminUserSummary; isCurrentUser?: boolean }) {
  const { isDisabled, reasonText: disableReason } = resolveUserDisabledState(user, membership);
  return (
    <span className="lux-users-status">
      {isDisabled
        ? <span className="lux-user-badge is-warn" title={disableReason || undefined}>已禁用</span>
        : <span className="lux-user-badge is-ok">正常</span>}
      {disableReason ? <span className="lux-users-status-reason" title={disableReason}>{disableReason}</span> : null}
      {isCurrentUser ? <span className="lux-user-badge">当前账号</span> : null}
      {(user.currentPlaybackCount ?? 0) > 0 ? <span className="lux-user-badge">播放中 {user.currentPlaybackCount}</span> : null}
    </span>
  );
}

export function accessTags(user: AdminUser) {
  return (
    <>
      {user.canManageServer ? <span className="lux-users-tag is-strong">管理员</span> : null}
      <span className="lux-users-tag">{user.canRemoteAccess ? "远程访问" : "仅本地"}</span>
      {user.canDownload ? <span className="lux-users-tag">允许下载</span> : null}
    </>
  );
}

export function RelativeTime({ value }: { value?: number | null }) {
  if (!value) return <span style={{ color: "var(--lux-subtle)" }}>暂无</span>;
  const date = new Date(value * 1000);
  return <time dateTime={date.toISOString()} title={date.toLocaleString()}>{formatRelativeTime(value)}</time>;
}

export function avatarInitial(user: AdminUser): string {
  const name = user.displayName || user.usernameNormalized || "?";
  return name.trim().slice(0, 1).toUpperCase();
}

function MenuDots() {
  return (
    <svg width="17" height="17" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <circle cx="6" cy="12" r="1.6" /><circle cx="12" cy="12" r="1.6" /><circle cx="18" cy="12" r="1.6" />
    </svg>
  );
}
