import { clsx, type ClassValue } from "clsx"
import { twMerge } from "tailwind-merge"
import { normalizeUiTheme, type ThemeMode, type UiTheme } from "./primitives.ts"

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

export function safeHttpUrl(raw?: string | null): string | null {
  if (!raw) return null
  const trimmed = raw.trim()
  if (!trimmed) return null
  try {
    const url = new URL(trimmed)
    if (url.protocol === "http:" || url.protocol === "https:") {
      return url.href
    }
    return null
  } catch {
    return null
  }
}

const TOKEN_KEY = "hexgate_token"
const THEME_KEY = "hexgate_theme"
const UI_THEME_KEY = "hexgate_ui_theme"
const LUX_ACCOUNT_SETTINGS_PREFIX = "lux.account.settings"
const CONFIG_REVISION_HEADER = "X-Hexgate-Config-Revision"
export const CONFIG_CONFLICT_EVENT = "hexgate:config-conflict"

let latestConfigRevision: string | null = null
let embeddedInLuxRuntime: boolean | null = null

export interface EmbeddedSessionInfo {
  authenticated: boolean
  embeddedInLux: boolean
  user?: string
  username?: string
  role?: string
}

let embeddedSessionPromise: Promise<EmbeddedSessionInfo> | null = null

export function isUnifiedLuxSpa(): boolean {
  const env = (import.meta as { env?: Record<string, string | undefined> }).env
  return env?.VITE_LUX_EMBEDDED_HEX === "1"
}

export function appBasePath(): string {
  if (isUnifiedLuxSpa()) return ""
  const env = (import.meta as { env?: Record<string, string | undefined> }).env
  const raw = (env?.BASE_URL || "/").trim()
  if (!raw || raw === "/") return ""
  const withLeading = raw.startsWith("/") ? raw : `/${raw}`
  return withLeading.replace(/\/+$/, "")
}

export function isEmbeddedBase(): boolean {
  return isUnifiedLuxSpa() || appBasePath().length > 0
}

export function isEmbeddedInLux(): boolean {
  return embeddedInLuxRuntime ?? isEmbeddedBase()
}

export function hexRoute(path: string): string {
  if (!isUnifiedLuxSpa()) return path
  const [pathnameRaw, queryPart] = path.split("?", 2)
  const pathname = pathnameRaw.replace(/\/+$/, "") || "/"
  const params = new URLSearchParams(queryPart ?? "")
  const withQuery = (target: string, extra?: Record<string, string>) => {
    const merged = new URLSearchParams(params)
    if (extra) {
      for (const [k, v] of Object.entries(extra)) {
        merged.set(k, v)
      }
    }
    const qs = merged.toString()
    return qs ? `${target}?${qs}` : target
  }

  if (pathname === "/") return withQuery("/admin")
  if (pathname.startsWith("/invite/")) return withQuery(pathname)
  if (pathname === "/discover" || pathname === "/subscriptions") {
    const t = params.get("tab")
    if (t === "candidates" || t === "strategy" || t === "sources" || t === "hexpool") {
      return withQuery("/admin/sources", { tab: t })
    }
    return withQuery("/admin/discover")
  }
  if (pathname === "/storage" || pathname === "/account") {
    const t = params.get("tab")
    if (t === "storages" || t === "files") {
      return withQuery("/admin/cloud", { tab: t })
    }
    return withQuery("/admin/cloud")
  }
  if (pathname === "/files") return withQuery("/admin/cloud", { tab: "files" })
  if (pathname === "/pipeline") {
    const t = params.get("tab")
    return withQuery("/admin/cloud", { tab: t === "organizer" || t === "upload" ? t : "strm" })
  }
  if (pathname === "/rules") return withQuery("/admin/rules")
  if (pathname === "/playback/strm") return withQuery("/admin/cloud", { tab: "strm" })
  if (pathname === "/files/organizer") return withQuery("/admin/cloud", { tab: "organizer" })
  if (pathname === "/upload") return withQuery("/admin/cloud", { tab: "upload" })
  if (pathname === "/downloaders") {
    const t = params.get("tab")
    const next = new URLSearchParams(params)
    next.set("tab", "downloaders")
    if (t === "config") next.set("dlTab", "config")
    const qs = next.toString()
    return qs ? `/admin/cloud?${qs}` : "/admin/cloud?tab=downloaders"
  }
  if (pathname.startsWith("/downloaders/")) {
    const rest = pathname.slice("/downloaders/".length)
    return withQuery(`/admin/cloud/downloaders/${rest}`)
  }
  if (pathname === "/emby" || pathname === "/monitor") return withQuery("/admin/playback")
  if (pathname === "/users") return withQuery("/admin/users")
  if (pathname === "/logs" || pathname === "/settings/logs") return withQuery("/admin/jobs", { tab: "hex-logs" })
  if (pathname === "/settings/hexpool" || pathname === "/hexpool") {
    return withQuery("/admin/sources", { tab: "hexpool" })
  }
  if (pathname === "/settings/extensions") {
    const t = params.get("tab")
    if (t === "packages" || t === "plugins") {
      const next = new URLSearchParams(params)
      next.delete("tab")
      const qs = next.toString()
      return qs ? `/admin/plugins?${qs}` : "/admin/plugins"
    }
    if (t === "hexpool") {
      const next = new URLSearchParams(params)
      next.set("tab", "hexpool")
      return `/admin/sources?${next.toString()}`
    }
    const next = new URLSearchParams(params)
    next.set("tab", "sources")
    return `/admin/sources?${next.toString()}`
  }
  if (pathname === "/settings/notify") return withQuery("/admin/notifications")
  if (pathname === "/settings/general" || pathname === "/settings" || pathname === "/config" || pathname === "/about") {
    return withQuery("/admin/settings")
  }
  if (pathname.startsWith("/settings/")) {
    return withQuery("/admin/settings")
  }
  return withQuery(pathname)
}

