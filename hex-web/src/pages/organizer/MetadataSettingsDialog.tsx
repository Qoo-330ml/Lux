/**
 * 「元数据刮削设置」弹窗（NFO/海报/背景图/Logo 等开关与 Fanart.tv API Key）。
 *
 * 拆分自 `Organizer.tsx`：弹窗开关仍由页面持有（metadataSettingsTask），这里只做渲染；
 * 勾选与 API Key 输入直接通过 onUpdateTaskMetadata 写回页面 config（自动保存行为不变）。
 * 选项清单从原 IIFE 内提为模块常量 metadataOptions，取值、顺序与标签保持原样。
 */
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { isEmbeddedInLux } from "@/lib/utils"
import { defaultTask } from "./constants"
import type { LocalMetadataConfig, OrganizerTask } from "./types"

const metadataOptions: Array<{ key: keyof LocalMetadataConfig; label: string; fanart?: boolean }> = [
  { key: "nfo", label: "NFO 信息（含演员与中文别名）" },
  { key: "poster", label: "海报 poster.jpg" },
  { key: "backdrop", label: "背景图 fanart.jpg" },
  { key: "logo", label: "透明 Logo logo.png" },
  { key: "banner", label: "横幅图 banner.jpg", fanart: true },
  { key: "thumb", label: "缩略图 thumb.jpg", fanart: true },
  { key: "disc", label: "光盘图 disc.png", fanart: true },
]

type MetadataSettingsDialogProps = {
  /** 正在编辑元数据设置的任务下标（原 metadataSettingsTask），null 表示关闭 */
  taskIndex: number | null
  /** 原页面里的 const tasks */
  tasks: OrganizerTask[]
  /** 原 updateTaskMetadata */
  onUpdateTaskMetadata: <K extends keyof LocalMetadataConfig>(index: number, field: K, value: LocalMetadataConfig[K]) => void
  /** 原 setMetadataSettingsTask(null) */
  onClose: () => void
}

export default function MetadataSettingsDialog({ taskIndex, tasks, onUpdateTaskMetadata, onClose }: MetadataSettingsDialogProps) {
  const embedded = isEmbeddedInLux()
  return (
<Dialog open={taskIndex !== null} onOpenChange={open => !open && onClose()}>
  <DialogContent>
    <DialogHeader>
      <DialogTitle>元数据刮削设置</DialogTitle>
      <DialogDescription>
        NFO、海报、背景图和 Logo 来自 TMDB；横幅、缩略图和光盘图需要 Fanart.tv API Key。
      </DialogDescription>
    </DialogHeader>
    {embedded && (
      <div className="rounded-lg border border-primary/25 bg-primary/8 px-3 py-2.5 text-xs text-muted-foreground">
        当前运行于 Lux 内嵌模式：Lux 媒体库已内置统一的 TMDB 刮削与图片缓存策略，通常无需在此重复生成本地 NFO 与海报；仅在需要额外导出本地伴随文件时再勾选。
      </div>
    )}
    {taskIndex !== null && tasks[taskIndex] && (() => {
      const metadata = { ...defaultTask.metadata, ...tasks[taskIndex].metadata }
      return (
        <div className="space-y-4">
          <div className="grid gap-3 sm:grid-cols-2">
            {metadataOptions.map(option => (
              <label key={option.key} className="flex cursor-pointer items-center gap-2 rounded-md border p-3 text-sm">
                <input
                  type="checkbox"
                  checked={Boolean(metadata[option.key])}
                  onChange={event => onUpdateTaskMetadata(taskIndex, option.key, event.target.checked)}
                  className="h-4 w-4 accent-primary"
                />
                <span>{option.label}{option.fanart ? " *" : ""}</span>
              </label>
            ))}
          </div>
          <div className="space-y-2">
            <Label>Fanart.tv API Key</Label>
            <Input
              type="password"
              value={metadata.fanart_api_key}
              onChange={event => onUpdateTaskMetadata(taskIndex, "fanart_api_key", event.target.value)}
              placeholder="仅横幅、缩略图和光盘图需要"
            />
          </div>
        </div>
      )
    })()}
    <DialogFooter>
      <Button type="button" onClick={() => onClose()}>完成</Button>
    </DialogFooter>
  </DialogContent>
</Dialog>
  )
}
