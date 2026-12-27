import { Loader2, Pencil, Plus, Radio, Save, Trash2, X } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import type { DownloaderTracker } from "@/pages/subscriptions/types"

function trackerStatusBadge(status?: string) {
  switch (status) {
    case "working":
      return <Badge variant="success" className="text-[10px]">正常</Badge>
    case "updating":
      return <Badge variant="blue" className="text-[10px]">汇报中</Badge>
    case "error":
      return <Badge variant="destructive" className="text-[10px]">异常</Badge>
    case "disabled":
      return <Badge variant="outline" className="text-[10px]">未启用</Badge>
    default:
      return <Badge variant="default" className="text-[10px]">待连接</Badge>
  }
}

interface TorrentTrackersTabProps {
  trackers: DownloaderTracker[]
  loadingDetail: boolean
  actionBusy: string | null
  addingTrackers: boolean
  newTrackerURLs: string
  editingTrackerURL: string | null
  editTrackerDraft: string
  onToggleAdding: () => void
  onChangeNewTrackerURLs: (v: string) => void
  onAddTrackers: () => void
  onReannounce: () => void
  onStartEdit: (url: string) => void
  onCancelEdit: () => void
  onChangeEditDraft: (v: string) => void
  onSaveEdit: (oldURL: string) => void
  onRemoveTracker: (url: string) => void
}

export default function TorrentTrackersTab({
  trackers,
  loadingDetail,
  actionBusy,
  addingTrackers,
  newTrackerURLs,
  editingTrackerURL,
  editTrackerDraft,
  onToggleAdding,
  onChangeNewTrackerURLs,
  onAddTrackers,
  onReannounce,
  onStartEdit,
  onCancelEdit,
  onChangeEditDraft,
  onSaveEdit,
  onRemoveTracker,
}: TorrentTrackersTabProps) {
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="text-xs text-muted-foreground">
          共 {trackers.length} 条 Tracker 记录
        </div>
        <div className="flex items-center gap-1.5">
          <Button
            size="xs"
            variant={addingTrackers ? "secondary" : "outline"}
            onClick={onToggleAdding}
          >
            <Plus className="mr-1 h-3 w-3" />
            添加 Tracker
          </Button>
          <Button
            size="xs"
            variant="outline"
            disabled={actionBusy !== null}
            onClick={onReannounce}
          >
            {actionBusy === "reannounce" ? <Loader2 className="mr-1 h-3 w-3 animate-spin" /> : <Radio className="mr-1 h-3 w-3" />}
            强制重新汇报
          </Button>
        </div>
      </div>

      {addingTrackers && (
        <div className="space-y-2 rounded-xl border border-primary/30 bg-card p-3">
          <Label className="text-[11px] font-semibold">新增 Tracker 地址（每行一条）</Label>
          <textarea
            rows={3}
            value={newTrackerURLs}
            onChange={e => onChangeNewTrackerURLs(e.target.value)}
            placeholder="https://tracker.example.org/announce?passkey=..."
            className="w-full rounded-xl border border-input bg-background px-3 py-2 font-mono text-xs outline-none focus:border-primary"
          />
          <div className="flex justify-end gap-1.5">
            <Button size="xs" variant="ghost" onClick={onToggleAdding}>
              取消
            </Button>
            <Button
              size="xs"
              disabled={actionBusy !== null || !newTrackerURLs.trim()}
              onClick={onAddTrackers}
            >
              {actionBusy === "trk:add" && <Loader2 className="mr-1 h-3 w-3 animate-spin" />}
              确认添加
            </Button>
          </div>
        </div>
      )}

      {loadingDetail && trackers.length === 0 ? (
        <div className="flex items-center justify-center py-12 text-xs text-muted-foreground">
          <Loader2 className="mr-2 h-4 w-4 animate-spin" />
          正在加载 Tracker 状态...
        </div>
      ) : trackers.length === 0 ? (
        <div className="rounded-xl border border-border bg-card p-8 text-center text-xs text-muted-foreground">
          暂无 Tracker 信息
        </div>
      ) : (
        <div className="space-y-2">
          {trackers.map((tr, i) => {
            const isPseudo = tr.url.startsWith("**[")
            const isEditing = editingTrackerURL === tr.url
            return (
              <div key={`${tr.url}-${i}`} className="space-y-1.5 rounded-xl border border-border bg-card p-3 text-xs">
                {isEditing ? (
                  <div className="space-y-2">
                    <Input
                      value={editTrackerDraft}
                      onChange={e => onChangeEditDraft(e.target.value)}
                      className="h-8 font-mono text-xs"
                    />
                    <div className="flex justify-end gap-1.5">
                      <Button size="xs" variant="ghost" onClick={onCancelEdit}>
                        <X className="mr-1 h-3 w-3" />
                        取消
                      </Button>
                      <Button size="xs" disabled={actionBusy !== null} onClick={() => onSaveEdit(tr.url)}>
                        {actionBusy === "trk:edit" ? <Loader2 className="mr-1 h-3 w-3 animate-spin" /> : <Save className="mr-1 h-3 w-3" />}
                        保存
                      </Button>
                    </div>
                  </div>
                ) : (
                  <div className="flex items-start justify-between gap-2">
                    <span className="break-all font-mono text-[11.5px] font-medium text-foreground">
                      {tr.url}
                    </span>
                    <div className="flex shrink-0 items-center gap-1">
                      {trackerStatusBadge(tr.status)}
                      {!isPseudo && (
                        <>
                          <Button
                            size="icon-sm"
                            className="h-6.5 w-6.5"
                            variant="ghost"
                            title="编辑 Tracker URL"
                            disabled={actionBusy !== null}
                            onClick={() => onStartEdit(tr.url)}
                          >
                            <Pencil className="h-3 w-3" />
                          </Button>
                          <Button
                            size="icon-sm"
                            variant="ghost"
                            className="h-6.5 w-6.5 text-muted-foreground hover:text-destructive"
                            title="删除 Tracker"
                            disabled={actionBusy !== null}
                            onClick={() => onRemoveTracker(tr.url)}
                          >
                            <Trash2 className="h-3 w-3" />
                          </Button>
                        </>
                      )}
                    </div>
                  </div>
                )}
                <div className="flex flex-wrap items-center gap-3 text-[11px] text-muted-foreground tabular-nums">
                  <span>做种 {tr.num_seeds ?? 0}</span>
                  <span>下载 {tr.num_leeches ?? 0}</span>
                  <span>节点 {tr.num_peers ?? 0}</span>
                </div>
                {tr.message && (
                  <div className={`rounded-lg px-2 py-1 text-[11px] ${tr.status === "error" ? "bg-destructive/10 text-destructive" : "bg-secondary/70 text-muted-foreground"}`}>
                    {tr.message}
                  </div>
                )}
              </div>
            )
          })}
        </div>
      )}
    </div>
  )
}
