export interface LogEntry {
  id?: number
  time: string
  level: string
  category: string
  message: string
  metadata?: string
}

export interface LogResponse {
  entries: LogEntry[]
  total: number
  page: number
  total_pages: number
  latest_id?: number
  truncated?: boolean
  level_counts?: Record<string, number>
}

export type LogSortOrder = "newest" | "oldest"
export type LogDensity = "compact" | "comfortable"

export interface StructuredField {
  key: string
  label: string
  value: string
  mono?: boolean
}

export interface HexlogFact {
  label: string
  value: string
  mono?: boolean
}

export interface HexlogEvidenceGroup {
  title: string
  items: HexlogFact[]
}

export interface HexlogPathFlow {
  from?: string
  to?: string
  label?: string
}

export interface HexlogMetric {
  label: string
  value: string
  tone?: "good" | "warn" | "bad" | "neutral" | string
}

export interface HexlogFileDetail {
  name?: string
  from?: string
  to?: string
  size?: string
  size_bytes?: number
  file_id?: string
  pickcode?: string
  sha1?: string
  status?: string
  reason?: string
}

export interface HexlogPayload {
  schema: "hexgate.log.v1"
  action?: string
  duration?: string
  flow?: HexlogPathFlow
  metrics?: HexlogMetric[]
  evidence?: HexlogEvidenceGroup[]
  files?: HexlogFileDetail[]
  total_files?: number
}

export interface InlinePill {
  label: string
  value: string
  tone?: "good" | "warn" | "bad" | "neutral"
  mono?: boolean
}

export interface ParsedLogMessage {
  summary: string
  fields: StructuredField[]
  inlineFields: StructuredField[]
  raw: string
}

export interface LogViewModel {
  isHexlog: boolean
  summary: string
  action?: string
  duration?: string
  flow?: HexlogPathFlow
  metrics: HexlogMetric[]
  evidence: HexlogEvidenceGroup[]
  files: HexlogFileDetail[]
  totalFiles: number
  legacyFields: StructuredField[]
  inlinePills: InlinePill[]
  evidenceCount: number
  hasRawMetadata: boolean
  readonly rawMetadata: string
}

export const HEXLOG_SCHEMA = "hexgate.log.v1"
export const LOG_PAGE_SIZE = 50
export const DEFAULT_LOG_SEARCH_DAYS = "7"

export const LOG_SEARCH_WINDOWS = [
  { value: "1", label: "近 1 天" },
  { value: "7", label: "近 7 天" },
  { value: "30", label: "近 30 天" },
] as const

export type LogDomainChannelId = "all" | "pipeline" | "subscription" | "emby" | "storage" | "system"

export interface LogDomainChannel {
  id: LogDomainChannelId
  label: string
  categories: string[]
}

export const LOG_DOMAIN_CHANNELS: LogDomainChannel[] = [
  { id: "all", label: "全部动态", categories: [] },
  { id: "pipeline", label: "媒体管线", categories: ["organizer", "strm", "upload", "download", "file"] },
  { id: "subscription", label: "订阅追踪", categories: ["subscription"] },
  { id: "emby", label: "播放与风控", categories: ["emby", "playback", "ban", "user"] },
  { id: "storage", label: "存储与 115", categories: ["115", "hexpool"] },
  { id: "system", label: "系统运维", categories: ["system", "cron", "caddy", "proxy", "wechatwork"] },
]

export const EMBEDDED_HIDDEN_LOG_CATEGORIES = new Set(["caddy", "emby"])

export function getLogDomainChannels(embeddedInLux = false): LogDomainChannel[] {
  if (!embeddedInLux) return LOG_DOMAIN_CHANNELS
  return LOG_DOMAIN_CHANNELS.map(ch => ({
    ...ch,
    categories: ch.categories.filter(cat => !EMBEDDED_HIDDEN_LOG_CATEGORIES.has(cat)),
  }))
}

export function resolveChannelCategoryQuery(
  channelId: LogDomainChannelId,
  subCategory: string,
  embeddedInLux = false,
): string {
  const normalizedSub = subCategory ? normalizeCategory(subCategory) : ""
  if (normalizedSub) return normalizedSub
  const channel = getLogDomainChannels(embeddedInLux).find(c => c.id === channelId)
  if (!channel || channel.categories.length === 0) return ""
  return channel.categories.join(",")
}

