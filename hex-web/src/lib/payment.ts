import { getUserToken } from "@/lib/economy"
import { apiFetch, apiUrl, isEmbeddedInLux, withCsrfHeader } from "@/lib/utils"

export type PaymentProductType = "plan_renew" | "permanent" | "plan_new" | "whitelist"

export type PayStatus =
  | "unpaid"
  | "paid"
  | "expired"
  | "closed"
  | "partial_refunded"
  | "refunded"

export type GrantStatus = "none" | "pending" | "done" | "failed" | "revoked"

export type DisplayStatus =
  | "pending"
  | "paid"
  | "fulfilled"
  | "failed"
  | "expired"
  | "closed"
  | "refunded"

export interface PublicPaymentCategory {
  type: PaymentProductType
  label: string
  count: number
}

export interface PublicPaymentProduct {
  id: string
  name: string
  description: string
  product_type: PaymentProductType
  price_cents: number
  price_yuan: string
  currency: string
  duration_days: number
  badge: string
  features: string[]
  sort_order: number
  stock: number
  remaining: number // -1 = unlimited
  sold_out: boolean
  per_user_limit: number
}

export interface PublicProductsResponse {
  pay_enabled: boolean
  support_contact: string
  points_discount_enabled?: boolean
  points_per_yuan?: number
  max_points_discount_pct?: number
  cashback_rate_pct?: number
  categories: PublicPaymentCategory[]
  data: PublicPaymentProduct[]
}

export interface PointsDiscountQuote {
  enabled: boolean
  user_balance: number
  points_per_yuan: number
  max_discount_pct: number
  max_usable_points: number
  max_discount_cents: number
  applied_points: number
  discount_cents: number
  original_amount_cents: number
  final_amount_cents: number
  estimated_cashback: number
}

export interface PreviewDiscountOutput {
  emby_user_id: string
  emby_user_name: string
  quote: PointsDiscountQuote
}

export interface GrantResult {
  product_type: PaymentProductType
  emby_user_id?: string
  emby_user_name?: string
  duration_days?: number
  prev_expires_at?: string
  prev_never_expires?: boolean
  new_expires_at?: string
  never_expires?: boolean
  group_id?: string
  summary?: string
}

export interface PublicPaymentOrder {
  order_id: string
  query_token?: string
  product_id: string
  product_name: string
  product_type: PaymentProductType
  emby_user_name: string
  original_amount_cents: number
  points_used: number
  points_discount_cents: number
  cashback_granules?: number
  amount_cents: number
  amount_yuan: string
  currency: string
  pay_status: PayStatus
  grant_status: GrantStatus
  status: DisplayStatus
  qr?: string
  alipays_deeplink?: string
  expires_at: string
  paid_at?: string
  granted_at?: string
  created_at: string
  grant_result?: GrantResult | null
  emby_url?: string
  error_message?: string
}

export interface CreatePublicOrderInput {
  product_id: string
  username?: string
  password?: string
  email?: string
  use_points?: number
  use_session?: boolean
}

export interface PreviewPublicDiscountInput {
  product_id: string
  username?: string
  password?: string
  use_points?: number
  use_session?: boolean
}

export interface AdminPaymentProduct {
  id: string
  name: string
  description: string
  product_type: PaymentProductType
  price_cents: number
  currency: string
  duration_days: number
  group_id: string
  library_scope: "all" | "selected"
  allowed_library_ids_json: string
  badge: string
  features_json: string
  enabled: boolean
  sort_order: number
  stock: number
  reserved: number
  sold: number
  per_user_limit: number
  created_at: string
  updated_at: string
  deleted_at?: string | null
}

export interface AdminProductPayload {
  id?: string
  name: string
  description: string
  product_type: PaymentProductType
  price_cents: number
  currency?: string
  duration_days: number
  group_id: string
  library_scope: "all" | "selected"
  allowed_library_ids: string[]
  badge: string
  features: string[]
  enabled: boolean
  sort_order: number
  stock: number
  per_user_limit: number
}

export interface AdminPaymentOrder {
  order_id: string
  product_id: string
  product_name: string
  product_type: PaymentProductType
  entitlement_snapshot_json: string
  emby_user_id: string
  emby_user_name: string
  original_amount_cents: number
  points_used: number
  points_discount_cents: number
  amount_cents: number
  cashback_granules: number
  points_held: boolean
  refunded_cents: number
  currency: string
  provider: string
  pay_type: string
  provider_order_id: string
  pay_url?: string
  qr_code?: string
  pay_status: PayStatus
  grant_status: GrantStatus
  grant_attempts: number
  grant_result_json: string
  last_error?: string
  client_ip: string
  verify_source: string
  late_payment: boolean
  stock_reserved: boolean
  expires_at: string
  paid_at?: string | null
  granted_at?: string | null
  created_at: string
  updated_at: string
}

