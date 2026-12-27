import type { DownloaderTask } from "@/pages/subscriptions/types"
import { extractTrackerHost, isTaskActiveTransfer, isTaskPaused } from "./utils"

export type StatusFilter =
  | "all"
  | "downloading"
  | "seeding"
  | "active"
  | "paused"
  | "queue"
  | "error"

export type SortField =
  | "added"
  | "queue"
  | "name"
  | "size"
  | "progress"
  | "dlspeed"
  | "upspeed"
  | "ratio"
  | "seeding_time"
  | "state"

export const ALL_VALUE = "__all__"
export const EMPTY_VALUE = "__empty__"

export type DownloaderTaskSummary = {
  totalDL: number
  totalUL: number
  totalSize: number
  counts: Record<StatusFilter, number>
  categories: string[]
  tags: string[]
  trackers: string[]
}

export function computeTaskSummary(tasks: DownloaderTask[]): DownloaderTaskSummary {
  let totalDL = 0
  let totalUL = 0
  let totalSize = 0
  let downloading = 0
  let seeding = 0
  let active = 0
  let paused = 0
  let queue = 0
  let errored = 0
  const categories = new Set<string>()
  const tags = new Set<string>()
  const trackers = new Set<string>()

  for (const t of tasks) {
    totalDL += t.download_speed || 0
    totalUL += t.upload_speed || 0
    totalSize += t.total_size || 0
    if (t.state === "downloading" || t.state === "stalled") downloading++
    if (t.state === "seeding") seeding++
    if (isTaskActiveTransfer(t)) active++
    if (isTaskPaused(t)) paused++
    if (t.state === "checking" || t.state === "queued") queue++
    if (t.state === "error") errored++
    if (t.category) categories.add(t.category)
    for (const tg of t.tags || []) {
      if (tg) tags.add(tg)
    }
    const host = extractTrackerHost(t.tracker)
    if (host) trackers.add(host)
  }

  return {
    totalDL,
    totalUL,
    totalSize,
    counts: {
      all: tasks.length,
      downloading,
      seeding,
      active,
      paused,
      queue,
      error: errored,
    },
    categories: Array.from(categories).sort((a, b) => a.localeCompare(b)),
    tags: Array.from(tags).sort((a, b) => a.localeCompare(b)),
    trackers: Array.from(trackers).sort((a, b) => a.localeCompare(b)),
  }
}

export type FilterAndSortParams = {
  statusFilter: StatusFilter
  categoryFilter: string
  tagFilter: string
  trackerFilter: string
  searchQuery: string
  sortField: SortField
  sortDir: "asc" | "desc"
}

export function filterAndSortTasks(
  tasks: DownloaderTask[],
  {
    statusFilter,
    categoryFilter,
    tagFilter,
    trackerFilter,
    searchQuery,
    sortField,
    sortDir,
  }: FilterAndSortParams,
): DownloaderTask[] {
  const q = searchQuery.trim().toLowerCase()
  const list = tasks.filter(t => {
    if (statusFilter === "downloading" && t.state !== "downloading" && t.state !== "stalled") return false
    if (statusFilter === "seeding" && t.state !== "seeding") return false
    if (statusFilter === "active" && !isTaskActiveTransfer(t)) return false
    if (statusFilter === "paused" && !isTaskPaused(t)) return false
    if (statusFilter === "queue" && t.state !== "checking" && t.state !== "queued") return false
    if (statusFilter === "error" && t.state !== "error") return false

    if (categoryFilter === EMPTY_VALUE && (t.category || "") !== "") return false
    if (categoryFilter !== ALL_VALUE && categoryFilter !== EMPTY_VALUE && t.category !== categoryFilter) return false

    if (tagFilter === EMPTY_VALUE && (t.tags?.length || 0) > 0) return false
    if (tagFilter !== ALL_VALUE && tagFilter !== EMPTY_VALUE && !(t.tags || []).includes(tagFilter)) return false

    if (trackerFilter !== ALL_VALUE && extractTrackerHost(t.tracker) !== trackerFilter) return false

    if (q) {
      const hay = [
        t.name,
        t.info_hash,
        t.save_path,
        t.category || "",
        ...(t.tags || []),
        extractTrackerHost(t.tracker),
      ]
        .join(" ")
        .toLowerCase()
      if (!hay.includes(q)) return false
    }
    return true
  })

  const dir = sortDir === "asc" ? 1 : -1
  list.sort((a, b) => {
    let cmp = 0
    switch (sortField) {
      case "added":
        cmp = (a.added_at || 0) - (b.added_at || 0)
        break
      case "queue": {
        const qa = a.queue_position && a.queue_position > 0 ? a.queue_position : Number.MAX_SAFE_INTEGER
        const qb = b.queue_position && b.queue_position > 0 ? b.queue_position : Number.MAX_SAFE_INTEGER
        cmp = qa - qb
        break
      }
      case "name":
        cmp = a.name.localeCompare(b.name)
        break
      case "size":
        cmp = (a.total_size || 0) - (b.total_size || 0)
        break
      case "progress":
        cmp = (a.progress || 0) - (b.progress || 0)
        break
      case "dlspeed":
        cmp = (a.download_speed || 0) - (b.download_speed || 0)
        break
      case "upspeed":
        cmp = (a.upload_speed || 0) - (b.upload_speed || 0)
        break
      case "ratio":
        cmp = (a.ratio || 0) - (b.ratio || 0)
        break
      case "seeding_time":
        cmp = (a.seeding_time_sec || 0) - (b.seeding_time_sec || 0)
        break
      case "state":
        cmp = a.state.localeCompare(b.state)
        break
    }
    if (cmp === 0) return a.name.localeCompare(b.name)
    return cmp * dir
  })

  return list
}
