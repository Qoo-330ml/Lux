import { useCallback, useEffect, useMemo, useState } from "react"
import { Dialog, DialogContent } from "@/components/ui/dialog"
import { Pagination } from "@/components/ui/pagination"
import { useToast } from "@/lib/toast"
import { cn, copyText } from "@/lib/utils"
import {
  DEFAULT_LOG_SEARCH_DAYS,
  LOG_PAGE_SIZE,
  buildLogViewModel,
  getLogDomainChannels,
  groupEntriesByDay,
  normalizeCategory,
  orderEntriesForDisplay,
  type LogDensity,
  type LogDomainChannelId,
  type LogSortOrder,
} from "./logsView"
import { EvidenceInspectorBody } from "./logs/LogEvidenceInspector"
import LogFilterHeader, {
  type ActiveLogChannelId,
  type AuditChannelConfig,
} from "./logs/LogFilterHeader"
import LogTimelineList from "./logs/LogTimelineList"
import {
  LogClearConfirmDialog,
  LogToolsDialog,
  type HostLogExportConfig,
} from "./logs/LogToolsDialogs"
import {
  DENSITY_STORAGE_KEY,
  entryRowKey,
  readStoredDensity,
  readStoredSort,
  useLogsStream,
  type LevelScope,
} from "./logs/useLogsStream"

export type { ActiveLogChannelId, AuditChannelConfig, HostLogExportConfig }

export interface LogsPageProps {
  embedded?: boolean
  initialChannel?: ActiveLogChannelId
  auditChannel?: AuditChannelConfig
  hostLogExport?: HostLogExportConfig
}

