import { useMemo, useState } from "react"
import { Activity, BarChart3, Globe, Layers } from "lucide-react"
import { Card } from "@/components/ui/card"
import { SegmentedControl } from "@/components/ui/segmented-control"
import type { DownloaderTask } from "@/pages/subscriptions/types"
import { extractTrackerHost, formatBytes, formatSpeed } from "./utils"

export type SpeedPoint = {
  ts: number
  dl: number
  ul: number
}

type Props = {
  tasks: DownloaderTask[]
  history: SpeedPoint[]
  isQB: boolean
  onSelectTracker: (host: string) => void
  onSelectCategory: (cat: string) => void
}

function buildPolyline(points: number[], maxVal: number, width: number, height: number, padY: number): string {
  if (points.length === 0) return ""
  const usableH = height - padY * 2
  if (points.length === 1) {
    const y = height - padY - (maxVal > 0 ? (points[0] / maxVal) * usableH : 0)
    return `0,${y.toFixed(1)} ${width},${y.toFixed(1)}`
  }
  return points
    .map((val, idx) => {
      const x = (idx / (points.length - 1)) * width
      const y = height - padY - (maxVal > 0 ? (val / maxVal) * usableH : 0)
      return `${x.toFixed(1)},${y.toFixed(1)}`
    })
    .join(" ")
}

function buildArea(points: number[], maxVal: number, width: number, height: number, padY: number): string {
  const line = buildPolyline(points, maxVal, width, height, padY)
  if (!line) return ""
  const base = (height - padY).toFixed(1)
  return `0,${base} ${line} ${width},${base}`
}

