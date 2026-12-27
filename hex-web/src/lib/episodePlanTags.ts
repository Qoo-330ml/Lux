export interface EpisodePlanTagSource {
  file_path: string
  target_path?: string
  source_season?: number
  source_episode?: number
  canonical_season?: number
  canonical_episode?: number
  selected?: boolean
  content_kind?: string
  episode_part_num?: number
  variant_label?: string
  air_date?: string
  archive_target?: string
  note?: string
}

export interface EpisodePlanDisplayMeta {
  partNum: number
  isExtras: boolean
  isPilot: boolean
  isSample: boolean
  variantLabel: string
  airDate: string
  isNeutralNote: boolean
}

export interface EpisodePlanCategorySummary {
  total: number
  mainCount: number
  partCount: number
  extrasCount: number
  selectedExtrasCount: number
  pilotOrDateCount: number
}

const PART_NOTE_RE = /Part\s*([1-9]\d?)/i
const EXTRAS_VARIANT_RE = /衍生内容（([^）]+)）/
const AIR_DATE_NOTE_RE = /日期期号（(\d{4}-\d{2}-\d{2})）/

export function resolveEpisodePlanDisplayMeta(row: EpisodePlanTagSource): EpisodePlanDisplayMeta {
  const note = (row.note || "").trim()
  const targetNorm = (row.target_path || "").replace(/\\/g, "/").toLowerCase()

  let partNum = row.episode_part_num && row.episode_part_num > 0 ? Math.floor(row.episode_part_num) : 0
  if (partNum <= 0) {
    const m = note.match(PART_NOTE_RE)
    if (m) partNum = Number(m[1]) || 0
  }

  const isExtras =
    row.archive_target === "extras" ||
    row.content_kind === "extra" ||
    targetNorm.includes("/extras/") ||
    targetNorm.startsWith("extras/") ||
    note.includes("extras")

  const isPilot =
    !isExtras &&
    (row.content_kind === "pilot" ||
      ((row.source_episode ?? 0) === 0 && note.includes("先导片")))

  const isSample =
    row.content_kind === "sample" ||
    note.includes("样片/预告")

  let variantLabel = (row.variant_label || "").trim()
  if (!variantLabel && isExtras) {
    const m = note.match(EXTRAS_VARIANT_RE)
    if (m) variantLabel = m[1].trim()
  }

  let airDate = (row.air_date || "").trim()
  if (!airDate) {
    const m = note.match(AIR_DATE_NOTE_RE)
    if (m) airDate = m[1]
  }

  const isNeutralNote = Boolean(
    isExtras ||
    partNum > 0 ||
    isPilot ||
    airDate
  )

  return {
    partNum,
    isExtras,
    isPilot,
    isSample,
    variantLabel,
    airDate,
    isNeutralNote,
  }
}

export function formatSEWithPart(season: number, episode: number, partNum?: number): string {
  const base =
    season <= 0 && episode <= 0
      ? "-"
      : `S${String(Math.max(0, season)).padStart(2, "0")}E${String(Math.max(0, episode)).padStart(2, "0")}`
  if (partNum && partNum > 0 && base !== "-") {
    return `${base} · P${partNum}`
  }
  return base
}

export function summarizeEpisodePlanRows<T extends EpisodePlanTagSource>(rows: T[]): EpisodePlanCategorySummary {
  let mainCount = 0
  let partCount = 0
  let extrasCount = 0
  let selectedExtrasCount = 0
  let pilotOrDateCount = 0

  for (const row of rows) {
    const meta = resolveEpisodePlanDisplayMeta(row)
    if (meta.isExtras) {
      extrasCount += 1
      if (row.selected) selectedExtrasCount += 1
    } else if (!meta.isSample) {
      mainCount += 1
      if (meta.partNum > 0) partCount += 1
      if (meta.isPilot || meta.airDate) pilotOrDateCount += 1
    }
  }

  return {
    total: rows.length,
    mainCount,
    partCount,
    extrasCount,
    selectedExtrasCount,
    pilotOrDateCount,
  }
}
