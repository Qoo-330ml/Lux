import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { useToast } from "@/lib/toast"
import { usePolling } from "@/lib/usePolling"
import { apiFetch } from "@/lib/utils"
import {
  DEFAULT_LOG_SEARCH_DAYS,
  LOG_PAGE_SIZE,
  logFilterKey,
  normalizeLogLevel,
  resolveChannelCategoryQuery,
  sameLogEntries,
  type LogDensity,
  type LogDomainChannelId,
  type LogEntry,
  type LogResponse,
  type LogSortOrder,
} from "../logsView"

export const SORT_STORAGE_KEY = "hexgate.logs.sortOrder"
export const DENSITY_STORAGE_KEY = "hexgate.logs.density"

export type LevelScope = "" | "warn,error" | "success" | "info"

export function readStoredSort(): LogSortOrder {
  try {
    return localStorage.getItem(SORT_STORAGE_KEY) === "oldest" ? "oldest" : "newest"
  } catch {
    return "newest"
  }
}

export function readStoredDensity(): LogDensity {
  try {
    return localStorage.getItem(DENSITY_STORAGE_KEY) === "comfortable" ? "comfortable" : "compact"
  } catch {
    return "compact"
  }
}

export function entryRowKey(entry: LogEntry): string {
  return typeof entry.id === "number"
    ? `log-${entry.id}`
    : `${entry.time}-${entry.level}-${entry.category}-${entry.message}`
}

interface UseLogsStreamOptions {
  embedded?: boolean
  enabled?: boolean
  levelScope: LevelScope
  channelId: LogDomainChannelId
  subCategory: string
  search: string
  searchDays: string
  sortOrder: LogSortOrder
  onClearSelection: () => void
  onCleared?: () => void
}

