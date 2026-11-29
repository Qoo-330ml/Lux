import type { AdminIpLocation, MetadataRefreshMode } from "./common";

export type AdminEmbyMigrationConnection = {
  serverName?: string | null;
  productName?: string | null;
  version?: string | null;
  serverId?: string | null;
  historyCapability: "ITEM_STATE" | "EVENT_HISTORY" | string;
  supportsFilteredReads?: boolean;
};

export type AdminEmbyMigrationSourceUser = {
  id: string;
  name: string;
  isDisabled: boolean;
  isAdministrator: boolean;
};

export type AdminEmbyMigrationSourceUserPage = {
  users?: AdminEmbyMigrationSourceUser[];
  total?: number;
  page?: number;
  pageSize?: number;
};

export type AdminEmbyMigrationScope = {
  userProfile: boolean;
  libraryAccess: boolean;
  itemState: boolean;
  /** Omitted by jobs created before media-state selection was introduced. */
  itemStateFilters?: Array<"PLAYED" | "FAVORITE" | "RESUMABLE">;
  personFavorites: boolean;
  /** Omitted by jobs created before target-library selection was introduced. */
  targetLibraryIds?: string[];
};

export type AdminEmbyMigrationJob = {
  id: string;
  sourceLabel: string;
  sourceBaseUrl: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  phase: "TESTING" | "USERS" | "ITEMS" | "IMPORTING" | "FINALIZING" | string;
  dryRun: boolean;
  mergePolicy: "MERGE" | "OVERWRITE" | "SKIP" | string;
  scope: AdminEmbyMigrationScope;
  historyCapability: "ITEM_STATE" | "EVENT_HISTORY" | string;
  processedCount: number;
  totalCount: number;
  matchedCount: number;
  skippedCount: number;
  failedCount: number;
  cancelRequested: boolean;
  error?: string | null;
};

export type AdminEmbyMigrationUserLink = {
  jobId: string;
  embyUserId: string;
  embyUsername: string;
  luxUserId?: string | null;
  status: string;
  error?: string | null;
};

export type AdminEmbyMigrationMatch = {
  jobId: string;
  embyItemId: string;
  embyItemType: string;
  luxItemId?: string | null;
  matchMethod: string;
  confidence?: number | null;
  status: string;
  detail: Record<string, unknown>;
};

export type AdminEmbyMigrationImport = {
  jobId: string;
  embyUserId: string;
  embyItemId: string;
  luxUserId: string;
  luxItemId: string;
  stateHash: string;
  status: string;
  error?: string | null;
};

export type AdminEmbyMigrationPersonFavorite = {
  jobId: string;
  embyUserId: string;
  embyPersonId: string;
  embyPersonName: string;
  luxUserId?: string | null;
  luxPersonId?: string | null;
  providerIds: Record<string, string>;
  matchMethod: string;
  confidence?: number | null;
  status: string;
  stateHash: string;
  detail: Record<string, unknown>;
  error?: string | null;
};

export type AdminEmbyMigrationPage<T> = {
  page?: number;
  pageSize?: number;
  users?: T[];
  matches?: T[];
  imports?: T[];
  personFavorites?: T[];
};

export type AdminHealth = {
  status: "ok" | "degraded" | string;
  schemaVersion: number;
  runtime: { seconds: number };
  resources: {
    cpu: {
      available: boolean;
      source: string;
      usageCores: number | null;
      capacityCores: number | null;
      usagePercent: number | null;
      limitCores: number | null;
    };
    memory: {
      available: boolean;
      source: string;
      usedBytes: number | null;
      limitBytes: number | null;
      hostTotalBytes: number | null;
      usagePercent: number | null;
    };
    mediaStorage: {
      available: boolean;
      source: string;
      path: string;
      totalBytes: number | null;
      usedBytes: number | null;
      availableBytes: number | null;
      usagePercent: number | null;
    };
  };
  database: { status: string; backend: "SQLITE" | "POSTGRESQL" | string; journalMode: string; writable: boolean };
  config: { available: boolean; writable: boolean };
  ffprobe: { available: boolean };
  jobs: {
    scanRunning: number;
    scanFailed: number;
    metadataReidentifyRunning: number;
  };
  libraries: Array<{
    id: string;
    name: string;
    isEnabled: boolean;
    rootCount: number;
    availableRootCount: number;
    writableRootCount: number;
  }>;
};

