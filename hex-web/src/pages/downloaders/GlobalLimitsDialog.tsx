import { useEffect, useState } from "react"
import { Gauge, Loader2, Turtle } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import type { DownloaderLimits } from "@/pages/subscriptions/types"

type Props = {
  open: boolean
  onOpenChange: (open: boolean) => void
  downloaderId: string
  downloaderName: string
  downloaderType: string
  initialLimits: DownloaderLimits | null
  onSaved: (limits: DownloaderLimits) => void
}

const SPEED_PRESETS = [
  { label: "不限", kb: 0 },
  { label: "2 MB/s", kb: 2048 },
  { label: "5 MB/s", kb: 5120 },
  { label: "10 MB/s", kb: 10240 },
  { label: "30 MB/s", kb: 30720 },
  { label: "50 MB/s", kb: 51200 },
]

export default function GlobalLimitsDialog({
  open,
  onOpenChange,
  downloaderId,
  downloaderName,
  downloaderType,
  initialLimits,
  onSaved,
}: Props) {
  const { toast } = useToast()
  const isQB = downloaderType === "qbittorrent"

  const [dlKB, setDlKB] = useState("0")
  const [upKB, setUpKB] = useState("0")
  const [altSpeed, setAltSpeed] = useState(false)
  const [maxDL, setMaxDL] = useState("")
  const [maxUL, setMaxUL] = useState("")
  const [maxTotal, setMaxTotal] = useState("")
  const [saving, setSaving] = useState(false)

  useEffect(() => {
    if (!open) return
    setDlKB(String(Math.round(((initialLimits?.download_bps ?? 0) || 0) / 1024)))
    setUpKB(String(Math.round(((initialLimits?.upload_bps ?? 0) || 0) / 1024)))
    setAltSpeed(Boolean(initialLimits?.alt_speed))
    setMaxDL(initialLimits?.max_active_downloads !== undefined ? String(initialLimits.max_active_downloads) : "")
    setMaxUL(initialLimits?.max_active_uploads !== undefined ? String(initialLimits.max_active_uploads) : "")
    setMaxTotal(initialLimits?.max_active_torrents !== undefined ? String(initialLimits.max_active_torrents) : "")
  }, [open, initialLimits])

  const handleSave = async () => {
    setSaving(true)
    try {
      const payload: DownloaderLimits = {
        download_bps: Math.max(0, Math.round((Number(dlKB) || 0) * 1024)),
        upload_bps: Math.max(0, Math.round((Number(upKB) || 0) * 1024)),
        alt_speed: altSpeed,
      }
      if (maxDL.trim() !== "") payload.max_active_downloads = Number(maxDL)
      if (maxUL.trim() !== "") payload.max_active_uploads = Number(maxUL)
      if (isQB && maxTotal.trim() !== "") payload.max_active_torrents = Number(maxTotal)

      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(downloaderId)}/limits`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "保存限速配置失败")
      toast({ variant: "success", text: "已更新下载器全局限速与队列参数" })
      onSaved(data as DownloaderLimits)
      onOpenChange(false)
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSaving(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Gauge className="h-4 w-4 text-primary" />
            全局速率与队列设置
          </DialogTitle>
          <DialogDescription>实时调整「{downloaderName}」的带宽上限与并发任务数</DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-1">
          <div className="flex items-center justify-between gap-3 rounded-xl border border-border bg-card/70 px-3.5 py-3">
            <div className="flex min-w-0 flex-1 items-center gap-2.5">
              <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-amber-500/14 text-amber-600 dark:text-amber-400">
                <Turtle className="h-4 w-4" />
              </div>
              <div className="min-w-0">
                <div className="text-xs font-semibold text-foreground">备用限速（龟速模式）</div>
                <div className="text-[11px] text-muted-foreground">启用下载器内置的备用速率限制预设</div>
              </div>
            </div>
            <Switch checked={altSpeed} onCheckedChange={setAltSpeed} />
          </div>

          <div className="space-y-2">
            <Label className="text-xs">全局下载限速 (KB/s，0 表示不限)</Label>
            <Input
              type="number"
              min={0}
              value={dlKB}
              onChange={e => setDlKB(e.target.value)}
              className="tabular-nums text-xs"
            />
            <div className="flex flex-wrap gap-1.5">
              {SPEED_PRESETS.map(p => (
                <button
                  key={`dl-${p.kb}`}
                  type="button"
                  onClick={() => setDlKB(String(p.kb))}
                  className={`rounded-full border px-2.5 py-0.5 text-[11px] transition-colors cursor-pointer ${
                    Number(dlKB) === p.kb
                      ? "border-primary bg-primary/12 text-primary font-medium"
                      : "border-border bg-card text-muted-foreground hover:text-foreground"
                  }`}
                >
                  {p.label}
                </button>
              ))}
            </div>
          </div>

          <div className="space-y-2">
            <Label className="text-xs">全局上传限速 (KB/s，0 表示不限)</Label>
            <Input
              type="number"
              min={0}
              value={upKB}
              onChange={e => setUpKB(e.target.value)}
              className="tabular-nums text-xs"
            />
            <div className="flex flex-wrap gap-1.5">
              {SPEED_PRESETS.map(p => (
                <button
                  key={`up-${p.kb}`}
                  type="button"
                  onClick={() => setUpKB(String(p.kb))}
                  className={`rounded-full border px-2.5 py-0.5 text-[11px] transition-colors cursor-pointer ${
                    Number(upKB) === p.kb
                      ? "border-primary bg-primary/12 text-primary font-medium"
                      : "border-border bg-card text-muted-foreground hover:text-foreground"
                  }`}
                >
                  {p.label}
                </button>
              ))}
            </div>
          </div>

          <div className={`grid gap-3 ${isQB ? "sm:grid-cols-3" : "sm:grid-cols-2"}`}>
            <div className="space-y-1">
              <Label className="text-xs">最大活跃下载</Label>
              <Input
                type="number"
                value={maxDL}
                onChange={e => setMaxDL(e.target.value)}
                placeholder="-1 / 0"
                className="text-xs tabular-nums"
              />
            </div>
            <div className="space-y-1">
              <Label className="text-xs">最大活跃上传</Label>
              <Input
                type="number"
                value={maxUL}
                onChange={e => setMaxUL(e.target.value)}
                placeholder="-1 / 0"
                className="text-xs tabular-nums"
              />
            </div>
            {isQB && (
              <div className="space-y-1">
                <Label className="text-xs">最大活跃总数</Label>
                <Input
                  type="number"
                  value={maxTotal}
                  onChange={e => setMaxTotal(e.target.value)}
                  placeholder="-1"
                  className="text-xs tabular-nums"
                />
              </div>
            )}
          </div>
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={saving}>
            取消
          </Button>
          <Button onClick={() => void handleSave()} disabled={saving}>
            {saving && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
            保存设置
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