export function formatClockTime(timeStr: string): string {
  const t = new Date(timeStr)
  if (Number.isNaN(t.getTime())) return timeStr
  return `${pad2(t.getHours())}:${pad2(t.getMinutes())}:${pad2(t.getSeconds())}`
}

export function formatDayGroupKey(timeStr: string): string {
  const t = new Date(timeStr)
  if (Number.isNaN(t.getTime())) return "unknown"
  return `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())}`
}

export function formatDayGroupLabel(timeStr: string, now: Date = new Date()): string {
  const t = new Date(timeStr)
  if (Number.isNaN(t.getTime())) return "更早"
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime()
  const startOfEntry = new Date(t.getFullYear(), t.getMonth(), t.getDate()).getTime()
  const diffDays = Math.round((startOfToday - startOfEntry) / 86400000)
  if (diffDays === 0) return "今天"
  if (diffDays === 1) return "昨天"
  if (t.getFullYear() === now.getFullYear()) {
    return `${t.getMonth() + 1} 月 ${t.getDate()} 日`
  }
  return `${t.getFullYear()} 年 ${t.getMonth() + 1} 月 ${t.getDate()} 日`
}

export interface LogDayGroup {
  key: string
  label: string
  entries: LogEntry[]
}

export function groupEntriesByDay(entries: LogEntry[], now: Date = new Date()): LogDayGroup[] {
  const groups: LogDayGroup[] = []
  for (const entry of entries) {
    const key = formatDayGroupKey(entry.time)
    const last = groups[groups.length - 1]
    if (last && last.key === key) {
      last.entries.push(entry)
    } else {
      groups.push({
        key,
        label: formatDayGroupLabel(entry.time, now),
        entries: [entry],
      })
    }
  }
  return groups
}

export function formatShortPathFlow(flow?: HexlogPathFlow): string {
  if (!flow) return ""
  const fromLeaf = pathLeaf(flow.from)
  const toLeaf = pathLeaf(flow.to)
  if (fromLeaf && toLeaf && fromLeaf !== toLeaf) {
    return `${fromLeaf} ➔ ${toLeaf}`
  }
  return toLeaf || fromLeaf
}

export const categoryConfig: Record<string, { label: string; color: string }> = {
  system: { label: "系统", color: "bg-info/12 text-info border-info/20" },
  "115": { label: "115", color: "bg-rose-500/12 text-rose-500 border-rose-500/20" },
  playback: { label: "播放", color: "bg-purple-500/12 text-purple-500 border-purple-500/20" },
  strm: { label: "STRM", color: "bg-slate-500/12 text-foreground/85 border-border" },
  organizer: { label: "整理", color: "bg-violet-500/12 text-violet-500 border-violet-500/20" },
  subscription: { label: "订阅", color: "bg-teal-500/12 text-teal-500 border-teal-500/20" },
  emby: { label: "Emby", color: "bg-emerald-500/12 text-emerald-500 border-emerald-500/20" },
  upload: { label: "上传", color: "bg-cyan-500/12 text-cyan-500 border-cyan-500/20" },
  download: { label: "下载", color: "bg-green-500/12 text-green-500 border-green-500/20" },
  file: { label: "文件", color: "bg-amber-500/12 text-amber-500 border-amber-500/20" },
  ban: { label: "风控", color: "bg-red-500/12 text-red-500 border-red-500/20" },
  user: { label: "用户", color: "bg-sky-500/12 text-sky-500 border-sky-500/20" },
  wechatwork: { label: "企微", color: "bg-blue-500/12 text-blue-500 border-blue-500/20" },
  hexpool: { label: "HexPool", color: "bg-indigo-500/12 text-indigo-500 border-indigo-500/20" },
  caddy: { label: "Caddy", color: "bg-lime-500/12 text-lime-600 dark:text-lime-400 border-lime-500/20" },
  cron: { label: "定时", color: "bg-pink-500/12 text-pink-500 border-pink-500/20" },
  proxy: { label: "代理", color: "bg-fuchsia-500/12 text-fuchsia-500 border-fuchsia-500/20" },
  other: { label: "其他", color: "bg-muted/70 text-muted-foreground border-border" },
}

