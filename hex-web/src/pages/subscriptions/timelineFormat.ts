import { formatFriendlyHexPoolReason } from "../../lib/hexpoolErrors.ts"

export type AttemptStatusVariant = "success" | "warning" | "blue" | "destructive" | "default"

export type WantedUnitRef = {
  id: number
  kind?: string
  season_number: number
  episode_number: number
}

export type FormattedReason = {
  summary: string
  hasRawDetail: boolean
}

export type SummarizedRemotePath = {
  label: string
  summary: string
  hasRawDetail: boolean
}

const ACTION_PREFIX_LABELS: Record<string, string> = {
  "offline download add": "云端离线添加失败",
  "offline list": "获取离线列表失败",
  "offline delete": "删除离线任务失败",
  "offline clear": "清理离线任务失败",
  "share transfer": "分享转存失败",
  "share list": "获取分享列表失败",
}

const MAX_INLINE_REASON_LEN = 180
const MAX_INLINE_PATH_LEN = 120

function collapseSpaces(input: string): string {
  return input.replace(/\s+/g, " ").trim()
}

function truncateText(input: string, maxLen: number): { text: string; truncated: boolean } {
  const chars = Array.from(input)
  if (chars.length <= maxLen) {
    return { text: input, truncated: false }
  }
  return { text: `${chars.slice(0, maxLen).join("")}…`, truncated: true }
}

function formatByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return ""
  const units = ["B", "KB", "MB", "GB", "TB"]
  let val = bytes
  let idx = 0
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024
    idx++
  }
  return `${val >= 100 || idx === 0 ? val.toFixed(0) : val.toFixed(2)} ${units[idx]}`
}

function safeDecodeURIComponent(value: string): string {
  try {
    return decodeURIComponent(value.replace(/\+/g, " "))
  } catch {
    return value
  }
}

function firstJsonString(obj: Record<string, unknown>, keys: string[]): string {
  for (const k of keys) {
    const v = obj[k]
    if (typeof v === "string" && v.trim()) {
      return v.trim()
    }
  }
  return ""
}

function firstJsonCode(obj: Record<string, unknown>, keys: string[]): number {
  for (const k of keys) {
    const v = obj[k]
    if (typeof v === "number" && Number.isFinite(v) && v !== 0) {
      return Math.trunc(v)
    }
    if (typeof v === "string" && v.trim()) {
      const parsed = Number.parseInt(v.trim(), 10)
      if (Number.isFinite(parsed) && parsed !== 0) {
        return parsed
      }
    }
  }
  return 0
}

function translateActionPrefix(prefix: string): string {
  const normalized = prefix.trim().toLowerCase()
  return ACTION_PREFIX_LABELS[normalized] || prefix.trim()
}

function translateKnownOfflineTail(tail: string): string {
  const lower = tail.toLowerCase()
  if (lower.includes("offline task existed")) return "离线任务已存在"
  if (lower.includes("invalid download link")) return "下载链接无效"
  if (lower.includes("offline download quota")) return "离线配额已用完"
  if (lower.includes("user not login") || lower.includes("expired cookie")) return "网盘登录态已失效"
  if (lower.includes("risk blocked")) return "触发网盘风控拦截"
  if (lower.includes("rate limited")) return "请求触发网盘限流"
  return tail
}

