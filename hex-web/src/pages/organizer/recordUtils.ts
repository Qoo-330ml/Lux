/**
 * 整理记录的纯展示/分组工具。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，正则、排序与拼接逻辑保持原样。
 */
import type { OrganizerRecord, OrganizerRecordGroup, OrganizerRecordRow } from "./types"

export function formatRecordTime(value: string) {
  if (!value) return "-"
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return "-"
  return date.toLocaleString("zh-CN", { hour12: false })
}

export function fileNameWithoutExt(name: string) {
  return name.replace(/\.[^.]+$/, "")
}

export function normalizeTVGroupName(name: string) {
  return fileNameWithoutExt(name)
    .replace(/\b(?:S|Season)[\s._-]*\d{1,4}\s*E\s*\d{1,4}\b/gi, " ")
    .replace(/\b(?:S|Season)[\s._-]*\d{1,4}[\s._-]+\d{1,3}\b/gi, " ")
    .replace(/\b(?:EP?|Episode)\s*\d{1,4}\b/gi, " ")
    .replace(/第\s*\d{1,4}\s*[集话話]/g, " ")
    .replace(/(?:^|[\s._-])\d{1,4}(?=[\s._-]*(?:v\d+)?$)/gi, " ")
    .replace(/(?:^|[\s._-])\d{1,3}(?=\s*(?:END|FINAL|完|完结)?\s*[[(]?\s*(?:BD|4K|8K|UHD|\d{3,4}p|WEB(?:-DL)?|Blu-?Ray|HEVC|H26[45])\b)/gi, " ")
    .replace(/\b(?:BD|2160p|1080p|720p|480p|web-?dl|bluray|blu-?ray|hdtv|hevc|h\.?265|h\.?264|x265|x264)\b/gi, " ")
    .replace(/[\s._-]+/g, " ")
    .trim()
    .toLowerCase()
}

export function tvGroupKey(record: OrganizerRecord) {
  if (record.media_type !== "tv") return ""
  let identity: string
  if (record.tmdb_id > 0) {
    identity = `tmdb:${record.tmdb_id}`
  } else if (record.tmdb_title) {
    identity = `title:${record.tmdb_title}`
  } else if (record.target_path) {
    identity = `target:${parentPath(record.target_path)}`
  } else {
    const sourceDir = parentPath(record.original_path)
    const normalizedName = normalizeTVGroupName(record.original_name)
    identity = `source:${sourceDir}:${normalizedName || "episodes"}`
  }
  return `${record.task_index}:${identity}`
}

export function toRecordRows(records: OrganizerRecord[]): OrganizerRecordRow[] {
  const groups = new Map<string, OrganizerRecord[]>()
  for (const record of records) {
    const key = tvGroupKey(record)
    if (!key) continue
    const items = groups.get(key) ?? []
    items.push(record)
    groups.set(key, items)
  }

  const used = new Set<number>()
  const rows: OrganizerRecordRow[] = []
  for (const record of records) {
    if (used.has(record.id)) continue
    const key = tvGroupKey(record)
    const items = key ? groups.get(key) ?? [] : []
    if (items.length > 1) {
      items.forEach(item => used.add(item.id))
      rows.push({ key, type: "group", records: items })
      continue
    }
    used.add(record.id)
    rows.push(record)
  }
  return rows
}

export function isRecordGroup(row: OrganizerRecordRow): row is OrganizerRecordGroup {
  return "type" in row && row.type === "group"
}

export function episodeLabel(record: OrganizerRecord) {
  if (record.media_type !== "tv" || record.episode <= 0) return ""
  return `S${String(record.season).padStart(2, "0")}E${String(record.episode).padStart(2, "0")}`
}

export function inferSeasonFromName(name: string) {
  const match = fileNameWithoutExt(name).match(/\b(?:S|Season)[\s._-]*(\d{1,4})(?=\s*(?:E\s*\d{1,4}|[._-]+\d{1,4}\b|\d{1,3}\b|\b|$))/i)
  return match ? Number(match[1]) : 0
}

export function inferEpisodeFromName(name: string) {
  const base = fileNameWithoutExt(name)
  const patterns = [
    /\b(?:S|Season)\d{1,4}\s*E\s*(\d{1,4})\b/i,
    /\b(?:S|Season)[\s._-]*\d{1,4}[\s._-]+(\d{1,3})(?=\s*(?:END|FINAL|完|完结)?\b)/i,
    /\b(?:EP?|Episode)\s*(\d{1,4})\b/i,
    /第\s*(\d{1,4})\s*[集话話]/,
    /(?:^|[\s._-])(\d{1,3})(?=\s*(?:END|FINAL|完|完结)?\s*[[(]?\s*(?:BD|4K|8K|UHD|\d{3,4}p|WEB(?:-DL)?|Blu-?Ray|HEVC|H26[45])\b)/i,
    /(?:^|[\s._-])(\d{1,4})(?=[\s._-]*(?:v\d+)?$)/i,
  ]
  for (const pattern of patterns) {
    const match = base.match(pattern)
    if (match) return Number(match[1])
  }
  return 0
}

export function groupStatus(records: OrganizerRecord[]) {
  if (records.some(record => record.status === "failed")) return "failed"
  if (records.every(record => record.status === "success")) return "success"
  return records[0]?.status || "-"
}

export function parentPath(path: string) {
  const cleaned = path.replace(/\/+$/, "")
  const index = cleaned.lastIndexOf("/")
  return index > 0 ? cleaned.slice(0, index) : cleaned || "-"
}

export function lastPathPart(path: string) {
  const cleaned = path.replace(/\/+$/, "")
  const index = cleaned.lastIndexOf("/")
  return index >= 0 ? cleaned.slice(index + 1) : cleaned
}