export function appPath(routePath: string): string {
  const mapped = hexRoute(routePath)
  const base = appBasePath()
  if (!mapped) return base || "/"
  const normalized = mapped.startsWith("/") ? mapped : `/${mapped}`
  if (!base || normalized === base || normalized.startsWith(`${base}/`)) {
    return normalized
  }
  return `${base}${normalized}`
}

export function apiUrl(path: string): string {
  if (!isEmbeddedBase()) return path
  if (path === "/api") return "/api/hex"
  if (path.startsWith("/api/") && !path.startsWith("/api/hex/")) {
    return `/api/hex/${path.slice("/api/".length)}`
  }
  return path
}

export function getLuxCsrfToken(): string | null {
  if (typeof document === "undefined" || !document.cookie) return null
  for (const part of document.cookie.split(";")) {
    const trimmed = part.trim()
    if (!trimmed.startsWith("lux_csrf=")) continue
    const raw = trimmed.slice("lux_csrf=".length)
    try {
      const decoded = decodeURIComponent(raw).trim()
      return decoded || null
    } catch {
      return raw.trim() || null
    }
  }
  return null
}

export function withCsrfHeader(
  method: string | undefined,
  headers: Record<string, string>
): Record<string, string> {
  const upper = (method || "GET").toUpperCase()
  if (upper === "GET" || upper === "HEAD" || upper === "OPTIONS") {
    return headers
  }
  const hasCsrf = Object.keys(headers).some(k => k.toLowerCase() === "x-csrf-token")
  if (!hasCsrf) {
    const csrf = getLuxCsrfToken()
    if (csrf) {
      headers["X-CSRF-Token"] = csrf
    }
  }
  return headers
}

export function redirectToLogin() {
  if (isEmbeddedInLux()) {
    window.location.href = "/"
    return
  }
  window.location.href = appPath("/login")
}

export async function logoutEmbeddedLux() {
  clearToken()
  resetEmbeddedSessionCache()
  try {
    await fetch("/api/v1/auth/logout", {
      method: "POST",
      credentials: "same-origin",
      headers: withCsrfHeader("POST", {}),
    })
  } catch {
    // Redirect to Lux root even if logout network call fails.
  }
  window.location.href = "/"
}

