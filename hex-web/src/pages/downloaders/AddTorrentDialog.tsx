import { useRef, useState } from "react"
import { FileUp, Link2, Loader2, Plus, Upload, X } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { fileToBase64, formatBytes, parseTagInput } from "./utils"

type Props = {
  open: boolean
  onOpenChange: (open: boolean) => void
  downloaderId: string
  downloaderName: string
  downloaderType: string
  defaultSavePath?: string
  existingCategories: string[]
  onSubmitted: () => void
}

export default function AddTorrentDialog({
  open,
  onOpenChange,
  downloaderId,
  downloaderName,
  downloaderType,
  defaultSavePath,
  existingCategories,
  onSubmitted,
}: Props) {
  const { toast } = useToast()
  const isQB = downloaderType === "qbittorrent"
  const fileInputRef = useRef<HTMLInputElement>(null)

  const [mode, setMode] = useState<"magnet" | "torrent">("magnet")
  const [magnetsText, setMagnetsText] = useState("")
  const [files, setFiles] = useState<File[]>([])
  const [savePath, setSavePath] = useState(defaultSavePath || "")
  const [category, setCategory] = useState("")
  const [tagsText, setTagsText] = useState("")
  const [paused, setPaused] = useState(false)
  const [contentLayout, setContentLayout] = useState<"default" | "original" | "no_subfolder">("default")
  const [dlLimitKB, setDlLimitKB] = useState("")
  const [upLimitKB, setUpLimitKB] = useState("")
  const [submitting, setSubmitting] = useState(false)
  const [dragOver, setDragOver] = useState(false)

  const reset = () => {
    setMagnetsText("")
    setFiles([])
    setSavePath(defaultSavePath || "")
    setCategory("")
    setTagsText("")
    setPaused(false)
    setContentLayout("default")
    setDlLimitKB("")
    setUpLimitKB("")
  }

  const handleOpenChange = (next: boolean) => {
    if (next) {
      setSavePath(prev => prev || defaultSavePath || "")
    }
    onOpenChange(next)
  }

  const appendFiles = (list: FileList | File[]) => {
    const incoming = Array.from(list).filter(f => f.name.toLowerCase().endsWith(".torrent"))
    if (incoming.length === 0) {
      toast({ variant: "error", text: "请选择有效的 .torrent 种子文件" })
      return
    }
    setFiles(prev => {
      const map = new Map(prev.map(f => [`${f.name}-${f.size}`, f]))
      for (const f of incoming) {
        map.set(`${f.name}-${f.size}`, f)
      }
      return Array.from(map.values())
    })
  }

  const handleSubmit = async () => {
    const tags = parseTagInput(tagsText)
    const dlLimit = Number(dlLimitKB) > 0 ? Math.round(Number(dlLimitKB) * 1024) : 0
    const upLimit = Number(upLimitKB) > 0 ? Math.round(Number(upLimitKB) * 1024) : 0
    const layout = contentLayout === "default" ? "" : contentLayout

    if (mode === "magnet") {
      const lines = magnetsText
        .split(/\r?\n/)
        .map(s => s.trim())
        .filter(Boolean)
      if (lines.length === 0) {
        toast({ variant: "error", text: "请输入至少一条磁力链接或种子 URL" })
        return
      }
      setSubmitting(true)
      try {
        const res = await apiFetch(`/api/downloaders/${encodeURIComponent(downloaderId)}/submit`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            kind: "magnet",
            magnets: lines,
            save_path: savePath.trim(),
            category: isQB ? category.trim() : "",
            tags,
            paused,
            content_layout: isQB ? layout : "",
            download_limit: dlLimit,
            upload_limit: upLimit,
          }),
        })
        const data = await res.json()
        if (!res.ok) throw new Error(data.error || "添加任务失败")
        const errCount = Array.isArray(data.errors) ? data.errors.length : 0
        toast({
          variant: errCount > 0 ? "info" : "success",
          text:
            errCount > 0
              ? `已提交 ${data.submitted || 0} 条，失败 ${errCount} 条`
              : `已添加 ${data.submitted || lines.length} 个下载任务`,
        })
        reset()
        onOpenChange(false)
        onSubmitted()
      } catch (err: unknown) {
        toast({ variant: "error", text: getErrorMessage(err) })
      } finally {
        setSubmitting(false)
      }
      return
    }

    if (files.length === 0) {
      toast({ variant: "error", text: "请先选择或拖入 .torrent 文件" })
      return
    }
    setSubmitting(true)
    try {
      let okCount = 0
      const errs: string[] = []
      for (const file of files) {
        try {
          const b64 = await fileToBase64(file)
          const res = await apiFetch(`/api/downloaders/${encodeURIComponent(downloaderId)}/submit`, {
            method: "POST",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({
              kind: "torrent",
              payload_b64: b64,
              save_path: savePath.trim(),
              category: isQB ? category.trim() : "",
              tags,
              paused,
              content_layout: isQB ? layout : "",
              download_limit: dlLimit,
              upload_limit: upLimit,
            }),
          })
          const data = await res.json()
          if (!res.ok) throw new Error(data.error || "提交失败")
          okCount++
        } catch (err: unknown) {
          errs.push(`${file.name}: ${getErrorMessage(err)}`)
        }
      }
      if (okCount === 0 && errs.length > 0) {
        throw new Error(errs[0])
      }
      toast({
        variant: errs.length > 0 ? "info" : "success",
        text: errs.length > 0 ? `成功添加 ${okCount} 个，失败 ${errs.length} 个` : `成功添加 ${okCount} 个种子任务`,
      })
      reset()
      onOpenChange(false)
      onSubmitted()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setSubmitting(false)
    }
  }

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent className="max-w-lg max-h-[88vh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle className="flex items-center gap-2">
            <Plus className="h-4 w-4 text-primary" />
            添加下载任务
          </DialogTitle>
          <DialogDescription>投递至「{downloaderName}」，支持批量磁力链接或 .torrent 文件</DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-1">
          <SegmentedControl
            value={mode}
            onChange={setMode}
            options={[
              {
                value: "magnet",
                label: (
                  <span className="inline-flex items-center gap-1.5">
                    <Link2 className="h-3.5 w-3.5" />
                    磁力 / 链接
                  </span>
                ),
              },
              {
                value: "torrent",
                label: (
                  <span className="inline-flex items-center gap-1.5">
                    <FileUp className="h-3.5 w-3.5 shrink-0" />
                    <span>种子文件<span className="hidden sm:inline"> (.torrent)</span></span>
                  </span>
                ),
              },
            ]}
            className="w-full grid grid-cols-2"
          />

          {mode === "magnet" ? (
            <div className="space-y-1.5">
              <Label className="text-xs">磁力链接 / 种子 URL（每行一条）</Label>
              <Textarea
                rows={4}
                value={magnetsText}
                onChange={e => setMagnetsText(e.target.value)}
                placeholder={"magnet:?xt=urn:btih:...\n支持同时粘贴多行链接"}
                className="font-mono text-xs"
              />
            </div>
          ) : (
            <div className="space-y-2">
              <input
                ref={fileInputRef}
                type="file"
                accept=".torrent,application/x-bittorrent"
                multiple
                className="hidden"
                onChange={e => {
                  if (e.target.files) appendFiles(e.target.files)
                  e.target.value = ""
                }}
              />
              <div
                onClick={() => fileInputRef.current?.click()}
                onDragOver={e => {
                  e.preventDefault()
                  setDragOver(true)
                }}
                onDragLeave={() => setDragOver(false)}
                onDrop={e => {
                  e.preventDefault()
                  setDragOver(false)
                  if (e.dataTransfer.files) appendFiles(e.dataTransfer.files)
                }}
                className={`flex cursor-pointer flex-col items-center justify-center rounded-xl border border-dashed px-4 py-6 text-center transition-colors ${
                  dragOver
                    ? "border-primary bg-primary/8"
                    : "border-border bg-secondary/40 hover:border-primary/50 hover:bg-secondary/70"
                }`}
              >
                <Upload className="h-5 w-5 text-primary" />
                <p className="mt-2 text-xs font-medium text-foreground">点击选择或拖拽 .torrent 文件到这里</p>
                <p className="mt-0.5 text-[11px] text-muted-foreground">支持同时选择多个种子文件批量提交</p>
              </div>
              {files.length > 0 && (
                <div className="space-y-1.5">
                  {files.map(f => (
                    <div
                      key={`${f.name}-${f.size}`}
                      className="flex items-center justify-between gap-2 rounded-lg border border-border bg-card px-2.5 py-1.5 text-xs"
                    >
                      <span className="truncate font-medium">{f.name}</span>
                      <div className="flex shrink-0 items-center gap-2">
                        <span className="text-[11px] text-muted-foreground tabular-nums">{formatBytes(f.size)}</span>
                        <button
                          type="button"
                          onClick={() => setFiles(prev => prev.filter(x => x !== f))}
                          className="text-muted-foreground hover:text-destructive cursor-pointer"
                          aria-label="移除文件"
                        >
                          <X className="h-3.5 w-3.5" />
                        </button>
                      </div>
                    </div>
                  ))}
                </div>
              )}
            </div>
          )}

          <div className="space-y-1.5">
            <Label className="text-xs">保存路径（下载器视角，留空使用默认目录）</Label>
            <Input
              value={savePath}
              onChange={e => setSavePath(e.target.value)}
              placeholder={defaultSavePath || "/downloads"}
              className="font-mono text-xs"
            />
          </div>

          <div className={`grid gap-3 ${isQB ? "sm:grid-cols-2" : "grid-cols-1"}`}>
            {isQB && (
              <div className="space-y-1.5">
                <Label className="text-xs">分类（Category）</Label>
                <Input
                  list="hexgate-dl-categories"
                  value={category}
                  onChange={e => setCategory(e.target.value)}
                  placeholder="例如 hexgate / tv / movie"
                  className="text-xs"
                />
                {existingCategories.length > 0 && (
                  <datalist id="hexgate-dl-categories">
                    {existingCategories.map(cat => (
                      <option key={cat} value={cat} />
                    ))}
                  </datalist>
                )}
              </div>
            )}
            <div className="space-y-1.5">
              <Label className="text-xs">标签（逗号分隔）</Label>
              <Input
                value={tagsText}
                onChange={e => setTagsText(e.target.value)}
                placeholder="例如 hexgate, 4k"
                className="text-xs"
              />
            </div>
          </div>

          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label className="text-xs">单任务下载限速 (KB/s，0 不限)</Label>
              <Input
                type="number"
                min={0}
                value={dlLimitKB}
                onChange={e => setDlLimitKB(e.target.value)}
                placeholder="0（不限制）"
                className="text-xs tabular-nums"
              />
            </div>
            <div className="space-y-1.5">
              <Label className="text-xs">单任务上传限速 (KB/s，0 不限)</Label>
              <Input
                type="number"
                min={0}
                value={upLimitKB}
                onChange={e => setUpLimitKB(e.target.value)}
                placeholder="0（不限制）"
                className="text-xs tabular-nums"
              />
            </div>
          </div>

          {isQB && (
            <div className="space-y-1.5">
              <Label className="text-xs">内容布局</Label>
              <Select value={contentLayout} onValueChange={v => setContentLayout(v as typeof contentLayout)}>
                <SelectTrigger className="h-9 text-xs">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="default">跟随下载器默认设置</SelectItem>
                  <SelectItem value="original">原始目录结构 (Original)</SelectItem>
                  <SelectItem value="no_subfolder">不创建子文件夹 (NoSubfolder)</SelectItem>
                </SelectContent>
              </Select>
            </div>
          )}

          <div className="flex items-center justify-between gap-3 rounded-xl border border-border bg-card/70 px-3.5 py-2.5">
            <div className="min-w-0 flex-1">
              <div className="text-xs font-medium text-foreground">添加后先保持暂停</div>
              <div className="text-[11px] text-muted-foreground">便于先勾选需要的文件后再开始下载</div>
            </div>
            <Switch checked={paused} onCheckedChange={setPaused} />
          </div>
        </div>

        <DialogFooter>
          <Button variant="outline" onClick={() => onOpenChange(false)} disabled={submitting}>
            取消
          </Button>
          <Button onClick={() => void handleSubmit()} disabled={submitting}>
            {submitting && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
            提交任务
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
