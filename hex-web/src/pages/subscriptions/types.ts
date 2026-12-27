export type HealthCheckItem = {
  key: string
  label: string
  status: "ok" | "warn" | "error"
  detail: string
  fix_section?: string
}

export type HealthReport = {
  status: "ok" | "warn" | "error"
  narrative: string
  checks: HealthCheckItem[]
}

export type DiscoverCard = {
  kind: "movie" | "tv"
  tmdb_id: number
  douban_id?: string
  title: string
  original_title?: string
  year: number
  release_date?: string
  overview?: string
  poster_path?: string
  original_language?: string
  origin_countries?: string[]
  genre_ids?: number[]
  vote_average?: number
  subscribed: boolean
  subscription_id?: number
  subscription_state?: string
  emby_episode_count?: number
}

export type SmartPolicy = {
  target_resolution: string
  target_source: string
  strict_resolution: boolean
  allow_upgrade: boolean
  watchable_languages: string[]
  movie_wait_hours: number
  episode_wait_hours: number
  exclude_dv_p5: boolean
}

export type SmartHabit = {
  id: string
  scope_label: string
  kind?: string
  country?: string
  genre_id?: number
  resolution?: string
  source_tier?: string
  updated_at?: string
}

export type SmartMemoryView = {
  watchable_languages: string[]
  defaults: SmartPolicy
  habits: SmartHabit[]
  revision: number
}

export type RuleScope = {
  kinds?: string[]
  origin_countries?: string[]
  genre_ids?: number[]
}

export type RuleSetSpec = {
  resolutions?: string[]
  source_tiers?: string[]
  video_codecs?: string[]
  hdr_allowed?: string[]
  exclude_dv_p5?: boolean
  subtitle_languages?: string[]
  audio_languages?: string[]
  min_seeders?: number
  free_only?: boolean
  exclude_hr?: boolean
  delivery_order?: string[]
}

export type RuleSetView = {
  id: number
  name: string
  is_default: boolean
  priority: number
  scope: RuleScope
  spec: RuleSetSpec
  upgrade_enabled: boolean
  upgrade_ladder: string[]
  updated_at?: string
}

export type PrepareSeasonSummary = {
  season_number: number
  name: string
  air_date?: string
  episode_count: number
  aired_count: number
  emby_owned: number
}

export type PrepareSourceOption = {
  id: string
  name: string
  plugin_type: string
  capabilities?: string[]
}

export type PrepareSubscriptionResult = {
  kind: "movie" | "tv"
  tmdb_id: number
  title: string
  original_title?: string
  year: number
  original_language?: string
  origin_countries?: string[]
  genre_ids?: number[]
  status?: string
  release_date?: string
  poster_path?: string
  existing_subscription_id?: number
  seasons: PrepareSeasonSummary[]
  emby_owned_total: number
  matched_rule_set_id?: number
  matched_rule_set_name?: string
  smart_policy: SmartPolicy
  smart_explanation: string
  default_storage_id: string
  default_delivery_order: string[]
  available_sources?: PrepareSourceOption[]
  global_source_order?: string[]
}

export type EpisodeHint = {
  season_number: number
  known_count: number
  floor?: number
  suggested: number
  site_episode?: number
  site_title?: string
  douban_count?: number
}

export type NextEpisodeSummary = {
  season_number: number
  episode_number: number
  name?: string
  air_date: string
}

export type ScheduleEntry = {
  subscription_id: number
  media_item_id: number
  kind: "movie" | "tv"
  tmdb_id: number
  title: string
  poster_path?: string
  subscription_status: "active" | "paused" | "completed"
  wanted_id: number
  season_number: number
  episode_number: number
  episode_name?: string
  air_date: string
  status: string
  in_scope: boolean
  emby_synced: boolean
  selection_state?: WantedSelectionState
}

export type SubscriptionSummary = {
  id: number
  media_item_id: number
  kind: "movie" | "tv"
  tmdb_id: number
  title: string
  original_title?: string
  year: number
  poster_path?: string
  media_status?: string
  status: "active" | "paused" | "completed"
  selection_mode: "smart" | "rule"
  rule_set_id?: number
  rule_set_name?: string
  target_storage_id: string
  playback_storage_id?: string
  delivery_order: string[]
  upgrade_enabled: boolean
  follow_future: boolean
  total_units: number
  fulfilled_units: number
  waiting_units: number
  missing_units: number
  upgrading_units?: number
  next_expected_import_at?: string
  next_episode?: NextEpisodeSummary
  pending_hints?: EpisodeHint[]
  last_activity_at: string
  created_at: string
}