export type AdminDashboard = {
  server: {
    name: string;
    version: string;
    commit: string;
    schemaVersion: number;
  };
  stats: {
    movieCount: number;
    seriesCount: number;
    userCount: number;
  };
  health: AdminHealth;
  nowPlaying: AdminPlaybackSession[];
  activity: AdminActivityEvent[];
};

export type AdminPlaybackSession = {
  id: string;
  userId: string;
  userName: string;
  itemId: string;
  title: string;
  originalTitle?: string | null;
  itemType: string;
  seriesId?: string | null;
  seriesTitle?: string | null;
  productionYear?: number | null;
  parentIndexNumber?: number | null;
  indexNumber?: number | null;
  posterAvailable: boolean;
  posterItemId?: string | null;
  positionTicks: number;
  durationTicks?: number | null;
  state: "PLAYING" | "PAUSED" | string;
  isPaused: boolean;
  lastEventAt: number;
  client?: string | null;
  clientVersion?: string | null;
  deviceId: string;
  deviceName?: string | null;
  deviceType?: string | null;
  remoteIp?: string | null;
  remoteIpLocation?: AdminIpLocation | null;
  playSessionId: string;
  playMethod?: "DirectPlay" | "DirectStream" | "Transcode" | string | null;
  playbackPlan?: "DIRECT" | "SERVER_HLS" | string | null;
  serverTier?: number | null;
  output?: AdminPlaybackOutput | null;
  source?: AdminPlaybackSource | null;
};

export type AdminUserPlaybackSession = AdminPlaybackSession & {
  canStop: boolean;
};

export type AdminUserPlaybackSessionPage = {
  sessions: AdminUserPlaybackSession[];
  page: number;
  pageSize: number;
  totalCount: number;
};

export type AdminPlaybackOutput = {
  container?: string | null;
  videoCodec?: string | null;
  audioCodec?: string | null;
  videoBitrate?: number | null;
  audioBitrate?: number | null;
};

export type AdminPlaybackSource = {
  id: string;
  qualityLabel?: string | null;
  editionName?: string | null;
  container?: string | null;
  bitrate?: number | null;
  durationTicks?: number | null;
  video?: { codec?: string | null; title?: string | null; details?: Record<string, unknown> } | null;
  audio?: { codec?: string | null; language?: string | null; title?: string | null } | null;
};

export type AdminActivityEvent = {
  id: string;
  userId?: string | null;
  userName?: string | null;
  eventType: "AUTH_LOGIN" | "PLAYBACK_STARTED" | "PLAYBACK_PAUSED" | "PLAYBACK_STOPPED" | string;
  targetType?: string | null;
  targetId?: string | null;
  targetTitle?: string | null;
  targetSeriesTitle?: string | null;
  targetSeasonNumber?: number | null;
  targetSeriesSeasonCount?: number | null;
  metadata?: Record<string, unknown>;
  remoteIp?: string | null;
  remoteIpLocation?: AdminIpLocation | null;
  createdAt: number;
};

export type AdminJob = {
  id: string;
  libraryId: string;
  jobType: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  generation?: number;
  cursor?: string | null;
  processedCount?: number;
  totalCount?: number | null;
  processedMediaCount?: number | null;
  discoveryCompleted?: boolean;
  cancelRequested?: boolean;
  error?: string | null;
  hasPostprocessingIssues?: boolean;
  canRetry?: boolean;
  createdAt?: string | number;
  startedAt?: string | number | null;
  finishedAt?: string | number | null;
  currentItem?: string | null;
  scanPhase?: "DISCOVERY" | "INDEXING" | "FINALIZING" | "POSTPROCESSING" | "IDLE" | string;
};

export type AdminJobEvent = {
  id: string;
  jobId: string;
  level: string;
  eventCode: string;
  message: string;
  details?: Record<string, unknown>;
  createdAt: string | number;
};

export type AdminJobEventPage = {
  events?: AdminJobEvent[];
  total: number;
  page: number;
  pageSize: number;
};

export type AdminTaskActivity = {
  id: string;
  kind: "scan" | "metadata" | "strm" | "chapter" | "danmaku" | "cover" | string;
  taskType: string;
  libraryId?: string | null;
  status: "PENDING" | "QUEUED" | "RUNNING" | string;
  processedCount?: number;
  totalCount?: number | null;
  processedMediaCount?: number | null;
  discoveryCompleted?: boolean;
  cancelRequested?: boolean;
  currentItem?: string | null;
  scanPhase?: "DISCOVERY" | "INDEXING" | "FINALIZING" | "POSTPROCESSING" | "IDLE" | string;
  createdAt?: string | number;
};

