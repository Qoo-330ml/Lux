import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from "react"
import { useNavigate, useParams, useSearchParams } from "react-router-dom"
import {
  Activity,
  AlertCircle,
  BarChart3,
  CheckCircle2,
  Gauge,
  Loader2,
  Plus,
  RefreshCw,
  Replace,
  Turtle,
} from "lucide-react"
import { apiFetch, cn, hexRoute } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { usePolling } from "@/lib/usePolling"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import type {
  DownloaderLimits,
  DownloaderStatus,
  DownloaderTask,
  DownloaderTaskEntry,
  LandingCheckResult,
  PluginInstance,
} from "@/pages/subscriptions/types"
import type { SpeedPoint } from "@/pages/downloaders/AnalyticsPanel"
import ConsoleMetricsCards from "@/pages/downloaders/ConsoleMetricsCards"
import { TorrentBatchActionBar, TorrentFilterBar } from "@/pages/downloaders/TorrentFilterBar"
import TorrentTaskList from "@/pages/downloaders/TorrentTaskList"
import {
  ALL_VALUE,
  computeTaskSummary,
  filterAndSortTasks,
  type SortField,
  type StatusFilter,
} from "@/pages/downloaders/consoleTypes"
import { useDownloaderActions } from "@/pages/downloaders/useDownloaderActions"
import { isTaskPaused } from "@/pages/downloaders/utils"

const DownloadersPanel = lazy(() => import("@/pages/subscriptions/DownloadersPanel"))
const AddTorrentDialog = lazy(() => import("@/pages/downloaders/AddTorrentDialog"))
const GlobalLimitsDialog = lazy(() => import("@/pages/downloaders/GlobalLimitsDialog"))
const TorrentDetailDrawer = lazy(() => import("@/pages/downloaders/TorrentDetailDrawer"))
const AnalyticsPanel = lazy(() => import("@/pages/downloaders/AnalyticsPanel"))
const MoveLocationDialog = lazy(() =>
  import("@/pages/downloaders/ActionDialogs").then(m => ({ default: m.MoveLocationDialog })),
)
const OrganizeTasksDialog = lazy(() =>
  import("@/pages/downloaders/ActionDialogs").then(m => ({ default: m.OrganizeTasksDialog })),
)
const DeleteTasksDialog = lazy(() =>
  import("@/pages/downloaders/ActionDialogs").then(m => ({ default: m.DeleteTasksDialog })),
)
const ReplaceTrackerDialog = lazy(() =>
  import("@/pages/downloaders/ActionDialogs").then(m => ({ default: m.ReplaceTrackerDialog })),
)
const BatchStrategyDialog = lazy(() =>
  import("@/pages/downloaders/ActionDialogs").then(m => ({ default: m.BatchStrategyDialog })),
)

type DownloaderTab = "tasks" | "config"

function ConfigPanelFallback() {
  return (
    <div className="animate-pulse space-y-4">
      <div className="h-28 rounded-[14px] bg-[var(--hg-settings-group)]" />
      <div className="h-44 rounded-[14px] bg-[var(--hg-settings-group)]" />
    </div>
  )
}

