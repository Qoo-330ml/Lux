import "../../user-management.css";
import { ArrowLeft, ShieldAlert, Unlock } from "lucide-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { Link, useParams, useSearchParams } from "react-router-dom";
import { LuxButton, useLuxConfirm } from "../../../../components/ui";
import { api } from "../../../../lib/api/client";
import { queryKeys } from "../../../../lib/api/query-keys";
import type { AdminUser } from "../../../../lib/api/types";
import { PluginUiFrame } from "../../../plugins/PluginUiFrame";
import { formatRelativeTime, formatTimestamp } from "../../users/format";
import { fetchHexAdminUsers, findHexUserSummary, hexAdminUsersQueryKey, resolveUserDisabledState } from "../../users/hex-membership";
import { AdminUserManagementState } from "../AdminUserManagementState";
import { AdminUserActivityPanel } from "./ActivityPanel";
import { AdminUserContentRestrictionSection } from "./ContentRestrictionSection";
import { AdminUserLifecycleActions } from "./LifecycleActions";
import { AdminUserMediaRequestPolicySection } from "./MediaRequestPolicySection";
import { AdminUserAccountValiditySection } from "./AccountValiditySection";
import { AdminUserPasswordPanel } from "./PasswordPanel";
import { AdminUserPermissionsSection } from "./PermissionsSection";
import { AdminUserPlaybackPolicySection } from "./PlaybackPolicySection";
import { AdminUserPreferencesSection } from "./PreferencesPanel";
import { AdminUserProfileEditor } from "./ProfileEditor";
import { AdminUserSessionsSection } from "./sessions/SessionsSection";

const detailSections = [
  { id: "overview", label: "概览" },
  { id: "validity", label: "有效期与分组" },
  { id: "access", label: "访问权限" },
  { id: "devices", label: "设备与访问" },
  { id: "activity", label: "活动记录" },
  { id: "preferences", label: "偏好" },
] as const;

type DetailSectionId = (typeof detailSections)[number]["id"];

const detailSectionAliases: Record<string, DetailSectionId> = {
  profile: "overview",
  permissions: "access",
  content: "access",
  playback: "access",
  overview: "overview",
  validity: "validity",
  membership: "validity",
  access: "access",
  devices: "devices",
  activity: "activity",
  preferences: "preferences",
};

