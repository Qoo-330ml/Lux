import { useEffect, useRef, useState } from "react"
import {
  Check,
  CheckSquare,
  LayoutGrid,
  Pause,
  Play,
  RefreshCw,
  Rows3,
  Search,
  SlidersHorizontal,
  X,
  Zap,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { formatCountdown } from "./constants"
import type {
  SortMode,
  SubsViewMode,
  TriageFilter,
  TriageStats,
} from "./useSubscriptionsWorkspace"

type SubscriptionsListToolbarProps = {
  triageStats: TriageStats
  statusFilter: TriageFilter
  onStatusFilterChange: (next: TriageFilter) => void
  localQuery: string
  onLocalQueryChange: (next: string) => void
  sortMode: SortMode
  onSortModeChange: (next: SortMode) => void
  viewMode: SubsViewMode
  onViewModeChange: (next: SubsViewMode) => void
  batchMode: boolean
  onToggleBatchMode: () => void
  selectedCount: number
  filteredCount: number
  batchWorking: boolean
  loading: boolean
  onToggleSelectAll: () => void
  onBatchAction: (action: "search" | "pause" | "resume") => void
  onFinishBatch: () => void
  onRefresh: () => void
}

const SORT_OPTIONS: Array<{ value: SortMode; label: string }> = [
  { value: "updated", label: "最近活跃" },
  { value: "missing", label: "缺口优先" },
  { value: "progress", label: "完成度" },
]

export function SubscriptionsListToolbar({
  triageStats,
  statusFilter,
  onStatusFilterChange,
  localQuery,
  onLocalQueryChange,
  sortMode,
  onSortModeChange,
  viewMode,
  onViewModeChange,
  batchMode,
  onToggleBatchMode,
  selectedCount,
  filteredCount,
  batchWorking,
  loading,
  onToggleSelectAll,
  onBatchAction,
  onFinishBatch,
  onRefresh,
}: SubscriptionsListToolbarProps) {
  const [searchOpen, setSearchOpen] = useState(Boolean(localQuery))
  const [optionsOpen, setOptionsOpen] = useState(false)
  const searchInputRef = useRef<HTMLInputElement>(null)
  const optionsMenuRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (localQuery && !searchOpen) {
      setSearchOpen(true)
    }
  }, [localQuery, searchOpen])

  useEffect(() => {
    if (searchOpen) {
      searchInputRef.current?.focus()
    }
  }, [searchOpen])

  useEffect(() => {
    if (!optionsOpen) return
    const handlePointerDown = (event: MouseEvent) => {
      if (optionsMenuRef.current && !optionsMenuRef.current.contains(event.target as Node)) {
        setOptionsOpen(false)
      }
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOptionsOpen(false)
    }
    document.addEventListener("mousedown", handlePointerDown)
    document.addEventListener("keydown", handleKeyDown)
    return () => {
      document.removeEventListener("mousedown", handlePointerDown)
      document.removeEventListener("keydown", handleKeyDown)
    }
  }, [optionsOpen])

  const allFilterItems: Array<{
    key: TriageFilter
    label: string
    count: number
    dot?: string
    hint?: string
    alwaysShow?: boolean
  }> = [
    { key: "all", label: "全部", count: triageStats.allCount, alwaysShow: true },
    { key: "active", label: "追更中", count: triageStats.active, dot: "bg-emerald-500", alwaysShow: true },
    {
      key: "waiting",
      label: "等待/洗版",
      count: triageStats.waitingSubs,
      dot: "bg-sky-500",
      hint: triageStats.earliestEta ? formatCountdown(triageStats.earliestEta) : undefined,
    },
    {
      key: "attention",
      label: "有缺口",
      count: triageStats.attentionSubs,
      dot: "bg-amber-500",
      hint: triageStats.missingUnits > 0 ? `缺 ${triageStats.missingUnits}` : undefined,
    },
    { key: "completed", label: "已收齐", count: triageStats.completed },
    {
      key: "requests",
      label: "求片",
      count: triageStats.pendingRequests,
      dot: "bg-rose-500",
      hint: triageStats.pendingRequests > 0 ? `${triageStats.pendingRequests} 条待审核` : "查看用户求片海报墙",
      alwaysShow: true,
    },
  ]

  // Only show secondary filter pills when relevant (count > 0 or currently active)
  const visibleFilters = allFilterItems.filter(
    item => item.alwaysShow || item.count > 0 || statusFilter === item.key,
  )

  const hasCustomOptions = sortMode !== "updated" || viewMode !== "poster" || batchMode

  return (
    <div className="space-y-2.5">
      {/* Single Sleek Filter + Utility Row */}
      <div className="flex items-center justify-between gap-2">
        {/* Borderless Soft Status Pills */}
        <div
          className="flex min-w-0 flex-1 flex-nowrap items-center gap-1.5 overflow-x-auto py-0.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
          role="tablist"
          aria-label="订阅状态筛选"
        >
          {visibleFilters.map(item => {
            const active = statusFilter === item.key
            return (
              <button
                key={item.key}
                type="button"
                role="tab"
                aria-selected={active}
                onClick={() => onStatusFilterChange(item.key)}
                title={item.hint}
                className={cn(
                  "inline-flex h-8 shrink-0 whitespace-nowrap items-center gap-1.5 rounded-full px-3 text-[12.5px] font-medium transition-all duration-150 cursor-pointer tabular-nums",
                  active
                    ? "bg-foreground text-background font-semibold shadow-sm"
                    : "bg-secondary/75 text-muted-foreground hover:bg-secondary hover:text-foreground",
                )}
              >
                {item.dot && !active && <span className={cn("h-1.5 w-1.5 rounded-full", item.dot)} />}
                <span>{item.label}</span>
                {item.count > 0 && (
                  <span
                    className={cn(
                      "text-[11px]",
                      active ? "opacity-75 font-semibold" : "text-muted-foreground/80",
                    )}
                  >
                    {item.count}
                  </span>
                )}
              </button>
            )
          })}
        </div>

        {/* Minimalist 3-Icon Utility Cluster */}
        <div className="relative flex shrink-0 items-center gap-1.5">
          {/* Desktop Inline Expandable Search / Mobile Toggle */}
          <button
            type="button"
            onClick={() => {
              if (searchOpen && !localQuery) {
                setSearchOpen(false)
              } else {
                setSearchOpen(true)
              }
            }}
            aria-label="筛选已订阅片名"
            aria-expanded={searchOpen}
            title="筛选已订阅"
            className={cn(
              "inline-flex h-8 w-8 items-center justify-center rounded-full transition-colors cursor-pointer",
              searchOpen || localQuery
                ? "bg-foreground text-background"
                : "bg-secondary/75 text-muted-foreground hover:bg-secondary hover:text-foreground",
            )}
          >
            <Search className="h-3.5 w-3.5" />
          </button>

          {/* Display / Sort / Batch Popover Trigger */}
          <div ref={optionsMenuRef} className="relative">
            <button
              type="button"
              onClick={() => setOptionsOpen(v => !v)}
              aria-label="排序与视图选项"
              aria-expanded={optionsOpen}
              aria-haspopup="menu"
              title="排序、视图与批量管理"
              className={cn(
                "relative inline-flex h-8 w-8 items-center justify-center rounded-full transition-colors cursor-pointer",
                optionsOpen || hasCustomOptions
                  ? "bg-foreground text-background"
                  : "bg-secondary/75 text-muted-foreground hover:bg-secondary hover:text-foreground",
              )}
            >
              <SlidersHorizontal className="h-3.5 w-3.5" />
              {hasCustomOptions && !optionsOpen && (
                <span className="absolute right-1.5 top-1.5 h-1.5 w-1.5 rounded-full bg-primary" />
              )}
            </button>

            {optionsOpen && (
              <div
                role="menu"
                aria-label="展示与整理选项"
                className="hg-glass absolute right-0 top-10 z-40 w-56 origin-top-right rounded-2xl border border-border/80 p-2 shadow-[var(--hg-shadow-elevated)] space-y-2"
              >
                {/* View Mode */}
                <div className="px-2 pt-1">
                  <div className="mb-1.5 text-[11px] font-semibold text-muted-foreground">展示方式</div>
                  <div className="grid grid-cols-2 gap-1 rounded-xl bg-secondary/80 p-1">
                    <button
                      type="button"
                      onClick={() => onViewModeChange("poster")}
                      className={cn(
                        "inline-flex h-7 items-center justify-center gap-1.5 rounded-lg text-[12px] font-medium transition-all cursor-pointer",
                        viewMode === "poster"
                          ? "bg-background text-foreground shadow-sm font-semibold"
                          : "text-muted-foreground hover:text-foreground",
                      )}
                    >
                      <LayoutGrid className="h-3.5 w-3.5" />
                      海报墙
                    </button>
                    <button
                      type="button"
                      onClick={() => onViewModeChange("card")}
                      className={cn(
                        "inline-flex h-7 items-center justify-center gap-1.5 rounded-lg text-[12px] font-medium transition-all cursor-pointer",
                        viewMode === "card"
                          ? "bg-background text-foreground shadow-sm font-semibold"
                          : "text-muted-foreground hover:text-foreground",
                      )}
                    >
                      <Rows3 className="h-3.5 w-3.5" />
                      详情卡
                    </button>
                  </div>
                </div>

                {/* Sort */}
                <div className="border-t border-border/60 pt-2">
                  <div className="mb-1 px-2 text-[11px] font-semibold text-muted-foreground">排序方式</div>
                  <div className="space-y-0.5">
                    {SORT_OPTIONS.map(option => {
                      const active = sortMode === option.value
                      return (
                        <button
                          key={option.value}
                          type="button"
                          role="menuitemradio"
                          aria-checked={active}
                          onClick={() => {
                            onSortModeChange(option.value)
                            setOptionsOpen(false)
                          }}
                          className={cn(
                            "flex w-full items-center justify-between rounded-xl px-2.5 py-1.5 text-[12.5px] transition-colors cursor-pointer",
                            active
                              ? "bg-primary/12 font-semibold text-foreground"
                              : "text-foreground/80 hover:bg-secondary/70",
                          )}
                        >
                          <span>{option.label}</span>
                          {active && <Check className="h-3.5 w-3.5 text-primary" />}
                        </button>
                      )
                    })}
                  </div>
                </div>

                {/* Batch Action Entry */}
                <div className="border-t border-border/60 pt-1.5">
                  <button
                    type="button"
                    role="menuitem"
                    onClick={() => {
                      onToggleBatchMode()
                      setOptionsOpen(false)
                    }}
                    className={cn(
                      "flex w-full items-center gap-2 rounded-xl px-2.5 py-1.5 text-[12.5px] font-medium transition-colors cursor-pointer",
                      batchMode
                        ? "bg-primary/12 text-primary font-semibold"
                        : "text-foreground/85 hover:bg-secondary/70",
                    )}
                  >
                    <CheckSquare className="h-3.5 w-3.5" />
                    <span>{batchMode ? "退出批量操作" : "批量操作"}</span>
                  </button>
                </div>
              </div>
            )}
          </div>

          {/* Refresh */}
          <button
            type="button"
            onClick={onRefresh}
            disabled={loading}
            title="刷新订阅状态"
            aria-label="刷新订阅状态"
            className="inline-flex h-8 w-8 items-center justify-center rounded-full bg-secondary/75 text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground disabled:opacity-50 cursor-pointer"
          >
            <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
          </button>
        </div>
      </div>

      {/* On-Demand Compact Search Bar */}
      {searchOpen && (
        <div className="relative flex items-center">
          <Search className="pointer-events-none absolute left-3 h-3.5 w-3.5 text-muted-foreground" />
          <input
            ref={searchInputRef}
            type="text"
            value={localQuery}
            onChange={e => onLocalQueryChange(e.target.value)}
            placeholder={
              statusFilter === "requests" ? "搜索求片片名、TMDB ID 或申请人..." : "搜索已订阅的电影或剧集..."
            }
            className="h-9 w-full rounded-full border border-border/70 bg-secondary/55 pl-9 pr-9 text-[13px] text-foreground placeholder:text-muted-foreground/80 outline-none transition-colors focus:border-primary/45 focus:bg-card"
          />
          <button
            type="button"
            aria-label="关闭筛选搜索"
            onClick={() => {
              onLocalQueryChange("")
              setSearchOpen(false)
            }}
            className="absolute right-2 inline-flex h-6 w-6 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground cursor-pointer"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      )}

      {/* Batch Selection Bar */}
      {batchMode && statusFilter !== "requests" && (
        <div className="hg-glass flex flex-wrap items-center justify-between gap-2 rounded-2xl border border-primary/30 px-4 py-2.5 text-xs text-foreground shadow-[var(--hg-shadow-elevated)]">
          <div className="flex items-center gap-3">
            <span className="font-semibold text-primary">已选择 {selectedCount} 部订阅</span>
            <button
              type="button"
              className="font-medium text-muted-foreground underline underline-offset-2 hover:text-foreground cursor-pointer"
              onClick={onToggleSelectAll}
            >
              {selectedCount === filteredCount ? "取消全选" : "全选当前列表"}
            </button>
          </div>
          <div className="flex flex-wrap items-center gap-1.5">
            <Button
              size="xs"
              variant="default"
              className="rounded-full"
              disabled={batchWorking || selectedCount === 0}
              onClick={() => onBatchAction("search")}
            >
              <Zap className="h-3 w-3" />
              批量搜源
            </Button>
            <Button
              size="xs"
              variant="outline"
              className="rounded-full"
              disabled={batchWorking || selectedCount === 0}
              onClick={() => onBatchAction("pause")}
            >
              <Pause className="h-3 w-3" />
              批量暂停
            </Button>
            <Button
              size="xs"
              variant="outline"
              className="rounded-full"
              disabled={batchWorking || selectedCount === 0}
              onClick={() => onBatchAction("resume")}
            >
              <Play className="h-3 w-3" />
              批量恢复
            </Button>
            <Button size="xs" variant="ghost" className="rounded-full" onClick={onFinishBatch}>
              完成
            </Button>
          </div>
        </div>
      )}
    </div>
  )
}
