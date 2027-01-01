const NUMERIC_UID_RE = /^\d{1,20}$/

/**
 * Normalize a 115 user ID into a strict numeric string suitable for same-origin
 * avatar proxy routes (`/api/115/avatar/{uid}`).
 */
export function normalize115Uid(uid?: string | number | null): string {
  if (uid === undefined || uid === null) return ""
  const trimmed = String(uid).trim()
  return NUMERIC_UID_RE.test(trimmed) ? trimmed : ""
}

/**
 * Resolve a 115 account `face` value into a CSP-safe same-origin path or `data:image/` URI.
 *
 * - Preserves `data:image/...` URIs and backend-issued `/api/115/avatar/...` paths.
 * - Transparently upgrades legacy cached external `http(s)://` or `//` URLs (such as
 *   `photo.115.com` or WeChat `thirdwx.qlogo.cn` stored in `localStorage`) to the
 *   same-origin `/api/115/avatar/{uid}` proxy when a valid numeric `uid` is known.
 * - Never returns raw external URLs that would be blocked by Lux's strict `img-src` CSP.
 */
export function resolve115AvatarPath(
  face?: string | null,
  uid?: string | number | null,
): string | null {
  const raw = typeof face === "string" ? face.trim() : ""
  if (!raw) return null

  if (raw.startsWith("data:image/")) {
    return raw
  }

  if (raw.startsWith("/api/115/avatar/") || raw.startsWith("/api/hex/115/avatar/")) {
    return raw
  }

  if (raw.startsWith("https://") || raw.startsWith("http://") || raw.startsWith("//")) {
    const cleanUid = normalize115Uid(uid)
    if (cleanUid) {
      return `/api/115/avatar/${cleanUid}`
    }
    return null
  }

  return null
}
