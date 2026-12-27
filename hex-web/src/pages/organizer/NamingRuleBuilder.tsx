/**
 * 命名规则构建器（电影 / 剧集共用的字段增删与实时预览）。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，标记、类名、按钮尺寸与禁用逻辑保持原样。
 */
import { Button } from "@/components/ui/button"
import { Label } from "@/components/ui/label"
import { X } from "lucide-react"
import { namingFields, namingPreview } from "./naming"

export default function NamingRuleBuilder({
  title,
  kind,
  value,
  onChange,
}: {
  title: string
  kind: "movie" | "tv"
  value: string[]
  onChange: (fields: string[]) => void
}) {
  const selected = value ?? []
  const addField = (key: string) => {
    if (selected.includes(key)) return
    onChange([...selected, key])
  }
  const removeField = (key: string) => {
    onChange(selected.filter(item => item !== key))
  }

  return (
    <div className="min-w-0 space-y-2">
      <div className="flex flex-col gap-1 sm:flex-row sm:items-end sm:justify-between">
        <Label className="shrink-0">{title}</Label>
        <code className="max-w-full break-all rounded bg-muted px-2 py-1 text-xs text-muted-foreground">{namingPreview(kind, selected)}</code>
      </div>
      <div className="min-h-10 rounded-md border bg-background/40 px-2 py-2">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-xs text-muted-foreground">{kind === "movie" ? "标题 (年份)" : "标题 - S01E01"}</span>
          {selected.map(field => {
            const meta = namingFields.find(item => item.key === field)
            if (!meta) return null
            return (
              <Button
                key={field}
                type="button"
                variant="outline"
                size="xs"
                onClick={() => removeField(field)}
                className="h-7 gap-1 border-primary/25 bg-primary/10 text-primary hover:bg-primary/15"
              >
                {meta.label}
                <X className="h-3 w-3" />
              </Button>
            )
          })}
          <span className="text-xs text-muted-foreground">.ext</span>
        </div>
      </div>
      <div className="flex flex-wrap gap-2">
        {namingFields.map(field => (
          <Button
            key={field.key}
            type="button"
            variant="outline"
            size="xs"
            onClick={() => addField(field.key)}
            disabled={selected.includes(field.key)}
            className="h-7 bg-card text-foreground hover:border-primary hover:bg-card/70 hover:text-primary disabled:cursor-default disabled:border-border disabled:bg-muted disabled:text-muted-foreground"
          >
            {field.label}
          </Button>
        ))}
      </div>
    </div>
  )
}
