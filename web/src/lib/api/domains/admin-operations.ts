import type {
  AdminAuditEvent,
  AdminJob,
  AdminJobEventPage,
  AdminTaskActivity,
  AdminScheduledTask,
  AdminScheduledTaskPage,
  AdminScheduledTaskPlanPage,
  AdminScheduledTaskPlan,
  AdminMetadataReidentifyJob,
  AdminStrmProbeJob,
  AdminChapterDetectionJob,
  AdminDanmakuMatchJob,
  ManualDanmakuSearchResponse,
  AdminLibraryCoverJob,
  AdminSettings,
  AdminSettingsPatch,
  AdminMailSettingsResponse,
  AdminRegistrationSettings,
  MailSettings,
  SmtpCredentialsInput,
  NetworkProxyDiagnostics,
  AdminMetadataCandidate,
  AdminMetadataBatchConfirmation,
  AdminItemMergeRecord,
  AdminItemMergeResult,
  AdminItemUnmergeResult,
} from "../types";
import { AdminUsersApiClient } from "./admin-users";

export class AdminOperationsApiClient extends AdminUsersApiClient {
  adminJobs(status?: string, filter?: { hasPostprocessingIssues?: boolean }) {
    const params = new URLSearchParams({ page: "1", pageSize: "50" });
    if (status) params.set("status", status);
    if (filter?.hasPostprocessingIssues !== undefined) {
      params.set("hasPostprocessingIssues", String(filter.hasPostprocessingIssues));
    }
    return this.request<{ jobs?: AdminJob[] }>(`/api/v1/admin/jobs?${params}`);
  }

  adminJobEvents(jobId: string, level = "ERROR", options?: { pageSize?: number }) {
    const params = new URLSearchParams({ page: "1", pageSize: String(options?.pageSize ?? 1), level });
    return this.request<AdminJobEventPage>(
      `/api/v1/admin/jobs/${encodeURIComponent(jobId)}/events?${params}`,
    );
  }

  adminTaskActivity() {
    return this.request<{ activities?: AdminTaskActivity[] }>(
      "/api/v1/admin/task-activity",
    );
  }

