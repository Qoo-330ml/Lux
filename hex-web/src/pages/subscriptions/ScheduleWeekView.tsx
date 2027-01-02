import { useEffect, useMemo, useState } from "react"
import { ChevronLeft, ChevronRight, Film, Tv } from "lucide-react"
import { cn } from "@/lib/utils"
import { TMDB_THUMB_BASE } from "@/lib/tmdbImage"
import {
  formatEpisodeRangeLabel,
  groupDayEntriesByShow,
  parseISODateParts,
} from "./scheduleUtils"
import {
  summarizeGroupStatus,
  toneDotClass,
  toneTextClass,
  WEEKDAY_HEADERS,
  WEEKDAY_SHORT,
} from "./scheduleViewUtils"
import { ScheduleDaySection } from "./ScheduleShowCard"
import type { ScheduleEntry } from "./types"

type ScheduleWeekViewProps = {
  weekDates: string[]
  weekOffset: number
  todayStr: string
  itemsByDate: Map<string, ScheduleEntry[]>
  onShiftWeek: (delta: number) => void
  onResetWeek: () => void
  onOpenSubscription: (subscriptionId: number) => void
}

function pickInitialWeekDate(
  weekDates: string[],
  todayStr: string,
  itemsByDate: Map<string, ScheduleEntry[]>,
): string {
  if (weekDates.includes(todayStr)) return todayStr
  const firstWithItems = weekDates.find(d => (itemsByDate.get(d)?.length || 0) > 0)
  return firstWithItems || weekDates[0] || todayStr
}