function formatEmbeddedJsonReason(raw: string): FormattedReason | null {
  const start = raw.indexOf("{")
  const end = raw.lastIndexOf("}")
  if (start < 0 || end <= start) return null

  let parsed: unknown
  try {
    parsed = JSON.parse(raw.slice(start, end + 1))
  } catch {
    return null
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null

  const obj = parsed as Record<string, unknown>
  let msg = firstJsonString(obj, ["error_msg", "error", "message", "msg"])
  let code = firstJsonCode(obj, ["errcode", "errno", "code"])

  if (!msg && Array.isArray(obj.result)) {
    for (const item of obj.result) {
      if (!item || typeof item !== "object" || Array.isArray(item)) continue
      const row = item as Record<string, unknown>
      if (row.state === true) continue
      msg = firstJsonString(row, ["error_msg", "error", "message", "msg"])
      if (!code) {
        code = firstJsonCode(row, ["errcode", "errno", "code"])
      }
      if (msg || code) break
    }
  }
  if (!msg && !code) return null

  const rawPrefix = raw.slice(0, start).replace(/[:：\s]+$/, "").trim()
  const rawSuffix = raw.slice(end + 1).replace(/^[:：\s]+/, "").trim()

  // Extract optional manual notes in brackets, e.g. "[已随多行ed2k修复解除拉黑]"
  const bracketNotes: string[] = []
  const cleanedSuffix = rawSuffix
    .replace(/\[[^\]]+\]/g, m => {
      bracketNotes.push(m)
      return ""
    })
    .replace(/^[:：\s]+|[:：\s]+$/g, "")
    .trim()

  const prefixLabel = rawPrefix ? translateActionPrefix(rawPrefix) : ""
  const cleanMsg = collapseSpaces(msg)
  const core =
    cleanMsg && code && !cleanMsg.includes(String(code))
      ? `${cleanMsg}（errcode ${code}）`
      : cleanMsg || `errcode ${code}`

  let tailNote = ""
  if (cleanedSuffix) {
    const redundantExisted =
      cleanedSuffix.toLowerCase() === "offline task existed" &&
      (cleanMsg.includes("已存在") || cleanMsg.includes("已经存在"))
    if (!redundantExisted && !core.toLowerCase().includes(cleanedSuffix.toLowerCase())) {
      tailNote = translateKnownOfflineTail(cleanedSuffix)
    }
  }

  let summary = prefixLabel ? `${prefixLabel}：${core}` : core
  if (tailNote) {
    summary = `${summary}（${tailNote}）`
  }
  if (bracketNotes.length > 0) {
    summary = `${summary} ${bracketNotes.join(" ")}`
  }

  return {
    summary,
    hasRawDetail: true,
  }
}

export function formatAttemptReason(raw: string): FormattedReason {
  const trimmed = (raw || "").trim()
  if (!trimmed) {
    return { summary: "", hasRawDetail: false }
  }

  // 1. Embedded raw JSON error (e.g. 115 offline add response echoing multi-line ed2k URLs)
  const jsonFormatted = formatEmbeddedJsonReason(trimmed)
  if (jsonFormatted) {
    return jsonFormatted
  }

  // 2. Internal plugin unix-socket HTTP transport error noise (check before HexPool generic timeout rule)
  const unixSocketMatch = trimmed.match(/^([\s\S]*?)[:：]\s*(?:Get|Post|Put|Delete|Patch)\s+"http:\/\/unix\/[^"]+"\s*:\s*([\s\S]+)$/i)
  if (unixSocketMatch) {
    const head = unixSocketMatch[1].trim()
    const cause = collapseSpaces(unixSocketMatch[2])
    const friendlyCause = /context deadline exceeded|timeout/i.test(cause)
      ? "插件请求超时"
      : /eof|connection reset|broken pipe/i.test(cause)
        ? "插件连接中断"
        : cause
    const combined = head ? `${head}：${friendlyCause}` : friendlyCause
    const { text } = truncateText(combined, MAX_INLINE_REASON_LEN)
    return {
      summary: text,
      hasRawDetail: true,
    }
  }

  // 3. Concise English 115 / offline action errors
  const offlinePrefixMatch = trimmed.match(/^(offline download add|offline list|offline delete|offline clear|share transfer|share list)\s*:\s*([\s\S]+)$/i)
  if (offlinePrefixMatch) {
    const prefix = translateActionPrefix(offlinePrefixMatch[1])
    const rest = collapseSpaces(translateKnownOfflineTail(offlinePrefixMatch[2]))
    const { text, truncated } = truncateText(`${prefix}：${rest}`, MAX_INLINE_REASON_LEN)
    return {
      summary: text,
      hasRawDetail: truncated || trimmed.length > text.length + 24,
    }
  }

  // 4. Existing HexPool friendly formatter
  const hexpoolFormatted = formatFriendlyHexPoolReason(trimmed, "receive")
  if (hexpoolFormatted !== trimmed) {
    return {
      summary: hexpoolFormatted,
      hasRawDetail: trimmed.length > hexpoolFormatted.length + 24 || /<!doctype|<html/i.test(trimmed),
    }
  }

  const collapsed = collapseSpaces(trimmed)
  const { text, truncated } = truncateText(collapsed, MAX_INLINE_REASON_LEN)
  return {
    summary: text,
    hasRawDetail: truncated || trimmed.includes("\n"),
  }
}

