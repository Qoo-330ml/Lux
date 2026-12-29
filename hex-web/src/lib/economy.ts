import { apiFetch, apiUrl, withCsrfHeader } from "@/lib/utils"
import { normalizeMyPortalProfile, normalizeMyShopItems } from "@/pages/economyData"

export const USER_TOKEN_STORAGE_KEY = "hexgate_user_token"

export function getUserToken(): string {
  try {
    return localStorage.getItem(USER_TOKEN_STORAGE_KEY) || ""
  } catch {
    return ""
  }
}

export function setUserToken(token: string) {
  try {
    localStorage.setItem(USER_TOKEN_STORAGE_KEY, token)
  } catch {
    // ignore storage errors
  }
}

export function clearUserToken() {
  try {
    localStorage.removeItem(USER_TOKEN_STORAGE_KEY)
  } catch {
    // ignore storage errors
  }
}

export async function userApiFetch(url: string, options: RequestInit = {}): Promise<Response> {
  const token = getUserToken()
  const headers: Record<string, string> = withCsrfHeader(options.method, {
    ...(options.headers as Record<string, string>),
  })
  if (token) {
    headers["Authorization"] = `Bearer ${token}`
  }
  const resp = await fetch(apiUrl(url), {
    ...options,
    credentials: options.credentials ?? "same-origin",
    headers,
  })
  if (resp.status === 401) {
    clearUserToken()
  }
  return resp
}

async function parseJSON<T>(resp: Response): Promise<T> {
  const text = await resp.text()
  let data: unknown = null
  if (text) {
    try {
      data = JSON.parse(text)
    } catch {
      data = { error: text }
    }
  }
  if (!resp.ok) {
    const errMsg =
      (data && typeof data === "object" && "error" in data && typeof (data as { error?: unknown }).error === "string"
        ? (data as { error: string }).error
        : "") || `请求失败 (${resp.status})`
    throw new Error(errMsg)
  }
  return data as T
}

export type PointsShopItemType =
  | "renew_days"
  | "ip_boost_temp"
  | "ip_boost_perm"
  | "group_trial"
  | "unban_pack"
  | "invite_code"

export interface EconomySettings {
  enabled: boolean
  points_per_yuan: number
  checkin_base_min: number
  checkin_base_max: number
  checkin_streak_7_bonus: number
  checkin_streak_14_bonus: number
  checkin_streak_30_bonus: number
  checkin_vip_multiplier: number
  cashback_rate_pct: number
  invite_first_pay_pct: number
  daily_grace_cost: number
  max_grace_days: number
  grace_warn_day: number
  unban_cost: number
  unban_buffer_days: number
  max_points_discount_pct: number
  user_redpacket_enabled: boolean
  user_redpacket_fee_pct: number
  invite_code_cost: number
  invite_code_account_days: number
  invite_code_expire_hours: number
}

export interface CheckinDayStatus {
  date: string
  checked_in: boolean
  reward_granules: number
  is_today: boolean
}

export interface CheckinCalendar {
  checked_in_today: boolean
  streak: number
  next_milestone: number
  next_bonus: number
  days: CheckinDayStatus[]
}

export interface CheckinResult {
  date: string
  streak: number
  base_reward: number
  vip_bonus: number
  milestone_bonus: number
  total_reward: number
  balance_after: number
  is_vip: boolean
}

export interface MyBanState {
  active: boolean
  reason: string
  message: string
  can_self_unban: boolean
  unban_cost: number
  unban_buffer_days: number
}

export interface PointsRedeemOrder {
  id: string
  emby_user_id: string
  emby_user_name: string
  item_id: string
  item_name: string
  item_type: PointsShopItemType
  cost_granules: number
  status: "done" | "active" | "reverted"
  result_summary: string
  result_json: string
  expires_at?: string
  reverted_at?: string
  created_at: string
}

