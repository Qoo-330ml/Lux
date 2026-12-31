const P115_QR_IMAGE_ORIGIN = "https://qrcodeapi.115.com/"

function asTrimmedString(value: unknown): string {
  return typeof value === "string" ? value.trim() : ""
}

function extractP115ScanUrl(raw: string): string {
  if (!raw.startsWith(P115_QR_IMAGE_ORIGIN)) return ""
  try {
    const parsed = new URL(raw)
    const uid = parsed.searchParams.get("uid")?.trim() || ""
    if (uid) return `https://115.com/scan/dg-${uid}`
  } catch {
    // Fall through if URL parsing fails.
  }
  return ""
}

export interface AuthQrPayloadLike {
  qrcode_png?: unknown
  qrcode_content?: unknown
  scan_url?: unknown
  qrcode_url?: unknown
  session_id?: unknown
  result?: {
    qrcode?: unknown
    uid?: unknown
  } | null
}

/**
 * Pick the preferred QR code source from a plugin auth-start response.
 *
 * Prefers pre-rendered `data:` images or raw QR content strings over external
 * `qrcodeapi.115.com` image URLs, which are blocked by strict `img-src` CSP
 * policies when loaded directly in `<img src>`.
 */
export function pickAuthQrRawValue(payload: AuthQrPayloadLike): string {
  const png = asTrimmedString(payload.qrcode_png)
  if (png.startsWith("data:")) return png

  const content =
    asTrimmedString(payload.qrcode_content) ||
    asTrimmedString(payload.scan_url) ||
    asTrimmedString(payload.result?.qrcode)
  if (content) return content

  const qrUrl = asTrimmedString(payload.qrcode_url)
  if (qrUrl) return qrUrl

  if (png) return png

  return ""
}

/**
 * Convert a QR content string (or legacy `qrcodeapi.115.com` image URL) into a
 * self-contained `data:image/png;base64,...` URI rendered locally via `qrcode`.
 */
export async function renderQrToDataUrl(raw: string, width = 300): Promise<string> {
  const trimmed = raw.trim()
  if (!trimmed) return ""
  if (trimmed.startsWith("data:")) return trimmed

  const encodeTarget = extractP115ScanUrl(trimmed) || trimmed
  const { default: QRCode } = await import("qrcode")
  return await QRCode.toDataURL(encodeTarget, { width, margin: 2 })
}