export type AdminScheduledTask = {
  id?: string;
  ownerType: "GLOBAL" | "LIBRARY" | string;
  ownerId: string;
  ownerName?: string | null;
  taskType: string;
  name?: string | null;
  description?: string | null;
  sourceType?: "SYSTEM" | "PLUGIN" | string;
  pluginId?: string | null;
  schedule?: string | null;
  isEnabled: boolean;
  resourceLimit?: Record<string, unknown>;
  createdAt?: string | number;
  updatedAt?: string | number;
};

export type AdminScheduledTaskPage = {
  scheduledTasks?: AdminScheduledTask[];
  total?: number;
  page?: number;
  pageSize?: number;
};

export type AdminScheduledTaskPlanLibrary = {
  id: string;
  name: string;
};

export type AdminScheduledTaskPlan = {
  id: string;
  taskType: string;
  name: string;
  taskName?: string | null;
  description?: string | null;
  sourceType?: "SYSTEM" | "PLUGIN" | string;
  pluginId?: string | null;
  schedule?: string | null;
  isEnabled: boolean;
  resourceLimit?: Record<string, unknown>;
  scopeType?: "GLOBAL" | "LIBRARY" | string;
  isDefault?: boolean;
  libraries?: AdminScheduledTaskPlanLibrary[];
  libraryCount?: number;
  createdAt?: string | number;
  updatedAt?: string | number;
};

export type AdminScheduledTaskPlanPage = {
  plans?: AdminScheduledTaskPlan[];
  total?: number;
  page?: number;
  pageSize?: number;
};

export type AdminMetadataReidentifyJob = {
  id: string;
  libraryId?: string | null;
  jobScope?: "ITEMS" | "LIBRARY" | string;
  status: "QUEUED" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  cancelRequested?: boolean;
  mode: "REIDENTIFY" | "FILL_MISSING" | "FULL_REFRESH" | string;
  processedCount: number;
  totalCount: number;
  /** `null` unless the list request asked for it with `includePending`; details always fill it. */
  pendingCount?: number | null;
  error?: string | null;
  createdAt: string | number;
  updatedAt?: string | number;
  startedAt?: string | number | null;
  finishedAt?: string | number | null;
  items?: AdminMetadataReidentifyJobItem[];
};

export type AdminMetadataReidentifyJobItem = {
  jobId: string;
  itemId: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  candidateCount: number;
  error?: string | null;
  updatedAt: string | number;
};

export type AdminStrmProbeJob = {
  id: string;
  operationId: string;
  libraryId: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  cursor?: string | null;
  processedCount: number;
  totalCount: number;
  cancelRequested?: boolean;
  error?: string | null;
  createdAt?: string | number;
  startedAt?: string | number | null;
  finishedAt?: string | number | null;
};

export type AdminChapterDetectionJob = {
  id: string;
  libraryId: string;
  pluginId: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  processedCount: number;
  totalCount: number;
  cancelRequested?: boolean;
  error?: string | null;
  createdAt?: string | number;
  startedAt?: string | number | null;
  finishedAt?: string | number | null;
};

export type AdminDanmakuMatchJob = {
  id: string;
  libraryId: string;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  totalCount: number;
  processedCount: number;
  successCount?: number;
  skippedCount?: number;
  failedCount?: number;
  cancelRequested?: boolean;
  error?: string | null;
  createdAt?: string | number;
  startedAt?: string | number | null;
  finishedAt?: string | number | null;
};

export type AdminLibraryCoverJob = {
  id: string;
  libraryId: string;
  isManual: boolean;
  status: "PENDING" | "RUNNING" | "COMPLETED" | "CANCELLED" | "FAILED" | string;
  processedCount: number;
  totalCount: number;
  error?: string | null;
  createdAt?: string | number;
  updatedAt?: string | number;
  startedAt?: string | number | null;
  finishedAt?: string | number | null;
};

export type AdminMetadataReidentifyStart = {
  totalCount: number;
  mode?: MetadataRefreshMode;
  job: AdminMetadataReidentifyJob;
};

export type AdminAuditEvent = {
  id: string;
  actorUserId?: string | null;
  actorUsername?: string | null;
  eventType: string;
  targetType?: string | null;
  targetId?: string | null;
  metadata?: Record<string, unknown>;
  createdAt: string | number;
};