export interface PaymentEvent {
  id: number
  order_id: string
  event_type: string
  actor: string
  message: string
  payload_json: string
  created_at: string
}

export interface PaymentRefund {
  id: string
  order_id: string
  provider: string
  provider_order_id: string
  amount_cents: number
  status: "pending" | "success" | "failed"
  revoke_entitlement: boolean
  revoke_result_json: string
  reason: string
  operator: string
  provider_raw: string
  created_at: string
  updated_at: string
}

export interface AdminOrderDetail {
  order: AdminPaymentOrder
  display_status: DisplayStatus
  events: PaymentEvent[]
  refunds: PaymentRefund[]
}

export interface OrderListResult {
  items: AdminPaymentOrder[]
  total: number
  page: number
  page_size: number
}

export interface ProductSalesStat {
  product_id: string
  product_name: string
  product_type: PaymentProductType
  paid_count: number
  gmv_cents: number
}

export interface ProductTypeStat {
  product_type: PaymentProductType
  paid_count: number
  gmv_cents: number
}

export interface PaymentStats {
  days: number
  total_orders: number
  paid_orders: number
  unpaid_orders: number
  failed_grant_orders: number
  gmv_cents: number
  refunded_cents: number
  net_cents: number
  conversion_rate: number
  by_product: ProductSalesStat[]
  by_type: ProductTypeStat[]
}

export interface AdminPaySettings {
  enabled: boolean
  provider: string
  support_contact: string
  aid: string
  app_secret_set: boolean
  pay_type: string
  api_base: string
  notify_base_url: string
  effective_notify_url: string
  default_expire_seconds: number
  query_interval_seconds: number
  order_pending_limit: number
  rate_limit_per_ip_per_min: number
  min_amount_cents: number
  max_amount_cents: number
  refund_enabled: boolean
}

export interface AdminPaySettingsPayload {
  enabled: boolean
  provider?: string
  support_contact: string
  aid: string
  app_secret: string
  pay_type: string
  api_base: string
  notify_base_url: string
  default_expire_seconds: number
  query_interval_seconds: number
  order_pending_limit: number
  rate_limit_per_ip_per_min: number
  min_amount_cents: number
  max_amount_cents: number
  refund_enabled: boolean
}

export interface PaySettingsCheck {
  name: string
  ok: boolean
  message: string
}

export interface PaySettingsTestResult {
  ok: boolean
  checks: PaySettingsCheck[]
}

export interface EmbyUserGroupItem {
  id: string
  name: string
}

export interface EmbyLibraryItem {
  id: string
  name: string
  path?: string
}

// --- Pure Formatting & Validation Helpers ---

export const PRODUCT_TYPE_META: Record<
  PaymentProductType,
  { label: string; shortLabel: string; description: string; badgeVariant: "primary" | "blue" | "success" | "warning" }
> = {
  plan_renew: {
    label: "会员续费",
    shortLabel: "续费",
    description: "为现有 Emby 账号延长有效观看天数",
    badgeVariant: "primary",
  },
  permanent: {
    label: "永久买断",
    shortLabel: "永久",
    description: "升级为永久有效会员，不再到期",
    badgeVariant: "warning",
  },
  plan_new: {
    label: "新用户开号",
    shortLabel: "开号",
    description: "自助创建全新 Emby 账号并开通初始会员时长",
    badgeVariant: "success",
  },
  whitelist: {
    label: "白名单",
    shortLabel: "白名单",
    description: "永久免到期并加入专属权限用户组",
    badgeVariant: "blue",
  },
}

export function getProductTypeMeta(
  type: PaymentProductType,
  embeddedInLux = isEmbeddedInLux()
): { label: string; shortLabel: string; description: string; badgeVariant: "primary" | "blue" | "success" | "warning" } {
  const base = PRODUCT_TYPE_META[type]
  if (!embeddedInLux) return base
  if (type === "plan_renew") {
    return { ...base, description: "为现有 Lux 账号延长有效观看天数" }
  }
  if (type === "plan_new") {
    return { ...base, description: "自助创建全新 Lux 账号并开通初始会员时长" }
  }
  return base
}

