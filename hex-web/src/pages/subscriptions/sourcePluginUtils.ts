import type { CustomPTAdapterView } from "./CustomSiteAdapterDialog"
import type { PluginDescriptor, PluginInstance, PTSiteCatalogItem } from "./types"

export type PluginConfigField = NonNullable<
  NonNullable<PluginDescriptor["manifest"]["config_schema"]>["fields"]
>[number]

export type SourceSandboxTarget = {
  pluginId: string
  instanceId: string
  manifest: PluginDescriptor["manifest"]
  title: string
}

export type SourceEditorDraft = {
  plugin: PluginDescriptor | null
  editingId: string
  name: string
  enabled: boolean
  useProxy: boolean
  minInterval: string
  jitterRatio: string
  fieldValues: Record<string, string | number | boolean>
  hasToken: boolean
  hasPassword: boolean
  hasPasskey: boolean
  autoRSSURL: string
  legacyUsername?: string
}

export const TOP_LEVEL_FIELDS = new Set([
  "base_url",
  "token",
  "username",
  "password",
  "root_path",
  "stream_mode",
  "insecure_tls",
  "use_proxy",
])

// Fields shown on the first screen of the SlidePanel drawer for built-in source plugin types
// that do not yet annotate individual fields with `advanced: true`.
// All remaining manifest fields + host rate-limit tuning are tucked inside <AdvancedSection>.
export const PRIMARY_FIELD_KEYS: Record<string, Set<string>> = {
  pansou: new Set(["base_url", "token", "cloud_types"]),
  anime: new Set(["site", "subgroups", "exclude_keywords"]),
  tg: new Set(["channels", "cloud_types"]),
  pt: new Set(["site_id", "base_url", "token", "passkey", "rss_url"]),
}

// Telegram private channel / MTProto login fields grouped separately inside an optional collapsible section.
export const TG_AUTH_FIELD_KEYS = new Set(["api_id", "api_hash", "token"])

export function maskRSSURL(raw: string): string {
  const trimmed = raw.trim()
  if (!trimmed) return ""
  return trimmed.replace(/(passkey=)([^&]+)/i, (_m, prefix: string, val: string) => {
    if (val.length <= 8) return `${prefix}****`
    return `${prefix}${val.slice(0, 4)}****${val.slice(-4)}`
  })
}

export function getExtraString(inst: PluginInstance, key: string): string {
  const val = inst.extra?.[key]
  return typeof val === "string" ? val.trim() : ""
}

export function getExtraBool(inst: PluginInstance, key: string): boolean {
  const val = inst.extra?.[key]
  if (typeof val === "boolean") return val
  if (typeof val === "number") return val !== 0
  if (typeof val === "string") {
    const lower = val.trim().toLowerCase()
    return lower === "true" || lower === "1" || lower === "yes" || lower === "on"
  }
  return false
}

export function animeSiteLabel(site: string): string {
  switch (site.toLowerCase()) {
    case "mikan":
      return "蜜柑计划"
    case "nyaa":
      return "Nyaa"
    case "dmhy":
      return "动漫花园"
    default:
      return site || "动漫 BT"
  }
}

export type SourceIconAsset = {
  src: string
  /** "full" fills the tile edge-to-edge; "padded" sits inside a light plate for transparent/dark-ink favicons */
  frame: "full" | "padded"
}

export const PT_SITE_ICON_MAP: Record<string, string> = {
  mteam: "/source-icons/pt-mteam.png",
  "m-team": "/source-icons/pt-mteam.png",
  hdsky: "/source-icons/pt-hdsky.png",
  chdbits: "/source-icons/pt-chdbits.png",
  audiences: "/source-icons/pt-audiences.png",
  ourbits: "/source-icons/pt-ourbits.png",
  ssd: "/source-icons/pt-ssd.png",
  pter: "/source-icons/pt-pter.png",
  keepfrds: "/source-icons/pt-keepfrds.png",
  hhanclub: "/source-icons/pt-hhanclub.png",
  ubits: "/source-icons/pt-ubits.png",
  hdtime: "/source-icons/pt-hdtime.png",
  hdarea: "/source-icons/pt-hdarea.png",
  pthome: "/source-icons/pt-pthome.png",
  pttime: "/source-icons/pt-pttime.png",
  piggo: "/source-icons/pt-piggo.png",
  agsvpt: "/source-icons/pt-agsvpt.png",
  soulvoice: "/source-icons/pt-soulvoice.png",
  tjupt: "/source-icons/pt-tjupt.png",
  zmpt: "/source-icons/pt-zmpt.png",
  carpt: "/source-icons/pt-carpt.png",
  ttg: "/source-icons/pt-ttg.png",
}

