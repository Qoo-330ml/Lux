import { memo } from "react"
import {
  CheckSquare,
  ChevronRight,
  Loader2,
  Pause,
  Play,
  Plus,
  Square,
  Trash2,
} from "lucide-react"
import { cn } from "@/lib/utils"
import { useIsDesktop } from "@/lib/useMediaQuery"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card } from "@/components/ui/card"
import { EmptyState } from "@/components/ui/empty-state"
import { Pagination } from "@/components/ui/pagination"
import type { DownloaderTask } from "@/pages/subscriptions/types"
import {
  extractTrackerHost,
  formatBytes,
  formatDuration,
  formatETA,
  formatSpeed,
  getTaskStateMeta,
  isTaskPaused,
} from "./utils"

type TorrentTaskRowProps = {
  task: DownloaderTask
  checked: boolean
  busy: boolean
  isDesktop: boolean
  deferred: boolean
  onInspect: (infoHash: string) => void
  onToggleSelectOne: (infoHash: string) => void
  onTogglePause: (task: DownloaderTask) => void
  onRequestDelete: (task: DownloaderTask) => void
}

const TorrentTaskRow = memo(function TorrentTaskRow({
  task,
  checked,
  busy,
  isDesktop,
  deferred,
  onInspect,
  onToggleSelectOne,
  onTogglePause,
  onRequestDelete,
}: TorrentTaskRowProps) {
  const meta = getTaskStateMeta(task.state)
  const paused = isTaskPaused(task)
  const pct = Math.min(100, Math.max(0, (task.progress || 0) * 100))
  const trackerHost = extractTrackerHost(task.tracker)

  return (
    <div
      onClick={() => onInspect(task.info_hash)}
      className={cn(
        "group cursor-pointer px-4 py-3 transition-colors hover:bg-[var(--color-surface-hover)]",
        deferred && "hg-cv-row",
        checked && "bg-[var(--color-surface-active)]/55",
      )}
    >
      {isDesktop ? (
        <div className="grid grid-cols-[36px_minmax(0,2.4fr)_150px_115px_135px_125px_112px] items-center gap-3">
          <button
            type="button"
            onClick={e => {
              e.stopPropagation()
              onToggleSelectOne(task.info_hash)
            }}
            className="flex h-5 w-5 items-center justify-center text-muted-foreground hover:text-primary cursor-pointer"
          >
            {checked ? <CheckSquare className="h-4 w-4 text-primary" /> : <Square className="h-4 w-4 opacity-70" />}
          </button>

          <div className="min-w-0 space-y-1">
            <div className="flex items-center gap-1.5">
              <span className={cn("h-2 w-2 shrink-0 rounded-full", meta.dotClass)} />
              <span className="truncate text-[13px] font-medium text-foreground group-hover:text-primary transition-colors">
                {task.name}
              </span>
            </div>
            <div className="flex flex-wrap items-center gap-1.5 text-[11px] text-muted-foreground">
              {typeof task.queue_position === "number" && task.queue_position > 0 && (
                <span className="rounded-md bg-secondary/70 px-1.5 py-0.2 font-mono text-[10px]">
                  #{task.queue_position}
                </span>
              )}
              {task.force_start && (
                <span className="rounded-md bg-amber-500/15 px-1.5 py-0.2 text-[10px] font-medium text-amber-600 dark:text-amber-400">
                  强开
                </span>
              )}
              {task.sequential_download && (
                <span className="rounded-md bg-sky-500/15 px-1.5 py-0.2 text-[10px] font-medium text-sky-600 dark:text-sky-400">
                  顺序
                </span>
              )}
              {task.category && (
                <span className="rounded-md bg-secondary px-1.5 py-0.2 text-[10.5px] font-medium text-foreground/80">
                  {task.category}
                </span>
              )}
              {(task.tags || []).slice(0, 3).map(tg => (
                <span
                  key={tg}
                  className="rounded-md border border-border bg-background/60 px-1.5 py-0.2 text-[10.5px]"
                >
                  #{tg}
                </span>
              ))}
              {(task.tags?.length || 0) > 3 && (
                <span className="text-[10.5px]">+{(task.tags?.length || 0) - 3}</span>
              )}
              {trackerHost && <span className="truncate max-w-[160px] opacity-80">{trackerHost}</span>}
              <span className="truncate max-w-[220px] font-mono opacity-65">{task.save_path}</span>
            </div>
            {task.error_message && (
              <div className="truncate text-[11px] text-destructive">{task.error_message}</div>
            )}
          </div>

          <div className="space-y-1.5">
            <div className="flex items-center justify-between gap-1.5">
              <Badge variant={meta.badgeVariant} className="px-1.5 py-0 text-[10px]">
                {meta.label}
              </Badge>
              <span className="font-mono text-[11.5px] font-medium tabular-nums">{pct.toFixed(1)}%</span>
            </div>
            <div className="h-1.5 w-full overflow-hidden rounded-full bg-secondary">
              <div className={cn("h-full rounded-full transition-all", meta.barClass)} style={{ width: `${pct}%` }} />
            </div>
            {task.eta && task.eta > 0 && task.eta < 8640000 ? (
              <div className="text-[10.5px] text-muted-foreground tabular-nums">剩余 {formatETA(task.eta)}</div>
            ) : null}
          </div>

          <div className="text-right font-mono text-xs tabular-nums">
            <div className="font-medium text-foreground">{formatBytes(task.total_size)}</div>
            <div className="text-[10.5px] text-muted-foreground">已下 {formatBytes(task.downloaded_bytes)}</div>
          </div>

          <div className="text-right font-mono text-xs tabular-nums">
            <div className={task.download_speed > 0 ? "font-medium text-primary" : "text-muted-foreground/70"}>
              ↓ {formatSpeed(task.download_speed)}
            </div>
            <div className={task.upload_speed > 0 ? "text-[11px] font-medium text-emerald-600 dark:text-emerald-400" : "text-[11px] text-muted-foreground/70"}>
              ↑ {formatSpeed(task.upload_speed)}
            </div>
          </div>

          <div className="text-right font-mono text-xs tabular-nums">
            <div className="font-medium text-foreground">{(task.ratio || 0).toFixed(2)}</div>
            <div className="text-[10.5px] text-muted-foreground">{formatDuration(task.seeding_time_sec)}</div>
          </div>

          <div className="flex items-center justify-end gap-1" onClick={e => e.stopPropagation()}>
            <Button
              size="icon-sm"
              variant="ghost"
              className="h-7.5 w-7.5"
              disabled={busy}
              onClick={() => onTogglePause(task)}
              title={paused ? "开始/恢复" : "暂停"}
            >
              {paused ? <Play className="h-3.5 w-3.5 text-primary" /> : <Pause className="h-3.5 w-3.5" />}
            </Button>
            <Button
              size="icon-sm"
              variant="ghost"
              className="h-7.5 w-7.5 text-muted-foreground hover:text-destructive"
              disabled={busy}
              onClick={() => onRequestDelete(task)}
              title="删除任务"
            >
              <Trash2 className="h-3.5 w-3.5" />
            </Button>
            <Button
              size="icon-sm"
              variant="ghost"
              className="h-7.5 w-7.5 text-muted-foreground group-hover:text-foreground"
              onClick={() => onInspect(task.info_hash)}
              title="查看详情与文件"
            >
              <ChevronRight className="h-4 w-4" />
            </Button>
          </div>
        </div>
      ) : (
        <div className="space-y-2">
          <div className="flex items-start gap-2.5">
            <button
              type="button"
              onClick={e => {
                e.stopPropagation()
                onToggleSelectOne(task.info_hash)
              }}
              className="mt-0.5 shrink-0 text-muted-foreground"
            >
              {checked ? <CheckSquare className="h-4 w-4 text-primary" /> : <Square className="h-4 w-4" />}
            </button>
            <div className="min-w-0 flex-1 space-y-1">
              <div className="line-clamp-2 break-all text-[13px] font-medium text-foreground">
                {task.name}
              </div>
              <div className="flex w-full items-center gap-1.5 overflow-x-auto no-scrollbar pb-0.5 sm:w-auto sm:flex-wrap sm:overflow-visible sm:pb-0">
                <Badge variant={meta.badgeVariant} className="px-1.5 py-0 text-[10px]">
                  {meta.label}
                </Badge>
                <span className="font-mono text-[11px] font-medium tabular-nums">{pct.toFixed(1)}%</span>
                {task.category && (
                  <span className="rounded bg-secondary px-1.5 py-0.2 text-[10px]">{task.category}</span>
                )}
                {trackerHost && (
                  <span className="truncate max-w-[140px] text-[10.5px] text-muted-foreground">{trackerHost}</span>
                )}
              </div>
            </div>
            <div className="flex shrink-0 items-center gap-0.5" onClick={e => e.stopPropagation()}>
              <Button
                size="icon-sm"
                variant="ghost"
                className="h-7 w-7"
                onClick={() => onTogglePause(task)}
              >
                {paused ? <Play className="h-3.5 w-3.5 text-primary" /> : <Pause className="h-3.5 w-3.5" />}
              </Button>
              <Button
                size="icon-sm"
                variant="ghost"
                className="h-7 w-7 text-muted-foreground hover:text-destructive"
                onClick={() => onRequestDelete(task)}
              >
                <Trash2 className="h-3.5 w-3.5" />
              </Button>
            </div>
          </div>

          <div className="h-1.5 w-full overflow-hidden rounded-full bg-secondary">
            <div className={cn("h-full rounded-full", meta.barClass)} style={{ width: `${pct}%` }} />
          </div>

          <div className="flex flex-wrap items-center justify-between gap-2 font-mono text-[11px] text-muted-foreground tabular-nums">
            <span>
              {formatBytes(task.downloaded_bytes)} / {formatBytes(task.total_size)} · 率 {(task.ratio || 0).toFixed(2)}
            </span>
            <span>
              ↓ {formatSpeed(task.download_speed)} · ↑ {formatSpeed(task.upload_speed)}
            </span>
          </div>
        </div>
      )}
    </div>
  )
})

