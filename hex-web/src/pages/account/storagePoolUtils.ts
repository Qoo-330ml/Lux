import type {
  PluginActionSpec,
  PluginAuthFlowSpec,
  PluginInstance,
  PluginManifest,
  PluginSchemaField,
} from "@/lib/config"

export interface StoragePoolMeta {
  availablePlugins: PluginManifest[]
  runningDrivers: number
  totalDrivers: number
  connectedCount: number
  loadingPlugins: boolean
  testingAll: boolean
}

export interface StoragePoolSectionHandle {
  addInstance: (pluginID: string) => void
  testAll: () => Promise<void>
}

export interface StorageTestResult {
  ok: boolean
  message: string
}

export interface StorageDrawerState {
  index: number
  subTab: "config" | "policy"
}

export interface StoragePendingAction {
  inst: PluginInstance
  action: PluginActionSpec
}

export interface StoragePendingAuth {
  index: number
  pluginId: string
  flow: PluginAuthFlowSpec
}

export interface StorageActionResultModalState {
  title: string
  instanceName: string
  message: string
  data: Record<string, unknown>
  cacheKey?: string
  fromCache?: boolean
  refreshing?: boolean
  refreshError?: string
}

export interface StorageSandboxTarget {
  pluginId: string
  instanceId: string
  manifest: PluginManifest
  title: string
}

export const STANDARD_INSTANCE_KEYS = new Set([
  "base_url",
  "root_path",
  "username",
  "password",
  "token",
  "stream_mode",
  "insecure_tls",
  "use_proxy",
])

export const STREAM_MODE_LABELS: Record<string, string> = {
  auto: "自动判断",
  redirect: "302 直连",
  proxy: "服务端代理",
}

export const STREAM_MODE_FULL_LABELS: Record<string, string> = {
  auto: "自动判断（推荐）",
  redirect: "302 重定向直连",
  proxy: "Lux 服务端代理",
}

const DRIVER_BADGE_COLORS: Record<string, string> = {
  openlist: "bg-primary",
  webdav: "bg-teal-600",
  "123pan": "bg-blue-600",
  cloud189: "bg-indigo-600",
  guangyapan: "bg-emerald-600",
  alipan: "bg-amber-600",
  aliyundrive: "bg-amber-600",
  quark: "bg-violet-600",
  baidu: "bg-sky-600",
}

export function getDriverBadgeColor(id: string): string {
  return DRIVER_BADGE_COLORS[id] || "bg-slate-600"
}

export function getDriverShort(id: string, displayName?: string): string {
  if (id === "openlist") return "OL"
  if (id === "webdav") return "WD"
  if (id === "123pan") return "123"
  if (id === "cloud189") return "189"
  if (id === "guangyapan") return "GY"
  if (id === "alipan" || id === "aliyundrive") return "AL"
  if (id === "quark") return "QK"
  const src = (displayName || id).trim()
  return src.slice(0, 2).toUpperCase()
}

export function createFallbackManifest(pluginType: string): PluginManifest {
  return {
    id: pluginType,
    display_name: pluginType.toUpperCase(),
    version: "unknown",
    api_version: "vfs.v1",
    capabilities: [],
    config_schema: { fields: [] },
  }
}

export function getSchemaFieldValue(inst: PluginInstance, field: PluginSchemaField): unknown {
  if (STANDARD_INSTANCE_KEYS.has(field.key)) {
    const val = inst[field.key as keyof PluginInstance]
    if (val !== undefined && val !== "") return val
    return field.default ?? (field.type === "boolean" ? false : "")
  }
  const extraVal = inst.extra?.[field.key]
  if (extraVal !== undefined) return extraVal
  return field.default ?? (field.type === "boolean" ? false : "")
}

