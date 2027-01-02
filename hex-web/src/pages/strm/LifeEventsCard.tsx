import { useCallback, useEffect, useState } from "react"
import { Activity, RefreshCw, RotateCcw, ShieldCheck } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Switch } from "@/components/ui/switch"
import { apiFetch } from "@/lib/utils"
import { useToast } from "@/lib/toast"
import { useServerEvent } from "@/lib/sse"
import { type AutoSaveStatus } from "@/lib/autoSave"
import { type ConfigData, getErrorMessage } from "@/lib/config"

interface LifeEventAccountState {
  account_key: string
  binding_generation: number
  cursor: string
  init_mode: string
  last_poll_at?: string
  last_event_at?: string
  last_error?: string
  consecutive_failures: number
  events_processed_total: number
}

interface LifeEventsStatusResponse {
  enabled: boolean
  running: boolean
  not_running_reason?: string | null
  poll_interval_seconds: number
  error_backoff_seconds: number
  init_mode: string
  binding_generation_high_water: number
  accounts: LifeEventAccountState[]
  eligible_accounts?: Array<{ account_key: string; account_name: string }>
}

function formatTime(iso?: string): string {
  if (!iso) return "尚未检查"
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return "-"
  return d.toLocaleString("zh-CN", { hour12: false })
}

