import type { AdminPlugin, AdminPluginConfigField } from "../../../lib/api/types";

export const LOGIN_BACKGROUND_IMAGE_TYPES = new Set(["image/jpeg", "image/png", "image/webp"]);
export const MAX_PLUGIN_IMAGE_UPLOAD_BYTES = 5 * 1024 * 1024;
export const MAX_PLUGIN_STORE_SOURCES = 10;

export type PluginConfigPair = {
  select: AdminPluginConfigField;
  detail: AdminPluginConfigField;
  customOption: { value: string; label: string };
  gate: AdminPluginConfigField | null;
};

export type PluginConfigValues = Record<string, unknown>;

export function validPluginStoreSource(value: string): string | null {
  const source = value.trim();
  try {
    const url = new URL(source);
    if (url.protocol !== "https:" || url.username || url.password || url.hash) return null;
    return source;
  } catch {
    return null;
  }
}

export function configFieldPairs(fields: AdminPluginConfigField[]) {
  const pairs = new Map<string, PluginConfigPair>();
  const claimed = new Set<string>();
  for (let index = 0; index < fields.length; index += 1) {
    const select = fields[index];
    if (!select) continue;
    const customOption = customSelectOption(select);
    if (!customOption) continue;
    const detail = fields[index + 1];
    if (!detail || claimed.has(detail.key) || !isEndpointDetailField(detail)) continue;
    const previous = fields[index - 1];
    const gate = previous?.type === "toggle" && !claimed.has(previous.key) ? previous : null;
    pairs.set(select.key, { select, detail, customOption, gate });
    claimed.add(detail.key);
    index += 1;
  }
  return pairs;
}

function customSelectOption(field: AdminPluginConfigField) {
  if (field.type !== "select" || field.multiple) return null;
  return field.options?.find((option) => {
    const label = String(option.label);
    return option.value === "custom" || label.trim() === "自定义" || label.trim().startsWith("自定义");
  }) ?? null;
}

function isEndpointDetailField(field: AdminPluginConfigField) {
  if (field.type !== "text") return false;
  const defaultValue = typeof field.defaultValue === "string" ? field.defaultValue : "";
  const text = `${field.label} ${field.description ?? ""}`;
  return /^https?:\/\//i.test(defaultValue) || /(?:地址|URL|url|endpoint|base\s*url)/i.test(text);
}

export function initialConfigValues(plugin: AdminPlugin, pairs: Map<string, PluginConfigPair>): PluginConfigValues {
  const configured = plugin.configValues ?? {};
  const values: PluginConfigValues = {};
  for (const field of plugin.configFields) {
    if (field.type === "image") continue;
    if (isSensitiveConfigField(field)) {
      values[field.key] = "";
      continue;
    }
    const stored = configured[field.key];
    if (field.type === "toggle") {
      values[field.key] = typeof stored === "boolean" ? stored : field.defaultValue === true;
    } else if (field.type === "number") {
      values[field.key] = typeof stored === "number"
        ? stored
        : typeof field.defaultValue === "number"
          ? field.defaultValue
          : field.required
            ? (typeof field.minimum === "number" ? field.minimum : 0)
            : "";
    } else if (field.type === "select") {
      if (field.multiple) {
        values[field.key] = Array.isArray(stored)
          ? stored.filter((item): item is string => typeof item === "string")
          : Array.isArray(field.defaultValue)
            ? field.defaultValue.filter((item): item is string => typeof item === "string")
            : [];
      } else {
        values[field.key] = typeof stored === "string"
          ? stored
          : typeof field.defaultValue === "string" ? field.defaultValue : "";
      }
    } else {
      values[field.key] = typeof stored === "string"
        ? stored
        : typeof field.defaultValue === "string" ? field.defaultValue : "";
    }
  }
  for (const pair of pairs.values()) {
    const rawSelect = values[pair.select.key];
    const rawDetail = values[pair.detail.key];
    let selected = typeof rawSelect === "string" ? rawSelect : "";
    const detailValue = typeof rawDetail === "string" ? rawDetail : "";
    if (!selected) {
      const matching = pair.select.options?.find((option) => option.value === detailValue || option.label === detailValue);
      selected = matching?.value
        ?? (detailValue
          ? pair.customOption.value
          : pair.select.options?.find((option) => option.value !== pair.customOption.value)?.value ?? "");
      values[pair.select.key] = selected;
    }
    if (selected !== pair.customOption.value) {
      // Only expose a custom detail input after choosing the custom option.
      values[pair.detail.key] = "";
    }
  }
  return values;
}