export function resetEmbeddedSessionCache() {
  embeddedSessionPromise = null
}

export async function probeEmbeddedSession(): Promise<EmbeddedSessionInfo> {
  if (embeddedSessionPromise) return embeddedSessionPromise
  embeddedSessionPromise = (async () => {
    try {
      const res = await fetch(apiUrl("/api/session"), {
        credentials: "same-origin",
        cache: "no-store",
      })
      if (!res.ok) {
        return { authenticated: false, embeddedInLux: isEmbeddedBase() }
      }
      const data = (await res.json()) as {
        authenticated?: boolean
        embedded_in_lux?: boolean
        user?: string
        username?: string
        role?: string
      }
      const embeddedInLux = Boolean(data.embedded_in_lux ?? isEmbeddedBase())
      embeddedInLuxRuntime = embeddedInLux
      return {
        authenticated: Boolean(data.authenticated),
        embeddedInLux,
        user: data.user,
        username: data.username,
        role: data.role,
      }
    } catch {
      return { authenticated: false, embeddedInLux: isEmbeddedBase() }
    }
  })()
  return embeddedSessionPromise
}

export function getLatestConfigRevision(): string | null {
  return latestConfigRevision
}

export function clearConfigRevision() {
  latestConfigRevision = null
}

function normalizeRevisionHeader(raw: string | null): string | null {
  if (!raw) return null
  const cleaned = raw.trim().replace(/^[wW]\//, "").trim().replace(/^"+|"+$/g, "").trim()
  return cleaned || null
}

function isConfigEndpoint(path: string): boolean {
  const clean = path.split("?")[0]
  return clean === "/api/config"
}

export function getToken(): string | null {
  return localStorage.getItem(TOKEN_KEY)
}

export function setToken(token: string) {
  localStorage.setItem(TOKEN_KEY, token)
}

export function clearToken() {
  localStorage.removeItem(TOKEN_KEY)
  clearConfigRevision()
}

function readLuxStoredTheme(): "light" | "dark" | null {
  try {
    const direct = localStorage.getItem(LUX_ACCOUNT_SETTINGS_PREFIX)
    const candidates: string[] = direct ? [direct] : []
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i)
      if (key && key.startsWith(`${LUX_ACCOUNT_SETTINGS_PREFIX}:`)) {
        const val = localStorage.getItem(key)
        if (val) candidates.push(val)
      }
    }
    for (const raw of candidates) {
      const parsed = JSON.parse(raw) as { theme?: unknown } | null
      if (parsed && (parsed.theme === "light" || parsed.theme === "dark")) {
        return parsed.theme
      }
    }
  } catch {
    // Ignore storage read errors.
  }
  return null
}

function syncThemeToLuxStorage(resolved: "light" | "dark") {
  if (typeof document !== "undefined") {
    document.documentElement.dataset.luxTheme = resolved
  }
  try {
    const keys: string[] = []
    for (let i = 0; i < localStorage.length; i += 1) {
      const key = localStorage.key(i)
      if (key && (key === LUX_ACCOUNT_SETTINGS_PREFIX || key.startsWith(`${LUX_ACCOUNT_SETTINGS_PREFIX}:`))) {
        keys.push(key)
      }
    }
    for (const key of keys) {
      const raw = localStorage.getItem(key)
      if (!raw) continue
      const parsed = JSON.parse(raw) as Record<string, unknown> | null
      if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
        if (parsed.theme !== resolved) {
          localStorage.setItem(key, JSON.stringify({ ...parsed, theme: resolved }))
        }
      }
    }
  } catch {
    // Best-effort theme mirror back to Lux storage.
  }
}

export function getTheme(): ThemeMode {
  const value = localStorage.getItem(THEME_KEY)
  if (value === "light" || value === "dark" || value === "system") {
    return value
  }
  if (isEmbeddedBase()) {
    return readLuxStoredTheme() ?? "dark"
  }
  return "dark"
}

export function getUiTheme(): UiTheme {
  return normalizeUiTheme(localStorage.getItem(UI_THEME_KEY))
}

