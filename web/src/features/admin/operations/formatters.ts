import type {
  AdminAuditEvent,
  AdminChapterDetectionJob,
  AdminDanmakuMatchJob,
  AdminJob,
  AdminLibrary,
  AdminLibraryCoverJob,
  AdminMetadataReidentifyJob,
  AdminScheduledTask,
  AdminScheduledTaskPlan,
  AdminStrmProbeJob,
} from "../../../lib/api/types";

export type OperationsTab = "registered" | "runs" | "logs";

export type OperationsJob =
  | (AdminJob & { kind: "scan"; jobType: string; libraryId?: string | null })
  | (AdminMetadataReidentifyJob & { kind: "metadata"; jobType: string; libraryId?: string | null })
  | (AdminStrmProbeJob & { kind: "strm"; jobType: string; libraryId?: string | null })
  | (AdminChapterDetectionJob & { kind: "chapter"; jobType: string; libraryId?: string | null })
  | (AdminDanmakuMatchJob & { kind: "danmaku"; jobType: string; libraryId?: string | null })
  | (AdminLibraryCoverJob & { kind: "cover"; jobType: string; libraryId?: string | null });

export type AuditMetadataRow = { key: string; label: string; value: string };

export const JOB_STATUS_LABELS: Record<string, string> = {
  PENDING: "等待中",
  QUEUED: "等待中",
  RUNNING: "运行中",
  COMPLETED: "已完成",
  COMPLETED_WITH_ISSUES: "已完成，有问题",
  DEFERRED: "已延后",
  FAILED: "失败",
  CANCELLED: "已取消",
};

export const JOB_TYPE_LABELS: Record<string, string> = {
  RECONCILE_LIBRARY: "全量校验",
  SCAN: "媒体库扫描",
  INCREMENTAL_SCAN: "实时增量扫描",
  RECONCILIATION_SCAN: "全量校验",
  TMDB_REIDENTIFY: "整库元数据匹配",
  METADATA_REIDENTIFY: "整库元数据匹配",
  REIDENTIFY: "整库元数据匹配",
  FILL_MISSING: "元数据仅补全",
  FULL_REFRESH: "元数据完整刷新",
  AUTO_LIBRARY_COVER: "自动生成媒体库封面",
  STRM_MEDIA_INFO: "STRM 媒体信息扫描",
  CHAPTER_DETECTION: "片头片尾检测",
  DANMAKU_MATCH: "弹幕匹配",
  RATINGS_SYNC: "评分同步",
};