  runAdminScheduledTask(input: {
    ownerType: "GLOBAL" | "LIBRARY";
    ownerId: string;
    taskType: string;
  }) {
    return this.request<{ status: string; taskType: string; run?: Record<string, unknown> }>(
      "/api/v1/admin/scheduled-tasks/run",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  adminScheduledTasks(page = 1) {
    return this.request<AdminScheduledTaskPage>(
      `/api/v1/admin/scheduled-tasks?page=${page}&pageSize=100`,
    );
  }

  adminScheduledTaskPlans(page = 1, taskType?: string, search?: string) {
    const params = new URLSearchParams({ page: String(page), pageSize: "50" });
    if (taskType) params.set("taskType", taskType);
    if (search) params.set("search", search);
    return this.request<AdminScheduledTaskPlanPage>(
      `/api/v1/admin/scheduled-task-plans?${params}`,
    );
  }

  createAdminScheduledTaskPlan(input: {
    taskType: string;
    name: string;
    schedule?: string | null;
    isEnabled?: boolean;
    libraryIds: string[];
    resourceLimit?: Record<string, unknown>;
  }) {
    return this.request<{ plan: AdminScheduledTaskPlan }>(
      "/api/v1/admin/scheduled-task-plans",
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  updateAdminScheduledTaskPlan(
    planId: string,
    input: {
      name?: string;
      schedule?: string | null;
      isEnabled?: boolean;
      libraryIds?: string[];
      resourceLimit?: Record<string, unknown>;
    },
  ) {
    return this.request<{ plan: AdminScheduledTaskPlan }>(
      `/api/v1/admin/scheduled-task-plans/${encodeURIComponent(planId)}`,
      { method: "PATCH", body: JSON.stringify(input) },
    );
  }

  deleteAdminScheduledTaskPlan(planId: string) {
    return this.request<void>(
      `/api/v1/admin/scheduled-task-plans/${encodeURIComponent(planId)}`,
      { method: "DELETE" },
    );
  }

  runAdminScheduledTaskPlan(planId: string) {
    return this.request<{
      status: string;
      planId: string;
      taskType: string;
      runs?: Array<{ libraryId: string; run?: Record<string, unknown> }>;
      skippedLibraryIds?: string[];
    }>(
      `/api/v1/admin/scheduled-task-plans/${encodeURIComponent(planId)}/run`,
      { method: "POST" },
    );
  }

  updateAdminScheduledTask(input: {
    ownerType: "GLOBAL" | "LIBRARY";
    ownerId: string;
    taskType: string;
    schedule: string | null;
    isEnabled?: boolean;
  }) {
    return this.request<{ scheduledTask: AdminScheduledTask }>(
      "/api/v1/admin/scheduled-tasks",
      { method: "PUT", body: JSON.stringify(input) },
    );
  }

  runAutoLibraryCover(libraryId: string) {
    return this.request<{ status: string; taskType: string }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/cover/auto`,
      { method: "POST" },
    );
  }

  /**
   * Lists metadata jobs.
   *
   * `includePending` opts into the server-side pending candidate aggregation: the default page
   * leaves `pendingCount` null instead of joining job items with candidates (S6 of
   * `docs/PERFORMANCE-DB-AUDIT-HLS-SCRAPE-METADATA.md`).
   */
  adminMetadataReidentifyJobs(status?: string, options?: { includePending?: boolean }) {
    const params = new URLSearchParams({ page: "1", pageSize: "50" });
    if (status) params.set("status", status);
    if (options?.includePending) params.set("includePending", "1");
    return this.request<{ jobs?: AdminMetadataReidentifyJob[] }>(
      `/api/v1/admin/metadata/reidentify?${params}`,
    );
  }

  adminStrmProbeJobs(status?: string) {
    const params = new URLSearchParams({ page: "1", pageSize: "50" });
    if (status) params.set("status", status);
    return this.request<{ jobs?: AdminStrmProbeJob[] }>(
      `/api/v1/admin/strm-probe-jobs?${params}`,
    );
  }

  startChapterDetection(libraryId: string) {
    return this.request<{ job: AdminChapterDetectionJob }>(
      `/api/v1/admin/libraries/${encodeURIComponent(libraryId)}/chapter-detection`,
      { method: "POST", body: JSON.stringify({}) },
    );
  }

  adminChapterDetectionJobs(status?: string) {
    const params = new URLSearchParams({ page: "1", pageSize: "50" });
    if (status) params.set("status", status);
    return this.request<{ jobs?: AdminChapterDetectionJob[] }>(
      `/api/v1/admin/chapter-detection-jobs?${params}`,
    );
  }

  cancelChapterDetection(jobId: string) {
    return this.request<void>(
      `/api/v1/admin/chapter-detection-jobs/${encodeURIComponent(jobId)}/cancel`,
      { method: "POST" },
    );
  }

  retryChapterDetection(jobId: string) {
    return this.request<{ job: AdminChapterDetectionJob }>(
      `/api/v1/admin/chapter-detection-jobs/${encodeURIComponent(jobId)}/retry`,
      { method: "POST" },
    );
  }

  adminDanmakuMatchJobs(status?: string) {
    const params = new URLSearchParams({ page: "1", pageSize: "50" });
    if (status) params.set("status", status);
    return this.request<{ jobs?: AdminDanmakuMatchJob[] }>(
      `/api/v1/admin/danmaku/match-jobs?${params}`,
    );
  }

  adminLibraryCoverJobs(status?: string) {
    const params = new URLSearchParams({ page: "1", pageSize: "50" });
    if (status) params.set("status", status);
    return this.request<{ jobs?: AdminLibraryCoverJob[] }>(
      `/api/v1/admin/library-cover-jobs?${params}`,
    );
  }

  /**
   * Administrator manual danmaku candidates for one item (ADR-052 P5).
   *
   * `query` defaults to the item's own title on the server; `limit` defaults to 20 and is capped at
   * 50. Every search reaches the upstream provider, so the endpoint is rate limited per session and
   * answers `429 RATE_LIMITED` when the budget is exhausted.
   */
  manualDanmakuSearch(
    itemId: string,
    options?: { query?: string; sourceId?: string; limit?: number },
  ) {
    const params = new URLSearchParams();
    if (options?.query) params.set("query", options.query);
    if (options?.sourceId) params.set("sourceId", options.sourceId);
    if (options?.limit !== undefined) params.set("limit", String(options.limit));
    const search = params.toString();
    return this.request<ManualDanmakuSearchResponse>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/danmaku/search${search ? `?${search}` : ""}`,
    );
  }

  /** Queues the single-item manual danmaku match job; answers `202` with the match job. */
  startManualDanmakuMatch(
    itemId: string,
    selection: {
      sourceId?: string;
      provider?: string;
      animeId?: string;
      episodeId: string;
      overwrite: boolean;
    },
  ) {
    return this.request<{ job: AdminDanmakuMatchJob }>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/danmaku/match`,
      { method: "POST", body: JSON.stringify(selection) },
    );
  }

  /**
   * Deletes the registered sidecar file and its danmaku track of one media source.
   *
   * A sidecar the user wrote next to the media file (no provider) is only removed with
   * `confirmUserSidecar: true`; the server answers `409` otherwise.
   */
  deleteItemDanmaku(
    itemId: string,
    options?: { sourceId?: string; confirmUserSidecar?: boolean },
  ) {
    const params = new URLSearchParams();
    if (options?.sourceId) params.set("sourceId", options.sourceId);
    if (options?.confirmUserSidecar) params.set("confirmUserSidecar", "true");
    const query = params.toString();
    return this.request<void>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/danmaku${query ? `?${query}` : ""}`,
      { method: "DELETE" },
    );
  }

  cancelDanmakuMatch(jobId: string) {
    return this.request<void>(
      `/api/v1/admin/danmaku/match-jobs/${encodeURIComponent(jobId)}/cancel`,
      { method: "POST" },
    );
  }

  retryDanmakuMatch(jobId: string) {
    return this.request<{ job: AdminDanmakuMatchJob }>(
      `/api/v1/admin/danmaku/match-jobs/${encodeURIComponent(jobId)}/retry`,
      { method: "POST" },
    );
  }

  cancelStrmProbeJob(jobId: string) {
    return this.request<void>(
      `/api/v1/admin/strm-probe-jobs/${encodeURIComponent(jobId)}/cancel`,
      { method: "POST" },
    );
  }

  retryStrmProbeJob(jobId: string) {
    return this.request<{ job: AdminStrmProbeJob }>(
      `/api/v1/admin/strm-probe-jobs/${encodeURIComponent(jobId)}/retry`,
      { method: "POST" },
    );
  }

  adminMetadataReidentifyJob(jobId: string) {
    return this.request<{ job: AdminMetadataReidentifyJob }>(
      `/api/v1/admin/metadata/reidentify/${encodeURIComponent(jobId)}`,
    );
  }

  retryMetadataReidentify(jobId: string) {
    return this.request<{ job: AdminMetadataReidentifyJob }>(
      `/api/v1/admin/metadata/reidentify/${encodeURIComponent(jobId)}`,
      { method: "POST" },
    );
  }

  cancelMetadataReidentify(jobId: string) {
    return this.request<void>(
      `/api/v1/admin/metadata/reidentify/${encodeURIComponent(jobId)}/cancel`,
      { method: "POST" },
    );
  }

  cancelAdminJob(jobId: string) {
    return this.request<void>(`/api/v1/admin/jobs/${encodeURIComponent(jobId)}/cancel`, {
      method: "POST",
    });
  }

  retryAdminJob(jobId: string) {
    return this.request<{ job: AdminJob }>(`/api/v1/admin/jobs/${encodeURIComponent(jobId)}/retry`, {
      method: "POST",
    });
  }

  adminLogs() {
    return this.request<{ events?: AdminAuditEvent[] }>(
      "/api/v1/admin/logs?page=1&pageSize=50",
    );
  }

  exportAdminLogs(from: string, to: string) {
    const params = new URLSearchParams({ from, to });
    return this.requestBlob(
      `/api/v1/admin/logs/export?${params}`,
      from === to ? "application/x-ndjson" : "application/zip",
    );
  }

  adminSettings() {
    return this.request<AdminSettings>("/api/v1/admin/settings");
  }

  updateAdminSettings(input: AdminSettingsPatch) {
    return this.request<AdminSettings>("/api/v1/admin/settings", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  adminHexConfig() {
    return this.request<{
      data: Record<string, unknown> & {
        system?: { webhook_api_key?: string; [key: string]: unknown };
        organizer?: { tmdb_api_key?: string; [key: string]: unknown };
      };
      revision?: string;
    }>("/api/hex/config");
  }

  updateAdminHexConfig(payload: { data: Record<string, unknown>; revision?: string }) {
    return this.request<{ reload_error?: string }>("/api/hex/config", {
      method: "PUT",
      body: JSON.stringify(payload),
    });
  }

  adminRegistrationSettings() {
    return this.request<AdminRegistrationSettings>("/api/v1/admin/settings/registration");
  }

  updateAdminRegistrationSettings(input: AdminRegistrationSettings) {
    return this.request<AdminRegistrationSettings>("/api/v1/admin/settings/registration", {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  adminMailSettings() {
    return this.request<AdminMailSettingsResponse>("/api/v1/admin/settings/mail");
  }

  updateAdminMailSettings(input: MailSettings) {
    return this.request<void>("/api/v1/admin/settings/mail", {
      method: "PUT",
      body: JSON.stringify(input),
    });
  }

  updateAdminMailCredentials(input: SmtpCredentialsInput) {
    return this.request<void>("/api/v1/admin/settings/mail/credentials", {
      method: "PUT",
      body: JSON.stringify(input),
    });
  }

  deleteAdminMailCredentials() {
    return this.request<void>("/api/v1/admin/settings/mail/credentials", {
      method: "DELETE",
    });
  }

  testAdminMailConnection() {
    return this.request<{ reachable: boolean }>("/api/v1/admin/settings/mail/test", {
      method: "POST",
      body: JSON.stringify({}),
    });
  }

  confirmAdminMetadata(itemIds: string[]) {
    return this.request<AdminMetadataBatchConfirmation>("/api/v1/admin/metadata/confirm", {
      method: "POST",
      body: JSON.stringify({ itemIds }),
    });
  }

  mergeAdminItems(input: { itemIds: string[]; primaryItemId: string }) {
    return this.request<AdminItemMergeResult>("/api/v1/admin/items/merge", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  adminItemMerges(itemId: string) {
    return this.request<{ records?: AdminItemMergeRecord[] }>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/merges?offset=0&limit=50`,
    );
  }

  unmergeAdminItems(input: { primaryItemId: string; mergedItemId: string }) {
    return this.request<AdminItemUnmergeResult>("/api/v1/admin/items/unmerge", {
      method: "POST",
      body: JSON.stringify(input),
    });
  }

  testAdminNetworkProxy(networkProxyUrl?: string) {
    return this.request<NetworkProxyDiagnostics>(
      "/api/v1/admin/settings/network-proxy/test",
      {
        method: "POST",
        body: JSON.stringify(networkProxyUrl ? { networkProxyUrl } : {}),
      },
    );
  }

  adminItemCandidates(itemId: string) {
    return this.request<{ items?: AdminMetadataCandidate[]; total?: number }>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/identify/candidates?page=1&pageSize=50`,
    );
  }

  searchAdminItemCandidates(itemId: string, query: string, year?: number) {
    return this.request<{ items?: AdminMetadataCandidate[]; total?: number }>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/identify/candidates`,
      { method: "POST", body: JSON.stringify({ query, year }) },
    );
  }

  selectAdminMetadata(itemId: string, candidateId: string, mode: "fillMissing" | "refreshUnlocked") {
    return this.request<{ itemId: string; candidateId: string; status: string }>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/identify/candidates/${encodeURIComponent(candidateId)}/select`,
      { method: "POST", body: JSON.stringify({ mode }) },
    );
  }
}
