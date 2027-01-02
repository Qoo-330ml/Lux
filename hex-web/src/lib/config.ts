export type TransferFallbackPolicy = "fallback_main" | "strict_no_main"
export type PublicPoolScope = "" | "all" | "groups"

export interface BoundEmbyUser {
  id: string
  name: string
}

export interface BoundEmbyGroup {
  id: string
  name: string
}

export interface CookieEntry {
  name: string
  enabled: boolean
  cookie: string
  load_balance_enabled?: boolean
  public_pool_scope?: PublicPoolScope
  public_pool_groups?: BoundEmbyGroup[]
  owner_emby_user_id?: string
  owner_emby_user_name?: string
  personal_transfer_enabled?: boolean
  guest_cleanup_enabled?: boolean
  guest_cleanup_low?: number
  guest_cleanup_high?: number
  bound_emby_users?: BoundEmbyUser[]
  bound_emby_groups?: BoundEmbyGroup[]
}

export interface Open115Entry {
  name: string
  enabled: boolean
  role: string
  refresh_token: string
  access_token: string
  expires_in: number
  token_obtained_at: number
}

export type StorageType = string
export type StorageStreamMode = "" | "auto" | "redirect" | "proxy"

export interface PluginHostPolicy {
  qps?: number
  download_qps?: number
  max_concurrent?: number
  load_balance_enabled?: boolean
  priority?: number
  role?: string
  bound_emby_users?: BoundEmbyUser[]
}

export interface PluginInstance {
  id: string
  name: string
  category?: string
  type: string
  enabled: boolean
  base_url?: string
  root_path?: string
  username?: string
  password?: string
  token?: string
  stream_mode?: string
  insecure_tls?: boolean
  use_proxy?: boolean
  extra?: Record<string, unknown>
  host_policy?: PluginHostPolicy
}

export interface PluginSchemaPreset {
  label: string
  value: string
  description?: string
}

export interface PluginSchemaOption {
  label: string
  value: string
  description?: string
  group?: string
}

export interface PluginSchemaField {
  key: string
  label: string
  type:
    | "text"
    | "textarea"
    | "password"
    | "url"
    | "select"
    | "multiselect"
    | "switch"
    | "boolean"
    | "number"
    | "hidden"
    | string
  required?: boolean
  secret?: boolean
  placeholder?: string
  default?: unknown
  options?: string[]
  option_items?: PluginSchemaOption[]
  options_action?: string
  options_depends_on?: string[]
  presets?: PluginSchemaPreset[]
  min?: number
  max?: number
  step?: number
  pattern?: string
  read_only?: boolean
  hidden?: boolean
  advanced?: boolean
  help?: string
}

export interface PluginSettingsSection {
  id: string
  title: string
  description?: string
  collapsible?: boolean
  collapsed?: boolean
  fields: PluginSchemaField[]
}

export interface PluginSettingsSchema {
  version?: number
  sections: PluginSettingsSection[]
}

export interface PluginUIEntry {
  enabled?: boolean
  title?: string
  description?: string
  icon?: string
  entry_path: string
  static_dir?: string
  width?: string
  height?: number
  permissions?: string[]
}

export interface PluginHostPolicyDefaults {
  api_qps?: number
  download_qps?: number
  max_concurrent?: number
}

export interface PluginAuthFlowSpec {
  id: string
  title: string
  description?: string
  kind: string
  callback_action?: string
  channel_field?: string
  account_label_field?: string
  auth_check_fields?: string[]
  param_fields?: string[]
}

export interface PluginScheduledActionSpec {
  id: string
  action_id: string
  title?: string
  default_cron?: string
  enable_extra_key?: string
  mode_extra_key?: string
  catchup_after_hour?: number
}

export interface PluginActionSpec {
  id: string
  title: string
  description?: string
  input_schema?: { fields: PluginSchemaField[] }
}

export interface PluginManifest {
  id: string
  category?: string
  display_name: string
  version: string
  api_version: string
  capabilities: string[]
  config_schema?: { fields: PluginSchemaField[] }
  settings_schema?: PluginSettingsSchema
  ui_entry?: PluginUIEntry
  default_policy?: PluginHostPolicyDefaults
  auth_flows?: PluginAuthFlowSpec[]
  actions?: PluginActionSpec[]
  scheduled_actions?: PluginScheduledActionSpec[]
}

export interface PluginDescriptor {
  id: string
  running: boolean
  socket_path?: string
  binary_path?: string
  source?: string
  removable?: boolean
  has_builtin_fallback?: boolean
  manifest: PluginManifest
  error?: string
}

export interface StrmTask {
  name: string
  enabled: boolean
  path: string
  driver_name?: string
  schedule: boolean
  cron_expr: string
  mode: string
  output_dir: string
  strip_prefix?: number
  strm_format: string
  media_type: string
  redirect_port: number
  download_metadata: boolean
  clean_orphans?: boolean
  hexpool_exclude?: boolean
}

export interface UploadTask {
  name: string
  enabled: boolean
  local_path: string
  remote_path: string
  conflict_mode: string
  driver_name?: string
  watch: boolean
  rapid_upload: boolean
  generate_strm: boolean
  strm_task_index: number
  include_exts?: string[]
  exclude_exts?: string[]
  exclude_dirs?: string[]
  delete_after_upload?: boolean
  rapid_cooldown_mode?: string
  rapid_cooldown_minutes?: number[]
}

export interface FileManagerRoot {
  name: string
  path: string
}

export interface BarkNotification {
  name: string
  enabled: boolean
  url: string
}

export interface WebhookNotification {
  name: string
  enabled: boolean
  url: string
  body: string
}

export interface ServerChanNotification {
  name: string
  enabled: boolean
  sendkey: string
  uid: string
  tags: string
  short: string
}