export const AUDIT_EVENT_LABELS: Record<string, string> = {
  METADATA_EDITED: "编辑元数据",
  SETTINGS_UPDATED: "更新服务端设置",
  LIBRARY_ACCESS_UPDATED: "更新媒体库权限",
  SCAN_STARTED: "开始扫描媒体库",
  SCAN_CANCELLED: "取消扫描任务",
  SCAN_RETRIED: "重试扫描任务",
  METADATA_REIDENTIFY_STARTED: "开始整库元数据匹配",
  METADATA_REIDENTIFY_RETRIED: "重试元数据匹配",
  METADATA_REFRESH_STARTED: "开始元数据刷新",
  METADATA_SEARCHED: "搜索元数据候选",
  METADATA_SELECTED: "确认元数据候选",
  USER_CREATED: "创建用户",
  USER_UPDATED: "更新用户",
  USER_DISABLED: "禁用用户",
  PLUGIN_INSTALLED: "安装插件",
  PLUGIN_CONFIG_UPDATED: "更新插件配置",
  LIBRARY_CREATED: "创建媒体库",
  LIBRARY_UPDATED: "更新媒体库",
  LIBRARY_COVER_UPDATED: "更新媒体库封面",
  LIBRARY_ROOT_ADDED: "添加媒体库路径",
  LIBRARY_ROOT_DELETED: "删除媒体库路径",
  LIBRARY_DELETED: "删除媒体库",
  SCHEDULE_UPDATED: "更新计划任务",
  SCHEDULE_PLAN_DELETED: "删除执行计划",
  LIBRARY_COVER_GENERATION_STARTED: "开始生成媒体库封面",
  STRM_PROBE_STARTED: "开始 STRM 媒体信息扫描",
  STRM_PROBE_CANCEL_REQUESTED: "取消 STRM 媒体信息扫描",
  STRM_PROBE_RETRIED: "重试 STRM 媒体信息扫描",
  CHAPTER_DETECTION_STARTED: "开始片头片尾检测",
  CHAPTER_DETECTION_CANCEL_REQUESTED: "取消片头片尾检测",
  CHAPTER_DETECTION_RETRIED: "重试片头片尾检测",
  DANMAKU_MATCH_STARTED: "开始弹幕匹配",
  DANMAKU_MATCH_CANCEL_REQUESTED: "取消弹幕匹配",
  DANMAKU_MATCH_RETRIED: "重试弹幕匹配",
  PLAYBACK_STARTED: "开始播放",
  PLAYBACK_PAUSED: "暂停播放",
  PLAYBACK_STOPPED: "停止播放",
  PLAYBACK_PROGRESS: "播放进度",
  ADMIN_API_KEY_REVOKED: "吊销管理 API 密钥",
  ADMIN_API_KEY_ROTATED: "轮换管理 API 密钥",
  API_TOKEN_CREATED: "创建 API 令牌",
  API_TOKEN_UPDATED: "更新 API 令牌",
  API_TOKEN_ROTATED: "轮换 API 令牌",
  API_TOKEN_REVOKED: "吊销 API 令牌",
  COLLECTION_REFRESHED: "刷新合集",
  EMBY_MIGRATION_CREATED: "创建 Emby 迁移任务",
  EMBY_REFRESH_STARTED: "开始 Emby 数据刷新",
  IMAGE_DELETED: "删除图片",
  IMAGE_SELECTED: "选择图片",
  LIBRARY_ACCESS_MODE_UPDATED: "更新媒体库访问模式",
  LIBRARY_DELETION_REQUESTED: "请求删除媒体库",
  LIBRARY_DELETION_RETRIED: "重试删除媒体库",
  LOCAL_METADATA_REFRESH_STARTED: "开始本地元数据刷新",
  MEDIA_DELETED: "删除媒体",
  MEDIA_ITEMS_MERGED: "合并媒体条目",
  MEDIA_ITEM_UNMERGED: "拆分媒体条目",
  METADATA_BATCH_CONFIRMED: "批量确认元数据",
  METADATA_REIDENTIFY_CANCELLED: "取消元数据匹配",
  PEOPLE_INDEX_REBUILD_CANCEL_REQUESTED: "取消人物索引重建",
  PEOPLE_INDEX_REBUILD_QUEUED: "排队重建人物索引",
  PERSON_FIELD_LOCKS_UPDATED: "更新人物字段锁定",
  PERSON_IDENTITY_SPLIT: "拆分人物身份",
  PERSON_MATCH_CONFIRMED: "确认人物匹配",
  PERSON_MATCH_REJECTED: "拒绝人物匹配",
  PERSON_MATCH_UNDONE: "撤销人物匹配",
  PERSON_METADATA_EDITED: "编辑人物资料",
  PLUGIN_ENABLED: "启用插件",
  PLUGIN_STORE_UPDATED: "更新插件商店",
  PLUGIN_UNINSTALLED: "卸载插件",
  PLUGIN_UPDATED: "更新插件",
  SCAN_PATH_STARTED: "开始扫描指定路径",
  SUBTITLE_UPDATED: "更新字幕",
  TRANSCODING_SESSION_STOPPED: "停止转码会话",
  USER_ACCOUNT_PREFERENCES_COPIED: "复制用户账户偏好",
  USER_CONTENT_RESTRICTIONS_UPDATED: "更新用户内容限制",
  USER_DELETED: "删除用户",
  USER_EMBY_LOGIN_SESSIONS_REVOKED: "注销用户全部 Emby 登录会话",
  USER_EMBY_LOGIN_SESSION_REVOKED: "注销用户 Emby 登录会话",
  USER_INVITATION_CREATED: "创建用户邀请",
  USER_INVITATION_RESEND_QUEUED: "重发用户邀请",
  USER_INVITATION_REVOKED: "撤销用户邀请",
  USER_PERMISSION_GROUPS_COPIED: "复制用户权限组",
  USER_PERMISSION_PRESET_APPLIED: "应用权限预设",
  USER_PERMISSION_PRESET_CREATED: "创建权限预设",
  USER_PERMISSION_PRESET_DELETED: "删除权限预设",
  USER_PERMISSION_PRESET_UPDATED: "更新权限预设",
  USER_PLAYBACK_POLICY_UPDATED: "更新用户播放策略",
  USER_PLAYBACK_STOPPED: "停止用户播放",
  USER_PURGED: "彻底清除用户",
  USER_REGISTRATION_APPROVED: "通过注册申请",
  USER_REGISTRATION_REJECTED: "拒绝注册申请",
  USER_RESTORED: "恢复用户",
  USER_SESSION_REVOKED: "注销用户会话",
};