export function ScheduleWeekView({
  weekDates,
  weekOffset,
  todayStr,
  itemsByDate,
  onShiftWeek,
  onResetWeek,
  onOpenSubscription,
}: ScheduleWeekViewProps) {
  const [selectedDay, setSelectedDay] = useState<string>(() =>
    pickInitialWeekDate(weekDates, todayStr, itemsByDate),
  )
  const [showAllMobile, setShowAllMobile] = useState(false)

  useEffect(() => {
    if (!weekDates.includes(selectedDay)) {
      setSelectedDay(pickInitialWeekDate(weekDates, todayStr, itemsByDate))
    }
  }, [weekDates, selectedDay, todayStr, itemsByDate])

  const weekRangeLabel = useMemo(() => {
    if (weekDates.length < 7) return ""
    const first = parseISODateParts(weekDates[0])
    const last = parseISODateParts(weekDates[6])
    if (!first || !last) return ""
    const prefix = first.year !== last.year ? `${first.year}年` : ""
    const suffix = first.year !== last.year ? `${last.year}年` : ""
    return `${prefix}${first.month}月${first.day}日 – ${suffix}${last.month}月${last.day}日`
  }, [weekDates])

  const activeDay = weekDates.includes(selectedDay)
    ? selectedDay
    : pickInitialWeekDate(weekDates, todayStr, itemsByDate)
  const activeDayItems = itemsByDate.get(activeDay) || []
  const activeDayIdx = Math.max(0, weekDates.indexOf(activeDay))
  const activeDayParts = parseISODateParts(activeDay)

  return (
    <div className="space-y-3.5">
      {/* Compact Borderless Week Header */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-1.5">
          <button
            type="button"
            onClick={() => onShiftWeek(-1)}
            aria-label="上一周"
            className="inline-flex h-7 w-7 items-center justify-center rounded-full bg-secondary/70 text-muted-foreground transition-all duration-150 hover:bg-secondary hover:text-foreground active:scale-95 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-foreground"
          >
            <ChevronLeft className="h-4 w-4" />
          </button>
          <span className="min-w-[144px] text-center text-[13.5px] font-semibold tracking-[-0.015em] text-foreground tabular-nums">
            {weekRangeLabel}
          </span>
          <button
            type="button"
            onClick={() => onShiftWeek(1)}
            aria-label="下一周"
            className="inline-flex h-7 w-7 items-center justify-center rounded-full bg-secondary/70 text-muted-foreground transition-all duration-150 hover:bg-secondary hover:text-foreground active:scale-95 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-foreground"
          >
            <ChevronRight className="h-4 w-4" />
          </button>
        </div>

        <div className="flex items-center gap-1.5">
          {weekOffset !== 0 && (
            <button
              type="button"
              onClick={onResetWeek}
              className="inline-flex h-7 items-center rounded-full bg-secondary/70 px-2.5 text-[11.5px] font-medium text-foreground transition-colors hover:bg-secondary cursor-pointer"
            >
              回到本周
            </button>
          )}
          <button
            type="button"
            onClick={() => setShowAllMobile(v => !v)}
            aria-pressed={showAllMobile}
            className={cn(
              "inline-flex lg:hidden h-7 items-center rounded-full px-3 text-[11.5px] font-medium transition-colors cursor-pointer",
              showAllMobile
                ? "bg-foreground text-background"
                : "bg-secondary/70 text-muted-foreground hover:bg-secondary hover:text-foreground",
            )}
          >
            {showAllMobile ? "按日聚焦" : "展开全周"}
          </button>
        </div>
      </div>

      {/* Mobile (< lg): 7-Day Horizontal Strip Picker + Clean Grouped List */}
      <div className="space-y-4 lg:hidden">
        <div
          role="tablist"
          aria-label="选择本周日期"
          className="grid grid-cols-7 gap-1"
        >
          {weekDates.map((dStr, idx) => {
            const parts = parseISODateParts(dStr)
            const isToday = dStr === todayStr
            const isSelected = !showAllMobile && dStr === activeDay
            const dayItems = itemsByDate.get(dStr) || []
            const showGroups = groupDayEntriesByShow(dayItems)

            return (
              <button
                key={dStr}
                type="button"
                role="tab"
                aria-selected={isSelected}
                onClick={() => {
                  setSelectedDay(dStr)
                  setShowAllMobile(false)
                }}
                className={cn(
                  "flex flex-col items-center justify-center gap-1 rounded-[14px] px-1 py-2 transition-all duration-150 active:scale-95 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-foreground",
                  isSelected
                    ? "bg-foreground text-background"
                    : "bg-transparent text-muted-foreground hover:bg-secondary/65",
                )}
              >
                <span className="text-[10.5px] font-medium opacity-75">
                  {WEEKDAY_SHORT[idx]}
                </span>
                <span
                  className={cn(
                    "text-[15px] font-bold leading-none tabular-nums",
                    isSelected
                      ? "text-background"
                      : isToday
                        ? "text-info"
                        : "text-foreground",
                  )}
                >
                  {parts?.day}
                </span>
                <span className="flex h-1 items-center gap-[2.5px]">
                  {showGroups.slice(0, 3).map(g => {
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

        {showAllMobile ? (
          <div className="space-y-4">
            {weekDates.map((dStr, idx) => {
              const dayItems = itemsByDate.get(dStr) || []
              const parts = parseISODateParts(dStr)
              if (dayItems.length === 0) {
                return (
                  <div
                    key={dStr}
                    className="flex items-baseline justify-between px-1 py-0.5 text-[12.5px] text-muted-foreground/65"
                  >
                    <span>
                      {WEEKDAY_HEADERS[idx]}
                      {parts ? ` · ${parts.month}月${parts.day}日` : ""}
                    </span>
                    <span className="text-[11.5px]">无更新</span>
                  </div>
                )
              }
              return (
                <ScheduleDaySection
                  key={dStr}
                  dateStr={dStr}
                  dayItems={dayItems}
                  todayStr={todayStr}
                  isToday={dStr === todayStr}
                  onOpenSubscription={onOpenSubscription}
                />
              )
            })}
          </div>
        ) : activeDayItems.length > 0 ? (
          <ScheduleDaySection
            dateStr={activeDay}
            dayItems={activeDayItems}
            todayStr={todayStr}
            isToday={activeDay === todayStr}
            onOpenSubscription={onOpenSubscription}
          />
        ) : (
          <div className="space-y-2">
            <div className="flex items-baseline justify-between px-1">
              <div className="flex items-center gap-2">
                {activeDay === todayStr && (
                  <span aria-hidden="true" className="h-[7px] w-[7px] rounded-full bg-info" />
                )}
                <span className="text-[15px] font-bold tracking-[-0.02em] text-foreground">
                  {WEEKDAY_HEADERS[activeDayIdx]}
                </span>
                {activeDayParts && (
                  <span className="text-[12.5px] font-medium text-muted-foreground">
                    {activeDayParts.month}月{activeDayParts.day}日
                  </span>
                )}
              </div>
              <span className="text-[12px] text-muted-foreground">无更新</span>
            </div>
            <div className="rounded-[18px] bg-card px-4 py-10 text-center text-xs text-muted-foreground">
              当天暂无更新排期
            </div>
          </div>
        )}
      </div>

      {/* Desktop (lg+): Borderless 7-Column Editorial Board */}
      <div className="hidden lg:grid lg:grid-cols-7 gap-2.5">
        {weekDates.map((dStr, idx) => {
          const parts = parseISODateParts(dStr)
          const isToday = dStr === todayStr
          const dayItems = itemsByDate.get(dStr) || []
          const showGroups = groupDayEntriesByShow(dayItems)

          return (
            <div
              key={dStr}
              className="flex min-h-[380px] flex-col gap-2 rounded-[18px] bg-card p-2.5"
            >
              <div className="flex items-center justify-between border-b border-border/65 pb-2">
                <span
                  className={cn(
                    "inline-flex items-center gap-1.5 text-xs font-semibold",
                    isToday ? "text-foreground" : "text-muted-foreground",
                  )}
                >
                  {isToday && (
                    <span aria-hidden="true" className="h-1.5 w-1.5 rounded-full bg-info" />
                  )}
                  {WEEKDAY_HEADERS[idx]}
                </span>
                <span
                  className={cn(
                    "inline-flex h-5.5 min-w-5.5 items-center justify-center rounded-full px-1.5 text-[11.5px] font-semibold tabular-nums",
                    isToday
                      ? "bg-foreground text-background"
                      : "text-foreground",
                  )}
                >
                  {parts?.day}
                </span>
              </div>

              {showGroups.length > 0 ? (
                <div className="flex flex-col gap-1">
                  {showGroups.map(g => {
                    const head = g.items[0]
                    const rangeCode = formatEpisodeRangeLabel(g.items)
                    const summary = summarizeGroupStatus(g.items)
                    return (
                      <button
                        key={g.subscriptionId}
                        type="button"
                        onClick={() => onOpenSubscription(g.subscriptionId)}
                        className="group -mx-1 flex items-start gap-2 rounded-xl p-1.5 text-left transition-colors hover:bg-secondary/65 cursor-pointer focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-foreground"
                      >
                        <div className="h-[46px] w-[32px] shrink-0 overflow-hidden rounded-[6px] bg-secondary/70 shadow-[0_2px_6px_rgba(0,0,0,0.12)]">
                          {head.poster_path ? (
                            <img
                              src={`${TMDB_THUMB_BASE}${head.poster_path}`}
                              alt={head.title}
                              width={32}
                              height={46}
                              loading="lazy"
                              decoding="async"
                              className="h-full w-full object-cover"
                            />
                          ) : (
                            <div className="flex h-full w-full items-center justify-center text-muted-foreground">
                              {head.kind === "movie" ? (
                                <Film className="h-3 w-3" />
                              ) : (
                                <Tv className="h-3 w-3" />
                              )}
                            </div>
                          )}
                        </div>
                        <div className="min-w-0 flex-1">
                          <div className="line-clamp-2 text-[12px] font-semibold leading-snug text-foreground">
                            {head.title}
                          </div>
                          <div className="mt-0.5 font-mono text-[10.5px] font-medium text-muted-foreground tabular-nums">
                            {rangeCode}
                          </div>
                          <div
                            className={cn(
                              "mt-0.5 inline-flex items-center gap-1 text-[10px] font-medium",
                              toneTextClass(summary.tone),
                            )}
                          >
                            <span
                              className={cn(
                                "h-1.5 w-1.5 rounded-full",
                                toneDotClass(summary.tone),
                              )}
                            />
                            {summary.label}
                          </div>
                        </div>
                      </button>
                    )
                  })}
                </div>
              ) : (
                <div className="my-auto py-6 text-center text-[11px] text-muted-foreground/45">
                  无更新
                </div>
              )}
            </div>
          )
        })}
      </div>
    </div>
  )
}
