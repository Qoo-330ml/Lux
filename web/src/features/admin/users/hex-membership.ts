import { readCsrfToken } from "../../../lib/api/transport";

export interface HexAdminUserSummary {
  emby_user_id: string;
  emby_user_name: string;
  display_name?: string;
  is_disabled?: boolean;
  expires_at?: string;
  never_expires?: boolean;
  is_expired?: boolean;
  ip_threshold?: number;
  effective_ip_threshold?: number;
  groups?: string[];
  granules?: number;
  checkin_streak?: number;
  last_checkin_date?: string;
  invite_quota?: number;
  banned?: boolean;
  ban_reason?: string;
  ban_message?: string;
}

export interface HexUserGroup {
  id: string;
  name: string;
  members?: string[];
  member_count?: number;
  created_at?: string;
  updated_at?: string;
}

export interface HexWalletTransaction {
  id: string;
  emby_user_id: string;
  emby_user_name: string;
  amount_granules: number;
  balance_after: number;
  type: string;
  related_type?: string;
  related_id?: string;
  note?: string;
  operator?: string;
  created_at: string;
}

export interface HexTransactionsPage {
  data: HexWalletTransaction[];
  total: number;
  page: number;
  page_size: number;
}

export const hexAdminUsersQueryKey = ["admin", "hex-users"] as const;
export const hexUserGroupsQueryKey = ["admin", "hex-user-groups"] as const;

export function hexUserTransactionsQueryKey(userId: string, page: number) {
  return ["admin", "hex-user-transactions", userId, page] as const;
}

const TX_TYPE_LABELS: Record<string, string> = {
  checkin: "每日签到",
  grant: "系统发放",
  system_grant: "系统发放",
  welcome_gift: "新人礼包",
  cashback: "消费返积分",
  invite_rebate: "邀请首单返利",
  airdrop: "运营空投",
  coupon_claim: "领取口令红包",
  order_points_unhold: "订单退回预扣",
  order_points_refund: "退款退回积分",
  shop_redeem: "积分商城兑换",
  grace_deduct: "到期宽限扣分",
  self_unban: "积分解封账号",
  order_points_hold: "支付抵扣预扣",
  coupon_create: "发出口令红包",
  coupon_fee: "红包手续费",
  cashback_clawback: "退款扣回返积分",
  invite_rebate_clawback: "退款扣回邀请返利",
  admin_adjust: "系统调整",
};

export function formatHexTxType(type: string): string {
  return TX_TYPE_LABELS[type] || type || "其他变动";
}

const DISABLE_REASON_LABELS: Record<string, string> = {
  expired_grace_exhausted: "到期宽限耗尽",
  grace_period_expired: "到期宽限耗尽",
  refund_revoked: "退款吊销",
  admin_manual: "管理员禁用",
  admin_manual_ban: "管理员禁用",
  "risk:multi_ip": "多 IP 并发风控",
  "risk:concurrent_stream": "并发播放风控",
  "risk:client_control": "客户端风控",
};

const GENERIC_DISABLE_MESSAGES = new Set([
  "disabled by admin",
  "enabled by admin",
  "manual ban",
]);

export function formatHexBanReason(reason?: string | null, message?: string | null): string {
  const normalizedReason = reason?.trim() || "";
  let baseLabel = "";
  if (normalizedReason) {
    if (DISABLE_REASON_LABELS[normalizedReason]) {
      baseLabel = DISABLE_REASON_LABELS[normalizedReason];
    } else if (normalizedReason.startsWith("risk:")) {
      baseLabel = `风控限制（${normalizedReason.slice(5)}）`;
    } else {
      baseLabel = normalizedReason;
    }
  }
  const normalizedMessage = message?.trim() || "";
  const showMessage =
    Boolean(normalizedMessage)
    && !GENERIC_DISABLE_MESSAGES.has(normalizedMessage.toLowerCase())
    && normalizedMessage !== normalizedReason
    && normalizedMessage !== baseLabel;
  if (baseLabel && showMessage) {
    return `${baseLabel}：${normalizedMessage}`;
  }
  return baseLabel || (showMessage ? normalizedMessage : "账号已禁用");
}