export const ERROR_LABELS: Record<string, string> = {
  INVALID_ITEM_COUNT: "任务条目数量无效",
  INVALID_SEARCH: "无法从条目名称生成搜索条件",
  ITEM_NOT_FOUND: "媒体条目不存在",
  TMDB_UNAVAILABLE: "TMDb 服务暂时不可用",
  SCRAPER_UNAVAILABLE: "元数据刮削器不可用",
  CANDIDATE_ERROR: "候选搜索失败",
  LOW_CONFIDENCE: "匹配分数不足，待人工复核",
  NO_CANDIDATE: "没有找到匹配候选",
  METADATA_WRITE_FAILED: "元数据写回失败",
  METADATA_NFO_WRITE_FAILED: "NFO 写回失败",
  METADATA_IMAGE_WRITE_FAILED: "图片下载或写回失败",
  METADATA_PEOPLE_WRITE_FAILED: "演员信息写回失败",
  METADATA_STORAGE_FAILED: "元数据数据库写入失败",
  METADATA_WRITE_UNAVAILABLE: "元数据写回服务不可用",
  ITEM_ISSUES: "部分条目处理失败",
  DISPATCH_FAILED: "任务未能加入执行队列，可重试",
  QUEUE_INCOMPLETE: "任务未处理完即中断，可重试",
  DEFERRED_PROVIDER_UNAVAILABLE: "刮削器暂不可用，已延后重试",
  PARTIAL_PROVIDER_UNAVAILABLE: "部分条目刮削器暂不可用，已完成的部分已保留，失败项会自动重试",
  WORKER_FAILED: "任务工作线程异常退出",
  STORAGE_ERROR: "数据库处理失败",
  SQLITE_BUSY: "SQLite 写入繁忙，扫描重试后仍失败",
  SQLITE_LOCKED: "SQLite 数据库锁冲突，扫描重试后仍失败",
  POSTPROCESSING_FAILED: "部分后处理未完成，已完成部分已保留",
  POSTPROCESSING_TARGET_ROOT_UNAVAILABLE: "媒体库路径不可用，请恢复路径后重试",
  PROBE_FAILED: "媒体信息探测失败",
  METADATA_FAILED: "元数据处理失败",
  THUMBNAIL_FAILED: "缩略图生成失败",
};

const AUDIT_METADATA_LABELS: Record<string, string> = {
  libraryId: "媒体库",
  pluginId: "插件",
  jobId: "任务",
  newJobId: "新任务",
  jobCount: "任务数",
  itemId: "条目",
  itemCount: "条目数",
  fileCount: "文件数",
  sourceCount: "来源数",
  setId: "合集",
  mode: "模式",
  scope: "范围",
  kind: "类型",
  transcodingEnabled: "转码已启用",
  transcodingPreset: "转码预设",
  processed: "已处理",
  discovered: "已发现",
  generated: "已生成",
  reused: "已复用",
  considered: "已考虑",
  failed: "失败",
  skipped: "跳过",
  elapsedMs: "耗时（毫秒）",
  itemTitle: "条目名称",
  client: "客户端",
  clientVersion: "客户端版本",
  deviceName: "设备名",
  deviceType: "设备类型",
  state: "状态",
  remoteIp: "IP地址",
};

const PLAYBACK_STATE_LABELS: Record<string, string> = {
  PLAYING: "播放中",
  PAUSED: "已暂停",
  STOPPED: "已停止",
};

