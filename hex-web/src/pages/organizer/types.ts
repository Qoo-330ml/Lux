/**
 * 整理页面的共享类型。
 *
 * 拆分自 `Organizer.tsx`：纯搬迁，字段名、顺序与可选性保持原样。
 */

export interface OrganizerTask {
  name: string
  enabled: boolean
  task_type: string
  local_mode: string
  driver_name?: string
  metadata: LocalMetadataConfig
  source_path: string
  movie_dest_path: string
  tv_dest_path: string
  auto_generate_strm: boolean
  strm_task_index: number
  schedule: boolean
  cron_expr: string
  dry_run: boolean
  min_video_size_mb: number
  naming_mode?: "" | "global" | "custom"
  movie_naming_fields: string[]
  tv_naming_fields: string[]
}

export interface LocalMetadataConfig {
  enabled: boolean
  nfo: boolean
  poster: boolean
  backdrop: boolean
  banner: boolean
  logo: boolean
  thumb: boolean
  disc: boolean
  fanart_api_key: string
}

export interface OrganizerRecord {
  id: number
  task_index: number
  task_name: string
  media_type: "movie" | "tv"
  status: string
  original_name: string
  original_path: string
  current_path: string
  target_name: string
  target_path: string
  tmdb_id: number
  tmdb_title: string
  tmdb_year: number
  season: number
  episode: number
  message: string
  manual_override: boolean
  created_at: string
  updated_at: string
}

export interface TMDBResult {
  ID: number
  Title: string
  Year: number
  Type: string
}

export interface OrganizerRecordGroup {
  key: string
  type: "group"
  records: OrganizerRecord[]
}

export type OrganizerRecordRow = OrganizerRecord | OrganizerRecordGroup

/** `/api/config` 里的 STRM 任务摘要（原 OrganizerConfig.strm.tasks 内联结构） */
export type OrganizerStrmTask = {
  name?: string
  path?: string
  enabled?: boolean
}

/** 分享转存配置（原 `typeof defaultShareTransfer`，字段与默认值一一对应） */
export type ShareTransferConfig = {
  enabled: boolean
  save_path: string
  auto_organize: boolean
  auto_generate_strm: boolean
}

export interface OrganizerConfig {
  cookies?: {
    main_cookies?: Array<{
      name?: string
      enabled: boolean
      cookie: string
    }>
  }
  storages?: Array<{
    name: string
    type: "webdav" | "openlist"
    enabled: boolean
    base_url: string
  }>
  system?: {
    public_host?: string
    webhook_api_key?: string
  }
  strm?: {
    tasks?: OrganizerStrmTask[]
  }
  organizer: {
    tmdb_api_key: string
    language: string
    region: string
    share_transfer: ShareTransferConfig
    tasks: OrganizerTask[]
  }
  [key: string]: unknown
}
