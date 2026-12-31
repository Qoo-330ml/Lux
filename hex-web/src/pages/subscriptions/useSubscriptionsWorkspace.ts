import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { usePolling } from "@/lib/usePolling"
import { useServerEvent, type ServerChangeEvent } from "@/lib/sse"
import { useSubscriptionDetail } from "./useSubscriptionDetail"
import type {
  HealthReport,
  PrepareSourceOption,
  PrepareSubscriptionResult,
  RuleSetView,
  SmartMemoryView,
  SmartPolicy,
  StorageOption,
  SubscriptionSummary,
} from "./types"

export type WorkspaceTab = "subs" | "schedule" | "candidates" | "strategy" | "sources" | "hexpool"
export type TriageFilter = "all" | "active" | "waiting" | "attention" | "completed" | "requests"
export type SortMode = "updated" | "missing" | "progress"
export type SubsViewMode = "poster" | "card"

export const SUBS_VIEW_STORAGE_KEY = "hexgate.subs.viewMode"

export function parseSubsViewMode(raw: unknown): SubsViewMode | null {
  if (raw === "card" || raw === "poster") return raw
  return null
}

export type TriageStats = {
  allCount: number
  active: number
  completed: number
  waitingSubs: number
  attentionSubs: number
  fulfilled: number
  total: number
  rate: number
  waitingTotal: number
  missingUnits: number
  earliestEta: string
  pendingRequests: number
}

type SubscriptionsWorkspaceCache = {
  loaded: boolean
  health: HealthReport | null
  subscriptions: SubscriptionSummary[]
  storages: StorageOption[]
  defaultStorageId: string
  availableSources: PrepareSourceOption[]
  globalSourceOrder: string[]
  rules: RuleSetView[]
  schedulerEnabled: boolean
  pendingRequests: number
}

const workspaceCache: SubscriptionsWorkspaceCache = {
  loaded: false,
  health: null,
  subscriptions: [],
  storages: [],
  defaultStorageId: "",
  availableSources: [],
  globalSourceOrder: [],
  rules: [],
  schedulerEnabled: true,
  pendingRequests: 0,
}

