import { useCallback, useEffect, useMemo, useState } from "react"
import { ListFilter, RefreshCw, Search, X } from "lucide-react"
import { apiFetch, cn } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import {
  addDaysToISODate,
  buildMonthCalendarCells,
  buildWeekDates,
  formatEpisodeLabel,
  getLocalTodayString,
  groupScheduleEntriesByDate,
  pad2,
  parseISODateParts,
} from "./scheduleUtils"
import type { ScheduleViewMode } from "./scheduleViewUtils"
import { ScheduleAgendaView } from "./ScheduleAgendaView"
import { ScheduleWeekView } from "./ScheduleWeekView"
import { ScheduleMonthView } from "./ScheduleMonthView"
import type { ScheduleEntry } from "./types"

type Props = {
  onOpenSubscription: (subscriptionId: number) => void
  onMetadataRefreshed?: () => void
  refreshSignal?: number
}

export default function SchedulePanel({
  onOpenSubscription,
  onMetadataRefreshed,
  refreshSignal = 0,
}: Props) {
  const { toast } = useToast()
  const [items, setItems] = useState<ScheduleEntry[]>([])
  const [todayStr, setTodayStr] = useState<string>(() => getLocalTodayString())
  const [loading, setLoading] = useState(true)
  const [syncing, setSyncing] = useState(false)

  const [viewMode, setViewMode] = useState<ScheduleViewMode>("agenda")
  const [onlyPending, setOnlyPending] = useState(false)
  const [onlyActiveSubs, setOnlyActiveSubs] = useState(false)
  const [searchQuery, setSearchQuery] = useState("")
  const [showPast, setShowPast] = useState(false)
  const [focusedDate, setFocusedDate] = useState<string>("")
  const [weekOffset, setWeekOffset] = useState(0)

  const initialParts = parseISODateParts(todayStr) || {
    year: new Date().getFullYear(),
    month: new Date().getMonth() + 1,
    day: new Date().getDate(),
  }
  const [calYear, setCalYear] = useState(initialParts.year)
  const [calMonth, setCalMonth] = useState(initialParts.month)
  const [selectedDate, setSelectedDate] = useState<string>(todayStr)

  const loadSchedule = useCallback(
    async (silent = false) => {
      if (!silent) setLoading(true)
      try {
        const res = await apiFetch("/api/subscriptions/schedule?status=all")
        const data = await res.json()
        if (!res.ok) throw new Error(data.error || "加载更新排期失败")
        const nextItems = Array.isArray(data.items) ? (data.items as ScheduleEntry[]) : []
        setItems(nextItems)
        const localToday = getLocalTodayString()
        const effectiveToday =
          typeof data.today === "string" && parseISODateParts(data.today) ? data.today : localToday
        setTodayStr(effectiveToday)
        setSelectedDate(prev => prev || effectiveToday)
      } catch (err) {
        if (!silent) toast({ variant: "error", text: getErrorMessage(err, "加载更新排期失败") })
      } finally {
        if (!silent) setLoading(false)
      }
    },
    [toast],
  )

  useEffect(() => {
    void loadSchedule()
  }, [loadSchedule, refreshSignal])

  const handleSyncMetadata = async () => {
    setSyncing(true)
    try {
      const res = await apiFetch("/api/subscriptions/refresh-metadata", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "同步 TMDB 排期失败")
      toast({
        variant: "success",
        text: data.warning
          ? `已同步 ${data.refreshed || 0} 部订阅排期（部分提示：${data.warning}）`
          : `已同步 ${data.refreshed || 0} 部订阅的最新 TMDB 播出排期`,
      })
      await loadSchedule(true)
      onMetadataRefreshed?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "同步 TMDB 排期失败") })
    } finally {
      setSyncing(false)
    }
  }

  const filteredItems = useMemo(() => {
    const q = searchQuery.trim().toLowerCase()
    return items.filter(it => {
      if (onlyPending && it.status === "fulfilled") return false
      if (onlyActiveSubs && it.subscription_status !== "active") return false
      if (q) {
        const ep = formatEpisodeLabel(it.kind, it.season_number, it.episode_number)
        const hay = `${it.title} ${ep} ${it.episode_name || ""}`.toLowerCase()
        if (!hay.includes(q)) return false
      }
      return true
    })
  }, [items, onlyPending, onlyActiveSubs, searchQuery])

  const stats = useMemo(() => {
    const weekEnd = addDaysToISODate(todayStr, 6)
    let todayCount = 0
    let weekCount = 0
    let upcomingCount = 0
    for (const it of items) {
      if (it.air_date === todayStr) todayCount++
      if (it.air_date >= todayStr) {
        upcomingCount++
        if (weekEnd && it.air_date <= weekEnd) weekCount++
      }
    }
    return { todayCount, weekCount, upcomingCount }
  }, [items, todayStr])

  const agendaSource = useMemo(() => {
    if (!focusedDate) return filteredItems
    return filteredItems.filter(it => it.air_date === focusedDate)
  }, [filteredItems, focusedDate])

  const { todayGroups, upcomingGroups, pastGroups } = useMemo(() => {
    const todayList: ScheduleEntry[] = []
    const upcomingList: ScheduleEntry[] = []
    const pastList: ScheduleEntry[] = []
    const pastCutoff = addDaysToISODate(todayStr, -30)

    for (const it of agendaSource) {
      if (it.air_date === todayStr) {
        todayList.push(it)
      } else if (it.air_date > todayStr) {
        upcomingList.push(it)
      } else if (focusedDate || !pastCutoff || it.air_date >= pastCutoff) {
        pastList.push(it)
      }
    }

    return {
      todayGroups: groupScheduleEntriesByDate(todayList),
      upcomingGroups: groupScheduleEntriesByDate(upcomingList),
      pastGroups: groupScheduleEntriesByDate(pastList).reverse(),
    }
  }, [agendaSource, todayStr, focusedDate])

  const itemsByDate = useMemo(() => {
    const map = new Map<string, ScheduleEntry[]>()
    for (const it of filteredItems) {
      const list = map.get(it.air_date) || []
      list.push(it)
      map.set(it.air_date, list)
    }
    return map
  }, [filteredItems])

  const calendarCells = useMemo(
    () => buildMonthCalendarCells(calYear, calMonth),
    [calYear, calMonth],
  )

  const weekDates = useMemo(() => buildWeekDates(todayStr, weekOffset), [todayStr, weekOffset])

  const monthTotalCount = useMemo(() => {
    const prefix = `${calYear}-${pad2(calMonth)}-`
    let count = 0
    for (const it of filteredItems) {
      if (it.air_date.startsWith(prefix)) count++
    }
    return count
  }, [filteredItems, calYear, calMonth])

  const shiftMonth = (delta: number) => {
    let nextMonth = calMonth + delta
    let nextYear = calYear
    if (nextMonth < 1) {
      nextMonth = 12
      nextYear -= 1
    } else if (nextMonth > 12) {
      nextMonth = 1
      nextYear += 1
    }
    setCalYear(nextYear)
    setCalMonth(nextMonth)
  }

  const jumpToToday = (focusInAgenda = false) => {
    const parts = parseISODateParts(todayStr)
    if (parts) {
      setCalYear(parts.year)
      setCalMonth(parts.month)
    }
    setSelectedDate(todayStr)
    if (focusInAgenda) {
      setFocusedDate(prev => (prev === todayStr ? "" : todayStr))
    }
  }

  return (
    <div className="space-y-4">
      {/* Single Compact Toolbar */}
      <div className="flex flex-wrap items-center justify-between gap-2.5 rounded-2xl border border-border bg-card/90 px-3 py-2 shadow-[var(--hg-shadow-card)]">
        <div className="flex flex-wrap items-center gap-2.5">
          <SegmentedControl<ScheduleViewMode>
            value={viewMode}
            onChange={setViewMode}
            options={[
              { value: "agenda", label: "排期列表" },
              { value: "week", label: "周历" },
              { value: "month", label: "月历" },
            ]}
          />

          <div className="hidden sm:flex items-center gap-2 pl-1 text-[12px] text-muted-foreground tabular-nums">
            <span>
              今日 <strong className="font-semibold text-foreground">{stats.todayCount}</strong> 集
            </span>
            <span className="opacity-40">·</span>
            <span>
              未来 7 天 <strong className="font-semibold text-foreground">{stats.weekCount}</strong> 集
            </span>
            <span className="opacity-40">·</span>
            <span>待播 {stats.upcomingCount} 集</span>
          </div>
        </div>

        <div className="flex w-full flex-wrap items-center gap-1.5 sm:w-auto">
          <div className="relative flex w-full items-center sm:w-auto">
            <Search className="pointer-events-none absolute left-2.5 h-3 w-3 text-muted-foreground" />
            <input
              type="text"
              value={searchQuery}
              onChange={e => setSearchQuery(e.target.value)}
              placeholder="筛选剧名..."
              className="h-8 w-full sm:h-7 sm:w-36 sm:focus:w-48 rounded-lg border border-border bg-background/80 pl-7 pr-6 text-[11.5px] text-foreground placeholder:text-muted-foreground/80 outline-none transition-all focus:border-primary/40 focus:bg-background"
            />
            {searchQuery && (
              <button
                type="button"
                onClick={() => setSearchQuery("")}
                aria-label="清除搜索"
                className="absolute right-1.5 inline-flex h-4 w-4 items-center justify-center rounded text-muted-foreground hover:text-foreground cursor-pointer"
              >
                <X className="h-3 w-3" />
              </button>
            )}
          </div>

          <Button
            size="xs"
            variant={onlyPending ? "default" : "outline"}
            onClick={() => setOnlyPending(v => !v)}
          >
            <ListFilter className="h-3 w-3" />
            仅未入库
          </Button>
          <Button
            size="xs"
            variant={onlyActiveSubs ? "default" : "outline"}
            onClick={() => setOnlyActiveSubs(v => !v)}
          >
            仅追更中
          </Button>
          <Button
            size="xs"
            variant="outline"
            disabled={syncing}
            onClick={() => void handleSyncMetadata()}
            title="从 TMDB 拉取最新分集播出日期"
          >
            <RefreshCw className={cn("h-3 w-3", syncing && "animate-spin")} />
            {syncing ? "同步中..." : "同步 TMDB"}
          </Button>
        </div>
      </div>

      {loading ? (
        <div className="rounded-2xl border border-border bg-card p-10 text-center text-xs text-muted-foreground">
          正在加载订阅更新排期...
        </div>
      ) : viewMode === "agenda" ? (
        <ScheduleAgendaView
          totalItemsCount={items.length}
          filteredItemsCount={filteredItems.length}
          agendaSourceCount={agendaSource.length}
          todayStr={todayStr}
          focusedDate={focusedDate}
          showPast={showPast}
          todayGroups={todayGroups}
          upcomingGroups={upcomingGroups}
          pastGroups={pastGroups}
          calYear={calYear}
          calMonth={calMonth}
          monthTotalCount={monthTotalCount}
          calendarCells={calendarCells}
          itemsByDate={itemsByDate}
          onFocusDateToggle={dateStr => setFocusedDate(prev => (prev === dateStr ? "" : dateStr))}
          onClearFocusDate={() => setFocusedDate("")}
          onToggleShowPast={() => setShowPast(v => !v)}
          onShiftMonth={shiftMonth}
          onJumpToToday={() => jumpToToday(true)}
          onOpenSubscription={onOpenSubscription}
        />
      ) : viewMode === "week" ? (
        <ScheduleWeekView
          weekDates={weekDates}
          weekOffset={weekOffset}
          todayStr={todayStr}
          itemsByDate={itemsByDate}
          onShiftWeek={delta => setWeekOffset(v => v + delta)}
          onResetWeek={() => setWeekOffset(0)}
          onOpenSubscription={onOpenSubscription}
        />
      ) : (
        <ScheduleMonthView
          calYear={calYear}
          calMonth={calMonth}
          todayStr={todayStr}
          selectedDate={selectedDate}
          calendarCells={calendarCells}
          itemsByDate={itemsByDate}
          onShiftMonth={shiftMonth}
          onJumpToToday={() => jumpToToday(false)}
          onSelectDate={setSelectedDate}
          onOpenSubscription={onOpenSubscription}
        />
      )}
    </div>
  )
}