export default function LifeEventsCard({
  config,
  autoSaveStatus,
  onUpdateLifeEvents,
}: {
  config: ConfigData
  autoSaveStatus?: AutoSaveStatus
  onUpdateLifeEvents: (patch: Partial<ConfigData["strm"]["life_events"]>) => void
}) {
  const { toast } = useToast()
  const [status, setStatus] = useState<LifeEventsStatusResponse | null>(null)
  const [pollingNow, setPollingNow] = useState(false)
  const [resettingAccount, setResettingAccount] = useState<string | null>(null)
  const [draftMinutes, setDraftMinutes] = useState<string | null>(null)
  const [draftBackoffSeconds, setDraftBackoffSeconds] = useState<string | null>(null)

  const loadStatus = useCallback(async () => {
    try {
      const res = await apiFetch("/api/strm/life-events/status")
      if (!res.ok) return
      const body = await res.json().catch(() => null)
      if (body) setStatus(body as LifeEventsStatusResponse)
    } catch {
      // 忽略静默刷新失败
    }
  }, [])

  useEffect(() => {
    loadStatus()
  }, [loadStatus])

  useEffect(() => {
    if (autoSaveStatus === "saved") {
      loadStatus()
    }
  }, [autoSaveStatus, loadStatus])

  useServerEvent(["strm"], () => {
    loadStatus()
  })

  const handlePollNow = async () => {
    setPollingNow(true)
    try {
      const res = await apiFetch("/api/strm/life-events/poll", { method: "POST" })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body?.error || "115 变动检查失败")
      const accountsFailed = Number(body?.accounts_failed ?? 0)
      const accountsPolled = Number(body?.accounts_polled ?? 0)
      const orphanGuardTriggered = Boolean(body?.orphan_guard_triggered)
      if (accountsFailed > 0 && accountsFailed >= accountsPolled) {
        toast({ text: body?.message || body?.first_error || "115 变动检查失败", variant: "error" })
      } else if (accountsFailed > 0 || orphanGuardTriggered) {
        toast({ text: body?.message || "115 变动检查存在异常，请查看状态明细", variant: "info" })
      } else {
        toast({ text: body?.message || "已完成 115 变动检查", variant: "success" })
      }
      await loadStatus()
    } catch (err) {
      toast({ text: getErrorMessage(err, "115 变动检查失败"), variant: "error" })
    } finally {
      setPollingNow(false)
    }
  }

  const handleResetCursor = async (accountKey = "") => {
    setResettingAccount(accountKey || "__all__")
    try {
      const res = await apiFetch("/api/strm/life-events/reset", {
        method: "POST",
        body: JSON.stringify({ account_key: accountKey }),
      })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body?.error || "重置监听起点失败")
      toast({ text: body?.message || "已重置监听起点", variant: "success" })
      await loadStatus()
    } catch (err) {
      toast({ text: getErrorMessage(err, "重置监听起点失败"), variant: "error" })
    } finally {
      setResettingAccount(null)
    }
  }

  const lifeCfg = config.strm.life_events
  const pollIntervalMinutes = Math.max(1, Math.round((lifeCfg.poll_interval_seconds || 1800) / 60))
  const accounts = status?.accounts ?? []

  return (
    <div className="glass-surface space-y-4 rounded-2xl border border-border/65 p-4">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0 flex-1 space-y-1">
          <div className="flex flex-wrap items-center gap-2">
            <Activity className="h-4 w-4 shrink-0 text-primary" />
            <h2 className="text-[14.5px] font-semibold text-foreground">115 网盘变动监听</h2>
            <Badge variant={status?.running ? "success" : lifeCfg.enabled && status?.not_running_reason ? "warning" : "default"} className="text-[11px]">
              {status?.running ? "监听中" : lifeCfg.enabled ? (status?.not_running_reason ? "待就绪" : "已开启") : "未开启"}
            </Badge>
            <Badge
              variant="outline"
              className="gap-1 font-mono text-[11px]"
              title="账号防串号保护版本：更换 115 账号或修改 STRM 源目录时自动递增，并清理旧账号缓存以防串号"
            >
              <ShieldCheck className="h-3 w-3 text-emerald-500" />
              防串号 #{status?.binding_generation_high_water ?? 1}
            </Badge>
          </div>
          <p className="text-xs text-muted-foreground">
            定时检查 115 网盘的新增、移动、重命名和删除动态，有变动时仅增量更新对应 STRM，无需全盘扫描；更换 115 账号或修改源目录时自动清理旧缓存，防止串号。
          </p>
          {lifeCfg.enabled && status?.not_running_reason ? (
            <p className="text-xs text-warning">{status.not_running_reason}</p>
          ) : null}
        </div>
        <div className="flex shrink-0 items-center gap-2 pt-0.5">
          <Switch
            checked={lifeCfg.enabled}
            onCheckedChange={v => onUpdateLifeEvents({ enabled: v })}
          />
        </div>
      </div>

      <div className="grid grid-cols-1 gap-3 md:grid-cols-3">
        <div className="flex items-center justify-between gap-2 rounded-xl border border-border/60 bg-secondary/25 px-3 py-2">
          <div className="min-w-0 flex-1">
            <div className="text-xs font-medium text-foreground">检查间隔（分钟）</div>
            <div className="text-[11px] text-muted-foreground">默认 30 分钟，范围 1–1440 分钟</div>
          </div>
          <Input
            type="number"
            min={1}
            max={1440}
            className="h-9 w-24 shrink-0 px-2 py-1 text-right font-mono text-xs"
            value={draftMinutes ?? String(pollIntervalMinutes)}
            onChange={e => {
              const text = e.target.value
              setDraftMinutes(text)
              if (text.trim() === "") return
              const raw = Number(text)
              if (Number.isFinite(raw) && raw >= 1) {
                const clamped = Math.min(1440, Math.max(1, Math.round(raw)))
                onUpdateLifeEvents({ poll_interval_seconds: clamped * 60 })
              }
            }}
            onBlur={() => {
              if (draftMinutes !== null) {
                const raw = Number(draftMinutes)
                const clamped = Number.isFinite(raw) && raw > 0 ? Math.min(1440, Math.max(1, Math.round(raw))) : 30
                onUpdateLifeEvents({ poll_interval_seconds: clamped * 60 })
                setDraftMinutes(null)
              }
            }}
          />
        </div>

        <div className="flex items-center justify-between gap-2 rounded-xl border border-border/60 bg-secondary/25 px-3 py-2">
          <div className="min-w-0 flex-1">
            <div className="text-xs font-medium text-foreground">异常重试等待（秒）</div>
            <div className="text-[11px] text-muted-foreground">接口报错后延迟重试，默认 30 秒</div>
          </div>
          <Input
            type="number"
            min={10}
            max={3600}
            className="h-9 w-24 shrink-0 px-2 py-1 text-right font-mono text-xs"
            value={draftBackoffSeconds ?? String(lifeCfg.error_backoff_seconds)}
            onChange={e => {
              const text = e.target.value
              setDraftBackoffSeconds(text)
              if (text.trim() === "") return
              const raw = Number(text)
              if (Number.isFinite(raw) && raw >= 10) {
                const clamped = Math.min(3600, Math.max(10, Math.round(raw)))
                onUpdateLifeEvents({ error_backoff_seconds: clamped })
              }
            }}
            onBlur={() => {
              if (draftBackoffSeconds !== null) {
                const raw = Number(draftBackoffSeconds)
                const clamped = Number.isFinite(raw) && raw >= 10 ? Math.min(3600, Math.max(10, Math.round(raw))) : 30
                onUpdateLifeEvents({ error_backoff_seconds: clamped })
                setDraftBackoffSeconds(null)
              }
            }}
          />
        </div>

        <div className="flex flex-wrap items-center justify-end gap-2 rounded-xl border border-border/60 bg-secondary/25 px-3 py-2">
          <Button variant="outline" size="xs" onClick={handlePollNow} disabled={pollingNow}>
            <RefreshCw className={`h-3.5 w-3.5 ${pollingNow ? "animate-spin" : ""}`} />
            立即检查
          </Button>
          <Button
            variant="ghost"
            size="xs"
            title="跳过之前的历史变动，从当前时刻起重新记录监听起点"
            onClick={() => handleResetCursor("")}
            disabled={resettingAccount !== null || accounts.length === 0}
          >
            <RotateCcw className="h-3.5 w-3.5" />
            重置起点
          </Button>
        </div>
      </div>

      {accounts.length > 0 && (
        <div className="divide-y divide-border/50 overflow-hidden rounded-xl border border-border/60 bg-background/40">
          {accounts.map(acc => (
            <div key={acc.account_key} className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5 text-xs">
              <div className="min-w-0 flex-1 space-y-0.5">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-medium text-foreground break-all">{acc.account_key}</span>
                  <Badge variant="outline" className="font-mono text-[10.5px]" title="当前账号的防串号保护版本">
                    防串号 #{acc.binding_generation}
                  </Badge>
                  <Badge variant="default" className="max-w-full truncate font-mono text-[10.5px]">
                    同步位点 {acc.cursor || "待初始化"}
                  </Badge>
                  <span className="text-[11px] text-muted-foreground">
                    已同步 {acc.events_processed_total} 条变动
                  </span>
                </div>
                <div className="text-[11px] text-muted-foreground">
                  <span>上次检查：{formatTime(acc.last_poll_at)}</span>
                  {acc.last_error ? (
                    <div className="mt-0.5 break-all text-destructive">检查失败（连续 {acc.consecutive_failures} 次）：{acc.last_error}</div>
                  ) : null}
                </div>
              </div>
              <Button
                variant="ghost"
                size="xs"
                className="shrink-0"
                title="重置该账号的监听起点为当前最新位置"
                onClick={() => handleResetCursor(acc.account_key)}
                disabled={resettingAccount === acc.account_key}
              >
                <RotateCcw className="h-3 w-3" />
                重置起点
              </Button>
            </div>
          ))}
        </div>
      )}
    </div>
  )
}
