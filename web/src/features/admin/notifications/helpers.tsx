import { useQueryClient } from "@tanstack/react-query";
import { Link2, Mail, MessageSquare, Send, Smartphone } from "lucide-react";
import { queryKeys } from "../../../lib/api/query-keys";
import type { AdminPlugin, AdminPluginConfigField, AdminWebhookDestination } from "../../../lib/api/types";

export const WECOM_APP_PROVIDER_ID = "org.lux.notifier.wecom-app";

export const EVENT_GROUPS = [
  {
    id: "media",
    title: "媒体与播放事件",
    options: [
      ["MEDIA_ADDED", "媒体新增"],
      ["MEDIA_REMOVED", "媒体移除"],
      ["SCAN_COMPLETED", "扫描完成"],
      ["SCAN_FAILED", "扫描失败"],
      ["METADATA_UPDATED", "元数据更新"],
      ["JOB_FAILED", "后台任务失败"],
      ["PLAYBACK_STARTED", "开始播放"],
      ["PLAYBACK_PAUSED", "暂停播放"],
      ["PLAYBACK_PROGRESS", "播放进度"],
      ["PLAYBACK_STOPPED", "停止播放"],
    ] as const,
  },
  {
    id: "cloud",
    title: "云盘、订阅与风控事件",
    options: [
      ["CLOUD_STRM", "STRM 生成"],
      ["CLOUD_ORGANIZER", "网盘整理"],
      ["CLOUD_UPLOAD", "文件上传"],
      ["CLOUD_SUBSCRIPTION", "订阅与追更"],
      ["CLOUD_ACCOUNT", "网盘账号与风控"],
      ["CLOUD_SYSTEM", "系统异常"],
    ] as const,
  },
] as const;

export const EVENT_OPTIONS = [
  ...EVENT_GROUPS[0].options,
  ...EVENT_GROUPS[1].options,
] as const;

export const DELIVERY_PAGE_SIZE = 20;
export const DELIVERY_STATUS_FILTERS = [["", "全部"], ["FAILED", "失败"], ["PENDING", "等待"], ["DELIVERED", "已送达"]] as const;
export const MAX_VISIBLE_EVENT_CHIPS = 3;

export type DestinationStatusFilter = "all" | "enabled" | "disabled";

export type NotificationForm = {
  name: string;
  url: string;
  enabled: boolean;
  allowPrivateNetwork: boolean;
  eventTypes: string[];
  providerPluginId: string;
  providerConfig: Record<string, unknown>;
  secret: string;
};

export const EMPTY_FORM: NotificationForm = {
  name: "",
  url: "",
  enabled: true,
  allowPrivateNetwork: false,
  eventTypes: [],
  providerPluginId: "",
  providerConfig: {},
  secret: "",
};

export function renderProviderIcon(pluginId: string, name?: string) {
  const key = `${pluginId} ${name ?? ""}`.toLowerCase();
  if (key.includes("bark") || key.includes("apns") || key.includes("ios") || key.includes("gotify") || key.includes("push")) {
    return <Smartphone size={17} />;
  }
  if (key.includes("telegram")) return <Send size={17} />;
  if (key.includes("mail") || key.includes("smtp")) return <Mail size={17} />;
  if (key.includes("discord") || key.includes("slack") || key.includes("wecom") || key.includes("dingtalk") || key.includes("feishu")) {
    return <MessageSquare size={17} />;
  }
  return <Link2 size={17} />;
}

export function destinationDisplayUrl(destination: AdminWebhookDestination): string {
  if (destination.url) return destination.url;
  return typeof destination.providerConfig.url === "string" ? destination.providerConfig.url : "";
}

export function providerOwnsTarget(plugin: AdminPlugin) {
  return plugin.configFields.some((field) => field.key === "url");
}

export function providerNeedsTargetUrl(pluginId: string, plugin?: AdminPlugin | null) {
  if (pluginId === "builtin.webhook") return true;
  if (!plugin) return pluginId === "org.lux.webhook";
  if (providerOwnsTarget(plugin)) return false;
  return plugin.permissions?.network?.includes("notification-target") === true || plugin.id === "org.lux.webhook";
}

export function providerSecretField(plugin: AdminPlugin) {
  return plugin.secretField ?? null;
}

export function defaultProviderConfig(plugin: AdminPlugin) {
  const config: Record<string, unknown> = {};
  for (const field of plugin.configFields) {
    if (field.defaultValue !== undefined) {
      config[field.key] = field.defaultValue;
    } else if (field.type === "select" && !field.multiple && field.required && field.options?.length) {
      config[field.key] = field.options[0].value;
    }
  }
  return config;
}

export function initialProviderConfig(destination: AdminWebhookDestination, providers: AdminPlugin[]) {
  const provider = providers.find((item) => item.id === destination.providerPluginId);
  const config = { ...destination.providerConfig };
  if (provider && providerOwnsTarget(provider) && config.url === undefined && destination.url) config.url = destination.url;
  return config;
}

export function cleanProviderConfig(plugin: AdminPlugin | null | undefined, values: Record<string, unknown>) {
  if (!plugin) return values;
  const fieldsByKey = new Map(plugin.configFields.map((field) => [field.key, field]));
  const cleaned: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(values)) {
    const field = fieldsByKey.get(key);
    if (!field) continue;
    if (field.type === "number") {
      if (value === "" || value === null || value === undefined) continue;
      if (typeof value === "number" && Number.isFinite(value)) cleaned[key] = value;
      continue;
    }
    if (field.type === "select") {
      if (field.multiple) {
        if (Array.isArray(value)) cleaned[key] = value.map(String);
      } else if (typeof value === "string" && value !== "") {
        cleaned[key] = value;
      }
      continue;
    }
    if (field.type === "text" || field.type === "textarea" || field.type === "password") {
      if (typeof value !== "string") continue;
      const normalized = field.type === "password" ? value : value.trim();
      if (normalized === "" && !field.required) continue;
      cleaned[key] = normalized;
      continue;
    }
    if (value !== undefined) cleaned[key] = value;
  }
  return cleaned;
}

export function fieldValue(field: AdminPluginConfigField, values: Record<string, unknown>) {
  if (Object.prototype.hasOwnProperty.call(values, field.key)) return values[field.key] ?? "";
  if (field.defaultValue !== undefined) return field.defaultValue;
  return field.multiple ? [] : field.type === "toggle" ? false : "";
}

export function toggleEvent(values: string[], value: string) {
  return values.includes(value) ? values.filter((item) => item !== value) : [...values, value];
}

export function eventLabel(value: string) {
  return EVENT_OPTIONS.find(([eventType]) => eventType === value)?.[1] ?? value;
}

export function formatDeliveryTime(seconds: number) {
  return new Date(seconds * 1000).toLocaleString("zh-CN", { month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false });
}

export function deliveryStatusLabel(value: string) {
  return value === "DELIVERED" ? "已送达" : value === "FAILED" ? "发送失败" : value === "PENDING" ? "等待重试" : value;
}

export async function invalidateNotificationQueries(queryClient: ReturnType<typeof useQueryClient>) {
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: queryKeys.adminNotificationProviders }),
    queryClient.invalidateQueries({ queryKey: queryKeys.adminWebhookDestinations }),
    queryClient.invalidateQueries({ queryKey: queryKeys.adminWebhookDeliveries }),
  ]);
}
