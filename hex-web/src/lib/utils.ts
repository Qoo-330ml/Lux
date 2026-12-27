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
  const headers: Record<string, string> = {
    ...(options?.headers as Record<string, string> || {}),
    ...(token ? { Authorization: `Bearer ${token}` } : {}),
  }
  const method = (options?.method || "GET").toUpperCase()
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
  const res = await fetch(path, { ...options, headers })
  if (res.status === 401) {
    clearToken()
    window.location.href = "/login"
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