const PT_DOMAIN_HINTS: Array<[string, string]> = [
  ["m-team.cc", "mteam"],
  ["hdsky.me", "hdsky"],
  ["chdbits", "chdbits"],
  ["audiences.me", "audiences"],
  ["ourbits.club", "ourbits"],
  ["springsunday.net", "ssd"],
  ["pterclub", "pter"],
  ["keepfrds.com", "keepfrds"],
  ["hhanclub", "hhanclub"],
  ["ubits.club", "ubits"],
  ["hdtime.org", "hdtime"],
  ["hdarea", "hdarea"],
  ["pthome.net", "pthome"],
  ["pttime.org", "pttime"],
  ["piggo.me", "piggo"],
  ["agsvpt", "agsvpt"],
  ["soulvoice.club", "soulvoice"],
  ["tjupt.org", "tjupt"],
  ["zmpt.cc", "zmpt"],
  ["carpt.net", "carpt"],
  ["totheglory.im", "ttg"],
]

export const ANIME_SITE_ICON_MAP: Record<string, SourceIconAsset> = {
  mikan: { src: "/source-icons/mikan.png", frame: "padded" },
  nyaa: { src: "/source-icons/nyaa.png", frame: "full" },
  dmhy: { src: "/source-icons/dmhy.png", frame: "full" },
}

export function resolveSourceIconAsset(opts: {
  type: string
  siteId?: string
  animeSite?: string
  baseUrl?: string
  manifest?: Pick<PluginDescriptor["manifest"], "ui_entry"> | null
}): SourceIconAsset | null {
  const type = opts.type.trim().toLowerCase()
  const baseUrlLower = (opts.baseUrl || "").trim().toLowerCase()

  if (type === "hexpool" || type === "hexpool_rapid") {
    return { src: "/icons.png", frame: "full" }
  }
  if (type === "tg") {
    return { src: "/source-icons/tg.svg", frame: "padded" }
  }
  if (type === "pansou") {
    return { src: "/source-icons/pansou.png", frame: "full" }
  }
  if (type === "dian115" || type === "nullbr") {
    return { src: "/source-icons/dian115.svg", frame: "full" }
  }
  if (type === "hdhaven") {
    return { src: "/source-icons/hdhaven.png", frame: "padded" }
  }
  if (type === "anime") {
    const rawSite = (opts.animeSite || "").trim().toLowerCase()
    const site =
      rawSite ||
      (baseUrlLower.includes("nyaa")
        ? "nyaa"
        : baseUrlLower.includes("dmhy")
          ? "dmhy"
          : "mikan")
    return ANIME_SITE_ICON_MAP[site] || ANIME_SITE_ICON_MAP.mikan
  }
  if (type === "pt") {
    const siteId = (opts.siteId || "").trim().toLowerCase()
    if (siteId && PT_SITE_ICON_MAP[siteId]) {
      return { src: PT_SITE_ICON_MAP[siteId], frame: "padded" }
    }
    if (baseUrlLower) {
      for (const [hint, id] of PT_DOMAIN_HINTS) {
        if (baseUrlLower.includes(hint) && PT_SITE_ICON_MAP[id]) {
          return { src: PT_SITE_ICON_MAP[id], frame: "padded" }
        }
      }
    }
    return null
  }

  const manifestIcon = opts.manifest?.ui_entry?.icon?.trim()
  if (
    manifestIcon &&
    (manifestIcon.startsWith("/") ||
      manifestIcon.startsWith("https://") ||
      manifestIcon.startsWith("http://") ||
      manifestIcon.startsWith("data:image/"))
  ) {
    return { src: manifestIcon, frame: "padded" }
  }
  return null
}

function shortIconFromLabel(raw: string, fallback: string): string {
  const trimmed = raw.trim()
  if (trimmed) {
    const first = Array.from(trimmed)[0] || ""
    if (first && /[\u4e00-\u9fff]/.test(first)) {
      return first
    }
    const ascii = trimmed.replace(/[^a-zA-Z0-9]/g, "")
    if (ascii) {
      return ascii.slice(0, 2).toUpperCase()
    }
  }
  return fallback.slice(0, 2).toUpperCase() || "PL"
}

