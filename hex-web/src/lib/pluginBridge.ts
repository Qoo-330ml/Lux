import type {
  PluginManifest,
  PluginSchemaField,
  PluginSchemaOption,
  PluginSettingsSchema,
} from "@/lib/config"

export const PLUGIN_BRIDGE_CHANNEL = "hexgate-plugin-bridge"

/**
 * Strict iframe sandbox flags for plugin UI frames.
 * NEVER add "allow-same-origin" — plugin frames must stay in an opaque null origin
 * and communicate exclusively via the host-mediated postMessage Bridge.
 */
export const PLUGIN_SANDBOX_ATTR = "allow-scripts allow-downloads allow-forms"

export const PLUGIN_SECRET_MASK = "••••••••"

export const BRIDGE_FORBIDDEN_FIELDS = new Set([
  "enabled",
  "host_policy",
  "permissions",
  "category",
  "type",
  "id",
])

export interface PluginThemeSnapshot {
  mode: "light" | "dark"
  dataTheme: string
  tokens: Record<string, string>
}

export interface BridgeMessageEnvelope {
  channel: typeof PLUGIN_BRIDGE_CHANNEL
  id?: string
  type: string
  payload?: unknown
}

export function isSecretSchemaField(field: Pick<PluginSchemaField, "type" | "secret">): boolean {
  return Boolean(field.secret || field.type === "password")
}

export function normalizeFieldOptions(field: PluginSchemaField): PluginSchemaOption[] {
  if (Array.isArray(field.option_items) && field.option_items.length > 0) {
    return field.option_items.filter(opt => opt && opt.value !== "")
  }
  if (Array.isArray(field.options) && field.options.length > 0) {
    return field.options
      .filter(opt => opt !== "")
      .map(opt => ({ label: opt, value: opt }))
  }
  return []
}

export function resolveEffectiveSettingsSchema(
  manifest?: Pick<PluginManifest, "settings_schema" | "config_schema"> | null,
): PluginSettingsSchema {
  if (manifest?.settings_schema && Array.isArray(manifest.settings_schema.sections) && manifest.settings_schema.sections.length > 0) {
    return manifest.settings_schema
  }
  const legacyFields = manifest?.config_schema?.fields ?? []
  if (legacyFields.length === 0) {
    return { version: 1, sections: [] }
  }
  return {
    version: 1,
    sections: [
      {
        id: "general",
        title: "基础配置",
        fields: legacyFields,
      },
    ],
  }
}

export function validateBridgeSaveConfigPayload(
  rawPayload: unknown,
): { ok: true; sanitized: Record<string, unknown> } | { ok: false; error: string } {
  if (!rawPayload || typeof rawPayload !== "object" || Array.isArray(rawPayload)) {
    return { ok: false, error: "save_config 参数必须为 JSON 对象" }
  }
  const input = rawPayload as Record<string, unknown>
  for (const key of Object.keys(input)) {
    const norm = key.trim().toLowerCase()
    if (BRIDGE_FORBIDDEN_FIELDS.has(norm)) {
      return {
        ok: false,
        error: `插件 Bridge 禁止修改受保护字段 "${key}"（enabled 与权限策略仅限宿主管理）`,
      }
    }
  }
  const extra = input.extra
  if (extra && typeof extra === "object" && !Array.isArray(extra)) {
    for (const k of Object.keys(extra as Record<string, unknown>)) {
      const norm = k.trim().toLowerCase()
      if (norm === "enabled" || norm === "permissions" || norm === "host_policy") {
        return {
          ok: false,
          error: `插件 Bridge 禁止通过 extra 修改受保护字段 "${k}"`,
        }
      }
    }
  }
  return { ok: true, sanitized: { ...input } }
}

const SYNCED_CSS_TOKENS = [
  "--color-background",
  "--color-foreground",
  "--color-card",
  "--color-card-foreground",
  "--color-primary",
  "--color-primary-foreground",
  "--color-secondary",
  "--color-muted",
  "--color-muted-foreground",
  "--color-border",
  "--color-input",
  "--color-destructive",
  "--color-success",
  "--color-warning",
  "--mdy-accent",
  "--lg-fill",
  "--lg-border",
] as const

export function collectHexgateThemeTokens(): PluginThemeSnapshot {
  if (typeof document === "undefined" || typeof window === "undefined") {
    return { mode: "dark", dataTheme: "dark", tokens: {} }
  }
  const root = document.documentElement
  const isDark = root.classList.contains("dark") || root.getAttribute("data-theme") === "dark"
  const mode: "light" | "dark" = isDark ? "dark" : "light"
  const dataTheme = root.getAttribute("data-theme") || mode
  const computed = window.getComputedStyle(root)
  const tokens: Record<string, string> = {}
  for (const name of SYNCED_CSS_TOKENS) {
    const val = computed.getPropertyValue(name).trim()
    if (val) {
      tokens[name] = val
    }
  }
  return { mode, dataTheme, tokens }
}