export interface WeChatWorkAppNotification {
  name: string
  enabled: boolean
  corp_id: string
  agent_id: string
  secret: string
  proxy_url: string
  token: string
  encoding_aes_key: string
  admin_users: string
}

export interface EmailNotification {
  enabled: boolean
  host: string
  port: string
  username: string
  password: string
  from: string
}

export interface ProfileData {
  display_name: string
  email: string
  avatar_url: string
  theme: ThemeMode
  ui_theme: UiTheme
}

export type ThemeMode = "system" | "light" | "dark"
export type UiTheme = "default"

export type ConfigValue = string | number | boolean | string[] | BoundEmbyUser[] | BoundEmbyGroup[] | Record<string, string> | CookieEntry[] | Open115Entry[] | PluginInstance[] | StrmTask[] | UploadTask[] | FileManagerRoot[] | BarkNotification[] | WebhookNotification[] | ServerChanNotification[] | WeChatWorkAppNotification[] | EmailNotification | unknown[]

type OrganizerTaskConfig = Record<string, unknown>
type ConfigInput = Partial<ConfigData> & {
  notification?: Partial<ConfigData["notification"]>
}

export interface EmbyMonitorConfig {
  enabled: boolean
  check_interval: number
  alert_threshold: number
  risk_action: "audit" | "stop_session" | "disable_user"
  whitelist: string[]
  ipv6_prefix_length: number
  concurrent_stream: {
    enabled: boolean
    max_streams: number
    risk_action: "audit" | "stop_session" | "disable_user"
    cooldown_seconds: number
  }
  client_control: {
    enabled: boolean
    risk_action: "audit" | "stop_session" | "disable_user"
    cooldown_seconds: number
    rules: { name: string; enabled: boolean; match: string[] }[]
  }
}

export interface AdditionalEmbyServerConfig {
  name: string
  enabled: boolean
  url: string
  api_key: string
  port?: number
}

export interface IPLocationConfig {
  use_geocache: boolean
  timeout: number
  cache_ttl: number
  use_proxy?: boolean
}

export interface EmbyMediaSegmentsConfig {
  enabled: boolean
  introdb_enabled: boolean
  introdb_base_url: string
  todb_enabled: boolean
  todb_base_url: string
  todb_api_key: string
  merge_chapters: boolean
  use_proxy?: boolean
}

export interface ConfigData {
  cookies: {
    cache_ttl: number
    sticky_ttl: number
    qps: number
    download_qps: number
    sign_in_enabled: boolean
    transfer_mode: string
    instant_transfer_dir: string
    transfer_fallback_policy: TransferFallbackPolicy
    group_fallback_policies: Record<string, TransferFallbackPolicy>
    direct_main_emby_users: BoundEmbyUser[]
    direct_main_emby_groups: BoundEmbyGroup[]
    coplay_copy_enabled: boolean
    coplay_copy_dir: string
    coplay_session_ttl: number
    main_cookies: CookieEntry[]
    guest_cookies: CookieEntry[]
  }
  open_platform: {
    client_id: string
    client_secret: string
    redirect_uri: string
    accounts: Open115Entry[]
  }
  plugins: {
    instances: PluginInstance[]
  }
  system: {
    host: string
    public_host: string
    playback_port: number
    proxy: string
    trusted_proxies: string[]
    webhook_api_key: string
  }
  emby: {
    url: string
    api_key: string
    hexgate_strm_path: string
    emby_strm_path: string
    playback_preheat_enabled: boolean
    detail_preheat_enabled: boolean
    detail_preheat_delay_ms: number
    delete_sync_enabled: boolean
    delete_remote_115_enabled: boolean
    event_notify_enabled: boolean
    event_notify_events: string[]
    additional_servers: AdditionalEmbyServerConfig[]
    media_segments: EmbyMediaSegmentsConfig
  }
  emby_monitor: EmbyMonitorConfig
  ip_location: IPLocationConfig
  strm: {
    tasks: StrmTask[]
    output_dir: string
    api_delay_ms: number
    strm_exts: string[]
    metadata_exts: string[]
    life_events: {
      enabled: boolean
      poll_interval_seconds: number
      error_backoff_seconds: number
      init_mode: string
    }
  }
  organizer: {
    tmdb_api_key: string
    language: string
    region: string
    share_transfer: {
      enabled: boolean
      save_path: string
      auto_organize: boolean
      auto_generate_strm: boolean
    }
    tasks: OrganizerTaskConfig[]
  }
  upload: {
    tasks: UploadTask[]
  }
  file_manager: {
    local_roots: FileManagerRoot[]
  }
  admin: {
    user: string
    password: string
  }
  profile: ProfileData
  notification: {
    enabled: boolean
    use_proxy?: boolean
    type: string
    events: string[]
    barks: BarkNotification[]
    webhooks: WebhookNotification[]
    serverchans: ServerChanNotification[]
    wechat_work_apps: WeChatWorkAppNotification[]
    email: EmailNotification
  }
}

const defaultCookieEntry: CookieEntry = {
  name: "",
  enabled: true,
  cookie: "",
  load_balance_enabled: false,
  owner_emby_user_id: "",
  owner_emby_user_name: "",
  personal_transfer_enabled: false,
  bound_emby_users: [],
}

const defaultOpen115Entry: Open115Entry = {
  name: "",
  enabled: true,
  role: "admin",
  refresh_token: "",
  access_token: "",
  expires_in: 0,
  token_obtained_at: 0,
}

export const defaultPluginHostPolicy: PluginHostPolicy = {
  qps: 0,
  download_qps: 0,
  max_concurrent: 0,
  load_balance_enabled: false,
  priority: 0,
  bound_emby_users: [],
}

export function normalizePluginType(raw?: string): string {
  return (raw ?? "").trim().toLowerCase()
}

