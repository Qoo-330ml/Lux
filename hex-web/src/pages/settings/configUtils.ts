import {
  type AdditionalEmbyServerConfig,
  type BarkNotification,
  type ServerChanNotification,
  type WeChatWorkAppNotification,
  type WebhookNotification,
} from "@/lib/config"

export type ConfigTab = "system" | "emby" | "tmdb" | "notification"

export type NotificationCard =
  | { kind: "bark"; index: number; data: BarkNotification }
  | { kind: "webhook"; index: number; data: WebhookNotification }
  | { kind: "serverchan"; index: number; data: ServerChanNotification }
  | { kind: "wechat_work_app"; index: number; data: WeChatWorkAppNotification }

export type NotificationKind = NotificationCard["kind"]

export type ProxyTestResult = {
  proxy: string
  target: string
  latency: number
  status_code?: number
  error?: string
}

export const notificationEventOptions = [
  { key: "playback", label: "播放通知" },
  { key: "strm", label: "生成通知" },
  { key: "organizer", label: "整理通知" },
  { key: "upload", label: "上传通知" },
  { key: "account", label: "账号通知" },
  { key: "emby", label: "媒体通知" },
  { key: "system", label: "系统通知" },
]

export const defaultAdditionalEmbyServer: AdditionalEmbyServerConfig = {
  name: "",
  enabled: true,
  url: "",
  api_key: "",
  port: 0,
}

export const configTabs: Array<{ value: ConfigTab; label: string }> = [
  { value: "system", label: "系统" },
  { value: "emby", label: "Emby" },
  { value: "tmdb", label: "TMDB" },
  { value: "notification", label: "通知" },
]

export function generateWebhookAPIKey() {
  const chars = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
  const bytes = new Uint8Array(20)
  crypto.getRandomValues(bytes)
  return `hexgate-${Array.from(bytes, byte => chars[byte % chars.length]).join("")}`
}

export function normalizePublicHost(host: string) {
  const trimmed = host.trim()
  if (!trimmed) return ""
  if (/^https?:\/\//i.test(trimmed)) return trimmed.replace(/\/+$/, "")
  return `http://${trimmed.replace(/\/+$/, "")}`
}
