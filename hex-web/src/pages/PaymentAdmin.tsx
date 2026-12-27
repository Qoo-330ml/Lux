import { useCallback, useEffect, useMemo, useState } from "react"
import { useSearchParams } from "react-router-dom"
import {
  AlertTriangle,
  Check,
  Copy,
  ExternalLink,
  Loader2,
  Package,
  Pencil,
  Plus,
  RefreshCw,
  Search,
  Sparkles,
  Trash2,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Pagination } from "@/components/ui/pagination"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import {
  GRANT_STATUS_LABELS,
  PAY_STATUS_LABELS,
  PRODUCT_TYPE_META,
  deleteAdminPayProduct,
  fetchAdminPayOrders,
  fetchAdminPayProducts,
  fetchAdminPaySettings,
  fetchAdminPayStats,
  fetchEmbyGroups,
  fetchEmbyLibraries,
  formatDateTime,
  formatYuan,
  parseJSONStringArray,
  seedAdminPayProducts,
  updateAdminPayProduct,
  type AdminPaySettings,
  type AdminPaymentOrder,
  type AdminPaymentProduct,
  type EmbyLibraryItem,
  type EmbyUserGroupItem,
  type PaymentProductType,
  type PaymentStats,
} from "@/lib/payment"
import { useToast } from "@/lib/toast"
import { appPath, cn, copyText } from "@/lib/utils"
import { OrderDetailPanel } from "@/pages/payment-admin/OrderDetailPanel"
import { PaySettingsTab } from "@/pages/payment-admin/PaySettingsTab"
import { PointsAdminTab } from "@/pages/payment-admin/PointsAdminTab"
import { ProductEditorDialog } from "@/pages/payment-admin/ProductEditorDialog"
import { ReconcileTab } from "@/pages/payment-admin/ReconcileTab"

type AdminTab = "overview" | "products" | "orders" | "points" | "reconcile" | "settings"

function parseAdminTab(raw: string | null): AdminTab {
  if (raw === "products" || raw === "orders" || raw === "points" || raw === "reconcile" || raw === "settings") {
    return raw
  }
  return "overview"
}

interface PaymentAdminPageProps {
  embedded?: boolean
}

function toneVariant(tone: "neutral" | "success" | "warning" | "danger") {
  switch (tone) {
    case "success":
      return "success" as const
    case "warning":
      return "warning" as const
    case "danger":
      return "destructive" as const
    default:
      return "default" as const
  }
}