const NON_STORAGE_PLUGIN_TYPES = new Set([
  "pansou",
  "tg",
  "anime",
  "pt",
  "qbittorrent",
  "transmission",
])

export function isStoragePluginInstance(inst: Pick<PluginInstance, "category" | "type">): boolean {
  const cat = (inst.category ?? "").trim().toLowerCase()
  if (cat) return cat === "storage"
  const t = normalizePluginType(inst.type)
  return !NON_STORAGE_PLUGIN_TYPES.has(t)
}

export const DEFAULT_PLAYBACK_PORT = 2083

export function normalizePortValue(raw: unknown): number {
  const num = Number(raw)
  if (Number.isInteger(num) && num >= 1 && num <= 65535) {
    return num
  }
  return 0
}

export function effectivePlaybackPort(config?: { system?: { playback_port?: number } }): number {
  const port = normalizePortValue(config?.system?.playback_port)
  return port > 0 ? port : DEFAULT_PLAYBACK_PORT
}

const defaultStrmTask: StrmTask = {
  name: "",
  enabled: true,
  path: "",
  driver_name: "",
  schedule: false,
  cron_expr: "0 */6 * * *",
  mode: "skip",
  output_dir: "",
  strm_format: "pickcode",
  media_type: "auto",
  redirect_port: 0,
  download_metadata: false,
  clean_orphans: true,
  hexpool_exclude: false,
}

const defaultUploadTask: UploadTask = {
  name: "",
  enabled: true,
  local_path: "",
  remote_path: "",
  conflict_mode: "skip",
  driver_name: "",
  watch: true,
  rapid_upload: true,
  generate_strm: false,
  strm_task_index: -1,
  include_exts: [],
  exclude_exts: [],
  exclude_dirs: [],
  delete_after_upload: false,
  rapid_cooldown_mode: "deferred",
  rapid_cooldown_minutes: [],
}

export const defaultBarkNotification: BarkNotification = {
  name: "",
  enabled: true,
  url: "",
}

export const defaultWebhookNotification: WebhookNotification = {
  name: "",
  enabled: true,
  url: "",
  body: "",
}

export const defaultServerChanNotification: ServerChanNotification = {
  name: "",
  enabled: true,
  sendkey: "",
  uid: "",
  tags: "Lux",
  short: "",
}

export const defaultWeChatWorkAppNotification: WeChatWorkAppNotification = {
  name: "",
  enabled: true,
  corp_id: "",
  agent_id: "",
  secret: "",
  proxy_url: "",
  token: "",
  encoding_aes_key: "",
  admin_users: "",
}

export const defaultEmailNotification: EmailNotification = {
  enabled: false,
  host: "",
  port: "587",
  username: "",
  password: "",
  from: "",
}

export const DEFAULT_TRANSFER_INBOX_DIR = "/Lux收件箱"

export const defaultConfig: ConfigData = {
  cookies: {
    cache_ttl: 1800,
    sticky_ttl: 14400,
    qps: 0.8,
    download_qps: 1,
    sign_in_enabled: true,
    transfer_mode: "on",
    instant_transfer_dir: "/Lux",
    transfer_fallback_policy: "fallback_main",
    group_fallback_policies: {},
    direct_main_emby_users: [],
    direct_main_emby_groups: [],
    coplay_copy_enabled: false,
    coplay_copy_dir: "同播复制缓存",
    coplay_session_ttl: 14400,
    main_cookies: [],
    guest_cookies: [],
  },
  open_platform: {
    client_id: "",
    client_secret: "",
    redirect_uri: "",
    accounts: [],
  },
  plugins: {
    instances: [],
  },
  system: {
    host: "",
    public_host: "",
    playback_port: 0,
    proxy: "",
    trusted_proxies: [],
    webhook_api_key: "",
  },
  emby: {
    url: "",
    api_key: "",
    hexgate_strm_path: "/strm",
    emby_strm_path: "/strm",
    playback_preheat_enabled: true,
    detail_preheat_enabled: true,
    detail_preheat_delay_ms: 800,
    delete_sync_enabled: false,
    delete_remote_115_enabled: false,
    event_notify_enabled: false,
    event_notify_events: [
      "playback.start",
      "playback.pause",
      "playback.resume",
      "playback.stop",
      "library.new",
      "library.deleted",
      "library.scan",
    ],
    additional_servers: [],
    media_segments: {
      enabled: true,
      introdb_enabled: true,
      introdb_base_url: "https://api.introdb.app",
      todb_enabled: false,
      todb_base_url: "https://api.theintrodb.org",
      todb_api_key: "",
      merge_chapters: true,
      use_proxy: false,
    },
  },
  emby_monitor: {
    enabled: false,
    check_interval: 10,
    alert_threshold: 2,
    risk_action: "disable_user",
    whitelist: ["admin"],
    ipv6_prefix_length: 64,
    concurrent_stream: {
      enabled: false,
      max_streams: 1,
      risk_action: "stop_session",
      cooldown_seconds: 60,
    },
    client_control: {
      enabled: false,
      risk_action: "audit",
      cooldown_seconds: 300,
      rules: [],
    },
  },
  ip_location: {
    use_geocache: false,
    timeout: 10,
    cache_ttl: 86400,
    use_proxy: false,
  },
  strm: {
    tasks: [],
    output_dir: "/strm",
    api_delay_ms: 2000,
    strm_exts: [".mkv", ".mp4", ".avi", ".mov", ".wmv", ".webm", ".m4v", ".ts", ".m2ts", ".iso", ".mp3", ".flac", ".wav", ".aac", ".ogg", ".wma", ".m4a", ".ape", ".opus", ".alac", ".dsf", ".dff"],
    metadata_exts: [".ass", ".srt", ".ssa", ".sub", ".idx", ".vtt", ".nfo", ".jpg", ".jpeg", ".png"],
    life_events: {
      enabled: false,
      poll_interval_seconds: 1800,
      error_backoff_seconds: 30,
      init_mode: "latest",
    },
  },
  organizer: {
    tmdb_api_key: "",
    language: "zh-CN",
    region: "CN",
    share_transfer: {
      enabled: false,
      save_path: DEFAULT_TRANSFER_INBOX_DIR,
      auto_organize: true,
      auto_generate_strm: true,
    },
    tasks: [],
  },
  upload: {
    tasks: [],
  },
  file_manager: {
    local_roots: [
      { name: "媒体目录", path: "/media" },
      { name: "STRM目录", path: "/strm" },
    ],
  },
  admin: {
    user: "admin",
    password: "admin123",
  },
  profile: {
    display_name: "admin",
    email: "",
    avatar_url: "",
    theme: "dark",
    ui_theme: "default",
  },
  notification: {
    enabled: false,
    use_proxy: false,
    type: "all",
    events: ["playback", "strm", "organizer", "upload", "account", "emby", "system"],
    barks: [],
    webhooks: [],
    serverchans: [],
    wechat_work_apps: [],
    email: defaultEmailNotification,
  },
}

