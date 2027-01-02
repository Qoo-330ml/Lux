import { useState } from "react"
import {
  AlertTriangle,
  CalendarCheck,
  CheckCircle2,
  Clock,
  ExternalLink,
  HeartPulse,
  RefreshCw,
  ShieldAlert,
  UserCheck,
} from "lucide-react"
import { apiFetch, safeHttpUrl } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import SourceIcon from "./SourceIcon"
import type { PTKeepaliveRunResult, PTKeepaliveSiteStatus, PTKeepaliveStatusPayload } from "./types"

function formatShortTime(iso?: string): string {
  if (!iso) return "—"
  const ts = Date.parse(iso)
  if (!Number.isFinite(ts)) return "—"
  const diffMin = Math.round((Date.now() - ts) / 60000)
  if (diffMin >= 0 && diffMin < 1) return "刚刚"
  if (diffMin >= 1 && diffMin < 60) return `${diffMin} 分钟前`
  if (diffMin >= 60 && diffMin < 24 * 60) return `${Math.round(diffMin / 60)} 小时前`
  const d = new Date(ts)
  return `${d.getMonth() + 1}/${d.getDate()} ${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`
}

function formatFutureTime(iso?: string): string {
  if (!iso) return "—"
  const ts = Date.parse(iso)
  if (!Number.isFinite(ts)) return "—"
  const diffMin = Math.round((ts - Date.now()) / 60000)
  if (diffMin <= 0) return "即将巡检"
  if (diffMin < 60) return `${diffMin} 分钟后`
  if (diffMin < 24 * 60) return `${Math.round(diffMin / 60)} 小时后`
  const d = new Date(ts)
  return `${d.getMonth() + 1}/${d.getDate()} ${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`
}

function keepaliveHealthBadge(health: string): {
  label: string
  variant: "success" | "warning" | "destructive" | "outline" | "blue"
} {
  switch (health) {
    case "ok":
      return { label: "状态正常", variant: "success" }
    case "cookie_expired":
      return { label: "Cookie 失效", variant: "destructive" }
    case "challenge":
      return { label: "需人机验证", variant: "destructive" }
    case "overdue":
      return { label: "临近封号", variant: "destructive" }
    case "manual_due":
      return { label: "建议登录", variant: "warning" }
    case "no_cookie":
      return { label: "缺少 Cookie", variant: "warning" }
    case "warning":
      return { label: "保活异常", variant: "warning" }
    case "unrecorded":
      return { label: "待打卡", variant: "blue" }
    default:
      return { label: "已停用", variant: "outline" }
  }
}

