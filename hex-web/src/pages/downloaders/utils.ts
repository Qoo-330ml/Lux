import type { DownloaderTask } from "@/pages/subscriptions/types"

export function formatBytes(n?: number | null): string {
  if (n === undefined || n === null || n <= 0) return "0 B"
  const units = ["B", "KB", "MB", "GB", "TB", "PB"]
  let val = n
  let idx = 0
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024
    idx++
  }
  return `${val.toFixed(idx >= 2 ? 2 : idx === 1 ? 1 : 0)} ${units[idx]}`
}

export function formatSpeed(bps?: number | null): string {
  if (!bps || bps <= 0) return "0 B/s"
  return `${formatBytes(bps)}/s`
}

export function formatETA(eta?: number | null): string {
  if (eta === undefined || eta === null || eta <= 0 || eta >= 8640000) return "—"
  const d = Math.floor(eta / 86400)
  const h = Math.floor((eta % 86400) / 3600)
  const m = Math.floor((eta % 3600) / 60)
  const s = Math.floor(eta % 60)
  if (d > 0) return `${d}天 ${h}时`
  if (h > 0) return `${h}时 ${m}分`
  if (m > 0) return `${m}分 ${s}秒`
  return `${s}秒`
}

export function formatDuration(sec?: number | null): string {
  if (!sec || sec <= 0) return "—"
  const d = Math.floor(sec / 86400)
  const h = Math.floor((sec % 86400) / 3600)
  const m = Math.floor((sec % 3600) / 60)
  if (d > 0) return `${d}天 ${h}时`
  if (h > 0) return `${h}时 ${m}分`
  return `${Math.max(1, m)}分`
}

export function formatUnixTime(ts?: number | null): string {
  if (!ts || ts <= 0) return "—"
  const d = new Date(ts * 1000)
  if (Number.isNaN(d.getTime())) return "—"
  const pad = (v: number) => String(v).padStart(2, "0")
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`
}

export function extractTrackerHost(raw?: string | null): string {
  const s = (raw || "").trim()
  if (!s) return ""
  if (s.startsWith("** [")) return s.replace(/^\*\*\s*\[|\s*\]\s*\*\*$/g, "").trim()
  try {
    const u = new URL(s)
    return u.hostname
  } catch {
    const m = s.match(/^[a-z0-9+.-]+:\/\/([^/:]+)/i)
    return m ? m[1] : s
  }
}

export type TaskStateMeta = {
  label: string
  badgeVariant: "primary" | "success" | "warning" | "destructive" | "default" | "outline" | "blue"
  dotClass: string
  barClass: string
}

export function getTaskStateMeta(state: string): TaskStateMeta {
  switch (state) {
    case "downloading":
      return {
        label: "下载中",
        badgeVariant: "primary",
        dotClass: "bg-primary",
        barClass: "bg-primary",
      }
    case "seeding":
      return {
        label: "做种中",
        badgeVariant: "success",
        dotClass: "bg-emerald-500",
        barClass: "bg-emerald-500",
      }
    case "completed":
      return {
        label: "已完成",
        badgeVariant: "teal" as "default",
        dotClass: "bg-emerald-500/70",
        barClass: "bg-emerald-500/80",
      }
    case "paused":
      return {
        label: "已暂停",
        badgeVariant: "default",
        dotClass: "bg-muted-foreground/60",
        barClass: "bg-muted-foreground/45",
      }
    case "stalled":
      return {
        label: "等待做种",
        badgeVariant: "warning",
        dotClass: "bg-amber-500",
        barClass: "bg-amber-500",
      }
    case "checking":
      return {
        label: "校验中",
        badgeVariant: "blue",
        dotClass: "bg-sky-500",
        barClass: "bg-sky-500",
      }
    case "queued":
      return {
        label: "排队中",
        badgeVariant: "outline",
        dotClass: "bg-indigo-400",
        barClass: "bg-indigo-400",
      }
    case "error":
      return {
        label: "异常",
        badgeVariant: "destructive",
        dotClass: "bg-destructive",
        barClass: "bg-destructive",
      }
    default:
      return {
        label: state || "未知",
        badgeVariant: "outline",
        dotClass: "bg-muted-foreground/50",
        barClass: "bg-primary",
      }
  }
}

export function isTaskPaused(task: DownloaderTask): boolean {
  return task.state === "paused" || task.state === "completed"
}

export function isTaskActiveTransfer(task: DownloaderTask): boolean {
  return (task.download_speed || 0) > 0 || (task.upload_speed || 0) > 0
}

export const VIDEO_EXTENSIONS = new Set([
  "mkv",
  "mp4",
  "avi",
  "mov",
  "wmv",
  "flv",
  "webm",
  "ts",
  "m2ts",
  "iso",
  "rmvb",
  "m4v",
  "mpg",
  "mpeg",
])

export function isVideoFilename(name: string): boolean {
  const idx = name.lastIndexOf(".")
  if (idx < 0) return false
  return VIDEO_EXTENSIONS.has(name.slice(idx + 1).toLowerCase())
}

export function fileToBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onload = () => {
      const res = String(reader.result || "")
      const comma = res.indexOf(",")
      resolve(comma >= 0 ? res.slice(comma + 1) : res)
    }
    reader.onerror = () => reject(new Error(`读取文件失败：${file.name}`))
    reader.readAsDataURL(file)
  })
}

export function parseTagInput(raw: string): string[] {
  const parts = raw
    .split(/[,，\n]+/)
    .map(s => s.trim())
    .filter(Boolean)
  return Array.from(new Set(parts))
}
