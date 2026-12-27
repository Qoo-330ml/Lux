import {
  type ConfigData,
  type CookieEntry,
  defaultConfig,
} from "@/lib/config"
import type { AccountInfoData } from "./types"

export const defaultCookieEntry: CookieEntry = {
  name: "",
  enabled: true,
  cookie: "",
  public_pool_scope: "",
  public_pool_groups: [],
  owner_emby_user_id: "",
  owner_emby_user_name: "",
  personal_transfer_enabled: false,
  bound_emby_users: [],
  bound_emby_groups: [],
}

export const defaultConfigLocal: ConfigData = {
  ...defaultConfig,
  cookies: {
    ...defaultConfig.cookies,
    main_cookies: [{ ...defaultCookieEntry }],
  },
}

export function sanitizeConfig(config: ConfigData): ConfigData {
  const sanitized = structuredClone(config)
  sanitized.cookies.guest_cookies = sanitized.cookies.guest_cookies.filter((e: CookieEntry) => e.cookie || e.name)
  return sanitized
}

export function formatTokenRefreshTime(expiresIn: number, tokenObtainedAt: number): string | null {
  if (!expiresIn || !tokenObtainedAt) return null
  const refreshAt = (tokenObtainedAt + expiresIn) * 1000
  const now = Date.now()
  if (refreshAt <= now) return "已过期"
  const date = new Date(refreshAt)
  return date.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" }) + "重置"
}

const ACCOUNT_INFO_CACHE_KEY = "hexgate_cookie_account_infos"

export function loadAccountInfoCache(): Record<string, AccountInfoData> {
  try {
    const raw = localStorage.getItem(ACCOUNT_INFO_CACHE_KEY)
    if (!raw) return {}
    return JSON.parse(raw)
  } catch {
    return {}
  }
}

export function saveAccountInfoCache(infos: Record<string, AccountInfoData>) {
  try {
    localStorage.setItem(ACCOUNT_INFO_CACHE_KEY, JSON.stringify(infos))
  } catch {
    // Ignore storage quota and private browsing failures.
  }
}

export function isTokenStillValid(expiresIn: number, tokenObtainedAt: number): boolean {
  if (!expiresIn || !tokenObtainedAt) return false
  const remaining = expiresIn - (Math.floor(Date.now() / 1000) - tokenObtainedAt)
  return remaining > 60
}