function parseEd2kLine(line: string): { name: string; sizeText: string } | null {
  const m = line.match(/^ed2k:\/\/\|file\|([^|]+)\|(\d+)\|[^|]+\|\/?$/i)
  if (!m) return null
  const name = safeDecodeURIComponent(m[1]).trim()
  const size = Number.parseInt(m[2], 10)
  return {
    name: name || "未命名文件",
    sizeText: formatByteSize(size),
  }
}

function parseMagnetLine(line: string): string | null {
  if (!/^magnet:\?/i.test(line)) return null
  const dnMatch = line.match(/[?&]dn=([^&]+)/i)
  if (dnMatch && dnMatch[1]) {
    const decoded = safeDecodeURIComponent(dnMatch[1]).trim()
    if (decoded) return decoded
  }
  const hashMatch = line.match(/btih:([a-zA-Z0-9]+)/i)
  if (hashMatch && hashMatch[1]) {
    return `BTIH ${hashMatch[1].slice(0, 12)}`
  }
  return "磁力链接"
}

export function summarizeRemotePath(raw: string): SummarizedRemotePath {
  const trimmed = (raw || "").trim()
  if (!trimmed) {
    return { label: "远端", summary: "", hasRawDetail: false }
  }

  const lines = trimmed
    .split(/\r?\n/)
    .map(l => l.trim())
    .filter(Boolean)

  if (lines.length > 1) {
    const first = lines[0]
    const ed2k = parseEd2kLine(first)
    if (ed2k) {
      const { text: firstName } = truncateText(ed2k.name, 64)
      return {
        label: "离线链接",
        summary: `ed2k 链接 ×${lines.length}（首条：${firstName}）`,
        hasRawDetail: true,
      }
    }
    const magnet = parseMagnetLine(first)
    if (magnet) {
      const { text: firstName } = truncateText(magnet, 64)
      return {
        label: "磁力链接",
        summary: `磁力链接 ×${lines.length}（首条：${firstName}）`,
        hasRawDetail: true,
      }
    }
    const { text: firstPreview } = truncateText(first, 64)
    return {
      label: "远端",
      summary: `${firstPreview}（共 ${lines.length} 项）`,
      hasRawDetail: true,
    }
  }

  const single = lines[0]
  const ed2k = parseEd2kLine(single)
  if (ed2k) {
    const { text: shortName } = truncateText(ed2k.name, 78)
    const sizeSuffix = ed2k.sizeText ? `（${ed2k.sizeText}）` : ""
    return {
      label: "离线链接",
      summary: `${shortName}${sizeSuffix}`,
      hasRawDetail: true,
    }
  }

  const magnet = parseMagnetLine(single)
  if (magnet) {
    const { text: shortName } = truncateText(magnet, 78)
    return {
      label: "磁力链接",
      summary: shortName,
      hasRawDetail: true,
    }
  }

  const { text, truncated } = truncateText(single, MAX_INLINE_PATH_LEN)
  return {
    label: "远端",
    summary: text,
    hasRawDetail: truncated,
  }
}

function pad2(n: number): string {
  return String(n).padStart(2, "0")
}

