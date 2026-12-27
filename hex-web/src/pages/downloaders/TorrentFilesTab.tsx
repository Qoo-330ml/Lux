import { CheckSquare, FileVideo, Loader2, Save, Search, Square } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import type { DownloaderFile } from "@/pages/subscriptions/types"
import { formatBytes } from "./utils"

interface TorrentFilesTabProps {
  files: DownloaderFile[]
  filteredFiles: DownloaderFile[]
  fileQuery: string
  fileFilter: "all" | "video" | "selected"
  selectedSet: Set<number>
  selectedBytes: number
  filesDirty: boolean
  loadingDetail: boolean
  actionBusy: string | null
  onChangeFileQuery: (v: string) => void
  onChangeFileFilter: (v: "all" | "video" | "selected") => void
  onBatchSelect: (mode: "all" | "none" | "video") => void
  onToggleFile: (index: number) => void
  onSaveSelection: () => void
}

export default function TorrentFilesTab({
  files,
  filteredFiles,
  fileQuery,
  fileFilter,
  selectedSet,
  selectedBytes,
  filesDirty,
  loadingDetail,
  actionBusy,
  onChangeFileQuery,
  onChangeFileFilter,
  onBatchSelect,
  onToggleFile,
  onSaveSelection,
}: TorrentFilesTabProps) {
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="relative min-w-[180px] flex-1">
          <Search className="pointer-events-none absolute top-1/2 left-2.5 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground" />
          <Input
            value={fileQuery}
            onChange={e => onChangeFileQuery(e.target.value)}
            placeholder="过滤文件名..."
            className="h-8 pl-8 text-xs"
          />
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="xs" variant={fileFilter === "all" ? "secondary" : "ghost"} onClick={() => onChangeFileFilter("all")}>
            全部
          </Button>
          <Button size="xs" variant={fileFilter === "video" ? "secondary" : "ghost"} onClick={() => onChangeFileFilter("video")}>
            <FileVideo className="mr-1 h-3 w-3" />
            视频
          </Button>
          <Button size="xs" variant={fileFilter === "selected" ? "secondary" : "ghost"} onClick={() => onChangeFileFilter("selected")}>
            已选 ({selectedSet.size})
          </Button>
        </div>
      </div>

      <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border bg-card/70 px-3 py-2 text-xs">
        <div className="flex flex-wrap items-center gap-1.5">
          <Button size="xs" variant="outline" onClick={() => onBatchSelect("all")}>全选</Button>
          <Button size="xs" variant="outline" onClick={() => onBatchSelect("video")}>仅选视频</Button>
          <Button size="xs" variant="outline" onClick={() => onBatchSelect("none")}>全不选</Button>
          <span className="ml-1 text-[11px] text-muted-foreground tabular-nums">
            已选 {selectedSet.size}/{files.length} · {formatBytes(selectedBytes)}
          </span>
        </div>
        <Button size="xs" disabled={!filesDirty || actionBusy !== null} onClick={onSaveSelection}>
          {actionBusy === "files" ? <Loader2 className="mr-1 h-3 w-3 animate-spin" /> : <Save className="mr-1 h-3 w-3" />}
          保存勾选
        </Button>
      </div>

      {loadingDetail && files.length === 0 ? (
        <div className="flex items-center justify-center py-12 text-xs text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          正在加载文件列表...
        </div>
      ) : filteredFiles.length === 0 ? (
        <div className="rounded-xl border border-border bg-card p-8 text-center text-xs text-muted-foreground">
          {files.length === 0 ? "磁力元数据尚未就绪或无文件信息" : "没有匹配当前筛选条件的文件"}
        </div>
      ) : (
        <div className="hg-inset-group max-h-[54vh] divide-y divide-border overflow-y-auto">
          {filteredFiles.map(f => {
            const checked = selectedSet.has(f.index)
            const filePct = Math.min(100, Math.max(0, (f.progress || 0) * 100))
            return (
              <button
                key={f.index}
                type="button"
                onClick={() => onToggleFile(f.index)}
                className="flex w-full cursor-pointer items-start gap-2.5 px-3 py-2.5 text-left transition-colors hover:bg-[var(--color-surface-hover)]"
              >
                <span className="mt-0.5 shrink-0 text-primary">
                  {checked ? <CheckSquare className="h-4 w-4" /> : <Square className="h-4 w-4 text-muted-foreground/60" />}
                </span>
                <div className="min-w-0 flex-1 space-y-1">
                  <div className="flex items-center justify-between gap-2">
                    <span className={`break-all text-xs ${checked ? "font-medium text-foreground" : "text-muted-foreground line-through/60"}`}>
                      {f.name}
                    </span>
                    <span className="shrink-0 font-mono text-[11px] text-muted-foreground tabular-nums">
                      {formatBytes(f.size)} · {filePct.toFixed(0)}%
                    </span>
                  </div>
                  <div className="h-1 w-full overflow-hidden rounded-full bg-secondary">
                    <div
                      className={`h-full rounded-full ${checked ? "bg-primary" : "bg-muted-foreground/30"}`}
                      style={{ width: `${filePct}%` }}
                    />
                  </div>
                </div>
              </button>
            )
          })}
        </div>
      )}
    </div>
  )
}
