import { Activity, ArrowDown, ArrowUp, HardDrive } from "lucide-react"
import { cn } from "@/lib/utils"
import type { DownloaderLimits, DownloaderStatus, LandingCheckResult } from "@/pages/subscriptions/types"
import type { DownloaderTaskSummary } from "./consoleTypes"
import { formatBytes, formatSpeed } from "./utils"

type Props = {
  summary: DownloaderTaskSummary
  status: DownloaderStatus | null
  limits: DownloaderLimits | null
  activeLanding: LandingCheckResult | null
}

export default function ConsoleMetricsCards({ summary, status, limits, activeLanding }: Props) {
  return (
    <div className="hg-inset-group grid grid-cols-2 divide-y divide-border/70 lg:grid-cols-4 lg:divide-x lg:divide-y-0">
      <div className="min-w-0 px-4 py-3.5">
        <div className="flex items-center justify-between text-[11.5px] font-medium text-muted-foreground">
          <span>实时下载</span>
          <ArrowDown className="h-3.5 w-3.5 shrink-0 text-primary" />
        </div>
        <div className="mt-1.5 truncate font-mono text-[18px] sm:text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
          {formatSpeed(summary.totalDL)}
        </div>
        <div className="mt-1 flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums">
          <span className="whitespace-nowrap">下载中 {summary.counts.downloading}</span>
          <span className="whitespace-nowrap">{limits?.download_bps ? `限 ${formatSpeed(limits.download_bps)}` : "不限速"}</span>
        </div>
      </div>

      <div className="min-w-0 px-4 py-3.5">
        <div className="flex items-center justify-between text-[11.5px] font-medium text-muted-foreground">
          <span>实时上传</span>
          <ArrowUp className="h-3.5 w-3.5 shrink-0 text-primary" />
        </div>
        <div className="mt-1.5 truncate font-mono text-[18px] sm:text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
          {formatSpeed(summary.totalUL)}
        </div>
        <div className="mt-1 flex flex-wrap items-center justify-between gap-x-2 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums">
          <span className="whitespace-nowrap">做种中 {summary.counts.seeding}</span>
          <span className="whitespace-nowrap">{limits?.upload_bps ? `限 ${formatSpeed(limits.upload_bps)}` : "不限速"}</span>
        </div>
      </div>

      <div className="min-w-0 px-4 py-3.5">
        <div className="flex items-center justify-between text-[11.5px] font-medium text-muted-foreground">
          <span>任务总览</span>
          <Activity className="h-3.5 w-3.5 shrink-0 text-primary" />
        </div>
        <div className="mt-1.5 flex flex-wrap items-baseline gap-x-1.5 gap-y-0.5">
          <span className="font-mono text-[18px] sm:text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
            {summary.counts.all}
          </span>
          <span className="truncate text-xs text-muted-foreground tabular-nums">{formatBytes(summary.totalSize)}</span>
        </div>
        <div className="mt-1 flex flex-wrap items-center gap-x-1.5 gap-y-0.5 text-[11px] text-muted-foreground tabular-nums">
          <span className="whitespace-nowrap">暂停 {summary.counts.paused}</span>
          <span>·</span>
          <span className={cn("whitespace-nowrap", summary.counts.error > 0 && "font-medium text-destructive")}>
            异常 {summary.counts.error}
          </span>
        </div>
      </div>

      <div className="min-w-0 px-4 py-3.5">
        <div className="flex items-center justify-between text-[11.5px] font-medium text-muted-foreground">
          <span>磁盘可用空间</span>
          <HardDrive className="h-3.5 w-3.5 shrink-0 text-primary" />
        </div>
        <div className="mt-1.5 truncate font-mono text-[18px] sm:text-[20px] font-bold tracking-[-0.025em] text-foreground tabular-nums">
          {status?.free_space_bytes ? formatBytes(status.free_space_bytes) : "—"}
        </div>
        <div className="mt-1 truncate text-[11px] text-muted-foreground">
          {activeLanding
            ? activeLanding.readable && activeLanding.same_device
              ? "同盘硬链暂存已就绪"
              : activeLanding.readable
                ? "跨盘复制模式"
                : "宿主机路径不可见"
            : status?.default_save_path || "—"}
        </div>
      </div>
    </div>
  )
}
