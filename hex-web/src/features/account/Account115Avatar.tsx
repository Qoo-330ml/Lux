import { useEffect, useState, type ReactNode } from "react"
import { apiFetch, apiUrl, isEmbeddedInLux } from "@/lib/utils"
import { resolve115AvatarPath } from "./avatarUtils"

type Account115AvatarProps = {
  face?: string | null
  uid?: string | number | null
  className: string
  fallback: ReactNode
}

/**
 * Renders a 115 account avatar through Lux/Hexgate's authenticated same-origin
 * avatar proxy so strict CSP (`img-src 'self' data: blob:`), mixed content, and
 * third-party CDN anti-hotlink headers never break the avatar image.
 *
 * - Embedded Lux mode uses `<img src="/api/hex/115/avatar/{uid}">` directly
 *   (authenticated automatically via `lux_session` cookie with native browser caching).
 * - Standalone Hexgate mode fetches via `apiFetch` (with Bearer token) into an
 *   ephemeral `blob:` URL revoked on unmount.
 * - Falls back cleanly to `fallback` if no avatar exists or loading fails.
 */
export default function Account115Avatar({
  face,
  uid,
  className,
  fallback,
}: Account115AvatarProps) {
  const proxyPath = resolve115AvatarPath(face, uid)
  const resolvedUrl = proxyPath
    ? (proxyPath.startsWith("data:") ? proxyPath : apiUrl(proxyPath))
    : null
  const directMode = Boolean(resolvedUrl && (resolvedUrl.startsWith("data:") || isEmbeddedInLux()))

  const [failed, setFailed] = useState(false)
  const [blobUrl, setBlobUrl] = useState<string | null>(null)

  useEffect(() => {
    setFailed(false)
    if (!resolvedUrl || directMode) {
      setBlobUrl(null)
      return
    }

    const controller = new AbortController()
    let createdUrl: string | null = null
    let active = true

    apiFetch(resolvedUrl, { signal: controller.signal })
      .then(async res => {
        if (!res.ok) throw new Error(`HTTP ${res.status}`)
        const ct = (res.headers.get("content-type") || "").toLowerCase()
        if (!ct.startsWith("image/")) throw new Error("non-image response")
        const blob = await res.blob()
        if (!active) return
        createdUrl = URL.createObjectURL(blob)
        setBlobUrl(createdUrl)
      })
      .catch(() => {
        if (active && !controller.signal.aborted) {
          setBlobUrl(null)
          setFailed(true)
        }
      })

    return () => {
      active = false
      controller.abort()
      if (createdUrl) {
        URL.revokeObjectURL(createdUrl)
      }
    }
  }, [resolvedUrl, directMode])

  const imgSrc = directMode ? resolvedUrl : blobUrl
  if (!imgSrc || failed) {
    return <>{fallback}</>
  }

  return (
    <img
      src={imgSrc}
      alt=""
      loading="lazy"
      decoding="async"
      referrerPolicy="no-referrer"
      onError={() => setFailed(true)}
      className={className}
    />
  )
}
