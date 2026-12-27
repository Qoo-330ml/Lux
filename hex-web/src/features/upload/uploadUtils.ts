export const uploadFilterClass: Record<string, string> = {
  uploaded: "bg-success/10 text-success border-success/25 hover:bg-success/15",
  skipped: "bg-warning/10 text-warning border-warning/25 hover:bg-warning/15",
  failed: "bg-destructive/10 text-destructive border-destructive/25 hover:bg-destructive/15",
}

export function formatSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`
  if (bytes < 1024 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1)} MB`
  return `${(bytes / 1024 / 1024 / 1024).toFixed(2)} GB`
}

export function formatTime(timeStr: string) {
  const t = new Date(timeStr)
  return t.toLocaleString("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  })
}

export function relativeTime(timeStr: string) {
  const t = new Date(timeStr)
  const now = new Date()
  const diff = Math.floor((now.getTime() - t.getTime()) / 1000)
  if (diff < 5) return "刚刚"
  if (diff < 60) return `${diff} 秒前`
  if (diff < 3600) return `${Math.floor(diff / 60)} 分钟前`
  if (diff < 86400) return `${Math.floor(diff / 3600)} 小时前`
  return `${Math.floor(diff / 86400)} 天前`
}

export function stableNegativeId(value: string) {
  let hash = 0
  for (let i = 0; i < value.length; i += 1) {
    hash = ((hash << 5) - hash + value.charCodeAt(i)) | 0
  }
  return -Math.abs(hash || 1)
}