export default function PaymentAdminPage({ embedded = false }: PaymentAdminPageProps) {
  const { toast } = useToast()
  const [searchParams, setSearchParams] = useSearchParams()
  const [tab, setTabState] = useState<AdminTab>(() => parseAdminTab(searchParams.get("tab")))
  useEffect(() => {
    setTabState(parseAdminTab(searchParams.get("tab")))
  }, [searchParams])
  const setTab = useCallback(
    (next: AdminTab) => {
      setTabState(next)
      setSearchParams(
        prev => {
          const nextParams = new URLSearchParams(prev)
          if (next === "overview") nextParams.delete("tab")
          else nextParams.set("tab", next)
          return nextParams
        },
        { replace: true },
      )
    },
    [setSearchParams],
  )
  const [copiedPayUrl, setCopiedPayUrl] = useState(false)

  // Shared settings summary (for refundEnabled & pay enabled badge)
  const [settingsSummary, setSettingsSummary] = useState<AdminPaySettings | null>(null)

  // Overview stats
  const [statsDays, setStatsDays] = useState<number>(7)
  const [stats, setStats] = useState<PaymentStats | null>(null)
  const [loadingStats, setLoadingStats] = useState(false)

  // Products state
  const [products, setProducts] = useState<AdminPaymentProduct[]>([])
  const [loadingProducts, setLoadingProducts] = useState(false)
  const [productTypeFilter, setProductTypeFilter] = useState<string>("all")
  const [seeding, setSeeding] = useState(false)
  const [groups, setGroups] = useState<EmbyUserGroupItem[]>([])
  const [libraries, setLibraries] = useState<EmbyLibraryItem[]>([])
  const [editorOpen, setEditorOpen] = useState(false)
  const [editingProduct, setEditingProduct] = useState<AdminPaymentProduct | null>(null)
  const [deletingProduct, setDeletingProduct] = useState<AdminPaymentProduct | null>(null)
  const [deletingBusy, setDeletingBusy] = useState(false)

  // Orders state
  const [orders, setOrders] = useState<AdminPaymentOrder[]>([])
  const [ordersTotal, setOrdersTotal] = useState(0)
  const [ordersPage, setOrdersPage] = useState(1)
  const [ordersPageSize, setOrdersPageSize] = useState(20)
  const [orderQuery, setOrderQuery] = useState("")
  const [orderSearchDraft, setOrderSearchDraft] = useState("")
  const [orderPayStatus, setOrderPayStatus] = useState("all")
  const [orderGrantStatus, setOrderGrantStatus] = useState("all")
  const [orderProductType, setOrderProductType] = useState("all")
  const [loadingOrders, setLoadingOrders] = useState(false)
  const [detailOrderId, setDetailOrderId] = useState<string | null>(null)

  const loadSettingsSummary = useCallback(async () => {
    try {
      const s = await fetchAdminPaySettings()
      setSettingsSummary(s)
    } catch {
      // non-fatal for top summary
    }
  }, [])

  const loadStats = useCallback(async (days: number) => {
    setLoadingStats(true)
    try {
      const data = await fetchAdminPayStats(days)
      setStats(data)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载统计失败", variant: "error" })
    } finally {
      setLoadingStats(false)
    }
  }, [toast])

  const loadProducts = useCallback(async () => {
    setLoadingProducts(true)
    try {
      const data = await fetchAdminPayProducts()
      setProducts(data)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载套餐失败", variant: "error" })
    } finally {
      setLoadingProducts(false)
    }
  }, [toast])

  const loadOrders = useCallback(async () => {
    setLoadingOrders(true)
    try {
      const res = await fetchAdminPayOrders({
        q: orderQuery,
        pay_status: orderPayStatus,
        grant_status: orderGrantStatus,
        product_type: orderProductType,
        page: ordersPage,
        page_size: ordersPageSize,
      })
      setOrders(res.items || [])
      setOrdersTotal(res.total || 0)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "加载订单失败", variant: "error" })
    } finally {
      setLoadingOrders(false)
    }
  }, [orderQuery, orderPayStatus, orderGrantStatus, orderProductType, ordersPage, ordersPageSize, toast])

  useEffect(() => {
    void loadSettingsSummary()
  }, [loadSettingsSummary])

  useEffect(() => {
    if (tab === "overview") {
      void loadStats(statsDays)
    } else if (tab === "products") {
      void loadProducts()
      if (groups.length === 0) void fetchEmbyGroups().then(setGroups)
      if (libraries.length === 0) void fetchEmbyLibraries().then(setLibraries)
    } else if (tab === "orders") {
      void loadOrders()
    } else if (tab === "points") {
      if (groups.length === 0) void fetchEmbyGroups().then(setGroups)
    }
  }, [tab, statsDays, loadStats, loadProducts, loadOrders, groups.length, libraries.length])

  const filteredProducts = useMemo(() => {
    if (productTypeFilter === "all") return products
    return products.filter(p => p.product_type === productTypeFilter)
  }, [products, productTypeFilter])

  const handleToggleProductEnabled = async (prod: AdminPaymentProduct, nextEnabled: boolean) => {
    try {
      const updated = await updateAdminPayProduct(prod.id, {
        name: prod.name,
        description: prod.description,
        product_type: prod.product_type,
        price_cents: prod.price_cents,
        currency: prod.currency,
        duration_days: prod.duration_days,
        group_id: prod.group_id,
        library_scope: prod.library_scope === "selected" ? "selected" : "all",
        allowed_library_ids: parseJSONStringArray(prod.allowed_library_ids_json),
        badge: prod.badge,
        features: parseJSONStringArray(prod.features_json),
        enabled: nextEnabled,
        sort_order: prod.sort_order,
        stock: prod.stock,
        per_user_limit: prod.per_user_limit,
      })
      setProducts(prev => prev.map(p => (p.id === prod.id ? updated : p)))
      toast({ text: `${prod.name} 已${nextEnabled ? "上架" : "下架"}`, variant: "success" })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "更新状态失败", variant: "error" })
    }
  }

  const handleSeedProducts = async () => {
    setSeeding(true)
    try {
      const res = await seedAdminPayProducts()
      setProducts(res.data || [])
      toast({
        text: res.inserted > 0 ? `已初始化 ${res.inserted} 个示例套餐` : "示例套餐已存在，无需重复创建",
        variant: "success",
      })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "初始化失败", variant: "error" })
    } finally {
      setSeeding(false)
    }
  }

  const handleConfirmDeleteProduct = async () => {
    if (!deletingProduct) return
    setDeletingBusy(true)
    try {
      await deleteAdminPayProduct(deletingProduct.id)
      setProducts(prev => prev.filter(p => p.id !== deletingProduct.id))
      toast({ text: `已下架并删除「${deletingProduct.name}」`, variant: "success" })
      setDeletingProduct(null)
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "删除失败", variant: "error" })
    } finally {
      setDeletingBusy(false)
    }
  }

  const handleCopyPayLink = async () => {
    const url = `${window.location.origin}${appPath("/pay")}`
    try {
      await copyText(url)
      setCopiedPayUrl(true)
      toast({ text: `购买页链接已复制：${url}`, variant: "success" })
      window.setTimeout(() => setCopiedPayUrl(false), 1800)
    } catch {
      toast({ text: "复制失败", variant: "error" })
    }
  }

  const jumpToFailedGrants = () => {
    setOrderPayStatus("paid")
    setOrderGrantStatus("failed")
    setOrderProductType("all")
    setOrderQuery("")
    setOrderSearchDraft("")
    setOrdersPage(1)
    setTab("orders")
  }

  const totalOrderPages = Math.max(1, Math.ceil(ordersTotal / ordersPageSize))

  return (
    <div className="space-y-5">
      {/* Header Bar */}
      {embedded ? (
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="max-w-full overflow-x-auto no-scrollbar pb-0.5">
            <SegmentedControl<AdminTab>
              value={tab}
              onChange={setTab}
              options={[
                { value: "overview", label: "概览统计" },
                { value: "products", label: "套餐商品" },
                { value: "orders", label: "订单流水" },
                { value: "points", label: "积分运营" },
                { value: "reconcile", label: "对账与上线" },
                { value: "settings", label: "通道与风控" },
              ]}
            />
          </div>

          <div className="flex flex-wrap items-center gap-1.5">
            {settingsSummary && (
              <Badge variant={settingsSummary.enabled ? "success" : "warning"}>
                {settingsSummary.enabled ? "收款已开启" : "收款已关闭"}
              </Badge>
            )}
            <Button type="button" variant="secondary" size="sm" className="h-8 rounded-full text-xs" onClick={() => void handleCopyPayLink()}>
              {copiedPayUrl ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
              复制 /pay 链接
            </Button>
            <a
              href={appPath("/pay")}
              target="_blank"
              rel="noreferrer"
              className="inline-flex h-8 items-center gap-1.5 rounded-full bg-secondary px-3 text-xs font-medium text-secondary-foreground transition-colors hover:bg-[var(--color-surface-hover)]"
            >
              预览购买页
              <ExternalLink className="h-3.5 w-3.5" />
            </a>
            <a
              href={appPath("/my")}
              target="_blank"
              rel="noreferrer"
              className="inline-flex h-8 items-center gap-1.5 rounded-full bg-secondary px-3 text-xs font-medium text-secondary-foreground transition-colors hover:bg-[var(--color-surface-hover)]"
            >
              会员与积分
              <ExternalLink className="h-3.5 w-3.5" />
            </a>
          </div>
        </div>
      ) : (
        <header className="flex flex-col gap-3">
          <div className="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between">
            <div className="flex flex-wrap items-center gap-2.5">
              <h1 className="hg-page-title">
                支付与积分
              </h1>
              {settingsSummary && (
                <Badge variant={settingsSummary.enabled ? "success" : "warning"}>
                  {settingsSummary.enabled ? "收款已开启" : "收款已关闭"}
                </Badge>
              )}
            </div>

            <div className="flex flex-wrap items-center gap-1.5">
              <Button type="button" variant="secondary" size="sm" className="rounded-full" onClick={() => void handleCopyPayLink()}>
                {copiedPayUrl ? <Check className="h-3.5 w-3.5 text-success" /> : <Copy className="h-3.5 w-3.5" />}
                复制 /pay 链接
              </Button>
              <a
                href={appPath("/pay")}
                target="_blank"
                rel="noreferrer"
                className="inline-flex h-8 items-center gap-1.5 rounded-full bg-secondary px-3 text-xs font-medium text-secondary-foreground transition-colors hover:bg-[var(--color-surface-hover)]"
              >
                预览购买页
                <ExternalLink className="h-3.5 w-3.5" />
              </a>
              <a
                href={appPath("/my")}
                target="_blank"
                rel="noreferrer"
                className="inline-flex h-8 items-center gap-1.5 rounded-full bg-secondary px-3 text-xs font-medium text-secondary-foreground transition-colors hover:bg-[var(--color-surface-hover)]"
              >
                会员与积分
                <ExternalLink className="h-3.5 w-3.5" />
              </a>
            </div>
          </div>

          <div className="max-w-full overflow-x-auto no-scrollbar pb-0.5">
            <SegmentedControl<AdminTab>
              value={tab}
              onChange={setTab}
              options={[
                { value: "overview", label: "概览统计" },
                { value: "products", label: "套餐商品" },
                { value: "orders", label: "订单流水" },
                { value: "points", label: "积分运营" },
                { value: "reconcile", label: "对账与上线" },
                { value: "settings", label: "通道与风控" },
              ]}
            />
          </div>
        </header>
      )}

      {/* TAB 1: OVERVIEW STATS */}
      {tab === "overview" && (
        <div className="space-y-5">
          {stats && stats.failed_grant_orders > 0 && (
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-destructive/35 bg-destructive/8 px-4 py-3 text-sm">
              <div className="flex items-center gap-2.5 text-destructive font-medium">
                <AlertTriangle className="h-4 w-4 shrink-0" />
                <span>
                  当前有 <strong>{stats.failed_grant_orders}</strong> 笔已支付订单处于“发放失败”状态，请及时排查或手动重试发放。
                </span>
              </div>
              <Button type="button" size="xs" variant="destructive" onClick={jumpToFailedGrants}>
                立即查看异常单
              </Button>
            </div>
          )}

          <div className="flex items-center justify-between gap-3">
            <div className="text-xs text-muted-foreground">统计周期</div>
            <div className="flex items-center gap-2">
              <SegmentedControl<string>
                value={String(statsDays)}
                onChange={v => setStatsDays(Number(v))}
                options={[
                  { value: "7", label: "近 7 天" },
                  { value: "30", label: "近 30 天" },
                  { value: "90", label: "近 90 天" },
                ]}
              />
              <Button
                type="button"
                variant="outline"
                size="icon-sm"
                onClick={() => void loadStats(statsDays)}
                aria-label="刷新统计"
              >
                <RefreshCw className={cn("h-3.5 w-3.5", loadingStats && "animate-spin")} />
              </Button>
            </div>
          </div>

          {loadingStats && !stats ? (
            <div className="hg-inset-group grid grid-cols-2 divide-y divide-border/70 lg:grid-cols-4 lg:divide-x lg:divide-y-0">
              {[0, 1, 2, 3].map(i => (
                <div key={i} className="h-28 animate-pulse p-4 sm:p-5" />
              ))}
            </div>
          ) : stats ? (
            <>
              <div className="hg-inset-group grid grid-cols-2 divide-y divide-border/70 lg:grid-cols-4 lg:divide-x lg:divide-y-0">
                <div className="p-4 sm:p-5">
                  <div className="text-[11.5px] font-medium text-muted-foreground">实收总额（GMV）</div>
                  <div className="mt-1.5 text-[1.65rem] sm:text-[1.8rem] font-extrabold leading-tight tracking-[-0.032em] tabular-nums">
                    {formatYuan(stats.gmv_cents)}
                  </div>
                  <div className="mt-1 text-xs text-muted-foreground tabular-nums">
                    净收入 {formatYuan(stats.net_cents)}
                  </div>
                </div>

                <div className="p-4 sm:p-5">
                  <div className="text-[11.5px] font-medium text-muted-foreground">成交单数 / 转化率</div>
                  <div className="mt-1.5 text-[1.65rem] sm:text-[1.8rem] font-extrabold leading-tight tracking-[-0.032em] tabular-nums">
                    {stats.paid_orders}
                    <span className="ml-1.5 text-sm font-medium text-muted-foreground">
                      / {stats.total_orders}
                    </span>
                  </div>
                  <div className="mt-1 text-xs text-muted-foreground tabular-nums">
                    支付转化 {(stats.conversion_rate * 100).toFixed(1)}% · 待付 {stats.unpaid_orders}
                  </div>
                </div>

                <div className="p-4 sm:p-5">
                  <div className="text-[11.5px] font-medium text-muted-foreground">累计退款</div>
                  <div className="mt-1.5 text-[1.65rem] sm:text-[1.8rem] font-extrabold leading-tight tracking-[-0.032em] tabular-nums">
                    {formatYuan(stats.refunded_cents)}
                  </div>
                  <div className="mt-1 text-xs text-muted-foreground">周期内已退回通道金额</div>
                </div>

                <div className="p-4 sm:p-5">
                  <div className="text-[11.5px] font-medium text-muted-foreground">发放失败异常单</div>
                  <div
                    className={cn(
                      "mt-1.5 text-[1.65rem] sm:text-[1.8rem] font-extrabold leading-tight tracking-[-0.032em] tabular-nums",
                      stats.failed_grant_orders > 0 ? "text-destructive" : "text-success"
                    )}
                  >
                    {stats.failed_grant_orders}
                  </div>
                  <div className="mt-1 text-xs text-muted-foreground">
                    {stats.failed_grant_orders > 0 ? "已付款待补发，点击顶部按钮处理" : "全部已付订单发放正常"}
                  </div>
                </div>
              </div>

              <div className="grid gap-4 lg:grid-cols-2">
                <section className="hg-inset-group p-5">
                  <h2 className="text-[14.5px] font-semibold">按套餐成交排行</h2>
                  {stats.by_product && stats.by_product.length > 0 ? (
                    <div className="mt-4 space-y-3">
                      {stats.by_product.map(item => {
                        const pct = stats.gmv_cents > 0 ? Math.max(4, Math.round((item.gmv_cents / stats.gmv_cents) * 100)) : 0
                        return (
                          <div key={item.product_id} className="space-y-1.5">
                            <div className="flex items-center justify-between gap-2 text-xs">
                              <span className="font-medium text-foreground truncate">{item.product_name}</span>
                              <span className="font-mono text-muted-foreground shrink-0">
                                {item.paid_count} 单 · {formatYuan(item.gmv_cents)}
                              </span>
                            </div>
                            <div className="h-1.5 w-full overflow-hidden rounded-full bg-secondary">
                              <div className="h-full rounded-full bg-primary" style={{ width: `${pct}%` }} />
                            </div>
                          </div>
                        )
                      })}
                    </div>
                  ) : (
                    <p className="mt-4 text-xs text-muted-foreground">当前周期内暂无成交记录。</p>
                  )}
                </section>

                <section className="hg-inset-group p-5">
                  <h2 className="text-[14.5px] font-semibold">按业务类型分布</h2>
                  {stats.by_type && stats.by_type.length > 0 ? (
                    <div className="mt-4 space-y-2">
                      {stats.by_type.map(row => {
                        const meta = PRODUCT_TYPE_META[row.product_type as PaymentProductType]
                        return (
                          <div
                            key={row.product_type}
                            className="flex items-center justify-between gap-3 rounded-xl bg-secondary/55 px-3.5 py-2.5 text-xs"
                          >
                            <div className="flex items-center gap-2">
                              <Badge variant={meta?.badgeVariant ?? "default"}>
                                {meta?.label ?? row.product_type}
                              </Badge>
                              <span className="text-muted-foreground">{row.paid_count} 笔成交</span>
                            </div>
                            <span className="font-mono font-semibold text-foreground">
                              {formatYuan(row.gmv_cents)}
                            </span>
                          </div>
                        )
                      })}
                    </div>
                  ) : (
                    <p className="mt-4 text-xs text-muted-foreground">当前周期内暂无分类数据。</p>
                  )}
                </section>
              </div>
            </>
          ) : null}
        </div>
      )}

      {/* TAB 2: PRODUCTS CRUD */}
      {tab === "products" && (
        <div className="space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="flex flex-wrap items-center gap-2">
              <Select value={productTypeFilter} onValueChange={setProductTypeFilter}>
                <SelectTrigger className="w-[150px] h-8 text-xs">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="all">全部分类</SelectItem>
                  <SelectItem value="plan_renew">会员续费</SelectItem>
                  <SelectItem value="permanent">永久买断</SelectItem>
                  <SelectItem value="plan_new">新用户开号</SelectItem>
                  <SelectItem value="whitelist">白名单</SelectItem>
                </SelectContent>
              </Select>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void loadProducts()}
                disabled={loadingProducts}
              >
                <RefreshCw className={cn("h-3.5 w-3.5", loadingProducts && "animate-spin")} />
                刷新
              </Button>
            </div>

            <div className="flex flex-wrap items-center gap-2">
              {products.length === 0 && (
                <Button type="button" variant="outline" size="sm" onClick={() => void handleSeedProducts()} disabled={seeding}>
                  {seeding ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Sparkles className="h-3.5 w-3.5" />}
                  一键初始化示例套餐
                </Button>
              )}
              <Button
                type="button"
                size="sm"
                onClick={() => {
                  setEditingProduct(null)
                  setEditorOpen(true)
                }}
              >
                <Plus className="h-3.5 w-3.5" />
                新建套餐
              </Button>
            </div>
          </div>

          {loadingProducts && products.length === 0 ? (
            <div className="hg-inset-group h-56 animate-pulse" />
          ) : filteredProducts.length === 0 ? (
            <div className="hg-inset-group p-10 text-center">
              <Package className="mx-auto h-9 w-9 text-muted-foreground" />
              <div className="mt-3 text-sm font-medium">暂无可展示的套餐商品</div>
              <p className="mt-1 text-xs text-muted-foreground">
                点击“新建套餐”自定义定价，或使用“一键初始化示例套餐”快速生成月/季/年/永久/开号模板。
              </p>
            </div>
          ) : (
            <TableWrap>
              <Table>
                <TableHead>
                  <TableRow>
                    <TableHeaderCell>套餐</TableHeaderCell>
                    <TableHeaderCell>类型</TableHeaderCell>
                    <TableHeaderCell>售价</TableHeaderCell>
                    <TableHeaderCell>有效期</TableHeaderCell>
                    <TableHeaderCell>库存 / 销量</TableHeaderCell>
                    <TableHeaderCell>上架</TableHeaderCell>
                    <TableHeaderCell className="text-right">操作</TableHeaderCell>
                  </TableRow>
                </TableHead>
                <tbody>
                  {filteredProducts.map(prod => {
                    const meta = PRODUCT_TYPE_META[prod.product_type]
                    return (
                      <TableRow key={prod.id}>
                        <TableCell>
                          <div className="flex items-center gap-2">
                            <span className="font-medium text-foreground">{prod.name}</span>
                            {prod.badge && <Badge variant="primary">{prod.badge}</Badge>}
                          </div>
                          <div className="font-mono text-[11px] text-muted-foreground">{prod.id}</div>
                        </TableCell>
                        <TableCell>
                          <Badge variant={meta?.badgeVariant ?? "default"}>
                            {meta?.shortLabel ?? prod.product_type}
                          </Badge>
                        </TableCell>
                        <TableCell className="font-mono font-semibold">{formatYuan(prod.price_cents)}</TableCell>
                        <TableCell className="text-xs text-muted-foreground">
                          {prod.duration_days > 0 ? `${prod.duration_days} 天` : "永久"}
                        </TableCell>
                        <TableCell className="font-mono text-xs text-muted-foreground">
                          {prod.stock > 0 ? `总 ${prod.stock} / 预占 ${prod.reserved} / 售 ${prod.sold}` : `不限 / 售 ${prod.sold}`}
                        </TableCell>
                        <TableCell>
                          <Switch
                            checked={prod.enabled}
                            onCheckedChange={checked => void handleToggleProductEnabled(prod, checked)}
                            aria-label={`切换 ${prod.name} 上架状态`}
                          />
                        </TableCell>
                        <TableCell className="text-right">
                          <div className="inline-flex items-center gap-1">
                            <Button
                              type="button"
                              variant="ghost"
                              size="xs"
                              onClick={() => {
                                setEditingProduct(prod)
                                setEditorOpen(true)
                              }}
                            >
                              <Pencil className="h-3.5 w-3.5" />
                              编辑
                            </Button>
                            <Button
                              type="button"
                              variant="ghost"
                              size="xs"
                              className="text-destructive hover:text-destructive"
                              onClick={() => setDeletingProduct(prod)}
                            >
                              <Trash2 className="h-3.5 w-3.5" />
                              删除
                            </Button>
                          </div>
                        </TableCell>
                      </TableRow>
                    )
                  })}
                </tbody>
              </Table>
            </TableWrap>
          )}
        </div>
      )}

      {/* TAB 3: ORDERS */}
      {tab === "orders" && (
        <div className="space-y-4">
          <form
            onSubmit={e => {
              e.preventDefault()
              setOrdersPage(1)
              setOrderQuery(orderSearchDraft.trim())
            }}
            className="flex flex-wrap items-center gap-2"
          >
            <div className="relative flex-1 min-w-[200px] max-w-sm">
              <Search className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
              <Input
                value={orderSearchDraft}
                onChange={e => setOrderSearchDraft(e.target.value)}
                placeholder="搜索订单号 / aoid / 用户名 / 套餐"
                className="pl-8 h-8.5 text-xs"
              />
            </div>

            <Select
              value={orderPayStatus}
              onValueChange={v => {
                setOrderPayStatus(v)
                setOrdersPage(1)
              }}
            >
              <SelectTrigger className="w-[125px] h-8.5 text-xs">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="all">全部支付态</SelectItem>
                <SelectItem value="unpaid">待支付</SelectItem>
                <SelectItem value="paid">已支付</SelectItem>
                <SelectItem value="expired">已过期</SelectItem>
                <SelectItem value="closed">已关闭</SelectItem>
                <SelectItem value="partial_refunded">部分退款</SelectItem>
                <SelectItem value="refunded">已退款</SelectItem>
              </SelectContent>
            </Select>

            <Select
              value={orderGrantStatus}
              onValueChange={v => {
                setOrderGrantStatus(v)
                setOrdersPage(1)
              }}
            >
              <SelectTrigger className="w-[125px] h-8.5 text-xs">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="all">全部发放态</SelectItem>
                <SelectItem value="none">未发放</SelectItem>
                <SelectItem value="pending">发放中</SelectItem>
                <SelectItem value="done">已发放</SelectItem>
                <SelectItem value="failed">发放失败</SelectItem>
                <SelectItem value="revoked">已回收</SelectItem>
              </SelectContent>
            </Select>

            <Select
              value={orderProductType}
              onValueChange={v => {
                setOrderProductType(v)
                setOrdersPage(1)
              }}
            >
              <SelectTrigger className="w-[125px] h-8.5 text-xs">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="all">全部类型</SelectItem>
                <SelectItem value="plan_renew">续费</SelectItem>
                <SelectItem value="permanent">永久</SelectItem>
                <SelectItem value="plan_new">开号</SelectItem>
                <SelectItem value="whitelist">白名单</SelectItem>
              </SelectContent>
            </Select>

            <Button type="submit" size="sm" variant="outline">
              搜索
            </Button>
            <Button
              type="button"
              size="icon-sm"
              variant="outline"
              onClick={() => void loadOrders()}
              aria-label="刷新订单列表"
            >
              <RefreshCw className={cn("h-3.5 w-3.5", loadingOrders && "animate-spin")} />
            </Button>
          </form>

          <div className="hg-inset-group overflow-hidden">
            {loadingOrders && orders.length === 0 ? (
              <div className="flex items-center justify-center py-14 text-xs text-muted-foreground gap-2">
                <Loader2 className="h-4 w-4 animate-spin" />
                正在加载订单…
              </div>
            ) : orders.length === 0 ? (
              <div className="py-14 text-center text-xs text-muted-foreground">
                暂无符合条件的订单记录
              </div>
            ) : (
              <TableWrap className="border-0 rounded-none">
                <Table>
                  <TableHead>
                    <TableRow>
                      <TableHeaderCell>订单号</TableHeaderCell>
                      <TableHeaderCell>用户 / 套餐</TableHeaderCell>
                      <TableHeaderCell>实付金额</TableHeaderCell>
                      <TableHeaderCell>支付状态</TableHeaderCell>
                      <TableHeaderCell>发放状态</TableHeaderCell>
                      <TableHeaderCell>创建时间</TableHeaderCell>
                      <TableHeaderCell className="text-right">详情</TableHeaderCell>
                    </TableRow>
                  </TableHead>
                  <tbody>
                    {orders.map(ord => {
                      const ps = PAY_STATUS_LABELS[ord.pay_status]
                      const gs = GRANT_STATUS_LABELS[ord.grant_status]
                      return (
                        <TableRow
                          key={ord.order_id}
                          className="cursor-pointer"
                          onClick={() => setDetailOrderId(ord.order_id)}
                        >
                          <TableCell>
                            <div className="font-mono text-xs text-foreground">{ord.order_id}</div>
                            {ord.provider_order_id && (
                              <div className="font-mono text-[11px] text-muted-foreground truncate max-w-[160px]">
                                {ord.provider_order_id}
                              </div>
                            )}
                          </TableCell>
                          <TableCell>
                            <div className="text-xs font-medium text-foreground">{ord.emby_user_name}</div>
                            <div className="text-[11px] text-muted-foreground">{ord.product_name}</div>
                          </TableCell>
                          <TableCell className="font-mono text-xs font-semibold">
                            {formatYuan(ord.amount_cents)}
                            {ord.refunded_cents > 0 && (
                              <div className="text-[11px] font-normal text-destructive">
                                已退 {formatYuan(ord.refunded_cents)}
                              </div>
                            )}
                          </TableCell>
                          <TableCell>
                            <div className="flex items-center gap-1">
                              <Badge variant={toneVariant(ps.tone)}>{ps.label}</Badge>
                              {ord.late_payment && <Badge variant="warning">补付</Badge>}
                            </div>
                          </TableCell>
                          <TableCell>
                            <Badge variant={toneVariant(gs.tone)}>{gs.label}</Badge>
                          </TableCell>
                          <TableCell className="font-mono text-[11px] text-muted-foreground">
                            {formatDateTime(ord.created_at)}
                          </TableCell>
                          <TableCell className="text-right">
                            <Button
                              type="button"
                              variant="outline"
                              size="xs"
                              onClick={e => {
                                e.stopPropagation()
                                setDetailOrderId(ord.order_id)
                              }}
                            >
                              查看
                            </Button>
                          </TableCell>
                        </TableRow>
                      )
                    })}
                  </tbody>
                </Table>
              </TableWrap>
            )}
          </div>

          {ordersTotal > 0 && (
            <Pagination
              page={ordersPage}
              totalPages={totalOrderPages}
              totalItems={ordersTotal}
              pageSize={ordersPageSize}
              pageSizeOptions={[10, 20, 50]}
              onPageChange={setOrdersPage}
              onPageSizeChange={size => {
                setOrdersPageSize(size)
                setOrdersPage(1)
              }}
            />
          )}
        </div>
      )}

      {/* TAB: POINTS OPERATIONS */}
      {tab === "points" && <PointsAdminTab groups={groups} />}

      {/* TAB 4: RECONCILIATION & GO-LIVE READINESS */}
      {tab === "reconcile" && (
        <ReconcileTab
          onOpenOrder={setDetailOrderId}
          onSwitchTab={setTab}
          onDataChanged={() => {
            if (stats) void loadStats(statsDays)
            void loadProducts()
            void loadOrders()
          }}
        />
      )}

      {/* TAB 5: SETTINGS */}
      {tab === "settings" && (
        <PaySettingsTab onSettingsUpdated={s => setSettingsSummary(s)} />
      )}

      {/* Product Create / Edit Dialog */}
      <ProductEditorDialog
        open={editorOpen}
        onOpenChange={setEditorOpen}
        product={editingProduct}
        groups={groups}
        libraries={libraries}
        onSaved={saved => {
          setProducts(prev => {
            const exists = prev.some(p => p.id === saved.id)
            return exists ? prev.map(p => (p.id === saved.id ? saved : p)) : [...prev, saved]
          })
          toast({ text: `套餐「${saved.name}」已保存`, variant: "success" })
        }}
      />

      {/* Delete Product Confirmation Dialog */}
      <Dialog open={Boolean(deletingProduct)} onOpenChange={open => !open && setDeletingProduct(null)}>
        <DialogContent className="max-w-sm">
          <DialogHeader>
            <DialogTitle>确认删除套餐？</DialogTitle>
            <DialogDescription>
              套餐「{deletingProduct?.name}」将被立即下架并软删除；已产生的历史订单与权益快照不受影响。
            </DialogDescription>
          </DialogHeader>
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setDeletingProduct(null)} disabled={deletingBusy}>
              取消
            </Button>
            <Button
              type="button"
              variant="destructive"
              onClick={() => void handleConfirmDeleteProduct()}
              disabled={deletingBusy}
            >
              {deletingBusy && <Loader2 className="h-4 w-4 animate-spin" />}
              确认删除
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Order Detail SlidePanel */}
      <OrderDetailPanel
        orderId={detailOrderId}
        refundEnabled={Boolean(settingsSummary?.refund_enabled)}
        onClose={() => setDetailOrderId(null)}
        onChanged={() => {
          void loadOrders()
          if (stats) void loadStats(statsDays)
        }}
      />
    </div>
  )
}
