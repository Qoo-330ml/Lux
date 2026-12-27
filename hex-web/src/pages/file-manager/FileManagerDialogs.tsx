import { Loader2, Sparkles } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { EmptyState } from "@/components/ui/empty-state"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import type {
  FileOperationStatus,
  FileSource,
  OrganizerTask,
  RapidTransferStatus,
} from "./fileManagerUtils"

type FileOrganizeDialogProps = {
  open: boolean
  source: FileSource
  selectedCount: number
  organizerTasks: OrganizerTask[]
  availableOrganizerTasks: Array<{ task: OrganizerTask; index: number }>
  selectedOrganizerTask: string
  organizing: boolean
  onOpenChange: (open: boolean) => void
  onSelectTask: (value: string) => void
  onConfirm: () => void
}

export function FileOrganizeDialog({
  open,
  source,
  selectedCount,
  organizerTasks,
  availableOrganizerTasks,
  selectedOrganizerTask,
  organizing,
  onOpenChange,
  onSelectTask,
  onConfirm,
}: FileOrganizeDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>识别整理选中文件</DialogTitle>
          <DialogDescription>
            选择一个已创建的整理任务，将使用该任务除来源目录外的配置整理当前选中的 {selectedCount} 个项目。
          </DialogDescription>
        </DialogHeader>
        <div className="space-y-3">
          {availableOrganizerTasks.length === 0 ? (
            <EmptyState icon={<Sparkles />} title={source === "local" ? "暂无本地整理任务" : "暂无云端整理任务"} />
          ) : (
            <>
              <Select value={selectedOrganizerTask} onValueChange={onSelectTask}>
                <SelectTrigger><SelectValue placeholder="选择整理任务" /></SelectTrigger>
                <SelectContent>
                  {availableOrganizerTasks.map(({ task, index }) => (
                    <SelectItem key={index} value={String(index)}>
                      {task.name || `整理任务 #${index + 1}`}{task.enabled === false ? "（未启用）" : ""}{task.dry_run ? "（演练）" : ""}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
              {selectedOrganizerTask && organizerTasks[Number(selectedOrganizerTask)] && (
                <div className="space-y-1 rounded-md border bg-muted/30 p-3 text-xs text-muted-foreground">
                  <div className="break-all">电影目标：{organizerTasks[Number(selectedOrganizerTask)].movie_dest_path || "未配置"}</div>
                  <div className="break-all">剧集目标：{organizerTasks[Number(selectedOrganizerTask)].tv_dest_path || "未配置"}</div>
                  <div>模式：{organizerTasks[Number(selectedOrganizerTask)].dry_run ? "演练，不实际改名移动" : "实际执行"}</div>
                </div>
              )}
            </>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={organizing} className="bg-card hover:bg-[var(--color-surface-hover)]">
            取消
          </Button>
          <Button onClick={onConfirm} disabled={organizing || !selectedOrganizerTask || availableOrganizerTasks.length === 0}>
            {organizing ? <Loader2 className="h-4 w-4 animate-spin" /> : <Sparkles className="h-4 w-4" />}
            开始整理
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

type FileOperationMonitorDialogProps = {
  open: boolean
  rapidStatus: RapidTransferStatus | null
  operations: FileOperationStatus[]
  onOpenChange: (open: boolean) => void
}

export function FileOperationMonitorDialog({
  open,
  rapidStatus,
  operations,
  onOpenChange,
}: FileOperationMonitorDialogProps) {
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle>文件操作记录</DialogTitle>
          <DialogDescription>最近 20 条文件管理与跨账号复制任务状态。</DialogDescription>
        </DialogHeader>
        <div className="space-y-2.5">
          {rapidStatus?.running && (
            <div className="rounded-lg border bg-muted/40 p-2.5 text-xs">
              <div className="flex items-center gap-1 font-medium text-foreground">
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
                跨账号复制
              </div>
              <div className="mt-1 text-muted-foreground">
                {rapidStatus.processed}/{rapidStatus.total || "?"}，成功 {rapidStatus.transferred}，已存在 {rapidStatus.existed}，失败 {rapidStatus.failed}
              </div>
              {rapidStatus.message ? <div className="mt-1 break-all text-muted-foreground">{rapidStatus.message}</div> : null}
            </div>
          )}
          {operations.length === 0 && !rapidStatus?.running ? (
            <div className="py-6 text-center text-xs text-muted-foreground">暂无文件操作</div>
          ) : (
            <div className="max-h-72 space-y-2 overflow-auto">
              {operations.map(item => (
                <div key={item.id} className="rounded-lg border p-2.5 text-xs">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-medium text-foreground">{item.title}</span>
                    <span className={item.state === "error" ? "text-destructive" : item.state === "success" ? "text-emerald-600" : "text-muted-foreground"}>
                      {item.state === "running" ? "执行中" : item.state === "success" ? "完成" : "失败"}
                    </span>
                  </div>
                  <div className="mt-1 break-all text-muted-foreground">{item.detail}</div>
                </div>
              ))}
            </div>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" size="sm" onClick={() => onOpenChange(false)}>
            关闭
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
