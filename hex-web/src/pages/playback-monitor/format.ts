/**
 * 播放监控页面的纯函数与格式化工具。
 *
 * 拆分自 `PlaybackMonitor.tsx`：纯搬迁，函数体逐行保持原样（未改任何判断与文案）。
 */
import { humanEmbyUserName } from "@/lib/userDisplay"
import type { EmbyUserAccount, PlaybackSessionRecord } from "./types"

const userCollator = new Intl.Collator("zh-Hans-CN-u-co-pinyin", {
  numeric: true,
  sensitivity: "base",
})

export function userDisplayName(user: EmbyUserAccount) {
  return humanEmbyUserName(user)
}

export function playbackAvatarLabel(userName: string) {
  return Array.from(userName.trim()).find(character => /[\p{L}\p{N}]/u.test(character))?.toUpperCase() || "?"
}

export function sortUsers(users: EmbyUserAccount[]) {
  return [...users].sort((a, b) => userCollator.compare(userDisplayName(a), userDisplayName(b)))
}

export function toLocalDateTime(value?: string) {
  if (!value) return "-"
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  return date.toLocaleString()
}

export function playbackInterval(record: PlaybackSessionRecord) {
  const start = new Date(record.started_at).getTime()
  if (Number.isNaN(start)) return null
  const endedAt = record.ended_at ? new Date(record.ended_at).getTime() : NaN
  const end = Number.isNaN(endedAt) ? start + Math.max(0, record.duration_seconds || 0) * 1000 : endedAt
  if (end <= start) return null
  return { start, end }
}

export function intervalsOverlap(a: { start: number; end: number }, b: { start: number; end: number }) {
  return Math.max(a.start, b.start) < Math.min(a.end, b.end)
}

export function durationLabel(seconds: number) {
  if (!seconds) return "-"
  const mins = Math.floor(seconds / 60)
  const hours = Math.floor(mins / 60)
  if (hours > 0) return `${hours}小时${mins % 60}分`
  return `${mins}分`
}

export function expiryDateValue(value?: string | null) {
  return value ? value.slice(0, 10) : ""
}

export function formatExpiry(user: EmbyUserAccount) {
  if (user.never_expires) return "永不过期"
  return expiryDateValue(user.expires_at) || "未设置"
}

export function userStatus(user: EmbyUserAccount) {
  if (user.is_disabled) return { label: "已封号", variant: "destructive" as const }
  if (user.never_expires) return { label: "永不过期", variant: "success" as const }
  if (user.is_expired) return { label: "已到期", variant: "warning" as const }
  return { label: "正常", variant: "success" as const }
}

export function splitKeywords(value: string) {
  return value.split(/[,，\n]/).map(item => item.trim()).filter(Boolean)
}

export function uniqueKeywords(items: string[]) {
  const seen = new Set<string>()
  return items.filter(item => {
    const key = item.toLowerCase()
    if (seen.has(key)) return false
    seen.add(key)
    return true
  })
}

export function clientLabel(client?: string, device?: string) {
  const parts = [client, device].map(item => (item || "").trim()).filter(Boolean)
  return parts.length > 0 ? parts.join(" / ") : "未知客户端"
}