export const PAY_STATUS_LABELS: Record<PayStatus, { label: string; tone: "neutral" | "success" | "warning" | "danger" }> = {
  unpaid: { label: "待支付", tone: "warning" },
  paid: { label: "已支付", tone: "success" },
  expired: { label: "已过期", tone: "neutral" },
  closed: { label: "已关闭", tone: "neutral" },
  partial_refunded: { label: "部分退款", tone: "warning" },
  refunded: { label: "已退款", tone: "danger" },
}

export const GRANT_STATUS_LABELS: Record<GrantStatus, { label: string; tone: "neutral" | "success" | "warning" | "danger" }> = {
  none: { label: "未发放", tone: "neutral" },
  pending: { label: "发放中", tone: "warning" },
  done: { label: "已发放", tone: "success" },
  failed: { label: "发放失败", tone: "danger" },
  revoked: { label: "已回收", tone: "neutral" },
}

export const DISPLAY_STATUS_LABELS: Record<DisplayStatus, { label: string; tone: "neutral" | "success" | "warning" | "danger" }> = {
  pending: { label: "等待支付", tone: "warning" },
  paid: { label: "已支付，正在开通权益", tone: "warning" },
  fulfilled: { label: "已完成", tone: "success" },
  failed: { label: "已支付 · 发放异常", tone: "danger" },
  expired: { label: "订单已超时", tone: "neutral" },
  closed: { label: "订单已关闭", tone: "neutral" },
  refunded: { label: "已退款", tone: "neutral" },
}

export {
  centsToYuan,
  formatYuan,
  yuanStringToCents,
  formatPerDayPrice,
  formatDateTime,
  formatDateOnly,
  formatCountdown,
  parseJSONStringArray,
  validateNewUsername,
} from "@/pages/paymentData"

// --- Internal JSON response helper ---

async function readJsonOrThrow<T>(res: Response, fallbackMsg: string): Promise<T> {
  const text = await res.text()
  let parsed: Record<string, unknown> | null = null
  if (text) {
    try {
      parsed = JSON.parse(text) as Record<string, unknown>
    } catch {
      parsed = null
    }
  }
  if (!res.ok) {
    const errMsg = typeof parsed?.error === "string" && parsed.error.trim()
      ? parsed.error
      : fallbackMsg
    throw new Error(errMsg)
  }
  return (parsed ?? {}) as T
}

// --- Public Payment API (unauthenticated, never redirects to /login) ---

export async function fetchPublicPayProducts(): Promise<PublicProductsResponse> {
  const res = await fetch(apiUrl("/api/public/pay/products"), { credentials: "same-origin" })
  return readJsonOrThrow<PublicProductsResponse>(res, "加载套餐列表失败")
}

export async function previewPublicPayDiscount(
  input: PreviewPublicDiscountInput
): Promise<PreviewDiscountOutput> {
  const headers: Record<string, string> = withCsrfHeader("POST", {
    "Content-Type": "application/json",
  })
  if (input.use_session) {
    const token = getUserToken()
    if (token) headers["Authorization"] = `Bearer ${token}`
  }
  const res = await fetch(apiUrl("/api/public/pay/preview-discount"), {
    method: "POST",
    credentials: "same-origin",
    headers,
    body: JSON.stringify({
      product_id: input.product_id,
      username: input.username,
      password: input.password,
      use_points: input.use_points ?? 0,
    }),
  })
  const payload = await readJsonOrThrow<{ data: PreviewDiscountOutput }>(res, "核验账号与积分失败")
  return payload.data
}

export async function createPublicPayOrder(input: CreatePublicOrderInput): Promise<PublicPaymentOrder> {
  const headers: Record<string, string> = withCsrfHeader("POST", {
    "Content-Type": "application/json",
  })
  if (input.use_session) {
    const token = getUserToken()
    if (token) headers["Authorization"] = `Bearer ${token}`
  }
  const res = await fetch(apiUrl("/api/public/pay/orders"), {
    method: "POST",
    credentials: "same-origin",
    headers,
    body: JSON.stringify({
      product_id: input.product_id,
      username: input.username,
      password: input.password,
      email: input.email,
      use_points: input.use_points ?? 0,
    }),
  })
  const payload = await readJsonOrThrow<{ data: PublicPaymentOrder }>(res, "创建订单失败")
  return payload.data
}

