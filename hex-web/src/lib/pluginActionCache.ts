/**
 * Universal Stale-While-Revalidate (SWR) cache for plugin account/status actions.
 *
 * Persists sanitized read-only action payloads (e.g. `account_info`, `entitlements`,
 * `account_status`, `history_status`, `quota`) in memory + localStorage so opening any
 * plugin drawer, dialog, or sandbox iframe displays cached data immediately while
 * refreshing asynchronously in the background.
 */

export interface CachedPluginActionEntry {
  data: Record<string, unknown>
  message: string
  updated_at: number
}

interface StoredCachePayload {
  version: number
  entries: Record<string, CachedPluginActionEntry>
}

const STORAGE_KEY = "lux_hexgate_plugin_action_cache_v1"
const CACHE_VERSION = 1
const MAX_ENTRIES = 80
const MAX_AGE_MS = 7 * 24 * 60 * 60 * 1000 // 7 days

const CACHEABLE_READ_ACTIONS = new Set([
  "account_info",
  "entitlements",
  "account_status",
  "status",
  "info",
  "quota",
  "user_info",
  "profile",
  "me",
  "balance",
  "points",
  "history_status",
  "list_accounts",
  "accounts",
  "list_channels",
])

const SENSITIVE_KEY_RE =
  /^(?:access_token|refresh_token|token|password|passwd|cookie|cookies|secret|passkey|api_hash|client_secret|config_patch|session|session_token|portal_token|auth_token|private_key)$/i

const memoryCache = new Map<string, CachedPluginActionEntry>()
let hydratedFromStorage = false

function normalizeSegment(value: string): string {
  return String(value || "").trim().toLowerCase()
}

export function buildPluginActionCacheKey(
  pluginId: string,
  instanceId: string,
  actionId: string,
): string {
  return `${normalizeSegment(pluginId)}::${String(instanceId || "").trim()}::${normalizeSegment(actionId)}`
}

export function isCacheableReadAction(actionId: string): boolean {
  return CACHEABLE_READ_ACTIONS.has(normalizeSegment(actionId))
}

function sanitizeValue(value: unknown, depth = 0): unknown {
  if (depth > 8 || value === null || value === undefined) return value
  if (typeof value === "string" || typeof value === "number" || typeof value === "boolean") {
    return value
  }
  if (Array.isArray(value)) {
    return value.map(item => sanitizeValue(item, depth + 1))
  }
  if (typeof value === "object") {
    const out: Record<string, unknown> = {}
    for (const [k, v] of Object.entries(value as Record<string, unknown>)) {
      if (SENSITIVE_KEY_RE.test(k)) continue
      out[k] = sanitizeValue(v, depth + 1)
    }
    return out
  }
  return undefined
}

function getStorage(): Storage | null {
  try {
    if (typeof globalThis !== "undefined" && "localStorage" in globalThis && globalThis.localStorage) {
      return globalThis.localStorage
    }
  } catch {
    // Storage unavailable (private mode, sandbox, or Node without mock)
  }
  return null
}

function hydrateOnce(now = Date.now()): void {
  if (hydratedFromStorage) return
  hydratedFromStorage = true
  const storage = getStorage()
  if (!storage) return
  try {
    const raw = storage.getItem(STORAGE_KEY)
    if (!raw) return
    const parsed = JSON.parse(raw) as Partial<StoredCachePayload> | null
    if (!parsed || parsed.version !== CACHE_VERSION || !parsed.entries || typeof parsed.entries !== "object") {
      return
    }
    for (const [key, entry] of Object.entries(parsed.entries)) {
      if (!entry || typeof entry !== "object") continue
      const updatedAt = Number(entry.updated_at || 0)
      if (!Number.isFinite(updatedAt) || updatedAt <= 0 || now - updatedAt > MAX_AGE_MS) {
        continue
      }
      if (!entry.data || typeof entry.data !== "object" || Array.isArray(entry.data)) {
        continue
      }
      memoryCache.set(key, {
        data: entry.data as Record<string, unknown>,
        message: typeof entry.message === "string" ? entry.message : "",
        updated_at: updatedAt,
      })
    }
  } catch {
    // Ignore corrupted storage payloads
  }
}