export default function DownloaderConsole({ embedded = false }: { embedded?: boolean } = {}) {
  const { instanceId } = useParams<{ instanceId?: string }>()
  const [searchParams, setSearchParams] = useSearchParams()
  const navigate = useNavigate()
  const { toast } = useToast()

  const dlTabParam = embedded ? "dlTab" : "tab"
  const viewTab: DownloaderTab =
    searchParams.get(dlTabParam) === "config" || (!embedded && searchParams.get("tab") === "config")
      ? "config"
      : "tasks"
  const setViewTab = useCallback(
    (next: DownloaderTab) => {
      setSearchParams(
        prev => {
          const nextParams = new URLSearchParams(prev)
          if (next === "config") nextParams.set(dlTabParam, "config")
          else nextParams.delete(dlTabParam)
          return nextParams
        },
        { replace: true },
      )
    },
    [dlTabParam, setSearchParams],
  )

  const [instances, setInstances] = useState<PluginInstance[]>([])
  const [loadingInstances, setLoadingInstances] = useState(true)
  const [selectedId, setSelectedId] = useState<string>(instanceId || "")

  const [status, setStatus] = useState<DownloaderStatus | null>(null)
  const [limits, setLimits] = useState<DownloaderLimits | null>(null)
  const [landingChecks, setLandingChecks] = useState<LandingCheckResult[]>([])
  const [tasks, setTasks] = useState<DownloaderTask[]>([])
  const [warnings, setWarnings] = useState<string[]>([])
  const [loadingTasks, setLoadingTasks] = useState(false)
  const [refreshing, setRefreshing] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)

  // Filters, search, sort & pagination
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all")
  const [searchQuery, setSearchQuery] = useState("")
  const [categoryFilter, setCategoryFilter] = useState(ALL_VALUE)
  const [tagFilter, setTagFilter] = useState(ALL_VALUE)
  const [trackerFilter, setTrackerFilter] = useState(ALL_VALUE)
  const [sortField, setSortField] = useState<SortField>("added")
  const [sortDir, setSortDir] = useState<"asc" | "desc">("desc")
  const [page, setPage] = useState(1)
  const [pageSize, setPageSize] = useState(50)
  const [refreshIntervalSec, setRefreshIntervalSec] = useState<number>(0)

  // Selection & modals
  const [selectedHashes, setSelectedHashes] = useState<Set<string>>(new Set())
  const [inspectedHash, setInspectedHash] = useState<string | null>(null)
  const [addOpen, setAddOpen] = useState(false)
  const [limitsOpen, setLimitsOpen] = useState(false)
  const [moveTargets, setMoveTargets] = useState<DownloaderTask[] | null>(null)
  const [organizeOpen, setOrganizeOpen] = useState(false)
  const [deleteTargets, setDeleteTargets] = useState<DownloaderTask[] | null>(null)
  const [replaceTrackerOpen, setReplaceTrackerOpen] = useState(false)
  const [strategyOpen, setStrategyOpen] = useState(false)
  const [showAnalytics, setShowAnalytics] = useState(false)
  const [speedHistory, setSpeedHistory] = useState<SpeedPoint[]>([])

  const loadedOnceRef = useRef(false)

  const loadInstances = useCallback(async () => {
    setLoadingInstances(true)
    try {
      const [plugRes, landRes] = await Promise.all([
        apiFetch("/api/plugins?category=downloader"),
        apiFetch("/api/downloaders/landing-health"),
      ])
      if (plugRes.ok) {
        const d = await plugRes.json()
        const list = (Array.isArray(d.instances) ? d.instances : []) as PluginInstance[]
        setInstances(list)
        if (list.length > 0) {
          setSelectedId(prev => {
            const target = instanceId || prev
            if (target && list.some(i => i.id === target)) return target
            const firstEnabled = list.find(i => i.enabled) || list[0]
            return firstEnabled.id
          })
        }
      }
      if (landRes.ok) {
        const d = await landRes.json()
        setLandingChecks(Array.isArray(d.checks) ? d.checks : [])
      }
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setLoadingInstances(false)
    }
  }, [instanceId, toast])

  useEffect(() => {
    void loadInstances()
  }, [loadInstances])

  useEffect(() => {
    if (instanceId && instanceId !== selectedId) {
      setSelectedId(instanceId)
    }
  }, [instanceId, selectedId])

  const activeInstance = useMemo(
    () => instances.find(i => i.id === selectedId) || null,
    [instances, selectedId],
  )

  const activeLanding = useMemo(
    () => landingChecks.find(lc => lc.downloader_id === selectedId) || null,
    [landingChecks, selectedId],
  )

  const isQB = activeInstance?.type === "qbittorrent"

  const loadDownloaderData = useCallback(
    async (targetId: string, silent = false, signal?: AbortSignal) => {
      if (!targetId) return
      if (silent) setRefreshing(true)
      else setLoadingTasks(true)
      setLoadError(null)
      try {
        const [tasksRes, statusRes, limitsRes] = await Promise.all([
          apiFetch(`/api/downloaders/tasks?downloader_id=${encodeURIComponent(targetId)}`, { signal }),
          apiFetch(`/api/downloaders/${encodeURIComponent(targetId)}/status`, { signal }),
          apiFetch(`/api/downloaders/${encodeURIComponent(targetId)}/limits`, { signal }),
        ])
        if (signal?.aborted) return

        if (tasksRes.ok) {
          const d = await tasksRes.json()
          if (signal?.aborted) return
          const entries = (Array.isArray(d.tasks) ? d.tasks : []) as DownloaderTaskEntry[]
          const nextTasks = entries.map(e => e.task)
          setTasks(nextTasks)
          setWarnings(Array.isArray(d.warnings) ? d.warnings : [])
          let dlSum = 0
          let ulSum = 0
          for (const t of nextTasks) {
            dlSum += t.download_speed || 0
            ulSum += t.upload_speed || 0
          }
          setSpeedHistory(prev => [...prev.slice(-29), { ts: Date.now(), dl: dlSum, ul: ulSum }])
        } else {
          const d = await tasksRes.json().catch(() => ({}))
          throw new Error(d.error || "获取下载器任务失败")
        }

        if (statusRes.ok) {
          const st = (await statusRes.json()) as DownloaderStatus
          if (!signal?.aborted) setStatus(st)
        } else if (!signal?.aborted) {
          setStatus(null)
        }

        if (limitsRes.ok) {
          const lm = (await limitsRes.json()) as DownloaderLimits
          if (!signal?.aborted) setLimits(lm)
        } else if (!signal?.aborted) {
          setLimits(null)
        }
        loadedOnceRef.current = true
      } catch (err: unknown) {
        if (err instanceof DOMException && err.name === "AbortError") return
        if (signal?.aborted) return
        const msg = getErrorMessage(err)
        setLoadError(msg)
        if (!silent) toast({ variant: "error", text: msg })
      } finally {
        if (!signal?.aborted) {
          setLoadingTasks(false)
          setRefreshing(false)
        }
      }
    },
    [toast],
  )

  const refreshActiveSilent = useCallback(() => {
    if (selectedId) void loadDownloaderData(selectedId, true)
  }, [selectedId, loadDownloaderData])

  const actions = useDownloaderActions({
    selectedId,
    limits,
    onLimitsUpdated: setLimits,
    onRefresh: refreshActiveSilent,
  })

  const resetFilters = useCallback(() => {
    setStatusFilter("all")
    setSearchQuery("")
    setCategoryFilter(ALL_VALUE)
    setTagFilter(ALL_VALUE)
    setTrackerFilter(ALL_VALUE)
  }, [])

  // Reset filters & selection when switching instance; abort previous instance in-flight fetch
  useEffect(() => {
    if (!selectedId) return
    const ac = new AbortController()
    setSelectedHashes(new Set())
    setInspectedHash(null)
    setSpeedHistory([])
    setPage(1)
    resetFilters()
    void loadDownloaderData(selectedId, false, ac.signal)
    return () => ac.abort()
  }, [selectedId, loadDownloaderData, resetFilters])

  const modalBlockingPoll = Boolean(
    addOpen || limitsOpen || organizeOpen || replaceTrackerOpen || strategyOpen || moveTargets || deleteTargets,
  )

  // Auto-refresh polling via usePolling: prevents overlapping slow qBittorrent requests, pauses when hidden, aborts cleanly
  usePolling(
    signal => loadDownloaderData(selectedId, true, signal),
    refreshIntervalSec * 1000,
    {
      enabled: viewTab === "tasks" && Boolean(selectedId) && refreshIntervalSec > 0 && !modalBlockingPoll,
      immediate: false,
      restartKey: `${selectedId}:${refreshIntervalSec}:${viewTab}`,
    },
  )

  const summary = useMemo(() => computeTaskSummary(tasks), [tasks])

  const filteredTasks = useMemo(
    () =>
      filterAndSortTasks(tasks, {
        statusFilter,
        categoryFilter,
        tagFilter,
        trackerFilter,
        searchQuery,
        sortField,
        sortDir,
      }),
    [tasks, statusFilter, categoryFilter, tagFilter, trackerFilter, searchQuery, sortField, sortDir],
  )

  const totalPages = Math.max(1, Math.ceil(filteredTasks.length / pageSize))
  const safePage = Math.min(page, totalPages)
  const pageTasks = useMemo(() => {
    const start = (safePage - 1) * pageSize
    return filteredTasks.slice(start, start + pageSize)
  }, [filteredTasks, safePage, pageSize])

  useEffect(() => {
    setPage(1)
  }, [statusFilter, categoryFilter, tagFilter, trackerFilter, searchQuery, sortField, sortDir, pageSize])

  const inspectedTask = useMemo(
    () => (inspectedHash ? tasks.find(t => t.info_hash === inspectedHash) || null : null),
    [inspectedHash, tasks],
  )

  const selectedTaskList = useMemo(
    () => tasks.filter(t => selectedHashes.has(t.info_hash)),
    [tasks, selectedHashes],
  )

  const allPageSelected = pageTasks.length > 0 && pageTasks.every(t => selectedHashes.has(t.info_hash))

  const toggleSelectOne = useCallback((hash: string) => {
    setSelectedHashes(prev => {
      const next = new Set(prev)
      if (next.has(hash)) next.delete(hash)
      else next.add(hash)
      return next
    })
  }, [])

  const toggleSelectPage = useCallback(() => {
    setSelectedHashes(prev => {
      const next = new Set(prev)
      if (allPageSelected) {
        for (const t of pageTasks) next.delete(t.info_hash)
      } else {
        for (const t of pageTasks) next.add(t.info_hash)
      }
      return next
    })
  }, [allPageSelected, pageTasks])

  const runBatchAction = actions.runBatchAction
  const handleTogglePauseTask = useCallback(
    (task: DownloaderTask) => {
      void runBatchAction(isTaskPaused(task) ? "resume" : "pause", [task.info_hash])
    },
    [runBatchAction],
  )

  const handleRequestDeleteTask = useCallback((task: DownloaderTask) => {
    setDeleteTargets([task])
  }, [])

  const handleOpenAdd = useCallback(() => {
    setAddOpen(true)
  }, [])

  const handleInstanceChange = (nextId: string) => {
    setSelectedId(nextId)
    navigate(hexRoute(`/downloaders/${encodeURIComponent(nextId)}`), { replace: true })
  }

  const pageHeader = (
    <header className="space-y-3.5">
      {!embedded && (
        <div className="flex items-center justify-between gap-3">
          <h1 className="hg-page-title shrink-0">下载器</h1>
        </div>
      )}
      <div className="min-w-0 max-w-full overflow-x-auto no-scrollbar">
        <SegmentedControl<DownloaderTab>
          value={viewTab}
          onChange={setViewTab}
          className="w-fit"
          options={[
            { value: "tasks", label: "任务控制台" },
            {
              value: "config",
              label: instances.length > 0 ? `实例与硬链 (${instances.length})` : "实例与硬链",
            },
          ]}
        />
      </div>
    </header>
  )

  if (viewTab === "config") {
    return (
      <div className="space-y-5">
        {pageHeader}
        <Suspense fallback={<ConfigPanelFallback />}>
          <DownloadersPanel
            onChanged={() => void loadInstances()}
            onOpenConsole={id => {
              setSelectedId(id)
              navigate(hexRoute(`/downloaders/${encodeURIComponent(id)}`), { replace: true })
            }}
          />
        </Suspense>
      </div>
    )
  }

  if (loadingInstances) {
    return (
      <div className="space-y-5">
        {pageHeader}
        <div className="animate-pulse space-y-5">
          <div className="hg-inset-group h-24" />
          <div className="hg-inset-group h-80" />
        </div>
      </div>
    )
  }

  if (instances.length === 0) {
    return (
      <div className="space-y-5">
        {pageHeader}
        <EmptyState
          title="尚未配置下载器"
          description="先在「实例与硬链」中添加 qBittorrent 或 Transmission 实例，即可在此直接管理所有种子任务"
        >
          <Button size="sm" className="rounded-full" onClick={() => setViewTab("config")}>
            <Plus className="mr-1.5 h-3.5 w-3.5" />
            前往添加下载器
          </Button>
        </EmptyState>
      </div>
    )
  }

  return (
    <div className="space-y-5">
      {pageHeader}

      {/* Instance Switcher & Global Action Bar */}
      <div className="flex flex-col gap-3 lg:flex-row lg:items-center lg:justify-between">
        <div className="flex flex-wrap items-center gap-2.5 min-w-0">
          <div className="flex items-center gap-2.5 min-w-0">
            <div
              className={cn(
                "flex h-9 w-9 shrink-0 items-center justify-center rounded-[10px] text-xs font-bold",
                isQB
                  ? "bg-emerald-500/12 text-emerald-600 dark:text-emerald-400"
                  : "bg-amber-500/12 text-amber-600 dark:text-amber-400",
              )}
            >
              {isQB ? "qB" : "TR"}
            </div>
            <div className="min-w-0">
              <div className="flex flex-wrap items-center gap-2">
                {instances.length > 1 ? (
                  <Select value={selectedId} onValueChange={handleInstanceChange}>
                    <SelectTrigger className="h-8 w-auto min-w-[168px] border-transparent bg-transparent px-1.5 text-[16px] font-semibold tracking-[-0.02em] hover:border-border hover:bg-card">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {instances.map(inst => (
                        <SelectItem key={inst.id} value={inst.id}>
                          {inst.name} ({inst.type === "qbittorrent" ? "qB" : "TR"})
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                ) : (
                  <span className="truncate text-[16px] font-semibold tracking-[-0.015em] text-foreground">
                    {activeInstance?.name || "默认实例"}
                  </span>
                )}

                {status?.ok ? (
                  <Badge variant="success" className="text-[11px]">
                    {status.version || "在线"}
                  </Badge>
                ) : (
                  <Badge variant={activeInstance?.enabled ? "warning" : "default"} className="text-[11px]">
                    {activeInstance?.enabled ? "连接检查中" : "已停用"}
                  </Badge>
                )}

                {activeLanding?.readable && activeLanding?.same_device && (
                  <Badge variant="outline" className="hidden sm:inline-flex border-emerald-500/30 bg-emerald-500/10 text-emerald-600 dark:text-emerald-400 text-[10.5px]">
                    <CheckCircle2 className="mr-1 h-3 w-3" />
                    同盘硬链就绪
                  </Badge>
                )}
              </div>
              <p className="truncate text-[12px] text-muted-foreground">
                {activeInstance?.base_url || "—"}
                {status?.default_save_path ? ` · 默认目录 ${status.default_save_path}` : ""}
              </p>
            </div>
          </div>
        </div>

        {/* Right Global Action Bar */}
        <div className="flex flex-wrap items-center gap-1.5">
          <Button
            size="sm"
            className="h-8 rounded-full px-3.5 text-xs"
            disabled={!activeInstance?.enabled}
            onClick={() => setAddOpen(true)}
          >
            <Plus className="mr-1 h-3.5 w-3.5" />
            添加任务
          </Button>

          <Button
            size="sm"
            variant="secondary"
            className={cn(
              "h-8 rounded-full px-3 text-xs",
              limits?.alt_speed && "bg-amber-500/15 text-amber-700 dark:text-amber-300",
            )}
            disabled={actions.togglingAlt || !activeInstance?.enabled}
            onClick={() => void actions.toggleAltSpeed()}
            title="快速切换下载器备用限速（龟速模式）"
          >
            {actions.togglingAlt ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : <Turtle className="mr-1 h-3.5 w-3.5" />}
            {limits?.alt_speed ? "龟速已开" : "龟速"}
          </Button>

          <Button
            size="sm"
            variant="secondary"
            className="h-8 rounded-full px-3 text-xs"
            disabled={!activeInstance?.enabled}
            onClick={() => setLimitsOpen(true)}
          >
            <Gauge className="mr-1 h-3.5 w-3.5" />
            限速设置
          </Button>

          <Button
            size="sm"
            variant="secondary"
            className="h-8 rounded-full px-3 text-xs"
            disabled={!activeInstance?.enabled || tasks.length === 0}
            onClick={() => setReplaceTrackerOpen(true)}
            title="跨任务批量替换 Tracker 域名或 Passkey"
          >
            <Replace className="mr-1 h-3.5 w-3.5" />
            替换 Tracker
          </Button>

          <Button
            size="sm"
            variant="secondary"
            className={cn(
              "h-8 rounded-full px-3 text-xs",
              showAnalytics && "bg-primary/14 text-primary",
            )}
            onClick={() => setShowAnalytics(v => !v)}
            title="展开或收起实时速率走势与站点占用统计"
          >
            <BarChart3 className="mr-1 h-3.5 w-3.5" />
            速率统计
          </Button>

          <Button
            size="sm"
            variant="secondary"
            className="h-8 rounded-full px-3 text-xs"
            disabled={actions.pollingPT}
            onClick={() => void actions.pollPT()}
            title="立即触发 Lux PT/BT 队列巡检与入云"
          >
            <Activity className={cn("mr-1 h-3.5 w-3.5", actions.pollingPT && "animate-pulse")} />
            {actions.pollingPT ? "巡检中" : "PT 巡检"}
          </Button>

          <Select value={String(refreshIntervalSec)} onValueChange={v => setRefreshIntervalSec(Number(v))}>
            <SelectTrigger className="h-8 w-[104px] rounded-full text-xs">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="0">手动刷新</SelectItem>
              <SelectItem value="5">每 5 秒</SelectItem>
              <SelectItem value="10">每 10 秒</SelectItem>
              <SelectItem value="30">每 30 秒</SelectItem>
            </SelectContent>
          </Select>

          <Button
            size="icon-sm"
            variant="secondary"
            className="h-8 w-8 rounded-full"
            disabled={loadingTasks || refreshing}
            onClick={() => void loadDownloaderData(selectedId, loadedOnceRef.current)}
            title="立即刷新"
          >
            <RefreshCw className={cn("h-3.5 w-3.5", (loadingTasks || refreshing) && "animate-spin")} />
          </Button>
        </div>
      </div>

      {/* Warning / Error Banner */}
      {(loadError || warnings.length > 0) && (
        <div className="flex items-start gap-2.5 rounded-2xl border border-amber-500/35 bg-amber-500/10 px-4 py-3 text-xs text-amber-800 dark:text-amber-300">
          <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
          <div className="min-w-0 space-y-0.5">
            {loadError && <div className="font-medium">{loadError}</div>}
            {warnings.map((w, idx) => (
              <div key={idx}>{w}</div>
            ))}
          </div>
        </div>
      )}

      {/* 4 Compact Live Summary Metric Cards */}
      <ConsoleMetricsCards
        summary={summary}
        status={status}
        limits={limits}
        activeLanding={activeLanding}
      />

      {/* Collapsible Live Speed Chart & Site/Category Breakdown */}
      {showAnalytics && (
        <Suspense fallback={<div className="h-44 animate-pulse rounded-[14px] bg-[var(--hg-settings-group)]" />}>
          <AnalyticsPanel
            tasks={tasks}
            history={speedHistory}
            isQB={isQB}
            onSelectTracker={host => {
              setTrackerFilter(host)
              setPage(1)
            }}
            onSelectCategory={cat => {
              setCategoryFilter(cat)
              setPage(1)
            }}
          />
        </Suspense>
      )}

      {/* Filter Pills + Search + Facets + Sort */}
      <TorrentFilterBar
        summary={summary}
        isQB={isQB}
        statusFilter={statusFilter}
        searchQuery={searchQuery}
        categoryFilter={categoryFilter}
        tagFilter={tagFilter}
        trackerFilter={trackerFilter}
        sortField={sortField}
        sortDir={sortDir}
        onStatusFilterChange={setStatusFilter}
        onSearchQueryChange={setSearchQuery}
        onCategoryFilterChange={setCategoryFilter}
        onTagFilterChange={setTagFilter}
        onTrackerFilterChange={setTrackerFilter}
        onSortFieldChange={setSortField}
        onToggleSortDir={() => setSortDir(d => (d === "desc" ? "asc" : "desc"))}
        onResetFilters={resetFilters}
      />

      {/* Batch Action Bar */}
      <TorrentBatchActionBar
        selectedCount={selectedHashes.size}
        filteredCount={filteredTasks.length}
        isQB={isQB}
        busy={actions.busyAction !== null}
        onSelectAllFiltered={() => setSelectedHashes(new Set(filteredTasks.map(t => t.info_hash)))}
        onClearSelection={() => setSelectedHashes(new Set())}
        onBatchAction={kind => void actions.runBatchAction(kind, Array.from(selectedHashes))}
        onOpenMove={() => setMoveTargets(selectedTaskList)}
        onOpenOrganize={() => setOrganizeOpen(true)}
        onOpenStrategy={() => setStrategyOpen(true)}
        onOpenReplaceTracker={() => setReplaceTrackerOpen(true)}
        onOpenDelete={() => setDeleteTargets(selectedTaskList)}
      />

      {/* Main Torrent List */}
      <TorrentTaskList
        instanceName={activeInstance?.name || ""}
        totalTasksCount={tasks.length}
        filteredCount={filteredTasks.length}
        pageTasks={pageTasks}
        loadingTasks={loadingTasks}
        selectedHashes={selectedHashes}
        allPageSelected={allPageSelected}
        busy={actions.busyAction !== null}
        page={safePage}
        totalPages={totalPages}
        pageSize={pageSize}
        onPageChange={setPage}
        onPageSizeChange={setPageSize}
        onToggleSelectPage={toggleSelectPage}
        onToggleSelectOne={toggleSelectOne}
        onInspect={setInspectedHash}
        onTogglePause={handleTogglePauseTask}
        onRequestDelete={handleRequestDeleteTask}
        onOpenAdd={handleOpenAdd}
        onResetFilters={resetFilters}
      />

      {/* Modals & Detail Drawer */}
      {activeInstance && addOpen && (
        <Suspense fallback={null}>
          <AddTorrentDialog
            open={addOpen}
            onOpenChange={setAddOpen}
            downloaderId={activeInstance.id}
            downloaderName={activeInstance.name}
            downloaderType={activeInstance.type}
            defaultSavePath={status?.default_save_path || String(activeInstance.extra?.default_save_path || "")}
            existingCategories={summary.categories}
            onSubmitted={refreshActiveSilent}
          />
        </Suspense>
      )}

      {activeInstance && limitsOpen && (
        <Suspense fallback={null}>
          <GlobalLimitsDialog
            open={limitsOpen}
            onOpenChange={setLimitsOpen}
            downloaderId={activeInstance.id}
            downloaderName={activeInstance.name}
            downloaderType={activeInstance.type}
            initialLimits={limits}
            onSaved={next => setLimits(next)}
          />
        </Suspense>
      )}

      {activeInstance && inspectedTask && (
        <Suspense fallback={null}>
          <TorrentDetailDrawer
            open={Boolean(inspectedTask)}
            onClose={() => setInspectedHash(null)}
            downloaderId={activeInstance.id}
            downloaderType={activeInstance.type}
            task={inspectedTask}
            existingCategories={summary.categories}
            onActionDone={refreshActiveSilent}
            onRequestMove={t => setMoveTargets([t])}
            onRequestDelete={t => setDeleteTargets([t])}
          />
        </Suspense>
      )}

      {moveTargets && moveTargets.length > 0 && (
        <Suspense fallback={null}>
          <MoveLocationDialog
            open={Boolean(moveTargets && moveTargets.length > 0)}
            onOpenChange={open => {
              if (!open) setMoveTargets(null)
            }}
            count={moveTargets.length}
            initialPath={moveTargets[0]?.save_path || status?.default_save_path || ""}
            busy={actions.busyAction === "move"}
            onConfirm={async savePath => {
              if (!moveTargets) return
              const ok = await actions.moveTasks(moveTargets.map(t => t.info_hash), savePath)
              if (ok) setMoveTargets(null)
            }}
          />
        </Suspense>
      )}

      {organizeOpen && (
        <Suspense fallback={null}>
          <OrganizeTasksDialog
            open={organizeOpen}
            onOpenChange={setOrganizeOpen}
            count={selectedHashes.size}
            isQB={isQB}
            existingCategories={summary.categories}
            existingTags={summary.tags}
            busy={actions.busyAction === "organize"}
            onApplyCategory={async category => {
              const ok = await actions.applyBatchCategory(Array.from(selectedHashes), category)
              if (ok) setOrganizeOpen(false)
            }}
            onApplyTags={async (tags, mode) => {
              const ok = await actions.applyBatchTags(Array.from(selectedHashes), tags, mode)
              if (ok) setOrganizeOpen(false)
            }}
          />
        </Suspense>
      )}

      {deleteTargets && deleteTargets.length > 0 && (
        <Suspense fallback={null}>
          <DeleteTasksDialog
            open={Boolean(deleteTargets && deleteTargets.length > 0)}
            onOpenChange={open => {
              if (!open) setDeleteTargets(null)
            }}
            names={deleteTargets.map(t => t.name)}
            busy={actions.busyAction === "delete"}
            onConfirm={async deleteFiles => {
              if (!deleteTargets) return
              const hashes = deleteTargets.map(t => t.info_hash)
              const ok = await actions.deleteTasks(hashes, deleteFiles)
              if (ok) {
                setDeleteTargets(null)
                setSelectedHashes(prev => {
                  const next = new Set(prev)
                  for (const h of hashes) next.delete(h)
                  return next
                })
                if (inspectedHash && hashes.includes(inspectedHash)) {
                  setInspectedHash(null)
                }
              }
            }}
          />
        </Suspense>
      )}

      {replaceTrackerOpen && (
        <Suspense fallback={null}>
          <ReplaceTrackerDialog
            open={replaceTrackerOpen}
            onOpenChange={setReplaceTrackerOpen}
            allTasks={tasks}
            selectedHashes={Array.from(selectedHashes)}
            busy={actions.busyAction === "replace-tracker"}
            onConfirm={async params => {
              const ok = await actions.replaceTrackers(params)
              if (ok) setReplaceTrackerOpen(false)
            }}
          />
        </Suspense>
      )}

      {strategyOpen && (
        <Suspense fallback={null}>
          <BatchStrategyDialog
            open={strategyOpen}
            onOpenChange={setStrategyOpen}
            count={selectedHashes.size}
            isQB={isQB}
            busy={actions.busyAction === "strategy"}
            onApplyOption={patch => actions.applyBatchOption(Array.from(selectedHashes), patch)}
            onQueueAction={action => actions.batchQueueAction(Array.from(selectedHashes), action)}
            onApplyShareLimits={async (ratioLimit, seedingTimeMin) => {
              const ok = await actions.applyBatchShareLimits(Array.from(selectedHashes), ratioLimit, seedingTimeMin)
              if (ok) setStrategyOpen(false)
            }}
          />
        </Suspense>
      )}
    </div>
  )
}