export interface MyPortalProfile {
  emby_user_id: string
  emby_user_name: string
  display_name: string
  email: string
  expires_at?: string
  never_expires: boolean
  is_expired: boolean
  days_left: number
  ip_threshold: number
  granules: number
  checkin_streak: number
  last_checkin_date: string
  grace_deducted_days: number
  grace_started_at?: string
  groups: { id: string; name: string }[]
  ban: MyBanState
  checkin_calendar: CheckinCalendar
  active_perks: PointsRedeemOrder[]
  settings: {
    enabled: boolean
    points_per_yuan: number
    daily_grace_cost: number
    max_grace_days: number
    grace_warn_day: number
    unban_cost: number
    unban_buffer_days: number
    cashback_rate_pct: number
    invite_first_pay_pct: number
    max_points_discount_pct: number
    user_redpacket_enabled: boolean
    user_redpacket_fee_pct: number
    invite_code_cost: number
    invite_code_account_days: number
  }
  emby_url: string
  pay_enabled: boolean
}

export interface MyShopItem {
  id: string
  name: string
  description: string
  item_type: PointsShopItemType
  cost_granules: number
  duration_days: number
  ip_delta: number
  group_id: string
  valid_days: number
  stock: number
  sold: number
  remaining: number // -1 = unlimited
  sold_out: boolean
  per_user_limit: number
  user_redeemed: number
  badge: string
  features: string[]
}

export interface WalletTransaction {
  id: string
  emby_user_id: string
  emby_user_name: string
  amount_granules: number
  balance_after: number
  type: string
  related_type: string
  related_id: string
  related_order_id?: string
  note: string
  operator: string
  created_at: string
}

export interface MyCashOrder {
  order_id: string
  product_name: string
  product_type: string
  original_amount_cents: number
  points_used: number
  points_discount_cents: number
  amount_cents: number
  amount_yuan: string
  cashback_granules: number
  pay_status: string
  grant_status: string
  status: string
  created_at: string
  paid_at?: string
}

export interface UserInviteSummary {
  code: string
  token_prefix: string
  status: "active" | "used" | "expired" | "revoked"
  expires_at: string
  account_valid_days: number
  cost_granules: number
  invitee_emby_user_id?: string
  invitee_emby_user_name?: string
  rebate_granules: number
  rebate_paid: boolean
  created_at: string
  used_at?: string
}

export interface PointsCoupon {
  id: string
  code: string
  title: string
  creator_type: "admin" | "user"
  creator_emby_user_id?: string
  creator_name: string
  split_mode: "fixed" | "random"
  total_granules: number
  remaining_granules: number
  fee_granules: number
  per_claim_granules: number
  max_claims: number
  claimed_count: number
  expires_at?: string
  enabled: boolean
  note: string
  created_at: string
}

export interface AdminPointsShopItem {
  id: string
  name: string
  description: string
  item_type: PointsShopItemType
  cost_granules: number
  duration_days: number
  ip_delta: number
  group_id: string
  valid_days: number
  stock: number
  sold: number
  per_user_limit: number
  badge: string
  features: string[]
  enabled: boolean
  sort_order: number
  created_at: string
  updated_at: string
}

export interface AdminPointsShopItemInput {
  name: string
  description: string
  item_type: PointsShopItemType
  cost_granules: number
  duration_days: number
  ip_delta: number
  group_id: string
  valid_days: number
  stock: number
  per_user_limit: number
  badge: string
  features: string[]
  enabled: boolean
  sort_order: number
}

export interface PointsInflationStats {
  total_supply: number
  total_earned: number
  total_burned: number
  earned_7d: number
  burned_7d: number
  today_checkin_count: number
  grace_deduct_users: number
  grace_banned_users: number
  active_temp_perks: number
  by_type: { type: string; count: number; total_granules: number }[]
}