export function resolveUserDisabledState(
  user: {
    isDisabled?: boolean;
    deletedAt?: number | null;
    disabledReason?: string | null;
    disabledMessage?: string | null;
  },
  membership?: HexAdminUserSummary | null,
): {
  isDisabled: boolean;
  hasReason: boolean;
  reasonText: string;
} {
  if (user.deletedAt != null) {
    return { isDisabled: false, hasReason: false, reasonText: "" };
  }
  const luxReason = user.disabledReason?.trim() || "";
  const luxMessage = user.disabledMessage?.trim() || "";
  const isDisabled = Boolean(user.isDisabled || membership?.banned);
  if (!isDisabled) {
    return { isDisabled: false, hasReason: false, reasonText: "" };
  }
  if (luxReason || luxMessage) {
    return {
      isDisabled: true,
      hasReason: true,
      reasonText: formatHexBanReason(luxReason, luxMessage),
    };
  }
  if (membership?.banned) {
    return {
      isDisabled: true,
      hasReason: true,
      reasonText: formatHexBanReason(membership.ban_reason, membership.ban_message),
    };
  }
  return { isDisabled: true, hasReason: false, reasonText: "" };
}

export function formatHexExpiry(summary?: HexAdminUserSummary | null): {
  label: string;
  tone: "ok" | "warn" | "muted";
} {
  if (!summary) return { label: "未同步", tone: "muted" };
  if (summary.never_expires) return { label: "永不过期", tone: "ok" };
  if (!summary.expires_at) return { label: "未设到期", tone: "muted" };
  const dateOnly = summary.expires_at.slice(0, 10);
  if (summary.is_expired) return { label: `已到期（${dateOnly}）`, tone: "warn" };
  return { label: `${dateOnly} 到期`, tone: "ok" };
}

export function formatHexIpThreshold(summary?: HexAdminUserSummary | null): {
  label: string;
  isCustom: boolean;
} {
  if (!summary) return { label: "—", isCustom: false };
  if (summary.ip_threshold && summary.ip_threshold > 0) {
    return { label: `${summary.ip_threshold} IP`, isCustom: true };
  }
  return { label: `默认 ${summary.effective_ip_threshold || 2} IP`, isCustom: false };
}

export function formatHexDateInputValue(value?: string | null): string {
  if (!value) return "";
  return value.slice(0, 10);
}

export function formatHexDateTime(value?: string | null): string {
  if (!value) return "—";
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) return value;
  return parsed.toLocaleString("zh-CN", { hour12: false });
}

export function findHexUserSummary(
  users: readonly HexAdminUserSummary[] | undefined,
  userId: string,
  usernameNormalized?: string,
): HexAdminUserSummary | undefined {
  if (!users?.length) return undefined;
  const byId = users.find((entry) => entry.emby_user_id === userId);
  if (byId) return byId;
  if (!usernameNormalized) return undefined;
  const needle = usernameNormalized.trim().toLowerCase();
  if (!needle) return undefined;
  return users.find((entry) => entry.emby_user_name?.trim().toLowerCase() === needle);
}

export async function fetchHexAdminUsers(signal?: AbortSignal): Promise<HexAdminUserSummary[]> {
  try {
    const res = await fetch("/api/hex/users/emby", {
      credentials: "same-origin",
      headers: { Accept: "application/json" },
      signal,
    });
    if (!res.ok) return [];
    const payload = (await res.json().catch(() => null)) as { data?: HexAdminUserSummary[] | null } | null;
    return Array.isArray(payload?.data) ? payload.data : [];
  } catch {
    return [];
  }
}

export async function fetchHexUserTransactions(
  userId: string,
  page = 1,
  pageSize = 20,
  signal?: AbortSignal,
): Promise<HexTransactionsPage> {
  const qs = new URLSearchParams({
    emby_user_id: userId,
    page: String(page),
    page_size: String(pageSize),
  });
  const res = await fetch(`/api/hex/admin/points/transactions?${qs.toString()}`, {
    credentials: "same-origin",
    headers: { Accept: "application/json" },
    signal,
  });
  if (!res.ok) {
    const errPayload = (await res.json().catch(() => null)) as { error?: string } | null;
    throw new Error(errPayload?.error || `积分流水加载失败 (${res.status})`);
  }
  const payload = (await res.json().catch(() => null)) as Partial<HexTransactionsPage> | null;
  return {
    data: Array.isArray(payload?.data) ? payload.data : [],
    total: Number(payload?.total ?? 0),
    page: Number(payload?.page ?? page),
    page_size: Number(payload?.page_size ?? pageSize),
  };
}

function hexJsonHeaders(): Record<string, string> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    "Content-Type": "application/json",
  };
  const csrf = readCsrfToken();
  if (csrf) {
    headers["X-CSRF-Token"] = csrf;
  }
  return headers;
}

async function parseHexMutationResponse<T = Record<string, unknown>>(
  res: Response,
  fallbackError: string,
): Promise<T> {
  const body = (await res.json().catch(() => null)) as (T & { error?: string; message?: string }) | null;
  if (!res.ok) {
    throw new Error(body?.error || body?.message || `${fallbackError} (${res.status})`);
  }
  return (body ?? {}) as T;
}

