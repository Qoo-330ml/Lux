import { useCallback, useEffect, useRef, useState } from "react"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { RefreshCw, Trash2, Wifi, WifiOff } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { Badge } from "@/components/ui/badge"
import { useToast } from "@/lib/toast"
import {
  defaultConfig,
  type Account115,
  type HexPoolConfig,
  type HexPoolStatus,
  type HexPoolTab,
  type PoolResource,
  type TransferLog,
} from "./hexpool/hexPoolTypes"
import { HexPoolSearchTab } from "./hexpool/HexPoolSearchTab"
import { HexPoolLogsTab } from "./hexpool/HexPoolLogsTab"
import { HexPoolConfigTab } from "./hexpool/HexPoolConfigTab"

const HEXPOOL_TABS: { value: HexPoolTab; label: string }[] = [
  { value: "config", label: "接入与设置" },
  { value: "search", label: "资源搜索" },
  { value: "logs", label: "传输记录" },
]

type HexPoolPageProps = {
  defaultTab?: HexPoolTab
  onStatusChanged?: () => void
  onRemoveConnection?: () => void
  removingConnection?: boolean
}

export default function HexPoolPage({
  defaultTab = "config",
  onStatusChanged,
  onRemoveConnection,
  removingConnection = false,
}: HexPoolPageProps = {}) {
  const { toast } = useToast()
  const showToast = useCallback(
    (title: string, description?: string, variant: "info" | "success" | "error" = "info") => {
      toast({ text: description ? `${title}：${description}` : title, variant })
    },
    [toast]
  )

  const [tab, setTab] = useState<HexPoolTab>(defaultTab)
  useEffect(() => {
    setTab(defaultTab)
  }, [defaultTab])
  const [status, setStatus] = useState<HexPoolStatus | null>(null)
  const [cfg, setCfg] = useState<HexPoolConfig>(defaultConfig)
  const [accounts115, setAccounts115] = useState<Account115[]>([])
  const [saving, setSaving] = useState(false)
  const [joining, setJoining] = useState(false)

  // On-demand search tab (never auto-lists the full pool)
  const [searchInput, setSearchInput] = useState("")
  const [lastSearchedQuery, setLastSearchedQuery] = useState("")
  const [onlineOnly, setOnlineOnly] = useState(true)
  const [hasSearched, setHasSearched] = useState(false)
  const [poolItems, setPoolItems] = useState<PoolResource[]>([])
  const [poolTotal, setPoolTotal] = useState(0)
  const [poolLoading, setPoolLoading] = useState(false)
  const [receivingSha, setReceivingSha] = useState<string | null>(null)
  const searchSeqRef = useRef(0)

  const [syncing, setSyncing] = useState(false)

  // Logs tab
  const [logs, setLogs] = useState<TransferLog[]>([])
  const [logFilter, setLogFilter] = useState<"" | "assist" | "receive">("")
  const [logsLoading, setLogsLoading] = useState(false)

  const isJoined = Boolean(status?.ws_connected || status?.approval_status === "approved" || (cfg.node_id && cfg.node_token))
  const shareScopes = Array.isArray(status?.share_scopes) ? status.share_scopes : []
  const excludedScopes = Array.isArray(status?.excluded_scopes) ? status.excluded_scopes : []

  const loadStatus = useCallback(async (syncConfig = true) => {
    try {
      const res = await apiFetch("/api/hexpool/status?cached_only=1")
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "加载状态失败")
      setStatus(data.status)
      if (syncConfig) {
        const merged: HexPoolConfig = {
          ...defaultConfig,
          ...(data.config || {}),
          exclude_dirs: Array.isArray(data.config?.exclude_dirs) ? data.config.exclude_dirs : [],
          min_file_size_mb: Number(data.config?.min_file_size_mb) > 0 ? Number(data.config.min_file_size_mb) : 0,
          exclude_samples: Boolean(data.config?.exclude_samples),
          only_recognized_media: Boolean(data.config?.only_recognized_media),
          assist_enabled: true,
          auto_sync_interval_min: Number(data.config?.auto_sync_interval_min) > 0
            ? Number(data.config.auto_sync_interval_min)
            : Number(data.status?.auto_sync_interval_min) || 360,
        }
        setCfg(merged)
      }
    } catch (e) {
      showToast("加载 HexPool 状态失败", String(e), "error")
    }
  }, [showToast])

  const loadAccounts = useCallback(async () => {
    try {
      const res = await apiFetch("/api/files/roots")
      const data = await res.json()
      if (res.ok && Array.isArray(data.accounts_115)) {
        setAccounts115(data.accounts_115)
      }
    } catch {
      // ignore
    }
  }, [])

  const runSearch = useCallback(async (rawQuery?: string, nextOnlineOnly?: boolean) => {
    const keyword = (rawQuery ?? searchInput).trim()
    if (!keyword) {
      showToast("请输入搜索关键词", "支持片名、TMDB ID（如 tmdb:550）或 SHA1", "info")
      return
    }
    const useOnlineOnly = nextOnlineOnly ?? onlineOnly
    const seq = ++searchSeqRef.current
    setPoolLoading(true)
    setHasSearched(true)
    setLastSearchedQuery(keyword)
    try {
      const params = new URLSearchParams()
      const tmdbMatch = keyword.match(/^tmdb[:\s#]+(\d+)$/i)
      if (tmdbMatch) {
        params.set("tmdb_id", tmdbMatch[1])
      } else {
        params.set("q", keyword)
      }
      if (useOnlineOnly) params.set("online_only", "true")
      params.set("page_size", "40")
      const res = await apiFetch(`/api/hexpool/browse?${params.toString()}`)
      const data = await res.json()
      if (seq !== searchSeqRef.current) return
      if (!res.ok) throw new Error(data.error || "检索失败")
      setPoolItems(Array.isArray(data.items) ? data.items : [])
      setPoolTotal(Number(data.total || 0))
    } catch (e) {
      if (seq !== searchSeqRef.current) return
      showToast("搜索失败", String(e), "error")
    } finally {
      if (seq === searchSeqRef.current) setPoolLoading(false)
    }
  }, [onlineOnly, searchInput, showToast])

  const clearSearch = () => {
    searchSeqRef.current++
    setSearchInput("")
    setLastSearchedQuery("")
    setHasSearched(false)
    setPoolItems([])
    setPoolTotal(0)
    setPoolLoading(false)
  }

  const loadLogs = useCallback(async () => {
    setLogsLoading(true)
    try {
      const q = logFilter ? `?direction=${logFilter}&limit=100` : "?limit=100"
      const res = await apiFetch(`/api/hexpool/logs${q}`)
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "加载记录失败")
      setLogs(Array.isArray(data.items) ? data.items : [])
    } catch (e) {
      showToast("加载传输记录失败", String(e), "error")
    } finally {
      setLogsLoading(false)
    }
  }, [logFilter, showToast])

  useEffect(() => {
    void loadStatus()
    void loadAccounts()
  }, [loadStatus, loadAccounts])

  useEffect(() => {
    if (tab === "logs") void loadLogs()
  }, [tab, loadLogs])

  const handleSaveConfig = async (overrideCfg?: HexPoolConfig) => {
    setSaving(true)
    try {
      const base = overrideCfg ?? cfg
      const payload = {
        ...base,
        exclude_dirs: (base.exclude_dirs ?? []).map(v => v.trim()).filter(Boolean),
        min_file_size_mb: Math.max(0, Number(base.min_file_size_mb) || 0),
        assist_enabled: true,
      }
      const res = await apiFetch("/api/hexpool/config", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "保存失败")
      setStatus(prev => ({
        ...data.status,
        pool_total_resources: data.status?.pool_total_resources ?? prev?.pool_total_resources,
        pool_online_resources: data.status?.pool_online_resources ?? prev?.pool_online_resources,
      }))
      showToast("设置已保存", undefined, "success")
      onStatusChanged?.()
    } catch (e) {
      showToast("保存设置失败", String(e), "error")
    } finally {
      setSaving(false)
    }
  }

  const handleApplyJoin = async (note: string) => {
    setJoining(true)
    try {
      const res = await apiFetch("/api/hexpool/apply", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          pool_url: cfg.pool_url,
          node_name: cfg.node_name,
          note,
          callback_url: cfg.callback_url,
          callback_secret: cfg.callback_secret,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "提交申请失败")
      showToast("接入申请已提交", data.message || "等待管理员审批", "success")
      await loadStatus()
      onStatusChanged?.()
    } catch (e) {
      showToast("提交申请失败", String(e), "error")
    } finally {
      setJoining(false)
    }
  }

  const handleCheckApproval = async () => {
    setJoining(true)
    try {
      const res = await apiFetch("/api/hexpool/apply/status", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "查询审批失败")
      showToast(
        data.activated ? "审批通过并已自动上线" : `当前状态：${data.status}`,
        data.message,
        data.activated ? "success" : "info"
      )
      await loadStatus()
      onStatusChanged?.()
      return Boolean(data.activated)
    } catch (e) {
      showToast("查询审批失败", String(e), "error")
      return false
    } finally {
      setJoining(false)
    }
  }

  const handleInviteRegister = async (inviteCode: string) => {
    setJoining(true)
    try {
      const res = await apiFetch("/api/hexpool/register", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          pool_url: cfg.pool_url,
          invite_code: inviteCode,
          node_name: cfg.node_name,
          callback_url: cfg.callback_url,
          callback_secret: cfg.callback_secret,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "注册失败")
      showToast("已加入 HexPool 网关", undefined, "success")
      await loadStatus()
      onStatusChanged?.()
      return true
    } catch (e) {
      showToast("加入网关失败", String(e), "error")
      return false
    } finally {
      setJoining(false)
    }
  }

  const handleSyncPublish = async () => {
    setSyncing(true)
    try {
      const res = await apiFetch("/api/hexpool/publish/sync", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "同步失败")
      const pruned = Number(data.summary?.pruned ?? 0)
      showToast(
        "共享同步完成",
        `扫描 ${data.summary?.scanned ?? 0}，上报 ${data.summary?.upserted ?? 0}${pruned > 0 ? `，下架 ${pruned}` : ""}`,
        "success"
      )
      await loadStatus(false)
      onStatusChanged?.()
    } catch (e) {
      showToast("同步失败", String(e), "error")
    } finally {
      setSyncing(false)
    }
  }

  const handleReceiveOne = async (item: PoolResource) => {
    setReceivingSha(item.sha1)
    try {
      const res = await apiFetch("/api/hexpool/receive", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          sha1: item.sha1,
          file_name: item.file_name,
          file_size: item.file_size,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "秒传提交失败")
      showToast("已提交秒传", `${item.file_name}，可在「传输记录」查看结果`, "success")
    } catch (e) {
      showToast("秒传失败", String(e), "error")
    } finally {
      setReceivingSha(null)
    }
  }

  const statusBadgeText = status?.ws_connected
    ? "已连接"
    : status?.approval_status === "pending"
      ? "待审批"
      : status?.enabled
        ? "未连接"
        : "未启用"

  return (
    <div className="space-y-4">
      {/* Compact Status & Refresh Strip */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2.5">
          <Badge variant={status?.ws_connected ? "success" : "default"} className="gap-1">
            {status?.ws_connected ? <Wifi className="h-3 w-3" /> : <WifiOff className="h-3 w-3" />}
            {statusBadgeText}
          </Badge>
          <span className="text-xs text-muted-foreground">
            圈内 115 互助秒传，支持在订阅聚合搜索中按需使用，或在公开渠道未命中时自动兜底
          </span>
        </div>
        <Button variant="outline" size="xs" onClick={() => void loadStatus(true)}>
          <RefreshCw className="h-3.5 w-3.5" />
          刷新状态
        </Button>
      </div>

      {/* Compact Overview Cards */}
      <div className="grid grid-cols-2 gap-2.5 sm:gap-3.5">
        <Card>
          <CardContent className="p-3.5 sm:p-5">
            <div className="text-[11.5px] sm:text-xs font-medium text-muted-foreground">HexPool 总资源数</div>
            <div className="mt-1 sm:mt-1.5 text-xl sm:text-2xl font-bold tracking-[-0.03em] tabular-nums">
              {typeof status?.pool_total_resources === "number"
                ? status.pool_total_resources.toLocaleString("zh-CN")
                : "-"}
            </div>
            <div className="mt-1 text-[11px] sm:text-xs text-muted-foreground">
              {status?.enabled ? (
                <>
                  {typeof status?.pool_online_resources === "number"
                    ? `在线可秒传 ${status.pool_online_resources.toLocaleString("zh-CN")} · `
                    : ""}
                  本机已共享 {(status?.published_count ?? 0).toLocaleString("zh-CN")}
                </>
              ) : (
                "接入并启用网关后显示"
              )}
            </div>
          </CardContent>
        </Card>
        <Card>
          <CardContent className="p-3.5 sm:p-5">
            <div className="text-[11.5px] sm:text-xs font-medium text-muted-foreground">今日协助 / 日配额</div>
            <div className="mt-1 sm:mt-1.5 text-xl sm:text-2xl font-bold tracking-[-0.03em] tabular-nums">
              {status?.today_assists ?? 0} / {status?.assist_quota?.daily_limit ?? cfg.assist_max_per_day}
            </div>
            <div className="mt-1 text-[11px] sm:text-xs text-muted-foreground">
              小时剩余 {status?.assist_quota?.hourly_remaining ?? cfg.assist_max_per_hour} · {status?.assist_enabled ? "协助已开启" : "未启用 HexPool"}
            </div>
          </CardContent>
        </Card>
      </div>

      {status?.ws_last_error && (
        <div className="rounded-xl border border-destructive/30 bg-destructive/8 px-4 py-3 text-[13px] text-destructive">
          网关连接异常：{status.ws_last_error}
        </div>
      )}

      {/* Tab Bar */}
      <SegmentedControl<HexPoolTab>
        value={tab}
        onChange={setTab}
        options={HEXPOOL_TABS}
        className="w-fit max-w-full overflow-x-auto"
      />

      {tab === "search" && (
        <HexPoolSearchTab
          enabled={Boolean(status?.enabled)}
          searchInput={searchInput}
          lastSearchedQuery={lastSearchedQuery}
          onlineOnly={onlineOnly}
          hasSearched={hasSearched}
          poolItems={poolItems}
          poolTotal={poolTotal}
          poolLoading={poolLoading}
          receivingSha={receivingSha}
          onSearchInputChange={setSearchInput}
          onOnlineOnlyChange={checked => {
            setOnlineOnly(checked)
            if (hasSearched && lastSearchedQuery) {
              void runSearch(lastSearchedQuery, checked)
            }
          }}
          onRunSearch={() => void runSearch()}
          onClearSearch={clearSearch}
          onGoConfig={() => setTab("config")}
          onReceiveOne={item => void handleReceiveOne(item)}
        />
      )}

      {tab === "logs" && (
        <HexPoolLogsTab
          logs={logs}
          logFilter={logFilter}
          logsLoading={logsLoading}
          onLogFilterChange={setLogFilter}
          onRefresh={() => void loadLogs()}
        />
      )}

      {tab === "config" && (
        <>
          <HexPoolConfigTab
            cfg={cfg}
            setCfg={setCfg}
            status={status}
            accounts115={accounts115}
            shareScopes={shareScopes}
            excludedScopes={excludedScopes}
            isJoined={isJoined}
            saving={saving}
            joining={joining}
            syncing={syncing}
            onSyncPublish={() => void handleSyncPublish()}
            onSaveConfig={() => void handleSaveConfig()}
            onApplyJoin={handleApplyJoin}
            onCheckApproval={handleCheckApproval}
            onInviteRegister={handleInviteRegister}
          />
          {onRemoveConnection && (isJoined || Boolean(status?.enabled || status?.approval_status || cfg.pool_url.trim())) && (
            <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-destructive/25 bg-destructive/5 px-4 py-3 text-xs">
              <div className="min-w-0">
                <div className="font-medium text-foreground">从资源源列表移除 HexPool</div>
                <div className="mt-0.5 text-[11px] text-muted-foreground">
                  将断开网关连接、清空本机节点凭据，并从全局资源源顺位中移除（随时可重新添加）。
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={removingConnection}
                onClick={onRemoveConnection}
                className="h-8 shrink-0 border-destructive/30 text-destructive hover:bg-destructive/10 hover:text-destructive"
              >
                <Trash2 className="mr-1.5 h-3.5 w-3.5" />
                {removingConnection ? "移除中..." : "从列表移除协作源"}
              </Button>
            </div>
          )}
        </>
      )}
    </div>
  )
}
