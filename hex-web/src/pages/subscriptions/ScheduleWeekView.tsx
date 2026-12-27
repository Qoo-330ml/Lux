import { useMemo } from "react"
import { ChevronLeft, ChevronRight, Film, Tv } from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { TMDB_THUMB_BASE } from "@/lib/tmdbImage"
import {
  formatEpisodeRangeLabel,
  groupDayEntriesByShow,
  parseISODateParts,
} from "./scheduleUtils"
import { summarizeGroupStatus, toneDotClass, toneTextClass, WEEKDAY_HEADERS } from "./scheduleViewUtils"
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

export function ScheduleWeekView({
  weekDates,
  weekOffset,
  todayStr,
  itemsByDate,
  onShiftWeek,
  onResetWeek,
  onOpenSubscription,
}: ScheduleWeekViewProps) {
  const weekRangeLabel = useMemo(() => {
    if (weekDates.length < 7) return ""
    const first = parseISODateParts(weekDates[0])
    const last = parseISODateParts(weekDates[6])
    if (!first || !last) return ""
    const prefix = first.year !== last.year ? `${first.year}年` : ""
    const suffix = first.year !== last.year ? `${last.year}年` : ""
    return `${prefix}${first.month}月${first.day}日 – ${suffix}${last.month}月${last.day}日`
  }, [weekDates])

  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-1.5">
          <Button
            size="icon-sm"
            variant="outline"
            onClick={() => onShiftWeek(-1)}
            aria-label="上一周"
          >
            <ChevronLeft className="h-4 w-4" />
          </Button>
          <span className="min-w-[152px] text-center text-[13.5px] font-semibold text-foreground tabular-nums">
            {weekRangeLabel}
          </span>
          <Button
            size="icon-sm"
            variant="outline"
            onClick={() => onShiftWeek(1)}
            aria-label="下一周"
          >
            <ChevronRight className="h-4 w-4" />
          </Button>
        </div>
        {weekOffset !== 0 ? (
          <Button size="xs" variant="outline" onClick={onResetWeek}>
            回到本周
          </Button>
        ) : (
          <span className="text-[11.5px] text-muted-foreground">本周追剧看板</span>
        )}
      </div>

      <div className="grid grid-cols-1 sm:grid-cols-2 lg:grid-cols-7 overflow-hidden rounded-2xl border border-border bg-card shadow-[var(--hg-shadow-card)]">
        {weekDates.map((dStr, idx) => {
          const parts = parseISODateParts(dStr)
          const isToday = dStr === todayStr
          const dayItems = itemsByDate.get(dStr) || []
          const showGroups = groupDayEntriesByShow(dayItems)

          return (
            <div
              key={dStr}
              className={cn(
                "flex min-h-[240px] lg:min-h-[380px] flex-col gap-2 border-b lg:border-b-0 lg:border-r border-border/75 p-2.5 last:border-b-0 lg:last:border-r-0",
                isToday && "bg-primary/[0.055]",
              )}
            >
              <div className="flex items-center justify-between border-b border-border/70 pb-2">
                <span
                  className={cn(
                    "text-xs font-semibold",
                    isToday ? "text-primary" : "text-muted-foreground",
                  )}
                >
                  {WEEKDAY_HEADERS[idx]}
                </span>
                <span
                  className={cn(
                    "inline-flex h-5.5 min-w-5.5 items-center justify-center rounded-full px-1.5 text-[11.5px] font-semibold tabular-nums",
                    isToday
                      ? "bg-[var(--mdy-btn-primary)] text-[var(--mdy-btn-on-primary)]"
                      : "text-foreground",
                  )}
                >
                  {parts?.day}
                </span>
              </div>

              {showGroups.length > 0 ? (
                <div className="flex flex-col gap-1.5">
                  {showGroups.map(g => {
                    const head = g.items[0]
                    const rangeCode = formatEpisodeRangeLabel(g.items)
                    const summary = summarizeGroupStatus(g.items)
                    return (
                      <button
                        key={g.subscriptionId}
                        type="button"
                        onClick={() => onOpenSubscription(g.subscriptionId)}
                        className="group flex w-full items-center gap-2 rounded-xl border border-border/80 bg-background/90 p-1.5 text-left transition-all hover:border-primary/40 hover:bg-background hover:shadow-xs cursor-pointer"
                      >
                        <div className="h-[42px] w-[30px] shrink-0 overflow-hidden rounded-[6px] bg-muted">
                          {head.poster_path ? (
                            <img
                              src={`${TMDB_THUMB_BASE}${head.poster_path}`}
                              alt={head.title}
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
                          <div className="truncate text-[12px] font-semibold text-foreground group-hover:text-primary transition-colors">
                            {head.title}
                          </div>
                          <div className="font-mono text-[10.5px] font-semibold text-primary tabular-nums">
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
                <div className="my-auto py-6 text-center text-[11px] text-muted-foreground/50">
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
