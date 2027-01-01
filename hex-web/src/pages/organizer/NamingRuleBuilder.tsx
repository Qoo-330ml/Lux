/**
 * 命名规则构建器（电影 / 剧集共用的字段增删与实时预览）。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，标记、类名、按钮尺寸与禁用逻辑保持原样。
 */
import { Button } from "@/components/ui/button"
import { Label } from "@/components/ui/label"
import { ChevronLeft, ChevronRight, X } from "lucide-react"
import { namingFields, namingPreview } from "./naming"

export default function NamingRuleBuilder({
  title,
  kind,
  value,
  onChange,
  separator = " - ",
  tvIncludeYear = false,
}: {
  title: string
  kind: "movie" | "tv"
  value: string[]
  onChange: (fields: string[]) => void
  separator?: string
  tvIncludeYear?: boolean
}) {
  const selected = value ?? []
  const addField = (key: string) => {
    if (selected.includes(key)) return
    onChange([...selected, key])
  }
  const removeField = (key: string) => {
    onChange(selected.filter(item => item !== key))
  }
  const moveField = (idx: number, delta: -1 | 1) => {
    const target = idx + delta
    if (target < 0 || target >= selected.length) return
    const next = [...selected]
    const [item] = next.splice(idx, 1)
    next.splice(target, 0, item)
    onChange(next)
  }

  const baseLabel =
    kind === "movie"
      ? "标题 (年份)"
      : tvIncludeYear
        ? `标题 (年份)${separator}S01E01`
        : `标题${separator}S01E01`

  const previewText = (() => {
    if (separator === " - " && !tvIncludeYear) {
      return namingPreview(kind, selected)
    }
    const samples = selected
      .map(field => namingFields.find(item => item.key === field)?.sample)
      .filter(Boolean)
    return `${[baseLabel, ...samples].join(separator)}.ext`
  })()

  return (
    <div className="min-w-0 space-y-2">
      <div className="flex flex-col gap-1 sm:flex-row sm:items-end sm:justify-between">
        <Label className="shrink-0">{title}</Label>
        <code className="max-w-full break-all rounded bg-muted px-2 py-1 text-xs text-muted-foreground">{previewText}</code>
      </div>
      <div className="min-h-10 rounded-md border bg-background/40 px-2 py-2">
        <div className="flex flex-wrap items-center gap-1.5">
          <span className="text-xs text-muted-foreground">{baseLabel}</span>
          {selected.map((field, idx) => {
            const meta = namingFields.find(item => item.key === field)
            if (!meta) return null
            return (
              <div
                key={field}
                className="inline-flex h-7 items-center overflow-hidden rounded-md border border-primary/25 bg-primary/10 text-xs font-medium text-primary"
              >
                {selected.length > 1 && idx > 0 && (
                  <button
                    type="button"
                    aria-label={`前移 ${meta.label}`}
                    onClick={() => moveField(idx, -1)}
                    className="flex h-full items-center px-1 hover:bg-primary/15"
                  >
                    <ChevronLeft className="h-3 w-3" />
                  </button>
                )}
                <span className="px-1.5">{meta.label}</span>
                {selected.length > 1 && idx < selected.length - 1 && (
                  <button
                    type="button"
                    aria-label={`后移 ${meta.label}`}
                    onClick={() => moveField(idx, 1)}
                    className="flex h-full items-center px-1 hover:bg-primary/15"
                  >
                    <ChevronRight className="h-3 w-3" />
                  </button>
                )}
                <button
                  type="button"
                  aria-label={`移除 ${meta.label}`}
                  onClick={() => removeField(field)}
                  className="flex h-full items-center border-l border-primary/20 px-1.5 hover:bg-primary/15"
                >
                  <X className="h-3 w-3" />
                </button>
              </div>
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