export default function LogsPage({
  embedded = false,
  initialChannel = "all",
  auditChannel,
  hostLogExport,
}: LogsPageProps = {}) {
  const { toast } = useToast()

  const [levelScope, setLevelScope] = useState<LevelScope>("")
  const [activeChannelId, setActiveChannelId] = useState<ActiveLogChannelId>(initialChannel)
  const [subCategory, setSubCategory] = useState("")
  const [search, setSearch] = useState("")
  const [searchDays, setSearchDays] = useState(DEFAULT_LOG_SEARCH_DAYS)
  const [sortOrder, setSortOrder] = useState<LogSortOrder>(readStoredSort)
  const [density, setDensity] = useState<LogDensity>(readStoredDensity)
  const [fullscreen, setFullscreen] = useState(false)
  const [toolsDialogOpen, setToolsDialogOpen] = useState(false)
  const [clearDialogOpen, setClearDialogOpen] = useState(false)

  useEffect(() => {
    setActiveChannelId(initialChannel)
    setSubCategory("")
  }, [initialChannel])

  const isAudit = activeChannelId === "audit" && Boolean(auditChannel)
  const channelId: LogDomainChannelId = activeChannelId === "audit" ? "all" : activeChannelId

  const [selectedKey, setSelectedKey] = useState<string | null>(null)
  const [isDesktop, setIsDesktop] = useState<boolean>(() =>
    typeof window !== "undefined" ? window.innerWidth >= 1024 : true,
  )
  const [rawJsonOpenKey, setRawJsonOpenKey] = useState<string | null>(null)
  const [copiedKey, setCopiedKey] = useState<string | null>(null)

  const clearSelection = useCallback(() => setSelectedKey(null), [])
  const handleCleared = useCallback(() => {
    setClearDialogOpen(false)
    setToolsDialogOpen(false)
  }, [])

  const {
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
  } = useLogsStream({
    embedded,
    enabled: !isAudit,
    levelScope,
    channelId,
    subCategory,
    search,
    searchDays,
    sortOrder,
    onClearSelection: clearSelection,
    onCleared: handleCleared,
  })

  useEffect(() => {
    try {
      localStorage.setItem(DENSITY_STORAGE_KEY, density)
    } catch {
      // ignore
    }
  }, [density])

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return
    const mq = window.matchMedia("(min-width: 1024px)")
    const onChange = () => setIsDesktop(mq.matches)
    onChange()
    mq.addEventListener("change", onChange)
    return () => mq.removeEventListener("change", onChange)
  }, [])

  const renderedEntries = useMemo(
    () => orderEntriesForDisplay(entries, sortOrder),
    [entries, sortOrder],
  )

  const dayGroups = useMemo(() => groupEntriesByDay(renderedEntries), [renderedEntries])

  const selectedIndex = useMemo(() => {
    if (!selectedKey) return -1
    return renderedEntries.findIndex(e => entryRowKey(e) === selectedKey)
  }, [renderedEntries, selectedKey])

  const selectedEntry = selectedIndex >= 0 ? renderedEntries[selectedIndex] : null
  const selectedVm = useMemo(
    () => (selectedEntry ? buildLogViewModel(selectedEntry) : null),
    [selectedEntry],
  )

  // 键盘导航：↑ / ↓ 切换检视条目，Esc 关闭检视台或退出全屏
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null
      const inEditable =
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.tagName === "SELECT" ||
          target.isContentEditable)

      if (e.key === "Escape") {
        if (selectedKey) {
          setSelectedKey(null)
        } else if (fullscreen) {
          setFullscreen(false)
        }
        return
      }
      if (inEditable || isAudit || !selectedKey || renderedEntries.length === 0) return
      if (e.key === "ArrowDown" && selectedIndex >= 0 && selectedIndex < renderedEntries.length - 1) {
        e.preventDefault()
        setSelectedKey(entryRowKey(renderedEntries[selectedIndex + 1]))
      } else if (e.key === "ArrowUp" && selectedIndex > 0) {
        e.preventDefault()
        setSelectedKey(entryRowKey(renderedEntries[selectedIndex - 1]))
      }
    }
    window.addEventListener("keydown", onKeyDown)
    return () => window.removeEventListener("keydown", onKeyDown)
  }, [fullscreen, isAudit, selectedKey, selectedIndex, renderedEntries])

  const applyInstantSearch = useCallback((value: string) => {
    setSearch(value.trim())
  }, [])

  const handleCopy = useCallback(async (key: string, text: string) => {
    try {
      await copyText(text)
      setCopiedKey(key)
      setTimeout(() => setCopiedKey(prev => (prev === key ? null : prev)), 1800)
      toast({ text: "已复制到剪贴板", variant: "success" })
    } catch {
      toast({ text: "复制失败", variant: "error" })
    }
  }, [toast])

  const handleSelectEntry = useCallback((rowKey: string) => {
    setSelectedKey(prev => (prev === rowKey ? null : rowKey))
  }, [])

  const handleCopyEntry = useCallback((rowKey: string, text: string) => {
    void handleCopy(rowKey, text)
  }, [handleCopy])

  const domainChannels = useMemo(() => getLogDomainChannels(embedded), [embedded])

  const activeChannel = useMemo(
    () => domainChannels.find(c => c.id === channelId) || domainChannels[0],
    [domainChannels, channelId],
  )

  const knownCategories = useMemo(
    () =>
      new Set(
        (categories.length > 0 ? categories : entries.map(e => e.category))
          .filter(Boolean)
          .map(normalizeCategory),
      ),
    [categories, entries],
  )

  const channelSubCategories = useMemo(() => {
    if (isAudit || activeChannel.categories.length <= 1) return []
    const present = activeChannel.categories.filter(c => knownCategories.has(c))
    return present.length > 0 ? present : activeChannel.categories
  }, [isAudit, activeChannel, knownCategories])

  const hasActiveFilters = Boolean(levelScope || channelId !== "all" || subCategory || search)

  const resetAllFilters = useCallback(() => {
    setLevelScope("")
    setActiveChannelId("all")
    setSubCategory("")
    setSearch("")
    setSearchDays(DEFAULT_LOG_SEARCH_DAYS)
  }, [])

  const problemCount = (levelCounts.error || 0) + (levelCounts.warn || 0)
  const rangeStart = total === 0 ? 0 : (page - 1) * LOG_PAGE_SIZE + 1
  const rangeEnd = total === 0 ? 0 : Math.min(page * LOG_PAGE_SIZE, total)

  return (
    <div
      className={cn(
        "flex flex-col gap-3",
        fullscreen && "fixed inset-0 z-[1010] bg-background p-4 sm:p-5",
      )}
    >
      <LogFilterHeader
        embedded={embedded}
        channels={domainChannels}
        activeChannelId={activeChannelId}
        auditChannel={auditChannel}
        page={page}
        paused={paused}
        debug115Enabled={debug115Enabled}
        total={total}
        fullscreen={fullscreen}
        levelScope={levelScope}
        problemCount={problemCount}
        search={search}
        searchDays={searchDays}
        hasActiveFilters={hasActiveFilters}
        subCategory={subCategory}
        channelSubCategories={channelSubCategories}
        onBackToLive={() => void navigateToPage(1)}
        onTogglePause={() => {
          if (paused && page > 1) {
            void navigateToPage(1)
          } else {
            setPaused(!paused)
          }
        }}
        onToggleFullscreen={() => setFullscreen(prev => !prev)}
        onOpenTools={() => setToolsDialogOpen(true)}
        onChangeLevelScope={setLevelScope}
        onChangeSearch={applyInstantSearch}
        onChangeSearchDays={setSearchDays}
        onResetAllFilters={resetAllFilters}
        onSelectChannel={nextChannel => {
          setActiveChannelId(nextChannel)
          setSubCategory("")
          if (nextChannel === "audit") {
            setSelectedKey(null)
          }
        }}
        onToggleSubCategory={cat => setSubCategory(prev => (prev === cat ? "" : cat))}
      />

      {isAudit && auditChannel ? (
        <div className="hg-inset-group p-3 sm:p-4">
          {auditChannel.renderBody()}
        </div>
      ) : (
        <>
          {/* 主工作区：按天分组的活动时间线 + 桌面端右侧证据检视台 */}
          <div
            className={cn(
              "grid min-h-0 flex-1 grid-cols-1 gap-3",
              selectedEntry && "lg:grid-cols-[minmax(0,1fr)_390px] xl:grid-cols-[minmax(0,1fr)_440px]",
            )}
          >
            <LogTimelineList
              containerRef={containerRef}
              entriesCount={entries.length}
              pendingCount={pendingEntries.length}
              dayGroups={dayGroups}
              sortOrder={sortOrder}
              density={density}
              fullscreen={fullscreen}
              hasActiveFilters={hasActiveFilters}
              search={search}
              selectedKey={selectedKey}
              copiedKey={copiedKey}
              onScroll={handleScroll}
              onFlushPending={flushPendingEntries}
              onSelectEntry={handleSelectEntry}
              onCopyEntry={handleCopyEntry}
            />

            {/* 桌面端右侧常驻证据检视台 */}
            {isDesktop && selectedEntry && selectedVm && selectedKey && (
              <aside
                className={cn(
                  "hg-inset-group hidden min-h-0 flex-col overflow-hidden lg:flex",
                  fullscreen ? "h-full" : "h-[calc(100vh-328px)] min-h-[380px]",
                )}
              >
                <EvidenceInspectorBody
                  entry={selectedEntry}
                  vm={selectedVm}
                  rowKey={selectedKey}
                  search={search}
                  rawJsonOpen={rawJsonOpenKey === selectedKey}
                  copiedKey={copiedKey}
                  hasPrev={selectedIndex > 0}
                  hasNext={selectedIndex >= 0 && selectedIndex < renderedEntries.length - 1}
                  onPrev={() => setSelectedKey(entryRowKey(renderedEntries[selectedIndex - 1]))}
                  onNext={() => setSelectedKey(entryRowKey(renderedEntries[selectedIndex + 1]))}
                  onClose={() => setSelectedKey(null)}
                  onToggleRawJson={() =>
                    setRawJsonOpenKey(prev => (prev === selectedKey ? null : selectedKey))
                  }
                  onSearchValue={val => applyInstantSearch(val)}
                  onCopy={(k, v) => void handleCopy(k, v)}
                />
              </aside>
            )}
          </div>

          {/* 移动端证据检视弹窗 */}
          <Dialog
            open={Boolean(selectedEntry && !isDesktop)}
            onOpenChange={open => {
              if (!open) setSelectedKey(null)
            }}
          >
            <DialogContent hideClose className="flex max-h-[85dvh] max-w-lg flex-col overflow-hidden p-0 lg:hidden">
              {selectedEntry && selectedVm && selectedKey && (
                <EvidenceInspectorBody
                  entry={selectedEntry}
                  vm={selectedVm}
                  rowKey={selectedKey}
                  search={search}
                  rawJsonOpen={rawJsonOpenKey === selectedKey}
                  copiedKey={copiedKey}
                  hasPrev={selectedIndex > 0}
                  hasNext={selectedIndex >= 0 && selectedIndex < renderedEntries.length - 1}
                  onPrev={() => setSelectedKey(entryRowKey(renderedEntries[selectedIndex - 1]))}
                  onNext={() => setSelectedKey(entryRowKey(renderedEntries[selectedIndex + 1]))}
                  onClose={() => setSelectedKey(null)}
                  onToggleRawJson={() =>
                    setRawJsonOpenKey(prev => (prev === selectedKey ? null : selectedKey))
                  }
                  onSearchValue={val => {
                    applyInstantSearch(val)
                    setSelectedKey(null)
                  }}
                  onCopy={(k, v) => void handleCopy(k, v)}
                />
              )}
            </DialogContent>
          </Dialog>

          {/* 底栏：条数范围与分页 */}
          <div className="flex flex-wrap items-center justify-between gap-3 text-xs text-muted-foreground">
            <div className="flex flex-wrap items-center gap-x-2 tabular-nums">
              {total > 0 ? (
                <span>
                  第 {rangeStart.toLocaleString()} - {rangeEnd.toLocaleString()} 条，共 {total.toLocaleString()} 条
                </span>
              ) : (
                <span>共 0 条记录</span>
              )}
              {search && <span className="opacity-75">· 搜索范围近 {searchDays} 天</span>}
              {selectedEntry && (
                <span className="hidden opacity-65 lg:inline">· 键盘 ↑ / ↓ 切换条目，Esc 关闭检视台</span>
              )}
            </div>

            {totalPages > 1 && (
              <Pagination
                page={page}
                totalPages={totalPages}
                totalItems={total}
                onPageChange={navigateToPage}
                showFirst
              />
            )}
          </div>
        </>
      )}

      <LogToolsDialog
        open={toolsDialogOpen}
        sortOrder={sortOrder}
        density={density}
        debug115Enabled={debug115Enabled}
        exporting={exporting}
        hostLogExport={hostLogExport}
        onOpenChange={setToolsDialogOpen}
        onChangeSortOrder={next => {
          setSortOrder(next)
          requestAnimationFrame(() => scrollToLiveEdge(next))
        }}
        onChangeDensity={setDensity}
        onToggleDebug115={next => void setDebug115(next)}
        onExport={fmt => void handleExport(fmt)}
        onRequestClear={() => {
          setToolsDialogOpen(false)
          setClearDialogOpen(true)
        }}
      />

      <LogClearConfirmDialog
        open={clearDialogOpen}
        total={total}
        clearing={clearing}
        onOpenChange={setClearDialogOpen}
        onConfirm={() => void handleClearConfirm()}
      />
    </div>
  )
}
