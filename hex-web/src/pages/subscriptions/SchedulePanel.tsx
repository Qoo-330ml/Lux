import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { Check, ListFilter, RefreshCw, Search, X } from "lucide-react"
import { apiFetch, cn } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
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
  const [searchOpen, setSearchOpen] = useState(false)
  const [filterOpen, setFilterOpen] = useState(false)
  const searchInputRef = useRef<HTMLInputElement>(null)
  const filterMenuRef = useRef<HTMLDivElement>(null)
  const [showPast, setShowPast] = useState(false)
  const [focusedDate, setFocusedDate] = useState<string>("")
  const [weekOffset, setWeekOffset] = useState(0)

  useEffect(() => {
    if (searchOpen) searchInputRef.current?.focus()
  }, [searchOpen])

  useEffect(() => {
    if (!filterOpen) return
    const handlePointerDown = (event: MouseEvent) => {
      if (filterMenuRef.current && !filterMenuRef.current.contains(event.target as Node)) {
        setFilterOpen(false)
      }
    }
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setFilterOpen(false)
    }
    document.addEventListener("mousedown", handlePointerDown)
    document.addEventListener("keydown", handleKeyDown)
    return () => {
      document.removeEventListener("mousedown", handlePointerDown)
      document.removeEventListener("keydown", handleKeyDown)
    }
  }, [filterOpen])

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

  const activeFilterCount = (onlyPending ? 1 : 0) + (onlyActiveSubs ? 1 : 0)

  return (
    <div className="space-y-4">
      {/* Frameless Minimalist Schedule Bar */}
      <div className="space-y-2.5">
        <div className="flex items-center justify-between gap-2">
          <div className="flex min-w-0 items-center gap-3">
            <SegmentedControl<ScheduleViewMode>
              value={viewMode}
              onChange={setViewMode}
              options={[
                { value: "agenda", label: "排期" },
                { value: "week", label: "周历" },
                { value: "month", label: "月历" },
              ]}
            />

            <div className="hidden sm:flex items-center gap-2 text-[12px] text-muted-foreground tabular-nums">
              <span>
                今日 <strong className="font-semibold text-foreground">{stats.todayCount}</strong>
              </span>
              <span className="opacity-40">·</span>
              <span>
                近 7 天 <strong className="font-semibold text-foreground">{stats.weekCount}</strong>
              </span>
              <span className="opacity-40">·</span>
              <span>待播 {stats.upcomingCount}</span>
            </div>
          </div>

          <div className="flex shrink-0 items-center gap-0.5 sm:gap-1">
            <button
              type="button"
              onClick={() => {
                if (searchOpen && !searchQuery) setSearchOpen(false)
                else setSearchOpen(true)
              }}
              aria-label="筛选排期剧名"
              title="筛选剧名"
              className={cn(
                "inline-flex h-8 w-8 items-center justify-center rounded-full transition-all duration-150 active:scale-95 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-foreground",
                searchOpen || searchQuery
                  ? "bg-foreground text-background"
                  : "bg-transparent text-muted-foreground hover:bg-secondary/70 hover:text-foreground",
              )}
            >
              <Search className="h-4 w-4" />
            </button>

            <div ref={filterMenuRef} className="relative">
              <button
                type="button"
                onClick={() => setFilterOpen(v => !v)}
                aria-label="排期筛选选项"
                aria-expanded={filterOpen}
                title="筛选条件"
                className={cn(
                  "relative inline-flex h-8 w-8 items-center justify-center rounded-full transition-all duration-150 active:scale-95 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-foreground",
                  filterOpen || activeFilterCount > 0
                    ? "bg-foreground text-background"
                    : "bg-transparent text-muted-foreground hover:bg-secondary/70 hover:text-foreground",
                )}
              >
                <ListFilter className="h-4 w-4" />
                {activeFilterCount > 0 && !filterOpen && (
                  <span className="absolute right-1.5 top-1.5 h-1.5 w-1.5 rounded-full bg-info" />
                )}
              </button>

              {filterOpen && (
                <div
                  role="menu"
                  className="hg-glass absolute right-0 top-10 z-40 w-44 origin-top-right rounded-2xl border-0 p-1.5 shadow-[var(--hg-shadow-elevated)] space-y-0.5"
                >
                  <button
                    type="button"
                    role="menuitemcheckbox"
                    aria-checked={onlyPending}
                    onClick={() => setOnlyPending(v => !v)}
                    className={cn(
                      "flex w-full items-center justify-between rounded-xl px-2.5 py-1.5 text-[12.5px] transition-colors cursor-pointer",
                      onlyPending ? "bg-secondary font-semibold text-foreground" : "text-foreground/85 hover:bg-secondary/70",
                    )}
                  >
                    <span>仅看未入库</span>
                    {onlyPending && <Check className="h-3.5 w-3.5 text-foreground" />}
                  </button>
                  <button
                    type="button"
                    role="menuitemcheckbox"
                    aria-checked={onlyActiveSubs}
                    onClick={() => setOnlyActiveSubs(v => !v)}
                    className={cn(
                      "flex w-full items-center justify-between rounded-xl px-2.5 py-1.5 text-[12.5px] transition-colors cursor-pointer",
                      onlyActiveSubs ? "bg-secondary font-semibold text-foreground" : "text-foreground/85 hover:bg-secondary/70",
                    )}
                  >
                    <span>仅看追更中</span>
                    {onlyActiveSubs && <Check className="h-3.5 w-3.5 text-foreground" />}
                  </button>
                </div>
              )}
            </div>

            <button
              type="button"
              disabled={syncing}
              onClick={() => void handleSyncMetadata()}
              title="从 TMDB 拉取最新分集播出日期"
              aria-label="同步 TMDB 播出排期"
              className="inline-flex h-8 items-center gap-1.5 rounded-full bg-transparent px-2 sm:px-2.5 text-[12px] font-medium text-muted-foreground transition-all duration-150 hover:bg-secondary/70 hover:text-foreground active:scale-95 disabled:opacity-50 cursor-pointer focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-foreground"
            >
              <RefreshCw className={cn("h-4 w-4 sm:h-3.5 sm:w-3.5", syncing && "animate-spin")} />
              <span className="hidden sm:inline">{syncing ? "同步中" : "同步排期"}</span>
            </button>
          </div>
        </div>

        {searchOpen && (
          <div className="relative flex items-center">
            <Search className="pointer-events-none absolute left-3.5 h-3.5 w-3.5 text-muted-foreground" />
            <input
              ref={searchInputRef}
              type="text"
              value={searchQuery}
              onChange={e => setSearchQuery(e.target.value)}
              placeholder="搜索排期中的剧名或分集..."
              className="h-9 w-full rounded-full border-0 bg-secondary/75 pl-9 pr-9 text-[13px] text-foreground placeholder:text-muted-foreground/75 outline-none transition-colors focus:bg-card focus:ring-2 focus:ring-foreground/15"
            />
            <button
              type="button"
              onClick={() => {
                setSearchQuery("")
                setSearchOpen(false)
              }}
              aria-label="清除搜索"
              className="absolute right-2 inline-flex h-6 w-6 items-center justify-center rounded-full text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground cursor-pointer"
            >
              <X className="h-3.5 w-3.5" />
            </button>
          </div>
        )}
      </div>

      {loading ? (
        <div className="rounded-[18px] bg-card p-10 text-center text-xs text-muted-foreground">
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
