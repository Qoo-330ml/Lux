import { ChevronLeft, ChevronRight } from "lucide-react"
import { cn } from "@/lib/utils"
import {
  formatEpisodeRangeLabel,
  formatScheduleDayParts,
  getShowAccentColor,
  groupDayEntriesByShow,
  pad2,
  type CalendarDayCell,
} from "./scheduleUtils"
import {
  summarizeGroupStatus,
  toneDotClass,
  WEEKDAY_HEADERS,
  WEEKDAY_SHORT,
} from "./scheduleViewUtils"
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
  const selectedShowGroups = groupDayEntriesByShow(selectedDayItems)
  const selectedHeading = formatScheduleDayParts(selectedDate, todayStr)

  return (
    <div className="grid grid-cols-1 xl:grid-cols-[minmax(0,1fr)_340px] gap-5 items-start">
      {/* Gridline-Free Borderless Calendar Card */}
      <div className="rounded-[20px] bg-card p-3.5 sm:p-4">
        {/* Month Header */}
        <div className="mb-3 flex flex-wrap items-center justify-between gap-2 px-1">
          <div className="flex items-center gap-1.5">
            <button
              type="button"
              onClick={() => onShiftMonth(-1)}
              aria-label="上一月"
              className="inline-flex h-7 w-7 items-center justify-center rounded-full bg-secondary/70 text-muted-foreground transition-all duration-150 hover:bg-secondary hover:text-foreground active:scale-95 cursor-pointer"
            >
              <ChevronLeft className="h-4 w-4" />
            </button>
            <span className="min-w-[96px] text-center text-[14px] font-bold tracking-[-0.015em] text-foreground tabular-nums">
              {calYear} 年 {calMonth} 月
            </span>
            <button
              type="button"
              onClick={() => onShiftMonth(1)}
              aria-label="下一月"
              className="inline-flex h-7 w-7 items-center justify-center rounded-full bg-secondary/70 text-muted-foreground transition-all duration-150 hover:bg-secondary hover:text-foreground active:scale-95 cursor-pointer"
            >
              <ChevronRight className="h-4 w-4" />
            </button>
          </div>
          <button
            type="button"
            onClick={onJumpToToday}
            className="inline-flex h-7 items-center rounded-full bg-secondary/70 px-3 text-[11.5px] font-medium text-foreground transition-colors hover:bg-secondary cursor-pointer"
          >
            回到今天
          </button>
        </div>

        {/* Weekday Header */}
        <div className="mb-1.5 grid grid-cols-7 text-center text-[11px] font-medium text-muted-foreground">
          {WEEKDAY_HEADERS.map((w, idx) => (
            <div key={w} className="py-1">
              <span className="sm:hidden">{WEEKDAY_SHORT[idx]}</span>
              <span className="hidden sm:inline">{w}</span>
            </div>
          ))}
        </div>

        {/* Clean Gridline-Free Day Matrix */}
        <div className="grid grid-cols-7 gap-1">
          {calendarCells.map(cell => {
            const dayItems = itemsByDate.get(cell.dateStr) || []
            const dayShows = groupDayEntriesByShow(dayItems)
            const isToday = cell.dateStr === todayStr
            const isSelected = cell.dateStr === selectedDate

            return (
              <button
                key={cell.dateStr}
                type="button"
                onClick={() => onSelectDate(cell.dateStr)}
                className={cn(
                  "flex h-11 sm:h-auto sm:min-h-[84px] flex-col items-center justify-center sm:items-stretch sm:justify-start gap-1 rounded-[12px] p-1 sm:p-1.5 text-center sm:text-left transition-colors cursor-pointer focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-foreground",
                  !cell.inCurrentMonth && "opacity-35",
                  isSelected
                    ? "bg-foreground text-background sm:bg-secondary/90 sm:text-foreground sm:ring-1 sm:ring-foreground/20"
                    : "hover:bg-secondary/55",
                )}
              >
                <div className="flex items-center justify-center sm:justify-between gap-1">
                  <span
                    className={cn(
                      "inline-flex h-5.5 min-w-5.5 items-center justify-center rounded-full px-1 text-[13px] sm:text-[11.5px] font-semibold tabular-nums leading-none",
                      isToday && !isSelected
                        ? "text-info font-bold sm:bg-foreground sm:text-background"
                        : isToday && isSelected
                          ? "text-background sm:bg-foreground sm:text-background"
                          : isSelected
                            ? "text-background sm:text-foreground"
                            : "text-foreground",
                    )}
                  >
                    {cell.day}
                  </span>
                  {dayItems.length > 0 && (
                    <span className="hidden sm:inline text-[10px] text-muted-foreground tabular-nums">
                      {dayItems.length}集
                    </span>
                  )}
                </div>

                {/* Desktop: clean borderless show rows */}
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
                        className="flex items-center gap-1 rounded-[6px] bg-secondary/75 px-1.5 py-0.5 text-[10.5px] text-foreground overflow-hidden"
                        title={`${head.title} ${formatEpisodeRangeLabel(g.items)}`}
                      >
                        <span
                          className="h-2.5 w-[2.5px] shrink-0 rounded-full"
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

                {/* Mobile: restrained semantic dots */}
                <span className="flex h-1 items-center justify-center gap-[2.5px] sm:hidden">
                  {dayShows.slice(0, 3).map(g => {
                    const summary = summarizeGroupStatus(g.items)
                    return (
                      <span
                        key={g.subscriptionId}
                        className={cn(
                          "h-1 w-1 rounded-full",
                          isSelected
                            ? "bg-current opacity-80"
                            : toneDotClass(summary.tone),
                        )}
                      />
                    )
                  })}
                </span>
              </button>
            )
          })}
        </div>
      </div>

      {/* Right / Bottom Day Inspector */}
      <aside className="space-y-4 xl:sticky xl:top-4">
        <section className="space-y-2">
          <div className="flex items-baseline justify-between gap-2 px-1">
            <div className="flex items-center gap-2 min-w-0">
              {selectedDate === todayStr && (
                <span aria-hidden="true" className="h-[7px] w-[7px] shrink-0 rounded-full bg-info" />
              )}
              <span className="text-[15px] font-bold tracking-[-0.02em] text-foreground">
                {selectedHeading.title}
              </span>
              {selectedHeading.subtitle && (
                <span className="truncate text-[12.5px] font-medium text-muted-foreground">
                  {selectedHeading.subtitle}
                </span>
              )}
            </div>
            <span className="shrink-0 text-[12px] text-muted-foreground tabular-nums">
              {selectedDayItems.length > 0 ? `${selectedDayItems.length} 集` : "无更新"}
            </span>
          </div>

          {selectedShowGroups.length > 0 ? (
            <div className="overflow-hidden rounded-[18px] bg-card">
              {selectedShowGroups.map((g, idx) => (
                <ScheduleShowCard
                  key={`${g.subscriptionId}-${selectedDate}`}
                  entries={g.items}
                  highlightToday={selectedDate === todayStr}
                  showDivider={idx > 0}
                  onOpenSubscription={onOpenSubscription}
                />
              ))}
            </div>
          ) : (
            <div className="rounded-[18px] bg-card px-4 py-8 text-center text-xs text-muted-foreground">
              点击带标记的日期查看当日更新
            </div>
          )}
        </section>

        <ScheduleReschedulesCard variant="compact" onOpenSubscription={onOpenSubscription} />
      </aside>
    </div>
  )
}