export interface GraceWorkerStatus {
  running: boolean
  interval_seconds: number
  last_run_at?: string
  run_count: number
  last_summary: {
    date: string
    expired_scanned: number
    grace_deducted: number
    grace_warned: number
    auto_banned: number
    temp_perks_reverted: number
    errors: number
  }
}

// --- /api/my/* User Portal Client ---

export async function loginMyPortal(username: string, password: string): Promise<{
  token: string
  expires_at: string
  emby_user_id: string
  user: string
}> {
  const resp = await fetch(apiUrl("/api/public/my/login"), {
    method: "POST",
    credentials: "same-origin",
    headers: withCsrfHeader("POST", { "Content-Type": "application/json" }),
    body: JSON.stringify({ username, password }),
  })
  const data = await parseJSON<{ token: string; expires_at: string; emby_user_id: string; user: string }>(resp)
  setUserToken(data.token)
  return data
}

export async function fetchMyProfile(): Promise<MyPortalProfile> {
  const resp = await userApiFetch("/api/my/me")
  const data = await parseJSON<{ data: MyPortalProfile }>(resp)
  return normalizeMyPortalProfile(data?.data)
}

export async function doMyCheckin(): Promise<CheckinResult> {
  const resp = await userApiFetch("/api/my/checkin", { method: "POST" })
  const data = await parseJSON<{ data: CheckinResult }>(resp)
  return data.data
}

export async function fetchMyShop(): Promise<MyShopItem[]> {
  const resp = await userApiFetch("/api/my/shop")
  const data = await parseJSON<{ data: MyShopItem[] }>(resp)
  return normalizeMyShopItems(data?.data)
}

export async function redeemMyShopItem(itemId: string): Promise<{
  data: PointsRedeemOrder
  result?: Record<string, unknown>
  balance_after: number
}> {
  const resp = await userApiFetch(`/api/my/shop/${encodeURIComponent(itemId)}/redeem`, { method: "POST" })
  return parseJSON<{ data: PointsRedeemOrder; result?: Record<string, unknown>; balance_after: number }>(resp)
}

export async function doMySelfUnban(): Promise<{
  cost_granules: number
  buffer_days: number
  new_expires_at: string
  balance_after: number
}> {
  const resp = await userApiFetch("/api/my/unban", { method: "POST" })
  const data = await parseJSON<{
    data: { cost_granules: number; buffer_days: number; new_expires_at: string; balance_after: number }
  }>(resp)
  return data.data
}

export async function fetchMyTransactions(params?: { page?: number; page_size?: number; type?: string }): Promise<{
  data: WalletTransaction[]
  total: number
  page: number
  page_size: number
}> {
  const qs = new URLSearchParams()
  if (params?.page) qs.set("page", String(params.page))
  if (params?.page_size) qs.set("page_size", String(params.page_size))
  if (params?.type) qs.set("type", params.type)
  const resp = await userApiFetch(`/api/my/transactions?${qs.toString()}`)
  const payload = await parseJSON<{
    data?: WalletTransaction[] | null
    total?: number
    page?: number
    page_size?: number
  }>(resp)
  return {
    data: Array.isArray(payload?.data) ? payload.data : [],
    total: payload?.total || 0,
    page: payload?.page || 1,
    page_size: payload?.page_size || 20,
  }
}

export async function fetchMyOrders(): Promise<{
  cash_orders: MyCashOrder[]
  redeem_orders: PointsRedeemOrder[]
}> {
  const resp = await userApiFetch("/api/my/orders")
  const payload = await parseJSON<{
    cash_orders?: MyCashOrder[] | null
    redeem_orders?: PointsRedeemOrder[] | null
  }>(resp)
  return {
    cash_orders: Array.isArray(payload?.cash_orders) ? payload.cash_orders : [],
    redeem_orders: Array.isArray(payload?.redeem_orders) ? payload.redeem_orders : [],
  }
}

