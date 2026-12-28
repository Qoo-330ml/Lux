import { useCallback, useEffect, useMemo, useState } from "react"
import { useQueryClient } from "@tanstack/react-query"
import {
  AlertTriangle,
  CheckCircle2,
  Film,
  Loader2,
  Plus,
  RefreshCw,
  RotateCcw,
  Search,
  ShieldAlert,
  Sparkles,
  Trash2,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Switch } from "@/components/ui/switch"
import { apiQuery, useApiMutation, useApiQuery } from "@/lib/query"
import { useServerEvent } from "@/lib/sse"
import { useToast } from "@/lib/toast"
import { getErrorMessage } from "@/lib/primitives"

interface SegmentStats {
  total_segments: number
  ok_count: number
  missing_count: number
  anomaly_count: number
  manual_marks: number
  pending_queue: number
}

interface CircuitView {
  source: string
  enabled: boolean
  is_open: boolean
  category: string
  consecutive_failures: number
  open_until?: string
  remaining_seconds: number
  last_error?: string
  last_status_code?: number
}

interface SegmentConfigView {
  enabled: boolean
  introdb_enabled: boolean
  introdb_base_url: string
  todb_enabled: boolean
  todb_base_url: string
  todb_api_key_set?: boolean
  merge_chapters: boolean
  use_proxy?: boolean
}

interface MediaSegmentRow {
  id: number
  item_id: string
  segment_type: string
  series_key: string
  series_name: string
  episode_name: string
  tmdb_id: number
  imdb_id: string
  season_number: number
  episode_number: number
  start_ms: number
  end_ms: number
  source: string
  status: string
  anomaly_reason?: string
  checked_at: string
}

interface SeasonIntroMark {
  id: number
  series_key: string
  series_name: string
  tmdb_id: number
  season_number: number
  from_episode: number
  intro_start_ms: number
  intro_end_ms: number
  note?: string
  updated_at: string
}

type SubTab = "segments" | "marks"
type StatusFilter = "all" | "ok" | "anomaly" | "missing"

const STATUS_KEY = ["hexgate", "emby", "segments", "status"] as const
const MARKS_KEY = ["hexgate", "emby", "segments", "marks"] as const

function formatMs(ms: number) {
  const totalSec = Math.max(0, Math.floor(ms / 1000))
  const m = Math.floor(totalSec / 60)
  const s = totalSec % 60
  return `${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}`
}

function segmentTypeLabel(t: string) {
  switch (t) {
    case "intro":
      return "片头"
    case "recap":
      return "前情"
    case "credits":
      return "片尾"
    case "preview":
      return "预告"
    default:
      return t
  }
}

function sourceLabel(s: string) {
  switch (s) {
    case "manual":
      return "手工季标"
    case "introdb":
      return "IntroDB"
    case "todb":
      return "TODB"
    case "upstream":
      return "Emby 上游"
    default:
      return s || "无数据"
  }
}

