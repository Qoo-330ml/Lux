import { Calendar as CalendarIcon, ChevronDown, ChevronLeft, ChevronRight, ChevronUp } from "lucide-react"
import { cn } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import {
  formatScheduleDayParts,
  getShowAccentColor,
  groupDayEntriesByShow,
  type CalendarDayCell,
} from "./scheduleUtils"
import { WEEKDAY_SHORT, type ScheduleDayGroup } from "./scheduleViewUtils"
import { ScheduleDaySection } from "./ScheduleShowCard"
import ScheduleReschedulesCard from "./ScheduleReschedulesCard"
import type { ScheduleEntry } from "./types"

type ScheduleAgendaViewProps = {
  totalItemsCount: number
  filteredItemsCount: number
  agendaSourceCount: number
  todayStr: string
  focusedDate: string
  showPast: boolean
  todayGroups: ScheduleDayGroup[]
  upcomingGroups: ScheduleDayGroup[]
  pastGroups: ScheduleDayGroup[]
  calYear: number
  calMonth: number
  monthTotalCount: number
  calendarCells: CalendarDayCell[]
  itemsByDate: Map<string, ScheduleEntry[]>
  onFocusDateToggle: (dateStr: string) => void
  onClearFocusDate: () => void
  onToggleShowPast: () => void
  onShiftMonth: (delta: number) => void
  onJumpToToday: () => void
  onOpenSubscription: (subscriptionId: number) => void
}