export async function fetchMyInvites(): Promise<{
  data: UserInviteSummary[]
  total_rebate_granules: number
  invite_code_cost: number
  invite_code_account_days: number
  invite_first_pay_pct: number
  public_base_url: string
}> {
  const resp = await userApiFetch("/api/my/invites")
  const payload = await parseJSON<{
    data?: UserInviteSummary[] | null
    total_rebate_granules?: number
    invite_code_cost?: number
    invite_code_account_days?: number
    invite_first_pay_pct?: number
    public_base_url?: string
  }>(resp)
  return {
    data: Array.isArray(payload?.data) ? payload.data : [],
    total_rebate_granules: payload?.total_rebate_granules || 0,
    invite_code_cost: payload?.invite_code_cost || 0,
    invite_code_account_days: payload?.invite_code_account_days || 0,
    invite_first_pay_pct: payload?.invite_first_pay_pct || 0,
    public_base_url: payload?.public_base_url || "",
  }
}

export async function createMyInvite(): Promise<{
  data: {
    code: string
    token: string
    invite_path: string
    cost_granules: number
    expires_at: string
    account_valid_days: number
    balance_after: number
  }
  invite_url: string
}> {
  const resp = await userApiFetch("/api/my/invites", { method: "POST" })
  return parseJSON(resp)
}

export async function claimMyCoupon(code: string): Promise<{
  coupon_id: string
  code: string
  title: string
  amount_granules: number
  balance_after: number
}> {
  const resp = await userApiFetch("/api/my/coupons/claim", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ code }),
  })
  const data = await parseJSON<{
    data: { coupon_id: string; code: string; title: string; amount_granules: number; balance_after: number }
  }>(resp)
  return data.data
}

export async function createMyRedPacket(payload: {
  title: string
  split_mode: "fixed" | "random"
  total_granules: number
  max_claims: number
  expire_hours?: number
  note?: string
}): Promise<{ data: PointsCoupon; balance_after: number }> {
  const resp = await userApiFetch("/api/my/coupons/create", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  })
  return parseJSON(resp)
}

export async function fetchMyCoupons(): Promise<PointsCoupon[]> {
  const resp = await userApiFetch("/api/my/coupons/mine")
  const data = await parseJSON<{ data?: PointsCoupon[] | null }>(resp)
  return Array.isArray(data?.data) ? data.data : []
}

// --- /api/admin/points/* Admin Client ---

export async function fetchAdminPointsItems(): Promise<AdminPointsShopItem[]> {
  const resp = await apiFetch("/api/admin/points/items")
  const data = await parseJSON<{ data: AdminPointsShopItem[] }>(resp)
  return data.data || []
}

export async function createAdminPointsItem(input: AdminPointsShopItemInput): Promise<AdminPointsShopItem> {
  const resp = await apiFetch("/api/admin/points/items", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(input),
  })
  const data = await parseJSON<{ data: AdminPointsShopItem }>(resp)
  return data.data
}

export async function updateAdminPointsItem(id: string, input: AdminPointsShopItemInput): Promise<AdminPointsShopItem> {
  const resp = await apiFetch(`/api/admin/points/items/${encodeURIComponent(id)}`, {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(input),
  })
  const data = await parseJSON<{ data: AdminPointsShopItem }>(resp)
  return data.data
}

export async function deleteAdminPointsItem(id: string): Promise<void> {
  const resp = await apiFetch(`/api/admin/points/items/${encodeURIComponent(id)}`, { method: "DELETE" })
  await parseJSON(resp)
}

export async function seedAdminPointsItems(): Promise<number> {
  const resp = await apiFetch("/api/admin/points/items/seed", { method: "POST" })
  const data = await parseJSON<{ inserted: number }>(resp)
  return data.inserted || 0
}

