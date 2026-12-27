import { useCallback, useEffect, useState } from "react"
import {
  ArrowRight,
  CalendarClock,
  Film,
  Lock,
  RefreshCw,
  Unlock,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { apiQuery } from "@/lib/query"
import { getErrorMessage } from "@/lib/config"
import { useServerEvent } from "@/lib/sse"
import { useToast } from "@/lib/toast"

interface RescheduleItem {
  id: number
  subscription_id: number
  title: string
  season_number: number
  episode_number: number
  episode_name?: string
  air_date: string
  previous_air_date: string
  platform?: string
  rescheduled_count: number
  last_rescheduled_at?: string
}

interface MovieScheduleItem {
  id: number
  subscription_id: number
  title: string
  release_date: string
  previous_release_date?: string
  phase: "pending_release" | "release_window" | "active" | "completed" | string
  grace_days: number
  rescheduled_count: number
}

interface EpisodeClaimRow {
  id: number
  scope_key: string
  episode: number
  subscription_id: number
  source_type: string
  owner: string
  task_id?: string
  expires_at?: string
}

const MOVIE_PHASE_META: Record<string, { label: string; variant: "outline" | "warning" | "blue" | "success" }> = {
  pending_release: { label: "待上映", variant: "outline" },
  release_window: { label: "上映窗口", variant: "warning" },
  active: { label: "积极搜源", variant: "blue" },
  completed: { label: "已入库", variant: "success" },
}

interface Props {
  variant?: "default" | "compact"
  onOpenSubscription?: (subscriptionId: number) => void
}

function shortMMDD(dateStr?: string): string {
  if (!dateStr) return "待定"
  const parts = dateStr.split("-")
  if (parts.length === 3) return `${parts[1]}-${parts[2]}`
  return dateStr
}

export default function ScheduleReschedulesCard({
  variant = "default",
  onOpenSubscription,
}: Props = {}) {
  const { toast } = useToast()
  const [rescheduled, setRescheduled] = useState<RescheduleItem[]>([])
  const [movieScheds, setMovieScheds] = useState<MovieScheduleItem[]>([])
  const [claims, setClaims] = useState<EpisodeClaimRow[]>([])
  const [loading, setLoading] = useState(false)

  const refresh = useCallback(async () => {
    setLoading(true)
    try {
      const [schedData, claimData] = await Promise.all([
        apiQuery<{ rescheduled: RescheduleItem[]; movie_schedules: MovieScheduleItem[] }>(
          "/api/subscriptions/schedule/reschedules",
        ),
        apiQuery<{ claims: EpisodeClaimRow[] }>("/api/subscriptions/claims"),
      ])
      setRescheduled(schedData.rescheduled || [])
      setMovieScheds(schedData.movie_schedules || [])
      setClaims(claimData.claims || [])
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载排播与抢占锁失败") })
    } finally {
      setLoading(false)
    }
  }, [toast])

  useEffect(() => {
    void refresh()
  }, [refresh])

  useServerEvent(["subscriptions", "downloads"], () => {
    void refresh()
  })

  const releaseClaim = async (id: number) => {
    try {
      await apiQuery(`/api/subscriptions/claims/${id}`, { method: "DELETE" })
      toast({ variant: "success", text: `已释放单集抢占锁 #${id}` })
      void refresh()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "解锁失败") })
    }
  }

  if (variant === "compact") {
    return (
      <div className="rounded-2xl border border-border bg-card/90 p-3.5 shadow-[var(--hg-shadow-card)] space-y-3">
        <div className="flex items-center justify-between gap-2">
          <div className="flex items-center gap-1.5">
            <CalendarClock className="h-3.5 w-3.5 text-primary" />
            <h3 className="text-[12.5px] font-semibold text-foreground">排播与调度监控</h3>
          </div>
          <Button
            variant="ghost"
            size="icon-sm"
            className="h-6 w-6 text-muted-foreground"
            onClick={() => void refresh()}
            disabled={loading}
            title="刷新排播改期与抢占锁"
          >
            <RefreshCw className={`h-3 w-3 ${loading ? "animate-spin" : ""}`} />
          </Button>
        </div>

        {/* Section 1: Reschedules */}
        <div className="space-y-1.5">
          <div className="flex items-center justify-between text-[11px] font-medium text-muted-foreground">
            <span>排播改期</span>
            <span className="tabular-nums">{rescheduled.length}</span>
          </div>
          {rescheduled.length === 0 ? (
            <p className="text-[11px] text-muted-foreground/75">暂无改期记录</p>
          ) : (
            <div className="space-y-1 max-h-36 overflow-y-auto">
              {rescheduled.map(item => (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => onOpenSubscription?.(item.subscription_id)}
                  className="flex w-full items-center justify-between gap-2 rounded-lg bg-secondary/70 px-2 py-1.5 text-left text-[11.5px] transition-colors hover:bg-secondary cursor-pointer"
                  title={`${item.title} S${String(item.season_number).padStart(2, "0")}E${String(item.episode_number).padStart(2, "0")}：${item.previous_air_date} → ${item.air_date}`}
                >
                  <span className="min-w-0 truncate font-medium text-foreground">
                    {item.title} S{String(item.season_number).padStart(2, "0")}E{String(item.episode_number).padStart(2, "0")}
                  </span>
                  <span className="shrink-0 rounded-full bg-amber-500/15 px-1.5 py-0.5 font-mono text-[10px] font-semibold text-amber-700 dark:text-amber-300 tabular-nums">
                    {shortMMDD(item.previous_air_date)}→{shortMMDD(item.air_date)}
                  </span>
                </button>
              ))}
            </div>
          )}
        </div>

        {/* Section 2: Movie schedules */}
        <div className="space-y-1.5 border-t border-border/70 pt-2.5">
          <div className="flex items-center justify-between text-[11px] font-medium text-muted-foreground">
            <span>电影档期</span>
            <span className="tabular-nums">{movieScheds.length}</span>
          </div>
          {movieScheds.length === 0 ? (
            <p className="text-[11px] text-muted-foreground/75">暂无电影调度</p>
          ) : (
            <div className="space-y-1 max-h-36 overflow-y-auto">
              {movieScheds.map(ms => {
                const meta = MOVIE_PHASE_META[ms.phase] || { label: ms.phase, variant: "outline" as const }
                return (
                  <button
                    key={ms.id}
                    type="button"
                    onClick={() => onOpenSubscription?.(ms.subscription_id)}
                    className="flex w-full items-center justify-between gap-2 rounded-lg bg-secondary/70 px-2 py-1.5 text-left text-[11.5px] transition-colors hover:bg-secondary cursor-pointer"
                    title={`${ms.title || `订阅 #${ms.subscription_id}`} · 档期 ${ms.release_date || "待定"}`}
                  >
                    <span className="min-w-0 truncate font-medium text-foreground">
                      {ms.title || `订阅 #${ms.subscription_id}`}
                    </span>
                    <Badge variant={meta.variant} className="shrink-0 text-[10px]">
                      {meta.label}
                    </Badge>
                  </button>
                )
              })}
            </div>
          )}
        </div>

        {/* Section 3: Active claims */}
        <div className="space-y-1.5 border-t border-border/70 pt-2.5">
          <div className="flex items-center justify-between text-[11px] font-medium text-muted-foreground">
            <span>活跃抢占锁</span>
            <span className="tabular-nums">{claims.length}</span>
          </div>
          {claims.length === 0 ? (
            <p className="text-[11px] text-muted-foreground/75">当前无活跃并发锁</p>
          ) : (
            <div className="space-y-1 max-h-36 overflow-y-auto">
              {claims.map(c => (
                <div
                  key={c.id}
                  className="flex items-center justify-between gap-2 rounded-lg bg-secondary/70 px-2 py-1.5 text-[11.5px]"
                >
                  <div className="min-w-0">
                    <div className="truncate font-mono text-[11px] font-medium text-foreground">
                      {c.scope_key} · E{String(c.episode).padStart(2, "0")}
                    </div>
                    <div className="truncate text-[10px] text-muted-foreground">
                      {c.source_type} · {c.owner}
                    </div>
                  </div>
                  <Button
                    variant="ghost"
                    size="xs"
                    className="h-6 px-1.5 text-[10.5px] text-primary shrink-0"
                    onClick={() => void releaseClaim(c.id)}
                  >
                    <Unlock className="h-3 w-3" />
                    解锁
                  </Button>
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    )
  }

  return (
    <div className="rounded-3xl border border-border/70 bg-card/65 backdrop-blur-xl p-5 space-y-5">
      <div className="flex items-start justify-between gap-3">
        <div className="flex min-w-0 flex-1 items-start gap-2.5">
          <div className="h-9 w-9 shrink-0 rounded-2xl bg-primary/12 text-primary flex items-center justify-center">
            <CalendarClock className="h-4.5 w-4.5" />
          </div>
          <div className="min-w-0">
            <h3 className="text-sm font-semibold">排播改期追踪 · 电影档期阶段 · 单集抢占锁</h3>
            <p className="text-xs text-muted-foreground">
              自动记录 TMDB 调档历史，并在多源并发投递时通过数据库唯一锁防止同集重复下载
            </p>
          </div>
        </div>
        <Button variant="ghost" size="sm" className="shrink-0" onClick={() => void refresh()} disabled={loading}>
          <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
        </Button>
      </div>

      <div className="grid grid-cols-1 lg:grid-cols-3 gap-4">
        {/* Column 1: Rescheduled TV episodes */}
        <div className="rounded-2xl border border-border/60 bg-background/45 p-3.5 space-y-2.5">
          <div className="flex items-center justify-between">
            <span className="text-xs font-semibold flex items-center gap-1.5">
              <CalendarClock className="h-3.5 w-3.5 text-amber-500" />
              剧集排播改期
            </span>
            <Badge variant={rescheduled.length > 0 ? "warning" : "outline"}>{rescheduled.length}</Badge>
          </div>
          {rescheduled.length === 0 ? (
            <EmptyState
              icon={<CalendarClock className="h-5 w-5 text-muted-foreground/60" />}
              title="暂无改期记录"
              description="刷新元数据检测到播期变动时自动记录"
            />
          ) : (
            <div className="space-y-2 max-h-56 overflow-y-auto pr-1">
              {rescheduled.map((item) => (
                <div key={item.id} className="rounded-xl border border-border/50 bg-card/60 p-2.5 text-xs space-y-1">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-medium truncate">
                      {item.title} · S{String(item.season_number).padStart(2, "0")}E
                      {String(item.episode_number).padStart(2, "0")}
                    </span>
                    <Badge variant="warning" className="text-[10px] shrink-0">
                      改期 ×{item.rescheduled_count}
                    </Badge>
                  </div>
                  <div className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5 text-[11px] font-mono text-muted-foreground">
                    <span className="line-through opacity-70">{item.previous_air_date}</span>
                    <ArrowRight className="h-3 w-3 shrink-0 text-amber-500" />
                    <span className="text-foreground font-semibold">{item.air_date}</span>
                    {item.platform && <span className="font-sans break-words">· {item.platform}</span>}
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>

        {/* Column 2: Movie phased schedules */}
        <div className="rounded-2xl border border-border/60 bg-background/45 p-3.5 space-y-2.5">
          <div className="flex items-center justify-between">
            <span className="text-xs font-semibold flex items-center gap-1.5">
              <Film className="h-3.5 w-3.5 text-sky-500" />
              电影分阶段调度
            </span>
            <Badge variant="outline">{movieScheds.length}</Badge>
          </div>
          {movieScheds.length === 0 ? (
            <EmptyState
              icon={<Film className="h-5 w-5 text-muted-foreground/60" />}
              title="暂无电影调度"
              description="添加电影订阅后自动按上映窗口分阶段搜源"
            />
          ) : (
            <div className="space-y-2 max-h-56 overflow-y-auto pr-1">
              {movieScheds.map((ms) => {
                const meta = MOVIE_PHASE_META[ms.phase] || { label: ms.phase, variant: "outline" as const }
                return (
                  <div key={ms.id} className="rounded-xl border border-border/50 bg-card/60 p-2.5 text-xs space-y-1">
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-medium truncate">{ms.title || `订阅 #${ms.subscription_id}`}</span>
                      <Badge variant={meta.variant} className="text-[10px] shrink-0">
                        {meta.label}
                      </Badge>
                    </div>
                    <div className="text-[11px] text-muted-foreground flex flex-wrap items-center gap-x-1.5 gap-y-0.5">
                      <span>档期：{ms.release_date || "待定"}</span>
                      {ms.previous_release_date && (
                        <span className="text-amber-500">（原 {ms.previous_release_date}）</span>
                      )}
                    </div>
                  </div>
                )
              })}
            </div>
          )}
        </div>

        {/* Column 3: Active episode concurrency claims */}
        <div className="rounded-2xl border border-border/60 bg-background/45 p-3.5 space-y-2.5">
          <div className="flex items-center justify-between">
            <span className="text-xs font-semibold flex items-center gap-1.5">
              <Lock className="h-3.5 w-3.5 text-emerald-500" />
              活跃单集抢占锁
            </span>
            <Badge variant={claims.length > 0 ? "teal" : "outline"}>{claims.length}</Badge>
          </div>
          {claims.length === 0 ? (
            <EmptyState
              icon={<Lock className="h-5 w-5 text-muted-foreground/60" />}
              title="当前无活跃锁"
              description="多源投递执行中自动加锁，完成或失败后即时释放"
            />
          ) : (
            <div className="space-y-2 max-h-56 overflow-y-auto pr-1">
              {claims.map((c) => (
                <div
                  key={c.id}
                  className="rounded-xl border border-border/50 bg-card/60 p-2.5 text-xs flex items-center justify-between gap-2"
                >
                  <div className="min-w-0">
                    <div className="font-mono font-medium truncate">
                      {c.scope_key} · E{String(c.episode).padStart(2, "0")}
                    </div>
                    <div className="text-[10px] text-muted-foreground truncate">
                      {c.source_type} · {c.owner}
                    </div>
                  </div>
                  <Button
                    variant="ghost"
                    size="sm"
                    className="h-7 px-2 text-[11px] shrink-0 gap-1"
                    onClick={() => void releaseClaim(c.id)}
                  >
                    <Unlock className="h-3 w-3" />
                    解锁
                  </Button>
                </div>
              ))}
            </div>
          )}
        </div>
      </div>
    </div>
  )
}