export function AdminUserDetailPage() {
  const { userId = "" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const [presetRevision, setPresetRevision] = useState(0);
  const [unbanError, setUnbanError] = useState("");
  const confirm = useLuxConfirm();
  const queryClient = useQueryClient();
  const requestedSection = searchParams.get("section") ?? "overview";
  const pluginMountsQuery = useQuery({
    queryKey: queryKeys.adminPluginUiMounts,
    queryFn: () =>
      typeof api.adminPluginUiMounts === "function"
        ? api.adminPluginUiMounts()
        : Promise.resolve({ mounts: [] }),
    enabled: Boolean(userId),
    staleTime: 30_000,
    retry: false,
  });
  const pluginDetailSections = useMemo(
    () =>
      (pluginMountsQuery.data?.mounts ?? [])
        .filter((mount) => mount.placement === "admin_user_detail_section")
        .map((mount) => ({
          id: `plugin:${mount.pluginId}:${mount.mountId}`,
          label: mount.label,
          mount,
        })),
    [pluginMountsQuery.data?.mounts],
  );
  const activePluginSection = pluginDetailSections.find((item) => item.id === requestedSection);
  const sectionId: DetailSectionId = detailSectionAliases[requestedSection] ?? "overview";
  const userQuery = useQuery({
    queryKey: queryKeys.adminUser(userId),
    queryFn: () => api.adminUser(userId),
    enabled: Boolean(userId),
  });
  const hexUsersQuery = useQuery({
    queryKey: hexAdminUsersQueryKey,
    queryFn: ({ signal }) => fetchHexAdminUsers(signal),
    enabled: Boolean(userId),
    retry: false,
    staleTime: 30_000,
  });
  const user = userQuery.data?.user;
  const hexSummary = user ? findHexUserSummary(hexUsersQuery.data, user.id, user.usernameNormalized) : undefined;
  const unbanMutation = useMutation({
    mutationFn: (targetUserId: string) => api.updateAdminUser(targetUserId, { isDisabled: false }),
    onSuccess: ({ user: updated }) => {
      setUnbanError("");
      queryClient.setQueryData<{ user: AdminUser }>(queryKeys.adminUser(updated.id), (current) => {
        if (!current?.user) return { user: updated };
        const merged: AdminUser = { ...current.user, ...updated };
        if (updated.deletedAt === undefined) delete merged.deletedAt;
        if (updated.deletionPurgeAt === undefined) delete merged.deletionPurgeAt;
        return { user: merged };
      });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUsers });
      void queryClient.invalidateQueries({ queryKey: hexAdminUsersQueryKey });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserWebSessionsRoot(updated.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserEmbySessionsRoot(updated.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserPlaybackSessionsRoot(updated.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminUserDevicesRoot(updated.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.adminDashboard });
    },
    onError: (cause) => setUnbanError(cause instanceof Error ? cause.message : "启用失败"),
  });

  if (userQuery.isPending) return <AdminUserManagementState label="正在读取账户资料…" />;
  if (userQuery.error) {
    return (
      <AdminUserManagementState
        label={userQuery.error.message || "暂时无法读取账户资料。"}
        error
        onRetry={() => void userQuery.refetch()}
        retryDisabled={userQuery.isFetching}
      />
    );
  }
  if (!user) return <AdminUserManagementState label="找不到此账户，或账户已不存在。" error />;

  const displayName = user.displayName || user.usernameNormalized;
  const { isDisabled, hasReason: hasDisableReason, reasonText: disableReasonText } = resolveUserDisabledState(user, hexSummary);
  const statusLabel = user.deletedAt != null ? "回收站" : isDisabled ? "已禁用" : "正常";
  const facts = [
    `@${user.usernameNormalized}`,
    user.email ? `${user.email}${user.emailVerifiedAt ? "（已验证）" : "（未验证）"}` : "未填写邮箱",
    `最近活动 ${formatRelativeTime(user.lastActivityAt)}`,
    user.createdAt ? `加入于 ${formatTimestamp(user.createdAt)}` : null,
  ].filter((fact): fact is string => Boolean(fact));

  async function confirmEnable() {
    if (!user || unbanMutation.isPending) return;
    const message = hasDisableReason
      ? `确定要启用账户“${displayName}”吗？启用后将同步清除「${disableReasonText}」限制并恢复登录与播放权限。`
      : `确定要启用账户“${displayName}”吗？账户将恢复登录。`;
    if (!(await confirm(message))) return;
    setUnbanError("");
    unbanMutation.mutate(user.id);
  }

  return (
    <div className="lux-admin-page lux-users-page lux-users-detail">
      <Link className="lux-users-detail-back" to="/admin/users"><ArrowLeft size={15} aria-hidden="true" />用户与权限</Link>
      <header className="lux-users-detail-head">
        <div className="lux-users-detail-identity">
          <span className="lux-users-avatar is-large" aria-hidden="true">{avatarInitial(displayName)}</span>
          <div className="lux-users-detail-copy">
            <div className="lux-users-detail-name">
              <h1>{displayName}</h1>
              <span className={user.deletedAt != null || isDisabled ? "lux-user-badge is-warn" : "lux-user-badge is-ok"}>{statusLabel}</span>
              {user.canManageServer ? <span className="lux-users-tag is-strong">管理员</span> : null}
            </div>
            <p className="lux-users-detail-facts">
              {facts.map((fact) => <span key={fact}>{fact}</span>)}
            </p>
            <div className="lux-users-tags lux-users-detail-tags">
              {[
                user.canRemoteAccess ? "允许远程访问" : "仅本地访问",
                user.canDownload ? "允许下载" : "禁止下载",
                user.presetSource ? `预设：${user.presetSource}` : null,
                (user.currentPlaybackCount ?? 0) > 0 ? `播放中 ${user.currentPlaybackCount} 路` : null,
              ].filter((tag): tag is string => Boolean(tag)).map((tag) => <span key={tag} className="lux-users-tag">{tag}</span>)}
            </div>
          </div>
        </div>
      </header>
      {isDisabled ? (
        <section className="lux-users-ban-banner" role="region" aria-label="账号禁用提醒">
          <div className="lux-users-ban-banner-copy">
            <ShieldAlert size={18} aria-hidden="true" className="lux-users-ban-banner-icon" />
            <div>
              <strong>该账号当前已禁用</strong>
              <p>
                {hasDisableReason
                  ? `禁用原因：${disableReasonText}。启用后将同步清除该限制并恢复登录与播放权限。`
                  : "该用户当前无法登录或播放，可在此直接恢复启用。"}
              </p>
              {unbanError ? <p className="lux-error-copy" role="alert">操作失败：{unbanError}</p> : null}
            </div>
          </div>
          <div className="lux-users-ban-banner-actions">
            <LuxButton
              tone="primary"
              size="compact"
              type="button"
              onClick={() => void confirmEnable()}
              disabled={unbanMutation.isPending}
            >
              <Unlock size={14} aria-hidden="true" />
              {unbanMutation.isPending ? "启用中…" : "立即启用"}
            </LuxButton>
          </div>
        </section>
      ) : null}
      <nav className="lux-users-segments" aria-label="用户详情分区">
        {detailSections.map((item) => (
          <button
            key={item.id}
            type="button"
            aria-current={!activePluginSection && item.id === sectionId ? "page" : undefined}
            onClick={() => setSearchParams({ section: item.id })}
          >
            {item.label}
          </button>
        ))}
        {pluginDetailSections.map((item) => (
          <button
            key={item.id}
            type="button"
            aria-current={activePluginSection?.id === item.id ? "page" : undefined}
            onClick={() => setSearchParams({ section: item.id })}
          >
            {item.label}
          </button>
        ))}
      </nav>
      <div className="lux-users-detail-body">
        {activePluginSection ? (
          <PluginUiFrame
            key={`${activePluginSection.id}-${user.id}`}
            mount={activePluginSection.mount}
            query={{ userId: user.id }}
            compact
          />
        ) : sectionId === "overview" ? (
          <>
            <AdminUserProfileEditor key={`profile-${user.id}`} user={user} />
            <AdminUserLifecycleActions key={`lifecycle-${user.id}`} user={user} hexSummary={hexSummary} />
            <AdminUserPasswordPanel key={`password-${user.id}`} user={user} />
          </>
        ) : sectionId === "validity" ? (
          <AdminUserAccountValiditySection key={`validity-${user.id}`} user={user} />
        ) : sectionId === "access" ? (
          <>
            <AdminUserPermissionsSection
              key={`permissions-${user.id}`}
              user={user}
              presetRevision={presetRevision}
              onPresetApplied={() => setPresetRevision((current) => current + 1)}
            />
            <AdminUserPlaybackPolicySection key={`playback-${user.id}`} user={user} resetToken={presetRevision} />
            <AdminUserMediaRequestPolicySection key={`media-request-${user.id}`} user={user} />
            <AdminUserContentRestrictionSection key={`content-${user.id}`} user={user} />
          </>
        ) : sectionId === "devices" ? (
          <AdminUserSessionsSection key={`devices-${user.id}`} user={user} />
        ) : sectionId === "activity" ? (
          <AdminUserActivityPanel key={`activity-${user.id}`} user={user} />
        ) : (
          <AdminUserPreferencesSection key={`preferences-${user.id}`} user={user} />
        )}
      </div>
    </div>
  );
}

function avatarInitial(name: string): string {
  return name.trim().slice(0, 1).toUpperCase() || "?";
}
