import type { ActiveSearchResultItem } from "./types"

export type KindFilter = "all" | "115" | "torrent" | "magnet" | "hexpool" | "other_cloud"
export type SortBy = "recommended" | "size" | "seeders" | "newest"

export type DispatchAction =
  | "share_transfer"
  | "cloud_offline"
  | "downloader_submit"
  | "hexpool_receive"

export type GuardedAction =
  | "share_transfer"
  | "share_preview"
  | "cloud_offline"
  | "downloader_submit"

export interface UnlockConfirmState {
  item: ActiveSearchResultItem
  action: GuardedAction
}

export const PREF_STORAGE_KEY = "hexgate:active-search:storage_id"
export const PREF_DOWNLOADER_KEY = "hexgate:active-search:downloader_id"

export const VIDEO_EXT_RE = /\.(mkv|mp4|avi|mov|wmv|flv|ts|m2ts|rmvb|webm|iso)$/i

export const KIND_FILTER_OPTIONS: { key: KindFilter; label: string }[] = [
  { key: "all", label: "全部" },
  { key: "115", label: "115 分享" },
  { key: "torrent", label: "PT / BT" },
  { key: "magnet", label: "磁力 / ED2K" },
  { key: "hexpool", label: "HexPool" },
  { key: "other_cloud", label: "其他网盘" },
]

export function formatBytes(bytes?: number): string {
  if (!bytes || bytes <= 0) return ""
  const units = ["B", "KB", "MB", "GB", "TB"]
  let v = bytes
  let idx = 0
  while (v >= 1024 && idx < units.length - 1) {
    v /= 1024
    idx++
  }
  return `${v >= 100 ? v.toFixed(0) : v >= 10 ? v.toFixed(1) : v.toFixed(2)} ${units[idx]}`
}

export function formatPublished(ts?: number): string {
  if (!ts || ts <= 0) return ""
  const ms = ts > 1e12 ? ts : ts * 1000
  const d = new Date(ms)
  if (Number.isNaN(d.getTime())) return ""
  const m = String(d.getMonth() + 1).padStart(2, "0")
  const day = String(d.getDate()).padStart(2, "0")
  return `${d.getFullYear()}-${m}-${day}`
}

export function providerLabel(item: ActiveSearchResultItem): string {
  const p = (item.provider || "").toLowerCase()
  if (item.source_kind === "hexpool") return "HexPool 秒传"
  if (item.source_kind === "cloud_share") {
    switch (p) {
      case "115":
        return "115 分享"
      case "quark":
        return "夸克网盘"
      case "aliyun":
        return "阿里云盘"
      case "baidu":
        return "百度网盘"
      case "123":
        return "123 云盘"
      case "uc":
        return "UC 网盘"
      case "xunlei":
        return "迅雷云盘"
      default:
        return item.provider ? `${item.provider} 分享` : "网盘分享"
    }
  }
  if (item.source_kind === "ed2k") return "ED2K"
  if (item.source_kind === "magnet") return "磁力"
  if (item.source_kind === "torrent") {
    return item.plugin_type === "pt" ? `PT · ${item.source_name}` : item.source_name || "BT 种子"
  }
  return item.provider || item.source_kind
}

export function classifyKind(item: ActiveSearchResultItem): Exclude<KindFilter, "all"> {
  if (item.source_kind === "hexpool") return "hexpool"
  if (item.source_kind === "cloud_share") {
    return item.provider?.toLowerCase() === "115" ? "115" : "other_cloud"
  }
  if (item.source_kind === "torrent") return "torrent"
  return "magnet"
}

export function formatSeasonEpBadge(item: ActiveSearchResultItem): string {
  const s = item.parsed?.season || 0
  const eps = item.parsed?.episodes || []
  if (s <= 0 && eps.length === 0) return ""
  const sStr = s > 0 ? `S${String(s).padStart(2, "0")}` : ""
  if (eps.length > 1) {
    return `${sStr}E${String(eps[0]).padStart(2, "0")}-E${String(eps[eps.length - 1]).padStart(2, "0")}`
  }
  if (eps.length === 1) {
    return `${sStr}E${String(eps[0]).padStart(2, "0")}`
  }
  if (item.parsed?.is_season_pack) {
    return sStr ? `${sStr} 全季` : "全季"
  }
  return sStr
}

export function countSearchKinds(items: ActiveSearchResultItem[]): Record<KindFilter, number> {
  const counts: Record<KindFilter, number> = {
    all: items.length,
    "115": 0,
    torrent: 0,
    magnet: 0,
    hexpool: 0,
    other_cloud: 0,
  }
  for (const it of items) {
    counts[classifyKind(it)]++
  }
  return counts
}

export interface SearchFilterCriteria {
  kindFilter: KindFilter
  resFilter: "" | "2160p" | "1080p"
  onlyChineseSub: boolean
  onlyFree: boolean
  excludeHR: boolean
  localKeyword: string
  sortBy: SortBy
}

export function filterAndSortSearchItems(
  items: ActiveSearchResultItem[],
  criteria: SearchFilterCriteria,
): ActiveSearchResultItem[] {
  const kw = criteria.localKeyword.trim().toLowerCase()
  const list = items.filter(it => {
    if (criteria.kindFilter !== "all" && classifyKind(it) !== criteria.kindFilter) return false
    if (criteria.resFilter && it.parsed?.resolution !== criteria.resFilter) return false
    if (criteria.onlyChineseSub && !(it.parsed?.subtitle_languages || []).includes("zh")) return false
    if (criteria.onlyFree && it.download_factor !== 0) return false
    if (criteria.excludeHR && it.hit_and_run === true) return false
    if (kw) {
      const hay = `${it.title} ${it.subtitle || ""} ${it.source_names.join(" ")} ${it.provider}`.toLowerCase()
      if (!hay.includes(kw)) return false
    }
    return true
  })

  if (criteria.sortBy === "recommended") return list
  return [...list].sort((a, b) => {
    if (criteria.sortBy === "size") return (b.size_bytes || 0) - (a.size_bytes || 0)
    if (criteria.sortBy === "seeders") return (b.seeders || 0) - (a.seeders || 0)
    return (b.published_at || 0) - (a.published_at || 0)
  })
}

export function patchUnlockedSearchItem(
  item: ActiveSearchResultItem,
  fingerprint: string,
  unlockedURL: string,
  receiveCode?: string,
): ActiveSearchResultItem {
  if (item.fingerprint !== fingerprint) return item
  const cleanRC = (receiveCode || "").trim()
  const nextActions = item.actions.includes("copy_link") ? item.actions : [...item.actions, "copy_link"]
  return {
    ...item,
    download_url: unlockedURL,
    receive_code: cleanRC || item.receive_code,
    ed2k: unlockedURL.toLowerCase().startsWith("ed2k://") ? unlockedURL : item.ed2k,
    requires_unlock: false,
    unlock_cost: 0,
    unlocked: true,
    actions: nextActions,
  }
}
