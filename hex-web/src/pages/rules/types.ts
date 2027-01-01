export interface CategoryRule {
  name: string
  folder: string
  enabled: boolean
  genre_ids: string
  exclude_genre_ids: string
  original_language: string
  exclude_original_language: string
  origin_country: string
  exclude_origin_country: string
  year: string
  vote_average_min: string
  vote_average_max: string
  resolution: string
  hdr: string
  release_type: string
  keywords: string
}

export type NamingMode = "fields" | "template"
export type SeasonDirFormat = "season" | "season_pad" | "s_pad"
export type TmdbIdFormat = "tmdb" | "tmdbid" | "bracket"

export interface NamingPolicyConfig {
  mode: NamingMode
  separator: string
  season_dir_format: SeasonDirFormat
  include_tmdb_id: boolean
  tmdb_id_format: TmdbIdFormat
  include_original_title: boolean
  tv_filename_include_year: boolean
  extras_dir_name: string
  movie_fields: string[]
  tv_fields: string[]
  movie_template: string
  tv_template: string
  tv_extra_template: string
}

export interface CategoryPreset {
  id: string
  label: string
  description: string
  movie: CategoryRule[]
  tv: CategoryRule[]
}

export interface NamingPreset {
  id: string
  label: string
  description: string
  naming: NamingPolicyConfig
}

export interface RulesPresetsResponse {
  ok: boolean
  category_presets: CategoryPreset[]
  naming_presets: NamingPreset[]
}

export interface CategoryRuleEval {
  index: number
  name: string
  folder: string
  enabled: boolean
  is_fallback: boolean
  matched: boolean
  reason: string
}

export interface TargetPathPlan {
  category: string
  target_dir: string
  target_name: string
  target_path: string
  is_extra: boolean
}

export interface PreviewParsedMedia {
  title?: string
  year?: number | null
  season?: number | null
  episode?: number | null
  episode_end?: number | null
  resolution?: string
  source?: string
  release_type?: string
  hdr?: string
  video_codec?: string
  audio_codec?: string
  audio_channels?: string
  audio_language?: string
  subtitle?: string
  release_group?: string
  color_depth?: string
  frame_rate?: string
  edition?: string
}

export interface RulesPreviewResponse {
  ok: boolean
  media_type: "movie" | "tv"
  parsed: PreviewParsedMedia
  matched_category: {
    rule_name: string
    folder: string
    is_fallback: boolean
    reason: string
  } | null
  trace: CategoryRuleEval[]
  plan: TargetPathPlan
}

export const defaultNamingPolicy: NamingPolicyConfig = {
  mode: "fields",
  separator: " - ",
  season_dir_format: "season",
  include_tmdb_id: false,
  tmdb_id_format: "tmdb",
  include_original_title: false,
  tv_filename_include_year: false,
  extras_dir_name: "extras",
  movie_fields: ["quality", "video_codec"],
  tv_fields: ["quality", "video_codec"],
  movie_template: "",
  tv_template: "",
  tv_extra_template: "",
}

export function createEmptyCategoryRule(name = "新分类规则"): CategoryRule {
  return {
    name,
    folder: "",
    enabled: true,
    genre_ids: "",
    exclude_genre_ids: "",
    original_language: "",
    exclude_original_language: "",
    origin_country: "",
    exclude_origin_country: "",
    year: "",
    vote_average_min: "",
    vote_average_max: "",
    resolution: "",
    hdr: "",
    release_type: "",
    keywords: "",
  }
}

function asRecord(v: unknown): Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v) ? (v as Record<string, unknown>) : {}
}

function asStr(v: unknown): string {
  if (typeof v === "string") return v
  if (typeof v === "number" && Number.isFinite(v)) return String(v)
  return ""
}

export function normalizeCategoryRule(raw: unknown, fallbackName = ""): CategoryRule {
  const obj = asRecord(raw)
  const name = asStr(obj.name).trim() || fallbackName.trim()
  return {
    name,
    folder: asStr(obj.folder),
    enabled: typeof obj.enabled === "boolean" ? obj.enabled : true,
    genre_ids: asStr(obj.genre_ids),
    exclude_genre_ids: asStr(obj.exclude_genre_ids),
    original_language: asStr(obj.original_language),
    exclude_original_language: asStr(obj.exclude_original_language),
    origin_country: asStr(obj.origin_country),
    exclude_origin_country: asStr(obj.exclude_origin_country),
    year: asStr(obj.year),
    vote_average_min: asStr(obj.vote_average_min),
    vote_average_max: asStr(obj.vote_average_max),
    resolution: asStr(obj.resolution),
    hdr: asStr(obj.hdr),
    release_type: asStr(obj.release_type),
    keywords: asStr(obj.keywords),
  }
}

/**
 * Accepts both ordered array (from `/api/organizer/rules/presets` or saved arrays)
 * and ordered mapping (from `/api/config` YAML/JSON object).
 */
