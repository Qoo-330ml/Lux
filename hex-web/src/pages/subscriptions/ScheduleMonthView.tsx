import { ChevronLeft, ChevronRight } from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import {
  formatEpisodeRangeLabel,
  formatScheduleDayParts,
  getShowAccentColor,
  groupDayEntriesByShow,
  pad2,
  type CalendarDayCell,
} from "./scheduleUtils"
import { WEEKDAY_HEADERS } from "./scheduleViewUtils"
import { ScheduleShowCard } from "./ScheduleShowCard"
import ScheduleReschedulesCard from "./ScheduleReschedulesCard"
import type { ScheduleEntry } from "./types"

type ScheduleMonthViewProps = {
  calYear: number
  calMonth: number
  todayStr: string
  selectedDate: string
  calendarCells: CalendarDayCell[]
  itemsByDate: Map<string, ScheduleEntry[]>
  onShiftMonth: (delta: number) => void
  onJumpToToday: () => void
  onSelectDate: (dateStr: string) => void
  onOpenSubscription: (subscriptionId: number) => void
}

export function ScheduleMonthView({
  calYear,
  calMonth,
  todayStr,
  selectedDate,
  calendarCells,
  itemsByDate,
  onShiftMonth,
  onJumpToToday,
  onSelectDate,
  onOpenSubscription,
}: ScheduleMonthViewProps) {
  const selectedDayItems = itemsByDate.get(selectedDate) || []
  const selectedHeading = formatScheduleDayParts(selectedDate, todayStr)

  return (
    <div className="grid grid-cols-1 xl:grid-cols-[minmax(0,1fr)_324px] gap-4 items-start">
      <div className="overflow-hidden rounded-2xl border border-border bg-card shadow-[var(--hg-shadow-card)]">
        {/* Month Header */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border/80 px-3.5 py-2.5">
          <div className="flex items-center gap-1.5">
            <Button
              size="icon-sm"
              variant="outline"
              onClick={() => onShiftMonth(-1)}
              aria-label="上一月"
            >
              <ChevronLeft className="h-4 w-4" />
            </Button>
            <span className="min-w-[100px] text-center text-[13.5px] font-semibold text-foreground tabular-nums">
              {calYear} 年 {calMonth} 月
            </span>
            <Button
              size="icon-sm"
              variant="outline"
              onClick={() => onShiftMonth(1)}
              aria-label="下一月"
            >
              <ChevronRight className="h-4 w-4" />
            </Button>
          </div>
          <Button size="xs" variant="outline" onClick={onJumpToToday}>
            回到今天
          </Button>
        </div>

        {/* Weekday Header */}
        <div className="grid grid-cols-7 border-b border-border/75 text-center text-[11px] font-medium text-muted-foreground">
          {WEEKDAY_HEADERS.map(w => (
            <div key={w} className="py-1.5">
              {w}
            </div>
          ))}
        </div>

        {/* Hairline Day Grid */}
        <div className="grid grid-cols-7">
          {calendarCells.map((cell, idx) => {
            const dayItems = itemsByDate.get(cell.dateStr) || []
            const dayShows = groupDayEntriesByShow(dayItems)
            const isToday = cell.dateStr === todayStr
            const isSelected = cell.dateStr === selectedDate
            const isRightEdge = (idx + 1) % 7 === 0

            return (
              <button
                key={cell.dateStr}
                type="button"
                onClick={() => onSelectDate(cell.dateStr)}
                className={cn(
                  "flex min-h-[68px] sm:min-h-[90px] flex-col gap-1 border-b border-border/70 p-1 sm:p-1.5 text-left transition-colors cursor-pointer",
                  !isRightEdge && "border-r border-border/70",
                  !cell.inCurrentMonth && "bg-muted/20 opacity-40",
                  isSelected
                    ? "bg-primary/[0.08]"
                    : "hover:bg-secondary/45",
                )}
              >
                <div className="flex flex-col items-center gap-0.5 sm:flex-row sm:items-center sm:justify-between sm:gap-1">
                  <span
                    className={cn(
                      "inline-flex h-5.5 min-w-5.5 items-center justify-center rounded-full px-1 text-[11px] font-semibold tabular-nums",
                      isToday
                        ? "bg-[var(--mdy-btn-primary)] text-[var(--mdy-btn-on-primary)]"
                        : "text-foreground",
                    )}
                  >
                    {cell.day}
                  </span>
                  {dayItems.length > 0 && (
                    <span className="text-[9.5px] leading-none text-muted-foreground tabular-nums sm:hidden">
                      {dayItems.length}集
                    </span>
                  )}
                </div>

                {/* Desktop: aggregated show pills with accent stripe */}
                <div className="hidden sm:flex flex-col gap-1 overflow-hidden">
                  {dayShows.slice(0, 2).map(g => {
                    const head = g.items[0]
                    const suffix =
                      g.items.length > 1
                        ? `${g.items.length}集`
                        : head.kind === "movie"
                          ? "影"
                          : `E${pad2(head.episode_number)}`
                    return (
                      <div
                        key={g.subscriptionId}
                        className="flex items-center gap-1 rounded-[5px] bg-secondary/75 px-1.5 py-0.5 text-[10.5px] text-foreground overflow-hidden"
                        title={`${head.title} ${formatEpisodeRangeLabel(g.items)}`}
                      >
                        <span
                          className="h-2.5 w-[3px] shrink-0 rounded-full"
                          style={{ backgroundColor: getShowAccentColor(g.subscriptionId) }}
                        />
                        <span className="min-w-0 flex-1 truncate font-medium">
                          {head.title}
                        </span>
                        <span className="shrink-0 font-mono text-[10px] text-muted-foreground tabular-nums">
                          {suffix}
                        </span>
                      </div>
                    )
                  })}
                  {dayShows.length > 2 && (
                    <span className="pl-1 text-[10px] text-muted-foreground">
                      +{dayShows.length - 2} 部
                    </span>
                  )}
                </div>

                {/* Mobile: compact show dots */}
                {dayShows.length > 0 && (
                  <div className="mt-auto flex flex-wrap gap-1 pt-1 sm:hidden">
                    {dayShows.slice(0, 4).map(g => (
                      <span
                        key={g.subscriptionId}
                        className="h-1.5 w-1.5 rounded-full"
                        style={{ backgroundColor: getShowAccentColor(g.subscriptionId) }}
                      />
                    ))}
                  </div>
                )}
              </button>
            )
          })}
        </div>
      </div>

      {/* Right Sticky Inspector */}
      <aside className="space-y-3 xl:sticky xl:top-4">
        <div className="rounded-2xl border border-border bg-card/90 p-3.5 shadow-[var(--hg-shadow-card)] space-y-2.5">
          <div className="flex items-baseline justify-between gap-2 border-b border-border/70 pb-2">
            <div className="flex items-baseline gap-1.5">
              <span className="text-[14px] font-bold text-foreground">
                {selectedHeading.title}
              </span>
              {selectedHeading.subtitle && (
                <span className="text-[11.5px] text-muted-foreground">
                  {selectedHeading.subtitle}
                </span>
              )}
            </div>
            <span className="text-[11px] text-muted-foreground tabular-nums">
              {selectedDayItems.length > 0 ? `${selectedDayItems.length} 集` : "无更新"}
            </span>
          </div>

          {selectedDayItems.length > 0 ? (
            <div className="space-y-2">
              {groupDayEntriesByShow(selectedDayItems).map(g => (
                <ScheduleShowCard
                  key={`${g.subscriptionId}-${selectedDate}`}
                  entries={g.items}
                  highlightToday={selectedDate === todayStr}
                  onOpenSubscription={onOpenSubscription}
                />
              ))}
            </div>
          ) : (
            <p className="py-6 text-center text-xs text-muted-foreground">
              点击左侧带标记的日期查看当日更新
            </p>
          )}
        </div>

        <ScheduleReschedulesCard variant="compact" onOpenSubscription={onOpenSubscription} />
      </aside>
    </div>
  )
}