export default function AnalyticsPanel({
  tasks,
  history,
  isQB,
  onSelectTracker,
  onSelectCategory,
}: Props) {
  const [groupBy, setGroupBy] = useState<"tracker" | "category">("tracker")

  const chartStats = useMemo(() => {
    const dls = history.map(p => p.dl)
    const uls = history.map(p => p.ul)
    const peakDL = dls.length ? Math.max(...dls) : 0
    const peakUL = uls.length ? Math.max(...uls) : 0
    const avgDL = dls.length ? dls.reduce((a, b) => a + b, 0) / dls.length : 0
    const avgUL = uls.length ? uls.reduce((a, b) => a + b, 0) / uls.length : 0
    const maxScale = Math.max(peakDL, peakUL, 1024)
    return { dls, uls, peakDL, peakUL, avgDL, avgUL, maxScale }
  }, [history])

  const breakdown = useMemo(() => {
    const map = new Map<
      string,
      { key: string; label: string; count: number; seeding: number; size: number; uploaded: number }
    >()
    let grandSize = 0
    for (const t of tasks) {
      grandSize += t.total_size || 0
      const rawKey =
        groupBy === "category" && isQB
          ? (t.category || "").trim() || "__empty__"
          : extractTrackerHost(t.tracker) || "__none__"
      const label =
        rawKey === "__empty__"
          ? "未分类"
          : rawKey === "__none__"
            ? "无 Tracker / 磁力"
            : rawKey
      const cur = map.get(rawKey) || { key: rawKey, label, count: 0, seeding: 0, size: 0, uploaded: 0 }
      cur.count++
      if (t.state === "seeding") cur.seeding++
      cur.size += t.total_size || 0
      cur.uploaded += t.uploaded_bytes || 0
      map.set(rawKey, cur)
    }
    const items = Array.from(map.values()).sort((a, b) => b.size - a.size || b.count - a.count)
    return { items, grandSize }
  }, [tasks, groupBy, isQB])

  const W = 460
  const H = 136
  const PAD = 10

  const dlLine = buildPolyline(chartStats.dls, chartStats.maxScale, W, H, PAD)
  const dlArea = buildArea(chartStats.dls, chartStats.maxScale, W, H, PAD)
  const ulLine = buildPolyline(chartStats.uls, chartStats.maxScale, W, H, PAD)
  const ulArea = buildArea(chartStats.uls, chartStats.maxScale, W, H, PAD)

  const formatTimeLabel = (ts?: number) => {
    if (!ts) return "—"
    const d = new Date(ts)
    return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}:${String(d.getSeconds()).padStart(2, "0")}`
  }

  return (
    <div className="grid gap-3 lg:grid-cols-2">
      {/* Live DL / UL Speed Chart */}
      <Card className="p-4 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
            <Activity className="h-3.5 w-3.5 text-primary" />
            实时速率走势
            <span className="font-normal text-[11px] text-muted-foreground">
              （最近 {history.length} 次采样，开启自动刷新可持续绘制）
            </span>
          </div>
          <div className="flex items-center gap-3 text-[11px] font-mono tabular-nums">
            <span className="inline-flex items-center gap-1 text-primary">
              <span className="h-2 w-2 rounded-full bg-primary" />
              峰值 ↓ {formatSpeed(chartStats.peakDL)}
            </span>
            <span className="inline-flex items-center gap-1 text-emerald-600 dark:text-emerald-400">
              <span className="h-2 w-2 rounded-full bg-emerald-500" />
              峰值 ↑ {formatSpeed(chartStats.peakUL)}
            </span>
          </div>
        </div>

        <div className="relative rounded-xl border border-border bg-background/60 p-2">
          <svg viewBox={`0 0 ${W} ${H}`} className="h-[136px] w-full overflow-visible">
            <defs>
              <linearGradient id="hgDlGrad" x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stopColor="var(--color-primary)" stopOpacity="0.28" />
                <stop offset="100%" stopColor="var(--color-primary)" stopOpacity="0.02" />
              </linearGradient>
              <linearGradient id="hgUlGrad" x1="0" y1="0" x2="0" y2="1">
                <stop offset="0%" stopColor="#10b981" stopOpacity="0.24" />
                <stop offset="100%" stopColor="#10b981" stopOpacity="0.02" />
              </linearGradient>
            </defs>
            {[0.25, 0.5, 0.75, 1].map(frac => {
              const y = H - PAD - frac * (H - PAD * 2)
              return (
                <line
                  key={frac}
                  x1={0}
                  x2={W}
                  y1={y}
                  y2={y}
                  stroke="var(--color-border)"
                  strokeDasharray="3 3"
                  strokeWidth={1}
                />
              )
            })}
            {dlArea && <polygon points={dlArea} fill="url(#hgDlGrad)" />}
            {ulArea && <polygon points={ulArea} fill="url(#hgUlGrad)" />}
            {dlLine && (
              <polyline
                points={dlLine}
                fill="none"
                stroke="var(--color-primary)"
                strokeWidth={2}
                strokeLinejoin="round"
                strokeLinecap="round"
              />
            )}
            {ulLine && (
              <polyline
                points={ulLine}
                fill="none"
                stroke="#10b981"
                strokeWidth={2}
                strokeLinejoin="round"
                strokeLinecap="round"
              />
            )}
          </svg>
          <div className="mt-1 flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5 text-[10.5px] font-mono text-muted-foreground tabular-nums">
            <span className="hidden sm:inline">{formatTimeLabel(history[0]?.ts)}</span>
            <span className="mx-auto sm:mx-0">均速 ↓ {formatSpeed(chartStats.avgDL)} · ↑ {formatSpeed(chartStats.avgUL)}</span>
            <span className="hidden sm:inline">{formatTimeLabel(history[history.length - 1]?.ts)}</span>
          </div>
        </div>
      </Card>

      {/* Per-Tracker / Per-Category Disk Usage & Seeding Breakdown */}
      <Card className="p-4 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-1.5 text-xs font-semibold text-foreground">
            <BarChart3 className="h-3.5 w-3.5 text-primary" />
            体积与保种分布
            <span className="font-normal text-[11px] text-muted-foreground">（点击条目可快速筛选）</span>
          </div>
          {isQB && (
            <SegmentedControl<"tracker" | "category">
              value={groupBy}
              onChange={setGroupBy}
              options={[
                { value: "tracker", label: "按站点" },
                { value: "category", label: "按分类" },
              ]}
            />
          )}
        </div>

        {breakdown.items.length === 0 ? (
          <div className="flex h-[152px] items-center justify-center rounded-xl border border-border bg-background/50 text-xs text-muted-foreground">
            暂无任务分布数据
          </div>
        ) : (
          <div className="max-h-[162px] space-y-2 overflow-y-auto pr-1">
            {breakdown.items.slice(0, 12).map(item => {
              const pct = breakdown.grandSize > 0 ? Math.min(100, (item.size / breakdown.grandSize) * 100) : 0
              const clickable =
                (groupBy === "tracker" && item.key !== "__none__") ||
                (groupBy === "category" && isQB)
              return (
                <button
                  key={item.key}
                  type="button"
                  disabled={!clickable}
                  onClick={() => {
                    if (groupBy === "category" && isQB) onSelectCategory(item.key)
                    else if (item.key !== "__none__") onSelectTracker(item.key)
                  }}
                  className="block w-full rounded-xl border border-border/70 bg-background/60 px-3 py-2 text-left transition-colors hover:border-primary/40 hover:bg-background disabled:cursor-default disabled:hover:border-border/70 cursor-pointer"
                >
                  <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5 text-xs">
                    <span className="flex min-w-0 flex-1 items-center gap-1.5 font-medium text-foreground">
                      {groupBy === "category" && isQB ? (
                        <Layers className="h-3 w-3 shrink-0 text-primary" />
                      ) : (
                        <Globe className="h-3 w-3 shrink-0 text-primary" />
                      )}
                      <span className="min-w-0 truncate">{item.label}</span>
                    </span>
                    <span className="shrink-0 font-mono text-[11px] text-muted-foreground tabular-nums">
                      {formatBytes(item.size)} · {item.count} 个（保种 {item.seeding}）
                    </span>
                  </div>
                  <div className="mt-1.5 flex items-center gap-2">
                    <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-secondary">
                      <div className="h-full rounded-full bg-primary/80" style={{ width: `${Math.max(2, pct)}%` }} />
                    </div>
                    <span className="w-10 text-right font-mono text-[10.5px] text-muted-foreground tabular-nums">
                      {pct.toFixed(1)}%
                    </span>
                  </div>
                </button>
              )
            })}
          </div>
        )}
      </Card>
    </div>
  )
}