export async function fetchHexUserGroups(signal?: AbortSignal): Promise<HexUserGroup[]> {
  try {
    const res = await fetch("/api/hex/users/emby/groups", {
      credentials: "same-origin",
      headers: { Accept: "application/json" },
      signal,
    });
    if (!res.ok) return [];
    const payload = (await res.json().catch(() => null)) as { data?: HexUserGroup[] | null } | null;
    return Array.isArray(payload?.data) ? payload.data : [];
  } catch {
    return [];
  }
}

export async function updateHexUserExpiry(
  userId: string,
  payload: { expires_at: string; never_expires: boolean },
): Promise<void> {
  const res = await fetch(`/api/hex/users/emby/${encodeURIComponent(userId)}/expiry`, {
    method: "PUT",
    credentials: "same-origin",
    headers: hexJsonHeaders(),
    body: JSON.stringify(payload),
  });
  await parseHexMutationResponse(res, "更新到期时间失败");
}

export async function updateHexUserIpThreshold(userId: string, ipThreshold: number): Promise<void> {
  const res = await fetch(`/api/hex/users/emby/${encodeURIComponent(userId)}/ip-threshold`, {
    method: "PUT",
    credentials: "same-origin",
    headers: hexJsonHeaders(),
    body: JSON.stringify({ ip_threshold: ipThreshold }),
  });
  await parseHexMutationResponse(res, "更新并发 IP 阈值失败");
}

export async function syncHexUserGroups(
  userId: string,
  addGroupIds: readonly string[],
  removeGroupIds: readonly string[],
): Promise<void> {
  await Promise.all([
    ...addGroupIds.map(async (groupId) => {
      const res = await fetch(`/api/hex/users/emby/groups/${encodeURIComponent(groupId)}/members`, {
        method: "POST",
        credentials: "same-origin",
        headers: hexJsonHeaders(),
        body: JSON.stringify({ user_id: userId }),
      });
      await parseHexMutationResponse(res, "加入用户组失败");
    }),
    ...removeGroupIds.map(async (groupId) => {
      const res = await fetch(
        `/api/hex/users/emby/groups/${encodeURIComponent(groupId)}/members/${encodeURIComponent(userId)}`,
        {
          method: "DELETE",
          credentials: "same-origin",
          headers: hexJsonHeaders(),
        },
      );
      await parseHexMutationResponse(res, "移出用户组失败");
    }),
  ]);
}

export async function batchAddHexUserExpiry(userIds: readonly string[], days: number): Promise<number> {
  const res = await fetch("/api/hex/users/emby/batch-expiry", {
    method: "POST",
    credentials: "same-origin",
    headers: hexJsonHeaders(),
    body: JSON.stringify({ user_ids: userIds, days }),
  });
  const data = await parseHexMutationResponse<{ updated?: number; success_count?: number }>(res, "批量增加到期天数失败");
  return Number(data.success_count ?? data.updated ?? userIds.length);
}

export async function batchSetHexUserNeverExpire(userIds: readonly string[]): Promise<number> {
  const res = await fetch("/api/hex/users/emby/batch-never-expire", {
    method: "POST",
    credentials: "same-origin",
    headers: hexJsonHeaders(),
    body: JSON.stringify({ user_ids: userIds, never_expires: true }),
  });
  const data = await parseHexMutationResponse<{ updated?: number; success_count?: number }>(res, "批量设为永不过期失败");
  return Number(data.success_count ?? data.updated ?? userIds.length);
}

export async function batchClearHexUserExpiry(userIds: readonly string[]): Promise<number> {
  const res = await fetch("/api/hex/users/emby/batch-clear-expiry", {
    method: "POST",
    credentials: "same-origin",
    headers: hexJsonHeaders(),
    body: JSON.stringify({ user_ids: userIds }),
  });
  const data = await parseHexMutationResponse<{ updated?: number; success_count?: number }>(res, "批量清除到期时间失败");
  return Number(data.success_count ?? data.updated ?? userIds.length);
}

export async function batchSetHexUserExpiryDate(
  userIds: readonly string[],
  expiresAt: string,
): Promise<Array<{ userId: string; success: boolean; error?: string }>> {
  return Promise.all(
    userIds.map(async (userId) => {
      try {
        await updateHexUserExpiry(userId, { expires_at: expiresAt, never_expires: false });
        return { userId, success: true };
      } catch (err) {
        return { userId, success: false, error: err instanceof Error ? err.message : "设置失败" };
      }
    }),
  );
}