export type QualitySnapshot = {
  v: number
  resolution?: string
  source_tier?: string
  hdr?: string[]
  video_codec?: string
  release_group?: string
  platforms?: string[]
  subtitle_languages?: string[]
  audio_languages?: string[]
}

export type ReleasePrediction = {
  start: string
  end: string
  episodes?: number[]
  lag_seconds?: number
  series?: string
  purpose?: "target_quality" | "following"
  mature_samples?: number
  on_time_samples?: number
}

export type WantedSelectionState = {
  phase?: string
  anchor_at?: string
  wait_until?: string
  expected_import_at?: string
  reason?: string
  best_candidate_title?: string
  best_candidate_quality?: string
  best_series_key?: string
  prediction?: ReleasePrediction
  upgrade_pending?: boolean
  upgrade_from_storage_id?: string
  upgrade_from_file_path?: string
  upgrade_from_quality?: QualitySnapshot
  upgrade_target_quality?: QualitySnapshot
  pending_deletion_id?: number
  fulfilled_parts?: number[]
  active_part_nums?: number[]
  part_followup_pending?: boolean
  part_window_until?: string
}

export type WantedItemView = {
  id: number
  season_number: number
  episode_number: number
  episode_name?: string
  in_scope: boolean
  air_date?: string
  status: string
  selection_state?: WantedSelectionState
  next_search_at?: string
  search_attempts: number
  current_quality?: QualitySnapshot
  current_file_path?: string
  current_storage_id?: string
  locked_series_key?: string
  emby_synced: boolean
  grabbed_at?: string
  fulfilled_at?: string
}

export type PinnedShare = {
  url: string
  receive_code?: string
  provider?: string
  status?: string
  last_checked_at?: string
  last_file_count?: number
}

export type SubscriptionDetail = SubscriptionSummary & {
  original_language?: string
  origin_countries?: string[]
  genre_ids?: number[]
  seasons: number[]
  available_seasons?: PrepareSeasonSummary[]
  episode_floors?: Record<string, number>
  smart_policy?: SmartPolicy
  pinned_shares?: PinnedShare[]
  source_ids?: string[]
  downloader_id?: string
  wanted_items: WantedItemView[]
}

export type SubscriptionActivity = {
  id: number
  subscription_id: number
  wanted_item_id?: number
  event_type: string
  dedupe_key?: string
  repeat_count: number
  summary: string
  details_json?: string
  created_at: string
  updated_at: string
}

export type SubscriptionAttempt = {
  id: number
  subscription_id: number
  candidate_id?: number
  candidate_fingerprint: string
  units_json: string
  delivery_method: string
  owned_by_hexgate: boolean
  target_storage_id: string
  downloader_id: string
  info_hash: string
  offline_task_id: string
  save_path: string
  selected_files_json: string
  stage_local_path: string
  remote_path: string
  pipeline_job_id?: number
  status: string
  replaced_attempt_id?: number
  last_downloaded_bytes: number
  stalled_since?: string
  quality_json: string
  failure_reason: string
  blacklisted: boolean
  created_at: string
  updated_at: string
}

export type CandidateEvalMatch = {
  subscription_id: number
  media_title: string
  identity: {
    matched: boolean
    by_external_id?: boolean
    id_conflict?: boolean
    confidence: number
    season?: number
    episodes?: number[]
    is_season_pack?: boolean
    coverage?: number
    matched_by?: string
    reject_reason?: string
  }
  parsed: {
    resolution?: string
    source_tier?: string
    video_codec?: string
    hdr_formats?: string[]
    is_dv_p5?: boolean
    subtitle_languages?: string[]
    release_group?: string
    episode_part_num?: number
    is_variety_extra?: boolean
    variant_label?: string
  }
  verdict?: {
    accepted: boolean
    reject_reason?: string
    score: number
  }
  watchable: boolean
  smart_eligible: boolean
  smart_reason?: string
}

