import { useEffect, useState } from "react"
import { Loader2, Play } from "lucide-react"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Switch } from "@/components/ui/switch"
import type { PluginActionSpec } from "@/lib/config"

interface PluginActionModalProps {
  open: boolean
  pluginId: string
  instanceName: string
  action: PluginActionSpec | null
  running: boolean
  onClose: () => void
  onSubmit: (params: Record<string, unknown>) => void
}

export default function PluginActionModal({
  open,
  pluginId,
  instanceName,
  action,
  running,
  onClose,
  onSubmit,
}: PluginActionModalProps) {
  const [values, setValues] = useState<Record<string, unknown>>({})

  useEffect(() => {
    if (!action) {
      setValues({})
      return
    }
    const defaults: Record<string, unknown> = {}
    for (const field of action.input_schema?.fields ?? []) {
      defaults[field.key] = field.default ?? (field.type === "boolean" ? false : "")
    }
    setValues(defaults)
  }, [action])

  if (!action) return null
  const fields = action.input_schema?.fields ?? []

  return (
    <Dialog open={open} onOpenChange={nextOpen => { if (!nextOpen) onClose() }}>
      <DialogContent className="bg-card sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{action.title}</DialogTitle>
          <DialogDescription>
            {action.description || `对 ${instanceName || pluginId} 执行扩展动作`}
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-3 py-2">
          {fields.map(field => {
            const rawVal = values[field.key]
            if (field.type === "boolean") {
              return (
                <label key={field.key} className="flex items-center gap-2 text-sm cursor-pointer">
                  <Switch
                    checked={Boolean(rawVal)}
                    onCheckedChange={v => setValues(prev => ({ ...prev, [field.key]: v }))}
                  />
                  <span>{field.label}</span>
                </label>
              )
            }
            if (field.type === "select" && Array.isArray(field.options)) {
              const validOptions = field.options.filter(opt => opt !== "")
              const strVal = String(rawVal ?? field.default ?? validOptions[0] ?? "")
              return (
                <div key={field.key} className="space-y-1.5">
                  <Label className="text-xs">{field.label}</Label>
                  <Select value={strVal} onValueChange={v => setValues(prev => ({ ...prev, [field.key]: v }))}>
                    <SelectTrigger><SelectValue /></SelectTrigger>
                    <SelectContent>
                      {validOptions.map(opt => (
                        <SelectItem key={opt} value={opt}>{opt}</SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </div>
              )
            }
            const inputType = field.type === "password" ? "password" : field.type === "number" ? "number" : "text"
            return (
              <div key={field.key} className="space-y-1.5">
                <Label className="text-xs">
                  {field.label}
                  {field.required && <span className="text-destructive ml-0.5">*</span>}
                </Label>
                <Input
                  type={inputType}
                  value={String(rawVal ?? "")}
                  placeholder={field.placeholder || ""}
                  onChange={e => setValues(prev => ({
                    ...prev,
                    [field.key]: field.type === "number" ? Number(e.target.value || 0) : e.target.value,
                  }))}
                />
                {field.help && <p className="text-[11px] text-muted-foreground">{field.help}</p>}
              </div>
            )
          })}
        </div>

        <DialogFooter>
          <Button variant="outline" size="sm" onClick={onClose} disabled={running}>
            取消
          </Button>
          <Button size="sm" onClick={() => onSubmit(values)} disabled={running}>
            {running ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Play className="h-3.5 w-3.5" />}
            执行
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  )
}