export function collectManifestDefaultFields(manifest?: PluginManifest | null): PluginSchemaField[] {
  if (!manifest) return []
  const fields: PluginSchemaField[] = []
  const seen = new Set<string>()
  for (const section of manifest.settings_schema?.sections ?? []) {
    for (const field of section.fields ?? []) {
      if (field?.key && !seen.has(field.key)) {
        seen.add(field.key)
        fields.push(field)
      }
    }
  }
  for (const field of manifest.config_schema?.fields ?? []) {
    if (field?.key && !seen.has(field.key)) {
      seen.add(field.key)
      fields.push(field)
    }
  }
  return fields
}

export function hasInstanceCredentials(inst: PluginInstance, pType: string): boolean {
  const token = (inst.token ?? "").trim()
  const extra = inst.extra ?? {}
  const str = (key: string) => (typeof extra[key] === "string" ? extra[key].trim() : "")
  if (token) return true
  if (str("cookie") || str("refresh_token") || str("access_token")) return true
  if (pType === "123pan" && str("client_id") && str("client_secret")) return true
  if ((pType === "webdav" || pType === "openlist") && ((inst.username ?? "").trim() || (inst.password ?? "").trim())) return true
  return false
}

export function isInstanceUnconfigured(inst: PluginInstance, pType: string): boolean {
  if (pType === "webdav" || pType === "openlist") {
    return !(inst.base_url ?? "").trim()
  }
  if (pType === "123pan" || pType === "guangyapan" || pType === "alipan" || pType === "cloud189") {
    return !hasInstanceCredentials(inst, pType)
  }
  return false
}

export function buildAuthStartParams(inst?: PluginInstance | null): Record<string, unknown> {
  if (!inst) return {}
  const params: Record<string, unknown> = {}
  if (inst.id?.trim()) params.instance_id = inst.id.trim()
  if (inst.base_url?.trim()) params.base_url = inst.base_url.trim()
  if (inst.insecure_tls) params.insecure_tls = true
  params.use_proxy = Boolean(inst.use_proxy)
  const extra = inst.extra ?? {}
  for (const key of ["device_id", "client_id", "client_secret", "api_url_address", "alipan_type", "proxy_url"]) {
    const val = extra[key]
    if (typeof val === "string" && val.trim()) {
      params[key] = val.trim()
    }
  }
  return params
}

export function applyAuthResult(cur: PluginInstance, result: Record<string, unknown>): PluginInstance {
  const nextExtra = { ...(cur.extra ?? {}) }
  let nextToken = cur.token ?? ""
  if (typeof result.cookie === "string" && result.cookie) {
    nextToken = result.cookie
    nextExtra.cookie = result.cookie
  } else if (typeof result.token === "string" && result.token) {
    nextToken = result.token
  }
  if (typeof result.access_token === "string" && result.access_token) {
    nextExtra.access_token = result.access_token
  }
  if (typeof result.refresh_token === "string" && result.refresh_token) {
    nextExtra.refresh_token = result.refresh_token
  }
  if (typeof result.device_id === "string" && result.device_id) {
    nextExtra.device_id = result.device_id
  }
  if (typeof result.use_online_api === "boolean") {
    nextExtra.use_online_api = result.use_online_api
  }
  const nextName = (cur.name || "").trim() || String(result.account_name || result.user_name || "")
  return {
    ...cur,
    name: nextName,
    token: nextToken,
    extra: nextExtra,
  }
}

export function formatActionValue(key: string, val: unknown): string {
  if (val === null || val === undefined || val === "") return "-"
  if (typeof val === "boolean") return val ? "是" : "否"
  if (typeof val === "number") {
    if (/(size|space|traffic)/i.test(key) && val >= 1024) {
      const units = ["B", "KB", "MB", "GB", "TB", "PB"]
      let n = val
      let idx = 0
      while (n >= 1024 && idx < units.length - 1) {
        n /= 1024
        idx += 1
      }
      return `${n.toFixed(n >= 100 ? 1 : 2)} ${units[idx]} (${val})`
    }
    return String(val)
  }
  if (typeof val === "string") return val
  try {
    return JSON.stringify(val, null, 2)
  } catch {
    return String(val)
  }
}
