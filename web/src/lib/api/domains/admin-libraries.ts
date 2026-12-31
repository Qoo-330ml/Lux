import type {
  AdminDashboard,
  AdminHealth,
  AdminJob,
  AdminDanmakuMatchJob,
  AdminLibraryDeletionJob,
  AdminLibraryDeletionJobsPage,
  AdminLibrary,
  AdminRoot,
  AdminEmbyMigrationConnection,
  AdminEmbyMigrationSourceUserPage,
  AdminEmbyMigrationScope,
  AdminEmbyMigrationImport,
  AdminEmbyMigrationJob,
  AdminEmbyMigrationMatch,
  AdminEmbyMigrationPage,
  AdminEmbyMigrationPersonFavorite,
  AdminEmbyMigrationUserLink,
  AdminMetadataReidentifyStart,
  AdminHexPluginCheckUpdateResponse,
  AdminHexPluginPackagesResponse,
  AdminHexPluginUpgradeResponse,
  AdminPlugin,
  AdminPluginConfigImageUpload,
  AdminPluginHealthReport,
  AdminPluginLogsResponse,
  AdminPluginStore,
  AdminWebhookDelivery,
  AdminWebhookDestination,
  AdminWecomCallbackConfig,
  AdminWecomCallbackUpdateResult,
  ChapterSource,
  MetadataRefreshMode,
  AdminDirectoryPage,
  PluginUiMountView,
} from "../types";
import { PlaybackApiClient } from "./playback";

export class AdminLibrariesApiClient extends PlaybackApiClient {
  adminHealth() {
    return this.request<AdminHealth>("/api/v1/admin/health");
  }

  adminDashboard() {
    return this.request<AdminDashboard>("/api/v1/admin/dashboard");
  }

  testAdminEmbyMigration() {
    return this.request<AdminEmbyMigrationConnection>("/api/v1/admin/emby-migration/test", {
      method: "POST",
      body: JSON.stringify({}),
    });
  }

  adminEmbyMigrationSourceUsers(page = 1, search?: string) {
    const params = new URLSearchParams({ page: String(page), pageSize: "100" });
    const normalizedSearch = search?.trim();
    if (normalizedSearch) params.set("search", normalizedSearch);
    return this.request<AdminEmbyMigrationSourceUserPage>(
      `/api/v1/admin/emby-migration/source-users?${params.toString()}`,
    );
  }

  createAdminEmbyMigration(input: {
    dryRun: boolean;
    mergePolicy: "MERGE" | "OVERWRITE" | "SKIP";
    embyUserIds: string[];
    scope: AdminEmbyMigrationScope;
  }) {
    return this.request<{ job: AdminEmbyMigrationJob }>("/api/v1/admin/emby-migration", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  adminEmbyMigrations(page = 1) {
    return this.request<{ jobs?: AdminEmbyMigrationJob[]; total?: number; page?: number; pageSize?: number }>(
      `/api/v1/admin/emby-migration?page=${page}&pageSize=20`,
    );
  }

  adminEmbyMigration(jobId: string) {
    return this.request<{ job: AdminEmbyMigrationJob }>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}`,
    );
  }

  cancelAdminEmbyMigration(jobId: string) {
    return this.request<{ cancelRequested: boolean }>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}/cancel`,
      { method: "POST" },
    );
  }