export async function fetchPublicPayOrder(orderId: string, token: string): Promise<PublicPaymentOrder> {
  const res = await fetch(
    apiUrl(`/api/public/pay/orders/${encodeURIComponent(orderId.trim())}?token=${encodeURIComponent(token.trim())}`),
    { credentials: "same-origin" }
  )
  const payload = await readJsonOrThrow<{ data: PublicPaymentOrder }>(res, "查询订单失败")
  return payload.data
}

export async function refreshPublicPayOrder(orderId: string, token: string): Promise<PublicPaymentOrder> {
  const res = await fetch(
    apiUrl(`/api/public/pay/orders/${encodeURIComponent(orderId.trim())}/refresh?token=${encodeURIComponent(token.trim())}`),
    { method: "POST", credentials: "same-origin", headers: withCsrfHeader("POST", {}) }
  )
  const payload = await readJsonOrThrow<{ data: PublicPaymentOrder }>(res, "刷新订单状态失败")
  return payload.data
}

// --- Admin Payment API ---

export async function fetchAdminPayProducts(): Promise<AdminPaymentProduct[]> {
  const res = await apiFetch("/api/admin/pay/products")
  const payload = await readJsonOrThrow<{ data: AdminPaymentProduct[] }>(res, "加载套餐商品失败")
  return payload.data ?? []
}

export async function createAdminPayProduct(body: AdminProductPayload): Promise<AdminPaymentProduct> {
  const res = await apiFetch("/api/admin/pay/products", {
    method: "POST",
    body: JSON.stringify(body),
  })
  const payload = await readJsonOrThrow<{ data: AdminPaymentProduct }>(res, "创建套餐失败")
  return payload.data
}

export async function updateAdminPayProduct(id: string, body: AdminProductPayload): Promise<AdminPaymentProduct> {
  const res = await apiFetch(`/api/admin/pay/products/${encodeURIComponent(id)}`, {
    method: "PUT",
    body: JSON.stringify(body),
  })
  const payload = await readJsonOrThrow<{ data: AdminPaymentProduct }>(res, "更新套餐失败")
  return payload.data
}

export async function deleteAdminPayProduct(id: string): Promise<void> {
  const res = await apiFetch(`/api/admin/pay/products/${encodeURIComponent(id)}`, {
    method: "DELETE",
  })
  await readJsonOrThrow(res, "删除套餐失败")
}

export async function seedAdminPayProducts(): Promise<{ inserted: number; data: AdminPaymentProduct[] }> {
  const res = await apiFetch("/api/admin/pay/products/seed", { method: "POST" })
  return readJsonOrThrow<{ inserted: number; data: AdminPaymentProduct[] }>(res, "初始化示例套餐失败")
}

export interface AdminOrderQueryParams {
  product_type?: string
  pay_status?: string
  grant_status?: string
  q?: string
  page?: number
  page_size?: number
}

export async function fetchAdminPayOrders(params: AdminOrderQueryParams = {}): Promise<OrderListResult> {
  const qs = new URLSearchParams()
  if (params.product_type && params.product_type !== "all") qs.set("product_type", params.product_type)
  if (params.pay_status && params.pay_status !== "all") qs.set("pay_status", params.pay_status)
  if (params.grant_status && params.grant_status !== "all") qs.set("grant_status", params.grant_status)
  if (params.q?.trim()) qs.set("q", params.q.trim())
  if (params.page) qs.set("page", String(params.page))
  if (params.page_size) qs.set("page_size", String(params.page_size))
  const suffix = qs.toString() ? `?${qs.toString()}` : ""
  const res = await apiFetch(`/api/admin/pay/orders${suffix}`)
  const payload = await readJsonOrThrow<{ data: OrderListResult }>(res, "查询订单列表失败")
  return payload.data
}

export async function fetchAdminPayOrderDetail(orderId: string): Promise<AdminOrderDetail> {
  const res = await apiFetch(`/api/admin/pay/orders/${encodeURIComponent(orderId)}`)
  const payload = await readJsonOrThrow<{ data: AdminOrderDetail }>(res, "加载订单详情失败")
  return payload.data
}

export async function resyncAdminPayOrder(orderId: string): Promise<AdminPaymentOrder> {
  const res = await apiFetch(`/api/admin/pay/orders/${encodeURIComponent(orderId)}/resync`, {
    method: "POST",
  })
  const payload = await readJsonOrThrow<{ data: AdminPaymentOrder }>(res, "同步通道状态失败")
  return payload.data
}