function formatEpisodeRanges(refs: WantedUnitRef[]): string {
  if (refs.length === 0) return ""
  const movies = refs.filter(r => r.kind === "movie" || (r.season_number === 0 && r.episode_number === 0))
  const episodes = refs
    .filter(r => !(r.kind === "movie" || (r.season_number === 0 && r.episode_number === 0)))
    .sort((a, b) => a.season_number - b.season_number || a.episode_number - b.episode_number)

  const parts: string[] = []
  if (movies.length > 0) {
    parts.push("电影")
  }

  const bySeason = new Map<number, number[]>()
  for (const ep of episodes) {
    const arr = bySeason.get(ep.season_number) || []
    if (arr.length === 0 || arr[arr.length - 1] !== ep.episode_number) {
      arr.push(ep.episode_number)
    }
    bySeason.set(ep.season_number, arr)
  }

  for (const [season, epNums] of bySeason.entries()) {
    const ranges: string[] = []
    let start = epNums[0]
    let prev = epNums[0]
    const pushRange = (a: number, b: number) => {
      const prefix = season > 0 ? `S${pad2(season)}` : ""
      if (a === b) {
        ranges.push(`${prefix}E${pad2(a)}`)
      } else {
        ranges.push(`${prefix}E${pad2(a)}–E${pad2(b)}`)
      }
    }
    for (let i = 1; i < epNums.length; i++) {
      if (epNums[i] === prev + 1) {
        prev = epNums[i]
      } else {
        pushRange(start, prev)
        start = epNums[i]
        prev = epNums[i]
      }
    }
    pushRange(start, prev)

    if (ranges.length <= 3) {
      parts.push(epNums.length > 1 ? `${ranges.join(", ")}（${epNums.length} 集）` : ranges[0])
    } else {
      parts.push(`${ranges.slice(0, 2).join(", ")} 等 ${epNums.length} 集`)
    }
  }

  return parts.join(" · ")
}

export function formatAttemptUnits(
  unitsJson: string,
  wantedMap?: ReadonlyMap<number, WantedUnitRef>,
): string {
  if (!unitsJson) return ""
  try {
    const parsed: unknown = JSON.parse(unitsJson)
    if (!Array.isArray(parsed) || parsed.length === 0) return ""

    const numericIds: number[] = []
    const textLabels: string[] = []

    for (const u of parsed) {
      if (typeof u === "number" && Number.isFinite(u)) {
        numericIds.push(u)
      } else if (typeof u === "string" && u.trim()) {
        textLabels.push(u.trim())
      } else if (u && typeof u === "object") {
        const obj = u as Record<string, unknown>
        const s = Number(obj.season_number ?? obj.season ?? 0)
        const e = Number(obj.episode_number ?? obj.episode ?? 0)
        if (s > 0 && e > 0) textLabels.push(`S${pad2(s)}E${pad2(e)}`)
        else if (e > 0) textLabels.push(`E${pad2(e)}`)
      }
    }

    if (numericIds.length > 0) {
      if (wantedMap && wantedMap.size > 0) {
        const matched: WantedUnitRef[] = []
        for (const id of numericIds) {
          const ref = wantedMap.get(id)
          if (ref) matched.push(ref)
        }
        if (matched.length > 0) {
          return formatEpisodeRanges(matched)
        }
      }
      return `${numericIds.length} 个单元`
    }

    return textLabels.join(", ")
  } catch {
    return ""
  }
}

export function attemptStatusMeta(
  status: string,
  blacklisted: boolean,
): { label: string; variant: AttemptStatusVariant } {
  if (blacklisted) return { label: "已拉黑", variant: "destructive" }
  switch (status) {
    case "imported":
      return { label: "已导入", variant: "success" }
    case "succeeded":
    case "completed":
    case "fulfilled":
      return { label: "已成功", variant: "success" }
    case "failed":
    case "error":
    case "stalled":
      return { label: status === "stalled" ? "卡死" : "失败", variant: "destructive" }
    case "submitting":
      return { label: "提交中", variant: "blue" }
    case "active":
      return { label: "进行中", variant: "blue" }
    case "downloading":
      return { label: "下载中", variant: "blue" }
    case "uploading":
      return { label: "上传中", variant: "blue" }
    case "organizing":
      return { label: "整理中", variant: "blue" }
    case "trial":
      return { label: "试用测速", variant: "blue" }
    case "replacement_pending":
      return { label: "待替换", variant: "warning" }
    case "cleanup_pending":
      return { label: "待清理", variant: "warning" }
    case "retained":
      return { label: "已保留做种", variant: "default" }
    case "superseded":
      return { label: "已被替换", variant: "default" }
    case "cancelled":
    case "canceled":
      return { label: "已取消", variant: "default" }
    default:
      return { label: status || "处理中", variant: "default" }
  }
}
