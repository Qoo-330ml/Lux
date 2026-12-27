import { useState } from "react"
import { Pencil } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"

export default function EditableName({ value, onSave }: { value: string; onSave: (name: string) => void }) {
  const [editing, setEditing] = useState(false)
  const [tempValue, setTempValue] = useState(value)

  if (!editing) {
    return (
      <div className="flex items-center gap-1">
        <span className="text-sm text-foreground">{value || "未命名"}</span>
        <button
          type="button"
          onClick={() => { setTempValue(value); setEditing(true) }}
          className="text-muted-foreground hover:text-foreground transition-colors"
        >
          <Pencil className="h-3 w-3" />
        </button>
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