export function useLogsStream({
  embedded = false,
  enabled = true,
  levelScope,
  channelId,
  subCategory,
  search,
  searchDays,
  sortOrder,
  onClearSelection,
  onCleared,
}: UseLogsStreamOptions) {
  const { toast } = useToast()

  const [entries, setEntries] = useState<LogEntry[]>([])
  const [pendingEntries, setPendingEntries] = useState<LogEntry[]>([])
  const [paused, setPaused] = useState(false)
  const [clearing, setClearing] = useState(false)
  const [exporting, setExporting] = useState(false)
  const [categories, setCategories] = useState<string[]>([])
  const [levelCounts, setLevelCounts] = useState<Record<string, number>>({})
  const [debug115Enabled, setDebug115Enabled] = useState(false)
  const [page, setPage] = useState(1)
  const [totalPages, setTotalPages] = useState(1)
  const [total, setTotal] = useState(0)

  const containerRef = useRef<HTMLDivElement>(null)
  const atLiveEdgeRef = useRef(true)
  const sortOrderRef = useRef<LogSortOrder>(sortOrder)
  const logsFetchInFlightRef = useRef(false)
  const pendingRefetchRef = useRef(false)
  const fetchLogsRef = useRef<() => Promise<void>>(() => Promise.resolve())
  const totalsSeqRef = useRef(0)
  const navSeqRef = useRef(0)
  const latestLogIdRef = useRef(0)
  const needsFullFetchRef = useRef(true)
  const requestSeqRef = useRef(0)
  const currentFilterKeyRef = useRef(logFilterKey("", "", "", 1, false, DEFAULT_LOG_SEARCH_DAYS))
  const entriesRef = useRef<LogEntry[]>([])
  const pendingRef = useRef<LogEntry[]>([])

  const categoryQuery = useMemo(
    () => resolveChannelCategoryQuery(channelId, subCategory, embedded),
    [channelId, subCategory, embedded],
  )

  useEffect(() => {
    entriesRef.current = entries
  }, [entries])

  useEffect(() => {
    pendingRef.current = pendingEntries
  }, [pendingEntries])

  useEffect(() => {
    sortOrderRef.current = sortOrder
    try {
      localStorage.setItem(SORT_STORAGE_KEY, sortOrder)
    } catch {
      // ignore
    }
  }, [sortOrder])

  const scrollToLiveEdge = useCallback((order: LogSortOrder = sortOrderRef.current) => {
    const el = containerRef.current
    if (!el) return
    if (order === "newest") {
      el.scrollTop = 0
    } else {
      el.scrollTop = el.scrollHeight
    }
    atLiveEdgeRef.current = true
  }, [])

  const fetchDebug115Status = useCallback(async () => {
    try {
      const res = await apiFetch("/api/debug/115")
      if (!res.ok) return
      const data = await res.json()
      setDebug115Enabled(Boolean(data.enabled))
    } catch {
      // ignore
    }
  }, [])

  const setDebug115 = useCallback(
    async (next: boolean) => {
      try {
        const res = await apiFetch("/api/debug/115", {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ enabled: next }),
        })
        if (!res.ok) {
          const data = await res.json().catch(() => ({}))
          throw new Error(data.error || `HTTP ${res.status}`)
        }
        setDebug115Enabled(next)
        toast({ text: next ? "已开启 115 接口详细调试" : "已关闭 115 接口详细调试", variant: "info" })
      } catch {
        toast({ text: "切换 115 调试状态失败", variant: "error" })
      }
    },
    [toast],
  )

  const fetchCategories = useCallback(async (signal?: AbortSignal) => {
    try {
      const res = await apiFetch("/api/logs/categories", { signal })
      if (!res.ok) return
      const data = await res.json()
      setCategories(data.categories || [])
    } catch {
      // ignore
    }
  }, [])

  const buildLogParams = useCallback(
    (includeTotal: boolean, limitOverride?: number) => {
      const params = new URLSearchParams()
      if (levelScope) params.set("level", levelScope)
      if (categoryQuery) params.set("category", categoryQuery)
      if (search) {
        params.set("search", search)
        params.set("days", searchDays)
      }
      params.set("limit", String(limitOverride ?? LOG_PAGE_SIZE))
      if (!includeTotal) params.set("include_total", "false")
      return params
    },
    [levelScope, categoryQuery, search, searchDays],
  )

  const fetchLogTotals = useCallback(async (signal?: AbortSignal) => {
    const seq = ++totalsSeqRef.current
    // 仅需总数与各级别计数：limit=1 避免每 15s 传输并丢弃 50 条完整日志行
    const params = buildLogParams(true, 1)
    try {
      const res = await apiFetch(`/api/logs?${params}`, { signal })
      const data: LogResponse = await res.json()
      if (seq !== totalsSeqRef.current) return
      const nextTotal = data.total || 0
      setTotal(nextTotal)
      setTotalPages(Math.max(1, Math.ceil(nextTotal / LOG_PAGE_SIZE)))
      if (data.level_counts) {
        setLevelCounts(data.level_counts)
      }
    } catch {
      // ignore
    }
  }, [buildLogParams])

  const loadLogs = useCallback(async (params: URLSearchParams, signal?: AbortSignal): Promise<LogResponse> => {
    const res = await apiFetch(`/api/logs?${params}`, { signal })
    return (await res.json()) as LogResponse
  }, [])

  const isCurrentLogRequest = useCallback((requestKey: string, seq: number) => {
    return seq === requestSeqRef.current && requestKey === currentFilterKeyRef.current
  }, [])

  const applyFullEntries = useCallback((nextEntries: LogEntry[]) => {
    setPendingEntries([])
    setEntries(prev => (sameLogEntries(prev, nextEntries) ? prev : nextEntries))
  }, [])

  const applyIncrementalEntries = useCallback((nextEntries: LogEntry[]) => {
    const knownIds = new Set<number>()
    for (const e of entriesRef.current) {
      if (typeof e.id === "number") knownIds.add(e.id)
    }
    for (const e of pendingRef.current) {
      if (typeof e.id === "number") knownIds.add(e.id)
    }
    const fresh = nextEntries.filter(e => typeof e.id !== "number" || !knownIds.has(e.id))
    if (fresh.length === 0) return

    setTotal(prev => prev + fresh.length)
    setLevelCounts(prev => {
      const next = { ...prev }
      for (const item of fresh) {
        const lvl = normalizeLogLevel(item.level)
        next[lvl] = (next[lvl] || 0) + 1
      }
      return next
    })

    if (atLiveEdgeRef.current) {
      setEntries(prev => [...fresh, ...prev].slice(0, LOG_PAGE_SIZE))
      if (sortOrderRef.current === "oldest") {
        requestAnimationFrame(() => {
          if (containerRef.current && atLiveEdgeRef.current) {
            containerRef.current.scrollTop = containerRef.current.scrollHeight
          }
        })
      }
    } else {
      setPendingEntries(prev => [...fresh, ...prev].slice(0, LOG_PAGE_SIZE))
    }
  }, [])

  const flushPendingEntries = useCallback(() => {
    if (pendingRef.current.length > 0) {
      const incoming = pendingRef.current
      setPendingEntries([])
      setEntries(prev => [...incoming, ...prev].slice(0, LOG_PAGE_SIZE))
    }
    requestAnimationFrame(() => scrollToLiveEdge(sortOrderRef.current))
  }, [scrollToLiveEdge])

  const fetchLogs = useCallback(async (signal?: AbortSignal) => {
    if (paused) return
    if (page > 1) return
    if (typeof document !== "undefined" && document.hidden) return
    if (logsFetchInFlightRef.current) {
      pendingRefetchRef.current = true
      return
    }
    logsFetchInFlightRef.current = true
    pendingRefetchRef.current = false

    const requestKey = logFilterKey(levelScope, categoryQuery, search, page, paused, searchDays)
    const seq = ++requestSeqRef.current

    try {
      const incremental = !needsFullFetchRef.current && latestLogIdRef.current > 0 && !search
      // 首次/切换筛选的全量拉取直接捎带 total 与 level_counts，避免 t=0 双发请求
      const params = buildLogParams(!incremental)
      if (incremental) params.set("after_id", String(latestLogIdRef.current))

      let data = await loadLogs(params, signal)
      if (!isCurrentLogRequest(requestKey, seq)) return

      if (incremental && data.truncated) {
        needsFullFetchRef.current = true
        latestLogIdRef.current = 0
        const fullParams = buildLogParams(true)
        data = await loadLogs(fullParams, signal)
        if (!isCurrentLogRequest(requestKey, seq)) return
        if (typeof data.latest_id === "number" && data.latest_id > 0) {
          latestLogIdRef.current = data.latest_id
        }
        needsFullFetchRef.current = false
        applyFullEntries(data.entries || [])
        if (typeof data.total === "number") {
          setTotal(data.total)
          setTotalPages(data.total_pages || Math.max(1, Math.ceil(data.total / LOG_PAGE_SIZE)))
        }
        if (data.level_counts) setLevelCounts(data.level_counts)
        setPage(1)
        return
      }

      if (typeof data.latest_id === "number" && data.latest_id > 0) {
        latestLogIdRef.current = data.latest_id
      }
      needsFullFetchRef.current = false

      const nextEntries = data.entries || []
      if (incremental) {
        applyIncrementalEntries(nextEntries)
        return
      }

      applyFullEntries(nextEntries)
      if (typeof data.total === "number") {
        setTotal(data.total)
        setTotalPages(data.total_pages || Math.max(1, Math.ceil(data.total / LOG_PAGE_SIZE)))
      }
      if (data.level_counts) setLevelCounts(data.level_counts)
      setPage(1)
    } catch {
      // ignore transient polling errors
    } finally {
      logsFetchInFlightRef.current = false
      if (pendingRefetchRef.current) {
        pendingRefetchRef.current = false
        setTimeout(() => {
          void fetchLogsRef.current()
        }, 0)
      }
    }
  }, [
    buildLogParams,
    paused,
    page,
    levelScope,
    categoryQuery,
    search,
    searchDays,
    loadLogs,
    isCurrentLogRequest,
    applyFullEntries,
    applyIncrementalEntries,
  ])

  useEffect(() => {
    fetchLogsRef.current = fetchLogs
  }, [fetchLogs])

  const navigateToPage = useCallback(
    async (newPage: number) => {
      if (newPage < 1) return
      const seq = ++navSeqRef.current
      setPage(newPage)
      onClearSelection()
      setPendingEntries([])

      if (newPage === 1) {
        setPaused(false)
        requestAnimationFrame(() => scrollToLiveEdge(sortOrderRef.current))
        return
      }

      setPaused(true)
      const params = buildLogParams(true)
      params.set("page", String(newPage))

      try {
        const res = await apiFetch(`/api/logs?${params}`)
        const data: LogResponse = await res.json()
        if (seq !== navSeqRef.current) return
        const nextEntries = data.entries || []
        setEntries(prev => (sameLogEntries(prev, nextEntries) ? prev : nextEntries))
        setTotal(data.total || 0)
        setTotalPages(data.total_pages || 1)
        if (data.level_counts) {
          setLevelCounts(data.level_counts)
        }
        if (containerRef.current) {
          containerRef.current.scrollTop = 0
        }
      } catch {
        // ignore
      }
    },
    [buildLogParams, onClearSelection, scrollToLiveEdge],
  )

  const streamRestartKey = `${levelScope}|${categoryQuery}|${search}|${searchDays}`
  const livePollingEnabled = enabled && !paused && page === 1

  useEffect(() => {
    needsFullFetchRef.current = true
    latestLogIdRef.current = 0
    currentFilterKeyRef.current = logFilterKey(levelScope, categoryQuery, search, page, paused, searchDays)
    requestSeqRef.current++
  }, [levelScope, categoryQuery, search, page, paused, searchDays])

  // 实时日志流轮询：统一经 usePolling 管理可见性暂停、不重叠与 AbortSignal
  usePolling(signal => fetchLogs(signal), 2000, {
    enabled: livePollingEnabled,
    immediate: true,
    restartKey: streamRestartKey,
  })

  // 页面从后台切回前台时强制做一次全量对齐，避免长时间隐藏期间遗漏
  useEffect(() => {
    const handleVisibilityChange = () => {
      if (document.hidden) return
      needsFullFetchRef.current = true
      latestLogIdRef.current = 0
    }
    document.addEventListener("visibilitychange", handleVisibilityChange)
    return () => document.removeEventListener("visibilitychange", handleVisibilityChange)
  }, [])

  // 总数校准：首屏已由 fetchLogs 捎带，后续仅在实时流活跃且页面可见时每 15s 以 limit=1 轻拉
  usePolling(signal => fetchLogTotals(signal), 15_000, {
    enabled: livePollingEnabled,
    immediate: false,
    restartKey: streamRestartKey,
  })

  useEffect(() => {
    navSeqRef.current += 1
    setPage(1)
    setPaused(false)
  }, [levelScope, categoryQuery, search, searchDays])

  // 分类列表刷新：隐藏标签页或暂停时自动停轮询
  usePolling(signal => fetchCategories(signal), 30_000, {
    enabled: enabled && !paused,
    immediate: true,
  })

  useEffect(() => {
    if (!enabled) return
    const start = setTimeout(fetchDebug115Status, 0)
    return () => clearTimeout(start)
  }, [enabled, fetchDebug115Status])

  const handleScroll = useCallback(() => {
    const el = containerRef.current
    if (!el) return
    if (sortOrder === "newest") {
      const atTop = el.scrollTop < 24
      atLiveEdgeRef.current = atTop
      if (atTop && pendingRef.current.length > 0) {
        flushPendingEntries()
      }
    } else {
      const atBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 40
      atLiveEdgeRef.current = atBottom
      if (atBottom && pendingRef.current.length > 0) {
        flushPendingEntries()
      }
    }
  }, [sortOrder, flushPendingEntries])

  const handleClearConfirm = useCallback(async () => {
    setClearing(true)
    try {
      const res = await apiFetch("/api/logs/clear", { method: "POST" })
      if (!res.ok) {
        const data = await res.json().catch(() => ({}))
        throw new Error(data.error || `HTTP ${res.status}`)
      }
      setEntries([])
      setPendingEntries([])
      setTotal(0)
      setTotalPages(1)
      setPage(1)
      setLevelCounts({})
      onClearSelection()
      onCleared?.()
      needsFullFetchRef.current = true
      latestLogIdRef.current = 0
      toast({ text: "活动日志已清空", variant: "success" })
    } catch {
      toast({ text: "清空日志失败", variant: "error" })
    } finally {
      setClearing(false)
    }
  }, [onClearSelection, onCleared, toast])

  const handleExport = useCallback(async (format: "text" | "json" = "text") => {
    setExporting(true)
    try {
      const params = new URLSearchParams()
      if (levelScope) params.set("level", levelScope)
      if (categoryQuery) params.set("category", categoryQuery)
      if (search) {
        params.set("search", search)
        params.set("days", searchDays)
      }
      params.set("format", format)
      const res = await apiFetch(`/api/logs/export?${params}`)
      if (!res.ok) throw new Error("export failed")
      const blob = await res.blob()
      const url = URL.createObjectURL(blob)
      const a = document.createElement("a")
      const stamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19)
      a.href = url
      a.download = `lux-logs-${stamp}.${format === "json" ? "json" : "log"}`
      document.body.appendChild(a)
      a.click()
      a.remove()
      URL.revokeObjectURL(url)
      toast({ text: format === "json" ? "JSON 日志快照已导出" : "叙事日志已导出", variant: "success" })
    } catch {
      toast({ text: "导出日志失败", variant: "error" })
    } finally {
      setExporting(false)
    }
  }, [levelScope, categoryQuery, search, searchDays, toast])

  return {
    entries,
    pendingEntries,
    paused,
    setPaused,
    clearing,
    exporting,
    categories,
    levelCounts,
    debug115Enabled,
    setDebug115,
    page,
    totalPages,
    total,
    containerRef,
    scrollToLiveEdge,
    flushPendingEntries,
    navigateToPage,
    handleScroll,
    handleClearConfirm,
    handleExport,
  }
}
