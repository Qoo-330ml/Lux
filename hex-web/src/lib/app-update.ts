const CHECK_INTERVAL_MS = 30_000
const RELOAD_KEY = "hexgate:app-update-reload"

function assetSignatureFromDocument(doc: Document) {
  const scripts = Array.from(doc.querySelectorAll<HTMLScriptElement>('script[type="module"][src]'))
    .map(item => new URL(item.src, window.location.origin).pathname)
  const styles = Array.from(doc.querySelectorAll<HTMLLinkElement>('link[rel="stylesheet"][href]'))
    .map(item => new URL(item.href, window.location.origin).pathname)
  return [...scripts, ...styles].sort().join("|")
}

async function fetchLatestAssetSignature() {
  const res = await fetch(import.meta.env.BASE_URL || "/", {
    cache: "no-store",
    headers: { "Cache-Control": "no-cache" },
  })
  if (!res.ok) return ""
  const html = await res.text()
  return assetSignatureFromDocument(new DOMParser().parseFromString(html, "text/html"))
}

export function installAppUpdateChecker() {
  if (import.meta.env.DEV) return

  const currentSignature = assetSignatureFromDocument(document)
  if (!currentSignature) return

  let checking = false
  let lastCheckedAt = 0

  const checkForUpdate = async (force = false) => {
    const now = Date.now()
    if (checking || (!force && now - lastCheckedAt < CHECK_INTERVAL_MS)) return
    checking = true
    lastCheckedAt = now

    try {
      const latestSignature = await fetchLatestAssetSignature()
      if (!latestSignature || latestSignature === currentSignature) {
        sessionStorage.removeItem(RELOAD_KEY)
        return
      }
      if (sessionStorage.getItem(RELOAD_KEY) === latestSignature) return
      sessionStorage.setItem(RELOAD_KEY, latestSignature)
      window.location.reload()
    } catch {
      // Ignore transient network errors; the next visibility/focus event will retry.
    } finally {
      checking = false
    }
  }

  window.addEventListener("pageshow", event => checkForUpdate(event.persisted))
  window.addEventListener("focus", () => checkForUpdate())
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") checkForUpdate()
  })

  window.setTimeout(() => checkForUpdate(true), 3000)
}
