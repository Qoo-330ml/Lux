export type HexPoolTab = "search" | "logs" | "config"

export type HexPoolConfig = {
  enabled: boolean
  pool_url: string
  node_name: string
  node_id: string
  node_token: string
  approval_status: string
  callback_url: string
  callback_secret: string
  exclude_dirs?: string[]
  min_file_size_mb?: number
  exclude_samples?: boolean
  only_recognized_media?: boolean
  auto_sync_interval_min: number
  assist_enabled: boolean
  assist_max_qps: number
  assist_max_per_hour: number
  assist_max_per_day: number
  assist_max_concurrency: number
  receive_driver: string
  receive_dir: string
  auto_pipeline: boolean
}

export type ShareScope = {
  task_index: number
  task_name: string
  task_enabled: boolean
  excluded?: boolean
  driver_name: string
  path: string
}

export type HexPoolStatus = {
  enabled: boolean
  pool_url: string
  node_id: string
  node_name: string
  approval_status: string
  ws_connected: boolean
  ws_last_error?: string
  ws_connected_at?: string
  published_count: number
  user_disabled_count?: number
  pool_total_resources?: number
  pool_online_resources?: number
  today_assists: number
  assist_enabled: boolean
  assist_quota: {
    in_flight: number
    max_concurrency: number
    hourly_used: number
    hourly_limit: number
    hourly_remaining: number
    daily_used: number
    daily_limit: number
    daily_remaining: number
  }
  auto_sync_interval_min?: number
  share_scopes?: ShareScope[]
  excluded_scopes?: ShareScope[]
  sync_running?: boolean
  last_sync_at?: string
  last_sync_error?: string
  last_sync_summary?: {
    scanned: number
    local_enabled: number
    upserted: number
    skipped: number
    pruned: number
    removed_from_gateway: number
    truncated?: boolean
  }
}

export type PoolResource = {
  sha1: string
  file_size: number
  file_name: string
  media_type?: string
  tmdb_id?: number
  tmdb_title?: string
  tmdb_year?: number
  season?: number
  episode?: number
  quality?: string
  source?: string
  video_codec?: string
  online_holders_count: number
  total_holders_count: number
  updated_at: number
}

export type PublishedFile = {
  id: number
  driver_name: string
  sha1: string
  file_size: number
  file_name: string
  file_path: string
  media_type?: string
  tmdb_id?: number
  tmdb_title?: string
  season?: number
  episode?: number
  publish_origin?: string
  enabled: boolean
  user_disabled?: boolean
  published_at: string
}

export type TransferLog = {
  id: number
  direction: "assist" | "receive"
  sha1: string
  file_name: string
  peer_node_id?: string
  status: string
  fallback_used?: string
  latency_ms: number
  error_message?: string
  created_at: string
}

export type Account115 = {
  id: string
  name: string
  role: string
  uid?: string
  cookie_count?: number
  aliases?: string[]
}

export const defaultConfig: HexPoolConfig = {
  enabled: false,
  pool_url: "",
  node_name: "",
  node_id: "",
  node_token: "",
  approval_status: "",
  callback_url: "",
  callback_secret: "",
  exclude_dirs: [],
  min_file_size_mb: 0,
  exclude_samples: false,
  only_recognized_media: false,
  auto_sync_interval_min: 360,
  assist_enabled: true,
  assist_max_qps: 0.2,
  assist_max_per_hour: 60,
  assist_max_per_day: 300,
  assist_max_concurrency: 2,
  receive_driver: "",
  receive_dir: "/HexGate收件箱",
  auto_pipeline: false,
}

export function resolveAccount115Value(accounts: Account115[], rawValue: string | undefined): string {
  const trimmed = (rawValue || "").trim()
  if (!trimmed) return ""
  const lower = trimmed.toLowerCase()
  const exact = accounts.find(a => a.name.toLowerCase() === lower || a.id.toLowerCase() === lower)
  if (exact) return exact.name
  const aliased = accounts.find(a => a.aliases?.some(alias => alias.toLowerCase() === lower))
  if (aliased) return aliased.name
  return trimmed
}

export function formatBytes(bytes: number) {
  if (!bytes || bytes <= 0) return "0 B"
  const units = ["B", "KB", "MB", "GB", "TB"]
  let i = 0
  let v = bytes
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024
    i++
  }
  return `${v.toFixed(i === 0 ? 0 : 2)} ${units[i]}`
}

export function formatTime(v?: string) {
  if (!v) return "-"
  const d = new Date(v)
  if (Number.isNaN(d.getTime())) return v
  return d.toLocaleString("zh-CN", { hour12: false })
}