export async function batchSetHexUserIpThreshold(
  userIds: readonly string[],
  ipThreshold: number,
): Promise<Array<{ userId: string; success: boolean; error?: string }>> {
  return Promise.all(
    userIds.map(async (userId) => {
      try {
        await updateHexUserIpThreshold(userId, ipThreshold);
        return { userId, success: true };
      } catch (err) {
        return { userId, success: false, error: err instanceof Error ? err.message : "设置失败" };
      }
    }),
  );
}

export async function airdropHexUserPoints(payload: {
  emby_user_id: string;
  emby_user_name: string;
  amount: number;
  note?: string;
}): Promise<{ batch_id: string; target_count: number; credited_count: number; total_granules: number }> {
  const res = await fetch("/api/hex/admin/points/airdrop", {
    method: "POST",
    credentials: "same-origin",
    headers: hexJsonHeaders(),
    body: JSON.stringify({
      scope: "single",
      emby_user_id: payload.emby_user_id,
      emby_user_name: payload.emby_user_name,
      amount: payload.amount,
      note: payload.note?.trim() || "管理员手工发放积分",
    }),
  });
  const body = (await res.json().catch(() => null)) as {
    data?: { batch_id: string; target_count: number; credited_count: number; total_granules: number };
    error?: string;
  } | null;
  if (!res.ok || !body?.data) {
    throw new Error(body?.error || `发放积分失败 (${res.status})`);
  }
  return body.data;
}

export type HexMediaRequestPolicyMode = "disabled" | "view_only" | "request_review" | "auto_approve";

export interface HexMediaRequestPolicy {
  group_id: string;
  mode: HexMediaRequestPolicyMode | string;
  max_pending_requests: number;
  max_requests_per_day: number;
  max_requests_per_week: number;
  granules_cost_movie: number;
  granules_cost_series: number;
  default_rule_set_id: number | null;
  updated_at?: string;
}

export interface HexUserMediaRequestPolicyResponse {
  user_id: string;
  override_key: string;
  source: "user_override" | "group" | "default";
  effective_policy: HexMediaRequestPolicy;
  user_override: HexMediaRequestPolicy | null;
}

export function hexUserMediaRequestPolicyQueryKey(userId: string) {
  return ["admin", "hex-user-media-request-policy", userId] as const;
}

export const HEX_MEDIA_REQUEST_POLICY_MODE_LABELS: Record<string, string> = {
  disabled: "关闭虚拟目录",
  view_only: "仅搜索浏览（不可求片）",
  request_review: "收藏提交求片（需审核）",
  auto_approve: "收藏直接订阅（自动批准）",
};

export async function fetchHexUserMediaRequestPolicy(
  userId: string,
  signal?: AbortSignal,
): Promise<HexUserMediaRequestPolicyResponse> {
  const res = await fetch(
    `/api/hex/media-requests/users/${encodeURIComponent(userId)}/policy`,
    {
      credentials: "same-origin",
      signal,
    },
  );
  const body = (await res.json().catch(() => null)) as
    | (HexUserMediaRequestPolicyResponse & { error?: string })
    | null;
  if (!res.ok || !body?.effective_policy) {
    throw new Error(body?.error || `读取求片权限失败 (${res.status})`);
  }
  return body;
}

export async function saveHexUserMediaRequestPolicy(
  userId: string,
  policy: Omit<HexMediaRequestPolicy, "group_id" | "updated_at">,
): Promise<HexMediaRequestPolicy> {
  const overrideKey = `user:${userId.trim()}`;
  const res = await fetch(
    `/api/hex/media-requests/policies/${encodeURIComponent(overrideKey)}`,
    {
      method: "PUT",
      credentials: "same-origin",
      headers: hexJsonHeaders(),
      body: JSON.stringify(policy),
    },
  );
  const body = (await res.json().catch(() => null)) as {
    policy?: HexMediaRequestPolicy;
    error?: string;
  } | null;
  if (!res.ok || !body?.policy) {
    throw new Error(body?.error || `保存求片权限失败 (${res.status})`);
  }
  return body.policy;
}

export async function resetHexUserMediaRequestPolicy(userId: string): Promise<void> {
  const overrideKey = `user:${userId.trim()}`;
  const res = await fetch(
    `/api/hex/media-requests/policies/${encodeURIComponent(overrideKey)}`,
    {
      method: "DELETE",
      credentials: "same-origin",
      headers: hexJsonHeaders(),
    },
  );
  await parseHexMutationResponse(res, "恢复继承用户组策略失败");
}
