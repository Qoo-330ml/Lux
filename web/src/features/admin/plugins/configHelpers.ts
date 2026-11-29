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
          : typeof field.minimum === "number" ? field.minimum : 0;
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
      payload[pair.detail.key] = selected === pair.customOption.value
        ? String(values[pair.detail.key] ?? "").trim()
        : selectedOption?.label ?? "";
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
      payload[field.key] = typeof value === "number" && Number.isFinite(value) ? value : 0;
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
      const selected = configStringValue(values, field.key);
      if (field.required && selected === "") return true;
      return pair.detail.required && selected === pair.customOption.value && String(values[pair.detail.key] ?? "").trim() === "";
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

export function looksLikeUrlField(field: AdminPluginConfigField) {
  const defaultValue = typeof field.defaultValue === "string" ? field.defaultValue : "";
  return /^https?:\/\//i.test(defaultValue)
    || /(?:地址|URL|url|endpoint|base\s*url)/i.test(`${field.label} ${field.description ?? ""}`);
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

export function pluginCategoryLabel(category: string) {
  const normalized = category.trim().toUpperCase();
  if (normalized === "SCRAPER") return "刮削器";
  if (normalized === "PLAYBACK") return "播放";
  if (normalized === "UTILITY") return "工具";
  return category || "未分类";
}

export function availabilityLabel(source: AdminPlugin["configSource"]) {
  if (source === "CUSTOM") return "使用自定义 Key";
  if (source === "ENVIRONMENT") return "使用环境变量 Key";
  if (source === "READ_ACCESS_TOKEN") return "使用 Read Access Token";
  if (source === "PLUGIN_DEFAULT") return "使用插件默认凭据";
  if (source === "PLUGIN_CONFIG") return "使用插件配置";
  return "未配置凭据";
}
