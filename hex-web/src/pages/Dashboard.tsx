import { useCallback, useMemo, useState, memo } from "react"
import { useQuery, useQueryClient } from "@tanstack/react-query"
import { Link, useNavigate } from "react-router-dom"
import {
  ChevronRight,
  Film,
  Play,
  Search,
  ShieldAlert,
  Tv,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Skeleton } from "@/components/ui/skeleton"
import AccountMenu from "@/components/AccountMenu"
import { useToast } from "@/lib/toast"
import { apiFetch, cn, isEmbeddedInLux } from "@/lib/utils"
import { usePolling } from "@/lib/usePolling"
import { useServerEvent } from "@/lib/sse"
import { useLayoutContext } from "@/lib/layoutContext"
import { useUiModulePrefs } from "@/lib/uiModules"
import { humanUserName } from "@/lib/userDisplay"
import { TMDB_IMAGE_BASE, subscriptionStatusMeta } from "@/pages/subscriptions/constants"
import type { SubscriptionSummary } from "@/pages/subscriptions/types"
import { SystemResourceCards } from "@/components/dashboard/SystemResourceCards"
import {
  aggregatePlaybackCountsByDate,
  buildPlaybackCalendarMonths,
  getPlaybackHeatLevel,
  takeRecentPlaybackHeatmapWeeks,
  type PlaybackCalendarDay,
  type PlaybackHeatLevel,
} from "./dashboardHeatmap"

interface Status {
  caddy: string
  strm_running: boolean
}

interface EmbyStats {
  available: boolean
  movies: number
  series: number
  users: number
  seven_days_added: number
}

interface EmbyMonitorSession {
  session_id: string
  user_id: string
  user_name: string
  ip: string
  ip_type: string
  network: string
  location: string
  device: string
  client: string
  media: string
  driver: string
  poster_url: string
  position_ticks: number
  runtime_ticks: number
  progress_percent: number
  started_at: string
}

interface EmbyMonitorStatus {
  enabled: boolean
  running: boolean
  emby_configured: boolean
  sessions: EmbyMonitorSession[]
}

interface ScheduledTask {
  id: number
  name: string
  next_at: string
}

interface PlaybackHeatmapPoint {
  date: string
  hour?: number
  count: number
}

interface PlaybackHeatmapWeek {
  start_date: string
  end_date: string
}

interface PlaybackHeatmapData {
  points: PlaybackHeatmapPoint[]
  weeks: PlaybackHeatmapWeek[]
  total: number
  max_count: number
}

const overviewPollIntervalMs = 30000
const RECENT_SUBSCRIPTIONS_LIMIT = 12
const EMPTY_SUBSCRIPTIONS: SubscriptionSummary[] = []
const HEATMAP_WEEKDAYS = ["一", "二", "三", "四", "五", "六", "日"] as const

function formatStartedAt(value: string) {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return "-"
  return date.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" })
}

