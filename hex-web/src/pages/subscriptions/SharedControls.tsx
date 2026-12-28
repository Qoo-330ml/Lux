import { Zap } from "lucide-react"
import { cn, isEmbeddedInLux } from "@/lib/utils"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  isDefaultSourceOrder,
  sortSubscriptionSources,
  subscriptionSourceTypeMeta,
} from "./constants"
import type { PrepareSeasonSummary, PrepareSourceOption } from "./types"

export function SubscriptionStatusBadge({ status }: { status: string }) {
  switch (status) {
    case "active":
      return <Badge className="bg-emerald-500/15 text-emerald-600 dark:text-emerald-400 border-emerald-500/30">追更中</Badge>
    case "paused":
      return <Badge variant="default">已暂停</Badge>
    case "completed":
      return <Badge className="bg-sky-500/15 text-sky-600 dark:text-sky-400 border-sky-500/30">已收齐</Badge>
    default:
      return <Badge variant="outline">{status}</Badge>
  }
}

export function SeasonChipsPicker({
  seasons,
  selected,
  onChange,
  label = "追踪季数",
}: {
  seasons: PrepareSeasonSummary[]
  selected: number[]
  onChange: (next: number[]) => void
  label?: string
}) {
  if (seasons.length === 0) return null
  const allNums = seasons.map(s => s.season_number).sort((a, b) => a - b)
  const regularNums = allNums.filter(n => n > 0)
  const hasSpecials = allNums.includes(0)
  const latestNum = regularNums.length > 0 ? regularNums[regularNums.length - 1] : allNums[allNums.length - 1]
  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="text-xs font-medium text-foreground">{label}</span>
        <div className="flex items-center gap-1.5">
          {hasSpecials && regularNums.length > 0 && (
            <Button type="button" size="xs" variant="outline" onClick={() => onChange([...regularNums])}>
              仅正片季
            </Button>
          )}
          <Button type="button" size="xs" variant="outline" onClick={() => onChange([...allNums])}>
            全选
          </Button>
          <Button type="button" size="xs" variant="outline" onClick={() => onChange(latestNum !== undefined ? [latestNum] : [])}>
            仅最新季
          </Button>
          <Button type="button" size="xs" variant="ghost" onClick={() => onChange([])}>
            清空
          </Button>
        </div>
      </div>
      <div className="flex flex-wrap gap-2">
        {seasons.map(s => {
          const active = selected.includes(s.season_number)
          const defaultLabel = s.season_number === 0 ? "特别篇" : `第 ${s.season_number} 季`
          return (
            <button
              key={s.season_number}
              type="button"
              onClick={() =>
                onChange(
                  active
                    ? selected.filter(n => n !== s.season_number)
                    : [...selected, s.season_number].sort((a, b) => a - b)
                )
              }
              className={cn(
                "rounded-xl border px-2.5 py-1.5 text-left text-xs transition-colors cursor-pointer",
                active
                  ? "border-primary bg-primary/10 text-foreground"
                  : "border-border bg-background text-muted-foreground hover:border-primary/40"
              )}
            >
              <div className="font-medium">
                S{String(s.season_number).padStart(2, "0")} · {s.name || defaultLabel}
              </div>
              <div className="text-[10px] text-muted-foreground">
                共 {s.episode_count} 集 · {isEmbeddedInLux() ? "库内已有" : "Emby 已有"} {s.emby_owned} 集
              </div>
            </button>
          )
        })}
      </div>
    </div>
  )
}

