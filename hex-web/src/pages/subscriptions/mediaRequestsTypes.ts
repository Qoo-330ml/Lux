export interface MediaRequestVote {
  id: number
  request_id: number
  lux_user_id: string
  lux_username: string
  client_name: string
  requested_seasons_json: string
  granules_charged: number
  granules_refunded: number
  created_at: string
}

export interface MediaRequestItem {
  id: number
  kind: "movie" | "tv" | string
  tmdb_id: number
  douban_id: string
  title: string
  original_title: string
  year: number
  poster_path: string
  backdrop_path: string
  requested_seasons: number[]
  status: "pending" | "approved" | "subscribed" | "fulfilled" | "rejected" | "cancelled" | string
  subscription_id: number | null
  requester_count: number
  first_requester_user_id: string
  first_requester_name: string
  reviewed_by: string
  reviewed_at: string
  review_note: string
  fulfilled_lux_item_id: string
  fulfilled_at: string
  already_in_library: boolean
  owned_count: number
  votes: MediaRequestVote[]
  created_at: string
  updated_at: string
}

export interface VirtualCatalogSettings {
  enabled: boolean
  search_timeout_ms: number
  max_virtual_results: number
  title_badge_mode: "prefix" | "suffix" | "none" | string
  title_badge_text: string
  movie_location_mode: "virtual" | "file_system" | string
  show_requests_in_favorites: boolean
  auto_migrate_favorite_on_fulfill: boolean
  rejected_cooldown_days: number
  include_specials: boolean
}

export interface MediaRequestGroupPolicy {
  group_id: string
  mode: "disabled" | "view_only" | "request_review" | "auto_approve" | string
  max_pending_requests: number
  max_requests_per_day: number
  max_requests_per_week: number
  granules_cost_movie: number
  granules_cost_series: number
  default_rule_set_id: number | null
  updated_at?: string
}

export interface UserGroupRef {
  id: string
  name: string
}

export const DEFAULT_MEDIA_REQUEST_GROUP_ID = "__default__"

export const MEDIA_REQUEST_POLICY_MODE_LABELS: Record<string, string> = {
  disabled: "关闭虚拟目录",
  view_only: "仅搜索浏览（不可求片）",
  request_review: "收藏提交求片（需审核）",
  auto_approve: "收藏直接订阅（自动批准）",
}

export function mediaRequestStatusMeta(status: string): {
  label: string
  pillClass: string
  badgeVariant: "warning" | "primary" | "success" | "destructive" | "default"
} {
  switch (status) {
    case "pending":
      return {
        label: "待审核",
        pillClass: "bg-amber-500/90 text-black",
        badgeVariant: "warning",
      }
    case "approved":
    case "subscribed":
      return {
        label: "追更中",
        pillClass: "bg-sky-500/88 text-white",
        badgeVariant: "primary",
      }
    case "fulfilled":
      return {
        label: "已入库",
        pillClass: "bg-emerald-500/88 text-white",
        badgeVariant: "success",
      }
    case "rejected":
      return {
        label: "已拒绝",
        pillClass: "bg-rose-500/88 text-white",
        badgeVariant: "destructive",
      }
    case "cancelled":
      return {
        label: "已撤回",
        pillClass: "bg-black/62 text-white/85",
        badgeVariant: "default",
      }
    default:
      return {
        label: status || "未知",
        pillClass: "bg-black/62 text-white/90",
        badgeVariant: "default",
      }
  }
}