function persistToStorage(now = Date.now()): void {
  const storage = getStorage()
  if (!storage) return
  try {
    const items = Array.from(memoryCache.entries())
      .filter(([, entry]) => now - entry.updated_at <= MAX_AGE_MS)
      .sort((a, b) => b[1].updated_at - a[1].updated_at)
      .slice(0, MAX_ENTRIES)

    if (items.length !== memoryCache.size) {
      memoryCache.clear()
      for (const [k, v] of items) {
        memoryCache.set(k, v)
      }
    }

    const payload: StoredCachePayload = {
      version: CACHE_VERSION,
      entries: Object.fromEntries(items),
    }
    storage.setItem(STORAGE_KEY, JSON.stringify(payload))
  } catch {
    // Ignore quota / serialization errors
  }
}

export function getCachedPluginAction(
  pluginId: string,
  instanceId: string,
  actionId: string,
  now = Date.now(),
): CachedPluginActionEntry | null {
  const p = normalizeSegment(pluginId)
  const a = normalizeSegment(actionId)
  if (!p || !a) return null
  hydrateOnce(now)
  const key = buildPluginActionCacheKey(pluginId, instanceId, actionId)
  const entry = memoryCache.get(key)
  if (!entry) return null
  if (now - entry.updated_at > MAX_AGE_MS) {
    memoryCache.delete(key)
    persistToStorage(now)
    return null
  }
  return entry
}

export function setCachedPluginAction(
  pluginId: string,
  instanceId: string,
  actionId: string,
  data: Record<string, unknown>,
  message = "",
  now = Date.now(),
): CachedPluginActionEntry | null {
  const p = normalizeSegment(pluginId)
  const a = normalizeSegment(actionId)
  if (!p || !a || !data || typeof data !== "object" || Array.isArray(data)) {
    return null
  }
  hydrateOnce(now)
  const sanitized = sanitizeValue(data) as Record<string, unknown>
  const entry: CachedPluginActionEntry = {
    data: sanitized,
    message: typeof message === "string" ? message : "",
    updated_at: now,
  }
  memoryCache.set(buildPluginActionCacheKey(pluginId, instanceId, actionId), entry)
  persistToStorage(now)
  return entry
}

export function getAllCachedPluginActions(
  pluginId: string,
  instanceId: string,
  now = Date.now(),
): Record<string, CachedPluginActionEntry> {
  const p = normalizeSegment(pluginId)
  if (!p) return {}
  hydrateOnce(now)
  const prefix = `${p}::${String(instanceId || "").trim()}::`
  const result: Record<string, CachedPluginActionEntry> = {}
  for (const [key, entry] of memoryCache.entries()) {
    if (!key.startsWith(prefix)) continue
    if (now - entry.updated_at > MAX_AGE_MS) continue
    const actionId = key.slice(prefix.length)
    if (actionId) {
      result[actionId] = entry
    }
  }
  return result
}

export function invalidatePluginInstanceCache(
  pluginId: string,
  instanceId: string,
  actionIds?: string[],
): void {
  const p = normalizeSegment(pluginId)
  if (!p) return
  hydrateOnce()
  const inst = String(instanceId || "").trim()
  let changed = false
  if (Array.isArray(actionIds) && actionIds.length > 0) {
    for (const actionId of actionIds) {
      const key = buildPluginActionCacheKey(pluginId, inst, actionId)
      if (memoryCache.delete(key)) changed = true
    }
  } else {
    const prefix = `${p}::${inst}::`
    for (const key of Array.from(memoryCache.keys())) {
      if (key.startsWith(prefix) && memoryCache.delete(key)) {
        changed = true
      }
    }
  }
  if (changed) {
    persistToStorage()
  }
}

export function resetPluginActionCacheForTests(): void {
  memoryCache.clear()
  hydratedFromStorage = false
  const storage = getStorage()
  if (storage) {
    try {
      storage.removeItem(STORAGE_KEY)
    } catch {
      // ignore
    }
  }
}