export async function retryGrantAdminPayOrder(orderId: string): Promise<AdminPaymentOrder> {
  const res = await apiFetch(`/api/admin/pay/orders/${encodeURIComponent(orderId)}/retry-grant`, {
    method: "POST",
  })
  const payload = await readJsonOrThrow<{ data: AdminPaymentOrder }>(res, "重试发放失败")
  return payload.data
}

export async function closeAdminPayOrder(orderId: string, reason: string): Promise<AdminPaymentOrder> {
  const res = await apiFetch(`/api/admin/pay/orders/${encodeURIComponent(orderId)}/close`, {
    method: "POST",
    body: JSON.stringify({ reason }),
  })
  const payload = await readJsonOrThrow<{ data: AdminPaymentOrder }>(res, "关闭订单失败")
  return payload.data
}

export async function refundAdminPayOrder(
  orderId: string,
  body: { amount_cents: number; reason: string; revoke_entitlement: boolean }
): Promise<{ order: AdminPaymentOrder; refund: PaymentRefund }> {
  const res = await apiFetch(`/api/admin/pay/orders/${encodeURIComponent(orderId)}/refund`, {
    method: "POST",
    body: JSON.stringify(body),
  })
  const payload = await readJsonOrThrow<{ data: { order: AdminPaymentOrder; refund: PaymentRefund } }>(
    res,
    "发起退款失败"
  )
  return payload.data
}

export async function fetchAdminPayStats(days = 7): Promise<PaymentStats> {
  const res = await apiFetch(`/api/admin/pay/stats?days=${days}`)
  const payload = await readJsonOrThrow<{ data: PaymentStats }>(res, "加载支付统计失败")
  return payload.data
}

export async function fetchAdminPaySettings(): Promise<AdminPaySettings> {
  const res = await apiFetch("/api/admin/pay/settings")
  const payload = await readJsonOrThrow<{ data: AdminPaySettings }>(res, "加载支付配置失败")
  return payload.data
}

export async function saveAdminPaySettings(body: AdminPaySettingsPayload): Promise<AdminPaySettings> {
  const res = await apiFetch("/api/admin/pay/settings", {
    method: "PUT",
    body: JSON.stringify(body),
  })
  const payload = await readJsonOrThrow<{ data: AdminPaySettings }>(res, "保存支付配置失败")
  return payload.data
}

export async function testAdminPaySettings(): Promise<PaySettingsTestResult> {
  const res = await apiFetch("/api/admin/pay/settings/test", { method: "POST" })
  return readJsonOrThrow<PaySettingsTestResult>(res, "连通性检测失败")
}

export async function fetchEmbyGroups(): Promise<EmbyUserGroupItem[]> {
  try {
    const res = await apiFetch("/api/users/emby/groups")
    if (!res.ok) return []
    const payload = (await res.json()) as { data?: EmbyUserGroupItem[] }
    return payload.data ?? []
  } catch {
    return []
  }
}

export async function fetchEmbyLibraries(): Promise<EmbyLibraryItem[]> {
  try {
    if (isEmbeddedInLux()) {
      const res = await fetch("/api/v1/libraries", { credentials: "same-origin" })
      if (!res.ok) return []
      const payload = (await res.json()) as {
        libraries?: Array<{ id?: string; name?: string; path?: string }>
      }
      return (payload.libraries ?? [])
        .filter((lib): lib is { id: string; name: string; path?: string } => Boolean(lib.id && lib.name))
        .map(lib => ({ id: lib.id, name: lib.name, path: lib.path }))
    }
    const res = await apiFetch("/api/emby/libraries")
    if (!res.ok) return []
    const payload = (await res.json()) as { data?: EmbyLibraryItem[] }
    return payload.data ?? []
  } catch {
    return []
  }
}

// --- M7/M8: Daily Reconciliation, Anomalies, Stock Repair, CSV Export & Go-Live Readiness ---

export interface DailyReconcileRow {
  date: string
  created_orders: number
  paid_orders: number
  fulfilled_orders: number
  failed_grant_orders: number
  late_payment_orders: number
  paid_by_notify: number
  paid_by_query: number
  gmv_cents: number
  refunded_cents: number
  net_cents: number
}

export interface ReconcileTotals {
  created_orders: number
  paid_orders: number
  fulfilled_orders: number
  failed_grant_orders: number
  late_payment_orders: number
  paid_by_notify: number
  paid_by_query: number
  gmv_cents: number
  refunded_cents: number
  net_cents: number
}