export function parseCategoryPolicy(raw: unknown): CategoryRule[] {
  if (Array.isArray(raw)) {
    return raw
      .map(item => normalizeCategoryRule(item))
      .filter(rule => rule.name.length > 0)
  }
  const map = asRecord(raw)
  return Object.entries(map)
    .map(([key, body]) => normalizeCategoryRule(body, key))
    .filter(rule => rule.name.length > 0)
}

/**
 * Serializes category rules as an ordered array of objects, which `CategoryPolicyConfig`'s
 * custom deserializer (`visit_seq`) preserves verbatim without JS object key reordering quirks.
 */
export function serializeCategoryPolicy(rules: CategoryRule[]): Record<string, unknown>[] {
  return rules
    .map(rule => {
      const name = rule.name.trim()
      if (!name) return null
      const out: Record<string, unknown> = { name }
      if (rule.folder.trim() && rule.folder.trim() !== name) out.folder = rule.folder.trim()
      if (!rule.enabled) out.enabled = false
      if (rule.genre_ids.trim()) out.genre_ids = rule.genre_ids.trim()
      if (rule.exclude_genre_ids.trim()) out.exclude_genre_ids = rule.exclude_genre_ids.trim()
      if (rule.original_language.trim()) out.original_language = rule.original_language.trim()
      if (rule.exclude_original_language.trim()) out.exclude_original_language = rule.exclude_original_language.trim()
      if (rule.origin_country.trim()) out.origin_country = rule.origin_country.trim()
      if (rule.exclude_origin_country.trim()) out.exclude_origin_country = rule.exclude_origin_country.trim()
      if (rule.year.trim()) out.year = rule.year.trim()
      if (rule.vote_average_min.trim()) out.vote_average_min = rule.vote_average_min.trim()
      if (rule.vote_average_max.trim()) out.vote_average_max = rule.vote_average_max.trim()
      if (rule.resolution.trim()) out.resolution = rule.resolution.trim()
      if (rule.hdr.trim()) out.hdr = rule.hdr.trim()
      if (rule.release_type.trim()) out.release_type = rule.release_type.trim()
      if (rule.keywords.trim()) out.keywords = rule.keywords.trim()
      return out
    })
    .filter((item): item is Record<string, unknown> => item !== null)
}

export function normalizeNamingPolicy(raw: unknown): NamingPolicyConfig {
  const obj = asRecord(raw)
  const mode: NamingMode = asStr(obj.mode).toLowerCase() === "template" ? "template" : "fields"
  const rawSeason = asStr(obj.season_dir_format).toLowerCase()
  const season_dir_format: SeasonDirFormat =
    rawSeason === "season_pad" || rawSeason === "s_pad" ? rawSeason : "season"
  const rawTmdbFmt = asStr(obj.tmdb_id_format).toLowerCase()
  const tmdb_id_format: TmdbIdFormat =
    rawTmdbFmt === "tmdbid" || rawTmdbFmt === "bracket" ? rawTmdbFmt : "tmdb"

  const movie_fields = Array.isArray(obj.movie_fields)
    ? obj.movie_fields.filter((f): f is string => typeof f === "string" && f.trim().length > 0)
    : [...defaultNamingPolicy.movie_fields]
  const tv_fields = Array.isArray(obj.tv_fields)
    ? obj.tv_fields.filter((f): f is string => typeof f === "string" && f.trim().length > 0)
    : [...defaultNamingPolicy.tv_fields]

  return {
    mode,
    separator: typeof obj.separator === "string" && obj.separator.length > 0 ? obj.separator : defaultNamingPolicy.separator,
    season_dir_format,
    include_tmdb_id: Boolean(obj.include_tmdb_id),
    tmdb_id_format,
    include_original_title: Boolean(obj.include_original_title),
    tv_filename_include_year: Boolean(obj.tv_filename_include_year),
    extras_dir_name: asStr(obj.extras_dir_name).trim() || defaultNamingPolicy.extras_dir_name,
    movie_fields,
    tv_fields,
    movie_template: asStr(obj.movie_template),
    tv_template: asStr(obj.tv_template),
    tv_extra_template: asStr(obj.tv_extra_template),
  }
}

export function isCatchAllRule(rule: CategoryRule): boolean {
  return !(
    rule.genre_ids.trim() ||
    rule.exclude_genre_ids.trim() ||
    rule.original_language.trim() ||
    rule.exclude_original_language.trim() ||
    rule.origin_country.trim() ||
    rule.exclude_origin_country.trim() ||
    rule.year.trim() ||
    rule.vote_average_min.trim() ||
    rule.vote_average_max.trim() ||
    rule.resolution.trim() ||
    rule.hdr.trim() ||
    rule.release_type.trim() ||
    rule.keywords.trim()
  )
}