type Props = {
  instanceName: string
  totalTasksCount: number
  filteredCount: number
  pageTasks: DownloaderTask[]
  loadingTasks: boolean
  selectedHashes: Set<string>
  allPageSelected: boolean
  busy: boolean
  page: number
  totalPages: number
  pageSize: number
  onPageChange: (page: number) => void
  onPageSizeChange: (size: number) => void
  onToggleSelectPage: () => void
  onToggleSelectOne: (hash: string) => void
  onInspect: (hash: string) => void
  onTogglePause: (task: DownloaderTask) => void
  onRequestDelete: (task: DownloaderTask) => void
  onOpenAdd: () => void
  onResetFilters: () => void
}

const TorrentTaskList = memo(function TorrentTaskList({
  instanceName,
  totalTasksCount,
  filteredCount,
  pageTasks,
  loadingTasks,
  selectedHashes,
  allPageSelected,
  busy,
  page,
  totalPages,
  pageSize,
  onPageChange,
  onPageSizeChange,
  onToggleSelectPage,
  onToggleSelectOne,
  onInspect,
  onTogglePause,
  onRequestDelete,
  onOpenAdd,
  onResetFilters,
}: Props) {
  const isDesktop = useIsDesktop()
  return (
    <Card className="overflow-hidden">
      {/* Desktop Table Header */}
      <div className="hidden md:grid md:grid-cols-[36px_minmax(0,2.4fr)_150px_115px_135px_125px_112px] items-center gap-3 border-b border-border bg-secondary/45 px-4 py-2.5 text-[11.5px] font-medium text-muted-foreground">
        <button
          type="button"
          onClick={onToggleSelectPage}
          className="flex h-5 w-5 items-center justify-center text-muted-foreground hover:text-primary cursor-pointer"
          title={allPageSelected ? "取消全选当前页" : "全选当前页"}
        >
          {allPageSelected ? <CheckSquare className="h-4 w-4 text-primary" /> : <Square className="h-4 w-4" />}
        </button>
        <div>种子任务（筛选 {filteredCount} / 总计 {totalTasksCount}）</div>
        <div>状态 / 进度</div>
        <div className="text-right">大小</div>
        <div className="text-right">下载 / 上传速率</div>
        <div className="text-right">分享率 / 做种</div>
        <div className="text-right">操作</div>
      </div>

      {loadingTasks && totalTasksCount === 0 ? (
        <div className="flex flex-col items-center justify-center gap-2 py-16 text-xs text-muted-foreground">
          <Loader2 className="h-5 w-5 animate-spin text-primary" />
          <span>正在从「{instanceName}」拉取任务列表...</span>
        </div>
      ) : pageTasks.length === 0 ? (
        <div className="p-10">
          <EmptyState
            title={totalTasksCount === 0 ? "当前下载器没有任务" : "没有匹配当前筛选条件的种子"}
            description={
              totalTasksCount === 0
                ? "点击右上角「添加任务」投递磁力链接或 .torrent 文件"
                : "尝试切换状态分组、清空搜索关键字或重置筛选条件"
            }
          >
            {totalTasksCount === 0 ? (
              <Button size="sm" onClick={onOpenAdd}>
                <Plus className="mr-1.5 h-3.5 w-3.5" />
                添加任务
              </Button>
            ) : (
              <Button size="sm" variant="outline" onClick={onResetFilters}>
                重置筛选
              </Button>
            )}
          </EmptyState>
        </div>
      ) : (
        <div className="divide-y divide-border">
          {pageTasks.map((task, index) => (
            <TorrentTaskRow
              key={task.info_hash}
              task={task}
              checked={selectedHashes.has(task.info_hash)}
              busy={busy}
              isDesktop={isDesktop}
              deferred={index >= 14}
              onInspect={onInspect}
              onToggleSelectOne={onToggleSelectOne}
              onTogglePause={onTogglePause}
              onRequestDelete={onRequestDelete}
            />
          ))}
        </div>
      )}

      {/* Pagination */}
      {filteredCount > 0 && (
        <div className="border-t border-border px-4 pb-3.5">
          <Pagination
            page={page}
            totalPages={totalPages}
            totalItems={filteredCount}
            pageSize={pageSize}
            pageSizeOptions={[25, 50, 100]}
            onPageChange={onPageChange}
            onPageSizeChange={size => {
              onPageSizeChange(size)
              onPageChange(1)
            }}
          />
        </div>
      )}
    </Card>
  )
})

export default TorrentTaskList