export function mergeDefaults(data: ConfigInput = {}): ConfigData {
  const raw = (data ?? {}) as Record<string, unknown>
  const rawPlugins = (data?.plugins ?? {}) as Record<string, unknown>
  return {
    ...(raw as Partial<ConfigData>),
    cookies: {
      ...((data?.cookies ?? {}) as Record<string, unknown>),
      cache_ttl: data?.cookies?.cache_ttl ?? defaultConfig.cookies.cache_ttl,
      sticky_ttl: data?.cookies?.sticky_ttl ?? defaultConfig.cookies.sticky_ttl,
      qps: data?.cookies?.qps ?? defaultConfig.cookies.qps,
      download_qps: data?.cookies?.download_qps ?? defaultConfig.cookies.download_qps,
      sign_in_enabled: data?.cookies?.sign_in_enabled ?? defaultConfig.cookies.sign_in_enabled,
      transfer_mode: data?.cookies?.transfer_mode === "off" ? "off" : "on",
      instant_transfer_dir: data?.cookies?.instant_transfer_dir ?? defaultConfig.cookies.instant_transfer_dir,
      transfer_fallback_policy: data?.cookies?.transfer_fallback_policy === "strict_no_main" ? "strict_no_main" : "fallback_main",
      group_fallback_policies: Object.fromEntries(
        Object.entries(data?.cookies?.group_fallback_policies ?? {})
          .filter(([k]) => Boolean(k.trim()))
          .map(([k, v]) => [k.trim(), v === "strict_no_main" ? "strict_no_main" : "fallback_main"]),
      ),
      direct_main_emby_users: Array.isArray(data?.cookies?.direct_main_emby_users)
        ? data.cookies.direct_main_emby_users.filter(u => Boolean(u?.id))
        : [],
      direct_main_emby_groups: Array.isArray(data?.cookies?.direct_main_emby_groups)
        ? data.cookies.direct_main_emby_groups.filter(g => Boolean(g?.id))
        : [],
      coplay_copy_enabled: data?.cookies?.coplay_copy_enabled ?? defaultConfig.cookies.coplay_copy_enabled,
      coplay_copy_dir: data?.cookies?.coplay_copy_dir ?? defaultConfig.cookies.coplay_copy_dir,
      coplay_session_ttl: data?.cookies?.coplay_session_ttl ?? defaultConfig.cookies.coplay_session_ttl,
      main_cookies: data.cookies?.main_cookies?.map(e => ({ ...defaultCookieEntry, ...e })) ?? [],
      guest_cookies: data.cookies?.guest_cookies?.map(e => ({
        ...defaultCookieEntry,
        ...e,
        public_pool_scope: e.public_pool_scope === "groups" ? "groups" : (e.public_pool_scope === "all" ? "all" : ""),
        public_pool_groups: Array.isArray(e.public_pool_groups) ? e.public_pool_groups.filter(g => Boolean(g?.id)) : [],
        bound_emby_groups: Array.isArray(e.bound_emby_groups) ? e.bound_emby_groups.filter(g => Boolean(g?.id)) : [],
      })) ?? [],
    },
    open_platform: {
      ...((data?.open_platform ?? {}) as Record<string, unknown>),
      client_id: data?.open_platform?.client_id ?? "",
      client_secret: data?.open_platform?.client_secret ?? "",
      redirect_uri: data?.open_platform?.redirect_uri ?? "",
      accounts: data.open_platform?.accounts?.map(e => ({ ...defaultOpen115Entry, ...e })) ?? [],
    },
    plugins: {
      ...rawPlugins,
      instances: (Array.isArray(data?.plugins?.instances) ? data.plugins.instances : []).map((inst, idx) => {
        const pType = normalizePluginType(inst.type) || "webdav"
        const name = (inst.name ?? "").trim()
        return {
          ...inst,
          id: inst.id?.trim() || `${pType}-${name || idx + 1}`,
          name,
          type: pType,
          enabled: Boolean(inst.enabled),
          base_url: inst.base_url ?? "",
          root_path: inst.root_path ?? "/",
          username: inst.username ?? "",
          password: inst.password ?? "",
          token: inst.token ?? "",
          stream_mode: inst.stream_mode ?? "auto",
          insecure_tls: Boolean(inst.insecure_tls),
          use_proxy: Boolean(inst.use_proxy),
          extra: inst.extra ?? {},
          host_policy: {
            ...defaultPluginHostPolicy,
            ...inst.host_policy,
            bound_emby_users: Array.isArray(inst.host_policy?.bound_emby_users)
              ? inst.host_policy.bound_emby_users.filter(u => Boolean(u?.id))
              : [],
          },
        }
      }),
    },
    system: {
      ...((data?.system ?? {}) as Record<string, unknown>),
      host: data?.system?.host ?? defaultConfig.system.host,
      public_host: data?.system?.public_host ?? defaultConfig.system.public_host,
      playback_port: normalizePortValue(data?.system?.playback_port),
      proxy: data?.system?.proxy ?? defaultConfig.system.proxy,
      trusted_proxies: Array.isArray(data?.system?.trusted_proxies)
        ? data.system.trusted_proxies.map(item => String(item).trim()).filter(Boolean)
        : defaultConfig.system.trusted_proxies,
      webhook_api_key: data?.system?.webhook_api_key ?? defaultConfig.system.webhook_api_key,
    },
    emby: {
      ...((data?.emby ?? {}) as Record<string, unknown>),
      url: data?.emby?.url ?? defaultConfig.emby.url,
      api_key: data?.emby?.api_key ?? defaultConfig.emby.api_key,
      hexgate_strm_path: data?.emby?.hexgate_strm_path ?? defaultConfig.emby.hexgate_strm_path,
      emby_strm_path: data?.emby?.emby_strm_path ?? data?.emby?.hexgate_strm_path ?? defaultConfig.emby.emby_strm_path,
      playback_preheat_enabled: data?.emby?.playback_preheat_enabled ?? defaultConfig.emby.playback_preheat_enabled,
      detail_preheat_enabled: data?.emby?.detail_preheat_enabled ?? defaultConfig.emby.detail_preheat_enabled,
      detail_preheat_delay_ms: data?.emby?.detail_preheat_delay_ms ?? defaultConfig.emby.detail_preheat_delay_ms,
      delete_sync_enabled: data?.emby?.delete_sync_enabled ?? defaultConfig.emby.delete_sync_enabled,
      delete_remote_115_enabled: data?.emby?.delete_remote_115_enabled ?? defaultConfig.emby.delete_remote_115_enabled,
      event_notify_enabled: data?.emby?.event_notify_enabled ?? defaultConfig.emby.event_notify_enabled,
      event_notify_events: data?.emby?.event_notify_events ?? defaultConfig.emby.event_notify_events,
      additional_servers: Array.isArray(data?.emby?.additional_servers) ? data.emby.additional_servers : defaultConfig.emby.additional_servers,
      media_segments: {
        enabled: data?.emby?.media_segments?.enabled ?? defaultConfig.emby.media_segments.enabled,
        introdb_enabled: data?.emby?.media_segments?.introdb_enabled ?? defaultConfig.emby.media_segments.introdb_enabled,
        introdb_base_url: data?.emby?.media_segments?.introdb_base_url ?? defaultConfig.emby.media_segments.introdb_base_url,
        todb_enabled: data?.emby?.media_segments?.todb_enabled ?? defaultConfig.emby.media_segments.todb_enabled,
        todb_base_url: data?.emby?.media_segments?.todb_base_url ?? defaultConfig.emby.media_segments.todb_base_url,
        todb_api_key: data?.emby?.media_segments?.todb_api_key ?? defaultConfig.emby.media_segments.todb_api_key,
        merge_chapters: data?.emby?.media_segments?.merge_chapters ?? defaultConfig.emby.media_segments.merge_chapters,
        use_proxy: Boolean(data?.emby?.media_segments?.use_proxy),
      },
    },
    emby_monitor: {
      ...((data?.emby_monitor ?? {}) as Record<string, unknown>),
      enabled: data?.emby_monitor?.enabled ?? defaultConfig.emby_monitor.enabled,
      check_interval: data?.emby_monitor?.check_interval ?? defaultConfig.emby_monitor.check_interval,
      alert_threshold: data?.emby_monitor?.alert_threshold ?? defaultConfig.emby_monitor.alert_threshold,
      risk_action: data?.emby_monitor?.risk_action ?? defaultConfig.emby_monitor.risk_action,
      whitelist: data?.emby_monitor?.whitelist ?? defaultConfig.emby_monitor.whitelist,
      ipv6_prefix_length: data?.emby_monitor?.ipv6_prefix_length ?? defaultConfig.emby_monitor.ipv6_prefix_length,
      concurrent_stream: {
        enabled: data?.emby_monitor?.concurrent_stream?.enabled ?? defaultConfig.emby_monitor.concurrent_stream.enabled,
        max_streams: data?.emby_monitor?.concurrent_stream?.max_streams ?? defaultConfig.emby_monitor.concurrent_stream.max_streams,
        risk_action: data?.emby_monitor?.concurrent_stream?.risk_action ?? defaultConfig.emby_monitor.concurrent_stream.risk_action,
        cooldown_seconds: data?.emby_monitor?.concurrent_stream?.cooldown_seconds ?? defaultConfig.emby_monitor.concurrent_stream.cooldown_seconds,
      },
      client_control: {
        enabled: data?.emby_monitor?.client_control?.enabled ?? defaultConfig.emby_monitor.client_control.enabled,
        risk_action: data?.emby_monitor?.client_control?.risk_action ?? defaultConfig.emby_monitor.client_control.risk_action,
        cooldown_seconds: data?.emby_monitor?.client_control?.cooldown_seconds ?? defaultConfig.emby_monitor.client_control.cooldown_seconds,
        rules: data?.emby_monitor?.client_control?.rules ?? defaultConfig.emby_monitor.client_control.rules,
      },
    },
    ip_location: {
      ...((data?.ip_location ?? {}) as Record<string, unknown>),
      use_geocache: data?.ip_location?.use_geocache ?? defaultConfig.ip_location.use_geocache,
      timeout: data?.ip_location?.timeout ?? defaultConfig.ip_location.timeout,
      cache_ttl: data?.ip_location?.cache_ttl ?? defaultConfig.ip_location.cache_ttl,
      use_proxy: Boolean(data?.ip_location?.use_proxy),
    },
    strm: {
      ...((data?.strm ?? {}) as Record<string, unknown>),
      tasks: data.strm?.tasks?.map(e => {
        const task = e as Partial<StrmTask>
        return {
          ...task,
          name: task.name ?? defaultStrmTask.name,
          enabled: task.enabled ?? defaultStrmTask.enabled,
          path: task.path ?? defaultStrmTask.path,
          driver_name: task.driver_name ?? "",
          schedule: task.schedule ?? defaultStrmTask.schedule,
          mode: task.mode ?? defaultStrmTask.mode,
          output_dir: task.output_dir ?? defaultStrmTask.output_dir,
          strip_prefix: task.strip_prefix ?? 0,
          download_metadata: task.download_metadata ?? defaultStrmTask.download_metadata,
          clean_orphans: task.clean_orphans ?? true,
          hexpool_exclude: Boolean(task.hexpool_exclude),
          strm_format: task?.strm_format || "pickcode",
          media_type: task?.media_type || "auto",
          redirect_port: normalizePortValue(task?.redirect_port),
          cron_expr: task?.cron_expr || "0 */6 * * *",
        }
      }) ?? [],
      output_dir: data?.strm?.output_dir ?? defaultConfig.strm.output_dir,
      api_delay_ms: data?.strm?.api_delay_ms ?? defaultConfig.strm.api_delay_ms,
      strm_exts: data?.strm?.strm_exts ?? defaultConfig.strm.strm_exts,
      metadata_exts: data?.strm?.metadata_exts ?? defaultConfig.strm.metadata_exts,
      life_events: {
        enabled: data?.strm?.life_events?.enabled ?? defaultConfig.strm.life_events.enabled,
        poll_interval_seconds: data?.strm?.life_events?.poll_interval_seconds ?? defaultConfig.strm.life_events.poll_interval_seconds,
        error_backoff_seconds: data?.strm?.life_events?.error_backoff_seconds ?? defaultConfig.strm.life_events.error_backoff_seconds,
        init_mode: data?.strm?.life_events?.init_mode ?? defaultConfig.strm.life_events.init_mode,
      },
    },
    organizer: {
      ...((data?.organizer ?? {}) as Record<string, unknown>),
      tmdb_api_key: data?.organizer?.tmdb_api_key ?? defaultConfig.organizer.tmdb_api_key,
      language: data?.organizer?.language ?? defaultConfig.organizer.language,
      region: data?.organizer?.region ?? defaultConfig.organizer.region,
      share_transfer: {
        ...((data?.organizer?.share_transfer ?? {}) as Record<string, unknown>),
        enabled: data?.organizer?.share_transfer?.enabled ?? defaultConfig.organizer.share_transfer.enabled,
        save_path: DEFAULT_TRANSFER_INBOX_DIR,
        auto_organize: data?.organizer?.share_transfer?.auto_organize ?? defaultConfig.organizer.share_transfer.auto_organize,
        auto_generate_strm: data?.organizer?.share_transfer?.auto_generate_strm ?? defaultConfig.organizer.share_transfer.auto_generate_strm,
      },
      tasks: data?.organizer?.tasks ?? [],
    },
    upload: {
      tasks: data.upload?.tasks?.map(e => ({
        ...defaultUploadTask,
        ...e,
        include_exts: Array.isArray(e?.include_exts) ? e.include_exts : [],
        exclude_exts: Array.isArray(e?.exclude_exts) ? e.exclude_exts : [],
        exclude_dirs: Array.isArray(e?.exclude_dirs) ? e.exclude_dirs : [],
        delete_after_upload: Boolean(e?.delete_after_upload),
        rapid_cooldown_mode: typeof e?.rapid_cooldown_mode === "string" && e.rapid_cooldown_mode.trim() ? e.rapid_cooldown_mode.trim() : "deferred",
        rapid_cooldown_minutes: Array.isArray(e?.rapid_cooldown_minutes)
          ? e.rapid_cooldown_minutes.filter((n): n is number => typeof n === "number" && Number.isFinite(n) && n > 0)
          : [],
      })) ?? [],
    },
    file_manager: {
      local_roots: data.file_manager?.local_roots ?? defaultConfig.file_manager.local_roots,
    },
    admin: {
      user: data?.admin?.user ?? defaultConfig.admin.user,
      password: data?.admin?.password ?? defaultConfig.admin.password,
    },
    profile: {
      display_name: data?.profile?.display_name ?? data?.admin?.user ?? defaultConfig.profile.display_name,
      email: data?.profile?.email ?? defaultConfig.profile.email,
      avatar_url: data?.profile?.avatar_url ?? defaultConfig.profile.avatar_url,
      theme: normalizeTheme(data?.profile?.theme),
      ui_theme: normalizeUiTheme(data?.profile?.ui_theme),
    },
    notification: {
      enabled: data?.notification?.enabled ?? defaultConfig.notification.enabled,
      use_proxy: Boolean(data?.notification?.use_proxy),
      type: data?.notification?.type ?? defaultConfig.notification.type,
      events: data?.notification?.events ?? defaultConfig.notification.events,
      barks: mergeBarkNotifications(data?.notification),
      webhooks: mergeWebhookNotifications(data?.notification),
      serverchans: mergeServerChanNotifications(data?.notification),
      wechat_work_apps: mergeWeChatWorkAppNotifications(data?.notification),
      email: { ...defaultEmailNotification, ...(data?.notification?.email ?? {}) },
    },
  }
}

