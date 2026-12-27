import { useCallback, useEffect, useState } from "react"
import {
  Activity,
  AlertTriangle,
  ArrowRight,
  CheckCircle2,
  Download,
  Loader2,
  Play,
  RefreshCw,
  ShieldCheck,
  Wrench,
  XCircle,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import {
  downloadAdminPayReconcileCSV,
  fetchAdminPayReadiness,
  fetchAdminPayReconcileReport,
  formatDateTime,
  formatYuan,
  repairAdminPayStock,
  runAdminPayReconcile,
  type PayReadinessCheck,
  type PayReadinessResult,
  type ReconcileReportBundle,
} from "@/lib/payment"
import { useToast } from "@/lib/toast"
import { cn, isEmbeddedInLux } from "@/lib/utils"

type PaymentTabKey = "overview" | "products" | "orders" | "points" | "reconcile" | "settings"

interface ReconcileTabProps {
  onOpenOrder: (orderId: string) => void
  onSwitchTab: (tab: PaymentTabKey) => void
  onDataChanged?: () => void
}

function checkStatusIcon(status: PayReadinessCheck["status"]) {
  if (status === "pass") return <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-500" />
  if (status === "warn") return <AlertTriangle className="h-4 w-4 shrink-0 text-amber-500" />
  return <XCircle className="h-4 w-4 shrink-0 text-destructive" />
}

function checkStatusBadge(status: PayReadinessCheck["status"]) {
  if (status === "pass") return <Badge variant="success">通过</Badge>
  if (status === "warn") return <Badge variant="warning">建议优化</Badge>
  return <Badge variant="destructive">阻塞项</Badge>
}

export function ReconcileTab({ onOpenOrder, onSwitchTab, onDataChanged }: ReconcileTabProps) {
  const { toast } = useToast()
  const [days, setDays] = useState<number>(14)
  const [bundle, setBundle] = useState<ReconcileReportBundle | null>(null)
  const [readiness, setReadiness] = useState<PayReadinessResult | null>(null)
  const [loadingReport, setLoadingReport] = useState(false)
  const [loadingReadiness, setLoadingReadiness] = useState(false)
  const [runningReconcile, setRunningReconcile] = useState(false)
  const [repairingStock, setRepairingStock] = useState(false)
  const [exporting, setExporting] = useState(false)

  const loadReport = useCallback(
    async (targetDays: number) => {
      setLoadingReport(true)
      try {
        const data = await fetchAdminPayReconcileReport(targetDays)
        setBundle(data)
      } catch (err) {
        toast({ text: err instanceof Error ? err.message : "加载对账报表失败", variant: "error" })
      } finally {
        setLoadingReport(false)
      }
    },
    [toast]
  )

  const loadReadiness = useCallback(
    async (live: boolean) => {
      setLoadingReadiness(true)
      try {
        const data = await fetchAdminPayReadiness(live)
        setReadiness(data)
        if (live) {
          toast({
            text: data.ready_for_live ? "深度自检通过，已满足上线条件" : `深度自检发现 ${data.fail_count} 项阻塞项`,
            variant: data.ready_for_live ? "success" : "error",
          })
        }
      } catch (err) {
        toast({ text: err instanceof Error ? err.message : "上线自检失败", variant: "error" })
      } finally {
        setLoadingReadiness(false)
      }
    },
    [toast]
  )

  useEffect(() => {
    void loadReport(days)
  }, [days, loadReport])

  useEffect(() => {
    void loadReadiness(false)
  }, [loadReadiness])

  const handleRunReconcile = async () => {
    setRunningReconcile(true)
    try {
      const res = await runAdminPayReconcile()
      const s = res.summary
      toast({
        text: `巡检完成：超时关闭 ${s.expired_closed}，补单恢复 ${s.paid_recovered}，重试发放 ${s.grants_retried}`,
        variant: "success",
      })
      await Promise.all([loadReport(days), loadReadiness(false)])
      onDataChanged?.()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "执行对账巡检失败", variant: "error" })
    } finally {
      setRunningReconcile(false)
    }
  }

  const handleRepairStock = async () => {
    setRepairingStock(true)
    try {
      const res = await repairAdminPayStock()
      toast({
        text: res.repaired_count > 0 ? `已校准 ${res.repaired_count} 个商品的预占库存` : "所有商品库存一致，无需校准",
        variant: "success",
      })
      await Promise.all([loadReport(days), loadReadiness(false)])
      onDataChanged?.()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "库存校准失败", variant: "error" })
    } finally {
      setRepairingStock(false)
    }
  }

  const handleExportCSV = async () => {
    setExporting(true)
    try {
      const filename = await downloadAdminPayReconcileCSV(days)
      toast({ text: `已导出对账明细：${filename}`, variant: "success" })
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "导出 CSV 失败", variant: "error" })
    } finally {
      setExporting(false)
    }
  }

  const report = bundle?.report
  const reconciler = bundle?.reconciler ?? readiness?.reconciler
  const anomalies = report?.anomalies
  const embedded = isEmbeddedInLux()
  const readinessChecks = (readiness?.checks ?? []).map(item => {
    if (embedded && item.key === "emby_server" && item.status === "fail") {
      return {
        ...item,
        title: "内置 Lux 媒体服务直连",
        status: "pass" as const,
        message: "当前以内嵌模式直连 Lux 媒体服务，支付与积分权益通过进程内桥接自动生效，无需配置外部 Emby。",
        action_hint: undefined,
      }
    }
    return item
  })
  const effectiveFailCount = readiness
    ? readinessChecks.filter(c => c.status === "fail").length
    : 0
  const effectiveWarnCount = readiness
    ? readinessChecks.filter(c => c.status === "warn").length
    : 0
  const effectiveReadyForLive = Boolean(readiness && effectiveFailCount === 0)
  const stockDrifts = anomalies?.stock_drifts ?? []
  const failedGrants = anomalies?.failed_grants ?? []
  const stuckGrants = anomalies?.stuck_grants ?? []
  const refundIssues = anomalies?.refund_issues ?? []
  const latePayments = anomalies?.late_payments ?? []
  const dailyRows = report?.daily ?? []
  const totals = report?.totals
  const webhookRatioWarning =
    Boolean(totals && totals.paid_orders > 0 && totals.paid_by_query > 0)

  return (
    <div className="space-y-6">
      {/* SECTION 1: GO-LIVE READINESS CHECKLIST */}
      <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div className="space-y-1">
            <div className="flex items-center gap-2">
              <ShieldCheck className="h-4.5 w-4.5 text-primary" />
              <h2 className="text-[15px] font-semibold tracking-tight">上线前自检清单</h2>
              {readiness && (
                <Badge variant={effectiveReadyForLive ? "success" : "destructive"}>
                  {effectiveReadyForLive ? "可正式上线" : `${effectiveFailCount} 项阻塞`}
                </Badge>
              )}
              {readiness && effectiveWarnCount > 0 && (
                <Badge variant="warning">{effectiveWarnCount} 项建议</Badge>
              )}
            </div>
            <p className="text-xs text-muted-foreground">
              {embedded
                ? "核对通道密钥、公网 HTTPS 回调、媒体服务直连、上架商品、密钥持久化、通知告警与后台对账协程状态。"
                : "核对通道密钥、公网 HTTPS 回调、Emby 连通性、上架商品、密钥持久化、通知告警与后台对账协程状态。"}
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={loadingReadiness}
              onClick={() => void loadReadiness(false)}
            >
              <RefreshCw className={cn("h-3.5 w-3.5", loadingReadiness && "animate-spin")} />
              刷新检查
            </Button>
            <Button
              type="button"
              size="sm"
              disabled={loadingReadiness}
              onClick={() => void loadReadiness(true)}
            >
              {loadingReadiness ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <ShieldCheck className="h-3.5 w-3.5" />}
              {embedded ? "深度自检（含通道探测）" : "深度自检（含通道与 Emby 探测）"}
            </Button>
          </div>
        </div>

        {report && report.days_since_last_paid >= 20 && (
          <div className="flex items-start gap-2.5 rounded-xl border border-amber-500/35 bg-amber-500/8 px-3.5 py-2.5 text-xs text-amber-800 dark:text-amber-300">
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
            <div>
              距离上一笔成交已过去 <strong>{report.days_since_last_paid} 天</strong>
              （上次成交：{formatDateTime(report.last_paid_at)}）。XorPay 通道连续 30 天无交易可能触发权限回收，建议定期做一笔小额实单保活。
            </div>
          </div>
        )}

        {loadingReadiness && !readiness ? (
          <div className="grid gap-2.5 md:grid-cols-2">
            {[0, 1, 2, 3, 4, 5].map(i => (
              <div key={i} className="h-16 animate-pulse rounded-xl border border-border bg-secondary/40" />
            ))}
          </div>
        ) : readiness ? (
          <div className="grid gap-2.5 md:grid-cols-2">
            {readinessChecks.map(item => (
              <div
                key={item.key}
                className={cn(
                  "flex items-start justify-between gap-3 rounded-xl border px-3.5 py-3 text-xs",
                  item.status === "fail"
                    ? "border-destructive/40 bg-destructive/5"
                    : item.status === "warn"
                      ? "border-amber-500/30 bg-amber-500/5"
                      : "border-border/80 bg-secondary/25"
                )}
              >
                <div className="flex items-start gap-2.5 min-w-0">
                  <div className="mt-0.5">{checkStatusIcon(item.status)}</div>
                  <div className="min-w-0 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="font-semibold text-foreground">{item.title}</span>
                      {checkStatusBadge(item.status)}
                    </div>
                    <p className="text-muted-foreground break-words leading-relaxed">{item.message}</p>
                    {item.action_hint && (
                      <p className="text-[11px] font-medium text-foreground/80">建议：{item.action_hint}</p>
                    )}
                  </div>
                </div>
                {item.target_tab && item.target_tab !== "reconcile" && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="xs"
                    className="shrink-0"
                    onClick={() => onSwitchTab(item.target_tab!)}
                  >
                    前往
                    <ArrowRight className="h-3 w-3" />
                  </Button>
                )}
              </div>
            ))}
          </div>
        ) : null}
      </section>

      {/* SECTION 2: RECONCILER WORKER & ANOMALY INSPECTION */}
      <section className="rounded-[18px] border border-border bg-card p-5 space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="space-y-1">
            <div className="flex items-center gap-2">
              <Activity className="h-4.5 w-4.5 text-primary" />
              <h2 className="text-[15px] font-semibold tracking-tight">后台兜底巡检与异常处置</h2>
              {reconciler && (
                <Badge variant={reconciler.running ? "success" : "destructive"}>
                  {reconciler.running ? `运行中 · ${reconciler.interval_seconds}s` : "未运行"}
                </Badge>
              )}
            </div>
            <p className="text-xs text-muted-foreground">
              {reconciler?.last_run_at
                ? `最近巡检：${formatDateTime(reconciler.last_run_at)}（耗时 ${reconciler.last_duration_ms}ms，累计 ${reconciler.run_count} 次；上次关闭 ${reconciler.last_summary?.expired_closed ?? 0} 单，补单 ${reconciler.last_summary?.paid_recovered ?? 0} 单，重试发放 ${reconciler.last_summary?.grants_retried ?? 0} 单）`
                : "定时自动回收超时预占库存、对在途单做主动查询补单并对失败发放执行退避重试。"}
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            {stockDrifts.length > 0 && (
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={repairingStock}
                onClick={() => void handleRepairStock()}
              >
                {repairingStock ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Wrench className="h-3.5 w-3.5" />}
                一键校准预占库存 ({stockDrifts.length})
              </Button>
            )}
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={runningReconcile}
              onClick={() => void handleRunReconcile()}
            >
              {runningReconcile ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Play className="h-3.5 w-3.5" />}
              立即执行一次巡检
            </Button>
          </div>
        </div>

        {anomalies && anomalies.total_count === 0 && latePayments.length === 0 ? (
          <div className="flex items-center gap-2.5 rounded-xl border border-emerald-500/25 bg-emerald-500/5 px-4 py-3 text-xs text-emerald-700 dark:text-emerald-300">
            <CheckCircle2 className="h-4 w-4 shrink-0" />
            当前无发放失败、发放卡死、退款失败或库存预占漂移，资金与权益状态一致。
          </div>
        ) : anomalies ? (
          <div className="space-y-3">
            {/* Failed & stuck grants */}
            {(failedGrants.length > 0 || stuckGrants.length > 0) && (
              <div className="space-y-2">
                <div className="text-xs font-semibold text-destructive">
                  待人工干预的发放异常（{failedGrants.length + stuckGrants.length}）
                </div>
                <div className="space-y-1.5">
                  {[...failedGrants, ...stuckGrants].map(item => (
                    <div
                      key={item.order_id}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-destructive/30 bg-destructive/5 px-3.5 py-2.5 text-xs"
                    >
                      <div className="min-w-0 space-y-0.5">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="font-mono font-semibold">{item.order_id}</span>
                          <span className="text-foreground">{item.emby_user_name}</span>
                          <span className="text-muted-foreground">{item.product_name}</span>
                          <Badge variant="destructive">{item.issue_label}</Badge>
                        </div>
                        {item.last_error && (
                          <div className="text-[11px] text-destructive/90 truncate max-w-2xl">
                            最近错误：{item.last_error}
                          </div>
                        )}
                      </div>
                      <Button type="button" size="xs" variant="outline" onClick={() => onOpenOrder(item.order_id)}>
                        打开处理
                      </Button>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {/* Stock reservation drifts */}
            {stockDrifts.length > 0 && (
              <div className="space-y-2">
                <div className="text-xs font-semibold text-amber-600 dark:text-amber-400">
                  限量商品预占库存漂移（{stockDrifts.length}）
                </div>
                <div className="grid gap-2 sm:grid-cols-2">
                  {stockDrifts.map(d => (
                    <div
                      key={d.product_id}
                      className="flex items-center justify-between rounded-xl border border-amber-500/30 bg-amber-500/5 px-3.5 py-2.5 text-xs"
                    >
                      <div>
                        <div className="font-medium text-foreground">{d.product_name}</div>
                        <div className="font-mono text-[11px] text-muted-foreground">
                          库记预占 {d.recorded_reserved} → 实际未付占用 {d.actual_reserved}（总库存 {d.stock} / 已售 {d.sold}）
                        </div>
                      </div>
                      <Badge variant="warning">待校准</Badge>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {/* Refund issues */}
            {refundIssues.length > 0 && (
              <div className="space-y-2">
                <div className="text-xs font-semibold text-destructive">
                  退款异常记录（近 30 天：{refundIssues.length}）
                </div>
                <div className="space-y-1.5">
                  {refundIssues.map(rf => (
                    <div
                      key={rf.id}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-destructive/30 bg-destructive/5 px-3.5 py-2.5 text-xs"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono font-semibold">{rf.order_id}</span>
                        <span className="font-mono">{formatYuan(rf.amount_cents)}</span>
                        <Badge variant="destructive">{rf.status}</Badge>
                        <span className="text-muted-foreground">{rf.reason || "未填原因"}</span>
                      </div>
                      <Button type="button" size="xs" variant="outline" onClick={() => onOpenOrder(rf.order_id)}>
                        查看订单
                      </Button>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {/* Late payments notice */}
            {latePayments.length > 0 && (
              <div className="space-y-2">
                <div className="text-xs font-semibold text-muted-foreground">
                  过期后晚到款补发记录（近 30 天：{latePayments.length}，仅留痕审计）
                </div>
                <div className="space-y-1.5">
                  {latePayments.slice(0, 5).map(item => (
                    <div
                      key={item.order_id}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border bg-secondary/30 px-3.5 py-2 text-xs"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono">{item.order_id}</span>
                        <span>{item.emby_user_name}</span>
                        <span className="font-mono font-medium">{formatYuan(item.amount_cents)}</span>
                        <Badge variant="warning">延迟入账</Badge>
                        <span className="text-[11px] text-muted-foreground">{formatDateTime(item.paid_at)}</span>
                      </div>
                      <Button type="button" size="xs" variant="ghost" onClick={() => onOpenOrder(item.order_id)}>
                        详情
                      </Button>
                    </div>
                  ))}
                </div>
              </div>
            )}
          </div>
        ) : null}
      </section>

      {/* SECTION 3: DAILY RECONCILIATION LEDGER & CSV EXPORT */}
      <section className="space-y-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2">
            <h2 className="text-[15px] font-semibold tracking-tight">按日对账台账</h2>
            <div className="flex items-center gap-1">
              {[7, 14, 30, 90].map(d => (
                <button
                  key={d}
                  type="button"
                  onClick={() => setDays(d)}
                  className={cn(
                    "rounded-full border px-3 py-1 text-xs font-medium transition-colors cursor-pointer",
                    days === d
                      ? "border-primary bg-primary text-primary-foreground"
                      : "border-border bg-card text-muted-foreground hover:text-foreground"
                  )}
                >
                  近 {d} 天
                </button>
              ))}
            </div>
          </div>

          <div className="flex items-center gap-2">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={loadingReport}
              onClick={() => void loadReport(days)}
            >
              <RefreshCw className={cn("h-3.5 w-3.5", loadingReport && "animate-spin")} />
              刷新
            </Button>
            <Button
              type="button"
              size="sm"
              disabled={exporting}
              onClick={() => void handleExportCSV()}
            >
              {exporting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Download className="h-3.5 w-3.5" />}
              导出对账 CSV
            </Button>
          </div>
        </div>

        {webhookRatioWarning && totals && (
          <div className="flex items-start gap-2.5 rounded-xl border border-amber-500/35 bg-amber-500/8 px-3.5 py-2.5 text-xs text-amber-800 dark:text-amber-300">
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
            <div>
              近 {days} 天共有 <strong>{totals.paid_by_query}</strong> 笔订单通过主动查询补单入账
              （异步回调入账 {totals.paid_by_notify} 笔）。若回调占比偏低，请检查公网反代或防火墙是否拦截了{" "}
              <code className="font-mono">/api/public/pay/callback/xorpay</code>。
            </div>
          </div>
        )}

        {totals && (
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
            <div className="rounded-[16px] border border-border bg-card px-4 py-3.5">
              <div className="text-xs text-muted-foreground">区间实收 GMV</div>
              <div className="mt-1 font-mono text-xl font-bold">{formatYuan(totals.gmv_cents)}</div>
              <div className="mt-0.5 text-[11px] text-muted-foreground">
                已付 {totals.paid_orders} / 创建 {totals.created_orders} 单
              </div>
            </div>
            <div className="rounded-[16px] border border-border bg-card px-4 py-3.5">
              <div className="text-xs text-muted-foreground">区间退款总额</div>
              <div className="mt-1 font-mono text-xl font-bold text-destructive">
                {formatYuan(totals.refunded_cents)}
              </div>
              <div className="mt-0.5 text-[11px] text-muted-foreground">按退款成功日期统计</div>
            </div>
            <div className="rounded-[16px] border border-border bg-card px-4 py-3.5">
              <div className="text-xs text-muted-foreground">区间净收入</div>
              <div className="mt-1 font-mono text-xl font-bold text-emerald-600 dark:text-emerald-400">
                {formatYuan(totals.net_cents)}
              </div>
              <div className="mt-0.5 text-[11px] text-muted-foreground">GMV 扣除已退款项</div>
            </div>
            <div className="rounded-[16px] border border-border bg-card px-4 py-3.5">
              <div className="text-xs text-muted-foreground">回调 vs 主动补单</div>
              <div className="mt-1 font-mono text-xl font-bold">
                {totals.paid_by_notify} / {totals.paid_by_query}
              </div>
              <div className="mt-0.5 text-[11px] text-muted-foreground">
                完成发放 {totals.fulfilled_orders} · 延迟补付 {totals.late_payment_orders}
              </div>
            </div>
          </div>
        )}

        <TableWrap>
          <Table>
            <TableHead>
              <TableRow>
                <TableHeaderCell>日期</TableHeaderCell>
                <TableHeaderCell className="text-right">创建 / 成交</TableHeaderCell>
                <TableHeaderCell className="text-right">回调 / 补单</TableHeaderCell>
                <TableHeaderCell className="text-right">实收 GMV</TableHeaderCell>
                <TableHeaderCell className="text-right">退款</TableHeaderCell>
                <TableHeaderCell className="text-right">净收入</TableHeaderCell>
                <TableHeaderCell className="text-right">异常 / 补付</TableHeaderCell>
              </TableRow>
            </TableHead>
            <tbody>
              {loadingReport && !report ? (
                <TableRow>
                  <TableCell colSpan={7} className="py-10 text-center text-xs text-muted-foreground">
                    正在汇总按日对账数据…
                  </TableCell>
                </TableRow>
              ) : dailyRows.length > 0 ? (
                dailyRows.map(row => {
                  const hasActivity = row.created_orders > 0 || row.paid_orders > 0 || row.refunded_cents > 0
                  return (
                    <TableRow key={row.date} className={cn(!hasActivity && "opacity-55")}>
                      <TableCell className="font-mono text-xs font-medium">{row.date}</TableCell>
                      <TableCell className="text-right font-mono text-xs">
                        {row.created_orders} / <span className="font-semibold text-foreground">{row.paid_orders}</span>
                      </TableCell>
                      <TableCell className="text-right font-mono text-xs text-muted-foreground">
                        {row.paid_by_notify} /{" "}
                        <span className={cn(row.paid_by_query > 0 && "font-semibold text-amber-600 dark:text-amber-400")}>
                          {row.paid_by_query}
                        </span>
                      </TableCell>
                      <TableCell className="text-right font-mono text-xs font-semibold">
                        {formatYuan(row.gmv_cents)}
                      </TableCell>
                      <TableCell className="text-right font-mono text-xs text-destructive">
                        {row.refunded_cents > 0 ? `-${formatYuan(row.refunded_cents)}` : "¥0.00"}
                      </TableCell>
                      <TableCell className="text-right font-mono text-xs font-semibold text-emerald-600 dark:text-emerald-400">
                        {formatYuan(row.net_cents)}
                      </TableCell>
                      <TableCell className="text-right font-mono text-xs">
                        {row.failed_grant_orders > 0 && (
                          <Badge variant="destructive" className="mr-1">
                            失败 {row.failed_grant_orders}
                          </Badge>
                        )}
                        {row.late_payment_orders > 0 && (
                          <Badge variant="warning">补付 {row.late_payment_orders}</Badge>
                        )}
                        {row.failed_grant_orders === 0 && row.late_payment_orders === 0 && (
                          <span className="text-muted-foreground">—</span>
                        )}
                      </TableCell>
                    </TableRow>
                  )
                })
              ) : (
                <TableRow>
                  <TableCell colSpan={7} className="py-10 text-center text-xs text-muted-foreground">
                    暂无对账数据
                  </TableCell>
                </TableRow>
              )}
            </tbody>
          </Table>
        </TableWrap>
      </section>
    </div>
  )
}
