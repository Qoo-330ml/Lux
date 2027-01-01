import type { MediaStrategySettings } from "./admin-settings";
import type { Library } from "./catalog";

export type AdminRoot = {
  id: string;
  libraryId: string;
  canonicalPath: string;
  displayPath: string;
  isAvailable: boolean;
  isWritable: boolean;
  lastCheckedAt?: string | null;
  unavailableSince?: string | null;
  scanCursor?: string | null;
};

export type AdminLibrary = Library & {
  scraperId?: string | null;
  scrapers?: AdminLibraryScraper[];
  chapterSourceId?: string | null;
  isEnabled: boolean;
  realtimeWatchEnabled: boolean;
  realtimeMetadataAutoMatchEnabled: boolean;
  /** @deprecated Realtime incremental scans are event-driven and have no schedule. */
  incrementalSchedule?: string | null;
  reconciliationSchedule?: string | null;
  metadataSchedule?: string | null;
  mediaStrategy?: MediaStrategySettings | null;
  scanConcurrency?: number;
  probeConcurrency?: number;
  lastScanAt?: string | null;
  roots: AdminRoot[];
};

export type AdminLibraryDeletionJob = {
  id: string;
  libraryId: string;
  libraryName: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "FAILED" | "CANCELLED";
  stage: string;
  processedCount: number;
  errorCode?: string | null;
  createdAt: number;
  updatedAt: number;
  startedAt?: number | null;
  finishedAt?: number | null;
};

export type AdminLibraryDeletionJobsPage = {
  jobs: AdminLibraryDeletionJob[];
  page: number;
  pageSize: number;
  total: number;
};

export type AdminLibraryScraperRole = "PRIMARY" | "SUPPLEMENT" | "BACKUP" | "BOTH" | string;

export type AdminLibraryScraper = {
  scraperId: string;
  position: number;
  role: AdminLibraryScraperRole;
};

export type AdminPlugin = {
  id: string;
  name: string;
  description: string;
  category: string;
  iconUrl?: string | null;
  apiVersion?: number;
  version?: string | null;
  runtime?: string | null;
  compatibleEditions?: string[];
  compatible?: boolean;
  capabilities?: string[];
  subscribedEvents?: string[];
  permissions?: {
    network?: string[];
    hostApi?: string[];
  };
  grantedHostApi?: string[];
  requiresPermissionApproval?: boolean;
  status?: string;
  running?: boolean;
  lastError?: string | null;
  installed: boolean;
  enabled: boolean;
  configured: boolean;
  available: boolean;
  unavailableReason?: string | null;
  configurable: boolean;
  configFields: AdminPluginConfigField[];
  /** Present when a notification provider declares a per-destination credential field. */
  secretField?: AdminPluginConfigField | null;
  configValues?: Record<string, unknown>;
  configSource: "PLUGIN_DEFAULT" | "CUSTOM" | "ENVIRONMENT" | "READ_ACCESS_TOKEN" | "NONE" | string;
  latestVersion?: string | null;
  updateAvailable?: boolean;
  builtin?: boolean;
  uninstallable?: boolean;
  hasUiPanel?: boolean;
  uiPanel?: {
    title?: string | null;
    entryPath?: string | null;
  } | null;
  uiMounts?: Array<{
    id: string;
    placement: PluginUiMountPlacement | string;
    label: string;
    icon?: string | null;
    order?: number;
    entryPath: string;
    publicSlug?: string | null;
  }>;
  publicWebhooks?: Array<{
    id: string;
    pathPrefix: string;
    methods: string[];
  }>;
};

export type PluginUiMountPlacement =
  | "admin_nav"
  | "admin_user_detail_section"
  | "user_portal_nav"
  | "public_page";

// Generated from the Rust `PluginUiMountView` DTO so route (`mountId`) and iframe
// (`proxyBasePath`) fields cannot drift from the server response again.
export type { PluginUiMountView } from "../generated/PluginUiMountView";
export type { PluginUiMountsResponse } from "../generated/PluginUiMountsResponse";

export type AdminPluginLogEntry = {
  timestamp: number;
  stream: string;
  message: string;
};

export type AdminPluginLogsResponse = {
  pluginId: string;
  logs: AdminPluginLogEntry[];
};

