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

export async function airdropHexUserPoints(payload: {
  emby_user_id: string;
  emby_user_name: string;
  amount: number;
  note?: string;
}): Promise<{ batch_id: string; target_count: number; credited_count: number; total_granules: number }> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    "Content-Type": "application/json",
  };
  const csrf = readCsrfToken();
  if (csrf) {
    headers["X-CSRF-Token"] = csrf;
  }
  const res = await fetch("/api/hex/admin/points/airdrop", {
    method: "POST",
    credentials: "same-origin",
    headers,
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
