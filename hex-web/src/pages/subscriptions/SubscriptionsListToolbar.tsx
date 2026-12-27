import {
  CheckSquare,
  LayoutGrid,
  Pause,
  Play,
  RefreshCw,
  Rows3,
  Zap,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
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
  return (
    <>
      {/* Single-Row Scrollable Status Pills + Unified Compact Toolbar */}
      <div className="flex flex-col gap-2 lg:flex-row lg:items-center lg:justify-between">
        <div className="flex flex-nowrap items-center gap-1.5 overflow-x-auto pb-0.5 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden">
          {[
            { key: "all" as const, label: "全部", count: triageStats.allCount },
            { key: "active" as const, label: "追更中", count: triageStats.active, dot: "bg-emerald-500" },
            {
              key: "waiting" as const,
              label: "等待/洗版",
              count: triageStats.waitingSubs,
              dot: "bg-sky-500",
              hint: triageStats.earliestEta ? formatCountdown(triageStats.earliestEta) : undefined,
            },
            {
              key: "attention" as const,
              label: "有缺口",
              count: triageStats.attentionSubs,
              dot: "bg-amber-500",
              hint: triageStats.missingUnits > 0 ? `缺 ${triageStats.missingUnits}` : undefined,
            },
            { key: "completed" as const, label: "已收齐", count: triageStats.completed },
          ].map(item => {
            const active = statusFilter === item.key
            return (
              <button
                key={item.key}
                type="button"
                onClick={() => onStatusFilterChange(item.key)}
                title={item.hint}
                className={cn(
                  "inline-flex h-8 shrink-0 whitespace-nowrap items-center gap-1.5 rounded-full border px-3 text-xs font-medium transition-all cursor-pointer tabular-nums",
                  active
                    ? "border-primary bg-primary/10 text-primary"
                    : "border-border bg-card text-muted-foreground hover:border-[var(--hg-hairline-strong)] hover:text-foreground",
                )}
              >
                {item.dot && <span className={cn("h-1.5 w-1.5 rounded-full", item.dot)} />}
                <span>{item.label}</span>
                <span className={cn("text-[11px] font-semibold", active ? "text-primary" : "text-foreground/80")}>
                  {item.count}
                </span>
              </button>
            )
          })}
        </div>

        <div className="flex w-full flex-col gap-2 sm:flex-row sm:items-center sm:gap-1.5 lg:w-auto">
          <Input
            className="h-8 w-full min-w-0 sm:flex-1 lg:w-44 lg:flex-none text-xs"
            placeholder="筛选已订阅..."
            value={localQuery}
            onChange={e => onLocalQueryChange(e.target.value)}
          />
          <div className="flex items-center justify-between gap-1.5 sm:justify-end">
            <select
              className="h-8 min-w-0 flex-1 sm:flex-none shrink-0 rounded-[10px] border border-transparent bg-secondary px-2.5 text-xs font-medium text-foreground outline-none transition-colors hover:bg-[var(--color-surface-hover)] focus:border-primary"
              value={sortMode}
              onChange={e => onSortModeChange(e.target.value as SortMode)}
            >
              <option value="updated">最近活跃</option>
              <option value="missing">缺口优先</option>
              <option value="progress">完成度</option>
            </select>
            <div className="flex shrink-0 items-center gap-1.5">
              <div
                data-ui-slot="segmented-control"
                className="inline-flex h-8 shrink-0 items-center rounded-[10px] bg-secondary p-[3px] gap-0.5"
                role="group"
                aria-label="视图切换"
              >
                <button
                  type="button"
                  onClick={() => onViewModeChange("poster")}
                  className={cn(
                    "inline-flex h-[26px] items-center gap-1 rounded-[7px] px-2 text-[11.5px] font-medium transition-all cursor-pointer",
                    viewMode === "poster"
                      ? "bg-white dark:bg-[#3a3a3c] text-foreground shadow-[0_1px_3px_rgba(0,0,0,0.12)]"
                      : "text-muted-foreground hover:text-foreground",
                  )}
                  title="海报墙视图"
                >
                  <LayoutGrid className="h-3.5 w-3.5" />
                </button>
                <button
                  type="button"
                  onClick={() => onViewModeChange("card")}
                  className={cn(
                    "inline-flex h-[26px] items-center gap-1 rounded-[7px] px-2 text-[11.5px] font-medium transition-all cursor-pointer",
                    viewMode === "card"
                      ? "bg-white dark:bg-[#3a3a3c] text-foreground shadow-[0_1px_3px_rgba(0,0,0,0.12)]"
                      : "text-muted-foreground hover:text-foreground",
                  )}
                  title="详情卡视图"
                >
                  <Rows3 className="h-3.5 w-3.5" />
                </button>
              </div>
              <Button
                variant={batchMode ? "default" : "outline"}
                size="icon-sm"
                className="h-8 w-8 shrink-0"
                onClick={onToggleBatchMode}
                title={batchMode ? "退出批量操作" : "批量操作"}
                aria-label={batchMode ? "退出批量操作" : "批量操作"}
              >
                <CheckSquare className="h-3.5 w-3.5" />
              </Button>
              <Button
                variant="ghost"
                size="icon-sm"
                className="h-8 w-8 shrink-0"
                onClick={onRefresh}
                disabled={loading}
                title="刷新订阅状态"
                aria-label="刷新订阅状态"
              >
                <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
              </Button>
            </div>
          </div>
        </div>
      </div>

      {/* Batch Selection Bar */}
      {batchMode && (
        <div className="hg-glass flex flex-wrap items-center justify-between gap-2 rounded-[16px] border border-primary/35 px-4 py-2.5 text-xs text-foreground shadow-[var(--hg-shadow-elevated)]">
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
              disabled={batchWorking || selectedCount === 0}
              onClick={() => onBatchAction("search")}
            >
              <Zap className="h-3 w-3" />
              批量搜源
            </Button>
            <Button
              size="xs"
              variant="outline"
              disabled={batchWorking || selectedCount === 0}
              onClick={() => onBatchAction("pause")}
            >
              <Pause className="h-3 w-3" />
              批量暂停
            </Button>
            <Button
              size="xs"
              variant="outline"
              disabled={batchWorking || selectedCount === 0}
              onClick={() => onBatchAction("resume")}
            >
              <Play className="h-3 w-3" />
              批量恢复
            </Button>
            <Button size="xs" variant="ghost" onClick={onFinishBatch}>
              完成
            </Button>
          </div>
        </div>
      )}
    </>
  )
}