export function sourceTypeMeta(
  type: string,
  manifest?: Pick<PluginDescriptor["manifest"], "display_name" | "capabilities" | "ui_entry"> | null,
) {
  switch (type) {
    case "anime":
      return {
        short: "番",
        label: "动漫 / 公开 BT",
        desc: "内置蜜柑计划、Nyaa、动漫花园，自动免流无 H&R",
        iconClass: "bg-pink-500/12 text-pink-600 dark:text-pink-400",
      }
    case "tg":
      return {
        short: "TG",
        label: "Telegram 频道",
        desc: "公开频道抓取 + MTProto 秒级实时监听与本地历史索引",
        iconClass: "bg-blue-500/12 text-blue-600 dark:text-blue-400",
      }
    case "pansou":
      return {
        short: "盘",
        label: "PanSou 聚合",
        desc: "对接自托管 PanSou，一键聚合多网盘分享资源",
        iconClass: "bg-sky-500/12 text-sky-600 dark:text-sky-400",
      }
    case "hexpool":
    case "hexpool_rapid":
      return {
        short: "HP",
        label: "HexPool 协作池",
        desc: "圈内 115 互助秒传协作源，按列表顺位决定优先命中或懒查兜底",
        iconClass: "bg-teal-500/12 text-teal-600 dark:text-teal-400",
      }
    case "pt":
      return {
        short: "PT",
        label: "PT 私有站点",
        desc: "内置主流中文 PT 站点预设，支持 RSS 自动提取、API 与 CookieCloud 同步",
        iconClass: "bg-indigo-500/12 text-indigo-600 dark:text-indigo-400",
      }
    default: {
      const displayName = manifest?.display_name?.trim() || type
      const desc =
        manifest?.ui_entry?.description?.trim() ||
        (manifest?.capabilities?.includes("source_tmdb_indexed")
          ? "按 TMDB 精准检索外部网盘与离线资源的外置插件"
          : "外置资源源插件")
      return {
        short: shortIconFromLabel(displayName, type),
        label: displayName,
        desc,
        iconClass: "bg-violet-500/12 text-violet-600 dark:text-violet-400",
      }
    }
  }
}

export function hasOAuthFlowAuth(
  flow: { channel_field?: string; account_label_field?: string; auth_check_fields?: string[] } | null | undefined,
  fieldValues: Record<string, string | number | boolean>,
): boolean {
  if (!flow) return false
  if (flow.channel_field) {
    const activeChannel = String(fieldValues[flow.channel_field] ?? "").trim().toLowerCase()
    const authorizedChannel = String(fieldValues.channel_authorized_channel ?? "").trim().toLowerCase()
    if (activeChannel && authorizedChannel && activeChannel !== authorizedChannel) {
      return false
    }
  }
  if (Array.isArray(flow.auth_check_fields) && flow.auth_check_fields.length > 0) {
    return flow.auth_check_fields.some(k => String(fieldValues[k] ?? "").trim() !== "")
  }
  if (flow.account_label_field) {
    return String(fieldValues[flow.account_label_field] ?? "").trim() !== ""
  }
  return false
}

export function groupPluginConfigFields(plugin: PluginDescriptor | null) {
  const allFields = plugin?.manifest.config_schema?.fields || []
  const pluginId = plugin?.id || ""
  const primarySet = PRIMARY_FIELD_KEYS[pluginId]
  const oauthChannelField =
    plugin?.manifest.auth_flows?.find(f => f.kind === "oauth")?.channel_field?.trim() || ""
  const hasExplicitAdvanced = allFields.some(f => Boolean(f.advanced))

  const primary: PluginConfigField[] = []
  const tgAuth: PluginConfigField[] = []
  const advanced: PluginConfigField[] = []

  allFields.forEach((f, idx) => {
    if (f.type === "hidden" || f.hidden) {
      return
    }
    if (oauthChannelField && f.key === oauthChannelField) {
      return
    }
    if (pluginId === "tg" && TG_AUTH_FIELD_KEYS.has(f.key)) {
      tgAuth.push(f)
    } else if (hasExplicitAdvanced) {
      if (f.advanced && !f.required) {
        advanced.push(f)
      } else {
        primary.push(f)
      }
    } else if (primarySet) {
      if (primarySet.has(f.key) || f.required) {
        primary.push(f)
      } else {
        advanced.push(f)
      }
    } else if (f.required || idx < 4) {
      primary.push(f)
    } else {
      advanced.push(f)
    }
  })

  return { primary, tgAuth, advanced }
}

