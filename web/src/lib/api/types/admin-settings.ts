import type { LoginBackgroundSource } from "./auth";
import type { AdminUserLibraryAccessMode, MetadataRefreshMode } from "./common";

export type AdminTranscodingSettings = {
  enabled: boolean;
  hardwareEncoder: string;
  remuxSessions: number;
  hardwareSessions: number;
  softwareSessions: number;
  sessionQuotaMb: number;
  globalBudgetMb: number;
  minFreeSpaceMb: number;
  maxVideoBitrateKbps: number;
  softwarePreset: string;
  maxOutputHeight: number;
  audioBitrateKbps: number;
  hardwareDevice: string;
  hardwareDecode: boolean;
};

export type AdminTranscodingStatus = {
  encoder: string | null;
  available: boolean;
  /** Milliseconds since the epoch; 0 means "not checked yet". */
  checkedAt: number;
  error: string | null;
};

export type AdminTranscodingSessionProgress = {
  fps: number | null;
  speed: number | null;
  bitrateKbps: number | null;
  latestSegmentBitrateKbps: number | null;
  averageBitrateKbps: number | null;
  directoryBytes: number | null;
  outTimeSeconds: number | null;
  droppedFrames: number | null;
  finished: boolean;
  updatedAt: number;
};

export type AdminTranscodingSession = {
  sessionId: string;
  playSessionId: string | null;
  userId: string;
  userName: string | null;
  itemId: string;
  title: string | null;
  itemType: string | null;
  tier: number;
  state: string;
  container: string | null;
  videoCodec: string | null;
  audioCodec: string | null;
  audioBitrate: number | null;
  createdAt: number;
  updatedAt: number;
  expiresAt: number;
  progress: AdminTranscodingSessionProgress | null;
};

export type AdminTranscodingSessions = {
  sessions: AdminTranscodingSession[];
  summary: {
    activeCount: number;
    hardwareCount: number;
    softwareCount: number;
    streamCopyCount: number;
    outputBytes: number;
  };
};

export type AdminTranscodingOutcome = "COMPLETED" | "FAILED" | "EXPIRED" | string;

export type AdminTranscodingHistoryItem = {
  id: string;
  sessionId: string;
  userId: string;
  userName: string | null;
  itemId: string;
  title: string | null;
  itemType: string | null;
  mediaSourceId: string | null;
  tier: number;
  outcome: AdminTranscodingOutcome;
  startedAt: number;
  finishedAt: number;
  wallSeconds: number;
  encodedSeconds: number | null;
  averageSpeed: number | null;
  lastFps: number | null;
  outputBytes: number | null;
  failureReason: string | null;
};

export type AdminTranscodingHistoryPage = {
  page: number;
  pageSize: number;
  total: number;
  items: AdminTranscodingHistoryItem[];
};

export type AdminTranscodingOptions = {
  hardwareEncoders: string[];
  softwarePresets: string[];
};

export type AdminSettings = {
  serverName?: string;
  publicBaseUrl?: string | null;
  resumePlayedPercent: number;
  resumeMinTicks: number;
  forceAdminLibraryOrder?: boolean;
  userDeletionGraceDays?: number;
  userActivityRetentionDays?: number;
  trustPrivateProxies?: boolean;
  trustedProxyCidrs?: string[];
  newUserPermissions?: NewUserPermissions;
  loginBackgroundSource: LoginBackgroundSource;
  loginBackgroundSourceStatus?: string;
  mediaStrategy: MediaStrategySettings;
  transcoding?: AdminTranscodingSettings;
  transcodingStatus?: AdminTranscodingStatus | null;
  transcodingOptions?: AdminTranscodingOptions;
  networkProxy?: AdminNetworkProxySettings;
};

export type AdminNetworkProxySettings = {
  configured: boolean;
  url: string | null;
  hasCredentials: boolean;
  source: "settings" | "environment" | "none" | string;
  restartRequired: boolean;
};

export type NetworkProxyDiagnostics = {
  proxySource: "settings" | "environment" | "none" | "input" | string;
  probes: NetworkProxyProbe[];
  egressIp: string | null;
  egressCountry: string | null;
};