export default function MediaSegmentsPanel() {
  const { toast } = useToast()
  const [subTab, setSubTab] = useState<SubTab>("segments")
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all")
  const [searchQuery, setSearchQuery] = useState("")
  const [debouncedSearch, setDebouncedSearch] = useState("")

  useEffect(() => {
    const trimmed = searchQuery.trim()
    if (!trimmed) {
      setDebouncedSearch("")
      return
    }
    const timer = window.setTimeout(() => setDebouncedSearch(trimmed), 250)
    return () => window.clearTimeout(timer)
  }, [searchQuery])

  // TheIntroDB v4 optional endpoint / API key state
  const [todbBaseUrl, setTodbBaseUrl] = useState("")
  const [todbApiKey, setTodbApiKey] = useState("")
  const [todbDirty, setTodbDirty] = useState(false)

  // Manual mark form state
  const [seriesName, setSeriesName] = useState("")
  const [seriesKey, setSeriesKey] = useState("")
  const [tmdbID, setTmdbID] = useState("")
  const [seasonNumber, setSeasonNumber] = useState("1")
  const [fromEpisode, setFromEpisode] = useState("1")
  const [startSec, setStartSec] = useState("0")
  const [endSec, setEndSec] = useState("90")
  const [markNote, setMarkNote] = useState("")

  const queryClient = useQueryClient()
  const statusQuery = useApiQuery<{
    stats?: SegmentStats
    circuits?: CircuitView[]
    config?: SegmentConfigView
  }>("/api/emby/segments/status", {
    key: STATUS_KEY,
  })

  const itemsQueryKey = useMemo(
    () => ["hexgate", "emby", "segments", "items", statusFilter, debouncedSearch] as const,
    [statusFilter, debouncedSearch]
  )
  const itemsURL = useMemo(() => {
    const params = new URLSearchParams({ limit: "80" })
    if (statusFilter !== "all") params.set("status", statusFilter)
    if (debouncedSearch) params.set("q", debouncedSearch)
    return `/api/emby/segments/items?${params.toString()}`
  }, [statusFilter, debouncedSearch])

  const itemsQuery = useApiQuery<{ items?: MediaSegmentRow[]; total?: number }>(itemsURL, {
    key: itemsQueryKey,
  })

  const marksQuery = useApiQuery<{ items?: SeasonIntroMark[] }>("/api/emby/segments/marks", {
    key: MARKS_KEY,
  })

  const refreshAll = useCallback(() => {
    void queryClient.invalidateQueries({ queryKey: ["hexgate", "emby", "segments"] })
  }, [queryClient])

  useServerEvent(["emby"], refreshAll, { debounceMs: 500 })

  const recheckMutation = useApiMutation(
    (payload: { item_id?: string; anomalies_only?: boolean; missing_only?: boolean }) =>
      apiQuery<{ enqueued?: number }>("/api/emby/segments/recheck", {
        method: "POST",
        body: JSON.stringify(payload),
      }),
    { invalidate: [STATUS_KEY, itemsQueryKey] }
  )

  const updateConfigMutation = useApiMutation(
    (payload: Partial<Pick<SegmentConfigView, "enabled" | "merge_chapters" | "introdb_enabled" | "todb_enabled" | "todb_base_url" | "use_proxy">> & { todb_api_key?: string }) =>
      apiQuery<{ config?: SegmentConfigView }>("/api/emby/segments/config", {
        method: "PUT",
        body: JSON.stringify(payload),
      }),
    { invalidate: [STATUS_KEY] }
  )

  const resetCircuitMutation = useApiMutation(
    (source: string) =>
      apiQuery(`/api/emby/segments/circuit/${encodeURIComponent(source)}/reset`, {
        method: "POST",
      }),
    { invalidate: [STATUS_KEY] }
  )

  const saveMarkMutation = useApiMutation(
    (payload: Record<string, unknown>) =>
      apiQuery("/api/emby/segments/marks", {
        method: "POST",
        body: JSON.stringify(payload),
      }),
    { invalidate: [STATUS_KEY, MARKS_KEY] }
  )

  const deleteMarkMutation = useApiMutation(
    (id: number) => apiQuery(`/api/emby/segments/marks/${id}`, { method: "DELETE" }),
    { invalidate: [STATUS_KEY, MARKS_KEY] }
  )

  const stats = statusQuery.data?.stats || {
    total_segments: 0,
    ok_count: 0,
    missing_count: 0,
    anomaly_count: 0,
    manual_marks: 0,
    pending_queue: 0,
  }
  const circuits = statusQuery.data?.circuits || []
  const segConfig: SegmentConfigView = statusQuery.data?.config || {
    enabled: true,
    introdb_enabled: true,
    introdb_base_url: "https://api.introdb.app",
    todb_enabled: false,
    todb_base_url: "https://api.theintrodb.org",
    merge_chapters: true,
    use_proxy: false,
  }
  const items = itemsQuery.data?.items || []
  const marks = marksQuery.data?.items || []

  useEffect(() => {
    if (todbDirty) return
    setTodbBaseUrl(segConfig.todb_base_url || "https://api.theintrodb.org")
  }, [segConfig.todb_base_url, todbDirty])

  const handleSaveTodbSettings = async () => {
    const patch: { todb_base_url: string; todb_api_key?: string } = {
      todb_base_url: todbBaseUrl.trim() || "https://api.theintrodb.org",
    }
    if (todbApiKey.trim()) {
      patch.todb_api_key = todbApiKey.trim()
    }
    try {
      await updateConfigMutation.mutateAsync(patch)
      setTodbDirty(false)
      setTodbApiKey("")
      toast({ variant: "success", text: "TheIntroDB 辅源设置已保存" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "保存 TheIntroDB 设置失败") })
    }
  }

  const handleToggleConfig = async (
    patch: Partial<Pick<SegmentConfigView, "enabled" | "merge_chapters" | "introdb_enabled" | "todb_enabled" | "use_proxy">>,
    successText: string
  ) => {
    try {
      await updateConfigMutation.mutateAsync(patch)
      toast({ variant: "success", text: successText })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "更新片头片尾配置失败") })
    }
  }

  const handleRecheckAnomalies = async () => {
    try {
      const res = await recheckMutation.mutateAsync({ anomalies_only: true })
      toast({ variant: "success", text: `已将 ${res.enqueued ?? 0} 条异常分段加入重检队列` })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "提交重检失败") })
    }
  }

  const handleRecheckMissing = async () => {
    try {
      const res = await recheckMutation.mutateAsync({ missing_only: true })
      toast({ variant: "success", text: `已将 ${res.enqueued ?? 0} 条缺失记录加入重检队列` })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "提交重检失败") })
    }
  }

  const handleRecheckOne = async (itemID: string) => {
    try {
      await recheckMutation.mutateAsync({ item_id: itemID })
      toast({ variant: "success", text: `条目 ${itemID} 已加入重检队列` })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "重检失败") })
    }
  }

  const handleResetCircuit = async (source: string) => {
    try {
      await resetCircuitMutation.mutateAsync(source)
      toast({ variant: "success", text: `${sourceLabel(source)} 熔断器已重置` })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "重置熔断失败") })
    }
  }

  const handleSaveMark = async (e: React.FormEvent) => {
    e.preventDefault()
    const sSec = Math.max(0, Number(startSec) || 0)
    const eSec = Math.max(0, Number(endSec) || 0)
    if (eSec <= sSec) {
      toast({ variant: "error", text: "片头结束秒数必须大于开始秒数" })
      return
    }
    const cleanTmdb = Number(tmdbID) || 0
    const cleanKey = seriesKey.trim()
    if (!cleanKey && cleanTmdb <= 0) {
      toast({ variant: "error", text: "请填写 TMDB ID 或剧集标识（SeriesKey）" })
      return
    }
    try {
      await saveMarkMutation.mutateAsync({
        series_name: seriesName.trim(),
        series_key: cleanKey,
        tmdb_id: cleanTmdb,
        season_number: Math.max(1, Number(seasonNumber) || 1),
        from_episode: Math.max(1, Number(fromEpisode) || 1),
        intro_start_ms: Math.round(sSec * 1000),
        intro_end_ms: Math.round(eSec * 1000),
        note: markNote.trim(),
      })
      toast({ variant: "success", text: "手工片头季标已保存，将立即在 /MediaSegments 生效" })
      setMarkNote("")
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "保存季标失败") })
    }
  }

  const handleDeleteMark = async (id: number) => {
    try {
      await deleteMarkMutation.mutateAsync(id)
      toast({ variant: "success", text: "已删除手工季标" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "删除失败") })
    }
  }

  return (
    <div className="space-y-4">
      {/* Chapters 未开启风险提示 */}
      {segConfig.enabled && !segConfig.merge_chapters && (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-warning/50 bg-warning/10 px-4 py-3 text-xs">
          <div className="flex items-start gap-2.5 text-foreground">
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-warning" />
            <div>
              <div className="font-semibold">Chapters 章节标记注入未开启</div>
              <div className="mt-0.5 text-muted-foreground">
                Infuse / VidHub / SenPlayer 等第三方客户端依赖 Chapters 中的 IntroStart / CreditsStart 标记显示跳过按钮，当前配置可能导致片头片尾不生效。
              </div>
            </div>
          </div>
          <Button
            size="xs"
            onClick={() => void handleToggleConfig({ merge_chapters: true }, "已开启 Chapters 章节标记注入")}
            disabled={updateConfigMutation.isPending}
          >
            立即开启 Chapters 注入
          </Button>
        </div>
      )}

      {/* 顶部 KPI 概览条 */}
      <div className="grid grid-cols-2 sm:grid-cols-5 gap-3">
        {[
          { label: "正常分段", value: stats.ok_count, tone: "text-success" },
          { label: "异常分段", value: stats.anomaly_count, tone: stats.anomaly_count > 0 ? "text-warning" : "text-foreground" },
          { label: "无数据记录", value: stats.missing_count, tone: "text-muted-foreground" },
          { label: "手工季标", value: stats.manual_marks, tone: "text-primary" },
          { label: "待回填队列", value: stats.pending_queue, tone: "text-foreground" },
        ].map((card, idx) => (
          <div
            key={card.label}
            className={`hg-glass rounded-2xl border border-border/70 px-3.5 py-2.5 sm:px-4 sm:py-3 ${idx === 4 ? "col-span-2 sm:col-span-1" : ""}`}
          >
            <div className="text-[11.5px] text-muted-foreground">{card.label}</div>
            <div className={`mt-1 text-xl font-bold tabular-nums tracking-tight ${card.tone}`}>
              {card.value}
            </div>
          </div>
        ))}
      </div>

      {/* 双源熔断状态栏 + 快捷操作 */}
      <div className="hg-glass rounded-2xl border border-border/70 p-4 flex flex-wrap items-center justify-between gap-3">
        <div className="flex flex-wrap items-center gap-2.5">
          <span className="text-xs font-semibold text-foreground flex items-center gap-1.5">
            <Sparkles className="h-3.5 w-3.5 text-primary" />
            双源状态
          </span>
          {circuits.map(c => (
            <div
              key={c.source}
              className="inline-flex max-w-full flex-wrap items-center gap-2 rounded-xl sm:rounded-full border border-border/70 bg-card/70 px-3 py-1 text-xs"
            >
              <span className="font-medium text-foreground">{sourceLabel(c.source)}</span>
              {!c.enabled ? (
                <Badge variant="outline" className="text-[10.5px]">未启用</Badge>
              ) : c.is_open ? (
                <>
                  <Badge variant="destructive" className="text-[10.5px]">
                    <ShieldAlert className="mr-1 h-3 w-3" />
                    熔断({c.category}) {Math.ceil(c.remaining_seconds / 60)}m
                  </Badge>
                  <button
                    type="button"
                    onClick={() => void handleResetCircuit(c.source)}
                    className="text-[11px] text-primary hover:underline cursor-pointer"
                  >
                    重置
                  </button>
                </>
              ) : (
                <Badge variant="success" className="text-[10.5px]">
                  <CheckCircle2 className="mr-1 h-3 w-3" />
                  正常
                </Badge>
              )}
            </div>
          ))}
        </div>

        <div className="flex flex-wrap items-center gap-2">
          <Button
            size="xs"
            variant="outline"
            onClick={() => void handleRecheckAnomalies()}
            disabled={recheckMutation.isPending || stats.anomaly_count === 0}
          >
            <RotateCcw className="h-3.5 w-3.5" />
            重检异常 ({stats.anomaly_count})
          </Button>
          <Button
            size="xs"
            variant="outline"
            onClick={() => void handleRecheckMissing()}
            disabled={recheckMutation.isPending || stats.missing_count === 0}
          >
            <RotateCcw className="h-3.5 w-3.5" />
            重检缺失 ({stats.missing_count})
          </Button>
          <Button size="xs" variant="outline" onClick={refreshAll}>
            <RefreshCw className="h-3.5 w-3.5" />
            刷新
          </Button>
        </div>
      </div>

      {/* 快捷配置开关条 */}
      <div className="hg-glass rounded-2xl border border-border/70 px-4 py-3 flex flex-wrap items-center gap-x-6 gap-y-2.5 text-xs">
        <label className="flex cursor-pointer items-center gap-2">
          <Switch
            checked={segConfig.enabled}
            disabled={updateConfigMutation.isPending}
            onCheckedChange={v => void handleToggleConfig({ enabled: v }, v ? "已开启片头片尾跳过" : "已关闭片头片尾跳过")}
          />
          <span className="font-medium text-foreground">片头片尾总开关</span>
        </label>
        <label className="flex cursor-pointer items-center gap-2">
          <Switch
            checked={segConfig.merge_chapters}
            disabled={updateConfigMutation.isPending || !segConfig.enabled}
            onCheckedChange={v => void handleToggleConfig({ merge_chapters: v }, v ? "已开启 Chapters 注入" : "已关闭 Chapters 注入")}
          />
          <span className="font-medium text-foreground">Chapters 注入</span>
          <span className="text-[11px] text-muted-foreground hidden sm:inline">（第三方客户端兼容）</span>
        </label>
        <label className="flex cursor-pointer items-center gap-2">
          <Switch
            checked={segConfig.introdb_enabled}
            disabled={updateConfigMutation.isPending || !segConfig.enabled}
            onCheckedChange={v => void handleToggleConfig({ introdb_enabled: v }, v ? "已开启 IntroDB" : "已关闭 IntroDB")}
          />
          <span className="text-foreground">IntroDB</span>
        </label>
        <label className="flex cursor-pointer items-center gap-2">
          <Switch
            checked={segConfig.todb_enabled}
            disabled={updateConfigMutation.isPending || !segConfig.enabled}
            onCheckedChange={v => void handleToggleConfig({ todb_enabled: v }, v ? "已开启 TheIntroDB v4" : "已关闭 TheIntroDB v4")}
          />
          <span className="text-foreground">TheIntroDB v4</span>
        </label>
        <label className="flex cursor-pointer items-center gap-2">
          <Switch
            checked={Boolean(segConfig.use_proxy)}
            disabled={updateConfigMutation.isPending || !segConfig.enabled}
            onCheckedChange={v => void handleToggleConfig({ use_proxy: v }, v ? "片头片尾查询已启用系统代理" : "片头片尾查询已切回直连")}
          />
          <span className="text-foreground">使用系统代理</span>
        </label>
        {segConfig.enabled && segConfig.todb_enabled && (
          <div className="mt-1 grid w-full grid-cols-1 gap-2.5 border-t border-border/60 pt-3 sm:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] sm:items-end">
            <div className="space-y-1">
              <Label htmlFor="segments_todb_base_url" className="text-[11px] text-muted-foreground">TheIntroDB 地址</Label>
              <Input
                id="segments_todb_base_url"
                className="h-8 text-xs font-mono"
                value={todbBaseUrl}
                onChange={e => {
                  setTodbDirty(true)
                  setTodbBaseUrl(e.target.value)
                }}
                placeholder="https://api.theintrodb.org"
              />
            </div>
            <div className="space-y-1">
              <Label htmlFor="segments_todb_api_key" className="text-[11px] text-muted-foreground">
                TheIntroDB API Key（{segConfig.todb_api_key_set ? "已配置，留空保持不变" : "可选"}）
              </Label>
              <Input
                id="segments_todb_api_key"
                type="password"
                className="h-8 text-xs font-mono"
                value={todbApiKey}
                onChange={e => {
                  setTodbDirty(true)
                  setTodbApiKey(e.target.value)
                }}
                placeholder={segConfig.todb_api_key_set ? "已配置（输入新密钥可覆盖）" : "留空走公共接口"}
              />
            </div>
            <Button
              type="button"
              size="xs"
              variant="outline"
              className="h-8 shrink-0"
              disabled={updateConfigMutation.isPending || (!todbDirty && !todbApiKey.trim())}
              onClick={() => void handleSaveTodbSettings()}
            >
              保存辅源
            </Button>
          </div>
        )}
      </div>

      {/* 子视图切换 */}
      <div className="flex flex-wrap items-center justify-between gap-3">
        <SegmentedControl<SubTab>
          value={subTab}
          onChange={setSubTab}
          options={[
            { value: "segments", label: `缓存分段 (${stats.total_segments})` },
            { value: "marks", label: `手工季标覆盖 (${marks.length})` },
          ]}
        />

        {subTab === "segments" && (
          <div className="flex w-full flex-wrap items-center gap-2 sm:w-auto">
            <div className="inline-flex items-center gap-1 rounded-full border border-border/70 bg-muted/40 p-0.5 text-xs">
              {(
                [
                  { id: "all", label: "全部" },
                  { id: "ok", label: "正常" },
                  { id: "anomaly", label: "异常" },
                  { id: "missing", label: "缺失" },
                ] as const
              ).map(f => (
                <button
                  key={f.id}
                  type="button"
                  onClick={() => setStatusFilter(f.id)}
                  className={`rounded-full px-2.5 py-0.5 transition-colors cursor-pointer ${
                    statusFilter === f.id
                      ? "bg-card text-foreground font-medium shadow-xs"
                      : "text-muted-foreground hover:text-foreground"
                  }`}
                >
                  {f.label}
                </button>
              ))}
            </div>
            <div className="relative w-full sm:w-48">
              <Search className="pointer-events-none absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
              <Input
                value={searchQuery}
                onChange={e => setSearchQuery(e.target.value)}
                placeholder="搜剧名 / ItemID..."
                className="h-9 sm:h-8 pl-8 text-xs"
              />
            </div>
          </div>
        )}
      </div>

      {subTab === "segments" ? (
        itemsQuery.isPending ? (
          <div className="flex items-center justify-center py-12 text-xs text-muted-foreground">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            加载分段缓存...
          </div>
        ) : items.length === 0 ? (
          <EmptyState
            icon={<Film className="h-5 w-5" />}
            title="暂无片头片尾分段缓存"
            description="当 Emby 客户端播放剧集或打开详情页时，网关将按需异步从 IntroDB / TODB 回填并透传注入"
          />
        ) : (
          <div className="hg-glass overflow-hidden rounded-2xl border border-border/70">
            {/* 移动端分段卡片视图 */}
            <div className="divide-y divide-border/50 md:hidden">
              {items.map(seg => (
                <div key={seg.id} className="space-y-2 p-3.5 text-xs">
                  <div className="flex items-start justify-between gap-2">
                    <div className="min-w-0 flex-1">
                      <div className="flex flex-wrap items-center gap-1.5 font-medium text-foreground">
                        <span className="break-words">{seg.series_name || seg.series_key || `Item ${seg.item_id}`}</span>
                        {seg.season_number > 0 && seg.episode_number > 0 && (
                          <span className="shrink-0 font-mono text-[11px] text-muted-foreground">
                            S{String(seg.season_number).padStart(2, "0")}E{String(seg.episode_number).padStart(2, "0")}
                          </span>
                        )}
                      </div>
                      <div className="mt-0.5 truncate text-[11px] text-muted-foreground">
                        {seg.episode_name || seg.item_id}
                      </div>
                    </div>
                    <Button
                      size="xs"
                      variant="ghost"
                      className="shrink-0"
                      onClick={() => void handleRecheckOne(seg.item_id)}
                      disabled={recheckMutation.isPending}
                    >
                      <RotateCcw className="h-3 w-3" />
                      重检
                    </Button>
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge variant={seg.segment_type === "intro" ? "primary" : "outline"}>
                      {segmentTypeLabel(seg.segment_type)}
                    </Badge>
                    {seg.status === "ok" ? (
                      <Badge variant="success">正常</Badge>
                    ) : seg.status === "anomaly" ? (
                      <Badge variant="warning" title={seg.anomaly_reason}>
                        <AlertTriangle className="mr-1 h-3 w-3" />
                        异常
                      </Badge>
                    ) : (
                      <Badge variant="default">缺失</Badge>
                    )}
                    <span className="font-mono tabular-nums text-foreground">
                      {seg.status === "missing" ? "—" : `${formatMs(seg.start_ms)} → ${formatMs(seg.end_ms)}`}
                    </span>
                    <span className="ml-auto text-[11px] text-muted-foreground">{sourceLabel(seg.source)}</span>
                  </div>
                </div>
              ))}
            </div>

            {/* 桌面端六列表格视图 */}
            <div className="hidden overflow-x-auto md:block">
              <table className="w-full min-w-[680px] text-left text-xs">
                <thead className="border-b border-border/70 bg-muted/35 text-[11px] text-muted-foreground">
                  <tr>
                    <th className="px-4 py-2.5 font-medium whitespace-nowrap">剧集 / 集数</th>
                    <th className="px-3 py-2.5 font-medium whitespace-nowrap">类型</th>
                    <th className="px-3 py-2.5 font-medium whitespace-nowrap">跳过区间</th>
                    <th className="px-3 py-2.5 font-medium whitespace-nowrap">来源</th>
                    <th className="px-3 py-2.5 font-medium whitespace-nowrap">状态</th>
                    <th className="px-3 py-2.5 font-medium whitespace-nowrap text-right">操作</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border/50">
                  {items.map(seg => (
                    <tr key={seg.id} className="hover:bg-muted/25 transition-colors">
                      <td className="px-4 py-2.5">
                        <div className="font-medium text-foreground">
                          {seg.series_name || seg.series_key || `Item ${seg.item_id}`}
                          {seg.season_number > 0 && seg.episode_number > 0 && (
                            <span className="ml-1.5 font-mono text-[11px] text-muted-foreground">
                              S{String(seg.season_number).padStart(2, "0")}E{String(seg.episode_number).padStart(2, "0")}
                            </span>
                          )}
                        </div>
                        <div className="text-[11px] text-muted-foreground truncate max-w-[260px]">
                          {seg.episode_name || seg.item_id}
                        </div>
                      </td>
                      <td className="px-3 py-2.5 whitespace-nowrap">
                        <Badge variant={seg.segment_type === "intro" ? "primary" : "outline"}>
                          {segmentTypeLabel(seg.segment_type)}
                        </Badge>
                      </td>
                      <td className="px-3 py-2.5 whitespace-nowrap font-mono tabular-nums text-foreground">
                        {seg.status === "missing" ? "—" : `${formatMs(seg.start_ms)} → ${formatMs(seg.end_ms)}`}
                      </td>
                      <td className="px-3 py-2.5 whitespace-nowrap text-muted-foreground">{sourceLabel(seg.source)}</td>
                      <td className="px-3 py-2.5 whitespace-nowrap">
                        {seg.status === "ok" ? (
                          <Badge variant="success">正常</Badge>
                        ) : seg.status === "anomaly" ? (
                          <Badge variant="warning" title={seg.anomaly_reason}>
                            <AlertTriangle className="mr-1 h-3 w-3" />
                            异常
                          </Badge>
                        ) : (
                          <Badge variant="default">缺失</Badge>
                        )}
                      </td>
                      <td className="px-3 py-2.5 whitespace-nowrap text-right">
                        <Button
                          size="xs"
                          variant="ghost"
                          onClick={() => void handleRecheckOne(seg.item_id)}
                          disabled={recheckMutation.isPending}
                        >
                          <RotateCcw className="h-3 w-3" />
                          重检
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        )
      ) : (
        <div className="space-y-4">
          <form onSubmit={handleSaveMark} className="hg-glass rounded-2xl border border-border/70 p-4 space-y-3">
            <div className="flex flex-col gap-1 sm:flex-row sm:items-center sm:justify-between sm:gap-3">
              <span className="text-xs font-semibold text-foreground shrink-0">新增 / 更新手工季标覆盖</span>
              <span className="text-[11px] text-muted-foreground">
                优先级最高：对同季第 from_episode 集及之后的所有剧集立即覆盖片头区间
              </span>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-3 gap-3">
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">剧名（展示用）</Label>
                <Input value={seriesName} onChange={e => setSeriesName(e.target.value)} placeholder="如：权力的游戏" />
              </div>
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">TMDB ID</Label>
                <Input type="number" value={tmdbID} onChange={e => setTmdbID(e.target.value)} placeholder="如：1399" />
              </div>
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">或自定义 SeriesKey</Label>
                <Input value={seriesKey} onChange={e => setSeriesKey(e.target.value)} placeholder="tmdb:1399 / emby:xxx" />
              </div>
            </div>
            <div className="grid grid-cols-2 sm:grid-cols-5 gap-3">
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">季号</Label>
                <Input type="number" min={1} value={seasonNumber} onChange={e => setSeasonNumber(e.target.value)} />
              </div>
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">起始集 (≥)</Label>
                <Input type="number" min={1} value={fromEpisode} onChange={e => setFromEpisode(e.target.value)} />
              </div>
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">片头开始(秒)</Label>
                <Input type="number" min={0} value={startSec} onChange={e => setStartSec(e.target.value)} />
              </div>
              <div className="space-y-1">
                <Label className="text-xs text-muted-foreground">片头结束(秒)</Label>
                <Input type="number" min={1} value={endSec} onChange={e => setEndSec(e.target.value)} />
              </div>
              <div className="space-y-1 col-span-2 sm:col-span-1">
                <Label className="text-xs text-muted-foreground">备注</Label>
                <Input value={markNote} onChange={e => setMarkNote(e.target.value)} placeholder="可选" />
              </div>
            </div>
            <div className="flex justify-end">
              <Button size="sm" type="submit" disabled={saveMarkMutation.isPending}>
                {saveMarkMutation.isPending ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Plus className="h-3.5 w-3.5" />}
                保存手工季标
              </Button>
            </div>
          </form>

          {marks.length === 0 ? (
            <EmptyState
              icon={<Sparkles className="h-5 w-5" />}
              title="暂无手工片头季标"
              description="当外部 IntroDB 缺失某部冷门剧或动漫片头时，可在此按季设置统一片头结束时间"
            />
          ) : (
            <div className="space-y-2">
              {marks.map(m => (
                <div
                  key={m.id}
                  className="hg-glass rounded-xl border border-border/70 px-4 py-3 flex items-start justify-between gap-3"
                >
                  <div className="min-w-0 flex-1 space-y-0.5">
                    <div className="flex flex-wrap items-center gap-2 text-xs">
                      <span className="font-semibold text-foreground break-words">{m.series_name || m.series_key}</span>
                      <Badge variant="blue">
                        S{String(m.season_number).padStart(2, "0")} · E{String(m.from_episode).padStart(2, "0")}+
                      </Badge>
                      <span className="font-mono text-foreground">
                        {formatMs(m.intro_start_ms)} → {formatMs(m.intro_end_ms)}
                      </span>
                    </div>
                    <div className="break-all text-[11px] text-muted-foreground">
                      标识：{m.series_key}
                      {m.note ? ` · ${m.note}` : ""}
                    </div>
                  </div>
                  <Button
                    size="xs"
                    variant="ghost"
                    className="shrink-0 text-muted-foreground hover:text-destructive"
                    onClick={() => void handleDeleteMark(m.id)}
                    disabled={deleteMarkMutation.isPending}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  )
}
