import { HardDrive, Loader2, Lock } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { formatBytes, VIDEO_EXT_RE, type UnlockConfirmState } from "./mediaResourceSearchUtils"
import type { ActiveSearchResultItem, SharePreviewFile } from "./types"

interface SharePreviewTransferDialogProps {
  previewItem: ActiveSearchResultItem | null
  previewTitle: string
  effectiveSavePath: string
  previewLoading: boolean
  previewSubmitting: boolean
  nonDirPreviewFiles: SharePreviewFile[]
  previewSelected: Set<string>
  onClose: () => void
  onChangeSelected: (next: Set<string>) => void
  onConfirmTransfer: () => void
}

export function SharePreviewTransferDialog({
  previewItem,
  previewTitle,
  effectiveSavePath,
  previewLoading,
  previewSubmitting,
  nonDirPreviewFiles,
  previewSelected,
  onClose,
  onChangeSelected,
  onConfirmTransfer,
}: SharePreviewTransferDialogProps) {
  return (
    <Dialog open={Boolean(previewItem)} onOpenChange={v => { if (!v) onClose() }}>
      <DialogContent className="max-w-xl bg-card">
        <DialogHeader>
          <DialogTitle className="truncate">挑选 115 分享文件</DialogTitle>
          <DialogDescription className="truncate">
            {previewTitle || previewItem?.title} · 将转存至 <span className="font-mono">{effectiveSavePath}</span>
          </DialogDescription>
        </DialogHeader>

        {previewLoading ? (
          <div className="flex items-center justify-center gap-2 py-10 text-xs text-muted-foreground">
            <Loader2 className="h-4 w-4 animate-spin text-primary" />
            正在读取分享文件列表...
          </div>
        ) : nonDirPreviewFiles.length === 0 ? (
          <div className="py-8 text-center text-xs text-muted-foreground">
            未解析到可选文件，可以直接使用「转存」保存整个分享。
          </div>
        ) : (
          <div className="space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
              <div className="flex items-center gap-1.5">
                <Button
                  type="button"
                  size="xs"
                  variant="outline"
                  onClick={() => onChangeSelected(new Set(nonDirPreviewFiles.map(f => f.id)))}
                >
                  全选 ({nonDirPreviewFiles.length})
                </Button>
                <Button
                  type="button"
                  size="xs"
                  variant="outline"
                  onClick={() => onChangeSelected(new Set(nonDirPreviewFiles.filter(f => VIDEO_EXT_RE.test(f.name)).map(f => f.id)))}
                >
                  仅选视频
                </Button>
                <Button
                  type="button"
                  size="xs"
                  variant="ghost"
                  onClick={() => onChangeSelected(new Set())}
                >
                  清空
                </Button>
              </div>
              <span className="text-muted-foreground tabular-nums">已选 {previewSelected.size} 项</span>
            </div>

            <div className="max-h-72 space-y-1 overflow-y-auto rounded-xl border border-border bg-background/60 p-2">
              {nonDirPreviewFiles.map(f => {
                const checked = previewSelected.has(f.id)
                return (
                  <label
                    key={f.id}
                    className="flex cursor-pointer items-center gap-2.5 rounded-lg px-2 py-1.5 text-xs hover:bg-secondary/60"
                  >
                    <input
                      type="checkbox"
                      className="h-3.5 w-3.5 shrink-0 rounded border-border accent-primary"
                      checked={checked}
                      onChange={e => {
                        const val = e.target.checked
                        const next = new Set(previewSelected)
                        if (val) next.add(f.id)
                        else next.delete(f.id)
                        onChangeSelected(next)
                      }}
                    />
                    <span className="min-w-0 flex-1 break-all text-foreground" title={f.path || f.name}>
                      {f.path && f.path !== `/${f.name}` ? f.path : f.name}
                    </span>
                    <span className="shrink-0 font-mono text-[11px] text-muted-foreground tabular-nums">
                      {formatBytes(f.size)}
                    </span>
                  </label>
                )
              })}
            </div>
          </div>
        )}

        <DialogFooter>
          <Button variant="outline" size="sm" onClick={onClose}>
            取消
          </Button>
          <Button
            size="sm"
            disabled={previewLoading || previewSubmitting || previewSelected.size === 0}
            onClick={onConfirmTransfer}
          >
            {previewSubmitting ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <HardDrive className="h-3.5 w-3.5" />}
            转存选中 ({previewSelected.size})
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}

interface PaidUnlockConfirmDialogProps {
  unlockConfirm: UnlockConfirmState | null
  onClose: () => void
  onConfirm: () => void
}

export function PaidUnlockConfirmDialog({
  unlockConfirm,
  onClose,
  onConfirm,
}: PaidUnlockConfirmDialogProps) {
  return (
    <Dialog open={Boolean(unlockConfirm)} onOpenChange={v => { if (!v) onClose() }}>
      <DialogContent className="max-w-md bg-card">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-1.5">
            <Lock className="h-4 w-4 text-amber-500" />
            确认消耗积分解锁资源
          </DialogTitle>
          <DialogDescription>
            本次解锁将向来源站消耗 <span className="font-semibold text-foreground">{unlockConfirm?.item.unlock_cost ?? 0} 积分</span>。解锁成功后链接会自动缓存在本地，后续再次操作同一资源不会重复扣分。
          </DialogDescription>
        </DialogHeader>
        {unlockConfirm && (
          <div className="space-y-1 rounded-lg border border-border bg-background/60 p-3 text-xs">
            <p className="break-words font-medium text-foreground">{unlockConfirm.item.title}</p>
            <p className="text-muted-foreground">
              来源：{unlockConfirm.item.source_names.join(" / ")}
              {unlockConfirm.item.size_bytes ? ` · 体积：${formatBytes(unlockConfirm.item.size_bytes)}` : ""}
            </p>
          </div>
        )}
        <DialogFooter>
          <Button variant="outline" size="sm" onClick={onClose}>
            取消
          </Button>
          <Button size="sm" onClick={onConfirm}>
            <Lock className="h-3.5 w-3.5" />
            确认解锁（-{unlockConfirm?.item.unlock_cost ?? 0} 积分）
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
