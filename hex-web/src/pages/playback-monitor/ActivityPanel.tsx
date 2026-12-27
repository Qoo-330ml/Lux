/**
 * 「用户活跃」面板（播放历史明细 + 疑似共享账号）。
 *
 * 拆分自 `PlaybackMonitor.tsx`：接管 historyFilters / playbackSessions /
 * showSuspectedSharedRows 三个 state，suspectedSharedRows / suspectedSharedUserIDs 派生值，
 * 以及 loadPlaybackSessions（GET /api/emby/playback-sessions，参数与原来完全一致）。
 *
 * 请求时机与拆分前一致：
 * - 挂载即拉一次、筛选条件变化再拉一次（原 useEffect 依赖 loadPlaybackSessions）；
 * - 页面 15s 轮询在「用户活跃」子页时通过 handle.refresh() 调到这里，间隔/restartKey/enabled
 *   条件仍在页面侧不变。
 * - 面板由页面常驻挂载、用 visible 控制显隐，因此切走子页再回来时筛选条件与已取回的记录
 *   不会丢失（与原页面 state 行为一致）。
 */
import { useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState, type Ref } from "react"
import { Activity, ChevronDown, ChevronUp, History, RefreshCw, Search, Shield, SlidersHorizontal, Users, X } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { useIsDesktop } from "@/lib/useMediaQuery"
import { apiFetch } from "@/lib/utils"
import { playbackPanelClass } from "./constants"
import { durationLabel, intervalsOverlap, playbackInterval, toLocalDateTime, userDisplayName } from "./format"
import { EmptyState, PlaybackUserAvatar } from "./shared"
import type { EmbyUserAccount, PlaybackSessionRecord } from "./types"

export type ActivityPanelHandle = {
  /** 重新拉取播放历史（页面轮询用，等价于原 loadPlaybackSessions） */
  refresh: (signal?: AbortSignal) => Promise<void> | undefined
}

type ActivityPanelProps = {
  /** 与原实现一致：面板常驻挂载，仅控制显隐 */
  visible: boolean
  embyUsers: EmbyUserAccount[]
  ref?: Ref<ActivityPanelHandle>
}

