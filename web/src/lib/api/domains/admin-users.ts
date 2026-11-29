import type {
  AccountPreferences,
  AdminContentRestrictionIndexStatus,
  AdminUserContentRestrictionsResponse,
  AdminUserContentRestrictionUpdateInput,
  AdminUserActivityPage,
  AdminUserActivityQuery,
  AdminUserAccessBlacklistRulesPage,
  AdminUserAccessBlacklistRule,
  CreateAdminUserAccessBlacklistRuleInput,
  AdminUser,
  AdminUserDevicePage,
  AdminUserEmbySessionPage,
  AdminUserPlaybackSessionPage,
  AdminUserEmbySessionRevokeAllResponse,
  AdminUserWebSessionPage,
  AdminUserPermissionPreset,
  AdminUserPermissionPresetBatchResponse,
  AdminUserPermissionPresetInput,
  AdminUserStatusBatchResponse,
  AdminAccountPreferenceCopyApplyInput,
  AdminAccountPreferenceCopyBatchResponse,
  AdminAccountPreferenceCopyPreview,
  AdminAccountPreferenceCopyPreviewInput,
  AdminUserPermissionCopyApplyInput,
  AdminUserPermissionCopyBatchResponse,
  AdminUserPermissionCopyPreview,
  AdminUserPermissionCopyPreviewInput,
  AdminUserLibraryAccess,
  AdminUserLibraryAccessUpdateResult,
  AdminUserPlaybackPolicy,
  AdminUserInvitationListQuery,
  AdminUserInvitationPage,
  CreateAdminUserInvitationInput,
  CreateAdminUserInvitationResponse,
  ResendAdminUserInvitationResponse,
  RevokeAdminUserInvitationResponse,
  AdminUserRegistrationApprovalInput,
  AdminUserRegistrationApprovalResponse,
  AdminUserRegistrationListQuery,
  AdminUserRegistrationPage,
  AdminUserRegistrationRejectionResponse,
  AdminUserListQuery,
  AdminUserListResponse,
} from "../types";
import { AdminLibrariesApiClient } from "./admin-libraries";

export class AdminUsersApiClient extends AdminLibrariesApiClient {
  adminUserInvitations(options: AdminUserInvitationListQuery = {}) {
    const params = new URLSearchParams({
      page: String(options.page ?? 1),
      pageSize: String(options.pageSize ?? 20),
    });
    if (options.status) params.set("status", options.status);
    return this.request<AdminUserInvitationPage>(
      `/api/v1/admin/user-invitations?${params}`,
    );
  }

