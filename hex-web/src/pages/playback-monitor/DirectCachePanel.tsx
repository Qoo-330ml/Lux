import { memo, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react"
import { Clock, Flame, HardDrive, RefreshCw, Search, Server, Trash2, Zap } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { apiFetch, isEmbeddedInLux } from "@/lib/utils"
import { useToast } from "@/lib/toast"
import { useServerEvent } from "@/lib/sse"
import { getErrorMessage } from "@/lib/config"

// 单例共享 1s 时钟：仅由 TTL 徽章与即将过期计数等叶子组件订阅，
// 避免每秒触发整个 DirectCachePanel 树与列表项全量重渲染，且页面隐藏时自动暂停。
let sharedNowMs = Date.now()
const clockListeners = new Set<() => void>()
let clockTimer: number | undefined
let clockVisBound = false

function notifyClock() {
  sharedNowMs = Date.now()
  clockListeners.forEach(fn => fn())
}

function startSharedClock() {
  if (clockTimer !== undefined || (typeof document !== "undefined" && document.hidden)) return
  clockTimer = window.setInterval(notifyClock, 1000)
}

function stopSharedClock() {
  if (clockTimer !== undefined) {
    window.clearInterval(clockTimer)
    clockTimer = undefined
  }
}

function handleClockVisibility() {
  if (typeof document === "undefined") return
  if (document.hidden) {
    stopSharedClock()
  } else if (clockListeners.size > 0) {
    notifyClock()
    startSharedClock()
  }
}

function subscribeSharedClock(listener: () => void) {
  clockListeners.add(listener)
  if (typeof window !== "undefined") {
    if (!clockVisBound && typeof document !== "undefined") {
      document.addEventListener("visibilitychange", handleClockVisibility)
      clockVisBound = true
    }
    startSharedClock()
  }
  return () => {
    clockListeners.delete(listener)
    if (clockListeners.size === 0) {
      stopSharedClock()
      if (clockVisBound && typeof document !== "undefined") {
        document.removeEventListener("visibilitychange", handleClockVisibility)
        clockVisBound = false
      }
    }
  }
}

function useSharedClockMs(): number {
  return useSyncExternalStore(subscribeSharedClock, () => sharedNowMs, () => sharedNowMs)
}

interface DirectCacheItem {
  key: string
  display_name?: string
  file_name: string
  source: string
  pick_code?: string
  user_agent?: string
  driver_name: string
  driver_type: string
  account_name: string
  cdn_host?: string
  created_at: string
  expires_at: string
  ttl_remaining_sec: number
  endpoint?: string
}

interface DirectCacheResponse {
  available: boolean
  reachable_endpoints: number
  total_endpoints: number
  count: number
  items: DirectCacheItem[]
  cache_ttl: number
  playback_preheat: boolean
  detail_preheat_enabled: boolean
  detail_preheat_delay_ms: number
}

function formatTTL(sec: number): string {
  if (sec <= 0) return "已过期"
  const h = Math.floor(sec / 3600)
  const m = Math.floor((sec % 3600) / 60)
  const s = sec % 60
  if (h > 0) return `${h}h ${m}m`
  if (m > 0) return `${m}m ${s}s`
  return `${s}s`
}

function formatClock(iso?: string): string {
  if (!iso) return "-"
  const d = new Date(iso)
  if (Number.isNaN(d.getTime())) return "-"
  return d.toLocaleTimeString("zh-CN", { hour12: false })
}

function computeRemainingSec(expMs: number, fallbackSec: number, nowMs: number): number {
  return Number.isNaN(expMs) ? fallbackSec : Math.max(0, Math.floor((expMs - nowMs) / 1000))
}

const DirectCacheTTLBadge = memo(function DirectCacheTTLBadge({
  expMs,
  fallbackSec,
}: {
  expMs: number
  fallbackSec: number
}) {
  const nowMs = useSharedClockMs()
  const remaining = computeRemainingSec(expMs, fallbackSec, nowMs)
  const expiringSoon = remaining <= 60
  return (
    <Badge variant={expiringSoon ? "warning" : "success"} className="tabular-nums text-[11px]">
      TTL {formatTTL(remaining)}
    </Badge>
  )
})

const ExpiringSoonHint = memo(function ExpiringSoonHint({
  items,
}: {
  items: Array<{ expMs: number; fallbackSec: number }>
}) {
  const nowMs = useSharedClockMs()
  if (items.length === 0) return null
  let count = 0
  for (const it of items) {
    const rem = computeRemainingSec(it.expMs, it.fallbackSec, nowMs)
    if (rem > 0 && rem <= 60) count += 1
  }
  if (count === 0) return null
  return <span className="text-[11px] text-warning">{count} 即将过期</span>
})

const DirectCacheRow = memo(function DirectCacheRow({
  item,
  expMs,
  deleting,
  deferred,
  onDelete,
}: {
  item: DirectCacheItem
  expMs: number
  deleting: boolean
  deferred: boolean
  onDelete: (key: string) => void
}) {
  const primaryTitle = item.display_name || item.file_name || item.source || item.key
  const secondaryFileName =
    item.display_name && item.file_name && item.display_name !== item.file_name
      ? item.file_name
      : ""
  return (
    <div
      className={`flex flex-col gap-2.5 px-4 py-3 transition-colors hover:bg-[var(--color-surface-hover)] sm:flex-row sm:items-center sm:justify-between${deferred ? " hg-cv-row" : ""}`}
    >
      <div className="min-w-0 flex-1 space-y-1">
        <div className="flex flex-wrap items-center gap-1.5">
          <span className="max-w-full break-all line-clamp-2 sm:truncate text-[13.5px] font-medium text-foreground">
            {primaryTitle}
          </span>
          <DirectCacheTTLBadge expMs={expMs} fallbackSec={item.ttl_remaining_sec} />
          {item.account_name && (
            <Badge variant="default" className="text-[11px]">
              {item.account_name}
            </Badge>
          )}
          {item.driver_type && (
            <Badge variant="outline" className="text-[11px]">
              {item.driver_type}
            </Badge>
          )}
        </div>
        {secondaryFileName && (
          <div className="max-w-full truncate text-[12px] text-muted-foreground" title={secondaryFileName}>
            {secondaryFileName}
          </div>
        )}
        <div className="flex flex-wrap items-center gap-x-3.5 gap-y-0.5 font-mono text-[11px] text-muted-foreground">
          {item.pick_code ? (
            <span className="max-w-full truncate">pickcode: {item.pick_code}</span>
          ) : (
            <span className="max-w-full sm:max-w-md truncate">{item.source}</span>
          )}
          {item.cdn_host && <span className="max-w-full truncate">CDN: {item.cdn_host}</span>}
          {item.user_agent && <span className="max-w-full sm:max-w-[200px] truncate">UA: {item.user_agent}</span>}
          <span>生成 {formatClock(item.created_at)}</span>
        </div>
      </div>
      <div className="flex shrink-0 items-center justify-end">
        <Button
          variant="ghost"
          size="xs"
          className="text-muted-foreground hover:text-destructive"
          onClick={() => onDelete(item.key)}
          disabled={deleting}
        >
          <Trash2 className="h-3.5 w-3.5" />
          失效
        </Button>
      </div>
    </div>
  )
})

export default function DirectCachePanel() {
  const { toast } = useToast()
  const [data, setData] = useState<DirectCacheResponse | null>(null)
  const [loading, setLoading] = useState(true)
  const [refreshing, setRefreshing] = useState(false)
  const [query, setQuery] = useState("")
  const [deletingKey, setDeletingKey] = useState<string | null>(null)
  const [clearingAll, setClearingAll] = useState(false)
  const fetchAbortRef = useRef<AbortController | null>(null)

  const loadCache = useCallback(async (silent = false) => {
    fetchAbortRef.current?.abort()
    const controller = new AbortController()
    fetchAbortRef.current = controller
    if (!silent) setRefreshing(true)
    try {
      const res = await apiFetch("/api/playback/direct-cache", { signal: controller.signal })
      const body = await res.json().catch(() => null)
      if (controller.signal.aborted) return
      if (!res.ok || !body) {
        throw new Error(body?.error || "获取活跃直链缓存失败")
      }
      setData(body as DirectCacheResponse)
      notifyClock()
    } catch (err) {
      if (controller.signal.aborted) return
      if (!silent) {
        toast({ text: getErrorMessage(err, "获取活跃直链缓存失败"), variant: "error" })
      }
    } finally {
      if (!controller.signal.aborted) {
        setLoading(false)
        setRefreshing(false)
      }
    }
  }, [toast])

  useEffect(() => {
    void loadCache(true)
    return () => { fetchAbortRef.current?.abort() }
  }, [loadCache])

  useServerEvent(["playback"], () => {
    void loadCache(true)
  })

  const parsedItems = useMemo(() => {
    const list = data?.items ?? []
    return list.map(item => ({
      item,
      expMs: Date.parse(item.expires_at),
    }))
  }, [data])

  const filteredItems = useMemo(() => {
    const q = query.trim().toLowerCase()
    if (!q) return parsedItems
    return parsedItems.filter(({ item }) =>
      (item.display_name || "").toLowerCase().includes(q) ||
      (item.file_name || "").toLowerCase().includes(q) ||
      (item.pick_code || "").toLowerCase().includes(q) ||
      (item.source || "").toLowerCase().includes(q) ||
      (item.account_name || "").toLowerCase().includes(q) ||
      (item.driver_name || "").toLowerCase().includes(q) ||
      (item.cdn_host || "").toLowerCase().includes(q) ||
      (item.user_agent || "").toLowerCase().includes(q),
    )
  }, [parsedItems, query])

  const expiringCheckList = useMemo(
    () => filteredItems.map(({ item, expMs }) => ({ expMs, fallbackSec: item.ttl_remaining_sec })),
    [filteredItems],
  )

  const handleDeleteOne = useCallback(async (key: string) => {
    setDeletingKey(key)
    try {
      const res = await apiFetch(`/api/playback/direct-cache?key=${encodeURIComponent(key)}`, {
        method: "DELETE",
      })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body?.error || "删除直链缓存失败")
      toast({ text: "已失效该条直链缓存", variant: "success" })
      await loadCache(true)
    } catch (err) {
      toast({ text: getErrorMessage(err, "删除直链缓存失败"), variant: "error" })
    } finally {
      setDeletingKey(null)
    }
  }, [loadCache, toast])

  const handleClearAll = async () => {
    setClearingAll(true)
    try {
      const res = await apiFetch("/api/playback/direct-cache", { method: "DELETE" })
      const body = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(body?.error || "清空直链缓存失败")
      toast({ text: `已清空全部活跃直链缓存（移除 ${body?.removed ?? 0} 条）`, variant: "success" })
      await loadCache(true)
    } catch (err) {
      toast({ text: getErrorMessage(err, "清空直链缓存失败"), variant: "error" })
    } finally {
      setClearingAll(false)
    }
  }

  return (
    <div className="space-y-4">
      {/* Apple Inset Grouped 4 列状态总览 */}
      <div className="hg-inset-group grid grid-cols-2 divide-y divide-border/70 lg:grid-cols-4 lg:divide-x lg:divide-y-0">
        <div className="px-4 py-3.5">
          <div className="flex items-center gap-1.5 text-[11.5px] font-medium text-muted-foreground">
            <Zap className="h-3.5 w-3.5 text-primary" />
            <span>活跃缓存</span>
          </div>
          <div className="mt-1 flex items-baseline gap-2">
            <span className="text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
              {data?.count ?? 0}
            </span>
            <ExpiringSoonHint items={expiringCheckList} />
          </div>
        </div>
        <div className="px-4 py-3.5">
          <div className="flex items-center gap-1.5 text-[11.5px] font-medium text-muted-foreground">
            <Server className="h-3.5 w-3.5 text-primary" />
            <span>302 网关</span>
          </div>
          <div className="mt-1 flex items-center gap-2">
            <span className="text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
              {data?.reachable_endpoints ?? 0}/{data?.total_endpoints ?? 1}
            </span>
            <span className={`h-2 w-2 rounded-full ${data?.available ? "bg-success" : "bg-muted-foreground/50"}`} />
          </div>
        </div>
        <div className="px-4 py-3.5">
          <div className="flex items-center gap-1.5 text-[11.5px] font-medium text-muted-foreground">
            <Flame className="h-3.5 w-3.5 text-primary" />
            <span>详情页预热</span>
          </div>
          <div className="mt-1 text-[16px] font-semibold text-foreground tabular-nums">
            {data?.detail_preheat_enabled ? `开启 (${data.detail_preheat_delay_ms}ms)` : "关闭"}
          </div>
        </div>
        <div className="px-4 py-3.5">
          <div className="flex items-center gap-1.5 text-[11.5px] font-medium text-muted-foreground">
            <Clock className="h-3.5 w-3.5 text-primary" />
            <span>默认 TTL</span>
          </div>
          <div className="mt-1 text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
            {data?.cache_ttl ?? 300}s
          </div>
        </div>
      </div>

      {/* 检索与操作栏 + 列表统一容器 */}
      <div className="hg-inset-group">
        <div className="flex flex-wrap items-center justify-between gap-2.5 border-b border-border/70 px-3.5 py-3 sm:px-4">
          <div className="relative min-w-[200px] flex-1 max-w-md">
            <Search className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              value={query}
              onChange={e => setQuery(e.target.value)}
              placeholder="搜索片名、PickCode、账号、CDN 或客户端..."
              className="h-9 pl-8 text-xs"
            />
          </div>
          <div className="flex items-center gap-2">
            <Button
              variant="outline"
              size="sm"
              onClick={() => loadCache(false)}
              disabled={refreshing}
            >
              <RefreshCw className={`h-3.5 w-3.5 ${refreshing ? "animate-spin" : ""}`} />
              刷新
            </Button>
            <Button
              variant="outline"
              size="sm"
              className="border-destructive/30 text-destructive hover:bg-destructive/10"
              onClick={handleClearAll}
              disabled={clearingAll || (data?.count ?? 0) === 0}
            >
              <Trash2 className="h-3.5 w-3.5" />
              清空全部
            </Button>
          </div>
        </div>

        {/* 活跃缓存列表 */}
        {loading ? (
          <div className="h-44 animate-pulse bg-muted/30" />
        ) : !data?.available ? (
          <EmptyState
            icon={<Server className="h-5 w-5" />}
            title="302 播放网关暂不可达"
            description={
              isEmbeddedInLux()
                ? "请确认 302 播放服务已启动并正常运行。"
                : "请确认 302 播放网关服务已启动（监听系统设置的主 302 播放端口，默认 2083）。"
            }
            className="border-0"
          />
        ) : filteredItems.length === 0 ? (
          <EmptyState
            icon={<HardDrive className="h-5 w-5" />}
            title={query.trim() ? "未找到匹配的直链缓存" : "当前暂无活跃 302 直链缓存"}
            description={query.trim() ? "尝试更换搜索关键字。" : "浏览影片详情页预热或起播 115 影片时，直链会实时显示于此。"}
            className="border-0"
          />
        ) : (
          <div className="divide-y divide-border/70">
            {filteredItems.map(({ item, expMs }, index) => (
              <DirectCacheRow
                key={item.key}
                item={item}
                expMs={expMs}
                deleting={deletingKey === item.key}
                deferred={index >= 14}
                onDelete={handleDeleteOne}
              />
            ))}
          </div>
        )}
      </div>
    </div>
  )
}
