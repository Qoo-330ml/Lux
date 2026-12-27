import { useMemo, useState } from "react"
import { Badge } from "@/components/ui/badge"
import { formatFriendlyActivitySummary } from "@/lib/hexpoolErrors"
import { DELIVERY_LABELS, formatActivityEventLabel } from "./constants"
import {
  attemptStatusMeta,
  formatAttemptReason,
  formatAttemptUnits,
  summarizeRemotePath,
  type WantedUnitRef,
} from "./timelineFormat"
import type { SubscriptionActivity, SubscriptionAttempt } from "./types"

type UnifiedTimelineItem =
  | {
      key: string
      kind: "attempt"
      ts: number
      timeText: string
      attempt: SubscriptionAttempt
    }
  | {
      key: string
      kind: "activity"
      ts: number
      timeText: string
      activity: SubscriptionActivity
    }

type SubscriptionTimelineTabProps = {
  attempts: SubscriptionAttempt[]
  activities: SubscriptionActivity[]
  wantedItems?: WantedUnitRef[]
}

export function SubscriptionTimelineTab({
  attempts,
  activities,
  wantedItems,
}: SubscriptionTimelineTabProps) {
  const [expandedKeys, setExpandedKeys] = useState<Record<string, boolean>>({})

  const toggleExpanded = (key: string) => {
    setExpandedKeys(prev => ({ ...prev, [key]: !prev[key] }))
  }

  const wantedMap = useMemo(() => {
    const map = new Map<number, WantedUnitRef>()
    if (wantedItems) {
      for (const w of wantedItems) {
        map.set(w.id, w)
      }
    }
    return map
  }, [wantedItems])

  const unifiedTimeline = useMemo<UnifiedTimelineItem[]>(() => {
    const items: UnifiedTimelineItem[] = []
    for (const a of attempts) {
      const ts = new Date(a.updated_at || a.created_at).getTime() || 0
      items.push({
        key: `att-${a.id}`,
        kind: "attempt",
        ts,
        timeText: new Date(a.updated_at || a.created_at).toLocaleString(),
        attempt: a,
      })
    }
    for (const act of activities) {
      const ts = new Date(act.updated_at || act.created_at).getTime() || 0
      items.push({
        key: `act-${act.id}`,
        kind: "activity",
        ts,
        timeText: new Date(act.updated_at || act.created_at).toLocaleString(),
        activity: act,
      })
    }
    return items.sort((a, b) => b.ts - a.ts)
  }, [activities, attempts])

  return (
    <div className="space-y-4">
      <div className="space-y-2.5 rounded-xl border border-border bg-card p-3.5 shadow-[var(--hg-shadow-card)]">
        <div className="flex flex-wrap items-center justify-between gap-1.5">
          <h3 className="font-semibold text-foreground">统一投放与事件流水</h3>
          <span className="text-[11px] text-muted-foreground tabular-nums">
            投放尝试 {attempts.length} 条 · 事件 {activities.length} 条
          </span>
        </div>
        {unifiedTimeline.length === 0 ? (
          <p className="py-4 text-center text-muted-foreground">暂无投放尝试或活动记录</p>
        ) : (
          <div className="space-y-2">
            {unifiedTimeline.map(item => {
              if (item.kind === "attempt") {
                const a = item.attempt
                const units = formatAttemptUnits(a.units_json, wantedMap)
                const meta = attemptStatusMeta(a.status, a.blacklisted)
                const reason = a.failure_reason ? formatAttemptReason(a.failure_reason) : null
                const remote = a.remote_path ? summarizeRemotePath(a.remote_path) : null
                const reasonDetailKey = `${item.key}-reason`
                const remoteDetailKey = `${item.key}-remote`
                const reasonExpanded = Boolean(expandedKeys[reasonDetailKey])
                const remoteExpanded = Boolean(expandedKeys[remoteDetailKey])
                return (
                  <div key={item.key} className="space-y-1.5 rounded-xl border border-border/70 bg-background/70 p-2.5">
                    <div className="flex flex-wrap items-center justify-between gap-1.5">
                      <div className="flex flex-wrap items-center gap-1.5">
                        {units && <strong className="text-foreground">{units}</strong>}
                        <Badge variant="outline" className="text-[10px]">
                          {DELIVERY_LABELS[a.delivery_method] || a.delivery_method}
                        </Badge>
                        <Badge variant={meta.variant} className="text-[10px]">{meta.label}</Badge>
                      </div>
                      <span className="text-[10px] text-muted-foreground">{item.timeText}</span>
                    </div>
                    {reason && (
                      <div className="space-y-1">
                        <p className="text-[11px] leading-relaxed text-rose-600 dark:text-rose-400">
                          原因：{reason.summary}
                          {reason.hasRawDetail && (
                            <button
                              type="button"
                              onClick={() => toggleExpanded(reasonDetailKey)}
                              className="ml-1.5 text-[10px] text-muted-foreground underline decoration-dotted underline-offset-2 hover:text-foreground"
                            >
                              {reasonExpanded ? "收起原文" : "查看原文"}
                            </button>
                          )}
                        </p>
                        {reason.hasRawDetail && reasonExpanded && (
                          <pre className="max-h-40 overflow-auto rounded-md border border-border/60 bg-muted/50 p-2 font-mono text-[10px] leading-relaxed whitespace-pre-wrap break-all text-muted-foreground">
                            {a.failure_reason}
                          </pre>
                        )}
                      </div>
                    )}
                    <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-0.5 text-[10.5px] text-muted-foreground">
                      {a.target_storage_id && <span>目标云盘：{a.target_storage_id}</span>}
                      {remote && (
                        <span className="min-w-0 max-w-full break-all">
                          {remote.label}：{remote.summary}
                          {remote.hasRawDetail && (
                            <button
                              type="button"
                              onClick={() => toggleExpanded(remoteDetailKey)}
                              className="ml-1.5 text-[10px] text-muted-foreground underline decoration-dotted underline-offset-2 hover:text-foreground"
                            >
                              {remoteExpanded ? "收起链接" : "展开链接"}
                            </button>
                          )}
                        </span>
                      )}
                      {!remote && a.save_path && <span className="min-w-0 max-w-full break-all">路径：{a.save_path}</span>}
                      {a.info_hash && <span className="font-mono">Hash:{a.info_hash.slice(0, 10)}</span>}
                    </div>
                    {remote && remote.hasRawDetail && remoteExpanded && (
                      <pre className="max-h-40 overflow-auto rounded-md border border-border/60 bg-muted/50 p-2 font-mono text-[10px] leading-relaxed whitespace-pre-wrap break-all text-muted-foreground">
                        {a.remote_path}
                      </pre>
                    )}
                  </div>
                )
              }
              const act = item.activity
              return (
                <div key={item.key} className="rounded-xl border border-border/70 bg-background/70 p-2.5">
                  <div className="flex flex-wrap items-center justify-between gap-1.5">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Badge variant="outline" className="text-[10px]">
                        {formatActivityEventLabel(act.event_type)}
                      </Badge>
                      {act.repeat_count > 1 && (
                        <Badge variant="default" className="text-[10px]">×{act.repeat_count}（24h 折叠）</Badge>
                      )}
                    </div>
                    <span className="text-[10px] text-muted-foreground">{item.timeText}</span>
                  </div>
                  <p className="mt-1 text-foreground">
                    {formatFriendlyActivitySummary(act.summary, act.event_type)}
                  </p>
                </div>
              )
            })}
          </div>
        )}
      </div>
    </div>
  )
}
