/**
 * 播放监控页面的共享类型。
 *
 * 拆分自 `PlaybackMonitor.tsx`：纯搬迁，字段名与顺序保持原样。
 */

export type EmbyUserAccount = {
  emby_user_id: string
  emby_user_name: string
  display_name?: string
  avatar_url?: string
  is_current_emby_user?: boolean
  is_disabled?: boolean
  expires_at?: string
  never_expires?: boolean
  is_expired?: boolean
  ip_threshold?: number
  effective_ip_threshold?: number
  groups?: string[]
}

export type EmbyUserGroup = {
  id: string
  name: string
  members?: string[]
}

export type EmbyInvite = {
  code: string
  invite_url: string
  expires_at: string
  max_uses: number
  used_count: number
  group_id?: string
  group_name?: string
  account_expiry_date?: string
  is_active: boolean
}

export type PlaybackSessionRecord = {
  id: number
  session_id: string
  emby_user_id: string
  emby_user_name: string
  media: string
  ip: string
  network: string
  location: string
  client: string
  device: string
  started_at: string
  ended_at?: string
  duration_seconds: number
  last_progress_percent: number
}

export type ClientCandidate = {
  id: string
  client: string
  device: string
  count: number
  last_seen: string
  user_count: number
  recent_media: string
}

export type MainSection = "realtime" | "activity" | "clients" | "cache" | "management"
export type ManagementTab = "users" | "groups" | "invites"