export function buildPluginConfigPayload(fields: AdminPluginConfigField[], pairs: Map<string, PluginConfigPair>, values: PluginConfigValues, dirtyFields: Set<string>) {
  const detailFieldKeys = new Set(Array.from(pairs.values(), (pair) => pair.detail.key));
  const payload: Record<string, unknown> = {};
  for (const field of fields) {
    if (field.type === "image" || detailFieldKeys.has(field.key)) continue;
    const pair = pairs.get(field.key);
    if (pair) {
      const selected = configStringValue(values, field.key);
      payload[field.key] = selected;
      const selectedOption = field.options?.find((option) => option.value === selected);
      if (selected === pair.customOption.value) {
        if (!isSensitiveConfigField(pair.detail) || dirtyFields.has(pair.detail.key)) {
          const raw = String(values[pair.detail.key] ?? "");
          payload[pair.detail.key] = pair.detail.type === "password" ? raw : raw.trim();
        }
      } else {
        payload[pair.detail.key] = selectedOption?.label ?? "";
      }
      continue;
    }
    if (isSensitiveConfigField(field)) {
      if (!dirtyFields.has(field.key)) continue;
      const raw = String(values[field.key] ?? "");
      payload[field.key] = field.type === "password" ? raw : raw.trim();
      continue;
    }
    const value = values[field.key];
    if (field.type === "toggle") {
      payload[field.key] = value === true;
    } else if (field.type === "number") {
      if (typeof value === "number" && Number.isFinite(value)) payload[field.key] = value;
      else if (field.required) payload[field.key] = 0;
    } else if (field.type === "select") {
      if (field.multiple) {
        payload[field.key] = Array.isArray(value) ? value.filter((item): item is string => typeof item === "string") : [];
      } else {
        const selected = configStringValue(values, field.key);
        if (selected !== "") payload[field.key] = selected;
      }
    } else if (field.type === "text") {
      payload[field.key] = typeof value === "string" ? value.trim() : "";
    } else {
      payload[field.key] = typeof value === "string" ? value : "";
    }
  }
  return payload;
}

export function pluginConfigRequiredMissing(plugin: AdminPlugin, fields: AdminPluginConfigField[], pairs: Map<string, PluginConfigPair>, values: PluginConfigValues) {
  const detailFieldKeys = new Set(Array.from(pairs.values(), (pair) => pair.detail.key));
  return fields.some((field) => {
    if (field.type === "image" || detailFieldKeys.has(field.key)) return false;
    if (isSensitiveConfigField(field)) {
      return field.required && !plugin.configured && String(values[field.key] ?? "").trim() === "";
    }
    const pair = pairs.get(field.key);
    if (pair) {
      if (pair.gate && values[pair.gate.key] !== true) return false;
      const selected = configStringValue(values, field.key);
      if (field.required && selected === "") return true;
      if (pair.detail.required && selected === pair.customOption.value) {
        if (isSensitiveConfigField(pair.detail) && plugin.configured) return false;
        return String(values[pair.detail.key] ?? "").trim() === "";
      }
      return false;
    }
    if (field.type === "toggle") return false;
    const value = values[field.key];
    if (field.type === "select") {
      return field.multiple
        ? field.required && (!Array.isArray(value) || value.length === 0)
        : field.required && (typeof value !== "string" || value === "");
    }
    if (field.type === "number") return field.required && !(typeof value === "number" && Number.isFinite(value));
    return field.required && String(value ?? "").trim() === "";
  });
}

export function isSensitiveConfigField(field: AdminPluginConfigField) {
  return field.sensitive || field.type === "password";
}