const fallbackCategoryColors = [
  "bg-violet-500/12 text-violet-500 border-violet-500/20",
  "bg-sky-500/12 text-sky-500 border-sky-500/20",
  "bg-teal-500/12 text-teal-500 border-teal-500/20",
  "bg-amber-500/12 text-amber-500 border-amber-500/20",
  "bg-rose-500/12 text-rose-500 border-rose-500/20",
  "bg-indigo-500/12 text-indigo-500 border-indigo-500/20",
]

export function normalizeLogLevel(level: string): "info" | "success" | "warn" | "error" {
  switch ((level || "").trim().toLowerCase()) {
    case "warning":
    case "warn":
      return "warn"
    case "error":
    case "err":
      return "error"
    case "success":
    case "ok":
      return "success"
    default:
      return "info"
  }
}

export function normalizeCategory(cat: string): string {
  const key = (cat || "").trim().toLowerCase()
  return key || "other"
}

export function getCategoryStyle(cat: string): { key: string; label: string; color: string } {
  const normalized = normalizeCategory(cat)
  if (categoryConfig[normalized]) {
    return { key: normalized, ...categoryConfig[normalized] }
  }
  let hash = 0
  for (let i = 0; i < normalized.length; i++) {
    hash = ((hash << 5) - hash + normalized.charCodeAt(i)) | 0
  }
  return {
    key: normalized,
    label: normalized,
    color: fallbackCategoryColors[Math.abs(hash) % fallbackCategoryColors.length],
  }
}

const hiddenStructuredKeys = new Set(["用户ID"])

const fieldPriority: Record<string, number> = {
  "错误": 1,
  "原因": 1,
  "问题": 1,
  "资源": 2,
  "文件": 2,
  "目录": 2,
  "用户": 3,
  "Emby用户": 3,
  "用户组": 3,
  "企微用户": 3,
  "账号": 4,
  "115账号": 4,
  "存储账号": 4,
  "用户名": 4,
  "驱动": 5,
  "应用": 5,
  "任务": 6,
  "整理任务": 6,
  "STRM任务": 6,
  "记录": 6,
  "流水线": 6,
  "阶段": 7,
  "方向": 7,
  "方式": 7,
  "模式": 7,
  "结果": 8,
  "进度": 8,
  "时长": 9,
  "耗时": 9,
  "会话": 10,
  "计划": 10,
  "数量": 11,
  "IP": 11,
  "位置": 12,
  "设备": 13,
  "客户端": 14,
  "成功": 15,
  "失败": 16,
  "路径": 30,
  "原路径": 30,
  "新路径": 31,
  "源文件": 30,
  "目标文件": 31,
  "来源": 31,
  "目标": 32,
  "保存目录": 32,
  "本地": 32,
  "远程": 33,
  "输出": 34,
  "STRM": 35,
}

const fieldLabelMap: Record<string, string> = {
  "Emby用户": "用户",
  "115账号": "账号",
  "存储账号": "账号",
  "file_id": "文件ID",
  "item": "媒体ID",
  "Session": "会话ID",
}

function fieldOrderRank(key: string): number {
  return fieldPriority[key] ?? 20
}

export function parseLogMessage(message: string): ParsedLogMessage {
  const raw = (message || "").trim()
  if (!raw.includes(" | ")) {
    return { summary: raw, fields: [], inlineFields: [], raw }
  }

  const parts = raw.split(" | ").map(p => p.trim()).filter(Boolean)
  if (parts.length < 2) {
    return { summary: raw, fields: [], inlineFields: [], raw }
  }

  const summary = parts[0]
  const fields: StructuredField[] = []
  let extraIdx = 0

  for (let i = 1; i < parts.length; i++) {
    const seg = parts[i]
    const eqIdx = seg.indexOf("=")
    if (eqIdx > 0) {
      const key = seg.slice(0, eqIdx).trim()
      const value = seg.slice(eqIdx + 1).trim()
      if (!key || !value) continue
      if (hiddenStructuredKeys.has(key)) continue
      fields.push({
        key,
        label: fieldLabelMap[key] || key,
        value,
      })
    } else {
      // 兼容历史上缺少 key= 的片段，避免整条结构化解析失败
      extraIdx += 1
      fields.push({
        key: extraIdx === 1 ? "详情" : `详情${extraIdx}`,
        label: extraIdx === 1 ? "详情" : `详情${extraIdx}`,
        value: seg,
      })
    }
  }

  const ordered = [...fields].sort((a, b) => fieldOrderRank(a.key) - fieldOrderRank(b.key))
  const inlineFields = ordered.slice(0, 3)

  return {
    summary,
    fields: ordered,
    inlineFields,
    raw,
  }
}

