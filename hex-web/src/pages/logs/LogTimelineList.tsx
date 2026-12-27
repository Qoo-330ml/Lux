import { memo, type RefObject } from "react"
import { Activity, ArrowDown, ArrowRight, ArrowUp, Check, ChevronRight, Copy } from "lucide-react"
import { EmptyState } from "@/components/ui/empty-state"
import { cn } from "@/lib/utils"
import {
  buildLogViewModel,
  formatEntryForCopy,
  formatShortPathFlow,
  formatTimelineTimeDisplay,
  getCategoryStyle,
  normalizeLogLevel,
  type LogDensity,
  type LogEntry,
  type LogSortOrder,
} from "../logsView"
import { HighlightText } from "./LogEvidenceInspector"
import { levelVisuals, pillToneClass } from "./logVisuals"
import { entryRowKey } from "./useLogsStream"

interface LogDayGroup {
  key: string
  label: string
  entries: LogEntry[]
}

interface LogTimelineRowProps {
  entry: LogEntry
  rowKey: string
  density: LogDensity
  search: string
  isSelected: boolean
  isCopied: boolean
  deferred: boolean
  onSelectEntry: (rowKey: string) => void
  onCopyEntry: (rowKey: string, text: string) => void
}

const LogTimelineRow = memo(function LogTimelineRow({
  entry,
  rowKey,
  density,
  search,
  isSelected,
  isCopied,
  deferred,
  onSelectEntry,
  onCopyEntry,
}: LogTimelineRowProps) {
  const levelKey = normalizeLogLevel(entry.level)
  const lv = levelVisuals[levelKey]
  const cc = getCategoryStyle(entry.category)
  const vm = buildLogViewModel(entry)
  const shortFlow = formatShortPathFlow(vm.flow)
  const visiblePills = shortFlow ? vm.inlinePills.slice(0, 1) : vm.inlinePills.slice(0, 2)
  const timeDisplay = formatTimelineTimeDisplay(entry.time)

  return (
    <div
      role="button"
      tabIndex={0}
      onClick={() => onSelectEntry(rowKey)}
      onKeyDown={e => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault()
          onSelectEntry(rowKey)
        }
      }}
      className={cn(
        "group relative flex cursor-pointer items-start gap-3 px-4 transition-colors select-text",
        density === "compact" ? "py-2.5" : "py-3.5",
        deferred && "hg-cv-row",
        isSelected
          ? "bg-primary/[0.08] ring-1 ring-primary/25 ring-inset"
          : lv.rowTint,
      )}
    >
      {/* 左侧时间线状态节点 */}
      <div className="relative flex flex-col items-center pt-1.5">
        <span
          className={cn(
            "h-2.5 w-2.5 shrink-0 rounded-full ring-4",
            lv.dot,
            lv.dotRing,
          )}
        />
      </div>

      {/* 事件正文与语义摘要 */}
      <div className="min-w-0 flex-1 space-y-1.5">
        <div className="flex items-start justify-between gap-2.5">
          <div
            className={cn(
              "min-w-0 flex-1 break-words leading-snug",
              density === "compact" ? "text-[13px]" : "text-[13.5px]",
              vm.evidenceCount > 0 ? "font-medium" : "font-normal",
              lv.headline,
            )}
          >
            <HighlightText text={vm.summary} query={search} />
          </div>

          <div className="flex shrink-0 items-center gap-1.5 pt-0.5">
            <span
              className="font-mono text-[11px] text-muted-foreground tabular-nums"
              title={timeDisplay.title}
            >
              {timeDisplay.clock}
            </span>
            <button
              type="button"
              onClick={e => {
                e.stopPropagation()
                onCopyEntry(rowKey, formatEntryForCopy(entry))
              }}
              className="hidden rounded-md p-1 text-muted-foreground opacity-0 transition-opacity group-hover:opacity-100 hover:bg-muted hover:text-foreground focus:opacity-100 sm:inline-flex"
              title="复制叙事日志"
              aria-label="复制叙事日志"
            >
              {isCopied ? (
                <Check className="h-3.5 w-3.5 text-success" />
              ) : (
                <Copy className="h-3.5 w-3.5" />
              )}
            </button>
            <ChevronRight
              className={cn(
                "h-3.5 w-3.5 text-muted-foreground/50 transition-transform",
                isSelected && "translate-x-0.5 text-primary",
              )}
            />
          </div>
        </div>

        {/* 次行元信息：分类微标 + 路径流向 + 语义指标 */}
        <div className="flex flex-wrap items-center gap-1.5">
          <span
            className={cn(
              "inline-flex items-center rounded-md border px-1.5 py-0 text-[10.5px] leading-4 font-medium",
              cc.color,
            )}
            title={entry.category}
          >
            {cc.label}
          </span>

          {shortFlow && (
            <span
              className="inline-flex max-w-full items-center gap-1 truncate rounded-md bg-secondary/75 px-1.5 py-0 font-mono text-[10.5px] leading-4 text-muted-foreground sm:max-w-[260px]"
              title={`${vm.flow?.from || ""} ➔ ${vm.flow?.to || ""}`}
            >
              <ArrowRight className="h-2.5 w-2.5 shrink-0 opacity-70" />
              <span className="truncate">
                <HighlightText text={shortFlow} query={search} />
              </span>
            </span>
          )}

          {visiblePills.map((pill, pi) => (
            <span
              key={`${pill.label}-${pi}`}
              className={cn(
                "inline-flex max-w-full items-baseline gap-1 truncate rounded-md px-1.5 py-0 text-[10.5px] leading-4 sm:max-w-[200px]",
                pillToneClass(pill.tone),
              )}
              title={`${pill.label}: ${pill.value}`}
            >
              <span className="shrink-0 opacity-75">{pill.label}</span>
              <span className={cn("truncate", pill.mono && "font-mono")}>
                <HighlightText text={pill.value} query={search} />
              </span>
            </span>
          ))}
        </div>
      </div>
    </div>
  )
})

