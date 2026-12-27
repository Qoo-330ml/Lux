import type { MyPortalProfile, MyShopItem, PointsCoupon, PointsShopItemType } from "@/lib/economy"

export const SHOP_ITEM_TYPE_META: Record<
  PointsShopItemType,
  { label: string; shortLabel: string; description: string }
> = {
  renew_days: {
    label: "积分续费天数",
    shortLabel: "会员续费",
    description: "延长账号有效期并清零到期宽限扣分天数",
  },
  ip_boost_temp: {
    label: "临时并发扩容",
    shortLabel: "临时并发",
    description: "临时提升同时在线 IP 上限，到期系统自动回退",
  },
  ip_boost_perm: {
    label: "永久并发扩容",
    shortLabel: "永久并发",
    description: "永久提升账号同时在线 IP 上限",
  },
  group_trial: {
    label: "用户分组体验",
    shortLabel: "分组体验",
    description: "临时加入指定高级分组，到期自动退出",
  },
  unban_pack: {
    label: "到期封禁解封包",
    shortLabel: "自助解封",
    description: "仅适用于到期宽限耗尽触发的自动封禁",
  },
  invite_code: {
    label: "个人邀请码",
    shortLabel: "邀请码",
    description: "生成专属注册链接，好友首单现金付费返 10% 等值积分",
  },
}

const SHOP_ITEM_TYPE_ALIAS: Record<string, PointsShopItemType> = {
  renew: "renew_days",
  ip_boost: "ip_boost_perm",
  group: "group_trial",
  unban: "unban_pack",
  invite: "invite_code",
}

export function getShopItemTypeMeta(type: string): { label: string; shortLabel: string; description: string } | undefined {
  const canonical = (SHOP_ITEM_TYPE_ALIAS[type] ?? type) as PointsShopItemType
  return SHOP_ITEM_TYPE_META[canonical]
}

export const WALLET_TX_TYPE_LABELS: Record<string, string> = {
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
}

export function getWalletTxTypeLabel(type: string): string {
  return WALLET_TX_TYPE_LABELS[type] || type || "其他变动"
}

export function formatGranulesDelta(delta: number): string {
  if (delta > 0) return `+${delta}`
  return `${delta}`
}

export function computeGraceProgress(deductedDays: number, maxDays: number, warnDay: number): {
  pct: number
  remainingDays: number
  isWarning: boolean
} {
  const safeMax = Math.max(1, maxDays)
  const clamped = Math.max(0, Math.min(deductedDays, safeMax))
  return {
    pct: Math.round((clamped / safeMax) * 100),
    remainingDays: Math.max(0, safeMax - clamped),
    isWarning: clamped >= Math.max(1, warnDay),
  }
}

export function computeUserRedPacketCost(totalGranules: number, feePct: number): {
  fee: number
  totalDeduct: number
} {
  const safeTotal = Math.max(0, Math.floor(totalGranules))
  const safeFeePct = Math.max(0, Math.min(30, feePct))
  const fee = safeFeePct > 0 ? Math.ceil((safeTotal * safeFeePct) / 100) : 0
  return { fee, totalDeduct: safeTotal + fee }
}

export function deriveCouponStatus(coupon: Pick<PointsCoupon, "enabled" | "expires_at" | "claimed_count" | "max_claims" | "remaining_granules">, nowMs = Date.now()): {
  code: "active" | "exhausted" | "expired" | "disabled"
  label: string
} {
  if (!coupon.enabled) return { code: "disabled", label: "已停用" }
  if (coupon.claimed_count >= coupon.max_claims || coupon.remaining_granules <= 0) {
    return { code: "exhausted", label: "已抢光" }
  }
  if (coupon.expires_at && new Date(coupon.expires_at).getTime() <= nowMs) {
    return { code: "expired", label: "已过期" }
  }
  return { code: "active", label: "可领取" }
}

const DEFAULT_PORTAL_BAN: MyPortalProfile["ban"] = {
  active: false,
  reason: "",
  message: "",
  can_self_unban: false,
  unban_cost: 0,
  unban_buffer_days: 0,
}

const DEFAULT_PORTAL_SETTINGS: MyPortalProfile["settings"] = {
  enabled: false,
  points_per_yuan: 10,
  daily_grace_cost: 0,
  max_grace_days: 30,
  grace_warn_day: 25,
  unban_cost: 0,
  unban_buffer_days: 0,
  cashback_rate_pct: 0,
  invite_first_pay_pct: 0,
  max_points_discount_pct: 0,
  user_redpacket_enabled: false,
  user_redpacket_fee_pct: 0,
  invite_code_cost: 0,
  invite_code_account_days: 0,
}

export function normalizeMyPortalProfile(raw: Partial<MyPortalProfile> | null | undefined): MyPortalProfile {
  const src = raw ?? {}
  const cal = src.checkin_calendar
  return {
    emby_user_id: src.emby_user_id ?? "",
    emby_user_name: src.emby_user_name ?? "",
    display_name: src.display_name ?? src.emby_user_name ?? "",
    email: src.email ?? "",
    expires_at: src.expires_at,
    never_expires: Boolean(src.never_expires),
    is_expired: Boolean(src.is_expired),
    days_left: Number(src.days_left ?? 0),
    ip_threshold: Number(src.ip_threshold ?? 0),
    granules: Number(src.granules ?? 0),
    checkin_streak: Number(src.checkin_streak ?? 0),
    last_checkin_date: src.last_checkin_date ?? "",
    grace_deducted_days: Number(src.grace_deducted_days ?? 0),
    grace_started_at: src.grace_started_at,
    groups: Array.isArray(src.groups) ? src.groups : [],
    ban: src.ban ? { ...DEFAULT_PORTAL_BAN, ...src.ban } : { ...DEFAULT_PORTAL_BAN },
    checkin_calendar: {
      checked_in_today: Boolean(cal?.checked_in_today),
      streak: Number(cal?.streak ?? src.checkin_streak ?? 0),
      next_milestone: Number(cal?.next_milestone ?? 0),
      next_bonus: Number(cal?.next_bonus ?? 0),
      days: Array.isArray(cal?.days) ? cal.days : [],
    },
    active_perks: Array.isArray(src.active_perks) ? src.active_perks : [],
    settings: src.settings ? { ...DEFAULT_PORTAL_SETTINGS, ...src.settings } : { ...DEFAULT_PORTAL_SETTINGS },
    emby_url: src.emby_url ?? "",
    pay_enabled: Boolean(src.pay_enabled),
  }
}

export function normalizeMyShopItems(items: MyShopItem[] | null | undefined): MyShopItem[] {
  if (!Array.isArray(items)) return []
  return items.map(item => ({
    ...item,
    features: Array.isArray(item.features) ? item.features : [],
  }))
}