  createAdminUserInvitation(input: CreateAdminUserInvitationInput) {
    return this.request<CreateAdminUserInvitationResponse>(
      "/api/v1/admin/user-invitations",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  resendAdminUserInvitation(invitationId: string, idempotencyKey: string) {
    return this.request<ResendAdminUserInvitationResponse>(
      `/api/v1/admin/user-invitations/${encodeURIComponent(invitationId)}/resend`,
      { method: "POST", headers: { "Idempotency-Key": idempotencyKey } },
    );
  }

  revokeAdminUserInvitation(invitationId: string) {
    return this.request<RevokeAdminUserInvitationResponse>(
      `/api/v1/admin/user-invitations/${encodeURIComponent(invitationId)}/revoke`,
      { method: "POST" },
    );
  }

  adminUserRegistrations(options: AdminUserRegistrationListQuery = {}) {
    const params = new URLSearchParams({
      page: String(options.page ?? 1),
      pageSize: String(options.pageSize ?? 20),
    });
    return this.request<AdminUserRegistrationPage>(
      `/api/v1/admin/user-registrations?${params}`,
    );
  }

  approveAdminUserRegistration(
    requestId: string,
    input: AdminUserRegistrationApprovalInput,
  ) {
    return this.request<AdminUserRegistrationApprovalResponse>(
      `/api/v1/admin/user-registrations/${encodeURIComponent(requestId)}/approve`,
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  rejectAdminUserRegistration(requestId: string) {
    return this.request<AdminUserRegistrationRejectionResponse>(
      `/api/v1/admin/user-registrations/${encodeURIComponent(requestId)}/reject`,
      { method: "POST" },
    );
  }

  adminUsers(options: Partial<AdminUserListQuery> = {}) {
    const params = new URLSearchParams({
      page: String(options.page ?? 1),
      pageSize: String(options.pageSize ?? 20),
      status: options.status ?? "all",
      sortBy: options.sortBy ?? "lastActivityAt",
      sortOrder: options.sortOrder ?? "desc",
    });
    if (options.search?.trim()) params.set("search", options.search.trim());
    return this.request<AdminUserListResponse>(`/api/v1/admin/users?${params}`);
  }

  adminUserPermissionPresets() {
    return this.request<{ presets: AdminUserPermissionPreset[] }>(
      "/api/v1/admin/user-permission-presets",
    );
  }

  createAdminUserPermissionPreset(input: AdminUserPermissionPresetInput) {
    return this.request<{ preset: AdminUserPermissionPreset }>(
      "/api/v1/admin/user-permission-presets",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  updateAdminUserPermissionPreset(
    presetId: string,
    version: number,
    input: AdminUserPermissionPresetInput,
  ) {
    return this.request<{ preset: AdminUserPermissionPreset }>(
      `/api/v1/admin/user-permission-presets/${encodeURIComponent(presetId)}`,
      { method: "PUT", body: JSON.stringify({ version, ...input }) },
    );
  }

  deleteAdminUserPermissionPreset(presetId: string, version: number) {
    return this.request<void>(
      `/api/v1/admin/user-permission-presets/${encodeURIComponent(presetId)}?version=${version}`,
      { method: "DELETE" },
    );
  }

  applyAdminUserPermissionPreset(userId: string, presetId: string) {
    return this.request<void>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/permission-preset`,
      { method: "POST", body: JSON.stringify({ presetId }) },
    );
  }

  applyAdminUserPermissionPresetBatch(userIds: string[], presetId: string) {
    return this.request<AdminUserPermissionPresetBatchResponse>(
      "/api/v1/admin/users/batch/permission-preset",
      { method: "POST", body: JSON.stringify({ userIds, presetId }) },
    );
  }

  updateAdminUserStatusBatch(userIds: string[], isDisabled: boolean) {
    return this.request<AdminUserStatusBatchResponse>(
      "/api/v1/admin/users/batch/status",
      { method: "POST", body: JSON.stringify({ userIds, isDisabled }) },
    );
  }

  previewAdminAccountPreferencesCopy(input: AdminAccountPreferenceCopyPreviewInput) {
    return this.request<AdminAccountPreferenceCopyPreview>(
      "/api/v1/admin/users/account-preferences/copy/preview",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  copyAdminAccountPreferences(input: AdminAccountPreferenceCopyApplyInput) {
    return this.request<AdminAccountPreferenceCopyBatchResponse>(
      "/api/v1/admin/users/account-preferences/copy",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  previewAdminUserPermissionCopy(input: AdminUserPermissionCopyPreviewInput) {
    return this.request<AdminUserPermissionCopyPreview>(
      "/api/v1/admin/users/permission-copy/preview",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  copyAdminUserPermissionGroups(input: AdminUserPermissionCopyApplyInput) {
    return this.request<AdminUserPermissionCopyBatchResponse>(
      "/api/v1/admin/users/permission-copy",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  adminUser(userId: string) {
    return this.request<{ user?: AdminUser }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}`,
    );
  }

  adminUserAccountPreferences(userId: string) {
    return this.request<AccountPreferences>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/account-preferences`,
    );
  }

  adminContentRestrictionIndexStatus() {
    return this.request<AdminContentRestrictionIndexStatus>(
      "/api/v1/admin/content-restriction-index",
    );
  }

  adminUserContentRestrictions(userId: string) {
    return this.request<AdminUserContentRestrictionsResponse>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/content-restrictions`,
    );
  }

  updateAdminUserContentRestrictions(userId: string, input: AdminUserContentRestrictionUpdateInput) {
    return this.request<AdminUserContentRestrictionsResponse>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/content-restrictions`,
      { method: "PUT", body: JSON.stringify(input) },
    );
  }

  adminUserWebSessions(userId: string, page = 1, pageSize = 50) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<AdminUserWebSessionPage>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/sessions?${params.toString()}`,
    );
  }

  revokeAdminUserWebSession(userId: string, sessionId: string) {
    return this.request<void>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/sessions/${encodeURIComponent(sessionId)}`,
      { method: "DELETE" },
    );
  }

  adminUserEmbySessions(userId: string, page = 1, pageSize = 50) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<AdminUserEmbySessionPage>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/emby-sessions?${params.toString()}`,
    );
  }

  revokeAdminUserEmbySession(userId: string, sessionId: string) {
    return this.request<void>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/emby-sessions/${encodeURIComponent(sessionId)}`,
      { method: "DELETE" },
    );
  }

  revokeAllAdminUserEmbySessions(userId: string) {
    return this.request<AdminUserEmbySessionRevokeAllResponse>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/emby-sessions`,
      { method: "DELETE" },
    );
  }

  adminUserDevices(userId: string, page = 1, pageSize = 20) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<AdminUserDevicePage>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/devices?${params.toString()}`,
    );
  }

  adminGlobalAccessBlacklistRules(page = 1, pageSize = 20) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<AdminUserAccessBlacklistRulesPage>(
      `/api/v1/admin/access-blacklist/global?${params.toString()}`,
    );
  }

  createAdminGlobalAccessBlacklistRule(input: CreateAdminUserAccessBlacklistRuleInput) {
    return this.request<AdminUserAccessBlacklistRule>("/api/v1/admin/access-blacklist/global", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  setAdminGlobalAccessBlacklistRuleEnabled(ruleId: string, isEnabled: boolean) {
    return this.request<{ id: string; isEnabled: boolean }>(
      `/api/v1/admin/access-blacklist/global/${encodeURIComponent(ruleId)}`,
      { method: "PATCH", body: JSON.stringify({ isEnabled }) },
    );
  }

  deleteAdminGlobalAccessBlacklistRule(ruleId: string) {
    return this.request<void>(
      `/api/v1/admin/access-blacklist/global/${encodeURIComponent(ruleId)}`,
      { method: "DELETE" },
    );
  }

  adminUserAccessBlacklistRules(userId: string, page = 1, pageSize = 20) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<AdminUserAccessBlacklistRulesPage>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/access-blacklist?${params.toString()}`,
    );
  }

  createAdminUserAccessBlacklistRule(userId: string, input: CreateAdminUserAccessBlacklistRuleInput) {
    return this.request<AdminUserAccessBlacklistRule>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/access-blacklist`,
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  setAdminUserAccessBlacklistRuleEnabled(userId: string, ruleId: string, isEnabled: boolean) {
    return this.request<{ id: string; isEnabled: boolean }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/access-blacklist/${encodeURIComponent(ruleId)}`,
      { method: "PATCH", body: JSON.stringify({ isEnabled }) },
    );
  }

  deleteAdminUserAccessBlacklistRule(userId: string, ruleId: string) {
    return this.request<void>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/access-blacklist/${encodeURIComponent(ruleId)}`,
      { method: "DELETE" },
    );
  }

  adminUserActivity(userId: string, query: AdminUserActivityQuery = {}) {
    const params = new URLSearchParams({
      page: String(query.page ?? 1),
      pageSize: String(query.pageSize ?? 20),
    });
    if (query.eventType !== undefined) params.set("eventType", query.eventType);
    if (query.from !== undefined) params.set("from", String(query.from));
    if (query.to !== undefined) params.set("to", String(query.to));
    return this.request<AdminUserActivityPage>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/activity?${params.toString()}`,
    );
  }

  adminUserPlaybackSessions(userId: string, page = 1, pageSize = 20) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<AdminUserPlaybackSessionPage>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/playback-sessions?${params.toString()}`,
    );
  }

  stopAdminUserPlaybackSession(userId: string, playbackId: string) {
    return this.request<void>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/playback-sessions/${encodeURIComponent(playbackId)}`,
      { method: "DELETE" },
    );
  }

  adminUserPlaybackPolicy(userId: string) {
    return this.request<{ policy: AdminUserPlaybackPolicy }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/playback-policy`,
    );
  }

  updateAdminUserPlaybackPolicy(userId: string, input: AdminUserPlaybackPolicy) {
    return this.request<{ policy: AdminUserPlaybackPolicy }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/playback-policy`,
      { method: "PUT", body: JSON.stringify(input) },
    );
  }

  adminUserAvatarUrl(userId: string, cacheKey?: string) {
    const path = `/api/v1/admin/users/${encodeURIComponent(userId)}/avatar`;
    return cacheKey ? `${path}?v=${encodeURIComponent(cacheKey)}` : path;
  }

  uploadAdminUserAvatar(userId: string, file: File) {
    return this.request<{ avatarUrl: string }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/avatar`,
      { method: "PUT", headers: { "Content-Type": file.type || "application/octet-stream" }, body: file },
    );
  }

  updateAdminUserProfile(
    userId: string,
    input: { displayName: string; email: string },
  ) {
    return this.request<{ user: AdminUser }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/profile`,
      { method: "PATCH", body: JSON.stringify(input) },
    );
  }

  createAdminUser(input: {
    username: string;
    displayName: string;
    password: string;
    isAdmin: boolean;
  }) {
    return this.request<{ user: AdminUser }>("/api/v1/admin/users", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  updateAdminUser(userId: string, input: Record<string, unknown>) {
    return this.request<{ user: AdminUser }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}`,
      { method: "PATCH", body: JSON.stringify(input) },
    );
  }

  disableAdminUser(userId: string) {
    return this.request<{ user: AdminUser }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}`,
      { method: "PATCH", body: JSON.stringify({ isDisabled: true }) },
    );
  }

  deleteAdminUser(userId: string) {
    return this.request<{ user: AdminUser }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}`,
      { method: "DELETE" },
    );
  }

  restoreAdminUser(userId: string) {
    return this.request<{ user: AdminUser }>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/restore`,
      { method: "POST" },
    );
  }

  purgeAdminUser(userId: string) {
    return this.request<void>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/purge`,
      { method: "DELETE" },
    );
  }

  adminUserLibraryAccess(userId: string) {
    return this.request<AdminUserLibraryAccess>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/libraries`,
    );
  }

  updateAdminUserLibraryAccess(userId: string, access: AdminUserLibraryAccess) {
    return this.request<AdminUserLibraryAccessUpdateResult>(
      `/api/v1/admin/users/${encodeURIComponent(userId)}/libraries`,
      { method: "PUT", body: JSON.stringify(access) },
    );
  }
}