function buildDefaultFieldValues(plugin: PluginDescriptor): Record<string, string | number | boolean> {
  const defaults: Record<string, string | number | boolean> = {}
  for (const f of plugin.manifest.config_schema?.fields || []) {
    defaults[f.key] = f.default !== undefined ? f.default : f.type === "boolean" ? false : ""
  }
  return defaults
}

export function buildCreateDraft(plugin: PluginDescriptor): SourceEditorDraft {
  return {
    plugin,
    editingId: "",
    name: `${plugin.manifest.display_name}`,
    enabled: true,
    useProxy: false,
    minInterval: String(plugin.manifest.default_policy?.min_interval_sec ?? 1.5),
    jitterRatio: String(plugin.manifest.default_policy?.jitter_ratio ?? 0.2),
    fieldValues: buildDefaultFieldValues(plugin),
    hasToken: false,
    hasPassword: false,
    hasPasskey: false,
    autoRSSURL: "",
  }
}

export function buildEditDraft(inst: PluginInstance, plugins: PluginDescriptor[]): SourceEditorDraft {
  const plug = plugins.find(p => p.id === inst.type) || null
  const vals: Record<string, string | number | boolean> = {}
  for (const f of plug?.manifest.config_schema?.fields || []) {
    if (f.key === "base_url") vals[f.key] = inst.base_url || ""
    else if (f.key === "token" || f.key === "password" || f.key === "passkey") vals[f.key] = ""
    else if (f.key === "username") vals[f.key] = inst.username || ""
    else if (f.key === "root_path") vals[f.key] = inst.root_path || ""
    else if (f.key === "stream_mode") vals[f.key] = inst.stream_mode || ""
    else if (f.key === "insecure_tls") vals[f.key] = Boolean(inst.insecure_tls)
    else if (f.key === "use_proxy") vals[f.key] = Boolean(inst.use_proxy)
    else {
      const raw = inst.extra?.[f.key]
      vals[f.key] = raw !== undefined ? (raw as string | number | boolean) : (f.default ?? "")
    }
  }
  return {
    plugin: plug,
    editingId: inst.id,
    name: inst.name,
    enabled: inst.enabled,
    useProxy: Boolean(inst.use_proxy),
    minInterval: String(inst.host_policy?.min_interval_sec ?? plug?.manifest.default_policy?.min_interval_sec ?? 1.5),
    jitterRatio: String(inst.host_policy?.jitter_ratio ?? plug?.manifest.default_policy?.jitter_ratio ?? 0.2),
    fieldValues: vals,
    hasToken: Boolean(inst.token),
    hasPassword: Boolean(inst.password),
    hasPasskey: Boolean(getExtraString(inst, "passkey")),
    autoRSSURL: getExtraString(inst, "auto_rss_url"),
    legacyUsername: inst.username || "",
  }
}

export function buildPTSitePresetDraft(site: PTSiteCatalogItem, ptPlugin: PluginDescriptor): SourceEditorDraft {
  const defaults = buildDefaultFieldValues(ptPlugin)
  defaults.site_id = site.id
  defaults.driver = site.driver || "nexusphp"
  defaults.base_url = site.base_url || ""
  defaults.api_url = site.api_url || ""
  return {
    plugin: ptPlugin,
    editingId: "",
    name: site.name || site.id,
    enabled: true,
    useProxy: false,
    minInterval: String(site.min_interval_sec ?? ptPlugin.manifest.default_policy?.min_interval_sec ?? 3),
    jitterRatio: String(ptPlugin.manifest.default_policy?.jitter_ratio ?? 0.25),
    fieldValues: defaults,
    hasToken: false,
    hasPassword: false,
    hasPasskey: false,
    autoRSSURL: "",
  }
}

export function buildCustomAdapterDraft(adapter: CustomPTAdapterView, ptPlugin: PluginDescriptor): SourceEditorDraft {
  const defaults = buildDefaultFieldValues(ptPlugin)
  defaults.site_id = adapter.id
  defaults.driver = "custom_script"
  defaults.base_url = adapter.domains?.[0] ? `https://${adapter.domains[0]}` : ""
  return {
    plugin: ptPlugin,
    editingId: "",
    name: adapter.name || adapter.id,
    enabled: true,
    useProxy: false,
    minInterval: String(ptPlugin.manifest.default_policy?.min_interval_sec ?? 3),
    jitterRatio: String(ptPlugin.manifest.default_policy?.jitter_ratio ?? 0.25),
    fieldValues: defaults,
    hasToken: false,
    hasPassword: false,
    hasPasskey: false,
    autoRSSURL: "",
  }
}
