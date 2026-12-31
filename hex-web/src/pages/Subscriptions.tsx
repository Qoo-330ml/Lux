import { Suspense, lazy, useCallback, useEffect, useState, type ReactNode } from "react"
import { Navigate, useNavigate, useSearchParams } from "react-router-dom"
import {
  AlertTriangle,
  Calendar,
  Pause,
  Plus,
  ShieldAlert,
} from "lucide-react"
import { cn, hexRoute } from "@/lib/utils"
import { useToast } from "@/lib/toast"
import { useSyncedPreference } from "@/lib/preferences"
import { useLayoutContext } from "@/lib/layoutContext"
import AccountMenu from "@/components/AccountMenu"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import type { EvalPrefill } from "./subscriptions/StrategyAndEvalPanel"
import SubscriptionCardsGrid from "./subscriptions/SubscriptionCardsGrid"
import { SubscriptionsListToolbar } from "./subscriptions/SubscriptionsListToolbar"

const CandidatesPanel = lazy(() => import("./subscriptions/CandidatesPanel"))
const DiscoverMediaDrawer = lazy(() => import("./subscriptions/DiscoverMediaDrawer"))
const HexPoolPage = lazy(() => import("@/pages/HexPool"))
const MediaRequestsPosterGrid = lazy(() => import("./subscriptions/MediaRequestsPosterGrid"))
const MediaResourceSearchDrawer = lazy(() => import("./subscriptions/MediaResourceSearchDrawer"))
const PrepareSubscriptionDialog = lazy(() => import("./subscriptions/PrepareSubscriptionDialog"))
const SchedulePanel = lazy(() => import("./subscriptions/SchedulePanel"))
const SourcePluginsPanel = lazy(() => import("./subscriptions/SourcePluginsPanel"))
const StrategyAndEvalPanel = lazy(() => import("./subscriptions/StrategyAndEvalPanel"))
const SubscriptionDetailDrawer = lazy(() => import("./subscriptions/SubscriptionDetailDrawer"))
const DeleteSubscriptionDialog = lazy(() =>
  import("./subscriptions/SubscriptionDialogs").then(m => ({ default: m.DeleteSubscriptionDialog })),
)
const SubscriptionHealthDialog = lazy(() =>
  import("./subscriptions/SubscriptionDialogs").then(m => ({ default: m.SubscriptionHealthDialog })),
)

function TabPanelFallback() {
  return (
    <div className="animate-pulse space-y-3">
      <div className="h-12 rounded-2xl border border-border bg-card" />
      <div className="h-56 rounded-[18px] border border-border bg-card" />
    </div>
  )
}
import {
  parseSubsViewMode,
  SUBS_VIEW_STORAGE_KEY,
  useSubscriptionsWorkspace,
  type SubsViewMode,
  type WorkspaceTab,
} from "./subscriptions/useSubscriptionsWorkspace"
import type { DiscoverCard, ResourceCandidate, SubscriptionSummary } from "./subscriptions/types"

type SubscriptionsPageProps = {
  embedded?: boolean
  settingsAction?: ReactNode
}

function parseWorkspaceTab(raw: string | null, embedded = false): WorkspaceTab {
  if (raw === "schedule") return "schedule"
  if (!embedded && (raw === "candidates" || raw === "strategy" || raw === "sources" || raw === "hexpool")) {
    return raw
  }
  return "subs"
}

function isEngineConsoleTab(raw: string | null): raw is "candidates" | "strategy" | "sources" | "hexpool" {
  return raw === "candidates" || raw === "strategy" || raw === "sources" || raw === "hexpool"
}

