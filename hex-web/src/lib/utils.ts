import { clsx, type ClassValue } from "clsx"
import { twMerge } from "tailwind-merge"
import { normalizeUiTheme, type ThemeMode, type UiTheme } from "@/lib/primitives"

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

const TOKEN_KEY = "hexgate_token"
const THEME_KEY = "hexgate_theme"
const UI_THEME_KEY = "hexgate_ui_theme"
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

export function appBasePath(): string {
  const raw = (import.meta.env.BASE_URL || "/").trim()
  if (!raw || raw === "/") return ""
  const withLeading = raw.startsWith("/") ? raw : `/${raw}`
  return withLeading.replace(/\/+$/, "")
}

export function isEmbeddedBase(): boolean {
  return appBasePath().length > 0
}

export function isEmbeddedInLux(): boolean {
  return embeddedInLuxRuntime ?? isEmbeddedBase()
}

export function appPath(routePath: string): string {
  const base = appBasePath()
  if (!routePath) return base || "/"
  const normalized = routePath.startsWith("/") ? routePath : `/${routePath}`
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

export function getTheme(): ThemeMode {
  const value = localStorage.getItem(THEME_KEY)
  return value === "light" || value === "dark" || value === "system" ? value : "dark"
}

export function getUiTheme(): UiTheme {
  return normalizeUiTheme(localStorage.getItem(UI_THEME_KEY))
}

export function applyTheme(theme: ThemeMode) {
  localStorage.setItem(THEME_KEY, theme)
  const prefersDark = window.matchMedia("(prefers-color-scheme: dark)").matches
  document.documentElement.classList.toggle("dark", theme === "dark" || (theme === "system" && prefersDark))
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