function mergeBarkNotifications(notification?: ConfigInput["notification"]): BarkNotification[] {
  return notification?.barks?.map((e, i) => ({
    ...defaultBarkNotification,
    ...e,
    name: e?.name || `通知 #${i + 1}`,
  })) ?? []
}

function mergeWebhookNotifications(notification?: ConfigInput["notification"]): WebhookNotification[] {
  return notification?.webhooks?.map((e, i) => ({
    ...defaultWebhookNotification,
    ...e,
    name: e?.name || `通知 #${(notification?.barks?.length ?? 0) + i + 1}`,
  })) ?? []
}

function mergeServerChanNotifications(notification?: ConfigInput["notification"]): ServerChanNotification[] {
  return notification?.serverchans?.map((e, i) => ({
    ...defaultServerChanNotification,
    ...e,
    name: e?.name || `通知 #${(notification?.barks?.length ?? 0) + (notification?.webhooks?.length ?? 0) + i + 1}`,
  })) ?? []
}

function mergeWeChatWorkAppNotifications(notification?: ConfigInput["notification"]): WeChatWorkAppNotification[] {
  return notification?.wechat_work_apps?.map((e, i) => ({
    ...defaultWeChatWorkAppNotification,
    ...e,
    name: e?.name || `通知 #${(notification?.barks?.length ?? 0) + (notification?.webhooks?.length ?? 0) + (notification?.serverchans?.length ?? 0) + i + 1}`,
  })) ?? []
}

