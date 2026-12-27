/**
 * 任务名就地编辑控件（点铅笔进入编辑，确定后回调保存）。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，editing / tempValue 两个局部 state 一并下沉，
 * 落值逻辑 `onSave(tempValue || value)` 保持原样。
 */
import { useState } from "react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Pencil } from "lucide-react"

export default function EditableName({ value, onSave }: { value: string; onSave: (name: string) => void }) {
  const [editing, setEditing] = useState(false)
  const [tempValue, setTempValue] = useState(value)

  if (!editing) {
    return (
      <div className="flex items-center gap-1">
        <span className="text-sm text-foreground">{value || "未命名"}</span>
        <Button
          type="button"
          variant="ghost"
          size="icon-sm"
          onClick={() => { setTempValue(value); setEditing(true) }}
          className="h-6 w-6 text-muted-foreground hover:text-foreground"
        >
          <Pencil className="h-3 w-3" />
        </Button>
      </div>
    )
  }

  return (
    <div className="flex items-center gap-1">
      <Input
        value={tempValue}
        onChange={e => setTempValue(e.target.value)}
        className="h-8 text-xs w-32 focus-visible:ring-0 focus-visible:ring-offset-0"
        autoFocus
      />
      <Button size="xs" onClick={() => { onSave(tempValue || value); setEditing(false) }}>
        确定
      </Button>
    </div>
  )
}