export function applyTheme(theme: ThemeMode) {
  localStorage.setItem(THEME_KEY, theme)
  const prefersDark = window.matchMedia("(prefers-color-scheme: dark)").matches
  const isDark = theme === "dark" || (theme === "system" && prefersDark)
  document.documentElement.classList.toggle("dark", isDark)
  if (isEmbeddedInLux()) {
    syncThemeToLuxStorage(isDark ? "dark" : "light")
  }
}

export function applyUiTheme(uiTheme: UiTheme) {
  void uiTheme
  localStorage.setItem(UI_THEME_KEY, "default")
  document.documentElement.dataset.uiTheme = "default"
  document.documentElement.dataset.theme = "default"
  document.documentElement.classList.add("theme-default")
}

export function initializeTheme() {
  applyTheme(getTheme())
  applyUiTheme(getUiTheme())
  window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", () => {
    if (getTheme() === "system") applyTheme("system")
  })
  window.addEventListener("storage", event => {
    if (event.key === THEME_KEY && event.newValue) {
      applyTheme(getTheme())
    }
  })
}

export async function copyText(text: string) {
  if (navigator.clipboard?.writeText) {
    await navigator.clipboard.writeText(text)
    return
  }

  const textarea = document.createElement("textarea")
  textarea.value = text
  textarea.setAttribute("readonly", "")
  textarea.style.position = "fixed"
  textarea.style.left = "-9999px"
  textarea.style.top = "0"
  document.body.appendChild(textarea)
  textarea.select()

  try {
    const copied = document.execCommand("copy")
    if (!copied) throw new Error("复制失败")
  } finally {
    document.body.removeChild(textarea)
  }
}

export async function apiFetch(path: string, options?: RequestInit) {
  const token = getToken()
  const method = (options?.method || "GET").toUpperCase()
  const headers: Record<string, string> = withCsrfHeader(method, {
    ...(options?.headers as Record<string, string> || {}),
    ...(token ? { Authorization: `Bearer ${token}` } : {}),
  })
  if (isConfigEndpoint(path) && method === "PUT" && latestConfigRevision) {
    const hasCustomLock =
      Object.keys(headers).some(k => {
        const lower = k.toLowerCase()
        return lower === "if-match" || lower === CONFIG_REVISION_HEADER.toLowerCase()
      })
    if (!hasCustomLock) {
      headers[CONFIG_REVISION_HEADER] = latestConfigRevision
      headers["If-Match"] = `"${latestConfigRevision}"`
    }
  }
  if (options?.body && typeof options.body === "string") {
    headers["Content-Type"] = "application/json"
  }
  const res = await fetch(apiUrl(path), {
    ...options,
    credentials: options?.credentials ?? "same-origin",
    headers,
  })
  if (res.status === 401) {
    clearToken()
    resetEmbeddedSessionCache()
    redirectToLogin()
    throw new Error("未授权")
  }
  if (isConfigEndpoint(path)) {
    const rev =
      normalizeRevisionHeader(res.headers.get(CONFIG_REVISION_HEADER)) ??
      normalizeRevisionHeader(res.headers.get("ETag"))
    if (rev) {
      latestConfigRevision = rev
    }
    if (res.status === 412 && typeof window !== "undefined") {
      window.dispatchEvent(new CustomEvent(CONFIG_CONFLICT_EVENT, { detail: { revision: rev } }))
    }
  }
  return res
}

export async function fetchEmbeddedLuxTokenForScope(
  scope: "admin" | "share_transfer" | "webhook",
): Promise<string | null> {
  if (!isEmbeddedInLux()) return null
  try {
    const res = await fetch("/api/v1/admin/api-tokens", {
      credentials: "same-origin",
      headers: { Accept: "application/json" },
    })
    if (!res.ok) return null
    const payload = (await res.json()) as {
      tokens?: Array<{ token?: string; scopes?: string[] }>
    }
    const matched = payload.tokens?.find(
      item =>
        typeof item.token === "string" &&
        item.token.trim().length > 0 &&
        Array.isArray(item.scopes) &&
        item.scopes.includes(scope),
    )
    return matched?.token?.trim() || null
  } catch {
    return null
  }
}