export default function SubscriptionsPage({ embedded = false, settingsAction }: SubscriptionsPageProps = {}) {
  const { toast } = useToast()
  const navigate = useNavigate()
  const [searchParams, setSearchParams] = useSearchParams()
  const layoutCtx = useLayoutContext()

  const rawTabParam = searchParams.get("tab")
  const redirectEngineTab = embedded && isEngineConsoleTab(rawTabParam) ? rawTabParam : null
  const [activeTab, setActiveTabState] = useState<WorkspaceTab>(() => parseWorkspaceTab(rawTabParam, embedded))
  useEffect(() => {
    setActiveTabState(parseWorkspaceTab(rawTabParam, embedded))
  }, [embedded, rawTabParam])
  const setActiveTab = useCallback(
    (next: WorkspaceTab) => {
      setActiveTabState(next)
      setSearchParams(
        prev => {
          const nextParams = new URLSearchParams(prev)
          if (next === "subs") nextParams.delete("tab")
          else nextParams.set("tab", next)
          return nextParams
        },
        { replace: true },
      )
    },
    [setSearchParams],
  )
  const [healthExpanded, setHealthExpanded] = useState(false)
  const [discoverOpen, setDiscoverOpen] = useState(false)
  const [discoverMounted, setDiscoverMounted] = useState(false)
  const [searchDrawerMedia, setSearchDrawerMedia] = useState<DiscoverCard | null>(null)
  const [evalPrefill, setEvalPrefill] = useState<EvalPrefill | null>(null)
  const openDiscover = useCallback(() => {
    setDiscoverMounted(true)
    setDiscoverOpen(true)
  }, [])
  const [viewMode, handleViewModeChange] = useSyncedPreference<SubsViewMode>(
    "subs.viewMode",
    SUBS_VIEW_STORAGE_KEY,
    "poster",
    parseSubsViewMode,
  )

  const notify = useCallback((variant: "success" | "error", text: string) => {
    toast({ variant, text })
  }, [toast])

  const closeDiscover = useCallback(() => {
    setDiscoverOpen(false)
  }, [])

  const ws = useSubscriptionsWorkspace(activeTab, notify, closeDiscover)

  const rawFilterParam = searchParams.get("filter")
  const setStatusFilter = ws.setStatusFilter
  useEffect(() => {
    if (
      rawFilterParam === "all" ||
      rawFilterParam === "active" ||
      rawFilterParam === "waiting" ||
      rawFilterParam === "attention" ||
      rawFilterParam === "completed" ||
      rawFilterParam === "requests"
    ) {
      setStatusFilter(rawFilterParam)
    }
  }, [rawFilterParam, setStatusFilter])

  const openSubDetail = ws.detailState.openDetail
  const handleOpenSubDetail = useCallback((id: number) => {
    void openSubDetail(id)
  }, [openSubDetail])

  const cardSearchNow = ws.handleCardSearchNow
  const handleCardSearchNow = useCallback((sub: SubscriptionSummary) => {
    void cardSearchNow(sub)
  }, [cardSearchNow])

  const toggleSubPause = ws.togglePause
  const handleToggleSubPause = useCallback((sub: SubscriptionSummary) => {
    void toggleSubPause(sub)
  }, [toggleSubPause])

  if (redirectEngineTab) {
    const nextParams = new URLSearchParams(searchParams)
    nextParams.set("tab", redirectEngineTab)
    return <Navigate to={`/admin/sources?${nextParams.toString()}`} replace />
  }

  return (
    <div className={embedded ? "space-y-4 sm:space-y-5" : "space-y-4"}>
      {/* Header: Frameless Lux Cinema Style in Embedded Mode */}
      {embedded ? (
        <header className="flex flex-wrap items-center justify-between gap-x-3 gap-y-2.5">
          <div className="flex min-w-0 items-baseline gap-2.5">
            <h1 className="text-[26px] sm:text-[30px] font-extrabold tracking-[-0.032em] leading-none text-foreground">
              订阅
            </h1>
            {ws.subscriptions.length > 0 && (
              <span className="text-[12px] font-medium text-muted-foreground tabular-nums">
                {ws.subscriptions.length} 部
                {ws.triageStats.total > 0 ? ` · 入库 ${ws.triageStats.rate}%` : ""}
              </span>
            )}
          </div>

          <div className="order-last w-full md:order-none md:ml-auto md:w-auto">
            <SegmentedControl<WorkspaceTab>
              value={activeTab}
              onChange={setActiveTab}
              className="grid w-full grid-cols-2 md:inline-flex md:w-auto"
              options={[
                {
                  value: "subs",
                  label: (
                    <span className="inline-flex items-center gap-1.5">
                      追更列表
                      {ws.subscriptions.length > 0 && (
                        <span className="rounded-full bg-primary/12 px-1.5 text-[10.5px] font-semibold text-primary tabular-nums">
                          {ws.subscriptions.length}
                        </span>
                      )}
                    </span>
                  ),
                },
                {
                  value: "schedule",
                  label: (
                    <span className="inline-flex items-center gap-1">
                      <Calendar className="h-3.5 w-3.5" />
                      更新日历
                    </span>
                  ),
                },
              ]}
            />
          </div>

          <div className="flex shrink-0 items-center gap-2">
            {settingsAction}

            <Button
              size="sm"
              className="h-8 rounded-full px-3.5 text-xs font-semibold shadow-sm"
              onClick={openDiscover}
            >
              <Plus className="h-3.5 w-3.5" />
              订阅
            </Button>
          </div>
        </header>
      ) : (
        <header className="flex flex-wrap items-end justify-between gap-3 pb-4 border-b border-border">
          <div>
            <h1 className="hg-page-title shrink-0">资源订阅</h1>
            <p className="mt-1.5 text-[13.5px] text-muted-foreground">
              管理剧集与电影追更、更新日历、候选池、资源源与 HexPool 协作。
            </p>
          </div>

          <div className="flex shrink-0 items-center gap-2">
            <Button
              size="sm"
              className="h-8 rounded-full px-3.5 text-xs"
              onClick={openDiscover}
            >
              <Plus className="h-3.5 w-3.5" />
              订阅
            </Button>
            {settingsAction}
            {layoutCtx && (
              <div className="lg:hidden">
                <AccountMenu
                  profile={layoutCtx.profile}
                  avatarOnly
                  placement="bottom"
                  onOpenAccountSettings={() => navigate(hexRoute("/settings/general"))}
                />
              </div>
            )}
          </div>
        </header>
      )}

      {/* Compact Health Alert Strip only when degraded / unconfigured */}
      {ws.health && ws.health.status !== "ok" && (
        <div
          className={cn(
            "flex items-center justify-between gap-2 rounded-2xl border px-3.5 py-2 text-xs",
            ws.health.status === "error"
              ? "border-destructive/25 bg-destructive/8"
              : "border-warning/25 bg-warning/10",
          )}
        >
          <div className="flex items-center gap-2 min-w-0">
            {ws.health.status === "error" ? (
              <ShieldAlert className="h-3.5 w-3.5 text-rose-500 shrink-0" />
            ) : (
              <AlertTriangle className="h-3.5 w-3.5 text-amber-500 shrink-0" />
            )}
            <span className="truncate text-foreground/90">{ws.health.narrative}</span>
          </div>
          <Button variant="ghost" size="xs" className="shrink-0 h-6 rounded-full px-2.5" onClick={() => setHealthExpanded(true)}>
            查看体检
          </Button>
        </div>
      )}

      {/* Compact Paused Scheduler Alert only when paused */}
      {!ws.schedulerEnabled && (
        <div className="flex items-center justify-between gap-2 rounded-2xl border border-amber-500/30 bg-amber-500/10 px-3.5 py-2 text-xs">
          <div className="flex items-center gap-2 min-w-0 text-amber-700 dark:text-amber-300">
            <Pause className="h-3.5 w-3.5 shrink-0" />
            <span className="truncate">后台自动巡检已暂停，仅保留手动触发</span>
          </div>
          <Button
            variant="ghost"
            size="xs"
            className="shrink-0 h-6 rounded-full px-2.5 text-amber-700 dark:text-amber-300"
            disabled={ws.schedulerSaving}
            onClick={() => void ws.handleToggleScheduler(true)}
          >
            立即开启
          </Button>
        </div>
      )}

      {/* Sub-view Switcher (Standalone hex-web only; embedded mode integrates switcher into header) */}
      {!embedded && (
        <div className="flex items-center justify-between gap-2.5">
          <div className="min-w-0 max-w-full overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
            <SegmentedControl<WorkspaceTab>
              value={activeTab}
              onChange={setActiveTab}
              options={[
                {
                  value: "subs",
                  label: (
                    <span className="inline-flex items-center gap-1.5">
                      追更列表
                      <span className="rounded-full bg-primary/12 px-1.5 py-0.2 text-[10.5px] font-semibold text-primary tabular-nums">
                        {ws.subscriptions.length}
                      </span>
                    </span>
                  ),
                },
                {
                  value: "schedule",
                  label: (
                    <span className="inline-flex items-center gap-1">
                      <Calendar className="h-3.5 w-3.5" />
                      更新日历
                    </span>
                  ),
                },
                { value: "candidates" as const, label: "候选池" },
                {
                  value: "strategy" as const,
                  label: (
                    <span className="inline-flex items-center gap-1.5">
                      策略规则
                      <span className="rounded-full bg-secondary px-1.5 text-[10px] text-muted-foreground tabular-nums">
                        {ws.rules.length}
                      </span>
                    </span>
                  ),
                },
                { value: "sources" as const, label: "资源源" },
                { value: "hexpool" as const, label: "HexPool" },
              ]}
            />
          </div>

          {activeTab === "subs" && (
            <span className="hidden md:inline-flex shrink-0 items-center text-[11.5px] text-muted-foreground tabular-nums">
              入库 {ws.triageStats.fulfilled}/{ws.triageStats.total} ({ws.triageStats.rate}%)
            </span>
          )}
        </div>
      )}

      {activeTab === "schedule" && (
        <Suspense fallback={<TabPanelFallback />}>
          <SchedulePanel
            onOpenSubscription={id => void ws.detailState.openDetail(id)}
            onMetadataRefreshed={() => void ws.loadBase(true)}
            refreshSignal={ws.scheduleRefreshSignal}
          />
        </Suspense>
      )}

      {activeTab === "candidates" && (
        <Suspense fallback={<TabPanelFallback />}>
          <CandidatesPanel
            onDispatched={() => void ws.loadBase(true)}
            onEvaluateCandidate={(cand: ResourceCandidate) => {
              setEvalPrefill({
                title: cand.title,
                subtitle: cand.subtitle,
                source_kind: cand.source_kind,
                seq: Date.now(),
              })
              setActiveTab("strategy")
            }}
          />
        </Suspense>
      )}

      {activeTab === "strategy" && (
        <Suspense fallback={<TabPanelFallback />}>
          <StrategyAndEvalPanel
            rules={ws.rules}
            memory={ws.memory}
            onMemoryLoaded={ws.setMemory}
            onRulesChanged={() => ws.loadBase(true)}
            evalPrefill={evalPrefill}
            schedulerEnabled={ws.schedulerEnabled}
            schedulerSaving={ws.schedulerSaving}
            onToggleScheduler={checked => void ws.handleToggleScheduler(checked)}
          />
        </Suspense>
      )}

      {activeTab === "sources" && (
        <Suspense fallback={<TabPanelFallback />}>
          <SourcePluginsPanel
            tabBar={
              <p className="text-[13px] text-muted-foreground">
                管理 PanSou、TG、PT 与动漫资源源，拖拽调整搜片顺位。
              </p>
            }
            onChanged={() => void ws.loadBase(true)}
          />
        </Suspense>
      )}

      {activeTab === "hexpool" && (
        <Suspense fallback={<TabPanelFallback />}>
          <HexPoolPage onStatusChanged={() => void ws.loadBase(true)} />
        </Suspense>
      )}

      {activeTab === "subs" && (
        <div className="space-y-4">
          <SubscriptionsListToolbar
            triageStats={ws.triageStats}
            statusFilter={ws.statusFilter}
            onStatusFilterChange={ws.setStatusFilter}
            localQuery={ws.localQuery}
            onLocalQueryChange={ws.setLocalQuery}
            sortMode={ws.sortMode}
            onSortModeChange={ws.setSortMode}
            viewMode={viewMode}
            onViewModeChange={handleViewModeChange}
            batchMode={ws.batchMode}
            onToggleBatchMode={() => {
              ws.setBatchMode(v => !v)
              ws.setSelectedIds(new Set())
            }}
            selectedCount={ws.selectedIds.size}
            filteredCount={ws.filteredSubscriptions.length}
            batchWorking={ws.batchWorking}
            loading={ws.loading}
            onToggleSelectAll={() => {
              if (ws.selectedIds.size === ws.filteredSubscriptions.length) {
                ws.setSelectedIds(new Set())
              } else {
                ws.setSelectedIds(new Set(ws.filteredSubscriptions.map(s => s.id)))
              }
            }}
            onBatchAction={action => void ws.handleBatchAction(action)}
            onFinishBatch={() => {
              ws.setBatchMode(false)
              ws.setSelectedIds(new Set())
            }}
            onRefresh={() => {
              void ws.loadBase()
              if (ws.statusFilter === "requests") {
                ws.triggerRequestsRefresh()
              }
            }}
          />

          {ws.statusFilter === "requests" ? (
            <Suspense fallback={<TabPanelFallback />}>
              <MediaRequestsPosterGrid
                rules={ws.rules}
                viewMode={viewMode}
                localQuery={ws.localQuery}
                refreshSignal={ws.requestsRefreshSignal}
                onOpenSubscription={handleOpenSubDetail}
                onChanged={() => void ws.loadBase(true)}
              />
            </Suspense>
          ) : (
            <SubscriptionCardsGrid
              subscriptions={ws.filteredSubscriptions}
              totalCount={ws.subscriptions.length}
              loading={ws.loading}
              viewMode={viewMode}
              batchMode={ws.batchMode}
              selectedIds={ws.selectedIds}
              searchingIds={ws.searchingIds}
              storages={ws.storages}
              defaultStorageId={ws.defaultStorageId}
              onOpenDiscover={openDiscover}
              onOpenDetail={handleOpenSubDetail}
              onToggleSelect={ws.toggleSelectId}
              onSearchNow={handleCardSearchNow}
              onTogglePause={handleToggleSubPause}
              onRequestDelete={ws.setDeleteTarget}
            />
          )}
        </div>
      )}

      {/* Search & Subscribe Drawer */}
      {discoverMounted && (
        <Suspense fallback={null}>
          <DiscoverMediaDrawer
            open={discoverOpen}
            clearSignal={ws.discoverClearSignal}
            onClose={() => setDiscoverOpen(false)}
            onOpenSubscription={id => void ws.detailState.openDetail(id)}
            onPrepare={(kind, tmdbId) => void ws.openPrepare(kind, tmdbId)}
            onSearchResources={setSearchDrawerMedia}
            onError={msg => notify("error", msg)}
          />
        </Suspense>
      )}

      {/* Pre-flight Prepare & Create Dialog */}
      {ws.prepareOpen && (
        <Suspense fallback={null}>
          <PrepareSubscriptionDialog
            open={ws.prepareOpen}
            onOpenChange={ws.setPrepareOpen}
            preparing={ws.preparing}
            prepareData={ws.prepareData}
            rules={ws.rules}
            storages={ws.storages}
            availableSources={ws.availableSources}
            globalSourceOrder={ws.globalSourceOrder}
            submitting={ws.createSubmitting}
            onSubmit={ws.submitCreateSubscription}
          />
        </Suspense>
      )}

      {/* Unified Detail SlidePanel */}
      {ws.detailState.open && (
        <Suspense fallback={null}>
          <SubscriptionDetailDrawer
            open={ws.detailState.open}
            onClose={ws.detailState.closeDetail}
            loading={ws.detailState.loading}
            detail={ws.detailState.detail}
            activities={ws.detailState.activities}
            attempts={ws.detailState.attempts}
            rules={ws.rules}
            storages={ws.storages}
            defaultStorageId={ws.defaultStorageId}
            availableSources={ws.availableSources}
            globalSourceOrder={ws.globalSourceOrder}
            memory={ws.memory}
            searchingSub={
              ws.detailState.searchingSub ||
              Boolean(ws.detailState.detail && ws.searchingIds.has(ws.detailState.detail.id))
            }
            grabbingWantedId={ws.detailState.grabbingWantedId}
            reselectingWantedId={ws.detailState.reselectingWantedId}
            restoringDeletionId={ws.detailState.restoringDeletionId}
            savingPolicy={ws.detailState.savingPolicy}
            onSearchNow={ws.detailState.handleSearchNow}
            onTogglePause={ws.togglePause}
            onRequestDelete={sub => ws.setDeleteTarget({ id: sub.id, title: sub.title })}
            onEpisodeFloor={ws.detailState.handleEpisodeFloor}
            onGrabWanted={ws.detailState.handleGrabWanted}
            onReselectWanted={ws.detailState.handleReselectWanted}
            onRestoreDeletion={ws.detailState.handleRestoreDeletion}
            onSavePolicy={ws.detailState.handleSavePolicy}
          />
        </Suspense>
      )}

      {/* Active Multi-Source Resource Search SlidePanel */}
      {Boolean(searchDrawerMedia) && (
        <Suspense fallback={null}>
          <MediaResourceSearchDrawer
            media={searchDrawerMedia}
            open={Boolean(searchDrawerMedia)}
            onClose={() => setSearchDrawerMedia(null)}
          />
        </Suspense>
      )}

      {/* Health Check Detail Modal */}
      {healthExpanded && (
        <Suspense fallback={null}>
          <SubscriptionHealthDialog
            open={healthExpanded}
            health={ws.health}
            okCount={ws.healthOkCount}
            onOpenChange={setHealthExpanded}
            onNavigateFix={fixSection => {
              if (fixSection === "sources") {
                setHealthExpanded(false)
                if (embedded) {
                  navigate("/admin/sources?tab=sources")
                } else {
                  setActiveTab("sources")
                }
              } else if (fixSection === "downloaders") {
                navigate(hexRoute("/downloaders?tab=config"))
              } else if (fixSection === "account") {
                navigate(hexRoute("/storage"))
              } else {
                navigate(hexRoute("/settings/general"))
              }
            }}
          />
        </Suspense>
      )}

      {/* Safe Delete Confirmation Dialog */}
      {Boolean(ws.deleteTarget) && (
        <Suspense fallback={null}>
          <DeleteSubscriptionDialog
            target={ws.deleteTarget}
            deleting={ws.deleting}
            onClose={() => ws.setDeleteTarget(null)}
            onConfirm={() => void ws.confirmDeleteSub()}
          />
        </Suspense>
      )}
    </div>
  )
}