export function SourceChipsPicker({
  sources,
  selected,
  onChange,
  globalSourceOrder,
  label = "订阅源与优先级",
  emptyHint = "当前未启用任何订阅源，可先创建订阅并在「扩展与协作 · 资源源」中启用",
}: {
  sources: PrepareSourceOption[]
  selected: string[]
  onChange: (next: string[]) => void
  globalSourceOrder?: string[]
  label?: string
  emptyHint?: string
}) {
  const defaultOrdered = sortSubscriptionSources(sources, globalSourceOrder)
  const sourceById = new Map(defaultOrdered.map(s => [s.id, s]))

  // Preserve exact user click order for selected sources (left-to-right = priority 1, 2, 3...)
  const normalizedSelected: string[] = []
  const selectedRank = new Map<string, number>()
  for (const id of selected) {
    if (!sourceById.has(id) || selectedRank.has(id)) continue
    selectedRank.set(id, normalizedSelected.length)
    normalizedSelected.push(id)
  }

  const defaultAllIds = defaultOrdered.map(s => s.id)
  const selectedSources = normalizedSelected.map(id => sourceById.get(id)!).filter(Boolean)
  const unselectedSources = defaultOrdered.filter(s => !selectedRank.has(s.id))
  const selectedCount = selectedSources.length
  const isDefaultAll = isDefaultSourceOrder(defaultOrdered, normalizedSelected, globalSourceOrder)

  // Group counts for quick category toggles when a category has multiple instances (e.g. multiple PT sites)
  const multiGroups = (() => {
    const map = new Map<string, { type: string; label: string; ids: string[] }>()
    for (const src of defaultOrdered) {
      const ptype = (src.plugin_type || "other").trim().toLowerCase()
      const meta = subscriptionSourceTypeMeta(ptype)
      const existing = map.get(ptype)
      if (existing) {
        existing.ids.push(src.id)
      } else {
        map.set(ptype, { type: ptype, label: meta.short, ids: [src.id] })
      }
    }
    return Array.from(map.values()).filter(g => g.ids.length > 1)
  })()

  const toggleOne = (id: string) => {
    if (selectedRank.has(id)) {
      onChange(normalizedSelected.filter(item => item !== id))
    } else {
      onChange([...normalizedSelected, id])
    }
  }

  const toggleGroup = (ids: string[]) => {
    const allInGroupSelected = ids.every(id => selectedRank.has(id))
    if (allInGroupSelected) {
      const drop = new Set(ids)
      onChange(normalizedSelected.filter(id => !drop.has(id)))
    } else {
      const next = [...normalizedSelected]
      for (const id of ids) {
        if (!selectedRank.has(id)) next.push(id)
      }
      onChange(next)
    }
  }

  const renderChip = (src: PrepareSourceOption, rankIdx?: number) => {
    const active = rankIdx !== undefined
    const meta = subscriptionSourceTypeMeta(src.plugin_type)
    const isHexPool = src.id.toLowerCase() === "hexpool" || src.plugin_type.toLowerCase() === "hexpool"
    const showTypeTag = !isHexPool && !src.name.toLowerCase().includes(meta.short.toLowerCase())
    return (
      <button
        key={src.id}
        type="button"
        onClick={() => toggleOne(src.id)}
        title={
          active
            ? `优先级第 ${rankIdx + 1} · ${meta.groupLabel} · ${src.name}（点击取消）`
            : `${meta.groupLabel} · ${src.name}（点击加入第 ${selectedCount + 1} 顺位）`
        }
        className={cn(
          "inline-flex items-center gap-1.5 rounded-xl border px-2.5 py-1 text-[11px] font-medium transition-colors cursor-pointer",
          active
            ? isHexPool
              ? "border-emerald-500/45 bg-emerald-500/12 text-emerald-700 dark:text-emerald-300"
              : "border-primary/45 bg-primary/10 text-foreground"
            : "border-dashed border-border bg-background text-muted-foreground opacity-75 hover:border-primary/40 hover:opacity-100"
        )}
      >
        <span
          className={cn(
            "flex h-4 min-w-4 shrink-0 items-center justify-center rounded-full border px-1 text-[10px] font-semibold tabular-nums leading-none",
            active
              ? isHexPool
                ? "border-emerald-600 bg-emerald-600 text-white dark:border-emerald-500 dark:bg-emerald-500"
                : "border-primary bg-primary text-primary-foreground"
              : "border-muted-foreground/40 bg-transparent text-transparent"
          )}
        >
          {active ? rankIdx + 1 : ""}
        </span>
        {isHexPool && <Zap className="h-3 w-3 shrink-0" />}
        {showTypeTag && (
          <span className={cn("rounded border px-1 py-0 text-[9.5px] leading-4", meta.badgeClass)}>
            {meta.short}
          </span>
        )}
        <span className="max-w-[140px] truncate">{src.name}</span>
      </button>
    )
  }

  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <span className="text-xs font-medium text-foreground">{label}</span>
          {defaultOrdered.length > 0 && (
            <span
              className={cn(
                "rounded-full px-2 py-0.5 text-[10px] font-medium tabular-nums",
                selectedCount === 0
                  ? "bg-amber-500/15 text-amber-700 dark:text-amber-300"
                  : isDefaultAll
                    ? "bg-primary/10 text-primary"
                    : "bg-sky-500/15 text-sky-700 dark:text-sky-300"
              )}
            >
              {selectedCount === 0
                ? "未选择"
                : isDefaultAll
                  ? `默认顺序 ${defaultOrdered.length}/${defaultOrdered.length}`
                  : `自定义顺位 ${selectedCount}/${defaultOrdered.length}`}
            </span>
          )}
        </div>
        {defaultOrdered.length > 0 && (
          <div className="flex flex-wrap items-center gap-1.5">
            {multiGroups.map(group => {
              const count = group.ids.filter(id => selectedRank.has(id)).length
              const active = count === group.ids.length
              return (
                <Button
                  key={group.type}
                  type="button"
                  size="xs"
                  variant={active ? "secondary" : "outline"}
                  onClick={() => toggleGroup(group.ids)}
                  title={active ? `点击取消全部 ${group.label}` : `点击追加全部 ${group.label} 到顺位末尾`}
                >
                  {group.label} {count}/{group.ids.length}
                </Button>
              )
            })}
            <Button
              type="button"
              size="xs"
              variant="outline"
              disabled={isDefaultAll}
              onClick={() => onChange(defaultAllIds)}
              title={
                globalSourceOrder && globalSourceOrder.length > 0
                  ? "恢复为「设置 → 扩展与协作」中的全局资源源顺位"
                  : "按系统推荐顺序全选（免费分享 → HexPool → 扩展源 → 动漫/PT）"
              }
            >
              恢复默认
            </Button>
            <Button
              type="button"
              size="xs"
              variant="ghost"
              disabled={selectedCount === 0}
              onClick={() => onChange([])}
              title="清空后从 1 开始按点击顺序依次排定优先级"
            >
              清空
            </Button>
          </div>
        )}
      </div>

      {defaultOrdered.length === 0 ? (
        <div className="rounded-xl border border-dashed border-border/80 bg-muted/20 px-3 py-2 text-[11px] text-muted-foreground">
          {emptyHint}
        </div>
      ) : (
        <>
          <div className="flex flex-wrap items-center gap-1.5">
            {selectedSources.map((src, idx) => renderChip(src, idx))}
            {selectedSources.length > 0 && unselectedSources.length > 0 && (
              <span
                aria-hidden="true"
                className="mx-0.5 h-5 w-px bg-border/80"
                title="左侧为已选优先级队列，右侧为未选源"
              />
            )}
            {unselectedSources.map(src => renderChip(src))}
          </div>
          {selectedCount === 0 ? (
            <p className="text-[11px] text-amber-600 dark:text-amber-400">
              请依次点击选择订阅源（第 1 个点选的排最左优先级最高）
            </p>
          ) : (
            <p className="text-[10.5px] text-muted-foreground">
              从左到右为抓取优先级（1 最高），点击已选可取消、点击右侧未选会追加到顺位末尾；可点「清空」后从 1 依次重排。
            </p>
          )}
        </>
      )}
    </div>
  )
}

export function ChipToggleGroup<T extends string | number>({
  options,
  selected,
  onToggle,
}: {
  options: Array<{ value: T; label: string }>
  selected: T[]
  onToggle: (value: T) => void
}) {
  return (
    <div className="flex flex-wrap gap-1.5">
      {options.map(opt => {
        const active = selected.includes(opt.value)
        return (
          <button
            key={String(opt.value)}
            type="button"
            onClick={() => onToggle(opt.value)}
            className={cn(
              "rounded-full border px-2.5 py-1 text-[11px] font-medium transition-colors cursor-pointer",
              active
                ? "border-primary bg-primary/12 text-primary"
                : "border-border bg-card text-muted-foreground hover:border-primary/40 hover:text-foreground"
            )}
          >
            {opt.label}
          </button>
        )
      })}
    </div>
  )
}
