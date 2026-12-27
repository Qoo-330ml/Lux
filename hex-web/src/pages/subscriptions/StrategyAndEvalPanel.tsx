import { cn } from "@/lib/utils"
import { Switch } from "@/components/ui/switch"
import { RuleSetsCard } from "./RuleSetsCard"
import { SmartMemoryCard } from "./SmartMemoryCard"
import { MatcherEvalCard } from "./MatcherEvalCard"
import type { RuleSetView, SmartMemoryView } from "./types"

export type EvalPrefill = {
  title: string
  subtitle?: string
  source_kind?: string
  seq: number
}

type Props = {
  rules: RuleSetView[]
  memory: SmartMemoryView | null
  onMemoryLoaded: (mem: SmartMemoryView) => void
  onRulesChanged: () => Promise<void>
  evalPrefill?: EvalPrefill | null
  schedulerEnabled?: boolean
  schedulerSaving?: boolean
  onToggleScheduler?: (nextEnabled: boolean) => void
}

export default function StrategyAndEvalPanel({
  rules,
  memory,
  onMemoryLoaded,
  onRulesChanged,
  evalPrefill,
  schedulerEnabled = true,
  schedulerSaving = false,
  onToggleScheduler,
}: Props) {
  return (
    <div className="space-y-4">
      {onToggleScheduler && (
        <div className="flex items-center justify-between gap-4 rounded-2xl border border-border bg-card px-4 py-3">
          <div className="flex min-w-0 items-center gap-2.5">
            <span className="relative flex h-2.5 w-2.5 shrink-0">
              {schedulerEnabled && (
                <span className="absolute inline-flex h-full w-full animate-ping rounded-full bg-emerald-400 opacity-60" />
              )}
              <span
                className={cn(
                  "relative inline-flex h-2.5 w-2.5 rounded-full",
                  schedulerEnabled ? "bg-emerald-500" : "bg-amber-500",
                )}
              />
            </span>
            <div className="min-w-0">
              <div className="text-sm font-semibold text-foreground">
                后台自动巡检（{schedulerEnabled ? "运行中" : "已暂停"}）
              </div>
              <div className="text-xs text-muted-foreground">
                自动执行 PT 完成入云整理、RSS/TG 轮询与定时缺口补搜
              </div>
            </div>
          </div>
          <Switch
            checked={schedulerEnabled}
            disabled={schedulerSaving}
            onCheckedChange={checked => onToggleScheduler(checked)}
          />
        </div>
      )}

      <div className="grid gap-4 lg:grid-cols-12">
        <RuleSetsCard rules={rules} onRulesChanged={onRulesChanged} />

        <div className="space-y-4 lg:col-span-5">
          <SmartMemoryCard memory={memory} onMemoryLoaded={onMemoryLoaded} />
          <MatcherEvalCard evalPrefill={evalPrefill} />
        </div>
      </div>
    </div>
  )
}