interface LogTimelineListProps {
  containerRef: RefObject<HTMLDivElement | null>
  entriesCount: number
  pendingCount: number
  dayGroups: LogDayGroup[]
  sortOrder: LogSortOrder
  density: LogDensity
  fullscreen: boolean
  hasActiveFilters: boolean
  search: string
  selectedKey: string | null
  copiedKey: string | null
  onScroll: () => void
  onFlushPending: () => void
  onSelectEntry: (rowKey: string) => void
  onCopyEntry: (rowKey: string, text: string) => void
}

const LogTimelineList = memo(function LogTimelineList({
  containerRef,
  entriesCount,
  pendingCount,
  dayGroups,
  sortOrder,
  density,
  fullscreen,
  hasActiveFilters,
  search,
  selectedKey,
  copiedKey,
  onScroll,
  onFlushPending,
  onSelectEntry,
  onCopyEntry,
}: LogTimelineListProps) {
  return (
    <div className="hg-inset-group relative flex min-h-0 flex-col overflow-hidden">
      {/* 未读提醒条 */}
      {pendingCount > 0 && (
        <div className="pointer-events-none absolute inset-x-0 top-3 z-20 flex justify-center">
          <button
            type="button"
            onClick={onFlushPending}
            className="hg-glass pointer-events-auto inline-flex cursor-pointer items-center gap-1.5 rounded-full border border-primary/35 px-3.5 py-1.5 text-xs font-medium text-primary shadow-[var(--hg-shadow-elevated)] transition-transform hover:scale-[1.02]"
          >
            {sortOrder === "newest" ? (
              <ArrowUp className="h-3 w-3" />
            ) : (
              <ArrowDown className="h-3 w-3" />
            )}
            有 {pendingCount} 条新动态 · 回到最新
          </button>
        </div>
      )}

      <div
        ref={containerRef}
        onScroll={onScroll}
        className={cn(
          "overflow-y-auto [-webkit-overflow-scrolling:touch]",
          fullscreen
            ? "flex-1"
            : "h-[calc(100dvh-370px)] min-h-[320px] sm:h-[calc(100vh-328px)] sm:min-h-[380px]",
        )}
      >
        {entriesCount === 0 ? (
          <EmptyState
            className="m-4 py-16"
            icon={<Activity />}
            title={hasActiveFilters ? "当前筛选下没有活动记录" : "暂无活动记录"}
            description={
              hasActiveFilters
                ? "可以切换频道、放宽搜索天数，或点击「重置」查看全部动态"
                : "系统开始运行后，媒体整理、STRM、播放与订阅事件将按时间线实时呈现"
            }
          />
        ) : (
          <div>
            {(() => {
              let globalIndex = 0
              return dayGroups.map(group => (
                <section key={group.key}>
                  {/* 吸顶日期分组头 */}
                  <div className="hg-glass sticky top-0 z-10 flex items-center justify-between border-y border-border/70 px-4 py-1.5 text-[11px] font-semibold text-muted-foreground first:border-t-0">
                    <span>{group.label}</span>
                    <span className="rounded-full bg-secondary/80 px-2 py-0.5 font-mono text-[10px] font-medium tabular-nums">
                      {group.entries.length} 条
                    </span>
                  </div>

                  {/* 该日事件时间线 */}
                  <div className="divide-y divide-border/45">
                    {group.entries.map(entry => {
                      const rowKey = entryRowKey(entry)
                      const deferred = globalIndex >= 14
                      globalIndex += 1
                      return (
                        <LogTimelineRow
                          key={rowKey}
                          entry={entry}
                          rowKey={rowKey}
                          density={density}
                          search={search}
                          isSelected={selectedKey === rowKey}
                          isCopied={copiedKey === rowKey}
                          deferred={deferred}
                          onSelectEntry={onSelectEntry}
                          onCopyEntry={onCopyEntry}
                        />
                      )
                    })}
                  </div>
                </section>
              ))
            })()}
          </div>
        )}
      </div>
    </div>
  )
})

export default LogTimelineList