export function parseHexlogPayload(metadata?: string): HexlogPayload | null {
  const raw = (metadata || "").trim()
  if (!raw || !raw.startsWith("{")) return null
  try {
    const parsed = JSON.parse(raw) as Partial<HexlogPayload>
    if (parsed && parsed.schema === HEXLOG_SCHEMA) {
      return parsed as HexlogPayload
    }
    return null
  } catch {
    return null
  }
}

function normalizeTone(tone?: string): "good" | "warn" | "bad" | "neutral" {
  switch ((tone || "").trim().toLowerCase()) {
    case "good":
    case "success":
      return "good"
    case "warn":
    case "warning":
      return "warn"
    case "bad":
    case "error":
      return "bad"
    default:
      return "neutral"
  }
}

const logViewModelCache = new WeakMap<LogEntry, LogViewModel>()

function attachLazyRawMetadata(
  vm: Omit<LogViewModel, "rawMetadata">,
  raw: string,
  hasRawMetadata: boolean,
  hasParsed: boolean,
  parsed: unknown,
): LogViewModel {
  let cached: string | undefined
  Object.defineProperty(vm, "rawMetadata", {
    enumerable: true,
    configurable: true,
    get(): string {
      if (cached !== undefined) return cached
      if (!hasRawMetadata) {
        cached = ""
        return cached
      }
      if (hasParsed) {
        try {
          cached = JSON.stringify(parsed, null, 2)
          return cached
        } catch {
          cached = raw
          return cached
        }
      }
      cached = formatLogMetadata(raw)
      return cached
    },
  })
  return vm as LogViewModel
}

export function buildLogViewModel(entry: LogEntry): LogViewModel {
  const cached = logViewModelCache.get(entry)
  if (cached) return cached

  const raw = (entry.metadata || "").trim()
  const hasRawMetadata = Boolean(raw && raw !== "{}" && raw !== "null")
  let hasParsed = false
  let parsed: unknown
  let hex: HexlogPayload | null = null

  if (hasRawMetadata && raw.startsWith("{")) {
    try {
      parsed = JSON.parse(raw)
      hasParsed = true
      if (parsed && typeof parsed === "object" && (parsed as Partial<HexlogPayload>).schema === HEXLOG_SCHEMA) {
        hex = parsed as HexlogPayload
      }
    } catch {
      // 保留原始文本，按需展示
    }
  }

  let vm: LogViewModel
  if (hex) {
    const metrics = Array.isArray(hex.metrics) ? hex.metrics.filter(m => m?.label && m?.value) : []
    const evidence = Array.isArray(hex.evidence)
      ? hex.evidence
          .map(g => ({
            title: g?.title || "详情",
            items: Array.isArray(g?.items) ? g.items.filter(i => i?.label && i?.value) : [],
          }))
          .filter(g => g.items.length > 0)
      : []
    const files = Array.isArray(hex.files) ? hex.files : []
    const totalFiles = typeof hex.total_files === "number" && hex.total_files > files.length ? hex.total_files : files.length
    const flow = hex.flow && (hex.flow.from || hex.flow.to) ? hex.flow : undefined

    const inlinePills: InlinePill[] = []
    for (const m of metrics.slice(0, 2)) {
      inlinePills.push({
        label: m.label,
        value: m.value,
        tone: normalizeTone(m.tone),
        mono: true,
      })
    }
    if (hex.duration && !entry.message.includes(hex.duration) && inlinePills.length < 3) {
      inlinePills.push({
        label: "耗时",
        value: hex.duration,
        tone: "neutral",
        mono: true,
      })
    }
    if (inlinePills.length < 3) {
      const preferredLabels = ["任务", "存储", "存储驱动", "Emby 用户", "用户", "账号", "驱动", "流水线"]
      for (const targetLabel of preferredLabels) {
        if (inlinePills.length >= 3) break
        for (const group of evidence) {
          const hit = group.items.find(item => item.label === targetLabel)
          if (hit && !inlinePills.some(p => p.label === hit.label)) {
            inlinePills.push({
              label: hit.label,
              value: hit.value,
              mono: hit.mono,
              tone: "neutral",
            })
            break
          }
        }
      }
    }

    const factCount = evidence.reduce((acc, g) => acc + g.items.length, 0)
    const evidenceCount = factCount + files.length + (flow ? 1 : 0)

    vm = attachLazyRawMetadata(
      {
        isHexlog: true,
        summary: (entry.message || "").trim(),
        action: hex.action,
        duration: hex.duration,
        flow,
        metrics,
        evidence,
        files,
        totalFiles,
        legacyFields: [],
        inlinePills,
        evidenceCount,
        hasRawMetadata,
      },
      raw,
      hasRawMetadata,
      hasParsed,
      parsed,
    )
  } else {
    const parsedMessage = parseLogMessage(entry.message)
    vm = attachLazyRawMetadata(
      {
        isHexlog: false,
        summary: parsedMessage.summary,
        metrics: [],
        evidence: [],
        files: [],
        totalFiles: 0,
        legacyFields: parsedMessage.fields,
        inlinePills: parsedMessage.inlineFields.map(f => ({
          label: f.label,
          value: f.value,
          mono: true,
          tone: "neutral",
        })),
        evidenceCount: parsedMessage.fields.length,
        hasRawMetadata,
      },
      raw,
      hasRawMetadata,
      hasParsed,
      parsed,
    )
  }

  logViewModelCache.set(entry, vm)
  return vm
}