export function PTKeepaliveTab({
  status,
  loading,
  onRefresh,
}: {
  status: PTKeepaliveStatusPayload | null
  loading: boolean
  onRefresh: () => Promise<void>
}) {
  const { toast } = useToast()
  const [runningAll, setRunningAll] = useState(false)
  const [busyKey, setBusyKey] = useState("")

  const summary = status?.summary
  const items = status?.items || []

  const runAll = async () => {
    setRunningAll(true)
    try {
      const res = await apiFetch("/api/pt/keepalive/run-all", {
        method: "POST",
        body: JSON.stringify({ include_checkin: false }),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `全量保活巡检失败 (HTTP ${res.status})`)
      toast({ variant: "success", text: json.data?.message || "已完成 PT 站点保活巡检" })
      await onRefresh()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "全量保活巡检失败") })
    } finally {
      setRunningAll(false)
    }
  }

  const runSiteAction = async (item: PTKeepaliveSiteStatus, mode: "keepalive" | "checkin") => {
    const key = `${item.instance_id}:${mode}`
    setBusyKey(key)
    try {
      const res = await apiFetch(`/api/pt/keepalive/${encodeURIComponent(item.instance_id)}/run`, {
        method: "POST",
        body: JSON.stringify({ mode }),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `执行失败 (HTTP ${res.status})`)
      const data = json.data as PTKeepaliveRunResult
      toast({
        variant: data?.ok ? "success" : "error",
        text: data?.message || (mode === "checkin" ? "签到完成" : "保活完成"),
      })
      await onRefresh()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, mode === "checkin" ? "签到失败" : "保活失败") })
    } finally {
      setBusyKey("")
    }
  }

  const markManualLogin = async (item: PTKeepaliveSiteStatus) => {
    const key = `${item.instance_id}:manual`
    setBusyKey(key)
    try {
      const res = await apiFetch(`/api/pt/keepalive/${encodeURIComponent(item.instance_id)}/manual-login`, {
        method: "POST",
        body: JSON.stringify({}),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `记录手动登录失败 (HTTP ${res.status})`)
      toast({ variant: "success", text: json.data?.message || `已记录 ${item.instance_name} 手动登录时间` })
      await onRefresh()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "记录手动登录失败") })
    } finally {
      setBusyKey("")
    }
  }

  return (
    <div className="space-y-3.5 text-xs">
      {/* Top summary & action bar */}
      <div className="flex flex-wrap items-center justify-between gap-2.5 rounded-xl border border-border bg-muted/25 p-3">
        <div className="flex flex-wrap items-center gap-3">
          <span className="inline-flex items-center gap-1.5 text-muted-foreground">
            <CheckCircle2 className="h-3.5 w-3.5 text-emerald-500" />
            正常 <strong className="font-semibold text-foreground">{summary?.ok ?? 0}</strong>
          </span>
          <span className="inline-flex items-center gap-1.5 text-muted-foreground">
            <AlertTriangle className="h-3.5 w-3.5 text-amber-500" />
            需关注 <strong className="font-semibold text-foreground">{summary?.need_attention ?? 0}</strong>
          </span>
          <span className="inline-flex items-center gap-1.5 text-muted-foreground">
            <ShieldAlert className="h-3.5 w-3.5 text-rose-500" />
            异常拦截 <strong className="font-semibold text-foreground">{summary?.expired_or_challenge ?? 0}</strong>
          </span>
        </div>
        <div className="flex items-center gap-1.5">
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="h-7 px-2 text-xs"
            disabled={loading}
            onClick={() => void onRefresh()}
          >
            <RefreshCw className={`mr-1 h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            刷新
          </Button>
          <Button
            type="button"
            size="sm"
            className="h-7 px-2.5 text-xs"
            disabled={runningAll || items.length === 0}
            onClick={() => void runAll()}
          >
            <HeartPulse className="mr-1 h-3.5 w-3.5" />
            {runningAll ? "巡检中..." : "立即保活巡检"}
          </Button>
        </div>
      </div>

      {/* Compliance & safety note */}
      <div className="rounded-xl border border-blue-500/20 bg-blue-500/5 px-3 py-2.5 text-[11px] leading-relaxed text-muted-foreground">
        <span className="font-medium text-foreground">防封号保活策略：</span>
        Cookie 站点每数天在白天随机时段低频访问首页刷新活跃时间；M-Team 等 API-Key 站点严格不发脚本请求，仅做不活跃倒计时与手动登录提醒；遇验证码或 Cloudflare 防护立即中止并推送告警。单个站点的保活间隔与「每日自动签到（默认关闭）」可在各站点「编辑 → 高级设置」调整。
      </div>

      {loading && items.length === 0 ? (
        <div className="space-y-2.5">
          <div className="h-24 animate-pulse rounded-xl bg-muted/40" />
          <div className="h-24 animate-pulse rounded-xl bg-muted/40" />
        </div>
      ) : items.length === 0 ? (
        <div className="rounded-xl border border-dashed border-border py-10 text-center text-muted-foreground">
          暂未配置任何 PT 站点实例
        </div>
      ) : (
        <div className="space-y-2.5">
          {items.map(item => {
            const badge = keepaliveHealthBadge(item.health)
            const isManualOnly = item.keepalive_mode === "manual_only"
            const isKeepaliveBusy = busyKey === `${item.instance_id}:keepalive`
            const isCheckinBusy = busyKey === `${item.instance_id}:checkin`
            const isManualBusy = busyKey === `${item.instance_id}:manual`
            const safeBaseUrl = safeHttpUrl(item.base_url)

            return (
              <div
                key={item.instance_id}
                className="space-y-2.5 rounded-xl border border-border bg-card p-3.5 transition-colors"
              >
                <div className="flex flex-wrap items-start justify-between gap-2">
                  <div className="flex min-w-0 flex-1 items-start gap-2.5">
                    <SourceIcon
                      type="pt"
                      siteId={item.site_id}
                      baseUrl={item.base_url}
                      fallbackText={(item.site_id || item.instance_name).replace(/[^a-zA-Z0-9]/g, "").slice(0, 2).toUpperCase() || "PT"}
                      size="sm"
                      lowPriority
                    />
                    <div className="min-w-0 flex-1 space-y-1">
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="truncate text-[13px] font-semibold text-foreground">{item.instance_name}</span>
                        <Badge variant={badge.variant} className="px-1.5 py-0 text-[10px]">
                          {badge.label}
                        </Badge>
                        <Badge variant="outline" className="px-1.5 py-0 text-[10px]">
                          {isManualOnly ? "仅人工提醒" : `每 ${item.keepalive_interval_days} 天保活`}
                        </Badge>
                        {item.auto_checkin && (
                          <Badge variant="success" className="px-1.5 py-0 text-[10px]">
                            自动签到已开
                          </Badge>
                        )}
                      </div>
                      {item.health_reason && (
                        <p className="text-[11px] leading-relaxed text-muted-foreground">{item.health_reason}</p>
                      )}
                    </div>
                  </div>

                  {typeof item.days_until_inactivity === "number" ? (
                    <div
                      className={`shrink-0 rounded-lg border px-2 py-1 text-right text-[11px] ${
                        item.days_until_inactivity <= 7
                          ? "border-rose-500/30 bg-rose-500/10 text-rose-600 dark:text-rose-300"
                          : item.days_until_inactivity <= 15
                            ? "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300"
                            : "border-border bg-muted/30 text-muted-foreground"
                      }`}
                    >
                      <div className="font-semibold tabular-nums">
                        {item.days_until_inactivity > 0 ? `剩 ${item.days_until_inactivity} 天` : "已达红线"}
                      </div>
                      <div className="text-[10px] opacity-80">{item.inactivity_days} 天红线</div>
                    </div>
                  ) : (
                    <div className="shrink-0 rounded-lg border border-border bg-muted/30 px-2 py-1 text-right text-[11px] text-muted-foreground">
                      <div className="font-medium">未记录</div>
                      <div className="text-[10px] opacity-80">{item.inactivity_days} 天红线</div>
                    </div>
                  )}
                </div>

                {/* Status details */}
                <div className="grid gap-1.5 rounded-lg bg-muted/30 px-2.5 py-2 text-[11px] text-muted-foreground sm:grid-cols-2">
                  {!isManualOnly ? (
                    <>
                      <div className="flex items-center gap-1.5 truncate">
                        <HeartPulse className="h-3 w-3 shrink-0 opacity-75" />
                        <span className="truncate">
                          上次保活：{formatShortTime(item.last_keepalive_at)}
                        </span>
                      </div>
                      <div className="flex items-center gap-1.5 truncate">
                        <Clock className="h-3 w-3 shrink-0 opacity-75" />
                        <span className="truncate">
                          下次计划：{item.keepalive_enabled ? formatFutureTime(item.next_keepalive_at) : "已关闭"}
                        </span>
                      </div>
                    </>
                  ) : (
                    <div className="flex items-center gap-1.5 truncate sm:col-span-2">
                      <UserCheck className="h-3 w-3 shrink-0 opacity-75" />
                      <span className="truncate">
                        上次手动登录：{formatShortTime(item.last_manual_login_at)} · 每 {item.manual_login_remind_days} 天提醒一次
                      </span>
                    </div>
                  )}

                  {item.checkin_supported && (
                    <div className="flex items-center gap-1.5 truncate sm:col-span-2">
                      <CalendarCheck className="h-3 w-3 shrink-0 opacity-75" />
                      <span className="truncate">
                        签到：{item.last_checkin_at ? `${formatShortTime(item.last_checkin_at)}` : "暂无记录"}
                        {item.last_points_delta ? ` · +${item.last_points_delta} 魔力` : ""}
                        {item.checkin_streak ? ` · 连续 ${item.checkin_streak} 天` : ""}
                        {item.last_checkin_message && !item.last_points_delta ? ` · ${item.last_checkin_message}` : ""}
                      </span>
                    </div>
                  )}
                </div>

                {/* Risk note for manual_only or unsupported checkin */}
                {item.checkin_risk_note && (isManualOnly || !item.checkin_supported) && (
                  <p className="text-[11px] leading-relaxed text-muted-foreground/90">
                    提示：{item.checkin_risk_note}
                  </p>
                )}

                {/* Action buttons */}
                <div className="flex flex-wrap items-center justify-end gap-1.5 pt-0.5">
                  {safeBaseUrl && (
                    <a
                      href={safeBaseUrl}
                      target="_blank"
                      rel="noopener noreferrer"
                      className="inline-flex h-7 items-center gap-1 rounded-md border border-border bg-background px-2.5 text-[11px] font-medium text-foreground transition-colors hover:bg-muted"
                    >
                      <ExternalLink className="h-3 w-3" />
                      打开站点
                    </a>
                  )}
                  <Button
                    type="button"
                    size="sm"
                    variant={isManualOnly || item.health === "manual_due" || item.health === "overdue" || item.health === "unrecorded" ? "default" : "outline"}
                    className="h-7 px-2.5 text-[11px]"
                    disabled={Boolean(busyKey)}
                    onClick={() => void markManualLogin(item)}
                  >
                    <UserCheck className="mr-1 h-3 w-3" />
                    {isManualBusy ? "记录中..." : "已登录打卡"}
                  </Button>
                  {!isManualOnly && (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-7 px-2.5 text-[11px]"
                      disabled={Boolean(busyKey) || !item.enabled || !item.has_cookie}
                      onClick={() => void runSiteAction(item, "keepalive")}
                    >
                      <HeartPulse className="mr-1 h-3 w-3" />
                      {isKeepaliveBusy ? "保活中..." : "立即保活"}
                    </Button>
                  )}
                  {item.checkin_supported && (
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-7 px-2.5 text-[11px]"
                      disabled={Boolean(busyKey) || !item.enabled || !item.has_cookie}
                      onClick={() => void runSiteAction(item, "checkin")}
                    >
                      <CalendarCheck className="mr-1 h-3 w-3" />
                      {isCheckinBusy ? "签到中..." : "立即签到"}
                    </Button>
                  )}
                </div>
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}