export interface AnomalyOrderItem {
  order_id: string
  provider_order_id: string
  product_name: string
  product_type: PaymentProductType
  emby_user_name: string
  amount_cents: number
  pay_status: PayStatus
  grant_status: GrantStatus
  grant_attempts: number
  last_error: string
  late_payment: boolean
  verify_source: string
  created_at: string
  paid_at?: string | null
  updated_at: string
  issue_code: string
  issue_label: string
}

export interface StockDriftItem {
  product_id: string
  product_name: string
  stock: number
  recorded_reserved: number
  actual_reserved: number
  sold: number
}

export interface ReconcileAnomalies {
  total_count: number
  failed_grants: AnomalyOrderItem[]
  stuck_grants: AnomalyOrderItem[]
  late_payments: AnomalyOrderItem[]
  refund_issues: PaymentRefund[]
  stock_drifts: StockDriftItem[]
}

export interface ReconciliationReport {
  days: number
  generated_at: string
  last_paid_at?: string | null
  days_since_last_paid: number
  totals: ReconcileTotals
  daily: DailyReconcileRow[]
  anomalies: ReconcileAnomalies
}

export interface ReconcileSummary {
  expired_checked: number
  expired_closed: number
  stale_checked: number
  paid_recovered: number
  grants_retried: number
  grants_exhausted: number
  fee_errors: number
}

export interface ReconcilerStatus {
  running: boolean
  interval_seconds: number
  last_run_at?: string | null
  last_duration_ms: number
  run_count: number
  last_summary: ReconcileSummary
}

export interface ReconcileReportBundle {
  report: ReconciliationReport
  reconciler: ReconcilerStatus
}

export interface PayReadinessCheck {
  key: string
  title: string
  status: "pass" | "warn" | "fail"
  message: string
  action_hint?: string
  target_tab?: "overview" | "products" | "orders" | "reconcile" | "settings"
}

export interface PayReadinessResult {
  ready_for_live: boolean
  live_probed: boolean
  pass_count: number
  warn_count: number
  fail_count: number
  anomalies_count: number
  reconciler: ReconcilerStatus
  checks: PayReadinessCheck[]
}

export async function fetchAdminPayReconcileReport(days = 14): Promise<ReconcileReportBundle> {
  const res = await apiFetch(`/api/admin/pay/reconcile/report?days=${days}`)
  const payload = await readJsonOrThrow<{ data: ReconcileReportBundle }>(res, "加载对账报表失败")
  return payload.data
}

export async function runAdminPayReconcile(): Promise<{ summary: ReconcileSummary; reconciler: ReconcilerStatus }> {
  const res = await apiFetch("/api/admin/pay/reconcile/run", { method: "POST" })
  const payload = await readJsonOrThrow<{ data: { summary: ReconcileSummary; reconciler: ReconcilerStatus } }>(
    res,
    "触发对账巡检失败"
  )
  return payload.data
}

export async function repairAdminPayStock(): Promise<{ repaired_count: number; repaired: StockDriftItem[] }> {
  const res = await apiFetch("/api/admin/pay/reconcile/repair-stock", { method: "POST" })
  const payload = await readJsonOrThrow<{ data: { repaired_count: number; repaired: StockDriftItem[] } }>(
    res,
    "校准预占库存失败"
  )
  return payload.data
}

export async function downloadAdminPayReconcileCSV(days = 30): Promise<string> {
  const res = await apiFetch(`/api/admin/pay/reconcile/export?days=${days}`)
  if (!res.ok) {
    const text = await res.text()
    try {
      const parsed = JSON.parse(text) as { error?: string }
      if (parsed.error) throw new Error(parsed.error)
    } catch {
      // fall through
    }
    throw new Error("导出对账 CSV 失败")
  }
  const cd = res.headers.get("Content-Disposition") ?? ""
  const match = cd.match(/filename="?([^"]+)"?/i)
  const filename = match?.[1] || `lux-pay-reconcile-${days}d.csv`
  const blob = await res.blob()
  const url = URL.createObjectURL(blob)
  try {
    const a = document.createElement("a")
    a.href = url
    a.download = filename
    document.body.appendChild(a)
    a.click()
    a.remove()
  } finally {
    window.setTimeout(() => URL.revokeObjectURL(url), 1000)
  }
  return filename
}

export async function fetchAdminPayReadiness(live = false): Promise<PayReadinessResult> {
  const res = await apiFetch(`/api/admin/pay/readiness?live=${live ? "1" : "0"}`)
  const payload = await readJsonOrThrow<{ data: PayReadinessResult }>(res, "执行上线前自检失败")
  return payload.data
}