function pad2(n: number): string {
  return n < 10 ? `0${n}` : String(n)
}

export function formatLogTimestamp(timeStr: string, now: Date = new Date()): string {
  const t = new Date(timeStr)
  if (Number.isNaN(t.getTime())) return timeStr
  const hhmmss = `${pad2(t.getHours())}:${pad2(t.getMinutes())}:${pad2(t.getSeconds())}`
  const sameYear = t.getFullYear() === now.getFullYear()
  const sameDay = sameYear && t.getMonth() === now.getMonth() && t.getDate() === now.getDate()
  if (sameDay) {
    return hhmmss
  }
  const mmdd = `${pad2(t.getMonth() + 1)}-${pad2(t.getDate())}`
  if (sameYear) {
    return `${mmdd} ${hhmmss}`
  }
  return `${t.getFullYear()}-${mmdd} ${hhmmss}`
}

export function formatTimelineTimeDisplay(timeStr: string, nowMs: number = Date.now()): {
  clock: string
  title: string
} {
  const t = new Date(timeStr)
  const ts = t.getTime()
  if (Number.isNaN(ts)) {
    return { clock: timeStr, title: timeStr }
  }
  const hhmmss = `${pad2(t.getHours())}:${pad2(t.getMinutes())}:${pad2(t.getSeconds())}`
  const full = `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())} ${hhmmss}`
  const diff = Math.floor((nowMs - ts) / 1000)
  let rel: string
  if (diff < 5) rel = "刚刚"
  else if (diff < 60) rel = `${diff} 秒前`
  else if (diff < 3600) rel = `${Math.floor(diff / 60)} 分钟前`
  else if (diff < 86400) rel = `${Math.floor(diff / 3600)} 小时前`
  else {
    const days = Math.floor(diff / 86400)
    rel = days < 30 ? `${days} 天前` : `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())}`
  }
  return {
    clock: hhmmss,
    title: `${full} (${rel})`,
  }
}

export function formatFullTimestamp(timeStr: string): string {
  const t = new Date(timeStr)
  if (Number.isNaN(t.getTime())) return timeStr
  return `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())} ${pad2(t.getHours())}:${pad2(t.getMinutes())}:${pad2(t.getSeconds())}`
}

export function formatRelativeTime(timeStr: string, now: Date = new Date()): string {
  const t = new Date(timeStr)
  if (Number.isNaN(t.getTime())) return ""
  const diff = Math.floor((now.getTime() - t.getTime()) / 1000)
  if (diff < 0) return "刚刚"
  if (diff < 5) return "刚刚"
  if (diff < 60) return `${diff} 秒前`
  if (diff < 3600) return `${Math.floor(diff / 60)} 分钟前`
  if (diff < 86400) return `${Math.floor(diff / 3600)} 小时前`
  const days = Math.floor(diff / 86400)
  if (days < 30) return `${days} 天前`
  return `${t.getFullYear()}-${pad2(t.getMonth() + 1)}-${pad2(t.getDate())}`
}

function pathLeaf(p?: string): string {
  if (!p) return ""
  const clean = p.replace(/\\/g, "/").replace(/\/+$/, "")
  const idx = clean.lastIndexOf("/")
  return idx >= 0 ? clean.slice(idx + 1) : clean
}