export function useSubscriptionsWorkspace(
  activeTab: WorkspaceTab,
  notify: (variant: "success" | "error", text: string) => void,
  onSubscriptionCreated?: () => void,
) {
  const [scheduleRefreshSignal, setScheduleRefreshSignal] = useState(0)
  const [health, setHealth] = useState<HealthReport | null>(() => workspaceCache.health)
  const [subscriptions, setSubscriptions] = useState<SubscriptionSummary[]>(() => workspaceCache.subscriptions)
  const [statusFilter, setStatusFilter] = useState<TriageFilter>("all")
  const [localQuery, setLocalQuery] = useState("")
  const [sortMode, setSortMode] = useState<SortMode>("updated")
  const [loading, setLoading] = useState(() => !workspaceCache.loaded)
  const [storages, setStorages] = useState<StorageOption[]>(() => workspaceCache.storages)
  const [defaultStorageId, setDefaultStorageId] = useState(() => workspaceCache.defaultStorageId)
  const [availableSources, setAvailableSources] = useState<PrepareSourceOption[]>(() => workspaceCache.availableSources)
  const [globalSourceOrder, setGlobalSourceOrder] = useState<string[]>(() => workspaceCache.globalSourceOrder)
  const [rules, setRules] = useState<RuleSetView[]>(() => workspaceCache.rules)
  const [memory, setMemory] = useState<SmartMemoryView | null>(null)
  const [schedulerEnabled, setSchedulerEnabled] = useState(() => workspaceCache.schedulerEnabled)
  const [schedulerSaving, setSchedulerSaving] = useState(false)
  const [pendingRequests, setPendingRequests] = useState(() => workspaceCache.pendingRequests)
  const [requestsRefreshSignal, setRequestsRefreshSignal] = useState(0)

  // Batch & card-level quick actions
  const [batchMode, setBatchMode] = useState(false)
  const [selectedIds, setSelectedIds] = useState<Set<number>>(new Set())
  const [batchWorking, setBatchWorking] = useState(false)
  const [searchingIds, setSearchingIds] = useState<Set<number>>(() => new Set())
  const pendingBgSearchesRef = useRef<Map<number, { title: string; startedAt: number }>>(new Map())

  const registerBgSearch = useCallback((subId: number, title: string) => {
    if (!subId) return
    pendingBgSearchesRef.current.set(subId, { title, startedAt: Date.now() })
    setSearchingIds(prev => {
      if (prev.has(subId)) return prev
      const next = new Set(prev)
      next.add(subId)
      return next
    })
  }, [])

  const syncSearchingIdsFromServer = useCallback((rawIds: unknown, requestedAt: number) => {
    if (!Array.isArray(rawIds)) return
    const next = new Set<number>()
    for (const raw of rawIds) {
      const id = Number(raw)
      if (Number.isFinite(id) && id > 0) next.add(id)
    }
    const finishedFallback: Array<{ id: number; title: string }> = []
    for (const [id, meta] of pendingBgSearchesRef.current.entries()) {
      if (next.has(id)) continue
      if (meta.startedAt > requestedAt) {
        // Ignore stale GET responses that started before this background search was queued.
        next.add(id)
      } else {
        pendingBgSearchesRef.current.delete(id)
        finishedFallback.push({ id, title: meta.title })
      }
    }
    setSearchingIds(next)
    for (const item of finishedFallback) {
      notify("success", `《${item.title}》后台搜源已完成`)
    }
  }, [notify])

  // Prepare / Create modal
  const [prepareOpen, setPrepareOpen] = useState(false)
  const [preparing, setPreparing] = useState(false)
  const [prepareData, setPrepareData] = useState<PrepareSubscriptionResult | null>(null)
  const [createSubmitting, setCreateSubmitting] = useState(false)
  const [discoverClearSignal, setDiscoverClearSignal] = useState(0)

  // Safe delete confirmation
  const [deleteTarget, setDeleteTarget] = useState<{ id: number; title: string } | null>(null)
  const [deleting, setDeleting] = useState(false)

  const loadBase = useCallback(async (silent = false) => {
    const showSpinner = !silent && !workspaceCache.loaded
    if (showSpinner) setLoading(true)
    const requestedAt = Date.now()
    try {
      const subPromise = apiFetch("/api/subscriptions?status=all")
        .then(async subRes => {
          if (!subRes.ok) return
          const d = await subRes.json()
          const nextSubs = Array.isArray(d.subscriptions) ? d.subscriptions : []
          workspaceCache.subscriptions = nextSubs
          workspaceCache.loaded = true
          setSubscriptions(nextSubs)
          syncSearchingIdsFromServer(d.searching_ids, requestedAt)
          setScheduleRefreshSignal(n => n + 1)
        })
        .finally(() => {
          if (showSpinner) setLoading(false)
        })

      const secondaryPromises = Promise.allSettled([
        apiFetch("/api/subscriptions/health").then(async healthRes => {
          if (!healthRes.ok) return
          const h = await healthRes.json()
          workspaceCache.health = h
          setHealth(h)
        }),
        apiFetch("/api/media-requests?status=pending&limit=1").then(async reqRes => {
          if (!reqRes.ok) return
          const d = await reqRes.json().catch(() => ({}))
          const count = typeof d?.total === "number" ? d.total : 0
          workspaceCache.pendingRequests = count
          setPendingRequests(count)
        }),
        apiFetch("/api/subscription-rules").then(async ruleRes => {
          if (!ruleRes.ok) return
          const d = await ruleRes.json()
          const nextRules = Array.isArray(d.rules) ? d.rules : []
          workspaceCache.rules = nextRules
          setRules(nextRules)
        }),
        apiFetch("/api/subscriptions/settings").then(async settingsRes => {
          if (!settingsRes.ok) return
          const d = await settingsRes.json()
          if (typeof d?.data?.scheduler_enabled === "boolean") {
            workspaceCache.schedulerEnabled = d.data.scheduler_enabled
            setSchedulerEnabled(d.data.scheduler_enabled)
          }
          const resolvedDef = String(d?.data?.resolved_default_storage_id || d?.data?.default_storage_id || "").trim()
          workspaceCache.defaultStorageId = resolvedDef
          setDefaultStorageId(resolvedDef)
          if (Array.isArray(d?.data?.available_sources)) {
            const nextSources = d.data.available_sources as PrepareSourceOption[]
            workspaceCache.availableSources = nextSources
            setAvailableSources(nextSources)
          }
          const nextOrder = Array.isArray(d?.data?.source_order)
            ? d.data.source_order.map((x: unknown) => String(x || "").trim()).filter(Boolean)
            : []
          workspaceCache.globalSourceOrder = nextOrder
          setGlobalSourceOrder(nextOrder)
        }),
        apiFetch("/api/storages").then(async storageRes => {
          if (!storageRes.ok) return
          const d = await storageRes.json()
          const raw = Array.isArray(d.storages) ? d.storages : Array.isArray(d.data) ? d.data : []
          const nextStorages = raw
            .map((s: Record<string, unknown>) => ({
              id: String(s.id || s.name || ""),
              name: String(s.name || s.id || ""),
              type: String(s.type || "storage"),
              enabled: Boolean(s.enabled ?? true),
              base_url: typeof s.base_url === "string" ? s.base_url : undefined,
              root_path: typeof s.root_path === "string" ? s.root_path : undefined,
              username: typeof s.username === "string" ? s.username : undefined,
              uid: typeof s.uid === "string" ? s.uid : undefined,
              cookie_count: typeof s.cookie_count === "number" ? s.cookie_count : undefined,
              account_label: typeof s.account_label === "string" ? s.account_label : undefined,
              is_default: Boolean(s.is_default),
              aliases: Array.isArray(s.aliases)
                ? s.aliases.map(item => String(item || "").trim()).filter(Boolean)
                : undefined,
            }))
            .filter((s: StorageOption) => s.id && s.enabled)
          workspaceCache.storages = nextStorages
          setStorages(nextStorages)
        }),
      ])

      await Promise.all([subPromise, secondaryPromises])
    } catch (err: unknown) {
      if (!silent) notify("error", getErrorMessage(err))
    } finally {
      if (showSpinner) setLoading(false)
    }
  }, [notify, syncSearchingIdsFromServer])

  // 轻量轮询/SSE 刷新：仅拉取动态变化的订阅列表与体检摘要，避免每 30s 重复拉取规则/存储/静态设置
  const loadSubscriptionsOnly = useCallback(async (silent = true, signal?: AbortSignal) => {
    const requestedAt = Date.now()
    try {
      const [subRes, healthRes] = await Promise.all([
        apiFetch("/api/subscriptions?status=all", { signal }),
        apiFetch("/api/subscriptions/health", { signal }),
      ])
      if (signal?.aborted) return
      if (subRes.ok) {
        const d = await subRes.json()
        if (!signal?.aborted) {
          const nextSubs = Array.isArray(d.subscriptions) ? d.subscriptions : []
          workspaceCache.subscriptions = nextSubs
          workspaceCache.loaded = true
          setSubscriptions(nextSubs)
          syncSearchingIdsFromServer(d.searching_ids, requestedAt)
          if (activeTab === "schedule") {
            setScheduleRefreshSignal(n => n + 1)
          }
        }
      }
      if (healthRes.ok) {
        const h = await healthRes.json()
        if (!signal?.aborted) {
          workspaceCache.health = h
          setHealth(h)
        }
      }
    } catch (err: unknown) {
      if (err instanceof DOMException && err.name === "AbortError") return
      if (!silent) notify("error", getErrorMessage(err))
    }
  }, [activeTab, notify, syncSearchingIdsFromServer])

  const refreshBaseSilent = useCallback(() => loadSubscriptionsOnly(true), [loadSubscriptionsOnly])
  const detailState = useSubscriptionDetail(notify, refreshBaseSilent, registerBgSearch)

  useEffect(() => {
    void loadBase(workspaceCache.loaded)
  }, [loadBase])

  // Fallback silent poll every 30s (paused while the 3s active-search poll is running to avoid duplicate requests)
  usePolling(
    async signal => {
      await loadSubscriptionsOnly(true, signal)
    },
    30_000,
    { enabled: activeTab === "subs" && searchingIds.size === 0, immediate: false },
  )
  usePolling(
    async signal => {
      await loadSubscriptionsOnly(true, signal)
      if (!signal?.aborted) {
        await detailState.refreshOpenDetailSilent()
      }
    },
    3_000,
    { enabled: searchingIds.size > 0, immediate: false },
  )
  useServerEvent(
    ["subscriptions", "downloads"],
    (ev: ServerChangeEvent) => {
      const detail = ev.detail
      const action = typeof detail?.action === "string" ? detail.action : ""
      const eventSubId = typeof detail?.subscription_id === "number" ? detail.subscription_id : 0
      if (action === "search_started" && eventSubId > 0) {
        setSearchingIds(prev => {
          if (prev.has(eventSubId)) return prev
          const next = new Set(prev)
          next.add(eventSubId)
          return next
        })
      } else if (action === "search_finished" && eventSubId > 0) {
        setSearchingIds(prev => {
          if (!prev.has(eventSubId)) return prev
          const next = new Set(prev)
          next.delete(eventSubId)
          return next
        })
        const tracked = pendingBgSearchesRef.current.get(eventSubId)
        if (tracked) {
          pendingBgSearchesRef.current.delete(eventSubId)
          const title = (typeof detail?.title === "string" && detail.title.trim()) || tracked.title
          const errMsg = typeof detail?.error === "string" ? detail.error.trim() : ""
          if (errMsg) {
            notify("error", `《${title}》后台搜源失败：${errMsg}`)
          } else {
            const queried = Number(detail?.queried_sources || 0)
            const matched = Number(detail?.matched_items || 0)
            const dispatched = Number(detail?.dispatched_units || 0)
            notify(
              "success",
              `《${title}》后台搜源完成：检索 ${queried} 个源，命中 ${matched} 条，投递 ${dispatched} 单元`,
            )
          }
        }
      }
      void loadSubscriptionsOnly(true)
      void detailState.refreshOpenDetailSilent()
    },
    true,
  )

  useServerEvent(
    ["media_requests"],
    () => {
      void apiFetch("/api/media-requests?status=pending&limit=1")
        .then(async res => {
          if (!res.ok) return
          const d = await res.json().catch(() => ({}))
          const count = typeof d?.total === "number" ? d.total : 0
          workspaceCache.pendingRequests = count
          setPendingRequests(count)
        })
        .catch(() => undefined)
      setRequestsRefreshSignal(n => n + 1)
    },
    true,
  )

  useEffect(() => {
    const onLinkSubmitted = () => {
      void loadSubscriptionsOnly(true)
    }
    window.addEventListener("hexgate:link-submitted", onLinkSubmitted)
    return () => window.removeEventListener("hexgate:link-submitted", onLinkSubmitted)
  }, [loadSubscriptionsOnly])

  const openPrepare = async (kind: "movie" | "tv", tmdbID: number) => {
    setPrepareOpen(true)
    setPreparing(true)
    setPrepareData(null)
    try {
      const res = await apiFetch("/api/subscriptions/prepare", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ kind, tmdb_id: tmdbID }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "预检失败")
      setPrepareData(data as PrepareSubscriptionResult)
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
      setPrepareOpen(false)
    } finally {
      setPreparing(false)
    }
  }

  const submitCreateSubscription = async (formPayload: {
    selection_mode: "smart" | "rule"
    rule_set_id?: number
    smart_policy?: SmartPolicy
    seasons?: number[]
    follow_future: boolean
    target_storage_id: string
    source_ids: string[]
    upgrade_enabled: boolean
    searchImmediately: boolean
  }) => {
    if (!prepareData) return
    setCreateSubmitting(true)
    try {
      const res = await apiFetch("/api/subscriptions", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          kind: prepareData.kind,
          tmdb_id: prepareData.tmdb_id,
          selection_mode: formPayload.selection_mode,
          rule_set_id: formPayload.rule_set_id,
          smart_policy: formPayload.smart_policy,
          seasons: formPayload.seasons,
          follow_future: formPayload.follow_future,
          target_storage_id: formPayload.target_storage_id,
          source_ids: formPayload.source_ids,
          upgrade_enabled: formPayload.upgrade_enabled,
          search_immediately: formPayload.searchImmediately,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "创建订阅失败")

      const subId: number | undefined = data.subscription?.id
      const bgSearchRunning = Boolean(formPayload.searchImmediately && subId && data.search_running !== false)
      if (bgSearchRunning && subId) {
        registerBgSearch(subId, prepareData.title)
        notify(
          "success",
          data.reused
            ? `已复用现有订阅《${prepareData.title}》，后台正在搜源`
            : `已创建订阅《${prepareData.title}》，后台正在搜源`,
        )
      } else {
        notify("success", data.reused ? `已复用现有订阅《${prepareData.title}》` : `已创建订阅《${prepareData.title}》`)
      }

      setPrepareOpen(false)
      setDiscoverClearSignal(n => n + 1)
      onSubscriptionCreated?.()
      void loadBase(true)
      if (subId) {
        void detailState.openDetail(subId, { initialSearching: bgSearchRunning })
      }
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setCreateSubmitting(false)
    }
  }

  const togglePause = async (sub: SubscriptionSummary) => {
    const action = sub.status === "paused" ? "resume" : "pause"
    try {
      const res = await apiFetch(`/api/subscriptions/${sub.id}/${action}`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "操作失败")
      notify("success", action === "pause" ? `已暂停《${sub.title}》` : `已恢复《${sub.title}》`)
      await loadBase(true)
      detailState.reloadIfOpen(sub.id)
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    }
  }

  const confirmDeleteSub = async () => {
    if (!deleteTarget) return
    setDeleting(true)
    try {
      const res = await apiFetch(`/api/subscriptions/${deleteTarget.id}`, { method: "DELETE" })
      if (!res.ok) {
        const data = await res.json().catch(() => ({}))
        throw new Error(data.error || "删除失败")
      }
      notify("success", `已删除订阅《${deleteTarget.title}》`)
      detailState.clearIfMatches(deleteTarget.id)
      setDeleteTarget(null)
      await loadBase(true)
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setDeleting(false)
    }
  }

  const handleCardSearchNow = async (sub: SubscriptionSummary) => {
    registerBgSearch(sub.id, sub.title)
    try {
      const res = await apiFetch(`/api/subscriptions/${sub.id}/search-now?async=1`, { method: "POST" })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "立即搜源失败")
      notify(
        "success",
        data.already_running
          ? `《${sub.title}》正在后台搜源中，完成后将自动更新`
          : `已开始后台搜源《${sub.title}》，完成后将自动更新`,
      )
      void loadSubscriptionsOnly(true)
    } catch (err: unknown) {
      pendingBgSearchesRef.current.delete(sub.id)
      setSearchingIds(prev => {
        if (!prev.has(sub.id)) return prev
        const next = new Set(prev)
        next.delete(sub.id)
        return next
      })
      notify("error", getErrorMessage(err))
    }
  }

  const handleBatchAction = async (action: "search" | "pause" | "resume") => {
    const ids = Array.from(selectedIds)
    if (ids.length === 0) return
    setBatchWorking(true)
    let okCount = 0
    try {
      for (const id of ids) {
        const endpoint =
          action === "search"
            ? `/api/subscriptions/${id}/search-now?async=1`
            : `/api/subscriptions/${id}/${action}`
        const res = await apiFetch(endpoint, { method: "POST" })
        if (res.ok) {
          okCount++
          if (action === "search") {
            const sub = subscriptions.find(s => s.id === id)
            registerBgSearch(id, sub?.title || `订阅 #${id}`)
          }
        }
      }
      notify(
        "success",
        action === "search"
          ? `已启动 ${okCount}/${ids.length} 部订阅的后台搜源`
          : action === "pause"
            ? `已批量暂停 ${okCount}/${ids.length} 部订阅`
            : `已批量恢复 ${okCount}/${ids.length} 部订阅`,
      )
      await loadBase(true)
    } finally {
      setBatchWorking(false)
    }
  }

  const handleToggleScheduler = async (nextEnabled: boolean) => {
    setSchedulerSaving(true)
    try {
      const res = await apiFetch("/api/subscriptions/settings", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ scheduler_enabled: nextEnabled }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "更新后台巡检状态失败")
      setSchedulerEnabled(Boolean(data?.data?.scheduler_enabled ?? nextEnabled))
      notify(
        "success",
        nextEnabled
          ? "已开启后台自动巡检（PT 完成入云、RSS 轮询与定时补搜将在 1 分钟内生效）"
          : "已暂停后台自动巡检（仅保留手动触发）",
      )
      const healthRes = await apiFetch("/api/subscriptions/health")
      if (healthRes.ok) {
        setHealth(await healthRes.json())
      }
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setSchedulerSaving(false)
    }
  }

  const toggleSelectId = useCallback((id: number) => {
    setSelectedIds(prev => {
      const next = new Set(prev)
      if (next.has(id)) next.delete(id)
      else next.add(id)
      return next
    })
  }, [])

  const triageStats = useMemo<TriageStats>(() => {
    let active = 0
    let completed = 0
    let waitingSubs = 0
    let attentionSubs = 0
    let fulfilled = 0
    let total = 0
    let waitingUnits = 0
    let upgradingUnits = 0
    let missingUnits = 0
    let earliestEta = ""
    let earliestTs = Number.POSITIVE_INFINITY

    for (const sub of subscriptions) {
      if (sub.status === "active") active++
      else if (sub.status === "completed") completed++
      if (sub.waiting_units > 0 || (sub.upgrading_units || 0) > 0) waitingSubs++
      if (sub.missing_units > 0 || (sub.pending_hints && sub.pending_hints.length > 0)) attentionSubs++

      fulfilled += sub.fulfilled_units || 0
      total += sub.total_units || 0
      waitingUnits += sub.waiting_units || 0
      upgradingUnits += sub.upgrading_units || 0
      missingUnits += sub.missing_units || 0
      if (sub.waiting_units > 0 && sub.next_expected_import_at) {
        const ts = new Date(sub.next_expected_import_at).getTime()
        if (!Number.isNaN(ts) && ts < earliestTs) {
          earliestTs = ts
          earliestEta = sub.next_expected_import_at
        }
      }
    }

    const rate = total > 0 ? Math.round((fulfilled / total) * 100) : 0
    return {
      allCount: subscriptions.length,
      active,
      completed,
      waitingSubs,
      attentionSubs,
      fulfilled,
      total,
      rate,
      waitingTotal: waitingUnits + upgradingUnits,
      missingUnits,
      earliestEta,
      pendingRequests,
    }
  }, [subscriptions, pendingRequests])

  const filteredSubscriptions = useMemo(() => {
    const q = localQuery.trim().toLowerCase()
    return subscriptions
      .filter(sub => {
        if (statusFilter === "active" && sub.status !== "active") return false
        if (statusFilter === "completed" && sub.status !== "completed") return false
        if (statusFilter === "waiting" && !(sub.waiting_units > 0 || (sub.upgrading_units || 0) > 0)) return false
        if (
          statusFilter === "attention" &&
          !(sub.missing_units > 0 || (sub.pending_hints && sub.pending_hints.length > 0))
        ) {
          return false
        }
        if (q && !sub.title.toLowerCase().includes(q) && !String(sub.tmdb_id).includes(q)) return false
        return true
      })
      .sort((a, b) => {
        if (sortMode === "missing") {
          return (b.missing_units || 0) - (a.missing_units || 0)
        }
        if (sortMode === "progress") {
          const pa = a.total_units ? a.fulfilled_units / a.total_units : 0
          const pb = b.total_units ? b.fulfilled_units / b.total_units : 0
          return pb - pa
        }
        return new Date(b.last_activity_at).getTime() - new Date(a.last_activity_at).getTime()
      })
  }, [subscriptions, statusFilter, localQuery, sortMode])

  const healthOkCount = useMemo(() => {
    if (!health) return 0
    return health.checks.filter(c => c.status === "ok").length
  }, [health])

  return {
    scheduleRefreshSignal,
    requestsRefreshSignal,
    triggerRequestsRefresh: () => setRequestsRefreshSignal(n => n + 1),
    health,
    healthOkCount,
    subscriptions,
    filteredSubscriptions,
    triageStats,
    statusFilter,
    setStatusFilter,
    localQuery,
    setLocalQuery,
    sortMode,
    setSortMode,
    loading,
    storages,
    defaultStorageId,
    availableSources,
    globalSourceOrder,
    rules,
    memory,
    setMemory,
    schedulerEnabled,
    schedulerSaving,
    batchMode,
    setBatchMode,
    selectedIds,
    setSelectedIds,
    batchWorking,
    searchingIds,
    prepareOpen,
    setPrepareOpen,
    preparing,
    prepareData,
    createSubmitting,
    discoverClearSignal,
    deleteTarget,
    setDeleteTarget,
    deleting,
    detailState,
    loadBase,
    openPrepare,
    submitCreateSubscription,
    togglePause,
    confirmDeleteSub,
    handleCardSearchNow,
    handleBatchAction,
    handleToggleScheduler,
    toggleSelectId,
  }
}
