import {
  ArrowDownUp,
  FolderInput,
  Pause,
  Play,
  Radio,
  Replace,
  Search,
  ShieldCheck,
  SlidersHorizontal,
  Tag,
  Trash2,
  X,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import {
  ALL_VALUE,
  EMPTY_VALUE,
  type DownloaderTaskSummary,
  type SortField,
  type StatusFilter,
} from "./consoleTypes"

type FilterBarProps = {
  summary: DownloaderTaskSummary
  isQB: boolean
  statusFilter: StatusFilter
  searchQuery: string
  categoryFilter: string
  tagFilter: string
  trackerFilter: string
  sortField: SortField
  sortDir: "asc" | "desc"
  onStatusFilterChange: (next: StatusFilter) => void
  onSearchQueryChange: (next: string) => void
  onCategoryFilterChange: (next: string) => void
  onTagFilterChange: (next: string) => void
  onTrackerFilterChange: (next: string) => void
  onSortFieldChange: (next: SortField) => void
  onToggleSortDir: () => void
  onResetFilters: () => void
}

export function TorrentFilterBar({
  summary,
  isQB,
  statusFilter,
  searchQuery,
  categoryFilter,
  tagFilter,
  trackerFilter,
  sortField,
  sortDir,
  onStatusFilterChange,
  onSearchQueryChange,
  onCategoryFilterChange,
  onTagFilterChange,
  onTrackerFilterChange,
  onSortFieldChange,
  onToggleSortDir,
  onResetFilters,
}: FilterBarProps) {
  const statusTabs: Array<{ id: StatusFilter; label: string; count: number; danger?: boolean }> = [
    { id: "all", label: "全部", count: summary.counts.all },
    { id: "downloading", label: "下载中", count: summary.counts.downloading },
    { id: "seeding", label: "做种中", count: summary.counts.seeding },
    { id: "active", label: "活跃传输", count: summary.counts.active },
    { id: "paused", label: "已暂停", count: summary.counts.paused },
    { id: "queue", label: "校验/队列", count: summary.counts.queue },
    { id: "error", label: "异常", count: summary.counts.error, danger: summary.counts.error > 0 },
  ]

  const hasActiveFilters =
    statusFilter !== "all" ||
    searchQuery.trim() !== "" ||
    categoryFilter !== ALL_VALUE ||
    tagFilter !== ALL_VALUE ||
    trackerFilter !== ALL_VALUE

  return (
    <Card className="p-3.5 space-y-3">
      <div className="flex flex-wrap items-center gap-1.5">
        {statusTabs.map(st => {
          const active = statusFilter === st.id
          return (
            <button
              key={st.id}
              type="button"
              onClick={() => onStatusFilterChange(st.id)}
              className={cn(
                "inline-flex items-center gap-1.5 rounded-full px-3 py-1 text-xs font-medium transition-all cursor-pointer",
                active
                  ? "bg-primary text-primary-foreground shadow-xs"
                  : st.danger
                    ? "bg-destructive/10 text-destructive hover:bg-destructive/18"
                    : "bg-secondary/80 text-muted-foreground hover:bg-secondary hover:text-foreground",
              )}
            >
              <span>{st.label}</span>
              <span
                className={cn(
                  "font-mono text-[10.5px] tabular-nums",
                  active ? "opacity-90" : "opacity-75",
                )}
              >
                {st.count}
              </span>
            </button>
          )
        })}
        {hasActiveFilters && (
          <button
            type="button"
            onClick={onResetFilters}
            className="ml-auto inline-flex items-center gap-1 rounded-full px-2.5 py-1 text-[11.5px] text-muted-foreground hover:text-foreground cursor-pointer"
          >
            <X className="h-3 w-3" />
            重置筛选
          </button>
        )}
      </div>

      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center">
        <div className="relative w-full min-w-0 sm:min-w-[200px] sm:flex-1">
          <Search className="pointer-events-none absolute left-3 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            value={searchQuery}
            onChange={e => onSearchQueryChange(e.target.value)}
            placeholder="搜索种子名称、Hash、保存路径、标签或 Tracker..."
            className="h-9 pl-8.5 pr-8 text-xs"
          />
          {searchQuery && (
            <button
              type="button"
              onClick={() => onSearchQueryChange("")}
              className="absolute right-2.5 top-1/2 -translate-y-1/2 text-muted-foreground hover:text-foreground cursor-pointer"
              aria-label="清空搜索"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          )}
        </div>

        <div className="grid grid-cols-2 gap-2 sm:flex sm:flex-wrap sm:items-center">
          {isQB && (
            <Select value={categoryFilter} onValueChange={onCategoryFilterChange}>
              <SelectTrigger className="h-9 w-full sm:w-[136px] text-xs">
                <SelectValue placeholder="全部分类" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ALL_VALUE}>全部分类</SelectItem>
                <SelectItem value={EMPTY_VALUE}>未分类</SelectItem>
                {summary.categories.map(cat => (
                  <SelectItem key={cat} value={cat}>{cat}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}

          {summary.tags.length > 0 && (
            <Select value={tagFilter} onValueChange={onTagFilterChange}>
              <SelectTrigger className="h-9 w-full sm:w-[132px] text-xs">
                <SelectValue placeholder="全部标签" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ALL_VALUE}>全部标签</SelectItem>
                <SelectItem value={EMPTY_VALUE}>无标签</SelectItem>
                {summary.tags.map(tg => (
                  <SelectItem key={tg} value={tg}>{tg}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}

          {summary.trackers.length > 0 && (
            <Select value={trackerFilter} onValueChange={onTrackerFilterChange}>
              <SelectTrigger className="h-9 w-full sm:w-[156px] text-xs">
                <SelectValue placeholder="全部站点" />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ALL_VALUE}>全部 Tracker</SelectItem>
                {summary.trackers.map(host => (
                  <SelectItem key={host} value={host}>{host}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}

          <div className="flex min-w-0 items-center gap-1">
            <Select value={sortField} onValueChange={v => onSortFieldChange(v as SortField)}>
              <SelectTrigger className="h-9 min-w-0 flex-1 sm:w-[122px] sm:flex-none text-xs">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="added">添加时间</SelectItem>
                <SelectItem value="queue">队列顺序</SelectItem>
                <SelectItem value="dlspeed">下载速度</SelectItem>
                <SelectItem value="upspeed">上传速度</SelectItem>
                <SelectItem value="progress">完成进度</SelectItem>
                <SelectItem value="size">文件体积</SelectItem>
                <SelectItem value="ratio">分享率</SelectItem>
                <SelectItem value="seeding_time">做种时长</SelectItem>
                <SelectItem value="name">种子名称</SelectItem>
                <SelectItem value="state">任务状态</SelectItem>
              </SelectContent>
            </Select>
            <Button
              size="icon-sm"
              variant="outline"
              className="h-9 w-9 shrink-0"
              onClick={onToggleSortDir}
              title={sortDir === "desc" ? "当前降序，点击切换升序" : "当前升序，点击切换降序"}
            >
              <ArrowDownUp className="h-3.5 w-3.5" />
            </Button>
          </div>
        </div>
      </div>
    </Card>
  )
}

type BatchBarProps = {
  selectedCount: number
  filteredCount: number
  isQB: boolean
  busy: boolean
  onSelectAllFiltered: () => void
  onClearSelection: () => void
  onBatchAction: (kind: "pause" | "resume" | "recheck" | "reannounce") => void
  onOpenMove: () => void
  onOpenOrganize: () => void
  onOpenStrategy: () => void
  onOpenReplaceTracker: () => void
  onOpenDelete: () => void
}

export function TorrentBatchActionBar({
  selectedCount,
  filteredCount,
  isQB,
  busy,
  onSelectAllFiltered,
  onClearSelection,
  onBatchAction,
  onOpenMove,
  onOpenOrganize,
  onOpenStrategy,
  onOpenReplaceTracker,
  onOpenDelete,
}: BatchBarProps) {
  if (selectedCount === 0) return null
  return (
    <div className="hg-glass sticky top-2 z-20 flex flex-wrap items-center justify-between gap-2 rounded-2xl border border-primary/35 px-3.5 py-2.5 shadow-[var(--hg-shadow-elevated)]">
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <Badge variant="primary" className="font-mono">
          已选 {selectedCount} 项
        </Badge>
        {selectedCount < filteredCount && (
          <button
            type="button"
            onClick={onSelectAllFiltered}
            className="text-primary hover:underline cursor-pointer"
          >
            全选筛选结果 ({filteredCount})
          </button>
        )}
        <button
          type="button"
          onClick={onClearSelection}
          className="text-muted-foreground hover:text-foreground cursor-pointer"
        >
          清空选择
        </button>
      </div>

      <div className="flex w-full items-center gap-1.5 overflow-x-auto no-scrollbar pb-0.5 sm:w-auto sm:flex-wrap sm:overflow-visible sm:pb-0">
        <Button size="xs" variant="outline" disabled={busy} onClick={() => onBatchAction("resume")}>
          <Play className="mr-1 h-3 w-3" />
          开始
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={() => onBatchAction("pause")}>
          <Pause className="mr-1 h-3 w-3" />
          暂停
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={() => onBatchAction("recheck")}>
          <ShieldCheck className="mr-1 h-3 w-3" />
          校验
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={() => onBatchAction("reannounce")}>
          <Radio className="mr-1 h-3 w-3" />
          汇报
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={onOpenMove}>
          <FolderInput className="mr-1 h-3 w-3" />
          移动
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={onOpenOrganize}>
          <Tag className="mr-1 h-3 w-3" />
          {isQB ? "分类/标签" : "标签"}
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={onOpenStrategy}>
          <SlidersHorizontal className="mr-1 h-3 w-3" />
          策略/队列
        </Button>
        <Button size="xs" variant="outline" disabled={busy} onClick={onOpenReplaceTracker}>
          <Replace className="mr-1 h-3 w-3" />
          替换 Tracker
        </Button>
        <Button size="xs" variant="destructive" disabled={busy} onClick={onOpenDelete}>
          <Trash2 className="mr-1 h-3 w-3" />
          删除
        </Button>
      </div>
    </div>
  )
}
