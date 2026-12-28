import { cn, isEmbeddedInLux } from "@/lib/utils"
import { Button } from "@/components/ui/button"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import type { HealthReport } from "./types"

type HealthDialogProps = {
  open: boolean
  health: HealthReport | null
  okCount: number
  onOpenChange: (open: boolean) => void
  onNavigateFix: (fixSection: string) => void
}

export function SubscriptionHealthDialog({
  open,
  health,
  okCount,
  onOpenChange,
  onNavigateFix,
}: HealthDialogProps) {
  return (
    <Dialog open={Boolean(health && open)} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-xl">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            全链路联合体检
            {health && (
              <span className="font-mono text-xs font-medium text-muted-foreground">
                {okCount}/{health.checks.length}
              </span>
            )}
          </DialogTitle>
          <DialogDescription>{health?.narrative}</DialogDescription>
        </DialogHeader>
        {health && (
          <div className="max-h-[60vh] divide-y divide-border overflow-y-auto rounded-xl border border-border">
            {health.checks.map(chk => (
              <div key={chk.key} className="flex items-start justify-between gap-3 px-3.5 py-2.5 text-xs">
                <div className="min-w-0">
                  <div className="flex items-center gap-2 font-medium text-foreground">
                    <span
                      className={cn(
                        "h-2 w-2 rounded-full shrink-0",
                        chk.status === "ok"
                          ? "bg-emerald-500"
                          : chk.status === "warn"
                            ? "bg-amber-500"
                            : "bg-rose-500",
                      )}
                    />
                    <span>{chk.label}</span>
                  </div>
                  <p className="mt-0.5 pl-4 text-[11px] leading-relaxed text-muted-foreground">{chk.detail}</p>
                </div>
                {chk.fix_section && (
                  <Button
                    variant="outline"
                    size="xs"
                    className="h-6 px-2 text-[11px] shrink-0"
                    onClick={() => {
                      onOpenChange(false)
                      onNavigateFix(chk.fix_section!)
                    }}
                  >
                    去配置
                  </Button>
                )}
              </div>
            ))}
          </div>
        )}
        <DialogFooter>
          <Button variant="outline" size="sm" onClick={() => onOpenChange(false)}>
            关闭
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

type DeleteDialogProps = {
  target: { id: number; title: string } | null
  deleting: boolean
  onClose: () => void
  onConfirm: () => void
}

export function DeleteSubscriptionDialog({
  target,
  deleting,
  onClose,
  onConfirm,
}: DeleteDialogProps) {
  return (
    <Dialog open={Boolean(target)} onOpenChange={open => !open && onClose()}>
      <DialogContent className="max-w-md">
        <DialogHeader>
          <DialogTitle>确认删除订阅？</DialogTitle>
          <DialogDescription>
            确认移除《{target?.title}》？删除后将停止该作品的自动追更与补搜，但不会删除云盘或{isEmbeddedInLux() ? "媒体库" : " Emby "}中已入库的媒体文件。
          </DialogDescription>
        </DialogHeader>
        <DialogFooter>
          <Button variant="outline" onClick={onClose} disabled={deleting}>
            取消
          </Button>
          <Button variant="destructive" onClick={onConfirm} disabled={deleting}>
            {deleting ? "删除中..." : "确认删除"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
