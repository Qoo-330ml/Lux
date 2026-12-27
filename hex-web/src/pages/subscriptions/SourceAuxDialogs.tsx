import { useMemo, useState } from "react"
import { Cpu, Database, Lock, Play, Radio, RefreshCw, Square, Trash2, Zap } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import SourceIcon from "./SourceIcon"
import type { PluginDescriptor, PluginInstance, SourceDiagnoseResponse } from "./types"

export type JoinedTGChannel = {
  id: string
  title: string
  username?: string
  target: string
  private: boolean
  broadcast: boolean
}

export type HistoryChannelCursor = {
  channel_key: string
  channel_label: string
  oldest_msg_id: number
  newest_msg_id: number
  scanned_messages: number
  indexed_items: number
  exhausted: boolean
  last_backfill_at: number
  last_error?: string
}

export type HistoryIndexStats = {
  db_path?: string
  total_items: number
  total_channels: number
  provider_counts?: Record<string, number>
  oldest_published_at?: number
  newest_published_at?: number
  channels?: HistoryChannelCursor[]
}

export type HistoryBackfillProgress = {
  running: boolean
  done: boolean
  canceled: boolean
  started_at?: number
  finished_at?: number
  max_pages_per_channel: number
  total_channels: number
  completed_channels: number
  current_channel?: string
  pages_fetched: number
  messages_scanned: number
  items_parsed: number
  items_indexed: number
  warnings?: string[]
  last_error?: string
}

export type RealtimeEventSummary = {
  channel: string
  title: string
  provider: string
  download_url: string
  detail_url?: string
  is_edit?: boolean
  captured_at: number
}

export type RealtimeStatusSnapshot = {
  enabled: boolean
  scope: string
  state: string
  tracked_channels: number
  joined_tracked_channels?: number
  unjoined_tracked_channels?: number
  captured_messages: number
  captured_items: number
  buffered_items: number
  gap_recoveries?: number
  reconnects: number
  connected_at?: number
  last_event_at?: number
  last_error?: string
  recent_events?: RealtimeEventSummary[]
}

export type HistorySyncStatus = {
  enabled: boolean
  interval_sec: number
  running: boolean
  last_reason?: string
  last_sync_at?: number
  last_duration_ms?: number
  last_new_items: number
  last_scanned_msgs: number
  total_runs: number
  total_new_items: number
  last_error?: string
  warnings?: string[]
}

export type HistoryStatusPayload = {
  enabled: boolean
  default_backfill_pages?: number
  configured_channels?: number
  stats?: HistoryIndexStats
  backfill?: HistoryBackfillProgress
  realtime?: RealtimeStatusSnapshot
  sync?: HistorySyncStatus
}

function formatSyncInterval(sec?: number) {
  if (!sec || sec <= 0) return "已关闭"
  if (sec % 60 === 0) return `每 ${sec / 60} 分钟`
  return `每 ${sec} 秒`
}

function syncReasonLabel(reason?: string) {
  switch (reason) {
    case "startup":
      return "启动同步"
    case "periodic":
      return "定时巡检"
    case "mtproto_connect":
      return "重连补齐"
    case "manual":
      return "手动追新"
    default:
      return reason || ""
  }
}

function formatUnixDate(ts?: number) {
  if (!ts || ts <= 0) return "-"
  return new Date(ts * 1000).toLocaleDateString()
}

function formatUnixTime(ts?: number) {
  if (!ts || ts <= 0) return "-"
  return new Date(ts * 1000).toLocaleTimeString()
}

function realtimeStateLabel(state?: string) {
  switch (state) {
    case "connected":
      return { text: "在线实时监听中", variant: "success" as const }
    case "connecting":
      return { text: "正在连接 MTProto", variant: "warning" as const }
    case "reconnecting":
      return { text: "断线自动重连中", variant: "warning" as const }
    case "stopped":
      return { text: "已停止", variant: "outline" as const }
    default:
      return { text: "未开启", variant: "outline" as const }
  }
}

