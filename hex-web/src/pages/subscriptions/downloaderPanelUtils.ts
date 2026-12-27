import type { PluginDescriptor } from "./types"

export type DownloaderFormState = {
  id: string
  name: string
  type: string
  enabled: boolean
  base_url: string
  username: string
  password: string
  insecure_tls: boolean
  use_proxy: boolean
  extra: Record<string, unknown>
}

export const DOWNLOADER_TOP_LEVEL_KEYS = new Set([
  "base_url",
  "username",
  "password",
  "token",
  "root_path",
  "insecure_tls",
  "use_proxy",
])

export function formatDownloaderBytes(n?: number): string {
  if (!n || n <= 0) return "-"
  const units = ["B", "KB", "MB", "GB", "TB"]
  let val = n
  let idx = 0
  while (val >= 1024 && idx < units.length - 1) {
    val /= 1024
    idx++
  }
  return `${val.toFixed(idx >= 2 ? 2 : 0)} ${units[idx]}`
}

export function defaultFormForPlugin(desc: PluginDescriptor): DownloaderFormState {
  const extra: Record<string, unknown> = {}
  for (const f of desc.manifest.config_schema?.fields || []) {
    if (!DOWNLOADER_TOP_LEVEL_KEYS.has(f.key) && f.default !== undefined) {
      extra[f.key] = f.default
    }
  }
  return {
    id: "",
    name: desc.manifest.display_name || desc.id,
    type: desc.id,
    enabled: true,
    base_url: "",
    username: "",
    password: "",
    insecure_tls: false,
    use_proxy: false,
    extra,
  }
}

export function buildDownloaderPayload(f: DownloaderFormState) {
  return {
    id: f.id || undefined,
    name: f.name.trim(),
    category: "downloader",
    type: f.type,
    enabled: f.enabled,
    base_url: f.base_url.trim(),
    username: f.username.trim(),
    password: f.password,
    insecure_tls: f.insecure_tls,
    use_proxy: f.use_proxy,
    extra: f.extra,
  }
}