export type AdminPluginHealthReport = {
  pluginId: string;
  running: boolean;
  lastError?: string | null;
  helloSupported: boolean;
  hello?: {
    id?: string;
    name?: string;
    version?: string;
    apiVersion?: number;
    protocolVersion?: number;
    maxInflight?: number;
    supportsConfigReload?: boolean;
    supportsBidirectionalRpc?: boolean;
    capabilities?: string[];
  } | null;
  healthSupported: boolean;
  health?: {
    status: "ok" | "degraded" | "error" | string;
    available?: boolean;
    configured?: boolean;
    message?: string | null;
    details?: unknown;
  } | null;
};

export type ChapterSource = {
  id: string;
  name: string;
  description: string;
  version?: string | null;
  capabilities: string[];
  lookup: boolean;
  supportedMediaSourceKinds: string[];
};

export type AdminPluginStore = {
  urls: string[];
  url: string;
  defaultUrl: string;
};

export type AdminWebhookDestination = {
  id: string;
  name: string;
  url: string;
  payloadFormat: "LUX" | "EMBY";
  providerPluginId: string;
  providerConfig: Record<string, unknown>;
  enabled: boolean;
  allowPrivateNetwork: boolean;
  eventTypes: string[];
  secretConfigured: boolean;
  createdAt: number;
  updatedAt: number;
};

export type AdminWecomCallbackConfig = {
  supported: boolean;
  enabled: boolean;
  tokenConfigured: boolean;
  encodingAesKeyConfigured: boolean;
  adminUsers: string;
  callbackPath: string;
  callbackUrl?: string | null;
  webhookKeyConfigured: boolean;
};

export type AdminWecomCallbackUpdateResult = {
  wecomCallback: AdminWecomCallbackConfig;
  menuSynced?: boolean | null;
  menuSyncError?: string | null;
};

export type AdminWebhookDelivery = {
  id: string;
  eventId: string;
  destinationId: string;
  destinationName: string;
  eventType: string;
  title?: string | null;
  content?: string | null;
  status: string;
  attemptCount: number;
  nextAttemptAt: number;
  lastHttpStatus?: number | null;
  lastError?: string | null;
  deliveredAt?: number | null;
  createdAt: number;
  updatedAt: number;
};

export type AdminPluginConfigField = {
  key: string;
  label: string;
  type: "password" | "text" | "textarea" | "select" | "toggle" | "number" | "image" | string;
  required: boolean;
  sensitive: boolean;
  description?: string | null;
  multiple?: boolean;
  optionsSource?: string | null;
  defaultValue?: unknown;
  minimum?: number | null;
  maximum?: number | null;
  options?: Array<{ value: string; label: string }>;
};

export type AdminPluginConfigImageUpload = {
  assetId: string;
  contentType: string;
  configured: boolean;
};

export type AdminHexPluginPackage = {
  id: string;
  category: "storage" | "source" | "downloader" | string;
  display_name: string;
  name?: string;
  version: string;
  api_version?: string;
  description: string;
  icon_url?: string | null;
  manifest?: {
    icon?: string | null;
    icon_url?: string | null;
    ui_entry?: {
      icon?: string | null;
    } | null;
  } | null;
  compatible_editions?: string[];
  compatible?: boolean;
  source: "builtin" | "catalog" | "external" | "override" | string;
  running: boolean;
  ready: boolean;
  enabled: boolean;
  configured: boolean;
  instance_count: number;
  active_instance_count: number;
  installed: boolean;
  builtin: boolean;
  removable: boolean;
  has_builtin_fallback?: boolean;
  can_upgrade?: boolean;
  status: string;
};

export type AdminHexPluginPackagesResponse = {
  edition?: string;
  packages: AdminHexPluginPackage[];
  supports_external_install?: boolean;
  mode?: string;
  host?: {
    platform?: string;
    os?: string;
    arch?: string;
    install_enabled?: boolean;
  } | null;
};

export type AdminHexPluginUpgradeResponse = {
  ok: boolean;
  replaced?: boolean;
  previous_version?: string;
  package?: {
    id?: string;
    manifest?: {
      display_name?: string;
      version?: string;
    };
    install_meta?: {
      version?: string;
    };
  };
};

export type AdminHexPluginCheckUpdateResponse = {
  plugin_id: string;
  current_version: string;
  latest_version: string;
  has_update: boolean;
  released_at?: string;
  source_url?: string;
  platform_ok?: boolean;
};