function formatNextRunTime(value: string) {
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return "-"
  return date.toLocaleString("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  })
}

function normalizePlaybackHeatmap(value: unknown): PlaybackHeatmapData {
  if (!value || typeof value !== "object") {
    return { points: [], weeks: [], total: 0, max_count: 0 }
  }
  const data = value as Partial<PlaybackHeatmapData>
  return {
    points: Array.isArray(data.points)
      ? data.points
          .map(point => ({
            date: String(point.date || ""),
            count: Number(point.count || 0),
          }))
          .filter(point => point.date)
      : [],
    weeks: Array.isArray(data.weeks)
      ? data.weeks
          .map(week => ({
            start_date: String(week.start_date || ""),
            end_date: String(week.end_date || ""),
          }))
          .filter(week => week.start_date && week.end_date)
      : [],
    total: Number(data.total || 0),
    max_count: Number(data.max_count || 0),
  }
}

const heatLevelBg: Record<PlaybackHeatLevel, string> = {
  0: "var(--hg-heat-0)",
  1: "var(--hg-heat-1)",
  2: "var(--hg-heat-2)",
  3: "var(--hg-heat-3)",
  4: "var(--hg-heat-4)",
}

const heatLevelTextClass: Record<PlaybackHeatLevel, string> = {
  0: "text-muted-foreground/85",
  1: "text-foreground font-medium",
  2: "text-foreground dark:text-white font-medium",
  3: "text-white font-semibold",
  4: "text-white font-semibold",
}

const PlaybackHeatmapPanel = memo(function PlaybackHeatmapPanel({
  data,
  loading,
}: {
  data: PlaybackHeatmapData | null
  loading: boolean
}) {
  const [hoveredDay, setHoveredDay] = useState<PlaybackCalendarDay | null>(null)
  const todayKey = useMemo(() => new Date().toLocaleDateString("sv-SE"), [])
  const {
    months,
    totalPlays,
    totalActiveDays,
    maxCount,
    displayRangeStart,
    displayRangeEnd,
  } = useMemo(() => {
    const weeks = takeRecentPlaybackHeatmapWeeks(data?.weeks ?? [])
    const dailyCounts = aggregatePlaybackCountsByDate(data?.points ?? [])
    const nextMonths = buildPlaybackCalendarMonths(weeks, dailyCounts, 3, todayKey)
    const nextTotalPlays = nextMonths.reduce((sum, month) => sum + month.total, 0)
    const nextTotalActiveDays = nextMonths.reduce((sum, month) => sum + month.activeDays, 0)
    let nextMaxCount = 0
    for (const month of nextMonths) {
      for (const day of month.days) {
        if (day.inRange && day.count > nextMaxCount) nextMaxCount = day.count
      }
    }
    const nextDisplayRangeStart =
      nextMonths[0]?.days.find(day => day.inRange)?.date ?? weeks[0]?.start_date ?? ""
    const nextDisplayRangeEnd =
      nextMonths[nextMonths.length - 1]?.days.reduce<string>(
        (latest, day) => (day.inRange ? day.date : latest),
        "",
      ) ||
      weeks[weeks.length - 1]?.end_date ||
      ""
    return {
      months: nextMonths,
      totalPlays: nextTotalPlays,
      totalActiveDays: nextTotalActiveDays,
      maxCount: nextMaxCount,
      displayRangeStart: nextDisplayRangeStart,
      displayRangeEnd: nextDisplayRangeEnd,
    }
  }, [data, todayKey])

  const formatHoveredDay = useCallback((day: PlaybackCalendarDay) => {
    const [year, month, dom] = day.date.split("-").map(Number)
    const parsed = Number.isInteger(year) && Number.isInteger(month) && Number.isInteger(dom)
      ? new Date(Date.UTC(year, month - 1, dom))
      : null
    const dow = parsed ? `（周${HEATMAP_WEEKDAYS[(parsed.getUTCDay() + 6) % 7]}）` : ""
    return `${day.date}${dow} · ${day.count} 次播放`
  }, [])

  return (
    <section className="space-y-3.5">
      <div className="flex items-baseline justify-between gap-3">
        <h2 className="hg-section-title">近三月播放日历</h2>
        <span className="text-[12.5px] font-medium text-muted-foreground tabular-nums">
          {loading ? "读取中..." : `总计 ${totalPlays} 次`}
        </span>
      </div>
      {/* Frameless — sits directly on pure white/black canvas */}
      <div className="pt-0.5">
        {loading ? (
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-3">
            {Array.from({ length: 3 }).map((_, i) => (
              <Skeleton key={i} className="h-[208px] w-full rounded-xl" />
            ))}
          </div>
        ) : months.length ? (
          <div className="space-y-3">
            <div className="@container">
              <div
                className="grid grid-cols-1 gap-3 @[540px]:grid-cols-3"
                role="group"
                aria-label="近三个月每日播放日历热力"
                onMouseLeave={() => setHoveredDay(null)}
              >
                {months.map(month => (
                  <div
                    key={month.key}
                    className="rounded-xl bg-secondary/65 p-3 dark:bg-[#111113]"
                  >
                    <div className="mb-2 flex items-baseline justify-between gap-2">
                      <span className="text-[12.5px] font-semibold tracking-tight text-foreground">
                        {month.label}
                      </span>
                      <span className="font-mono text-[11px] text-muted-foreground tabular-nums">
                        {month.total} 次
                      </span>
                    </div>
                    <div className="grid grid-cols-7 gap-1">
                      {HEATMAP_WEEKDAYS.map(day => (
                        <div
                          key={day}
                          className="pb-0.5 text-center text-[10px] leading-3 text-muted-foreground"
                        >
                          {day}
                        </div>
                      ))}
                      {Array.from({ length: month.leadingEmptyDays }).map((_, idx) => (
                        <div key={`empty-${month.key}-${idx}`} aria-hidden="true" />
                      ))}
                      {month.days.map(day => {
                        const level = day.inRange ? getPlaybackHeatLevel(day.count, maxCount) : 0
                        const isToday = day.date === todayKey
                        return (
                          <button
                            key={day.date}
                            type="button"
                            disabled={!day.inRange}
                            onMouseEnter={() => day.inRange && setHoveredDay(day)}
                            onFocus={() => day.inRange && setHoveredDay(day)}
                            onBlur={() => setHoveredDay(prev => (prev?.date === day.date ? null : prev))}
                            style={day.inRange ? { backgroundColor: heatLevelBg[level] } : undefined}
                            className={cn(
                              "flex aspect-square w-full items-center justify-center rounded-[5px] font-mono text-[10px] leading-none tabular-nums transition-transform",
                              day.inRange
                                ? cn(
                                    heatLevelTextClass[level],
                                    "cursor-default hover:scale-105 focus-visible:outline-none focus-visible:ring-1.5 focus-visible:ring-primary",
                                  )
                                : "cursor-default bg-transparent text-muted-foreground/30",
                              isToday &&
                                "ring-1.5 ring-primary ring-offset-1 ring-offset-secondary dark:ring-offset-[#111113]",
                            )}
                            title={
                              day.inRange
                                ? `${day.date}：${day.count} 次播放`
                                : day.date > todayKey
                                  ? `${day.date}（尚未到来）`
                                  : `${day.date}（统计区间外）`
                            }
                          >
                            {day.dayOfMonth}
                          </button>
                        )
                      })}
                    </div>
                  </div>
                ))}
              </div>
            </div>
            <div className="flex flex-wrap items-center justify-between gap-2 text-[11px] text-muted-foreground">
              <span className="font-mono">
                {hoveredDay
                  ? formatHoveredDay(hoveredDay)
                  : `${displayRangeStart} → ${displayRangeEnd} · 活跃 ${totalActiveDays} 天`}
              </span>
              <div className="flex items-center gap-1">
                <span>少</span>
                {([0, 1, 2, 3, 4] as const).map(level => (
                  <span
                    key={level}
                    style={{ backgroundColor: heatLevelBg[level] }}
                    className="h-2.5 w-2.5 rounded-[3px]"
                  />
                ))}
                <span>多</span>
              </div>
            </div>
          </div>
        ) : (
          <EmptyState title="暂无播放热力数据" className="border-0 bg-transparent py-6" />
        )}
      </div>
    </section>
  )
})

export default function DashboardPage() {
  const embedded = isEmbeddedInLux()
  const { toast } = useToast()
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const layoutCtx = useLayoutContext()
  const [modulePrefs] = useUiModulePrefs()

  const [status, setStatus] = useState<Status | null>(null)
  const [embyStats, setEmbyStats] = useState<EmbyStats | null>(null)
  const [embyMonitor, setEmbyMonitor] = useState<EmbyMonitorStatus | null>(null)
  const [scheduledTasks, setScheduledTasks] = useState<ScheduledTask[]>([])
  const [playbackHeatmap, setPlaybackHeatmap] = useState<PlaybackHeatmapData | null>(null)
  const [embyLoading, setEmbyLoading] = useState(true)
  const [embyMonitorLoading, setEmbyMonitorLoading] = useState(true)
  const [scheduledTasksLoading, setScheduledTasksLoading] = useState(true)
  const [playbackHeatmapLoading, setPlaybackHeatmapLoading] = useState(true)
  const [runningScheduledTaskID, setRunningScheduledTaskID] = useState<number | null>(null)

  const recentSubscriptionsQuery = useQuery({
    queryKey: ["hex", "dashboard", "recent-subscriptions", RECENT_SUBSCRIPTIONS_LIMIT] as const,
    enabled: modulePrefs.subscriptions,
    staleTime: 30_000,
    retry: false,
    queryFn: async ({ signal }) => {
      const res = await apiFetch(
        `/api/subscriptions?status=all&limit=${RECENT_SUBSCRIPTIONS_LIMIT}`,
        { signal },
      )
      if (!res.ok) return EMPTY_SUBSCRIPTIONS
      const data = await res.json().catch(() => null)
      return Array.isArray(data?.subscriptions)
        ? (data.subscriptions as SubscriptionSummary[]).slice(0, RECENT_SUBSCRIPTIONS_LIMIT)
        : EMPTY_SUBSCRIPTIONS
    },
  })
  const subscriptions = modulePrefs.subscriptions
    ? (recentSubscriptionsQuery.data ?? EMPTY_SUBSCRIPTIONS)
    : EMPTY_SUBSCRIPTIONS

  const fetchDashboardOverview = useCallback((signal?: AbortSignal) => {
    return apiFetch("/api/dashboard/overview?scope=panels", signal ? { signal } : undefined)
      .then(async r => {
        if (!r.ok) return null
        return r.json()
      })
      .then(data => {
        if (!data) return
        setStatus(data.status || null)
        setEmbyStats(data.emby_stats || { available: false, movies: 0, series: 0, users: 0, seven_days_added: 0 })
        setEmbyMonitor(data.emby_monitor || { enabled: false, running: false, emby_configured: false, sessions: [] })
        setScheduledTasks(Array.isArray(data.scheduled_tasks) ? data.scheduled_tasks : [])
        setPlaybackHeatmap(normalizePlaybackHeatmap(data.playback_heatmap || {}))
      })
      .catch(() => undefined)
      .finally(() => {
        setEmbyLoading(false)
        setEmbyMonitorLoading(false)
        setScheduledTasksLoading(false)
        setPlaybackHeatmapLoading(false)
      })
  }, [])

  const fetchScheduledTasks = useCallback(() => {
    apiFetch("/api/tasks/scheduler")
      .then(async r => {
        if (!r.ok) throw new Error(`HTTP ${r.status}`)
        return r.json()
      })
      .then(data => setScheduledTasks(Array.isArray(data.tasks) ? data.tasks : []))
      .catch(err => {
        console.error("Failed to fetch scheduled tasks:", err)
      })
      .finally(() => setScheduledTasksLoading(false))
  }, [])

  const runScheduledTask = useCallback(async (task: ScheduledTask) => {
    setRunningScheduledTaskID(task.id)
    try {
      const res = await apiFetch(`/api/tasks/scheduler/${task.id}/run`, { method: "POST" })
      if (!res.ok) {
        const data = await res.json().catch(() => ({}))
        throw new Error(data.error || "任务触发失败")
      }
      toast({ text: `已触发：${task.name}`, variant: "success" })
      fetchScheduledTasks()
    } catch (error) {
      toast({ text: error instanceof Error ? error.message : "任务触发失败", variant: "error" })
    } finally {
      setRunningScheduledTaskID(null)
    }
  }, [fetchScheduledTasks, toast])

  usePolling(fetchDashboardOverview, overviewPollIntervalMs)
  useServerEvent(["dashboard", "playback", "emby", "strm", "config"], () => {
    void fetchDashboardOverview()
  }, { debounceMs: 400 })
  useServerEvent(["subscriptions", "config"], () => {
    void queryClient.invalidateQueries({
      queryKey: ["hex", "dashboard", "recent-subscriptions"],
    })
  }, { enabled: modulePrefs.subscriptions, debounceMs: 400 })

  const caddyRunning = status?.caddy === "running" || status?.caddy === "ok"
  const sessions = embyMonitor?.sessions ?? []
  const userNetworks = new Map<string, Set<string>>()
  for (const session of sessions) {
    const key = session.user_id || session.user_name
    if (!key) continue
    if (!userNetworks.has(key)) userNetworks.set(key, new Set())
    if (session.network || session.ip) userNetworks.get(key)?.add(session.network || session.ip)
  }

  return (
    <div className="space-y-7">
      {/* Apple Podcasts Frameless Hero Header — Large Title + Inline Metadata Strip (ZERO KPI Boxes) */}
      <header className="space-y-2.5">
        <div className="flex items-center justify-between gap-3">
          <h1 className="hg-page-title">主页</h1>
          {/* Mobile iOS Apple Podcasts Top-Right Controls: Search + Avatar directly beside Large Title */}
          {layoutCtx && (
            <div className="flex shrink-0 items-center gap-2 lg:hidden">
              <button
                type="button"
                onClick={layoutCtx.openCmdk}
                className="flex h-8 w-8 items-center justify-center rounded-full bg-secondary text-muted-foreground transition-colors hover:text-foreground cursor-pointer"
                aria-label="搜索页面或设置 (⌘K)"
              >
                <Search className="h-4 w-4" />
              </button>
              <AccountMenu
                profile={layoutCtx.profile}
                avatarOnly
                placement="bottom"
                onOpenAccountSettings={() => navigate("/settings/general")}
              />
            </div>
          )}
        </div>

        {/* Calm Frameless Inline Telemetry Strip */}
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[13px] text-muted-foreground tabular-nums">
          <Link
            to="/settings/general"
            className="inline-flex items-center gap-1.5 transition-colors hover:text-foreground"
          >
            <span className={`h-2 w-2 shrink-0 rounded-full ${caddyRunning ? "bg-success" : "bg-destructive"}`} />
            <span>Caddy</span>
            <span className="font-medium text-foreground">{status?.caddy || "检测中"}</span>
          </Link>
          <span className="text-muted-foreground/40">·</span>
          <Link
            to="/emby"
            state={{ from: "/" }}
            className="inline-flex items-center gap-1.5 transition-colors hover:text-foreground"
          >
            <span className={`h-2 w-2 shrink-0 rounded-full ${embyStats?.available ? "bg-success" : "bg-muted-foreground/50"}`} />
            <span>{embedded ? "媒体库" : "Emby"}</span>
            <span className="font-medium text-foreground">{embyStats?.available ? "在线" : "未连接"}</span>
          </Link>

          {!embyLoading && embyStats?.available && (
            <>
              <span className="text-muted-foreground/40">·</span>
              <span>
                电影 <strong className="font-semibold text-foreground">{embyStats.movies.toLocaleString()}</strong>
              </span>
              <span className="text-muted-foreground/40">·</span>
              <span>
                剧集 <strong className="font-semibold text-foreground">{embyStats.series.toLocaleString()}</strong>
              </span>
              <span className="text-muted-foreground/40">·</span>
              <span>
                用户 <strong className="font-semibold text-foreground">{embyStats.users.toLocaleString()}</strong>
              </span>
              <span className="text-muted-foreground/40">·</span>
              <span>
                近 7 日 <strong className="font-semibold text-primary">+{embyStats.seven_days_added || 0}</strong> 集
              </span>
            </>
          )}
        </div>
      </header>

      {/* Editorial Rail 1: 正在播放 › (Apple Podcasts Up Next Horizontal Shelf) */}
      <section className="space-y-3.5" aria-label="正在播放">
        <div className="hg-section-head">
          <Link
            to="/emby"
            state={{ from: "/" }}
            className="group inline-flex items-center gap-1 text-foreground transition-opacity hover:opacity-80"
          >
            <h2 className="hg-section-title">正在播放</h2>
            <ChevronRight className="h-5 w-5 text-muted-foreground transition-transform group-hover:translate-x-0.5" />
          </Link>
          {sessions.length > 0 && (
            <span className="inline-flex items-center gap-1.5 text-[12.5px] font-semibold text-primary tabular-nums">
              <span className="h-1.5 w-1.5 rounded-full bg-primary animate-pulse" />
              {sessions.length} 路活跃
            </span>
          )}
        </div>

        {embyMonitorLoading ? (
          <div className="hg-rail no-scrollbar">
            <Skeleton className="h-[104px] w-[310px] shrink-0 rounded-[12px]" />
            <Skeleton className="h-[104px] w-[310px] shrink-0 rounded-[12px]" />
          </div>
        ) : !embyMonitor?.emby_configured && !embedded ? (
          <div className="flex flex-wrap items-center justify-between gap-2 py-2 text-[13.5px] text-muted-foreground">
            <span>尚未配置 Emby 服务器，接入后这里将展示实时播放海报与进度。</span>
            <Link to="/emby?tab=settings" className="shrink-0 font-medium text-primary hover:underline">
              前往配置 ›
            </Link>
          </div>
        ) : !embyMonitor?.enabled ? (
          <div className="flex flex-wrap items-center justify-between gap-2 py-2 text-[13.5px] text-muted-foreground">
            <span>播放会话监控未启用</span>
            <Link to="/emby?tab=settings" className="shrink-0 font-medium text-primary hover:underline">
              开启监控 ›
            </Link>
          </div>
        ) : sessions.length === 0 ? (
          <div className="flex items-center gap-2 py-2 text-[13.5px] text-muted-foreground">
            <span className="h-2 w-2 shrink-0 rounded-full bg-muted-foreground/35" />
            <span>当前暂无活跃播放会话</span>
          </div>
        ) : (
          <div className="hg-rail no-scrollbar -mx-1 px-1">
            {sessions.map(session => {
              const networkCount = userNetworks.get(session.user_id || session.user_name)?.size ?? 0
              const risky = networkCount > 1
              const progress = Math.max(0, Math.min(100, session.progress_percent || 0))
              const hasProgress = (session.runtime_ticks || 0) > 0
              const userName = humanUserName(session.user_id, session.user_name)
              return (
                <article
                  key={session.session_id}
                  onClick={() => navigate("/emby", { state: { from: "/" } })}
                  className="group flex w-[300px] sm:w-[340px] shrink-0 items-stretch gap-3.5 rounded-[12px] p-2 -ml-2 transition-colors hover:bg-[var(--color-surface-hover)] cursor-pointer"
                >
                  {/* Pure 2:3 Poster Frame — Zero Overlay Stickers */}
                  <div className="hg-poster-frame aspect-[2/3] w-[68px] shrink-0">
                    {session.poster_url ? (
                      <img
                        src={session.poster_url}
                        alt={session.media}
                        className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
                        loading="lazy"
                        decoding="async"
                      />
                    ) : (
                      <div className="flex h-full w-full items-center justify-center bg-secondary text-muted-foreground/70">
                        <Film className="h-5 w-5" />
                      </div>
                    )}
                  </div>

                  {/* Clean Editorial Metadata */}
                  <div className="flex min-w-0 flex-1 flex-col justify-between py-0.5">
                    <div className="space-y-1">
                      <div className="flex items-center gap-2 text-[11px] font-semibold">
                        <span className="font-mono text-primary">{session.driver || "302"}</span>
                        {risky && (
                          <span className="inline-flex items-center gap-0.5 text-destructive">
                            <ShieldAlert className="h-3 w-3" />多 IP
                          </span>
                        )}
                        <span className="ml-auto shrink-0 font-normal text-muted-foreground tabular-nums">
                          {formatStartedAt(session.started_at)}
                        </span>
                      </div>

                      <h3
                        className="line-clamp-2 break-words text-[14.5px] font-semibold leading-[1.3] tracking-[-0.015em] text-foreground"
                        title={session.media}
                      >
                        {session.media || "未知媒体"}
                      </h3>

                      <div className="truncate text-[12px] text-muted-foreground">
                        <span className="font-medium text-foreground/85">{userName}</span>
                        {" · "}
                        {session.client || session.device || "未知设备"}
                      </div>
                    </div>

                    <div className="space-y-1">
                      <div className="truncate font-mono text-[11px] text-muted-foreground/80 tabular-nums">
                        {session.ip || "-"}{session.location ? ` · ${session.location}` : ""}
                      </div>
                      <div className="flex items-center gap-2">
                        <div className="h-[3px] flex-1 overflow-hidden rounded-full bg-secondary">
                          <div
                            className="h-full rounded-full bg-primary transition-all"
                            style={{ width: hasProgress ? `${progress}%` : "0%" }}
                          />
                        </div>
                        <span className="w-7 shrink-0 text-right text-[11px] font-medium text-muted-foreground tabular-nums">
                          {hasProgress ? `${Math.round(progress)}%` : "-"}
                        </span>
                      </div>
                    </div>
                  </div>
                </article>
              )
            })}
          </div>
        )}
      </section>

      {/* Editorial Rail 2: 正在追更 › (Pure Zero-Sticker 2:3 Poster Shelf — Apple Podcasts Signature) */}
      {modulePrefs.subscriptions && subscriptions.length > 0 && (
        <section className="space-y-3.5" aria-label="正在追更">
          <div className="hg-section-head">
            <Link
              to="/discover"
              className="group inline-flex items-center gap-1 text-foreground transition-opacity hover:opacity-80"
            >
              <h2 className="hg-section-title">正在追更</h2>
              <ChevronRight className="h-5 w-5 text-muted-foreground transition-transform group-hover:translate-x-0.5" />
            </Link>
            <span className="text-[12.5px] text-muted-foreground tabular-nums">
              {subscriptions.length} 部订阅
            </span>
          </div>

          <div className="hg-rail no-scrollbar">
            {subscriptions.map(sub => {
              const total = sub.total_units || 0
              const donePct = total > 0 ? Math.min(100, Math.round((sub.fulfilled_units / total) * 100)) : 0
              const stMeta = subscriptionStatusMeta(sub.status)
              return (
                <Link
                  key={sub.id}
                  to="/discover"
                  className="group flex w-[124px] sm:w-[146px] shrink-0 flex-col"
                >
                  {/* 100% Pure 2:3 Poster — Zero Stickers, Zero Bottom Scrim */}
                  <div className="hg-poster-frame aspect-[2/3] w-full transition-transform duration-200 group-hover:-translate-y-0.5">
                    {sub.poster_path ? (
                      <img
                        src={`${TMDB_IMAGE_BASE}${sub.poster_path}`}
                        alt={sub.title}
                        loading="lazy"
                        decoding="async"
                        className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
                      />
                    ) : (
                      <div className="flex h-full w-full flex-col items-center justify-center gap-2 bg-secondary p-3 text-center text-muted-foreground">
                        {sub.kind === "movie" ? <Film className="h-6 w-6 opacity-60" /> : <Tv className="h-6 w-6 opacity-60" />}
                        <span className="line-clamp-3 break-words text-[11px] font-semibold text-foreground/80">
                          {sub.title}
                        </span>
                      </div>
                    )}
                  </div>

                  {/* Clean Metadata Underneath */}
                  <div className="mt-2 min-w-0 space-y-1">
                    <h3
                      className="line-clamp-2 break-words text-[13px] font-semibold leading-[1.32] tracking-[-0.015em] text-foreground"
                      title={sub.title}
                    >
                      {sub.title}
                    </h3>
                    <div className="flex items-center gap-1.5 text-[11px] text-muted-foreground tabular-nums">
                      <span className={cn("h-1.5 w-1.5 shrink-0 rounded-full", stMeta.dotClass)} />
                      <span className="truncate">
                        {sub.fulfilled_units}/{sub.total_units} · {stMeta.label}
                      </span>
                    </div>
                    <div className="h-[2.5px] w-full overflow-hidden rounded-full bg-secondary">
                      <div
                        className="h-full rounded-full bg-primary transition-all"
                        style={{ width: `${donePct}%` }}
                      />
                    </div>
                  </div>
                </Link>
              )
            })}
          </div>
        </section>
      )}

      {/* Editorial Section 3: Frameless Heatmap + Scheduled Tasks Hairline List */}
      <div className="hg-section-head !block">
        <div className="grid gap-8 lg:grid-cols-[minmax(0,1fr)_340px]">
          <div className="min-w-0">
            <PlaybackHeatmapPanel data={playbackHeatmap} loading={playbackHeatmapLoading} />
          </div>

          <aside className="min-w-0 space-y-3">
            <div className="flex items-baseline justify-between gap-3">
              <h2 className="hg-section-title">计划任务</h2>
              <span className="text-[12.5px] font-medium text-muted-foreground tabular-nums">
                {scheduledTasksLoading ? "..." : `${scheduledTasks.length} 项`}
              </span>
            </div>

            <div className="max-h-[320px] divide-y divide-border overflow-y-auto">
              {scheduledTasksLoading ? (
                <div className="space-y-2.5 py-2">
                  {Array.from({ length: 4 }).map((_, i) => (
                    <Skeleton key={i} className="h-10 w-full rounded-lg" />
                  ))}
                </div>
              ) : scheduledTasks.length === 0 ? (
                <EmptyState title="暂无计划任务" className="border-0 bg-transparent py-8" />
              ) : (
                scheduledTasks.map((task, idx) => (
                  <div
                    key={`${task.name}-${task.next_at}-${idx}`}
                    className="flex items-center justify-between gap-3 py-2.5 transition-colors"
                  >
                    <div className="min-w-0 flex-1">
                      <div className="truncate text-[13.5px] font-medium text-foreground" title={task.name}>
                        {task.name}
                      </div>
                      <div className="mt-0.5 text-[11.5px] text-muted-foreground tabular-nums">
                        下次 {formatNextRunTime(task.next_at)}
                      </div>
                    </div>
                    <Button
                      type="button"
                      variant="secondary"
                      size="xs"
                      className="shrink-0 rounded-full px-3"
                      disabled={runningScheduledTaskID === task.id}
                      onClick={() => runScheduledTask(task)}
                    >
                      <Play className="h-3 w-3 text-primary" />
                      执行
                    </Button>
                  </div>
                ))
              )}
            </div>
          </aside>
        </div>
      </div>

      {/* Editorial Section 4: Frameless Host Resource Telemetry */}
      <section className="space-y-4">
        <div className="hg-section-head">
          <h2 className="hg-section-title">主机资源</h2>
        </div>
        <SystemResourceCards />
      </section>
    </div>
  )
}