  retryAdminEmbyMigration(jobId: string) {
    return this.request<{ jobId: string; status: string }>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}/retry`,
      { method: "POST" },
    );
  }

  adminEmbyMigrationUsers(jobId: string, page = 1) {
    return this.request<AdminEmbyMigrationPage<AdminEmbyMigrationUserLink>>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}/users?page=${page}&pageSize=50`,
    );
  }

  adminEmbyMigrationMatches(jobId: string, page = 1) {
    return this.request<AdminEmbyMigrationPage<AdminEmbyMigrationMatch>>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}/matches?page=${page}&pageSize=50`,
    );
  }

  adminEmbyMigrationImports(jobId: string, page = 1) {
    return this.request<AdminEmbyMigrationPage<AdminEmbyMigrationImport>>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}/imports?page=${page}&pageSize=50`,
    );
  }

  adminEmbyMigrationPersonFavorites(jobId: string, page = 1) {
    return this.request<AdminEmbyMigrationPage<AdminEmbyMigrationPersonFavorite>>(
      `/api/v1/admin/emby-migration/${encodeURIComponent(jobId)}/person-favorites?page=${page}&pageSize=50`,
    );
  }

  adminLibraries() {
    return this.request<{ libraries?: AdminLibrary[] }>("/api/v1/admin/libraries");
  }

  adminChapterSources() {
    return this.request<{ sources?: ChapterSource[]; total?: number; page?: number; pageSize?: number }>(
      "/api/v1/admin/chapter-sources?page=1&pageSize=100",
    );
  }

  adminPlugins() {
    return this.request<{ edition?: string; plugins?: AdminPlugin[]; total?: number; page?: number; pageSize?: number }>(
      "/api/v1/admin/plugins?page=1&pageSize=50",
    );
  }

  adminPluginStore() {
    return this.request<AdminPluginStore>("/api/v1/admin/plugin-store");
  }

  updateAdminPluginStore(urls: string[]) {
    return this.request<AdminPluginStore>("/api/v1/admin/plugin-store", {
      method: "PUT",
      body: JSON.stringify({ urls }),
    });
  }

  adminInstalledPlugins() {
    return this.request<{ edition?: string; plugins?: AdminPlugin[]; total?: number; page?: number; pageSize?: number }>(
      "/api/v1/admin/plugins/installed?page=1&pageSize=50",
    );
  }

  adminPluginUiMounts() {
    return this.request<{ mounts?: PluginUiMountView[] }>("/api/v1/admin/plugins/ui-mounts");
  }

  userPluginUiMounts() {
    return this.request<{ mounts?: PluginUiMountView[] }>("/api/v1/user/plugins/ui-mounts");
  }

  publicPluginUiMounts() {
    return this.request<{ mounts?: PluginUiMountView[] }>("/api/v1/public/plugins/ui-mounts");
  }

  adminNotificationProviders() {
    return this.request<{ plugins?: AdminPlugin[]; total?: number; page?: number; pageSize?: number }>(
      "/api/v1/admin/notification-providers?page=1&pageSize=50",
    );
  }

  adminWebhookDestinations() {
    return this.request<{ destinations?: AdminWebhookDestination[]; page?: number; pageSize?: number }>(
      "/api/v1/admin/notification-destinations?page=1&pageSize=50",
    );
  }

  createAdminWebhookDestination(input: {
    name: string;
    url: string;
    enabled: boolean;
    allowPrivateNetwork: boolean;
    eventTypes: string[];
    payloadFormat: "LUX" | "EMBY";
    secret?: string;
    providerPluginId?: string;
    providerConfig?: Record<string, unknown>;
  }) {
    return this.request<{ destination: AdminWebhookDestination; secret: string }>(
      "/api/v1/admin/notification-destinations",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  updateAdminWebhookDestination(destinationId: string, input: {
    name?: string;
    url?: string;
    enabled?: boolean;
    allowPrivateNetwork?: boolean;
    eventTypes?: string[];
    payloadFormat?: "LUX" | "EMBY";
    providerPluginId?: string;
    providerConfig?: Record<string, unknown>;
    /** A new credential for a provider that declares a secret field; empty leaves it unchanged. */
    secret?: string;
  }) {
    return this.request<{ destination: AdminWebhookDestination }>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}`,
      { method: "PATCH", body: JSON.stringify(input) },
    );
  }

  deleteAdminWebhookDestination(destinationId: string) {
    return this.request<void>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}`,
      { method: "DELETE" },
    );
  }

  testAdminWebhookDestination(destinationId: string) {
    return this.request<{ status: number }>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}/test`,
      { method: "POST" },
    );
  }

  rotateAdminWebhookSecret(destinationId: string, secret?: string) {
    return this.request<{ secret: string }>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}/rotate-secret`,
      secret ? { method: "POST", body: JSON.stringify({ secret }) } : { method: "POST" },
    );
  }

  adminWecomCallback(destinationId: string) {
    return this.request<{ wecomCallback: AdminWecomCallbackConfig }>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}/wecom-callback`,
    );
  }

  updateAdminWecomCallback(destinationId: string, input: {
    enabled: boolean;
    token?: string;
    encodingAesKey?: string;
    adminUsers?: string;
  }) {
    return this.request<AdminWecomCallbackUpdateResult>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}/wecom-callback`,
      { method: "PUT", body: JSON.stringify(input) },
    );
  }

  syncAdminWecomMenu(destinationId: string) {
    return this.request<{ synced: boolean; message: string }>(
      `/api/v1/admin/notification-destinations/${encodeURIComponent(destinationId)}/wecom-callback/sync-menu`,
      { method: "POST" },
    );
  }

  adminWebhookDeliveries(params: { page: number; pageSize: number; status?: string; destinationId?: string }) {
    const query = new URLSearchParams({ page: String(params.page), pageSize: String(params.pageSize) });
    if (params.status) query.set("status", params.status);
    if (params.destinationId) query.set("destinationId", params.destinationId);
    return this.request<{ deliveries?: AdminWebhookDelivery[]; page?: number; pageSize?: number; total?: number }>(
      `/api/v1/admin/notification-deliveries?${query.toString()}`,
    );
  }

  retryAdminWebhookDelivery(deliveryId: string) {
    return this.request<void>(
      `/api/v1/admin/notification-deliveries/${encodeURIComponent(deliveryId)}/retry`,
      { method: "POST" },
    );
  }

  installAdminPlugin(pluginId: string) {
    return this.request<{ plugin: AdminPlugin }>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/install`,
      { method: "POST" },
    );
  }

  updateAdminPlugin(pluginId: string) {
    return this.request<{ plugin: AdminPlugin }>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/update`,
      { method: "POST" },
    );
  }

  uninstallAdminPlugin(pluginId: string) {
    return this.request<void>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}`,
      { method: "DELETE" },
    );
  }

  updateAdminPluginEnabled(pluginId: string, enabled: boolean, approveHostApi?: string[]) {
    const payload = approveHostApi ? { enabled, approveHostApi } : { enabled };
    return this.request<{ plugin: AdminPlugin }>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/enabled`,
      { method: "PATCH", body: JSON.stringify(payload) },
    );
  }

  adminPluginLogs(pluginId: string, limit = 200) {
    return this.request<AdminPluginLogsResponse>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/logs?limit=${encodeURIComponent(String(limit))}`,
    );
  }

  adminPluginHealth(pluginId: string) {
    return this.request<AdminPluginHealthReport>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/health`,
    );
  }

  updateAdminPluginConfig(
    pluginId: string,
    input: string | Record<string, unknown>,
  ) {
    const body = typeof input === "string" ? { apiKey: input } : input;
    return this.request<{ plugin: AdminPlugin }>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/config`,
      { method: "PUT", body: JSON.stringify(body) },
    );
  }

  uploadAdminPluginConfigImage(pluginId: string, fieldKey: string, file: File) {
    return this.request<AdminPluginConfigImageUpload>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/config/image/${encodeURIComponent(fieldKey)}`,
      {
        method: "PUT",
        headers: { "Content-Type": file.type || "application/octet-stream" },
        body: file,
      },
    );
  }

  runAdminPlugin(pluginId: string) {
    return this.request<{ operationId: string; jobs: Array<Record<string, unknown>> }>(
      `/api/v1/admin/plugins/${encodeURIComponent(pluginId)}/run`,
      { method: "POST" },
    );
  }

  adminHexPluginPackages() {
    return this.request<AdminHexPluginPackagesResponse>("/api/hex/plugins/packages");
  }

  installAdminHexPlugin(pluginId: string) {
    return this.request<{ ok: boolean; id: string; installed: boolean; enabled: boolean }>(
      `/api/hex/plugins/packages/${encodeURIComponent(pluginId)}/install`,
      { method: "POST", body: JSON.stringify({}) },
    );
  }

  updateAdminHexPluginEnabled(pluginId: string, enabled: boolean) {
    return this.request<{ ok: boolean; id: string; enabled: boolean; configured: boolean }>(
      `/api/hex/plugins/packages/${encodeURIComponent(pluginId)}/enabled`,
      { method: "PUT", body: JSON.stringify({ enabled }) },
    );
  }

  uninstallAdminHexPlugin(
    pluginId: string,
    options?: { deleteInstances?: boolean; deleteState?: boolean },
  ) {
    const params = new URLSearchParams();
    if (options?.deleteInstances) params.set("delete_instances", "true");
    if (options?.deleteState) params.set("delete_state", "true");
    const qs = params.toString();
    return this.request<{ ok: boolean; deleted_id: string; deleted_instance_count?: number }>(
      `/api/hex/plugins/packages/${encodeURIComponent(pluginId)}${qs ? `?${qs}` : ""}`,
      { method: "DELETE" },
    );
  }

  checkAdminHexPluginUpdate(pluginId: string) {
    return this.request<AdminHexPluginCheckUpdateResponse>(
      `/api/hex/plugins/packages/${encodeURIComponent(pluginId)}/check-update`,
      { method: "POST", body: JSON.stringify({}) },
    );
  }

  upgradeAdminHexPlugin(pluginId: string) {
    return this.request<AdminHexPluginUpgradeResponse>(
      `/api/hex/plugins/packages/${encodeURIComponent(pluginId)}/upgrade`,
      { method: "POST", body: JSON.stringify({}) },
    );
  }

  createAdminLibrary(input: {
    name: string;
    kind: string;
    scraperId?: string | null;
    scrapers?: Array<{ scraperId: string; role: string }>;
    chapterSourceId?: string | null;
    realtimeWatchEnabled?: boolean;
    realtimeMetadataAutoMatchEnabled?: boolean;
  }) {
    return this.request<{ library: AdminLibrary }>("/api/v1/admin/libraries", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  updateAdminLibrary(libraryId: string, input: Record<string, unknown>) {
    return this.request<{ library: AdminLibrary }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}`,
      { method: "PATCH", body: JSON.stringify(input) },
    );
  }

  updateAdminLibraryCover(libraryId: string, file: Blob) {
    return this.request<{ library: AdminLibrary }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/cover`,
      {
        method: "PUT",
        headers: { "Content-Type": file.type || "application/octet-stream" },
        body: file,
      },
    );
  }

  deleteAdminLibrary(libraryId: string) {
    return this.request<{ job: AdminLibraryDeletionJob }>(`/api/v1/admin/libraries/${encodeURIComponent(libraryId)}`, {
      method: "DELETE",
    });
  }

  adminLibraryDeletionJobs(status?: string, page = 1, pageSize = 20) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    if (status) params.set("status", status);
    return this.request<AdminLibraryDeletionJobsPage>(`/api/v1/admin/library-deletion-jobs?${params}`);
  }

  retryAdminLibraryDeletion(jobId: string) {
    return this.request<{ job: AdminLibraryDeletionJob }>(
      `/api/v1/admin/library-deletion-jobs/${encodeURIComponent(jobId)}/retry`,
      { method: "POST" },
    );
  }

  addAdminLibraryRoot(libraryId: string, path: string) {
    return this.request<{ root: AdminRoot; warnings?: string[]; scanJob?: AdminJob }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/roots`,
      { method: "POST", body: JSON.stringify({ path }) },
    );
  }

  adminDirectories(path = "/", page = 1, pageSize = 50) {
    const params = new URLSearchParams({ path, page: String(page), pageSize: String(pageSize) });
    return this.request<AdminDirectoryPage>(`/api/v1/admin/directories?${params}`);
  }

  deleteAdminLibraryRoot(libraryId: string, rootId: string) {
    return this.request<void>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/roots/${encodeURIComponent(rootId)}`,
      { method: "DELETE" },
    );
  }

  startAdminScan(libraryId: string) {
    return this.request<{ job: AdminJob }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/scan`,
      { method: "POST" },
    );
  }

  startLibraryMetadataReidentify(libraryId: string) {
    return this.request<AdminMetadataReidentifyStart>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/reidentify`,
      { method: "POST" },
    );
  }

  startLibraryMetadataRefresh(libraryId: string, mode: MetadataRefreshMode) {
    return this.request<AdminMetadataReidentifyStart>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/metadata/refresh`,
      { method: "POST", body: JSON.stringify({ mode }) },
    );
  }

  startLibraryDanmakuMatch(
    libraryId: string,
    options?: { concurrency?: number; overwrite?: boolean },
  ) {
    return this.request<{ job: AdminDanmakuMatchJob }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/danmaku/match`,
      {
        method: "POST",
        body: JSON.stringify({
          concurrency: options?.concurrency ?? 2,
          overwrite: options?.overwrite ?? false,
        }),
      },
    );
  }
}