export type NetworkProxyProbe = {
  id: string;
  label: string;
  latencyMs: number | null;
  status: number | null;
  reachable: boolean;
  error: string | null;
};

export type AdminSettingsPatch = Partial<AdminSettings> & {
  networkProxyUrl?: string | null;
};

export type RegistrationMode = "INVITATION_ONLY" | "PUBLIC_EMAIL";

export type AdminRegistrationSettings = {
  registrationMode: RegistrationMode;
  version: number;
};

export type SmtpTlsMode = "SMTPS" | "STARTTLS";

export type MailSettings = {
  host: string;
  port: number;
  tlsMode: SmtpTlsMode;
  senderName: string;
  senderEmail: string;
  siteUrl: string;
};

export type AdminMailSettingsResponse = {
  configured: boolean;
  credentialsConfigured: boolean;
  settings: MailSettings | null;
};

export type SmtpCredentialsInput = {
  username: string;
  password: string;
};

export type NewUserPermissions = {
  libraryAccessMode: AdminUserLibraryAccessMode;
  libraryIds: string[];
  canDownload: boolean;
  canPlay: boolean;
  maxSimultaneousPlaybacks: number;
  allowRemux: boolean;
  allowAudioTranscode: boolean;
  allowVideoTranscode: boolean;
};

export type MetadataWriteTarget =
  | "MEDIA_DIR"
  | "MEDIA_DIR_AND_METADATA"
  | "METADATA_ONLY";

export type MediaStrategySettings = {
  metadataLanguage: string;
  imageLanguage: string;
  region: string;
  scraperId?: string | null;
  metadataRefreshMode?: MetadataRefreshMode;
  metadataWriteTarget?: MetadataWriteTarget;
  showMetadataPending?: boolean;
  applyScope: "NEW_CONTENT" | "SELECTED_CONTENT" | "ALL_CONTENT" | string;
  images: MediaImageStrategySettings;
  subtitles: MediaSubtitleStrategySettings;
};

export type MediaImageVariantCacheSettings = {
  enabled: boolean;
  maxFiles: number;
  maxBytes: number;
  concurrency: number;
};

export type MediaImageLevelKey = "movie" | "series" | "season" | "episode";

export type MediaArtworkTypeKey =
  | "poster"
  | "backdrop"
  | "artwork"
  | "logo"
  | "thumbnail"
  | "banner"
  | "disc"
  | "wallpaper";

export type MediaArtworkSource = "SCRAPER" | "SCREENSHOT";

export type MediaArtworkOverwrite = "INHERIT" | "KEEP" | "FILL" | "OVERWRITE";

export type MediaScraperRole = "PRIMARY" | "BACKUP" | "SUPPLEMENT";

export type MediaArtworkPolicySettings = {
  enabled?: boolean;
  sources?: MediaArtworkSource[];
  scraperRoles?: MediaScraperRole[];
  overwrite?: MediaArtworkOverwrite;
  maxCount?: number;
};

export type MediaImageLevelSettings = {
  thumbnailScrapingMode?: "NONE" | "SCREENSHOT_FIRST" | "SCRAPER_FIRST";
  episodeImagePolicy?: "SCRAPER_STILL" | "LOCAL_SCREENSHOT" | "NONE";
  artworks?: Partial<Record<MediaArtworkTypeKey, MediaArtworkPolicySettings>>;
};

export type MediaImageStrategySettings = {
  poster: boolean;
  backdrop?: boolean;
  artwork: boolean;
  banner: boolean;
  logo: boolean;
  thumbnail: boolean;
  thumbnailScrapingMode: "NONE" | "SCREENSHOT_FIRST" | "SCRAPER_FIRST" | string;
  disc: boolean;
  wallpaper: boolean;
  writeToMetadata: boolean;
  maxBackdropCount: number;
  variantCache?: MediaImageVariantCacheSettings;
  levels?: Partial<Record<MediaImageLevelKey, MediaImageLevelSettings>>;
};

export type MediaSubtitleStrategySettings = {
  autoDownload: boolean;
  languages: string[];
  forcedOnly: boolean;
  hearingImpaired: boolean;
};