export function ScheduleAgendaView({
  totalItemsCount,
  filteredItemsCount,
  agendaSourceCount,
  todayStr,
  focusedDate,
  showPast,
  todayGroups,
  upcomingGroups,
  pastGroups,
  calYear,
  calMonth,
  monthTotalCount,
  calendarCells,
  itemsByDate,
  onFocusDateToggle,
  onClearFocusDate,
  onToggleShowPast,
  onShiftMonth,
  onJumpToToday,
  onOpenSubscription,
}: ScheduleAgendaViewProps) {
  const focusedHeading = focusedDate ? formatScheduleDayParts(focusedDate, todayStr) : null

  return (
    <div className="grid grid-cols-1 xl:grid-cols-[minmax(0,1fr)_296px] gap-4 items-start">
      {/* Left Feed */}
      <div className="space-y-4.5 min-w-0">
        {focusedDate && focusedHeading && (
          <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-primary/30 bg-primary/[0.08] px-3 py-2 text-xs text-primary">
            <span className="min-w-0">
              正在查看{" "}
              <strong>
                {focusedHeading.title} {focusedHeading.subtitle}
              </strong>
              （{agendaSourceCount} 集）
            </span>
            <Button
              size="xs"
              variant="outline"
              className="h-6 shrink-0 bg-background/80"
              onClick={onClearFocusDate}
            >
              查看全部排期
            </Button>
          </div>
        )}

        {filteredItemsCount === 0 ? (
          <EmptyState
            icon={<CalendarIcon className="h-6 w-6" />}
            title="暂无可展示的更新排期"
            description={
              totalItemsCount === 0
                ? "当前订阅的分集暂未包含 TMDB 播出日期。可先新建剧集订阅，或点击右上角「同步 TMDB」更新分集日期。"
                : "当前筛选条件下没有匹配的分集，可清空搜索或调整筛选条件查看完整排期。"
            }
          />
        ) : agendaSourceCount === 0 ? (
          <div className="rounded-2xl border border-border bg-card/80 px-4 py-10 text-center text-xs text-muted-foreground">
            所选日期暂无更新排期
          </div>
        ) : (
          <>
            {/* Today */}
            {todayGroups.length > 0 && (
              <ScheduleDaySection
                dateStr={todayGroups[0].date}
                dayItems={todayGroups[0].items}
                todayStr={todayStr}
                isToday
                onOpenSubscription={onOpenSubscription}
              />
            )}

            {/* Upcoming */}
            {upcomingGroups.map(group => (
              <ScheduleDaySection
                key={group.date}
                dateStr={group.date}
                dayItems={group.items}
                todayStr={todayStr}
                onOpenSubscription={onOpenSubscription}
              />
            ))}

            {/* If focused on a past date, show it directly */}
            {focusedDate &&
              pastGroups.map(group => (
                <ScheduleDaySection
                  key={group.date}
                  dateStr={group.date}
                  dayItems={group.items}
                  todayStr={todayStr}
                  muted
                  onOpenSubscription={onOpenSubscription}
                />
              ))}

            {/* Notice when no upcoming entries */}
            {!focusedDate && todayGroups.length === 0 && upcomingGroups.length === 0 && (
              <div className="rounded-2xl border border-border bg-card/85 p-6 text-center text-xs text-muted-foreground">
                近期暂无待播新集（可在下方展开最近 30 天已播记录）
              </div>
            )}

            {/* Past 30 Days Collapsible */}
            {!focusedDate && pastGroups.length > 0 && (
              <div className="space-y-3">
                <button
                  type="button"
                  onClick={onToggleShowPast}
                  className="flex w-full items-center justify-between gap-2 rounded-xl border border-dashed border-border px-3 py-2 text-xs text-muted-foreground transition-colors hover:border-primary/40 hover:text-foreground cursor-pointer"
                >
                  <span>
                    近期已播（近 30 天 ·{" "}
                    {pastGroups.reduce((acc, g) => acc + g.items.length, 0)} 集）
                  </span>
                  <span className="inline-flex items-center gap-1">
                    {showPast ? "收起" : "展开查看"}
                    {showPast ? (
                      <ChevronUp className="h-3.5 w-3.5" />
                    ) : (
                      <ChevronDown className="h-3.5 w-3.5" />
                    )}
                  </span>
                </button>

                {showPast && (
                  <div className="space-y-4">
                    {pastGroups.map(group => (
                      <ScheduleDaySection
                        key={group.date}
                        dateStr={group.date}
                        dayItems={group.items}
                        todayStr={todayStr}
                        muted
                        onOpenSubscription={onOpenSubscription}
                      />
                    ))}
                  </div>
                )}
              </div>
            )}
          </>
        )}
      </div>

      {/* Right Sticky Rail: Mini Calendar + Compact Schedule Ops */}
      <aside className="grid grid-cols-1 md:grid-cols-2 xl:grid-cols-1 gap-3 xl:sticky xl:top-4">
        {/* Mini Month Calendar */}
        <div className="rounded-2xl border border-border bg-card/90 p-3.5 shadow-[var(--hg-shadow-card)]">
          <div className="mb-2.5 flex items-center justify-between gap-2">
            <span className="text-[13px] font-bold text-foreground tabular-nums">
              {calYear} 年 {calMonth} 月
            </span>
            <div className="flex items-center gap-0.5">
              <Button
                size="icon-sm"
                variant="ghost"
                className="h-6 w-6"
                onClick={() => onShiftMonth(-1)}
                aria-label="上一月"
              >
                <ChevronLeft className="h-3.5 w-3.5" />
              </Button>
              <Button
                size="xs"
                variant="ghost"
                className="h-6 px-1.5 text-[11px]"
                onClick={onJumpToToday}
              >
                今
              </Button>
              <Button
                size="icon-sm"
                variant="ghost"
                className="h-6 w-6"
                onClick={() => onShiftMonth(1)}
                aria-label="下一月"
              >
                <ChevronRight className="h-3.5 w-3.5" />
              </Button>
            </div>
          </div>

          <div className="mb-1 grid grid-cols-7 text-center text-[10px] font-medium text-muted-foreground">
            {WEEKDAY_SHORT.map(w => (
              <div key={w} className="py-0.5">
                {w}
              </div>
            ))}
          </div>

          <div className="grid grid-cols-7 gap-0.5">
            {calendarCells.map(cell => {
              const dayItems = itemsByDate.get(cell.dateStr) || []
              const dayShows = groupDayEntriesByShow(dayItems)
              const isToday = cell.dateStr === todayStr
              const isFocused = cell.dateStr === focusedDate

              return (
                <button
                  key={cell.dateStr}
                  type="button"
                  onClick={() => onFocusDateToggle(cell.dateStr)}
                  title={
                    dayItems.length > 0
                      ? `${cell.dateStr} · ${dayShows.length} 部剧 ${dayItems.length} 集`
                      : cell.dateStr
                  }
                  className={cn(
                    "flex h-8.5 flex-col items-center justify-center gap-0.5 rounded-lg text-[11.5px] font-medium transition-colors cursor-pointer",
                    !cell.inCurrentMonth && "opacity-35",
                    isFocused
                      ? "bg-[var(--mdy-btn-primary)] text-[var(--mdy-btn-on-primary)] font-bold"
                      : isToday
                        ? "bg-primary/12 text-primary font-bold"
                        : "text-foreground hover:bg-secondary/80",
                  )}
                >
                  <span className="leading-none tabular-nums">{cell.day}</span>
                  <span className="flex h-1 items-center gap-0.5">
                    {dayShows.slice(0, 3).map(g => (
                      <span
                        key={g.subscriptionId}
                        className="h-1 w-1 rounded-full"
                        style={{
                          backgroundColor: isFocused
                            ? "currentColor"
                            : getShowAccentColor(g.subscriptionId),
                        }}
                      />
                    ))}
                  </span>
                </button>
              )
            })}
          </div>

          <div className="mt-2.5 flex items-center justify-between border-t border-border/70 pt-2 text-[11px] text-muted-foreground">
            <span>点击日期筛选当天</span>
            {focusedDate ? (
              <button
                type="button"
                onClick={onClearFocusDate}
                className="font-medium text-primary hover:underline cursor-pointer"
              >
                清除
              </button>
            ) : (
              <span className="tabular-nums">本月 {monthTotalCount} 集</span>
            )}
          </div>
        </div>

        {/* Compact Schedule Reschedules & Claims Monitor */}
        <ScheduleReschedulesCard variant="compact" onOpenSubscription={onOpenSubscription} />
      </aside>
    </div>
  )
}