const TARGET_TYPE_LABELS: Record<string, string> = {
  library: "媒体库",
  scan_job: "扫描任务",
  metadata_reidentify_job: "元数据任务",
  strm_probe_operation: "STRM任务",
  settings: "服务端设置",
  user: "用户",
  plugin: "插件",
  scheduled_task: "注册任务",
  item: "媒体条目",
  media_item: "媒体条目",
  items: "媒体条目",
  media_items: "媒体条目",
  metadata_items: "媒体条目",
  item_image: "图片",
  media_stream: "媒体流",
  user_permission_preset: "权限预设",
  user_invitation: "用户邀请",
  user_registration_request: "注册申请",
  user_library_access: "用户媒体库权限",
  registration_settings: "注册设置",
  person: "人物",
  person_match_candidate: "人物匹配候选",
  danmaku_match_job: "弹幕任务",
  chapter_detection_job: "片头片尾任务",
  strm_probe_job: "STRM任务",
  admin_api_key: "管理 API 密钥",
  api_token: "API 令牌",
  web_session: "网页会话",
  transcoding_session: "转码会话",
  playback_session: "播放会话",
  scheduled_task_plan: "执行计划",
  plugin_store: "插件商店",
  library_root: "媒体库路径",
  library_deletion_job: "媒体库删除任务",
  emby_migration_job: "Emby 迁移任务",
  emby_login_session: "Emby 登录会话",
};

export function shortenLogTarget(value: string) {
  return value.length > 16 ? `${value.slice(0, 8)}…` : value;
}

export function formatAuditMetadata(
  metadata: Record<string, unknown>,
  libraryNames: ReadonlyMap<string, string>,
): AuditMetadataRow[] {
  return Object.entries(metadata).map(([key, value]) => ({
    key,
    label: AUDIT_METADATA_LABELS[key] ?? key,
    value: formatAuditMetadataValue(key, value, libraryNames),
  }));
}

function formatAuditMetadataValue(
  key: string,
  value: unknown,
  libraryNames: ReadonlyMap<string, string>,
): string {
  if (key === "libraryId" && typeof value === "string") return libraryNames.get(value) ?? value;
  if (key === "state" && typeof value === "string") return PLAYBACK_STATE_LABELS[value] ?? value;
  if (typeof value === "boolean") return value ? "是" : "否";
  if (Array.isArray(value)) return value.map(String).join("、");
  if (value !== null && typeof value === "object") return JSON.stringify(value);
  return String(value ?? "");
}

export function defaultLogDateRange() {
  const to = new Date();
  const from = new Date(to);
  from.setUTCDate(from.getUTCDate() - 6);
  return { from: utcDateInputValue(from), to: utcDateInputValue(to) };
}

function utcDateInputValue(value: Date) {
  return value.toISOString().slice(0, 10);
}

export function isEmptyDefaultLibraryPlan(plan: AdminScheduledTaskPlan) {
  const libraryCount = plan.libraries?.length ?? plan.libraryCount ?? 0;
  return plan.scopeType === "LIBRARY" && plan.isDefault === true && libraryCount === 0;
}

export function isFullLibraryScan(job: OperationsJob): job is Extract<OperationsJob, { kind: "scan" }> {
  return job.kind === "scan"
    && (job.jobType === "RECONCILE_LIBRARY" || job.jobType === "RECONCILIATION_SCAN");
}

export function formatProcessedMediaCount(count: number | null | undefined, kind?: AdminLibrary["kind"]) {
  if (count == null) return "媒体进度不可用";
  const formattedCount = count.toLocaleString("zh-CN");
  if (kind === "MOVIE") return `已处理 ${formattedCount} 部电影`;
  if (kind === "SERIES") return `已处理 ${formattedCount} 部剧`;
  return `已处理 ${formattedCount} 项媒体`;
}

export function metadataStatusFilter(status: string) {
  return status === "PENDING" ? "QUEUED" : status || undefined;
}

export function isMetadataOnlyJobStatus(status: string) {
  return status === "COMPLETED_WITH_ISSUES" || status === "DEFERRED";
}

export function jobTypeForMetadataJob(job: AdminMetadataReidentifyJob) {
  return job.mode === "REIDENTIFY" ? "METADATA_REIDENTIFY" : job.mode;
}

export function taskLabel(taskType: string) {
  return JOB_TYPE_LABELS[taskType] || "后台任务";
}

export function isRunnableTask(task: AdminScheduledTask) {
  return isExternallyScheduledTask(task)
    || (task.ownerType === "LIBRARY" && ["RECONCILIATION_SCAN", "METADATA_PARSE", "CHAPTER_DETECTION", "AUTO_LIBRARY_COVER"].includes(task.taskType));
}

export function isSchedulableTask(task: AdminScheduledTask) {
  return isRunnableTask(task);
}