export function formatEntryForCopy(entry: LogEntry): string {
  const ts = formatFullTimestamp(entry.time)
  const lvl = normalizeLogLevel(entry.level).toUpperCase()
  const catLabel = getCategoryStyle(entry.category).label
  const vm = buildLogViewModel(entry)

  const lines: string[] = [`◈ Lux · ${ts} · ${catLabel} [${lvl}]`, vm.summary]

  if (vm.isHexlog) {
    if (vm.files.length > 0) {
      const limit = Math.min(vm.files.length, 5)
      const items = vm.files.slice(0, limit).map(f => {
        let label = f.name || pathLeaf(f.to) || pathLeaf(f.from)
        if (f.size) label += `（${f.size}）`
        if (f.status && f.status !== "ok" && f.status !== "success") label += ` [${f.status}]`
        return label
      })
      const extra = vm.totalFiles > limit ? ` 等共 ${vm.totalFiles} 项` : ""
      lines.push(`  · 文件：${items.join("、")}${extra}`)
    }
    if (vm.flow && (vm.flow.from || vm.flow.to)) {
      const label = vm.flow.label || "路径"
      if (vm.flow.from && vm.flow.to) {
        lines.push(`  · ${label}：${vm.flow.from} ➔ ${vm.flow.to}`)
      } else {
        lines.push(`  · ${label}：${vm.flow.to || vm.flow.from}`)
      }
    }
    for (const group of vm.evidence) {
      const parts = group.items.map(i => `${i.label} ${i.value}`)
      if (parts.length > 0) {
        lines.push(`  · ${group.title}：${parts.join(" · ")}`)
      }
    }
    if (vm.metrics.length > 0) {
      lines.push(`  · 指标：${vm.metrics.map(m => `${m.label} ${m.value}`).join(" · ")}`)
    }
    return lines.join("\n")
  }

  if (vm.legacyFields.length > 0) {
    lines.push(`  · 明细：${vm.legacyFields.map(f => `${f.label} ${f.value}`).join(" · ")}`)
  }
  if (vm.rawMetadata) {
    lines.push(`  · 附加：\n${vm.rawMetadata}`)
  }
  return lines.join("\n")
}

export function formatLogMetadata(metadata?: string): string {
  const raw = (metadata || "").trim()
  if (!raw || raw === "{}" || raw === "null") return ""
  try {
    const parsed = JSON.parse(raw)
    return JSON.stringify(parsed, null, 2)
  } catch {
    return raw
  }
}

export interface HighlightSegment {
  text: string
  match: boolean
}

export function splitHighlightSegments(text: string, query: string): HighlightSegment[] {
  const needle = (query || "").trim()
  if (!needle || !text) {
    return [{ text, match: false }]
  }
  const lowerText = text.toLowerCase()
  const lowerNeedle = needle.toLowerCase()
  const segments: HighlightSegment[] = []
  let cursor = 0
  while (cursor < text.length) {
    const idx = lowerText.indexOf(lowerNeedle, cursor)
    if (idx === -1) {
      segments.push({ text: text.slice(cursor), match: false })
      break
    }
    if (idx > cursor) {
      segments.push({ text: text.slice(cursor, idx), match: false })
    }
    segments.push({ text: text.slice(idx, idx + needle.length), match: true })
    cursor = idx + needle.length
  }
  return segments.length > 0 ? segments : [{ text, match: false }]
}

export function orderEntriesForDisplay(entries: LogEntry[], order: LogSortOrder): LogEntry[] {
  if (order === "oldest") {
    return [...entries].reverse()
  }
  return entries
}

export function sameLogEntries(a: LogEntry[], b: LogEntry[]): boolean {
  if (a.length !== b.length) return false
  for (let i = 0; i < a.length; i++) {
    if (
      a[i].id !== b[i].id ||
      a[i].time !== b[i].time ||
      a[i].level !== b[i].level ||
      a[i].category !== b[i].category ||
      a[i].message !== b[i].message ||
      a[i].metadata !== b[i].metadata
    ) {
      return false
    }
  }
  return true
}

export function logFilterKey(
  level: string,
  category: string,
  search: string,
  page: number,
  paused: boolean,
  searchDays: string,
): string {
  return [level, category, search, String(page), paused ? "1" : "0", searchDays].join("\u0000")
}
