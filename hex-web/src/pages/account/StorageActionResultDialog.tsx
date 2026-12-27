import { Copy } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { copyText } from "@/lib/utils"
import { formatActionValue, type StorageActionResultModalState } from "./storagePoolUtils"

interface StorageActionResultDialogProps {
  result: StorageActionResultModalState | null
  onClose: () => void
  onNotify: (type: "success" | "error", text: string) => void
}

export default function StorageActionResultDialog({
  result,
  onClose,
  onNotify,
}: StorageActionResultDialogProps) {
  return (
    <Dialog open={Boolean(result)} onOpenChange={open => { if (!open) onClose() }}>
      <DialogContent className="max-h-[85dvh] overflow-y-auto bg-card sm:max-w-lg">
        {result && (
          <>
            <DialogHeader>
              <DialogTitle>{result.title}</DialogTitle>
              <DialogDescription>
                {result.instanceName} · {result.message}
              </DialogDescription>
            </DialogHeader>
            <div className="space-y-2 py-2">
              {Object.entries(result.data).map(([key, val]) => {
                const formatted = formatActionValue(key, val)
                const isComplex = typeof val === "object" && val !== null
                return (
                  <div key={key} className="rounded-lg border border-border/70 bg-muted/35 px-3 py-2">
                    <div className="flex items-center justify-between gap-2">
                      <span className="font-mono text-[11px] font-medium text-muted-foreground">{key}</span>
                      <Button
                        variant="ghost"
                        size="xs"
                        className="h-6 px-1.5 text-[11px]"
                        onClick={() => {
                          void copyText(typeof val === "string" || typeof val === "number" ? String(val) : formatted)
                          onNotify("success", `已复制 ${key}`)
                        }}
                      >
                        <Copy className="h-3 w-3" />
                        复制
                      </Button>
                    </div>
                    {isComplex ? (
                      <pre className="mt-1.5 max-h-48 overflow-auto rounded bg-background/80 p-2 font-mono text-[11px] text-foreground">
                        {formatted}
                      </pre>
                    ) : (
                      <div className="mt-1 break-all font-mono text-xs text-foreground">{formatted}</div>
                    )}
                  </div>
                )
              })}
            </div>
            <DialogFooter>
              <Button
                variant="outline"
                size="sm"
                onClick={() => {
                  void copyText(JSON.stringify(result.data, null, 2))
                  onNotify("success", "已复制完整结果 JSON")
                }}
              >
                <Copy className="h-3.5 w-3.5" />
                复制全部 JSON
              </Button>
              <Button size="sm" onClick={onClose}>
                关闭
              </Button>
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  )
}
