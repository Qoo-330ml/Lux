import { useCallback, useEffect, useState } from "react"
import {
  AlertCircle,
  AlertTriangle,
  Check,
  Copy,
  Loader2,
  RefreshCw,
  RotateCcw,
  Undo2,
  XCircle,
} from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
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
import { Label } from "@/components/ui/label"
import {
  GRANT_STATUS_LABELS,
  PAY_STATUS_LABELS,
  PRODUCT_TYPE_META,
  centsToYuan,
  closeAdminPayOrder,
  fetchAdminPayOrderDetail,
  formatDateTime,
  formatYuan,
  refundAdminPayOrder,
  resyncAdminPayOrder,
  retryGrantAdminPayOrder,
  yuanStringToCents,
  type AdminOrderDetail,
} from "@/lib/payment"
import { useToast } from "@/lib/toast"
import { copyText, isEmbeddedInLux } from "@/lib/utils"

interface OrderDetailPanelProps {
  orderId: string | null
  refundEnabled: boolean
  onClose: () => void
  onChanged: () => void
}

function toneToBadgeVariant(tone: "neutral" | "success" | "warning" | "danger") {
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

export function OrderDetailPanel({
  orderId,
  refundEnabled,
  onClose,
  onChanged,
}: OrderDetailPanelProps) {
  const { toast } = useToast()
  const [loading, setLoading] = useState(false)
  const [detail, setDetail] = useState<AdminOrderDetail | null>(null)
  const [error, setError] = useState("")
  const [busyAction, setBusyAction] = useState<"" | "resync" | "retry" | "close" | "refund">("")
  const [copiedKey, setCopiedKey] = useState("")

  // Refund modal state
  const [refundOpen, setRefundOpen] = useState(false)
  const [refundYuan, setRefundYuan] = useState("")
  const [refundReason, setRefundReason] = useState("")
  const [revokeEntitlement, setRevokeEntitlement] = useState(true)
  const [refundErr, setRefundErr] = useState("")

  const loadDetail = useCallback(async (id: string) => {
    setLoading(true)
    setError("")
    try {
      const data = await fetchAdminPayOrderDetail(id)
      setDetail(data)
    } catch (err) {
      setError(err instanceof Error ? err.message : "加载订单详情失败")
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => {
    if (orderId) {
      void loadDetail(orderId)
    } else {
      setDetail(null)
      setError("")
    }
  }, [orderId, loadDetail])

  const order = detail?.order ?? null
  const refundableCents = order ? Math.max(0, order.amount_cents - order.refunded_cents) : 0
  const canRetryGrant = Boolean(order && order.pay_status === "paid" && order.grant_status !== "done")
  const canClose = Boolean(order && order.pay_status === "unpaid")
  const canRefund = Boolean(
    order &&
      refundEnabled &&
      (order.pay_status === "paid" || order.pay_status === "partial_refunded") &&
      refundableCents > 0
  )

  const handleCopy = async (key: string, val: string, label: string) => {
    try {
      await copyText(val)
      setCopiedKey(key)
      toast({ text: `${label}已复制`, variant: "success" })
      window.setTimeout(() => setCopiedKey(k => (k === key ? "" : k)), 1600)
    } catch {
      toast({ text: "复制失败", variant: "error" })
    }
  }

  const handleResync = async () => {
    if (!order) return
    setBusyAction("resync")
    try {
      await resyncAdminPayOrder(order.order_id)
      toast({ text: "已向通道同步最新状态", variant: "success" })
      await loadDetail(order.order_id)
      onChanged()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "同步失败", variant: "error" })
    } finally {
      setBusyAction("")
    }
  }

  const handleRetryGrant = async () => {
    if (!order) return
    setBusyAction("retry")
    try {
      await retryGrantAdminPayOrder(order.order_id)
      toast({ text: "权益补发已完成", variant: "success" })
      await loadDetail(order.order_id)
      onChanged()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "重试发放失败", variant: "error" })
      await loadDetail(order.order_id)
    } finally {
      setBusyAction("")
    }
  }

  const handleCloseOrder = async () => {
    if (!order) return
    setBusyAction("close")
    try {
      await closeAdminPayOrder(order.order_id, "管理员手动关闭")
      toast({ text: "订单已关闭并释放预占库存", variant: "success" })
      await loadDetail(order.order_id)
      onChanged()
    } catch (err) {
      toast({ text: err instanceof Error ? err.message : "关闭失败", variant: "error" })
    } finally {
      setBusyAction("")
    }
  }

  const openRefundModal = () => {
    if (!order) return
    setRefundYuan(centsToYuan(refundableCents))
    setRefundReason("")
    setRevokeEntitlement(true)
    setRefundErr("")
    setRefundOpen(true)
  }

  const handleRefundSubmit = async (e: React.FormEvent) => {
    e.preventDefault()
    if (!order) return
    setRefundErr("")
    const cents = yuanStringToCents(refundYuan)
    if (cents === null || cents <= 0 || cents > refundableCents) {
      setRefundErr(`退款金额需在 ¥0.01 至可退余额 ${formatYuan(refundableCents)} 之间`)
      return
    }
    setBusyAction("refund")
    try {
      await refundAdminPayOrder(order.order_id, {
        amount_cents: cents,
        reason: refundReason.trim() || "管理员发起退款",
        revoke_entitlement: revokeEntitlement,
      })
      toast({ text: `已成功退款 ${formatYuan(cents)}`, variant: "success" })
      setRefundOpen(false)
      await loadDetail(order.order_id)
      onChanged()
    } catch (err) {
      setRefundErr(err instanceof Error ? err.message : "退款失败")
    } finally {
      setBusyAction("")
    }
  }

  return (
    <>
      <SlidePanel
        open={Boolean(orderId)}
        onClose={onClose}
        title={order ? `订单 ${order.order_id}` : "订单详情"}
        description={order ? `${order.product_name} · ${order.emby_user_name}` : undefined}
        width="max-w-2xl"
      >
        {loading && !detail ? (
          <div className="flex items-center justify-center py-16 text-sm text-muted-foreground gap-2">
            <Loader2 className="h-4 w-4 animate-spin" />
            正在加载订单详情…
          </div>
        ) : error ? (
          <div className="rounded-xl border border-destructive/30 bg-destructive/8 p-4 text-sm text-destructive">
            {error}
          </div>
        ) : order && detail ? (
          <div className="space-y-5">
            {/* Status & Action Toolbar */}
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-border bg-card p-4">
              <div className="flex flex-wrap items-center gap-2">
                <Badge variant={toneToBadgeVariant(PAY_STATUS_LABELS[order.pay_status].tone)}>
                  支付：{PAY_STATUS_LABELS[order.pay_status].label}
                </Badge>
                <Badge variant={toneToBadgeVariant(GRANT_STATUS_LABELS[order.grant_status].tone)}>
                  发放：{GRANT_STATUS_LABELS[order.grant_status].label}
                </Badge>
                {order.late_payment && <Badge variant="warning">逾期补付</Badge>}
              </div>

              <div className="flex flex-wrap items-center gap-2">
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  onClick={() => void handleResync()}
                  disabled={busyAction !== ""}
                >
                  <RefreshCw className={`h-3.5 w-3.5 ${busyAction === "resync" ? "animate-spin" : ""}`} />
                  同步状态
                </Button>
                {canRetryGrant && (
                  <Button
                    type="button"
                    size="xs"
                    onClick={() => void handleRetryGrant()}
                    disabled={busyAction !== ""}
                  >
                    <RotateCcw className="h-3.5 w-3.5" />
                    重试发放
                  </Button>
                )}
                {canClose && (
                  <Button
                    type="button"
                    variant="outline"
                    size="xs"
                    onClick={() => void handleCloseOrder()}
                    disabled={busyAction !== ""}
                  >
                    <XCircle className="h-3.5 w-3.5" />
                    手动关闭
                  </Button>
                )}
                {canRefund && (
                  <Button
                    type="button"
                    variant="destructive"
                    size="xs"
                    onClick={openRefundModal}
                    disabled={busyAction !== ""}
                  >
                    <Undo2 className="h-3.5 w-3.5" />
                    发起退款
                  </Button>
                )}
              </div>
            </div>

            {order.last_error && (
              <div className="flex items-start gap-2.5 rounded-xl border border-destructive/30 bg-destructive/8 p-3.5 text-xs text-destructive">
                <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
                <div>
                  <div className="font-semibold">最近一次异常</div>
                  <div className="mt-0.5 break-all">{order.last_error}</div>
                </div>
              </div>
            )}

            {/* Key Fields Grid */}
            <div className="rounded-2xl border border-border bg-card p-4">
              <h3 className="mb-3 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                基础与通道信息
              </h3>
              <dl className="grid gap-y-2.5 gap-x-4 sm:grid-cols-2 text-[12.5px]">
                <div>
                  <dt className="text-muted-foreground">订单号</dt>
                  <dd className="mt-0.5 flex items-center gap-1.5 font-mono text-foreground">
                    <span className="truncate">{order.order_id}</span>
                    <button
                      type="button"
                      onClick={() => void handleCopy("oid", order.order_id, "订单号")}
                      className="text-muted-foreground hover:text-foreground cursor-pointer"
                      aria-label="复制订单号"
                    >
                      {copiedKey === "oid" ? <Check className="h-3 w-3 text-success" /> : <Copy className="h-3 w-3" />}
                    </button>
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">通道单号（aoid）</dt>
                  <dd className="mt-0.5 font-mono text-foreground break-all">
                    {order.provider_order_id || "—"}
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">套餐 / 类型</dt>
                  <dd className="mt-0.5 text-foreground">
                    {order.product_name}（{PRODUCT_TYPE_META[order.product_type]?.shortLabel || order.product_type}）
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">{isEmbeddedInLux() ? "Lux 用户" : "Emby 用户"}</dt>
                  <dd className="mt-0.5 font-mono text-foreground">
                    {order.emby_user_name}
                    {order.emby_user_id ? ` (${order.emby_user_id})` : ""}
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">实付 / 已退</dt>
                  <dd className="mt-0.5 font-mono text-foreground">
                    {formatYuan(order.amount_cents)}
                    {order.refunded_cents > 0 && (
                      <span className="ml-1.5 text-destructive">（已退 {formatYuan(order.refunded_cents)}）</span>
                    )}
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">核验来源 / 下单 IP</dt>
                  <dd className="mt-0.5 font-mono text-foreground">
                    {order.verify_source || "—"} · {order.client_ip || "—"}
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">创建时间 / 过期时间</dt>
                  <dd className="mt-0.5 font-mono text-xs text-muted-foreground">
                    {formatDateTime(order.created_at)}
                    <br />
                    止 {formatDateTime(order.expires_at)}
                  </dd>
                </div>
                <div>
                  <dt className="text-muted-foreground">支付时间 / 发放时间</dt>
                  <dd className="mt-0.5 font-mono text-xs text-muted-foreground">
                    付 {formatDateTime(order.paid_at)}
                    <br />
                    发 {formatDateTime(order.granted_at)}（尝试 {order.grant_attempts} 次）
                  </dd>
                </div>
              </dl>
            </div>

            {/* Refund Records */}
            {detail.refunds && detail.refunds.length > 0 && (
              <div className="rounded-2xl border border-border bg-card p-4">
                <h3 className="mb-3 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                  退款记录（{detail.refunds.length}）
                </h3>
                <div className="space-y-2.5">
                  {detail.refunds.map(rf => (
                    <div
                      key={rf.id}
                      className="rounded-xl border border-border bg-background/60 p-3 text-xs space-y-1"
                    >
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-mono font-semibold text-foreground">
                          {formatYuan(rf.amount_cents)}
                        </span>
                        <Badge
                          variant={
                            rf.status === "success"
                              ? "success"
                              : rf.status === "failed"
                                ? "destructive"
                                : "warning"
                          }
                        >
                          {rf.status === "success" ? "退款成功" : rf.status === "failed" ? "退款失败" : "处理中"}
                        </Badge>
                      </div>
                      <div className="text-muted-foreground">
                        原因：{rf.reason || "—"} · 操作人：{rf.operator || "—"} · 回收权益：
                        {rf.revoke_entitlement ? "是" : "否"}
                      </div>
                      <div className="font-mono text-[11px] text-muted-foreground">
                        {rf.id} · {formatDateTime(rf.created_at)}
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            )}

            {/* Audit Event Timeline */}
            <div className="rounded-2xl border border-border bg-card p-4">
              <h3 className="mb-3 text-xs font-semibold uppercase tracking-wide text-muted-foreground">
                状态流转审计（{detail.events?.length || 0}）
              </h3>
              {detail.events && detail.events.length > 0 ? (
                <ol className="space-y-2.5 border-l border-border pl-4">
                  {detail.events.map(ev => (
                    <li key={ev.id} className="relative text-xs">
                      <span
                        className="absolute -left-[21px] top-1.5 h-2 w-2 rounded-full bg-primary"
                        aria-hidden="true"
                      />
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <span className="font-medium text-foreground">{ev.message || ev.event_type}</span>
                        <span className="font-mono text-[11px] text-muted-foreground">
                          {formatDateTime(ev.created_at)}
                        </span>
                      </div>
                      <div className="mt-0.5 text-[11px] text-muted-foreground font-mono">
                        {ev.event_type} · {ev.actor || "system"}
                      </div>
                    </li>
                  ))}
                </ol>
              ) : (
                <p className="text-xs text-muted-foreground">暂无事件记录</p>
              )}
            </div>
          </div>
        ) : null}
      </SlidePanel>

      {/* Refund Confirmation Modal */}
      <Dialog open={refundOpen} onOpenChange={setRefundOpen}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle>发起退款</DialogTitle>
            <DialogDescription>
              订单 {order?.order_id} 当前可退余额为 {formatYuan(refundableCents)}，将通过支付通道原路退回。
            </DialogDescription>
          </DialogHeader>

          <form onSubmit={handleRefundSubmit} className="space-y-4">
            <div className="space-y-1.5">
              <Label htmlFor="refund-yuan">退款金额（元）</Label>
              <Input
                id="refund-yuan"
                inputMode="decimal"
                value={refundYuan}
                onChange={e => setRefundYuan(e.target.value)}
                required
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="refund-reason">退款原因</Label>
              <Input
                id="refund-reason"
                value={refundReason}
                onChange={e => setRefundReason(e.target.value)}
                placeholder="例如 用户误拍 / 协商退款"
              />
            </div>

            <label className="flex items-start gap-2.5 rounded-xl border border-border bg-secondary/40 p-3 text-xs cursor-pointer">
              <input
                type="checkbox"
                checked={revokeEntitlement}
                onChange={e => setRevokeEntitlement(e.target.checked)}
                className="mt-0.5 accent-primary"
              />
              <span>
                <strong className="block text-foreground">同步回收该订单发放的权益（推荐）</strong>
                <span className="text-muted-foreground">
                  续费将回退对应天数，永久/白名单恢复原到期状态并移出用户组，新开账号将被禁用。
                </span>
              </span>
            </label>

            {refundErr && (
              <div
                role="alert"
                className="flex items-start gap-2 rounded-xl border border-destructive/30 bg-destructive/8 px-3 py-2 text-xs text-destructive"
              >
                <AlertCircle className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                <span>{refundErr}</span>
              </div>
            )}

            <DialogFooter>
              <Button
                type="button"
                variant="outline"
                onClick={() => setRefundOpen(false)}
                disabled={busyAction === "refund"}
              >
                取消
              </Button>
              <Button type="submit" variant="destructive" disabled={busyAction === "refund"}>
                {busyAction === "refund" && <Loader2 className="h-4 w-4 animate-spin" />}
                确认退款
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
    </>
  )
}