const NON_URL_FIELD_PATTERN =
  /(?:代理|\bproxy\b|\bsocks\d?[a-z]?\b|邮箱|邮件地址|电子邮箱|发件人地址|收件人地址|\be-?mail\b|\bmailto\b|\bsmtp\b|\bimap\b|\bpop3\b|\bipv?[46]?\b|\bcidr\b|主机名|主机地址|监听地址|绑定地址|物理地址|mac\s*地址|\bmac\b|\b(?:host(?:name)?|bind|listen)\b(?!\s*(?:url|uri)))/i;

const URL_KEY_PATTERN = /(?:^|[_-])(?:url|uri|endpoint|origin)$|(?:Url|Uri|Endpoint|Origin)$/;

const URL_LABEL_PATTERN =
  /(?:\b(?:https?|url|uri|endpoint|webhook|base\s*url)\b|https?:\/\/|(?:api|接口|服务|站点|网站|网址|回调|推送|订阅|仓库|商店|网关|emby|jellyfin|plex|tmdb)\s*地址|链接地址)/i;

export function looksLikeUrlField(field: AdminPluginConfigField) {
  const defaultValue = typeof field.defaultValue === "string" ? field.defaultValue.trim() : "";
  const normalizedKey = field.key.replace(/([a-z0-9])([A-Z])/g, "$1 $2");
  if (NON_URL_FIELD_PATTERN.test(`${normalizedKey} ${field.label}`)) {
    return false;
  }
  if (/^https?:\/\//i.test(defaultValue)) {
    return true;
  }
  return URL_KEY_PATTERN.test(field.key) || URL_LABEL_PATTERN.test(`${field.label} ${field.description ?? ""}`);
}

export function configStringValue(values: PluginConfigValues, key: string) {
  const value = values[key];
  return typeof value === "string" ? value : "";
}

export function configFieldDomId(pluginId: string, field: AdminPluginConfigField, customDetail = false) {
  const key = configFieldDomKey(field.key);
  return `plugin-config-${pluginId}-${customDetail && !key.startsWith("custom-") ? "custom-" : ""}${key}`;
}

function configFieldDomKey(key: string) {
  return key.replace(/([a-z0-9])([A-Z])/g, "$1-$2").replace(/([A-Z]+)([A-Z][a-z])/g, "$1-$2").toLowerCase();
}

export function isUploadedPluginImage(value: unknown) {
  return typeof value === "string" && /^sha256:[a-f0-9]{64}$/.test(value);
}

export type HostApiPermissionMeta = {
  label: string;
  description: string;
  tier: "read" | "write";
};

