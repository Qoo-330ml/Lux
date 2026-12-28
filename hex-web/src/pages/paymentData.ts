export function centsToYuan(cents: number): string {
  const safe = Number.isFinite(cents) ? Math.trunc(cents) : 0
  const sign = safe < 0 ? "-" : ""
  const abs = Math.abs(safe)
  const yuan = Math.floor(abs / 100)
  const rem = abs % 100
  return `${sign}${yuan}.${String(rem).padStart(2, "0")}`
}

export function formatYuan(cents: number): string {
  return `¥${centsToYuan(cents)}`
}

/**
 * Parses a decimal yuan string (e.g. "15", "15.9", "15.90") into exact integer cents.
 * Returns null if invalid or negative.
 */
export function yuanStringToCents(raw: string): number | null {
  const s = raw.trim()
  if (!/^\d+(\.\d{1,2})?$/.test(s)) return null
  const [whole, frac = ""] = s.split(".")
  const padded = (frac + "00").slice(0, 2)
  const total = Number(whole) * 100 + Number(padded)
  if (!Number.isSafeInteger(total)) return null
  return total
}

export function formatPerDayPrice(priceCents: number, durationDays: number): string | null {
  if (durationDays <= 0 || priceCents <= 0) return null
  const perDay = priceCents / 100 / durationDays
  return `约 ¥${perDay.toFixed(2)}/天`
}

export function formatDateTime(raw?: string | null): string {
  if (!raw) return "—"
  const d = new Date(raw)
  if (Number.isNaN(d.getTime())) return raw
  return d.toLocaleString("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
    hour12: false,
  })
}

export function formatDateOnly(raw?: string | null): string {
  if (!raw) return "—"
  const d = new Date(raw)
  if (Number.isNaN(d.getTime())) return raw
  return d.toLocaleDateString("zh-CN", {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
  })
}

export function formatCountdown(remainingMs: number): string {
  const sec = Math.max(0, Math.floor(remainingMs / 1000))
  const h = Math.floor(sec / 3600)
  const m = Math.floor((sec % 3600) / 60)
  const s = sec % 60
  return [h, m, s].map(n => String(n).padStart(2, "0")).join(":")
}

export function parseJSONStringArray(raw?: string | null): string[] {
  if (!raw) return []
  try {
    const parsed = JSON.parse(raw)
    if (!Array.isArray(parsed)) return []
    return parsed.map(x => String(x)).filter(Boolean)
  } catch {
    return []
  }
}

export function validateNewUsername(raw: string, embeddedInLux = false): string | null {
  const s = raw.trim()
  if (!s) return embeddedInLux ? "请输入希望注册的 Lux 用户名" : "请输入希望注册的 Emby 用户名"
  if (s.length < 3 || s.length > 32) return "用户名长度需为 3~32 个字符"
  if (!/^[a-zA-Z0-9._-]+$/.test(s)) return "用户名仅支持英文字母、数字及 . _ -"
  return null
}
