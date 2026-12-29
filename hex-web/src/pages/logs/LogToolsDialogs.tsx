import { Bug, CalendarDays, Download, FileJson, ScrollText, Sparkles, Trash2 } from "lucide-react"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Switch } from "@/components/ui/switch"
import type { LogDensity, LogSortOrder } from "../logsView"

export interface HostLogExportConfig {
  from: string
  to: string
  exporting: boolean
  error: string
  success: boolean
  onFromChange: (value: string) => void
  onToChange: (value: string) => void
  onExport: () => void
}

interface LogToolsDialogProps {
  open: boolean
  sortOrder: LogSortOrder
  density: LogDensity
  debug115Enabled: boolean
  exporting: boolean
  hostLogExport?: HostLogExportConfig
  onOpenChange: (open: boolean) => void
  onChangeSortOrder: (next: LogSortOrder) => void
  onChangeDensity: (next: LogDensity) => void
  onToggleDebug115: (next: boolean) => void
  onExport: (format: "text" | "json") => void
  onRequestClear: () => void
}

export function LogToolsDialog({
  open,
  sortOrder,
  density,
  debug115Enabled,
  exporting,
  hostLogExport,
  onOpenChange,
  onChangeSortOrder,
  onChangeDensity,
  onToggleDebug115,
  onExport,
  onRequestClear,
}: LogToolsDialogProps) {
  const hostSingleDay = hostLogExport ? hostLogExport.from === hostLogExport.to : false

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Sparkles className="h-4 w-4 text-primary" />
            日志视图与诊断工具
          </DialogTitle>
          <DialogDescription>
            调整活动时间线展示方式、导出快照或切换底层诊断开关。
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-1">
          {/* 展示偏好 */}
          <div className="space-y-2.5 rounded-2xl border border-border/75 bg-secondary/30 p-3">
            <div className="text-[11px] font-semibold text-muted-foreground">时间线显示</div>
            <div className="flex flex-col gap-2 sm:flex-row sm:items-center sm:justify-between sm:gap-3">
              <div className="min-w-0 flex-1">
                <div className="text-xs font-medium text-foreground">排序方向</div>
                <div className="text-[11px] text-muted-foreground">选择最新动态置顶或终端流式追加</div>
              </div>
              <SegmentedControl<LogSortOrder>
                value={sortOrder}
                onChange={onChangeSortOrder}
                className="w-fit shrink-0"
                options={[
                  { value: "newest", label: "最新在上" },
                  { value: "oldest", label: "终端流" },
                ]}
              />
            </div>

            <div className="flex flex-col gap-2 border-t border-border/50 pt-2.5 sm:flex-row sm:items-center sm:justify-between sm:gap-3">
              <div className="min-w-0 flex-1">
                <div className="text-xs font-medium text-foreground">行高密度</div>
                <div className="text-[11px] text-muted-foreground">紧凑便于快速扫读，舒适留白更充足</div>
              </div>
              <SegmentedControl<LogDensity>
                value={density}
                onChange={onChangeDensity}
                className="w-fit shrink-0"
                options={[
                  { value: "compact", label: "紧凑" },
                  { value: "comfortable", label: "舒适" },
                ]}
              />
            </div>
          </div>

          {/* 底层诊断 */}
          <div className="space-y-2.5 rounded-2xl border border-border/75 bg-secondary/30 p-3">
            <div className="text-[11px] font-semibold text-muted-foreground">诊断追踪</div>
            <div className="flex items-center justify-between gap-3">
              <div className="min-w-0">
                <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                  <Bug className="h-3.5 w-3.5 text-muted-foreground" />
                  115 接口详细调试
                </div>
                <div className="text-[11px] text-muted-foreground">
                  排查网盘接口异常时临时开启，平时建议保持关闭
                </div>
              </div>
              <Switch checked={debug115Enabled} onCheckedChange={onToggleDebug115} />
            </div>
          </div>

          {/* Lux 服务端按 UTC 日期导出运行日志（仅融合模式） */}
          {hostLogExport && (
            <div className="space-y-2.5 rounded-2xl border border-border/75 bg-secondary/30 p-3">
              <div className="flex items-center gap-1.5 text-[11px] font-semibold text-muted-foreground">
                <CalendarDays className="h-3.5 w-3.5" />
                服务端运行日志（UTC）
              </div>
              <div className="text-[11px] text-muted-foreground">
                单日下载原始 .log，跨日自动打包 ZIP，最多选择 31 天。
              </div>
              <div className="grid grid-cols-2 gap-2">
                <label className="space-y-1 text-[11px] text-muted-foreground">
                  <span>起始日期</span>
                  <input
                    aria-label="日志起始日期"
                    type="date"
                    value={hostLogExport.from}
                    onChange={e => hostLogExport.onFromChange(e.target.value)}
                    className="h-8 w-full rounded-lg border border-input bg-background px-2 text-xs text-foreground"
                  />
                </label>
                <label className="space-y-1 text-[11px] text-muted-foreground">
                  <span>结束日期</span>
                  <input
                    aria-label="日志结束日期"
                    type="date"
                    value={hostLogExport.to}
                    onChange={e => hostLogExport.onToChange(e.target.value)}
                    className="h-8 w-full rounded-lg border border-input bg-background px-2 text-xs text-foreground"
                  />
                </label>
              </div>
              <div className="flex items-center justify-between gap-2">
                <div className="min-w-0 flex-1 text-[11px]">
                  {hostLogExport.error ? (
                    <span className="text-destructive" role="alert">
                      {hostLogExport.error}
                    </span>
                  ) : hostLogExport.success ? (
                    <span className="text-success" role="status">
                      日志已导出。
                    </span>
                  ) : null}
                </div>
                <Button
                  variant="secondary"
                  size="xs"
                  type="button"
                  aria-label={hostSingleDay ? "导出日志文件" : "导出日志 ZIP"}
                  onClick={hostLogExport.onExport}
                  disabled={hostLogExport.exporting}
                >
                  <Download className="mr-1.5 h-3.5 w-3.5" />
                  {hostLogExport.exporting ? "准备中…" : hostSingleDay ? "导出日志文件" : "导出日志 ZIP"}
                </Button>
              </div>
            </div>
          )}

          {/* 导出与维护 */}
          <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
            <div className="flex items-center gap-1.5">
              <Button variant="outline" size="xs" onClick={() => onExport("text")} disabled={exporting}>
                <ScrollText className="mr-1.5 h-3.5 w-3.5" />
                {hostLogExport ? "活动快照 .log" : "导出 .log"}
              </Button>
              <Button variant="outline" size="xs" onClick={() => onExport("json")} disabled={exporting}>
                <FileJson className="mr-1.5 h-3.5 w-3.5" />
                {hostLogExport ? "活动快照 .json" : "导出 .json"}
              </Button>
            </div>

            <Button
              variant="outline"
              size="xs"
              className="border-destructive/30 text-destructive hover:bg-destructive/10"
              onClick={onRequestClear}
            >
              <Trash2 className="mr-1.5 h-3.5 w-3.5" />
              清空历史日志
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}

interface LogClearConfirmDialogProps {
  open: boolean
  total: number
  clearing: boolean
  onOpenChange: (open: boolean) => void
  onConfirm: () => void
}

export function LogClearConfirmDialog({
  open,
  total,
  clearing,
  onOpenChange,
  onConfirm,
}: LogClearConfirmDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-sm">
        <DialogHeader>
          <DialogTitle>确认清空全部活动日志？</DialogTitle>
          <DialogDescription>
            将永久删除数据库中全部 {total.toLocaleString()} 条活动日志记录，此操作不可撤销。如需留存建议先导出快照。
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button variant="outline" size="xs" onClick={() => onOpenChange(false)} disabled={clearing}>
            取消
          </Button>
          <Button variant="destructive" size="xs" onClick={onConfirm} disabled={clearing}>
            {clearing ? "清空中..." : "确认清空"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