export const HOST_API_PERMISSION_META: Record<string, HostApiPermissionMeta> = {
  "kv.self": {
    label: "插件自有键值存储",
    description: "仅读写本插件隔离命名空间内的 KV 状态（单键 ≤ 64 KiB，总计 ≤ 16 MiB）。",
    tier: "write",
  },
  "catalog.read": {
    label: "媒体目录只读查询",
    description: "分页读取媒体库与影片标题、年份、外部 ID 等元数据，不包含本地路径与直链。",
    tier: "read",
  },
  "playback.read": {
    label: "观看状态只读查询",
    description: "读取已授权用户的已看标记、播放进度与收藏状态，不包含凭据信息。",
    tier: "read",
  },
  "playback.write": {
    label: "观看状态受控写回",
    description: "允许标记影片已看/未看或更新播放进度，写入经宿主审计与幂等校验。",
    tier: "write",
  },
  "sidecar.subtitle.write": {
    label: "字幕旁车受控写入",
    description: "向宿主提交字幕文本并由宿主校验格式后原子落盘与登记索引，插件不接触路径。",
    tier: "write",
  },
  "sidecar.danmaku.write": {
    label: "弹幕旁车受控写入",
    description: "向宿主提交弹幕 XML 并经安全校验后原子落盘与登记索引。",
    tier: "write",
  },
  "metadata.chapters.write": {
    label: "章节标记受控写入",
    description: "写入片头/片尾跳过标记（IntroStart / IntroEnd / CreditsStart），按插件独立隔离。",
    tier: "write",
  },
  "metadata.ratings.write": {
    label: "影片评分受控写入",
    description: "更新影片结构化评分与评分来源，数值经宿主范围校验。",
    tier: "write",
  },
  "task.progress": {
    label: "任务进度上报",
    description: "在自身定时任务运行期间向宿主汇报当前执行进度与摘要。",
    tier: "write",
  },
  "strm.write": {
    label: "受控 .strm 文件写入与增量扫描",
    description: "仅允许在指定媒体库内写入、更新或删除归属该插件自身的 .strm 指针文件并触发限定路径的增量扫描。",
    tier: "write",
  },
  "metadata.read": {
    label: "宿主元数据搜索只读调用",
    description: "通过宿主已配置的刮削器与缓存搜索影视元数据，不暴露第三方刮削器凭据或 API Key。",
    tier: "read",
  },
  "organizer.naming.read": {
    label: "宿主整理命名模板只读调用",
    description: "读取宿主（Hexgate）已配置的电影/剧集命名模板与刮削语言地区设置，保持命名规范一致。",
    tier: "read",
  },
  "p115.proxy": {
    label: "宿主 115 账号池受控代理",
    description: "通过宿主 115 账号池执行目录浏览、分享读取/接收/创建、直链解析与受限清理操作，不暴露 Cookie 或密码。",
    tier: "write",
  },
  "hexpool.probe.proxy": {
    label: "宿主 HexPool 媒体信息缓存受控代理",
    description: "复用宿主已配置的 HexPool 连接与节点身份查询或上报 SHA1 媒体信息缓存，不暴露节点 Token 或密钥。",
    tier: "write",
  },
};

export function hostApiPermissionInfo(permission: string): HostApiPermissionMeta {
  return HOST_API_PERMISSION_META[permission] ?? {
    label: permission,
    description: "向宿主请求该 Host API 权限。",
    tier: permission.endsWith(".read") ? "read" : "write",
  };
}

export function pluginCategoryLabel(category: string) {
  const normalized = category.trim().toUpperCase();
  if (normalized === "SCRAPER") return "刮削器";
  if (normalized === "MEDIA") return "媒体";
  if (normalized === "NETWORK") return "网络";
  if (normalized === "NOTIFICATION") return "通知";
  if (normalized === "MIGRATION") return "迁移";
  if (normalized === "AUTOMATION") return "自动化";
  if (normalized === "INTEGRATION") return "集成";
  if (normalized === "PLAYBACK") return "播放";
  if (normalized === "UTILITY") return "工具";
  return category || "未分类";
}

export function pluginEditionBadge(compatibleEditions?: string[] | null): {
  label: string;
  tone: "universal" | "standard" | "hexgate";
  title: string;
} {
  const normalized = (compatibleEditions ?? [])
    .map((entry) => entry.trim().toLowerCase())
    .filter(Boolean);
  const supportsStandard = normalized.length === 0 || normalized.includes("lux");
  const supportsHexgate = normalized.length === 0 || normalized.includes("lux-hexgate");
  if (supportsStandard && supportsHexgate) {
    return {
      label: "通用",
      tone: "universal",
      title: "适用于标准版 Lux 与融合版 Lux",
    };
  }
  if (supportsHexgate && !supportsStandard) {
    return {
      label: "仅融合版",
      tone: "hexgate",
      title: "仅适用于融合版 Lux",
    };
  }
  return {
    label: "仅普通版",
    tone: "standard",
    title: "仅适用于普通版 Lux（依赖 FFmpeg 等普通版运行环境）",
  };
}

export function availabilityLabel(source: AdminPlugin["configSource"]) {
  if (source === "CUSTOM") return "使用自定义 Key";
  if (source === "ENVIRONMENT") return "使用环境变量 Key";
  if (source === "READ_ACCESS_TOKEN") return "使用 Read Access Token";
  if (source === "PLUGIN_DEFAULT") return "使用插件默认凭据";
  if (source === "PLUGIN_CONFIG") return "使用插件配置";
  return "未配置凭据";
}