export type StorageOption = {
  id: string
  name: string
  type: string
  enabled: boolean
  base_url?: string
  root_path?: string
  username?: string
  uid?: string
  cookie_count?: number
  account_label?: string
  is_default?: boolean
  aliases?: string[]
}

export type PluginSchemaPreset = {
  label: string
  value: string
  description?: string
}

export type PluginSchemaOption = {
  label: string
  value: string
  description?: string
  group?: string
}

export type PluginSchemaField = {
  key: string
  label: string
  type: "text" | "textarea" | "password" | "url" | "select" | "multiselect" | "switch" | "boolean" | "number" | "hidden" | string
  required?: boolean
  secret?: boolean
  placeholder?: string
  default?: string | number | boolean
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

export type PluginSettingsSection = {
  id: string
  title: string
  description?: string
  collapsible?: boolean
  collapsed?: boolean
  fields: PluginSchemaField[]
}

export type PluginSettingsSchema = {
  version?: number
  sections: PluginSettingsSection[]
}

export type PluginUIEntry = {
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

export type PluginAuthFlowSpec = {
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

export type PluginScheduledActionSpec = {
  id: string
  action_id: string
  title?: string
  default_cron?: string
  enable_extra_key?: string
  mode_extra_key?: string
  catchup_after_hour?: number
}

export type PluginActionSpec = {
  id: string
  title: string
  description?: string
}

export type PluginManifest = {
  id: string
  category?: string
  display_name: string
  version: string
  api_version: string
  capabilities?: string[]
  config_schema?: {
    fields: PluginSchemaField[]
  }
  settings_schema?: PluginSettingsSchema
  ui_entry?: PluginUIEntry
  default_policy?: {
    api_qps?: number
    min_interval_sec?: number
    jitter_ratio?: number
    max_concurrent?: number
  }
  auth_flows?: PluginAuthFlowSpec[]
  actions?: PluginActionSpec[]
  scheduled_actions?: PluginScheduledActionSpec[]
}

export type PluginDescriptor = {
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

export type PluginInstance = {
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
  host_policy?: {
    qps?: number
    min_interval_sec?: number
    jitter_ratio?: number
    max_concurrent?: number
  }
}

export type SourceDiagnoseResponse = {
  ok: boolean
  latency_ms: number
  message?: string
  sample_count?: number
  checks?: Array<{ name: string; ok: boolean; message?: string }>
}

export type ResourceCandidate = {
  id: number
  fingerprint: string
  source_instance_id: string
  source_kind: string
  provider: string
  title: string
  subtitle?: string
  download_url?: string
  receive_code?: string
  tmdb_id?: number
  size_bytes?: number
  last_seen_at: string
  observed_at: string
}

export type SearchDispatchReport = {
  subscription_id: number
  title?: string
  queried_sources: number
  fetched_items: number
  matched_items: number
  dispatched_units: number
  delivery_methods?: string[]
  dry_run?: boolean
  warnings?: string[]
}

export type ShareWatchReport = {
  checked_subscriptions: number
  checked_shares: number
  transferred_units: number
  relinked_shares: number
  warnings?: string[]
}

export type DownloaderStatus = {
  ok: boolean
  version?: string
  free_space_bytes?: number
  default_save_path?: string
  message?: string
}

export type DownloaderFile = {
  index: number
  name: string
  size: number
  progress: number
  priority: number
  selected: boolean
}

export type DownloaderTracker = {
  url: string
  status?: string
  num_peers?: number
  num_seeds?: number
  num_leeches?: number
  message?: string
}

export type DownloaderPeer = {
  ip: string
  port?: number
  client?: string
  country?: string
  country_code?: string
  progress: number
  download_speed: number
  upload_speed: number
  downloaded?: number
  uploaded?: number
  flags?: string
  connection?: string
}

export type DownloaderTask = {
  info_hash: string
  name: string
  root_name?: string
  state: string
  progress: number
  total_size: number
  downloaded_bytes: number
  uploaded_bytes?: number
  download_speed: number
  upload_speed: number
  eta?: number
  num_seeds?: number
  num_leechs?: number
  ratio: number
  seeding_time_sec: number
  save_path: string
  content_path?: string
  category?: string
  tags?: string[]
  tracker?: string
  download_limit?: number
  upload_limit?: number
  queue_position?: number
  force_start?: boolean
  sequential_download?: boolean
  first_last_piece_prio?: boolean
  super_seeding?: boolean
  auto_tmm?: boolean
  ratio_limit?: number
  seeding_time_limit_min?: number
  added_at?: number
  completed_at?: number
  error_message?: string
  files?: DownloaderFile[]
  trackers?: DownloaderTracker[]
  peers?: DownloaderPeer[]
}

export type DownloaderLimits = {
  download_bps?: number
  upload_bps?: number
  alt_speed?: boolean
  max_active_downloads?: number
  max_active_uploads?: number
  max_active_torrents?: number
}

export type DownloaderTaskEntry = {
  downloader_id: string
  downloader_name: string
  task: DownloaderTask
}

export type LandingCheckResult = {
  downloader_id: string
  remote_prefix: string
  local_prefix: string
  readable: boolean
  same_device: boolean
  staging_dir: string
  message?: string
}

export type DownloaderPathCandidate = {
  local_path: string
  reason?: string
}

export type DownloaderPathDetectResult = {
  detected: boolean
  method: "fingerprint" | "hash_probe" | "candidates" | "unmapped" | string
  same_path: boolean
  remote_save_path: string
  local_save_path?: string
  suggested_local_field?: string
  writable: boolean
  matched_samples?: number
  checked_dirs?: number
  mount_roots?: string[]
  candidates?: DownloaderPathCandidate[]
  message: string
}

export type PTPollReport = {
  checked_attempts: number
  trial_started: number
  trial_promoted: number
  staged_uploaded: number
  seed_cleaned: number
  landing_braked: number
  warnings?: string[]
}

export type PTCheckinPresetConfig = {
  supported?: boolean
  method?: string
  path?: string
  risk_note?: string
}

export type PTSiteCatalogItem = {
  id: string
  name: string
  driver: string
  auth_type?: string
  base_url?: string
  api_url?: string
  domains?: string[]
  timezone?: string
  min_interval_sec?: number
  hr_seed_hours?: number
  inactivity_days?: number
  keepalive_mode?: "web_visit" | "manual_only" | string
  keepalive_path?: string
  checkin?: PTCheckinPresetConfig
  notes?: string
  source?: string
  configured: boolean
  instance_id?: string
  instance_name?: string
  enabled: boolean
  has_token: boolean
  has_passkey?: boolean
  has_auto_rss?: boolean
  has_custom_rss?: boolean
}

export type PTKeepaliveSiteStatus = {
  instance_id: string
  instance_name: string
  site_id: string
  site_name: string
  base_url?: string
  enabled: boolean
  has_cookie: boolean
  keepalive_mode: "web_visit" | "manual_only" | string
  keepalive_path?: string
  keepalive_enabled: boolean
  keepalive_interval_days: number
  auto_checkin: boolean
  checkin_supported: boolean
  checkin_risk_note?: string
  inactivity_days: number
  manual_login_remind_days: number
  health:
    | "ok"
    | "manual_due"
    | "overdue"
    | "cookie_expired"
    | "challenge"
    | "no_cookie"
    | "unrecorded"
    | "warning"
    | "disabled"
    | string
  health_reason?: string
  days_since_active?: number
  days_until_inactivity?: number
  days_since_manual_login?: number
  last_keepalive_at?: string
  last_keepalive_status?: string
  last_keepalive_message?: string
  next_keepalive_at?: string
  last_checkin_at?: string
  last_checkin_date?: string
  last_checkin_status?: string
  last_checkin_message?: string
  checkin_streak?: number
  last_points_delta?: number
  next_checkin_at?: string
  last_manual_login_at?: string
  last_cookie_updated_at?: string
}

export type PTKeepaliveSummary = {
  total: number
  enabled: number
  ok: number
  need_attention: number
  expired_or_challenge: number
  manual_only: number
  auto_checkin_enabled: number
}

export type PTKeepaliveStatusPayload = {
  summary: PTKeepaliveSummary
  items: PTKeepaliveSiteStatus[]
}

export type PTKeepaliveRunResult = {
  ok: boolean
  message: string
  keepalive_ran?: boolean
  keepalive_status?: string
  keepalive_message?: string
  checkin_ran?: boolean
  checkin_status?: string
  checkin_message?: string
  item: PTKeepaliveSiteStatus
}

export type PTCookieSyncItemResult = {
  site_id: string
  site_name: string
  instance_id?: string
  action: "updated" | "created" | "unchanged" | "skipped" | string
  matched_domain?: string
  cookie_count?: number
  message?: string
}

export type PTCookieSyncReport = {
  source: string
  dry_run: boolean
  synced_at: string
  updated: number
  created: number
  unchanged: number
  skipped: number
  summary: string
  items: PTCookieSyncItemResult[]
}

export type PTCookieSyncConfigView = {
  cookiecloud_enabled: boolean
  cookiecloud_url: string
  cookiecloud_uuid: string
  cookiecloud_has_password: boolean
  cookiecloud_interval_min: number
  cookiecloud_auto_create: boolean
  cookiecloud_use_proxy?: boolean
  cookiecloud_user_agent: string
  extension_has_token: boolean
  extension_token_preview: string
  extension_auto_create: boolean
  pt_search_mode?: "initial_then_rss" | "rss_only" | "always_active" | string
  pt_fallback_24h_enabled?: boolean
  pt_verify_rss_metadata?: boolean
  feed_poll_interval_minutes?: number
  extension_endpoints: {
    ping: string
    sites: string
    cookies: string
  }
  last_sync?: PTCookieSyncReport | null
}

export type SourceFeedDemand = {
  source_id: string
  source_name: string
  plugin_type: string
  should_poll: boolean
  reason: "active_demand" | "unreferenced" | "all_subscriptions_sleeping" | "no_active_subscriptions" | string
  reason_text: string
  referenced_sub_count: number
  active_demand_sub_count: number
  next_wake_date?: string
}

export type SourceSearchMetaSource = {
  id: string
  name: string
  plugin_type: string
}

export type SourceSearchMetaStorage = {
  id: string
  name: string
  type: string
  supports_share_transfer: boolean
  supports_offline_download: boolean
  aliases?: string[]
}

export type SourceSearchMetaDownloader = {
  id: string
  name: string
  plugin_type: string
}

export type SourceSearchMeta = {
  sources: SourceSearchMetaSource[]
  source_order?: string[]
  hexpool_enabled: boolean
  storages: SourceSearchMetaStorage[]
  downloaders: SourceSearchMetaDownloader[]
  defaults: {
    storage_id: string
    save_path: string
    hexpool_save_path: string
    downloader_id: string
    auto_organize: boolean
    auto_generate_strm: boolean
    organizer_source_paths: string[]
  }
}

export type ActiveSearchSourceStat = {
  source_id: string
  source_name: string
  plugin_type: string
  count: number
  filtered_count?: number
  latency_ms: number
  error?: string
  warnings?: string[]
}

export type ActiveSearchParsedMeta = {
  resolution?: string
  source_tier?: string
  video_codec?: string
  hdr_formats?: string[]
  subtitle_languages?: string[]
  audio_languages?: string[]
  release_group?: string
  season?: number
  episodes?: number[]
  is_season_pack?: boolean
  year?: number
}

export type ActiveSearchResultItem = {
  fingerprint: string
  source_instance_id: string
  source_name: string
  plugin_type: string
  source_names: string[]
  external_id?: string
  source_kind: "cloud_share" | "torrent" | "magnet" | "ed2k" | "hexpool" | string
  provider: string
  category?: string
  title: string
  subtitle?: string
  detail_url?: string
  download_url?: string
  payload_token?: string
  receive_code?: string
  sha1?: string
  ed2k?: string
  info_hash?: string
  tmdb_id?: number
  size_bytes?: number
  seeders?: number | null
  leechers?: number | null
  published_at?: number
  download_factor?: number | null
  hit_and_run?: boolean | null
  online_holders?: number
  requires_unlock?: boolean
  unlock_cost?: number
  unlocked?: boolean
  relevance_score?: number
  parsed: ActiveSearchParsedMeta
  actions: string[]
}

export type SharePreviewFile = {
  id: string
  parent_id?: string
  name: string
  path: string
  size: number
  is_dir: boolean
  sha1?: string
}
