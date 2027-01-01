import { isEmbeddedBase } from "@/lib/utils"

const LUX_TMDB_IMAGE_PROXY_BASE = "/api/v1/discover/images/tmdb"
const DIRECT_TMDB_IMAGE_BASE = "https://image.tmdb.org/t/p"
const TMDB_IMAGE_URL_RE = /^https?:\/\/image\.tmdb\.org\/t\/p\/[^/]+\/([^/?#]+)$/i

export type TmdbPosterSize = "w185" | "w300" | "w342" | "w500" | "w780"

function tmdbImageBase(size: TmdbPosterSize): string {
  return isEmbeddedBase()
    ? `${LUX_TMDB_IMAGE_PROXY_BASE}/${size}`
    : `${DIRECT_TMDB_IMAGE_BASE}/${size}`
}

/** Compact TMDB poster base for small list/schedule/drawer thumbnails (<= 80px wide, crisp at 2x DPI). */
export const TMDB_THUMB_BASE = tmdbImageBase("w185")

/** Standard TMDB poster base for grid/card posters. */
export const TMDB_POSTER_BASE = tmdbImageBase("w342")

/**
 * Resolves a TMDB poster/backdrop path (or already-qualified URL) into a safe image src.
 * When running inside Lux, TMDB filenames are routed through Lux's outbound-proxy-aware,
 * disk-cached `/api/v1/discover/images/tmdb/{size}/{file}` endpoint so mobile/LAN browsers
 * do not need direct connectivity to `image.tmdb.org`.
 */
export function resolveTmdbPosterUrl(
  rawPath?: string | null,
  size: TmdbPosterSize = "w342",
): string | null {
  const trimmed = (rawPath ?? "").trim()
  if (!trimmed) return null

  if (trimmed.startsWith("/api/")) {
    return trimmed
  }

  const tmdbFullMatch = trimmed.match(TMDB_IMAGE_URL_RE)
  if (tmdbFullMatch?.[1]) {
    return `${tmdbImageBase(size)}/${tmdbFullMatch[1]}`
  }

  if (/^https?:\/\//i.test(trimmed)) {
    return trimmed
  }

  const cleanFile = trimmed.replace(/^\/+/, "")
  if (!cleanFile || cleanFile.includes("/") || cleanFile.includes("\\") || cleanFile.includes("..")) {
    return null
  }
  return `${tmdbImageBase(size)}/${cleanFile}`
}