export function EngineStatusDialog({
  open,
  onOpenChange,
  plugins,
  loading,
  onRefresh,
  getTypeMeta,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  plugins: PluginDescriptor[]
  loading: boolean
  onRefresh: () => void
  getTypeMeta: (type: string) => { short: string; label: string; desc: string; iconClass: string }
}) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Cpu className="h-4 w-4 text-primary" />
            外置资源源插件引擎状态
          </DialogTitle>
          <DialogDescription>
            独立 Go UDS 进程隔离 · 宿主级漏桶抖动限流（零突发防风控）
          </DialogDescription>
        </DialogHeader>
        {plugins.length === 0 ? (
          <p className="py-6 text-center text-xs text-muted-foreground">
            未发现外置源插件二进制（请运行 <code className="rounded bg-muted px-1">make build-sources</code> 或将{" "}
            <code className="rounded bg-muted px-1">hexgate-source-*</code> 放入{" "}
            <code className="rounded bg-muted px-1">plugins/sources/</code>）。
          </p>
        ) : (
          <div className="divide-y divide-border overflow-hidden rounded-xl border border-border">
            {plugins.map(p => {
              const meta = getTypeMeta(p.id)
              return (
                <div key={p.id} className="flex items-center justify-between gap-3 px-3.5 py-2.5 text-xs">
                  <div className="flex min-w-0 items-center gap-2.5">
                    <SourceIcon
                      type={p.id}
                      manifest={p.manifest}
                      fallbackText={meta.short}
                      size="sm"
                      lowPriority
                    />
                    <div className="min-w-0">
                      <div className="truncate font-semibold text-foreground">{p.manifest.display_name || p.id}</div>
                      <div className="truncate text-[11px] text-muted-foreground">
                        hexgate-source-{p.id} · v{p.manifest.version || "0.1.0"}
                      </div>
                      {p.error && <div className="mt-0.5 text-[11px] text-rose-500">{p.error}</div>}
                    </div>
                  </div>
                  <Badge variant={p.running ? "success" : "warning"} className="shrink-0">
                    {p.running ? "运行中" : "待启动"}
                  </Badge>
                </div>
              )
            })}
          </div>
        )}
        <DialogFooter>
          <Button variant="outline" size="sm" onClick={onRefresh} disabled={loading}>
            <RefreshCw className={`mr-1.5 h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
            重新检测
          </Button>
          <Button size="sm" onClick={() => onOpenChange(false)}>完成</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function DiagnoseResultDialog({
  result,
  onClose,
}: {
  result: { name: string; data: SourceDiagnoseResponse } | null
  onClose: () => void
}) {
  return (
    <Dialog open={Boolean(result)} onOpenChange={open => !open && onClose()}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>源站体检报告：{result?.name}</DialogTitle>
          <DialogDescription>单次非破坏性探活（不触碰下载器或网盘写操作）</DialogDescription>
        </DialogHeader>
        {result && (
          <div className="space-y-3 text-xs">
            <div className="flex items-center gap-2">
              <Badge variant={result.data.ok ? "success" : "destructive"}>
                {result.data.ok ? "连通正常" : "异常"}
              </Badge>
              <span className="text-muted-foreground">耗时 {result.data.latency_ms} ms</span>
              {result.data.sample_count !== undefined && (
                <span className="text-muted-foreground">· 样本 {result.data.sample_count} 条</span>
              )}
            </div>
            {result.data.message && <p className="text-foreground">{result.data.message}</p>}
            {result.data.checks && result.data.checks.length > 0 && (
              <div className="space-y-1.5">
                {result.data.checks.map((chk, idx) => (
                  <div key={idx} className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 rounded border border-border/70 px-2.5 py-1.5">
                    <span className="shrink-0 font-medium">{chk.name}</span>
                    <span className={chk.ok ? "min-w-0 break-all text-emerald-600 dark:text-emerald-400" : "min-w-0 break-all text-rose-500"}>
                      {chk.message || (chk.ok ? "OK" : "FAIL")}
                    </span>
                  </div>
                ))}
              </div>
            )}
          </div>
        )}
        <DialogFooter>
          <Button variant="outline" onClick={onClose}>关闭</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function JoinedTGChannelsDialog({
  open,
  onOpenChange,
  channels,
  existingChannelSet,
  onConfirm,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  channels: JoinedTGChannel[]
  existingChannelSet: Set<string>
  onConfirm: (pickedTargets: string[]) => void
}) {
  const [pickedTargets, setPickedTargets] = useState<string[]>([])
  const [channelFilter, setChannelFilter] = useState("")
  const [onlyPrivateChannels, setOnlyPrivateChannels] = useState(false)

  const filteredChannels = useMemo(() => {
    const kw = channelFilter.trim().toLowerCase()
    return channels.filter(ch => {
      if (onlyPrivateChannels && !ch.private) return false
      if (!kw) return true
      return (
        ch.title.toLowerCase().includes(kw) ||
        (ch.username || "").toLowerCase().includes(kw) ||
        ch.id.toLowerCase().includes(kw) ||
        ch.target.toLowerCase().includes(kw)
      )
    })
  }, [channels, channelFilter, onlyPrivateChannels])

  const handleOpenChange = (next: boolean) => {
    if (!next) {
      setPickedTargets([])
      setChannelFilter("")
      setOnlyPrivateChannels(false)
    }
    onOpenChange(next)
  }

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>从已加入的 Telegram 频道/群组勾选</DialogTitle>
          <DialogDescription>
            支持直接勾选私密频道与公开频道，确认后将去重追加到频道列表
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-3 text-xs">
          <div className="flex flex-wrap items-center gap-2">
            <Input
              className="h-8 flex-1 text-xs"
              placeholder="按频道名 / 用户名 / ID 过滤..."
              value={channelFilter}
              onChange={e => setChannelFilter(e.target.value)}
            />
            <label className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
              <Switch checked={onlyPrivateChannels} onCheckedChange={setOnlyPrivateChannels} />
              <span>仅私密频道</span>
            </label>
          </div>
          <div className="max-h-[45vh] space-y-1.5 overflow-y-auto pr-1">
            {filteredChannels.length === 0 ? (
              <p className="py-6 text-center text-muted-foreground">没有匹配的频道或群组</p>
            ) : (
              filteredChannels.map(ch => {
                const alreadyAdded = existingChannelSet.has(ch.target.toLowerCase())
                const checked = pickedTargets.includes(ch.target)
                return (
                  <label
                    key={ch.id}
                    className="flex cursor-pointer items-center justify-between gap-2 rounded-md border border-border/70 px-2.5 py-2 hover:bg-muted/40"
                  >
                    <div className="flex min-w-0 items-center gap-2">
                      <input
                        type="checkbox"
                        className="h-3.5 w-3.5 accent-primary"
                        checked={checked}
                        onChange={e => {
                          if (e.target.checked) {
                            setPickedTargets(prev => (prev.includes(ch.target) ? prev : [...prev, ch.target]))
                          } else {
                            setPickedTargets(prev => prev.filter(t => t !== ch.target))
                          }
                        }}
                      />
                      <div className="min-w-0">
                        <div className="flex items-center gap-1.5">
                          <span className="truncate font-medium text-foreground">{ch.title || ch.target}</span>
                          {ch.private ? (
                            <Badge variant="warning" className="gap-0.5 px-1.5 py-0 text-[10px]">
                              <Lock className="h-2.5 w-2.5" />
                              私密
                            </Badge>
                          ) : (
                            <Badge variant="outline" className="px-1.5 py-0 text-[10px]">公开</Badge>
                          )}
                          {alreadyAdded && (
                            <Badge variant="success" className="px-1.5 py-0 text-[10px]">已在列表</Badge>
                          )}
                        </div>
                        <p className="truncate font-mono text-[11px] text-muted-foreground">
                          {ch.username ? `@${ch.username} · ` : ""}{ch.id}
                        </p>
                      </div>
                    </div>
                  </label>
                )
              })
            )}
          </div>
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => handleOpenChange(false)}>取消</Button>
          <Button
            onClick={() => {
              onConfirm(pickedTargets)
              handleOpenChange(false)
            }}
            disabled={pickedTargets.length === 0}
          >
            追加所选 ({pickedTargets.length})
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

export function TGHistoryIndexDialog({
  target,
  loading,
  busy,
  syncing,
  data,
  backfillPages,
  backfillReset,
  onChangePages,
  onChangeReset,
  onStartBackfill,
  onStopBackfill,
  onSyncLatest,
  onRefresh,
  onClear,
  onClose,
}: {
  target: PluginInstance | null
  loading: boolean
  busy: boolean
  syncing: boolean
  data: HistoryStatusPayload | null
  backfillPages: string
  backfillReset: boolean
  onChangePages: (v: string) => void
  onChangeReset: (v: boolean) => void
  onStartBackfill: () => void
  onStopBackfill: () => void
  onSyncLatest: () => void
  onRefresh: () => void
  onClear: () => void
  onClose: () => void
}) {
  return (
    <Dialog open={Boolean(target)} onOpenChange={open => !open && onClose()}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Database className="h-4 w-4 text-primary" />
            实时监听与历史索引库：{target?.name}
          </DialogTitle>
          <DialogDescription>
            查看 MTProto 秒级实时消息监听状态，并将频道历史消息回溯到本机 SQLite 供旧片快速命中
          </DialogDescription>
        </DialogHeader>

        {loading && !data ? (
          <p className="py-8 text-center text-xs text-muted-foreground">正在读取实时监听与历史索引状态...</p>
        ) : (
          <div className="max-h-[65vh] space-y-3 overflow-y-auto pr-1 text-xs">
            {data?.realtime && (
              <div className="space-y-2 rounded-md border border-border/80 bg-muted/25 p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="flex items-center gap-1.5 font-medium text-foreground">
                    <Radio className="h-3.5 w-3.5 text-emerald-500" />
                    MTProto 秒级实时监听
                  </span>
                  <Badge variant={realtimeStateLabel(data.realtime.state).variant}>
                    {realtimeStateLabel(data.realtime.state).text}
                  </Badge>
                </div>

                {!data.realtime.enabled ? (
                  <p className="text-[11px] text-muted-foreground">
                    未开启实时监听。如需频道发消息秒级入库，请编辑该实例完成 Telegram 扫码登录并在高级设置中开启实时监听。
                  </p>
                ) : (
                  <>
                    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
                      <span>范围：{data.realtime.scope === "all_joined" ? "全部已加入频道" : "仅配置频道"}</span>
                      <span>
                        · 追踪频道：{data.realtime.tracked_channels}
                        {(data.realtime.joined_tracked_channels !== undefined || data.realtime.unjoined_tracked_channels !== undefined) && (
                          <>（已加入 {data.realtime.joined_tracked_channels ?? 0} / 未加入 {data.realtime.unjoined_tracked_channels ?? 0}）</>
                        )}
                      </span>
                      <span>· 已捕获：{data.realtime.captured_items} 条</span>
                      <span>· 队列：{data.realtime.buffered_items} 条</span>
                      {(data.realtime.gap_recoveries ?? 0) > 0 && <span>· 断档恢复：{data.realtime.gap_recoveries} 次</span>}
                      {data.realtime.reconnects > 0 && <span>· 重连：{data.realtime.reconnects} 次</span>}
                    </div>
                    {(data.realtime.unjoined_tracked_channels ?? 0) > 0 && (
                      <p className="text-[11px] text-amber-600 dark:text-amber-400">
                        提示：有 {data.realtime.unjoined_tracked_channels} 个配置频道当前账号尚未加入，Telegram 不会主动推送未加入频道的实时消息；系统会通过下方定时增量追新自动补齐，如需秒级推送请先加入对应频道。
                      </p>
                    )}
                    {data.realtime.last_error && (
                      <p className="text-[11px] text-rose-500">最近连接提示：{data.realtime.last_error}</p>
                    )}
                    {data.realtime.recent_events && data.realtime.recent_events.length > 0 && (
                      <div className="space-y-1 pt-1">
                        <div className="text-[11px] font-medium text-muted-foreground">最近实时捕获</div>
                        <div className="max-h-32 space-y-1 overflow-y-auto pr-1">
                          {data.realtime.recent_events.map((ev, idx) => (
                            <div
                              key={`${ev.download_url}-${idx}`}
                              className="flex flex-col gap-1 rounded border border-border/60 bg-background/80 px-2 py-1.5 text-[11px] sm:flex-row sm:items-center sm:justify-between sm:gap-2"
                            >
                              <div className="flex min-w-0 items-center gap-1.5">
                                <Badge variant="outline" className="shrink-0 px-1 py-0 text-[10px]">{ev.provider}</Badge>
                                <span className="truncate text-foreground" title={ev.title}>{ev.title}</span>
                                {ev.is_edit && (
                                  <Badge variant="warning" className="shrink-0 px-1 py-0 text-[10px]">编辑补链</Badge>
                                )}
                              </div>
                              <span className="shrink-0 text-[10px] text-muted-foreground">
                                @{ev.channel} · {formatUnixTime(ev.captured_at)}
                              </span>
                            </div>
                          ))}
                        </div>
                      </div>
                    )}
                  </>
                )}
              </div>
            )}

            {!data?.enabled ? (
              <div className="rounded-md border border-amber-500/40 bg-amber-500/10 p-3 text-xs text-amber-700 dark:text-amber-300">
                当前实例未启用本地历史索引库。请点击实例的「编辑」，在高级选项中打开「启用本地历史索引库」并保存。
              </div>
            ) : (
              <>
                <div className="grid grid-cols-2 gap-2 sm:grid-cols-3">
                  <div className="rounded-md border border-border/70 bg-muted/30 p-2.5">
                    <div className="text-[11px] text-muted-foreground">已索引资源</div>
                    <div className="mt-0.5 text-base font-semibold text-foreground">
                      {data.stats?.total_items ?? 0}
                    </div>
                  </div>
                  <div className="rounded-md border border-border/70 bg-muted/30 p-2.5">
                    <div className="text-[11px] text-muted-foreground">覆盖频道数</div>
                    <div className="mt-0.5 text-base font-semibold text-foreground">
                      {data.stats?.total_channels ?? 0}
                    </div>
                  </div>
                  <div className="col-span-2 rounded-md border border-border/70 bg-muted/30 p-2.5 sm:col-span-1">
                    <div className="text-[11px] text-muted-foreground">消息时间跨度</div>
                    <div className="mt-0.5 text-[11px] font-medium text-foreground">
                      {formatUnixDate(data.stats?.oldest_published_at)} ~ {formatUnixDate(data.stats?.newest_published_at)}
                    </div>
                  </div>
                </div>

                {data.stats?.provider_counts && Object.keys(data.stats.provider_counts).length > 0 && (
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span className="text-[11px] text-muted-foreground">网盘分布：</span>
                    {Object.entries(data.stats.provider_counts).map(([prov, cnt]) => (
                      <Badge key={prov} variant="outline" className="text-[11px]">
                        {prov}: {cnt}
                      </Badge>
                    ))}
                  </div>
                )}

                <div className="space-y-2 rounded-md border border-border/80 bg-muted/25 p-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="flex items-center gap-1.5 font-medium text-foreground">
                      <Zap className="h-3.5 w-3.5 text-amber-500" />
                      自动增量追新
                    </span>
                    <div className="flex items-center gap-2">
                      {syncing || data.sync?.running ? (
                        <Badge variant="warning">正在追新</Badge>
                      ) : data.sync?.enabled ? (
                        <Badge variant="success">已开启 · {formatSyncInterval(data.sync.interval_sec)}</Badge>
                      ) : (
                        <Badge variant="outline">已关闭</Badge>
                      )}
                      <Button
                        type="button"
                        size="sm"
                        variant="outline"
                        className="h-6 px-2 text-[11px]"
                        disabled={busy || syncing || Boolean(data.sync?.running) || Boolean(data.backfill?.running)}
                        onClick={onSyncLatest}
                      >
                        <Zap className={`mr-1 h-3 w-3 ${syncing || data.sync?.running ? "animate-pulse" : ""}`} />
                        立即追新
                      </Button>
                    </div>
                  </div>
                  <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
                    <span>
                      最近同步：{formatUnixTime(data.sync?.last_sync_at)}
                      {data.sync?.last_reason ? `（${syncReasonLabel(data.sync.last_reason)}）` : ""}
                    </span>
                    <span>· 上次新增：{data.sync?.last_new_items ?? 0} 条（扫 {data.sync?.last_scanned_msgs ?? 0} 条）</span>
                    <span>· 累计追新：{data.sync?.total_new_items ?? 0} 条</span>
                  </div>
                  {data.sync?.last_error && (
                    <p className="text-[11px] text-rose-500">最近同步提示：{data.sync.last_error}</p>
                  )}
                  <p className="text-[11px] text-muted-foreground">
                    自动仅拉取各频道上次游标之后的新消息并入库；点击下方「开始 / 继续回溯」也会先追新再继续向更早历史翻页。
                  </p>
                </div>

                <div className="space-y-2.5 rounded-md border border-border/80 bg-muted/25 p-3">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="font-medium text-foreground">历史回溯建库</span>
                    {data.backfill?.running ? (
                      <Badge variant="warning">回溯进行中</Badge>
                    ) : data.backfill?.done ? (
                      <Badge variant="success">
                        {data.backfill.canceled ? "已手动停止" : "上次已完成"}
                      </Badge>
                    ) : (
                      <Badge variant="outline">空闲</Badge>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center gap-2">
                    <Label className="text-[11px] text-muted-foreground">每频道翻页数</Label>
                    <Input
                      type="number"
                      min="1"
                      max="200"
                      className="h-8 w-24 px-2 py-1 text-xs"
                      disabled={Boolean(data.backfill?.running)}
                      value={backfillPages}
                      onChange={e => onChangePages(e.target.value)}
                    />
                    {[20, 50, 100].map(preset => (
                      <Button
                        key={preset}
                        type="button"
                        size="sm"
                        variant={Number(backfillPages) === preset ? "default" : "outline"}
                        className="h-6 px-2 text-[11px]"
                        disabled={Boolean(data.backfill?.running)}
                        onClick={() => onChangePages(String(preset))}
                      >
                        {preset} 页
                      </Button>
                    ))}
                    <label className="flex items-center gap-1.5 text-[11px] text-muted-foreground sm:ml-auto">
                      <Switch
                        checked={backfillReset}
                        disabled={Boolean(data.backfill?.running)}
                        onCheckedChange={onChangeReset}
                      />
                      <span>从头重扫</span>
                    </label>
                  </div>

                  {data.backfill && (data.backfill.running || data.backfill.done) && (
                    <div className="space-y-1 rounded border border-border/60 bg-background/80 p-2 text-[11px]">
                      <div className="flex flex-wrap items-center justify-between gap-1 text-foreground">
                        <span>
                          频道进度：{data.backfill.completed_channels} / {data.backfill.total_channels}
                          {data.backfill.current_channel ? `（${data.backfill.current_channel}）` : ""}
                        </span>
                        <span className="text-muted-foreground">
                          翻页 {data.backfill.pages_fetched} · 扫消息 {data.backfill.messages_scanned} · 新增 {data.backfill.items_indexed} 条
                        </span>
                      </div>
                      {data.backfill.total_channels > 0 && (
                        <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
                          <div
                            className="h-full bg-primary transition-all"
                            style={{
                              width: `${Math.min(
                                100,
                                Math.round(
                                  (data.backfill.completed_channels / Math.max(1, data.backfill.total_channels)) * 100,
                                ),
                              )}%`,
                            }}
                          />
                        </div>
                      )}
                      {data.backfill.last_error && (
                        <p className="text-rose-500">最近提示：{data.backfill.last_error}</p>
                      )}
                    </div>
                  )}

                  <div className="flex flex-wrap items-center gap-2 pt-0.5">
                    {data.backfill?.running ? (
                      <Button
                        type="button"
                        size="sm"
                        variant="destructive"
                        className="h-7 px-2.5 text-xs"
                        disabled={busy}
                        onClick={onStopBackfill}
                      >
                        <Square className="mr-1 h-3 w-3" />
                        停止回溯
                      </Button>
                    ) : (
                      <Button
                        type="button"
                        size="sm"
                        className="h-7 px-2.5 text-xs"
                        disabled={busy}
                        onClick={onStartBackfill}
                      >
                        <Play className="mr-1 h-3 w-3" />
                        {backfillReset ? "从头回溯历史" : "开始 / 继续回溯"}
                      </Button>
                    )}
                    <Button
                      type="button"
                      size="sm"
                      variant="outline"
                      className="h-7 px-2.5 text-xs"
                      disabled={loading}
                      onClick={onRefresh}
                    >
                      <RefreshCw className={`mr-1 h-3 w-3 ${loading ? "animate-spin" : ""}`} />
                      刷新状态
                    </Button>
                    <Button
                      type="button"
                      size="sm"
                      variant="ghost"
                      className="h-7 px-2 text-xs text-rose-500 sm:ml-auto"
                      disabled={busy || Boolean(data.backfill?.running)}
                      onClick={onClear}
                    >
                      <Trash2 className="mr-1 h-3 w-3" />
                      清空索引
                    </Button>
                  </div>
                </div>

                {data.stats?.channels && data.stats.channels.length > 0 && (
                  <div className="space-y-1">
                    <div className="text-[11px] font-medium text-muted-foreground">各频道索引明细</div>
                    <div className="max-h-44 space-y-1 overflow-y-auto pr-1">
                      {data.stats.channels.map(ch => (
                        <div
                          key={ch.channel_key}
                          className="flex items-center justify-between gap-2 rounded border border-border/60 px-2.5 py-1.5 text-[11px]"
                        >
                          <div className="min-w-0">
                            <div className="flex items-center gap-1.5">
                              <span className="truncate font-medium text-foreground">{ch.channel_label}</span>
                              {ch.exhausted && <Badge variant="success" className="px-1.5 py-0 text-[10px]">已到底</Badge>}
                            </div>
                            {ch.last_error && <p className="truncate text-rose-500">{ch.last_error}</p>}
                          </div>
                          <div className="shrink-0 text-right text-muted-foreground">
                            <div>{ch.indexed_items} 条资源</div>
                            <div className="text-[10px]">已扫 {ch.scanned_messages} 消息</div>
                          </div>
                        </div>
                      ))}
                    </div>
                  </div>
                )}
              </>
            )}
          </div>
        )}

        <DialogFooter>
          <Button variant="outline" onClick={onClose}>关闭</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
