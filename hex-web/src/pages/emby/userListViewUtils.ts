import { getAdminUserDisplayName, type AdminUser } from "../userListData"

export type UserTab = "users" | "groups"
export type UserStatusFilter = "all" | "disabled" | "expired" | "never"
export type UserDetailTab = "overview" | "points" | "playback"

export type UserGroup = {
  id: string
  name: string
  members?: string[]
}

export type UserPlayback = {
  id: number
  media: string
  source?: string
  client?: string
  device?: string
  ip?: string
  network?: string
  location?: string
  started_at: string
  duration_seconds?: number
  last_progress_percent?: number
}

export const displayName = getAdminUserDisplayName

export const dateText = (value?: string) =>
  value ? new Date(value).toLocaleString("zh-CN", { hour12: false }) : "—"

export const shortDateText = (value?: string) => (value ? value.slice(0, 10) : "未设置")

export const dateValue = (value?: string) => value?.slice(0, 10) || ""

export const durationText = (seconds = 0) =>
  `${Math.floor(seconds / 3600) ? `${Math.floor(seconds / 3600)}小时` : ""}${Math.floor((seconds % 3600) / 60)}分钟`

export function avatarLabel(user: AdminUser): string {
  return Array.from(displayName(user).trim()).find(ch => /[\p{L}\p{N}]/u.test(ch))?.toUpperCase() || "?"
}