export function isExternallyScheduledTask(task: AdminScheduledTask) {
  // These tasks keep their schedule in the owning plugin's configuration, so the page edits the
  // plugin value instead of writing an enable flag next to it.
  return ["STRM_MEDIA_INFO", "CHAPTER_DETECTION", "DANMAKU_MATCH", "RATINGS_SYNC"].includes(task.taskType);
}

export function formatJobType(jobType: string) {
  return JOB_TYPE_LABELS[jobType] || "后台任务";
}

export function formatJobStatus(status: string) {
  return JOB_STATUS_LABELS[status] || "处理中";
}

export function isErrorCode(error?: string | null): error is string {
  return Boolean(error && /^[A-Z][A-Z0-9_]{1,127}$/.test(error));
}

export function formatScanJobError(errorCode: string) {
  const knownLabel = Object.prototype.hasOwnProperty.call(ERROR_LABELS, errorCode)
    ? ERROR_LABELS[errorCode]
    : "扫描任务失败";
  return `${knownLabel}（${errorCode}）`;
}

export function formatJobError(
  error?: string | null,
  unrecognizedErrorLabel = "任务处理失败（未提供可识别的错误码）",
) {
  if (!error) return "";
  const knownLabel = Object.prototype.hasOwnProperty.call(ERROR_LABELS, error) ? ERROR_LABELS[error] : undefined;
  return knownLabel || (isErrorCode(error) ? `任务处理失败（${error}）` : unrecognizedErrorLabel);
}

export function metadataItemIssueText(error: string | null | undefined, candidateCount: number) {
  if (error === "LOW_CONFIDENCE") {
    return candidateCount > 0
      ? `找到 ${candidateCount} 个候选，分数未达到自动匹配标准，已留待人工复核`
      : "候选分数不足，当前没有可供复核的候选";
  }
  if (error === "NO_CANDIDATE") return "没有找到匹配候选";
  return formatJobError(error) || "未记录具体原因";
}

export function formatJobDuration(job: OperationsJob) {
  if (isActiveJob(job)) return "";
  const startedAt = adminTimestamp(job.startedAt);
  const finishedAt = adminTimestamp(job.finishedAt);
  if (!Number.isFinite(startedAt) || !Number.isFinite(finishedAt) || finishedAt < startedAt) return "";
  const seconds = Math.floor((finishedAt - startedAt) / 1000);
  if (seconds < 60) return `总耗时：${seconds} 秒`;
  const minutes = Math.floor(seconds / 60);
  const remainingSeconds = seconds % 60;
  if (minutes < 60) return `总耗时：${minutes} 分钟${remainingSeconds ? ` ${remainingSeconds} 秒` : ""}`;
  const hours = Math.floor(minutes / 60);
  const remainingMinutes = minutes % 60;
  return `总耗时：${hours} 小时${remainingMinutes ? ` ${remainingMinutes} 分钟` : ""}`;
}

export function formatAuditEvent(eventType: string) {
  return AUDIT_EVENT_LABELS[eventType] || eventType;
}

export function formatTargetType(targetType: string) {
  return TARGET_TYPE_LABELS[targetType] || targetType;
}

export function auditLevel(log: AdminAuditEvent) {
  if (/FAILED|ERROR|DENIED/.test(log.eventType)) return "ERROR";
  if (/CANCEL|DISABLED|REJECTED|REVOKED|DELETED|PURGED|UNINSTALLED|UNDONE/.test(log.eventType)) return "WARN";
  return "INFO";
}

export function isActiveStatus(status: string) {
  return status === "PENDING" || status === "QUEUED" || status === "RUNNING";
}

export function isPostprocessingJob(job: { kind?: string; scanPhase?: string }) {
  return job.kind === "scan" && job.scanPhase === "POSTPROCESSING";
}

export function isActiveJob(job: { status: string; kind?: string; scanPhase?: string }) {
  return isActiveStatus(job.status) || isPostprocessingJob(job);
}

export function compareOperationsJobs(left: OperationsJob, right: OperationsJob) {
  const createdAtDifference = adminTimestamp(right.createdAt) - adminTimestamp(left.createdAt);
  return createdAtDifference || right.id.localeCompare(left.id);
}

export function adminTimestamp(value?: string | number | null) {
  if (value == null || value === "") return Number.NEGATIVE_INFINITY;
  const timestamp = typeof value === "number" || /^\d+$/.test(value)
    ? Number(value) * 1000
    : Date.parse(value);
  return Number.isNaN(timestamp) ? Number.NEGATIVE_INFINITY : timestamp;
}