export function updateConfigByPath(config: ConfigData, path: string[], value: ConfigValue): ConfigData {
  const next = structuredClone(config)
  let current: Record<string, unknown> = next as unknown as Record<string, unknown>
  for (let i = 0; i < path.length - 1; i++) {
    current = current[path[i]] as Record<string, unknown>
  }
  current[path[path.length - 1]] = value
  return next
}

export function normalizeTheme(value: unknown): ThemeMode {
  return value === "light" || value === "dark" || value === "system" ? value : "dark"
}

export function normalizeUiTheme(value?: unknown): UiTheme {
  void value
  return "default"
}

export function getErrorMessage(err: unknown, fallback = "请求失败"): string {
  return err instanceof Error ? err.message : fallback
}

export function hasActive115Cookie(config: { cookies?: { main_cookies?: Array<Pick<CookieEntry, "enabled" | "cookie">> } }): boolean {
  return (config.cookies?.main_cookies ?? []).some(entry => (
    entry.enabled &&
    entry.cookie.trim() !== "" &&
    !entry.cookie.includes("请填写")
  ))
}

function isPluginInstanceActive(entry: Pick<PluginInstance, "enabled" | "name" | "category" | "type" | "base_url">): boolean {
  if (!entry.enabled || !(entry.name ?? "").trim()) return false
  if (!isStoragePluginInstance(entry)) return false
  const t = normalizePluginType(entry.type)
  if (!t || t === "115") return false
  if (t === "webdav" || t === "openlist") {
    return (entry.base_url ?? "").trim() !== ""
  }
  return true
}

