import {
  ArrowDown,
  ArrowDownToLine,
  ArrowUp,
  ArrowUpToLine,
  Check,
  Copy,
  Gauge,
  Loader2,
  Save,
  Scale,
  SlidersHorizontal,
  Tag,
} from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Switch } from "@/components/ui/switch"
import type { DownloaderTask } from "@/pages/subscriptions/types"
import {
  extractTrackerHost,
  formatBytes,
  formatDuration,
  formatETA,
  formatSpeed,
  formatUnixTime,
  getTaskStateMeta,
} from "./utils"

export type ShareLimitMode = "global" | "unlimited" | "custom"
export type TorrentOptionKey =
  | "force_start"
  | "sequential_download"
  | "first_last_piece_prio"
  | "super_seeding"
  | "auto_tmm"

interface TorrentOverviewTabProps {
  task: DownloaderTask
  isQB: boolean
  pct: number
  copiedHash: boolean
  existingCategories: string[]
  actionBusy: string | null
  catInput: string
  tagsInput: string
  dlLimitKB: string
  upLimitKB: string
  ratioMode: ShareLimitMode
  ratioInput: string
  seedTimeMode: ShareLimitMode
  seedTimeInput: string
  onCopyHash: () => void
  onChangeCat: (v: string) => void
  onChangeTags: (v: string) => void
  onSaveOrg: () => void
  onChangeDlLimit: (v: string) => void
  onChangeUpLimit: (v: string) => void
  onSaveLimits: () => void
  onQueueAction: (action: "top" | "up" | "down" | "bottom") => void
  onToggleOption: (key: TorrentOptionKey, nextVal: boolean) => void
  onChangeRatioMode: (mode: ShareLimitMode) => void
  onChangeRatioInput: (v: string) => void
  onChangeSeedTimeMode: (mode: ShareLimitMode) => void
  onChangeSeedTimeInput: (v: string) => void
  onSaveShareLimits: () => void
}