export async function sendAdminPointsAirdrop(payload: {
  scope: "single" | "group" | "all_active"
  emby_user_id?: string
  emby_user_name?: string
  group_id?: string
  amount: number
  note?: string
}): Promise<{ batch_id: string; target_count: number; credited_count: number; total_granules: number }> {
  const resp = await apiFetch("/api/admin/points/airdrop", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  })
  const data = await parseJSON<{
    data: { batch_id: string; target_count: number; credited_count: number; total_granules: number }
  }>(resp)
  return data.data
}

export async function fetchAdminRedPackets(): Promise<PointsCoupon[]> {
  const resp = await apiFetch("/api/admin/points/redpackets")
  const data = await parseJSON<{ data: PointsCoupon[] }>(resp)
  return data.data || []
}

export async function createAdminRedPacket(payload: {
  code?: string
  title: string
  split_mode: "fixed" | "random"
  total_granules?: number
  per_claim_granules?: number
  max_claims: number
  expires_at?: string | null
  note?: string
}): Promise<PointsCoupon> {
  const resp = await apiFetch("/api/admin/points/redpackets", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  })
  const data = await parseJSON<{ data: PointsCoupon }>(resp)
  return data.data
}

export async function toggleAdminRedPacket(id: string, enabled: boolean): Promise<PointsCoupon> {
  const resp = await apiFetch(`/api/admin/points/redpackets/${encodeURIComponent(id)}`, {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ enabled }),
  })
  const data = await parseJSON<{ data: PointsCoupon }>(resp)
  return data.data
}

export async function fetchAdminPointsRedeems(params?: {
  page?: number
  page_size?: number
  status?: string
}): Promise<{ data: PointsRedeemOrder[]; total: number }> {
  const qs = new URLSearchParams()
  if (params?.page) qs.set("page", String(params.page))
  if (params?.page_size) qs.set("page_size", String(params.page_size))
  if (params?.status && params.status !== "all") qs.set("status", params.status)
  const resp = await apiFetch(`/api/admin/points/redeems?${qs.toString()}`)
  return parseJSON(resp)
}

export async function fetchAdminPointsTransactions(params?: {
  page?: number
  page_size?: number
  emby_user_id?: string
  type?: string
}): Promise<{
  data: WalletTransaction[]
  total: number
  page: number
  page_size: number
}> {
  const qs = new URLSearchParams()
  if (params?.page) qs.set("page", String(params.page))
  if (params?.page_size) qs.set("page_size", String(params.page_size))
  if (params?.emby_user_id?.trim()) qs.set("emby_user_id", params.emby_user_id.trim())
  if (params?.type && params.type !== "all") qs.set("type", params.type)
  const resp = await apiFetch(`/api/admin/points/transactions?${qs.toString()}`)
  const payload = await parseJSON<{
    data?: WalletTransaction[] | null
    total?: number
    page?: number
    page_size?: number
  }>(resp)
  return {
    data: Array.isArray(payload?.data) ? payload.data : [],
    total: payload?.total || 0,
    page: payload?.page || 1,
    page_size: payload?.page_size || 20,
  }
}

export async function fetchAdminPointsStats(): Promise<{
  data: PointsInflationStats
  grace_worker?: GraceWorkerStatus | null
}> {
  const resp = await apiFetch("/api/admin/points/stats")
  return parseJSON(resp)
}

export async function fetchAdminPointsSettings(): Promise<EconomySettings> {
  const resp = await apiFetch("/api/admin/points/settings")
  const data = await parseJSON<{ data: EconomySettings }>(resp)
  return data.data
}

export async function saveAdminPointsSettings(settings: EconomySettings): Promise<EconomySettings> {
  const resp = await apiFetch("/api/admin/points/settings", {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(settings),
  })
  const data = await parseJSON<{ data: EconomySettings }>(resp)
  return data.data
}

export async function runAdminGracePass(): Promise<{
  data: GraceWorkerStatus["last_summary"]
  grace_worker?: GraceWorkerStatus
}> {
  const resp = await apiFetch("/api/admin/points/grace/run", { method: "POST" })
  return parseJSON(resp)
}