export function hasActiveStorage(config: {
  plugins?: { instances?: Array<Pick<PluginInstance, "enabled" | "name" | "category" | "type" | "base_url">> }
}): boolean {
  return (config.plugins?.instances ?? []).some(isPluginInstanceActive)
}

export function hasActiveCloudStorage(config: {
  cookies?: { main_cookies?: Array<Pick<CookieEntry, "enabled" | "cookie">> }
  plugins?: { instances?: Array<Pick<PluginInstance, "enabled" | "name" | "category" | "type" | "base_url">> }
}): boolean {
  return hasActive115Cookie(config) || hasActiveStorage(config)
}

export interface CloudDriverOption {
  value: string
  label: string
  kind: "115" | StorageType
  aliases?: string[]
  cookieCount?: number
}

const KNOWN_115_APP_SUFFIXES = [
  "115 Android",
  "115 iOS",
  "115 iPad",
  "115 客户端",
  "115 桌面端",
  "微信小程序",
  "支付宝小程序",
  "QAndroid",
  "Android",
  "网页版",
  "iOS",
  "TV",
]

export function extract115CookieUID(cookie: string | undefined): string {
  if (!cookie) return ""
  for (const part of cookie.split(";")) {
    const idx = part.indexOf("=")
    if (idx <= 0) continue
    const key = part.slice(0, idx).trim()
    if (key.toLowerCase() !== "uid") continue
    const rawVal = part.slice(idx + 1).trim()
    if (!rawVal) continue
    const underscore = rawVal.indexOf("_")
    const uid = (underscore > 0 ? rawVal.slice(0, underscore) : rawVal).trim()
    if (uid) return uid
  }
  return ""
}

export function strip115CookieAppSuffix(name: string | undefined): string {
  const trimmed = (name || "").trim()
  if (!trimmed) return ""
  const lower = trimmed.toLowerCase()
  for (const suffix of KNOWN_115_APP_SUFFIXES) {
    const lowerSuffix = suffix.toLowerCase()
    if (!lower.endsWith(lowerSuffix)) continue
    const prefixLen = trimmed.length - suffix.length
    if (prefixLen <= 0) continue
    const before = trimmed.slice(0, prefixLen)
    if (!/[\s\t]$/.test(before)) continue
    const cleaned = before.trim()
    if (cleaned) return cleaned
  }
  return trimmed
}