export default function ActivityPanel({ visible, embyUsers, ref }: ActivityPanelProps) {
  const isDesktop = useIsDesktop()
  const [historyFilters, setHistoryFilters] = useState({ user: "", media: "", client: "", ip: "", from: "" })
  const [showAdvancedFilters, setShowAdvancedFilters] = useState(false)
  const [playbackSessions, setPlaybackSessions] = useState<PlaybackSessionRecord[]>([])
  const [showSuspectedSharedRows, setShowSuspectedSharedRows] = useState(false)

  const embyUsersByID = useMemo(() => new Map(embyUsers.map(user => [user.emby_user_id, user])), [embyUsers])

  const suspectedSharedRows = useMemo(() => {
    const byUser = new Map<string, PlaybackSessionRecord[]>()
    for (const record of playbackSessions) {
      if (!record.emby_user_id || !record.network || !playbackInterval(record)) continue
      let list = byUser.get(record.emby_user_id)
      if (!list) {
        list = []
        byUser.set(record.emby_user_id, list)
      }
      list.push(record)
    }

    const rows: { userID: string; userName: string; networks: Set<string>; locations: Set<string>; sessions: number }[] = []
    byUser.forEach((records, userID) => {
      const networks = new Set<string>()
      const locations = new Set<string>()
      const evidenceRecordIDs = new Set<number>()

      for (let i = 0; i < records.length; i += 1) {
        const a = records[i]
        const aInterval = playbackInterval(a)
        if (!aInterval) continue
        for (let j = i + 1; j < records.length; j += 1) {
          const b = records[j]
          if (a.network === b.network) continue
          const bInterval = playbackInterval(b)
          if (!bInterval || !intervalsOverlap(aInterval, bInterval)) continue
          networks.add(a.network)
          networks.add(b.network)
          if (a.location) locations.add(a.location)
          if (b.location) locations.add(b.location)
          evidenceRecordIDs.add(a.id)
          evidenceRecordIDs.add(b.id)
        }
      }

      if (networks.size > 1) {
        const first = records[0]
        rows.push({
          userID,
          userName: userDisplayName(embyUsersByID.get(userID) || {
            emby_user_id: userID,
            emby_user_name: first.emby_user_name,
          }),
          networks,
          locations,
          sessions: evidenceRecordIDs.size,
        })
      }
    })
    return rows.sort((a, b) => b.networks.size - a.networks.size)
  }, [embyUsersByID, playbackSessions])
  const suspectedSharedUserIDs = useMemo(() => new Set(suspectedSharedRows.map(row => row.userID)), [suspectedSharedRows])
  const reqSeqRef = useRef(0)

  const loadPlaybackSessions = useCallback((signal?: AbortSignal) => {
    const seq = ++reqSeqRef.current
    const params = new URLSearchParams({ page_size: "50" })
    Object.entries(historyFilters).forEach(([key, value]) => {
      if (value.trim()) params.set(key, value.trim())
    })
    return apiFetch(`/api/emby/playback-sessions?${params.toString()}`, { signal })
      .then(r => (r.ok ? r.json() : null))
      .then(data => {
        if (!data || signal?.aborted || seq !== reqSeqRef.current) return
        setPlaybackSessions(data.data || [])
      })
      .catch(() => undefined)
  }, [historyFilters])

  useEffect(() => {
    if (!visible) return
    const controller = new AbortController()
    const timer = setTimeout(() => { void loadPlaybackSessions(controller.signal) }, 150)
    return () => {
      clearTimeout(timer)
      controller.abort()
    }
  }, [loadPlaybackSessions, visible])

  useImperativeHandle(ref, () => ({ refresh: loadPlaybackSessions }))

  const uniqueUserCount = useMemo(
    () => new Set(playbackSessions.map(item => item.emby_user_id).filter(Boolean)).size,
    [playbackSessions],
  )
  const activeAdvancedFilterCount = [historyFilters.client, historyFilters.ip, historyFilters.from].filter(v => v.trim()).length
  const hasAnyFilter = Object.values(historyFilters).some(v => v.trim())

  if (!visible) return null

  return (
    <div className="space-y-4">
      {/* 紧凑单行概览指标条 */}
      <div className="flex flex-wrap items-center gap-2">
        <span className="inline-flex items-center gap-1.5 rounded-full border border-border/70 bg-card px-3 py-1.5 text-xs text-muted-foreground">
          <Users className="h-3.5 w-3.5 text-teal-500" />
          独立用户
          <strong className="font-semibold text-foreground tabular-nums">{uniqueUserCount}</strong>
        </span>
        <span className="inline-flex items-center gap-1.5 rounded-full border border-border/70 bg-card px-3 py-1.5 text-xs text-muted-foreground">
          <Activity className="h-3.5 w-3.5 text-emerald-500" />
          历史记录
          <strong className="font-semibold text-foreground tabular-nums">{playbackSessions.length}</strong>
        </span>
        <button
          type="button"
          onClick={() => suspectedSharedRows.length > 0 && setShowSuspectedSharedRows(prev => !prev)}
          className={`inline-flex items-center gap-1.5 rounded-full border px-3 py-1.5 text-xs transition-colors ${
            suspectedSharedRows.length > 0
              ? "cursor-pointer border-warning/45 bg-warning/10 text-warning-foreground hover:bg-warning/15"
              : "cursor-default border-border/70 bg-card text-muted-foreground"
          }`}
        >
          <Shield className={`h-3.5 w-3.5 ${suspectedSharedRows.length > 0 ? "text-warning" : "text-muted-foreground"}`} />
          疑似共享
          <strong className="font-semibold text-foreground tabular-nums">{suspectedSharedRows.length}</strong>
          {suspectedSharedRows.length > 0 && (
            showSuspectedSharedRows ? <ChevronUp className="h-3 w-3" /> : <ChevronDown className="h-3 w-3" />
          )}
        </button>
      </div>

      {showSuspectedSharedRows && suspectedSharedRows.length > 0 && (
        <div className="grid gap-2.5 lg:grid-cols-2">
          {suspectedSharedRows.map(row => (
            <div key={row.userID} className="rounded-xl border border-warning/35 bg-warning/10 p-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="min-w-0">
                  <div className="truncate text-sm font-semibold text-foreground" title={row.userName}>{row.userName}</div>
                  <div className="mt-0.5 text-xs text-muted-foreground">{row.sessions} 条重叠播放记录 · {Array.from(row.locations).join("、") || "未知归属地"}</div>
                </div>
                <Badge variant="warning">{row.networks.size} 个网络</Badge>
              </div>
              <div className="mt-2.5 flex flex-wrap gap-1.5">
                {Array.from(row.networks).map(network => <Badge key={`${row.userID}-${network}`} variant="outline">{network}</Badge>)}
              </div>
            </div>
          ))}
        </div>
      )}

      <Card className={playbackPanelClass}>
        <CardContent className="space-y-3.5 p-4">
          <div className="flex flex-wrap items-center gap-2">
            <div className="relative w-full min-w-0 sm:min-w-[160px] sm:flex-1">
              <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
              <Input
                value={historyFilters.media}
                onChange={e => setHistoryFilters(prev => ({ ...prev, media: e.target.value }))}
                placeholder="搜索影片 / 剧集"
                className="h-9 pl-8 text-xs"
              />
            </div>
            <Input
              value={historyFilters.user}
              onChange={e => setHistoryFilters(prev => ({ ...prev, user: e.target.value }))}
              placeholder="筛选用户"
              className="h-9 min-w-[120px] flex-1 text-xs sm:w-40 sm:flex-none"
            />
            <div className="flex shrink-0 items-center gap-1.5 sm:ml-auto">
              <Button
                type="button"
                variant={showAdvancedFilters || activeAdvancedFilterCount > 0 ? "secondary" : "outline"}
                size="sm"
                onClick={() => setShowAdvancedFilters(prev => !prev)}
              >
                <SlidersHorizontal className="h-3.5 w-3.5" />
                筛选
                {activeAdvancedFilterCount > 0 && (
                  <span className="ml-0.5 rounded-full bg-primary/15 px-1.5 text-[10px] font-semibold text-primary">
                    {activeAdvancedFilterCount}
                  </span>
                )}
              </Button>
              {hasAnyFilter && (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  onClick={() => setHistoryFilters({ user: "", media: "", client: "", ip: "", from: "" })}
                >
                  <X className="h-3.5 w-3.5" />
                  清空
                </Button>
              )}
              <Button
                type="button"
                variant="outline"
                size="icon-sm"
                className="shrink-0"
                onClick={() => { void loadPlaybackSessions() }}
                title="刷新播放历史"
              >
                <RefreshCw className="h-3.5 w-3.5" />
              </Button>
            </div>
          </div>

          {showAdvancedFilters && (
            <div className="grid grid-cols-1 gap-2 rounded-xl border border-border/60 bg-muted/25 p-2.5 sm:grid-cols-3">
              <Input
                value={historyFilters.client}
                onChange={e => setHistoryFilters(prev => ({ ...prev, client: e.target.value }))}
                placeholder="客户端名称"
                className="h-8 bg-card text-xs"
              />
              <Input
                value={historyFilters.ip}
                onChange={e => setHistoryFilters(prev => ({ ...prev, ip: e.target.value }))}
                placeholder="IP / 网段"
                className="h-8 bg-card text-xs"
              />
              <Input
                type="date"
                value={historyFilters.from}
                onChange={e => setHistoryFilters(prev => ({ ...prev, from: e.target.value }))}
                className="h-8 bg-card text-xs"
              />
            </div>
          )}
          {playbackSessions.length === 0 ? <EmptyState icon={History} text="暂无播放历史" /> : !isDesktop ? (
              <div className="divide-y divide-border/60 overflow-hidden rounded-xl border border-border/60">
                {playbackSessions.map(record => {
                  const user = embyUsersByID.get(record.emby_user_id)
                  const userName = user
                    ? userDisplayName(user)
                    : record.emby_user_name && record.emby_user_name !== record.emby_user_id
                      ? record.emby_user_name
                      : "未知用户"
                  const suspected = suspectedSharedUserIDs.has(record.emby_user_id)
                  const progress = Math.min(100, Math.max(0, Math.round(record.last_progress_percent || 0)))
                  const ended = Boolean(record.ended_at)
                  return (
                    <div key={record.id} className="space-y-2 p-3 text-xs">
                      <div className="flex items-center justify-between gap-2">
                        <div className="flex min-w-0 items-center gap-2">
                          <PlaybackUserAvatar userName={userName} avatarURL={user?.avatar_url} />
                          <div className="min-w-0">
                            <div className="flex flex-wrap items-center gap-1.5">
                              <span className="max-w-full truncate text-[13px] font-medium text-foreground">{userName}</span>
                              {suspected && <Badge variant="warning" className="shrink-0">疑似共享</Badge>}
                            </div>
                            <div className="text-[11px] text-muted-foreground">{toLocalDateTime(record.started_at)}</div>
                          </div>
                        </div>
                        <Badge variant={ended ? "outline" : "success"} className="shrink-0">
                          {ended ? "已结束" : "记录中"}
                        </Badge>
                      </div>
                      <div className="line-clamp-2 text-[13px] font-medium text-foreground">{record.media || "-"}</div>
                      <div className="flex items-center gap-2">
                        <div className="h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted">
                          <div className="h-full rounded-full bg-primary transition-[width]" style={{ width: `${progress}%` }} />
                        </div>
                        <span className="shrink-0 text-[11px] font-medium text-muted-foreground tabular-nums">
                          {progress}% · {durationLabel(record.duration_seconds)}
                        </span>
                      </div>
                      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-0.5 text-[11px] text-muted-foreground">
                        <span className="max-w-full truncate">{record.device || "未知设备"} · {record.client || "未知客户端"}</span>
                        <span className="max-w-full truncate font-mono">
                          {record.network || record.ip || "未知网络"}{record.location ? ` · ${record.location}` : ""}
                        </span>
                      </div>
                    </div>
                  )
                })}
              </div>
          ) : (
              <div className="overflow-x-auto rounded-lg border border-border/60">
                <div className="min-w-[980px]">
                  <div className="grid grid-cols-[minmax(13.5rem,1.35fr)_minmax(11.5rem,1.15fr)_minmax(10rem,1fr)_minmax(8.5rem,.85fr)_minmax(8.5rem,.85fr)_minmax(8.5rem,.85fr)] gap-3 bg-muted/45 px-3 py-2 text-xs font-medium text-muted-foreground">
                    <div>用户</div>
                    <div>媒体</div>
                    <div>进度</div>
                    <div>设备</div>
                    <div>IP</div>
                    <div>会话状态</div>
                  </div>
                {playbackSessions.map(record => {
                  const user = embyUsersByID.get(record.emby_user_id)
                  const userName = user
                    ? userDisplayName(user)
                    : record.emby_user_name && record.emby_user_name !== record.emby_user_id
                      ? record.emby_user_name
                      : "未知用户"
                  const suspected = suspectedSharedUserIDs.has(record.emby_user_id)
                  const progress = Math.min(100, Math.max(0, Math.round(record.last_progress_percent || 0)))
                  const ended = Boolean(record.ended_at)
                  return (
                    <div key={record.id} className="grid grid-cols-[minmax(13.5rem,1.35fr)_minmax(11.5rem,1.15fr)_minmax(10rem,1fr)_minmax(8.5rem,.85fr)_minmax(8.5rem,.85fr)_minmax(8.5rem,.85fr)] items-center gap-3 border-t border-border/60 px-3 py-3 transition-colors hover:bg-background/55">
                      <div className="flex min-w-0 items-center gap-2">
                        <PlaybackUserAvatar userName={userName} avatarURL={user?.avatar_url} />
                        <div className="min-w-0">
                          <div className="flex min-w-0 items-center gap-2">
                            <span className="truncate text-sm font-medium text-foreground" title={userName}>{userName}</span>
                            {suspected && <Badge variant="warning" className="shrink-0">疑似共享</Badge>}
                          </div>
                          <div className="mt-1 truncate text-xs text-muted-foreground">开始于 {toLocalDateTime(record.started_at)}</div>
                        </div>
                      </div>
                      <div className="min-w-0">
                        <div className="line-clamp-2 break-words text-sm font-medium leading-[1.35] text-foreground" title={record.media}>{record.media || "-"}</div>
                      </div>
                      <div className="min-w-0">
                        <div className="flex items-center gap-2">
                          <div className="h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted">
                            <div className="h-full rounded-full bg-primary transition-[width]" style={{ width: `${progress}%` }} />
                          </div>
                          <span className="w-9 text-right text-xs font-medium text-muted-foreground">{progress}%</span>
                        </div>
                        <div className="mt-1 text-xs text-muted-foreground">播放时长 {durationLabel(record.duration_seconds)}</div>
                      </div>
                      <div className="min-w-0">
                        <div className="truncate text-sm text-foreground" title={record.device || record.client}>{record.device || "未知设备"}</div>
                        <div className="mt-1 truncate text-xs text-muted-foreground" title={record.client}>{record.client || "未知客户端"}</div>
                      </div>
                      <div className="min-w-0">
                        <div className="flex items-center gap-1.5 text-sm text-foreground">
                          <span className={`h-2 w-2 rounded-full ${record.network ? "bg-success" : "bg-muted-foreground/50"}`} />
                          <span className="truncate" title={record.network || record.ip}>{record.network || record.ip || "未知网络"}</span>
                        </div>
                        <div className="mt-1 truncate text-xs text-muted-foreground" title={record.location}>{record.location || "未知归属地"}</div>
                      </div>
                      <div className="min-w-0">
                        <Badge variant={ended ? "outline" : "success"}>{ended ? "已结束" : "记录中"}</Badge>
                        <div className="mt-1 truncate text-xs text-muted-foreground">{toLocalDateTime(record.ended_at || record.started_at)}</div>
                      </div>
                    </div>
                  )
                })}
                </div>
              </div>
          )}
        </CardContent>
      </Card>
    </div>
  )
}