export default function TorrentOverviewTab({
  task,
  isQB,
  pct,
  copiedHash,
  existingCategories,
  actionBusy,
  catInput,
  tagsInput,
  dlLimitKB,
  upLimitKB,
  ratioMode,
  ratioInput,
  seedTimeMode,
  seedTimeInput,
  onCopyHash,
  onChangeCat,
  onChangeTags,
  onSaveOrg,
  onChangeDlLimit,
  onChangeUpLimit,
  onSaveLimits,
  onQueueAction,
  onToggleOption,
  onChangeRatioMode,
  onChangeRatioInput,
  onChangeSeedTimeMode,
  onChangeSeedTimeInput,
  onSaveShareLimits,
}: TorrentOverviewTabProps) {
  const stateMeta = getTaskStateMeta(task.state || "")

  return (
    <div className="space-y-4">
      {/* Progress & Speed Card */}
      <div className="space-y-3 rounded-2xl border border-border bg-card p-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2">
            <Badge variant={stateMeta.badgeVariant}>{stateMeta.label}</Badge>
            {task.category && <Badge variant="outline">分类：{task.category}</Badge>}
          </div>
          <span className="font-mono text-sm font-semibold tabular-nums">{pct.toFixed(2)}%</span>
        </div>
        <div className="h-2 w-full overflow-hidden rounded-full bg-secondary">
          <div className={`h-full rounded-full transition-all ${stateMeta.barClass}`} style={{ width: `${pct}%` }} />
        </div>
        <div className="grid grid-cols-2 gap-3 pt-1 sm:grid-cols-4">
          <div>
            <div className="text-[11px] text-muted-foreground">下载速度</div>
            <div className="mt-0.5 font-mono text-xs font-semibold text-primary tabular-nums">
              {formatSpeed(task.download_speed)}
            </div>
          </div>
          <div>
            <div className="text-[11px] text-muted-foreground">上传速度</div>
            <div className="mt-0.5 font-mono text-xs font-semibold text-emerald-600 tabular-nums dark:text-emerald-400">
              {formatSpeed(task.upload_speed)}
            </div>
          </div>
          <div>
            <div className="text-[11px] text-muted-foreground">分享率</div>
            <div className="mt-0.5 font-mono text-xs font-semibold tabular-nums">
              {(task.ratio || 0).toFixed(2)}
            </div>
          </div>
          <div>
            <div className="text-[11px] text-muted-foreground">预计剩余</div>
            <div className="mt-0.5 font-mono text-xs font-semibold tabular-nums">
              {formatETA(task.eta)}
            </div>
          </div>
        </div>
      </div>

      {/* Structured Info Table */}
      <div className="hg-inset-group divide-y divide-border text-xs">
        <div className="flex items-center justify-between gap-3 px-3.5 py-2.5">
          <span className="shrink-0 text-muted-foreground">Info Hash</span>
          <button
            type="button"
            onClick={onCopyHash}
            className="inline-flex min-w-0 cursor-pointer items-center gap-1.5 font-mono text-[11px] text-foreground hover:text-primary"
            title="点击复制 Info Hash"
          >
            <span className="truncate">{task.info_hash}</span>
            {copiedHash ? <Check className="h-3.5 w-3.5 shrink-0 text-emerald-500" /> : <Copy className="h-3.5 w-3.5 shrink-0 opacity-65" />}
          </button>
        </div>
        <div className="flex items-center justify-between gap-3 px-3.5 py-2.5">
          <span className="shrink-0 text-muted-foreground">已下载 / 总大小</span>
          <span className="font-mono tabular-nums">
            {formatBytes(task.downloaded_bytes)} / {formatBytes(task.total_size)}
          </span>
        </div>
        <div className="flex items-center justify-between gap-3 px-3.5 py-2.5">
          <span className="shrink-0 text-muted-foreground">累计上传 / 做种时长</span>
          <span className="font-mono tabular-nums">
            {formatBytes(task.uploaded_bytes)} · {formatDuration(task.seeding_time_sec)}
          </span>
        </div>
        <div className="flex items-center justify-between gap-3 px-3.5 py-2.5">
          <span className="shrink-0 text-muted-foreground">连接节点 (做种 / 下载)</span>
          <span className="font-mono tabular-nums">
            {task.num_seeds ?? 0} / {task.num_leechs ?? 0}
          </span>
        </div>
        <div className="flex flex-col gap-0.5 px-3.5 py-2.5 sm:flex-row sm:items-center sm:justify-between sm:gap-3">
          <span className="shrink-0 text-muted-foreground">添加时间 / 完成时间</span>
          <span className="font-mono text-[11px] tabular-nums sm:text-right">
            {formatUnixTime(task.added_at)} · {formatUnixTime(task.completed_at)}
          </span>
        </div>
        <div className="flex items-start justify-between gap-3 px-3.5 py-2.5">
          <span className="shrink-0 text-muted-foreground">保存目录</span>
          <span className="break-all text-right font-mono text-[11px]">{task.save_path || "—"}</span>
        </div>
        {task.content_path && task.content_path !== task.save_path && (
          <div className="flex items-start justify-between gap-3 px-3.5 py-2.5">
            <span className="shrink-0 text-muted-foreground">内容路径</span>
            <span className="break-all text-right font-mono text-[11px]">{task.content_path}</span>
          </div>
        )}
        {task.tracker && (
          <div className="flex items-start justify-between gap-3 px-3.5 py-2.5">
            <span className="shrink-0 text-muted-foreground">主 Tracker</span>
            <span className="break-all text-right font-mono text-[11px]">{extractTrackerHost(task.tracker)}</span>
          </div>
        )}
      </div>

      {/* Inline Category & Tags Editor */}
      <div className="space-y-3 rounded-2xl border border-border bg-card p-4">
        <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
          <Tag className="h-3.5 w-3.5 text-primary" />
          分类与标签
        </div>
        <div className={`grid gap-3 ${isQB ? "sm:grid-cols-2" : "grid-cols-1"}`}>
          {isQB && (
            <div className="space-y-1">
              <Label className="text-[11px] text-muted-foreground">分类</Label>
              <Input
                list="hexgate-detail-categories"
                value={catInput}
                onChange={e => onChangeCat(e.target.value)}
                placeholder="留空清除分类"
                className="h-8 text-xs"
              />
              {existingCategories.length > 0 && (
                <datalist id="hexgate-detail-categories">
                  {existingCategories.map(c => (
                    <option key={c} value={c} />
                  ))}
                </datalist>
              )}
            </div>
          )}
          <div className="space-y-1">
            <Label className="text-[11px] text-muted-foreground">标签（逗号分隔）</Label>
            <Input
              value={tagsInput}
              onChange={e => onChangeTags(e.target.value)}
              placeholder="例如 hexgate, keep"
              className="h-8 text-xs"
            />
          </div>
        </div>
        <div className="flex justify-end">
          <Button size="sm" variant="outline" className="h-7.5 text-xs" disabled={actionBusy !== null} onClick={onSaveOrg}>
            {actionBusy === "org" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Save className="mr-1.5 h-3.5 w-3.5" />}
            保存分类/标签
          </Button>
        </div>
      </div>

      {/* Per-torrent Speed Limits */}
      <div className="space-y-3 rounded-2xl border border-border bg-card p-4">
        <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
          <Gauge className="h-3.5 w-3.5 text-primary" />
          单任务限速（0 表示不限）
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1">
            <Label className="text-[11px] text-muted-foreground">下载限速 (KB/s)</Label>
            <Input
              type="number"
              min={0}
              value={dlLimitKB}
              onChange={e => onChangeDlLimit(e.target.value)}
              className="h-8 text-xs tabular-nums"
            />
          </div>
          <div className="space-y-1">
            <Label className="text-[11px] text-muted-foreground">上传限速 (KB/s)</Label>
            <Input
              type="number"
              min={0}
              value={upLimitKB}
              onChange={e => onChangeUpLimit(e.target.value)}
              className="h-8 text-xs tabular-nums"
            />
          </div>
        </div>
        <div className="flex justify-end">
          <Button size="sm" variant="outline" className="h-7.5 text-xs" disabled={actionBusy !== null} onClick={onSaveLimits}>
            {actionBusy === "limits" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Save className="mr-1.5 h-3.5 w-3.5" />}
            应用限速
          </Button>
        </div>
      </div>

      {/* Advanced Download Strategies & Queue Control */}
      <div className="space-y-3 rounded-2xl border border-border bg-card p-4">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
            <SlidersHorizontal className="h-3.5 w-3.5 text-primary" />
            下载策略与队列顺序
            {typeof task.queue_position === "number" && task.queue_position > 0 && (
              <Badge variant="outline" className="ml-1 font-mono text-[10px]">
                队列 #{task.queue_position}
              </Badge>
            )}
          </div>
          <div className="flex items-center gap-1">
            <Button size="icon-sm" className="h-6.5 w-6.5" variant="outline" title="队列置顶" disabled={actionBusy !== null} onClick={() => onQueueAction("top")}>
              <ArrowUpToLine className="h-3 w-3" />
            </Button>
            <Button size="icon-sm" className="h-6.5 w-6.5" variant="outline" title="队列上移" disabled={actionBusy !== null} onClick={() => onQueueAction("up")}>
              <ArrowUp className="h-3 w-3" />
            </Button>
            <Button size="icon-sm" className="h-6.5 w-6.5" variant="outline" title="队列下移" disabled={actionBusy !== null} onClick={() => onQueueAction("down")}>
              <ArrowDown className="h-3 w-3" />
            </Button>
            <Button size="icon-sm" className="h-6.5 w-6.5" variant="outline" title="队列置底" disabled={actionBusy !== null} onClick={() => onQueueAction("bottom")}>
              <ArrowDownToLine className="h-3 w-3" />
            </Button>
          </div>
        </div>

        <div className="divide-y divide-border rounded-xl border border-border bg-background/60 text-xs">
          {(
            [
              { key: "force_start", label: "强制开始 (Force Start)", desc: "忽略队列上限立即传输", checked: Boolean(task.force_start), qbOnly: false },
              { key: "sequential_download", label: "顺序下载", desc: "按顺序下载分片，适合边下边看", checked: Boolean(task.sequential_download), qbOnly: false },
              { key: "first_last_piece_prio", label: "首尾块优先", desc: "优先下载媒体头尾索引块", checked: Boolean(task.first_last_piece_prio), qbOnly: true },
              { key: "super_seeding", label: "超级做种", desc: "仅向节点分发稀缺分片", checked: Boolean(task.super_seeding), qbOnly: true },
              { key: "auto_tmm", label: "自动种子管理 (AutoTMM)", desc: "跟随分类路径自动整理目录", checked: Boolean(task.auto_tmm), qbOnly: true },
            ] as const
          )
            .filter(item => isQB || !item.qbOnly)
            .map(item => (
              <div key={item.key} className="flex items-center justify-between gap-3 px-3 py-2">
                <div className="min-w-0">
                  <div className="font-medium text-foreground">{item.label}</div>
                  <div className="text-[10.5px] text-muted-foreground">{item.desc}</div>
                </div>
                <Switch
                  checked={item.checked}
                  disabled={actionBusy !== null}
                  onCheckedChange={next => onToggleOption(item.key, next)}
                />
              </div>
            ))}
        </div>
      </div>

      {/* Per-torrent Share Ratio & Seeding Time Limits */}
      <div className="space-y-3 rounded-2xl border border-border bg-card p-4">
        <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
          <Scale className="h-3.5 w-3.5 text-primary" />
          单任务分享率与保种上限
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <div className="space-y-1.5">
            <Label className="text-[11px] text-muted-foreground">分享率上限</Label>
            <SegmentedControl<ShareLimitMode>
              value={ratioMode}
              onChange={onChangeRatioMode}
              options={[
                { value: "global", label: "全局" },
                { value: "unlimited", label: "不限" },
                { value: "custom", label: "自定义" },
              ]}
              className="grid w-full grid-cols-3"
            />
            {ratioMode === "custom" && (
              <Input
                type="number"
                min={0}
                step={0.1}
                value={ratioInput}
                onChange={e => onChangeRatioInput(e.target.value)}
                className="h-8 font-mono text-xs tabular-nums"
                placeholder="如 2.0"
              />
            )}
          </div>
          <div className="space-y-1.5">
            <Label className="text-[11px] text-muted-foreground">保种时长上限（分钟）</Label>
            <SegmentedControl<ShareLimitMode>
              value={seedTimeMode}
              onChange={onChangeSeedTimeMode}
              options={[
                { value: "global", label: "全局" },
                { value: "unlimited", label: "不限" },
                { value: "custom", label: "自定义" },
              ]}
              className="grid w-full grid-cols-3"
            />
            {seedTimeMode === "custom" && (
              <div className="space-y-1.5">
                <Input
                  type="number"
                  min={0}
                  value={seedTimeInput}
                  onChange={e => onChangeSeedTimeInput(e.target.value)}
                  className="h-8 font-mono text-xs tabular-nums"
                  placeholder="如 1440 = 24 小时"
                />
                <div className="flex flex-wrap gap-1">
                  {[
                    { label: "24h", val: "1440" },
                    { label: "7天", val: "10080" },
                    { label: "30天", val: "43200" },
                  ].map(p => (
                    <button
                      key={p.val}
                      type="button"
                      onClick={() => onChangeSeedTimeInput(p.val)}
                      className="cursor-pointer rounded-full border border-border bg-background px-2 py-0.5 text-[10px] text-muted-foreground hover:border-primary/40 hover:text-foreground"
                    >
                      {p.label}
                    </button>
                  ))}
                </div>
              </div>
            )}
          </div>
        </div>
        <div className="flex justify-end">
          <Button size="sm" variant="outline" className="h-7.5 text-xs" disabled={actionBusy !== null} onClick={onSaveShareLimits}>
            {actionBusy === "share" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Save className="mr-1.5 h-3.5 w-3.5" />}
            保存保种上限
          </Button>
        </div>
      </div>
    </div>
  )
}