export function listCloudDriverOptions(config: {
  cookies?: { main_cookies?: Array<{ name?: string; enabled: boolean; cookie: string }> }
  plugins?: { instances?: Array<Pick<PluginInstance, "name" | "category" | "type" | "enabled" | "base_url">> }
}): CloudDriverOption[] {
  const options: CloudDriverOption[] = []

  type AccountGroup = {
    uid: string
    firstMainIndex: number
    rawNames: string[]
    aliases: string[]
    aliasSet: Set<string>
    cookieCount: number
  }
  const addAlias = (group: AccountGroup, value: string) => {
    const v = value.trim()
    if (!v) return
    const key = v.toLowerCase()
    if (group.aliasSet.has(key)) return
    group.aliasSet.add(key)
    group.aliases.push(v)
  }

  const groups: AccountGroup[] = []
  const byUID = new Map<string, AccountGroup>()
  const mainCookies = config.cookies?.main_cookies ?? []
  let activeIdx = 0

  mainCookies.forEach((entry, index) => {
    if (!entry.enabled || entry.cookie.trim() === "" || entry.cookie.includes("请填写")) return
    const uid = extract115CookieUID(entry.cookie)
    const rawName = entry.name?.trim() || ""
    let group = uid ? byUID.get(uid) : undefined
    if (group) {
      group.cookieCount += 1
      if (rawName) {
        group.rawNames.push(rawName)
        addAlias(group, rawName)
      }
      addAlias(group, `cookie:${activeIdx}`)
      addAlias(group, `cookie:${index}`)
      addAlias(group, `cookie#${index + 1}`)
      activeIdx += 1
      return
    }
    group = {
      uid,
      firstMainIndex: index,
      rawNames: rawName ? [rawName] : [],
      aliases: [],
      aliasSet: new Set<string>(),
      cookieCount: 1,
    }
    if (rawName) {
      addAlias(group, rawName)
    } else {
      addAlias(group, `主账号 #${index + 1}`)
    }
    addAlias(group, `cookie:${activeIdx}`)
    addAlias(group, `cookie:${index}`)
    addAlias(group, `cookie#${index + 1}`)
    addAlias(group, `admin#${activeIdx + 1}`)
    if (uid) {
      addAlias(group, `uid:${uid}`)
      addAlias(group, `cookie:uid:${uid}`)
      byUID.set(uid, group)
    }
    groups.push(group)
    activeIdx += 1
  })

  // Disabled sibling cookies sharing the same UID still map to the active account.
  mainCookies.forEach(entry => {
    if (entry.enabled && entry.cookie.trim() !== "" && !entry.cookie.includes("请填写")) return
    const uid = extract115CookieUID(entry.cookie)
    if (!uid) return
    const group = byUID.get(uid)
    const rawName = entry.name?.trim() || ""
    if (group && rawName) {
      addAlias(group, rawName)
      const stripped = strip115CookieAppSuffix(rawName)
      if (stripped) addAlias(group, stripped)
    }
  })

  const strippedNames = groups.map((group) => {
    const rawPrimary = group.rawNames[0] || ""
    return strip115CookieAppSuffix(rawPrimary) || `主账号 #${group.firstMainIndex + 1}`
  })
  const nameCounts = new Map<string, number>()
  strippedNames.forEach(name => {
    const key = name.toLowerCase()
    nameCounts.set(key, (nameCounts.get(key) ?? 0) + 1)
  })

  groups.forEach((group, idx) => {
    let displayName = strippedNames[idx]
    const rawPrimary = group.rawNames[0] || ""
    if ((nameCounts.get(displayName.toLowerCase()) ?? 0) > 1) {
      if (rawPrimary && rawPrimary.toLowerCase() !== displayName.toLowerCase()) {
        displayName = rawPrimary
      } else if (group.uid) {
        displayName = `${displayName} (UID ${group.uid})`
      }
    }
    addAlias(group, displayName)
    if (!strip115CookieAppSuffix(rawPrimary)) {
      addAlias(group, `管理员账号 #${idx + 1}`)
      addAlias(group, `主账号 #${group.firstMainIndex + 1}`)
    }
    options.push({
      value: displayName,
      label: `${displayName}（115 账号）`,
      kind: "115",
      aliases: group.aliases,
      cookieCount: group.cookieCount,
    })
  })

  ;(config.plugins?.instances ?? []).forEach(entry => {
    if (!isPluginInstanceActive(entry)) return
    const kind = normalizePluginType(entry.type) || "webdav"
    const displayKind = kind === "openlist" ? "OpenList" : kind === "webdav" ? "WebDAV" : kind.toUpperCase()
    const trimmedName = entry.name.trim()
    options.push({
      value: trimmedName,
      label: `${trimmedName}（${displayKind}）`,
      kind,
      aliases: [trimmedName, `storage:${trimmedName}`, `plugin:${trimmedName}`],
    })
  })
  return options
}

export function resolveCloudDriverOptionValue(
  options: CloudDriverOption[],
  rawValue: string | undefined,
): string {
  const trimmed = (rawValue || "").trim()
  if (!trimmed) return ""
  const lower = trimmed.toLowerCase()
  const exact = options.find(opt => opt.value.toLowerCase() === lower)
  if (exact) return exact.value
  const aliased = options.find(opt => opt.aliases?.some(alias => alias.toLowerCase() === lower))
  if (aliased) return aliased.value
  return trimmed
}

export function formatCloudDriverDisplayName(
  options: CloudDriverOption[],
  rawValue: string | undefined,
  fallback: string,
): string {
  const trimmed = (rawValue || "").trim()
  if (!trimmed) return fallback
  return resolveCloudDriverOptionValue(options, trimmed)
}

export function formatSize(bytes: number): string {
  if (bytes <= 0) return "0 B"
  const units = ["B", "KB", "MB", "GB", "TB", "PB"]
  const i = Math.floor(Math.log(bytes) / Math.log(1024))
  return (bytes / Math.pow(1024, i)).toFixed(2) + " " + units[i]
}

export function normalizePublicHost(host: string): string {
  const trimmed = host.trim()
  if (!trimmed) return ""
  if (/^https?:\/\//i.test(trimmed)) return trimmed.replace(/\/+$/, "")
  return `http://${trimmed.replace(/\/+$/, "")}`
}
