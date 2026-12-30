import type { NewUserPermissions } from "./admin-settings";
import type { LuxUser } from "./auth";
import type { AdminUserLibraryAccessMode } from "./common";

export type AdminUser = LuxUser & {
  isDisabled: boolean;
  disabledReason?: string | null;
  disabledMessage?: string | null;
  disabledAt?: number | null;
  isAdmin: boolean;
  email?: string | null;
  emailVerifiedAt?: number | null;
  deletedAt?: number | null;
  deletionPurgeAt?: number | null;
  createdAt?: number;
  lastLoginAt?: number | null;
  lastActivityAt?: number | null;
  currentPlaybackCount?: number;
  presetSource?: string | null;
  presetSourceDetails?: AdminUserPermissionPresetSourceDetails | null;
};

export type AdminUserWebSession = {
  id: string;
  createdAt: number;
  updatedAt: number;
  expiresAt: number;
  lastSeenAt: number | null;
  isCurrent: boolean;
};

export type AdminUserWebSessionPage = {
  sessions: AdminUserWebSession[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminUserEmbySession = {
  id: string;
  deviceId: string;
  deviceName: string;
  deviceType: string | null;
  clientName: string;
  clientVersion: string;
  createdAt: number;
  updatedAt: number;
  lastSeenAt: number | null;
};

export type AdminUserEmbySessionPage = {
  sessions: AdminUserEmbySession[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminUserEmbySessionRevokeAllResponse = {
  revokedCount: number;
};

export type AdminUserDeviceIpLocation = {
  country: string | null;
  province: string | null;
  city: string | null;
  isp: string | null;
};

export type AdminUserDevice = {
  deviceId: string;
  hasActiveLogin: boolean;
  deviceName: string | null;
  deviceType: string | null;
  clientName: string;
  clientVersion: string | null;
  firstSeenAt: number;
  lastSeenAt: number;
  lastRemoteIp: string | null;
  lastRemoteIpLocation: AdminUserDeviceIpLocation | null;
};

export type AdminUserDevicePage = {
  devices: AdminUserDevice[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminUserAccessBlacklistRuleType = "DEVICE" | "CLIENT" | "IP_CIDR";

export type AdminUserAccessBlacklistRule = {
  id: string;
  userId: string | null;
  ruleType: AdminUserAccessBlacklistRuleType;
  matchValue: string;
  isEnabled: boolean;
  createdBy: string | null;
  createdAt: number;
  updatedAt: number;
};

export type AdminUserAccessBlacklistRulesPage = {
  rules: AdminUserAccessBlacklistRule[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type CreateAdminUserAccessBlacklistRuleInput = {
  ruleType: AdminUserAccessBlacklistRuleType;
  matchValue: string;
  isEnabled?: boolean;
};

export type AdminUserActivityEvent = {
  id: string;
  userId: string;
  actorUserId: string | null;
  eventType: string;
  targetType: string | null;
  targetId: string | null;
  metadata: Record<string, unknown>;
  occurredAt: number;
};

export type AdminUserActivityPage = {
  events: AdminUserActivityEvent[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminUserActivityQuery = {
  page?: number;
  pageSize?: number;
  eventType?: string;
  from?: number;
  to?: number;
};

export type AdminContentRestrictionIndexStatus = {
  totalItems: number;
  indexedItems: number;
  pendingItems: number;
};

export type AdminUserContentRestrictionPolicy = {
  ratingSystem: "MPA" | "TVPG" | "BBFC";
  maximumRating: string | null;
  allowUnrated: boolean;
  allowedTags: string[];
  blockedTags: string[];
  version: number;
  updatedAt: number;
};

export type AdminUserContentRestrictionUpdateInput = Omit<
  AdminUserContentRestrictionPolicy,
  "version" | "updatedAt"
> & {
  expectedVersion: number;
};

export type AdminUserContentRestrictionsResponse = {
  policy: AdminUserContentRestrictionPolicy | null;
};

export type AdminUserPermissionPresetSourceDetails = {
  id: string;
  name: string;
  version: number;
  appliedAt: number;
};

export type AdminUserPlaybackPolicy = {
  canPlay: boolean;
  maxSimultaneousPlaybacks: number;
  allowRemux: boolean;
  allowAudioTranscode: boolean;
  allowVideoTranscode: boolean;
};


export type AdminUserLibraryAccess = {
  libraryAccessMode: AdminUserLibraryAccessMode;
  libraryIds: string[];
};

export type AdminUserLibraryAccessUpdateResult = AdminUserLibraryAccess & {
  userId: string;
};

export type AdminUserInvitationStatus = "PENDING" | "ACCEPTED" | "REVOKED" | "EXPIRED";

export type AdminUserInvitation = {
  id: string;
  recipientEmail: string;
  createdByUserId: string | null;
  acceptedUserId: string | null;
  status: AdminUserInvitationStatus;
  presetId: string;
  presetName: string;
  presetVersion: number;
  expiresAt: number;
  acceptedAt: number | null;
  revokedAt: number | null;
  createdAt: number;
  updatedAt: number;
};

export type AdminUserInvitationStatusFilter = "all" | "pending" | "accepted" | "revoked" | "expired";

export type AdminUserInvitationListQuery = {
  page?: number;
  pageSize?: number;
  status?: AdminUserInvitationStatusFilter;
};

export type AdminUserInvitationPage = {
  invitations: AdminUserInvitation[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type CreateAdminUserInvitationInput = {
  recipientEmail: string;
  presetId: string;
};

export type CreateAdminUserInvitationResponse = {
  invitation: AdminUserInvitation;
  invitationUrl: string;
  emailQueued: boolean;
};

export type ResendAdminUserInvitationResponse = {
  emailQueued: boolean;
};

export type RevokeAdminUserInvitationResponse = {
  revoked: boolean;
};

export type AdminUserRegistration = {
  id: string;
  recipientEmail: string;
  status: "PENDING_APPROVAL";
  createdAt: number;
  emailVerifiedAt: number;
  permissions: NewUserPermissions;
};

export type AdminUserRegistrationListQuery = {
  page?: number;
  pageSize?: number;
};

export type AdminUserRegistrationPage = {
  requests: AdminUserRegistration[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminUserRegistrationApprovalInput = {
  permissions: NewUserPermissions;
};

export type AdminUserRegistrationApprovalResponse = {
  approved: true;
  userId: string;
};

export type AdminUserRegistrationRejectionResponse = {
  rejected: true;
};

export type AdminUserListStatus = "all" | "active" | "disabled" | "deleted";
export type AdminUserSortBy = "createdAt" | "lastLoginAt" | "lastActivityAt";
export type AdminUserSortOrder = "asc" | "desc";

export type AdminUserListQuery = {
  page: number;
  pageSize: number;
  search?: string;
  status: AdminUserListStatus;
  sortBy: AdminUserSortBy;
  sortOrder: AdminUserSortOrder;
};

export type AdminUserListResponse = {
  users: AdminUser[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminUserPermissionPreset = {
  id: string;
  name: string;
  description: string | null;
  version: number;
  isBuiltin: boolean;
  isAdmin: boolean;
  canManageServer: boolean;
  permissions: NewUserPermissions;
};

export type AdminUserPermissionPresetInput = {
  name: string;
  description: string | null;
  isAdmin: boolean;
  canManageServer: boolean;
  permissions: NewUserPermissions;
};

export type AdminUserPermissionPresetBatchErrorCode =
  | "INVALID_USER_ID"
  | "USER_NOT_FOUND"
  | "LAST_MANAGER"
  | "INVALID_SNAPSHOT"
  | "STORAGE_UNAVAILABLE";

export type AdminUserPermissionPresetBatchResponse = {
  preset: {
    id: string;
    name: string;
    version: number;
  };
  results: Array<{
    userId: string;
    success: boolean;
    errorCode: AdminUserPermissionPresetBatchErrorCode | null;
  }>;
};

export type AdminUserStatusBatchErrorCode =
  | "INVALID_USER_ID"
  | "USER_NOT_FOUND"
  | "LAST_MANAGER"
  | "STORAGE_UNAVAILABLE";

export type AdminUserStatusBatchResponse = {
  isDisabled: boolean;
  results: Array<{
    userId: string;
    success: boolean;
    errorCode: AdminUserStatusBatchErrorCode | null;
  }>;
};

export type AdminAccountPreferenceCopyGroups = {
  appearance: boolean;
  home: boolean;
  playback: boolean;
  libraryOrder: boolean;
};

export type AdminAccountPreferenceCopyPreviewInput = {
  sourceUserId: string;
  targetUserIds: string[];
  groups: AdminAccountPreferenceCopyGroups;
};

export type AdminAccountPreferenceCopyApplyInput = {
  sourceUserId: string;
  sourceExpectedVersion: number;
  targets: Array<{ userId: string; expectedVersion: number }>;
  groups: AdminAccountPreferenceCopyGroups;
};

export type AdminAccountPreferenceCopyPreview = {
  sourceUserId: string;
  sourceVersion: number;
  sourceSnapshot: {
    appearance?: { theme: string; accentColor: string };
    home?: { showMediaLibraries: boolean; showContinueWatching: boolean };
    playback?: {
      audioLanguage: string;
      subtitleLanguage: string;
      autoPlayNextEpisode: boolean;
      playedPercent: number;
    };
    libraryOrder?: string[];
  };
  targets: Array<{ userId: string; expectedVersion: number; libraryOrder?: string[] }>;
  groups: AdminAccountPreferenceCopyGroups;
};

export type AdminAccountPreferenceCopyErrorCode =
  | "USER_UNAVAILABLE"
  | "VERSION_CONFLICT"
  | "INVALID_PREFERENCES"
  | "STORAGE_UNAVAILABLE";

export type AdminAccountPreferenceCopyBatchResponse = {
  sourceUserId: string;
  sourceVersion: number;
  results: Array<{
    userId: string;
    success: boolean;
    errorCode: AdminAccountPreferenceCopyErrorCode | null;
  }>;
};

export type AdminUserPermissionCopyGroups = {
  library: boolean;
  content: boolean;
  playback: boolean;
};

export type AdminUserPermissionCopyPreviewInput = {
  sourceUserId: string;
  targetUserIds: string[];
  groups: AdminUserPermissionCopyGroups;
};

export type AdminUserPermissionCopyApplyInput = {
  sourceUserId: string;
  sourceVersion: string;
  targets: Array<{ userId: string; expectedVersion: string }>;
  groups: AdminUserPermissionCopyGroups;
};

export type AdminUserPermissionCopySnapshot = {
  library?: {
    accessMode: AdminUserLibraryAccessMode;
    libraryIds: string[];
  };
  content?: {
    ratingSystem: string;
    maximumRating: string | null;
    allowUnrated: boolean;
    allowedTags: string[];
    blockedTags: string[];
    version: number;
  } | null;
  playback?: {
    canDownload: boolean;
    canPlay: boolean;
    maxSimultaneousPlaybacks: number;
    allowRemux: boolean;
    allowAudioTranscode: boolean;
    allowVideoTranscode: boolean;
  };
};

export type AdminUserPermissionCopyPreview = {
  sourceUserId: string;
  sourceVersion: string;
  sourceSnapshot: AdminUserPermissionCopySnapshot;
  targets: Array<{ userId: string; expectedVersion: string }>;
  groups: AdminUserPermissionCopyGroups;
};

export type AdminUserPermissionCopyErrorCode =
  | "USER_UNAVAILABLE"
  | "VERSION_CONFLICT"
  | "INVALID_SNAPSHOT"
  | "STORAGE_UNAVAILABLE";

export type AdminUserPermissionCopyBatchResponse = {
  sourceUserId: string;
  sourceVersion: string;
  results: Array<{
    userId: string;
    success: boolean;
    errorCode: AdminUserPermissionCopyErrorCode | null;
  }>;
};
