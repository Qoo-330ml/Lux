import { wantedStatusMeta } from "./constants"
import type { ScheduleEntry } from "./types"

export type ScheduleViewMode = "agenda" | "week" | "month"
export type SemanticTone = "fulfilled" | "active" | "waiting" | "failed" | "missing"
export type ScheduleDayGroup = { date: string; items: ScheduleEntry[] }

export const WEEKDAY_HEADERS = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"]
export const WEEKDAY_SHORT = ["一", "二", "三", "四", "五", "六", "日"]

export function entryTone(status: string): SemanticTone {
  switch (status) {
    case "fulfilled":
      return "fulfilled"
    case "grabbed":
    case "downloading":
    case "uploading":
    case "organizing":
      return "active"
    case "waiting":
    case "awaiting_subtitles":
      return "waiting"
    case "failed":
      return "failed"
    default:
      return "missing"
  }
}

export function toneTextClass(tone: SemanticTone): string {
  switch (tone) {
    case "fulfilled":
      return "text-emerald-600 dark:text-emerald-400"
    case "active":
      return "text-sky-600 dark:text-sky-400"
    case "waiting":
      return "text-amber-600 dark:text-amber-400"
    case "failed":
      return "text-rose-600 dark:text-rose-400"
    default:
      return "text-muted-foreground"
  }
}

export function toneDotClass(tone: SemanticTone): string {
  switch (tone) {
    case "fulfilled":
      return "bg-emerald-500"
    case "active":
      return "bg-sky-500"
    case "waiting":
      return "bg-amber-500"
    case "failed":
      return "bg-rose-500"
    default:
      return "bg-muted-foreground/45"
  }
}

export function summarizeGroupStatus(entries: ScheduleEntry[]): { tone: SemanticTone; label: string } {
  if (entries.length === 1) {
    const single = entries[0]
    const meta = wantedStatusMeta(single.status, single.in_scope)
    return { tone: entryTone(single.status), label: meta.label }
  }
  const total = entries.length
  const done = entries.filter(e => e.status === "fulfilled").length
  const active = entries.filter(e => entryTone(e.status) === "active").length
  const waiting = entries.filter(e => entryTone(e.status) === "waiting").length
  const failed = entries.filter(e => e.status === "failed").length

  if (done === total) return { tone: "fulfilled", label: "已入库" }
  if (failed > 0) return { tone: "failed", label: `失败 ${failed}/${total}` }
  if (active > 0) return { tone: "active", label: `处理中 ${done}/${total}` }
  if (done > 0) return { tone: "active", label: `已入库 ${done}/${total}` }
  if (waiting > 0) return { tone: "waiting", label: "等待画质" }
  return { tone: "missing", label: `待抓 ${total} 集` }
}
