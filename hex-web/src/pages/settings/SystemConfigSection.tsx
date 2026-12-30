import { useEffect, useState } from "react"
import { ArrowUpRight, Loader2, ShieldCheck } from "lucide-react"
import { useNavigate } from "react-router-dom"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Button } from "@/components/ui/button"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"
import { Textarea } from "@/components/ui/textarea"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { apiFetch, isEmbeddedInLux } from "@/lib/utils"
import {
  DEFAULT_PLAYBACK_PORT,
  type ConfigData,
  type ConfigValue,
  effectivePlaybackPort,
  getErrorMessage,
} from "@/lib/config"
import { generateWebhookAPIKey, type ProxyTestResult } from "./configUtils"

type SystemConfigSectionProps = {
  config: ConfigData
  updateConfig: (path: string[], value: ConfigValue) => void
  showMsg: (type: "success" | "error", text: string) => void
}

const PRIVATE_RANGES_TOKEN = "private_ranges"

function splitTrustedProxyTokens(raw: string): string[] {
  return raw
    .split(/[\s,;]+/)
    .map(item => item.trim())
    .filter(item => item.length > 0 && item.toLowerCase() !== PRIVATE_RANGES_TOKEN && item.toLowerCase() !== "private")
}

export function SystemConfigSection({ config, updateConfig, showMsg }: SystemConfigSectionProps) {
  const embedded = isEmbeddedInLux()
  const navigate = useNavigate()
  const [detectingHost, setDetectingHost] = useState(false)
  const [testingProxy, setTestingProxy] = useState(false)
  const [proxyTestResult, setProxyTestResult] = useState<ProxyTestResult | null>(null)
  const configuredPlaybackPort = config.system.playback_port > 0 ? config.system.playback_port : 0
  const currentEffectivePlaybackPort = effectivePlaybackPort(config)
  const [playbackPortText, setPlaybackPortText] = useState(
    configuredPlaybackPort > 0 ? String(configuredPlaybackPort) : "",
  )

  useEffect(() => {
    setPlaybackPortText(configuredPlaybackPort > 0 ? String(configuredPlaybackPort) : "")
  }, [configuredPlaybackPort])

  const commitPlaybackPort = () => {
    const trimmed = playbackPortText.trim()
    if (!trimmed) {
      if (configuredPlaybackPort !== 0) {
        updateConfig(["system", "playback_port"], 0)
      }
      return
    }
    if (!/^\d+$/.test(trimmed)) {
      showMsg("error", "主 302 播放端口必须是 1–65535 的整数")
      setPlaybackPortText(configuredPlaybackPort > 0 ? String(configuredPlaybackPort) : "")
      return
    }
    const parsed = Number(trimmed)
    if (!Number.isInteger(parsed) || parsed < 1 || parsed > 65535) {
      showMsg("error", "主 302 播放端口范围必须为 1–65535")
      setPlaybackPortText(configuredPlaybackPort > 0 ? String(configuredPlaybackPort) : "")
      return
    }
    if (parsed !== configuredPlaybackPort) {
      updateConfig(["system", "playback_port"], parsed)
    }
    setPlaybackPortText(String(parsed))
  }

  const playbackPortDirty = (() => {
    const trimmed = playbackPortText.trim()
    if (!trimmed) return configuredPlaybackPort !== 0
    if (!/^\d+$/.test(trimmed)) return true
    return Number(trimmed) !== configuredPlaybackPort
  })()

  const legacyPinnedStrmTasksCount =
    currentEffectivePlaybackPort !== DEFAULT_PLAYBACK_PORT
      ? (config.strm?.tasks ?? []).filter(t => t.redirect_port === DEFAULT_PLAYBACK_PORT).length
      : 0

  const migrateLegacyStrmTasksToFollowMainPort = () => {
    const nextTasks = (config.strm?.tasks ?? []).map(task =>
      task.redirect_port === DEFAULT_PLAYBACK_PORT ? { ...task, redirect_port: 0 } : task,
    )
    updateConfig(["strm", "tasks"], nextTasks)
    showMsg(
      "success",
      `已将 ${legacyPinnedStrmTasksCount} 个旧端口 STRM 任务切换为跟随主端口（:${currentEffectivePlaybackPort}），请重新生成对应 STRM`,
    )
  }

  const trustedProxies = Array.isArray(config.system.trusted_proxies) ? config.system.trusted_proxies : []
  const trustPrivateRanges = trustedProxies.some(item => {
    const lower = item.trim().toLowerCase()
    return lower === PRIVATE_RANGES_TOKEN || lower === "private"
  })
  const customTrustedProxies = trustedProxies.filter(item => {
    const lower = item.trim().toLowerCase()
    return lower !== PRIVATE_RANGES_TOKEN && lower !== "private"
  })
  const customTrustedProxiesKey = customTrustedProxies.join("\n")
  const [customTrustedProxiesText, setCustomTrustedProxiesText] = useState(customTrustedProxiesKey)

  useEffect(() => {
    setCustomTrustedProxiesText(prev =>
      splitTrustedProxyTokens(prev).join("\n") === customTrustedProxiesKey ? prev : customTrustedProxiesKey,
    )
  }, [customTrustedProxiesKey])

  const commitTrustedProxies = (nextTrustPrivate: boolean, nextCustom: string[]) => {
    const merged: string[] = []
    const seen = new Set<string>()
    for (const item of nextCustom) {
      const trimmed = item.trim()
      if (!trimmed) continue
      const key = trimmed.toLowerCase()
      if (key === PRIVATE_RANGES_TOKEN || key === "private" || seen.has(key)) continue
      seen.add(key)
      merged.push(trimmed)
    }
    if (nextTrustPrivate) {
      merged.push(PRIVATE_RANGES_TOKEN)
    }
    updateConfig(["system", "trusted_proxies"], merged)
  }

  const trustedProxySummary = trustedProxies.length > 0
    ? `可信代理 ${trustedProxies.length} 项`
    : "可信代理未启用"

  const detectHost = async () => {
    setDetectingHost(true)
    try {
      const res = await apiFetch("/api/system/host")
      const data = await res.json()
      if (!res.ok) {
        showMsg("error", data.error ?? "未能探测到本机 IP，请手动填写")
        return
      }
      if (data.request_host) {
        updateConfig(["system", "host"], data.request_host)
        showMsg("success", `已获取本机地址: ${data.request_host}`)
      } else if (data.detected_host) {
        updateConfig(["system", "host"], data.detected_host)
        showMsg("success", `已自动探测到本机 IP: ${data.detected_host}`)
      } else if (data.host) {
        updateConfig(["system", "host"], data.host)
        showMsg("success", `已获取本机地址: ${data.host}`)
      } else {
        showMsg("error", "未能探测到本机 IP，请手动填写")
      }
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err, "探测失败，请手动填写"))
    } finally {
      setDetectingHost(false)
    }
  }

  const testProxyLatency = async () => {
    const proxy = config.system.proxy.trim()
    if (!proxy) {
      setProxyTestResult(null)
      showMsg("error", "请先填写代理地址")
      return
    }
    setTestingProxy(true)
    setProxyTestResult(null)
    try {
      const res = await apiFetch("/api/config/proxy/test", {
        method: "POST",
        body: JSON.stringify({ proxy }),
      })
      const data = await res.json()
      setProxyTestResult(data)
      if (!res.ok) throw new Error(data.error || "代理检测失败")
      showMsg("success", `代理延迟 ${data.latency} ms`)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err, "代理检测失败"))
    } finally {
      setTestingProxy(false)
    }
  }

  return (
    <Card>
      <CardHeader>
        <CardTitle>{embedded ? "刮削与扩展网络" : "网络与刮削接入"}</CardTitle>
        <CardDescription>
          {embedded
            ? "内嵌模式下系统代理、站点公网地址与可信代理均由 Lux「服务器设置」和「用户与权限 → 访问安全」统一接管并实时同步。"
            : "配置本机 302 跳转地址、外网访问域名、代理与 TMDB API Key"}
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {embedded && (
          <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
            <div className="flex items-start justify-between gap-3 rounded-xl border border-border/75 bg-secondary/30 p-3.5">
              <div className="min-w-0 space-y-1">
                <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                  <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-primary" />
                  <span>全局出站代理（继承自 Lux）</span>
                </div>
                <div className="truncate font-mono text-xs text-muted-foreground">
                  {config.system.proxy?.trim() || "未配置（直连）"}
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="xs"
                className="h-7 shrink-0 rounded-full px-2.5 text-[11.5px]"
                onClick={() => navigate("/admin/settings")}
              >
                前往配置
                <ArrowUpRight className="h-3 w-3" />
              </Button>
            </div>
            <div className="flex items-start justify-between gap-3 rounded-xl border border-border/75 bg-secondary/30 p-3.5">
              <div className="min-w-0 space-y-1">
                <div className="flex items-center gap-1.5 text-xs font-medium text-foreground">
                  <ShieldCheck className="h-3.5 w-3.5 shrink-0 text-primary" />
                  <span>站点公网访问地址（继承自 Lux）</span>
                </div>
                <div className="truncate font-mono text-xs text-muted-foreground">
                  {config.system.public_host?.trim() || "未配置（使用当前访问地址）"}
                </div>
              </div>
              <Button
                type="button"
                variant="outline"
                size="xs"
                className="h-7 shrink-0 rounded-full px-2.5 text-[11.5px]"
                onClick={() => navigate("/admin/settings")}
              >
                前往配置
                <ArrowUpRight className="h-3 w-3" />
              </Button>
            </div>
          </div>
        )}
        <div className="grid grid-cols-1 sm:grid-cols-2 gap-4">
          {!embedded && (
            <>
              <div className="space-y-1.5">
                <Label htmlFor="system_host">本机 IP 地址</Label>
                <div className="flex items-center gap-2">
                  <Input
                    id="system_host"
                    value={config.system.host}
                    onChange={e => updateConfig(["system", "host"], e.target.value)}
                    placeholder="用于生成 302 跳转地址，如 192.168.1.50"
                    className="min-w-0 flex-1"
                  />
                  <Button type="button" variant="outline" size="sm" className="h-9 shrink-0" onClick={detectHost} disabled={detectingHost}>
                    {detectingHost ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : null}
                    自动探测
                  </Button>
                </div>
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="system_public_host">外网访问地址</Label>
                <Input
                  id="system_public_host"
                  value={config.system.public_host}
                  onChange={e => updateConfig(["system", "public_host"], e.target.value)}
                  placeholder="可选，如 https://example.com:2084"
                />
              </div>
              <div className="space-y-1.5">
                <Label htmlFor="system_playback_port">主 302 播放 / STRM 端口</Label>
                <div className="flex items-center gap-2">
                  <Input
                    id="system_playback_port"
                    type="number"
                    min={1}
                    max={65535}
                    value={playbackPortText}
                    onChange={e => setPlaybackPortText(e.target.value)}
                    onBlur={commitPlaybackPort}
                    onKeyDown={e => {
                      if (e.key === "Enter") {
                        e.preventDefault()
                        commitPlaybackPort()
                      }
                    }}
                    placeholder={`留空默认 ${DEFAULT_PLAYBACK_PORT}`}
                    className="min-w-0 flex-1 font-mono"
                  />
                  {playbackPortDirty && (
                    <Button type="button" variant="outline" size="sm" className="h-9 shrink-0" onClick={commitPlaybackPort}>
                      应用
                    </Button>
                  )}
                </div>
                <p className="text-xs text-muted-foreground">
                  当前生效端口 <span className="font-mono text-foreground">{currentEffectivePlaybackPort}</span>；留空默认 {DEFAULT_PLAYBACK_PORT}，修改后自动热加载生效（Docker 部署需同步映射对应端口）。
                </p>
                {legacyPinnedStrmTasksCount > 0 && (
                  <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border/70 bg-secondary/35 px-3 py-2 text-xs">
                    <span className="text-muted-foreground">
                      检测到 {legacyPinnedStrmTasksCount} 个 STRM 任务仍固定在旧默认端口 :{DEFAULT_PLAYBACK_PORT}
                    </span>
                    <Button
                      type="button"
                      variant="outline"
                      size="xs"
                      onClick={migrateLegacyStrmTasksToFollowMainPort}
                    >
                      改为跟随主端口
                    </Button>
                  </div>
                )}
              </div>
            </>
          )}
          <div className={embedded ? "space-y-1.5 sm:col-span-2" : "space-y-1.5"}>
            <Label htmlFor="tmdb_api_key_inline">{embedded ? "TMDB API Key（可选覆盖）" : "TMDB API Key"}</Label>
            <Input
              id="tmdb_api_key_inline"
              value={config.organizer?.tmdb_api_key ?? ""}
              onChange={e => updateConfig(["organizer", "tmdb_api_key"], e.target.value)}
              placeholder={embedded ? "留空自动复用 Lux TMDB 插件的 API Key 与语言/地区设置" : "用于识别整理与订阅海报抓取"}
            />
            {embedded && (
              <p className="text-xs text-muted-foreground">
                默认自动复用 Lux 内置 TMDB 刮削插件密钥及元数据语言/地区，并与 Lux 共享持久化元数据缓存；仅需为整理/订阅指定独立密钥时再填写。
              </p>
            )}
          </div>
          {!embedded && (
            <div className="space-y-1.5">
              <Label htmlFor="system_proxy">出站 HTTP 代理</Label>
              <div className="flex items-center gap-2">
                <Input
                  id="system_proxy"
                  value={config.system.proxy}
                  onChange={e => {
                    updateConfig(["system", "proxy"], e.target.value)
                    setProxyTestResult(null)
                  }}
                  placeholder="留空直连，如 http://127.0.0.1:7890"
                  className="min-w-0 flex-1"
                />
                <Button type="button" variant="outline" size="sm" onClick={testProxyLatency} disabled={testingProxy} className="h-9 shrink-0">
                  {testingProxy ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : null}
                  测速
                </Button>
              </div>
              <p className="text-xs text-muted-foreground">
                默认仅用于 TMDB 刮削；其他插件、通知、CookieCloud 与片头片尾默认直连，可在各自配置中按需开启「使用系统代理」。
              </p>
              {proxyTestResult && (
                <div className={`break-all rounded-xl border px-3 py-2 text-xs ${proxyTestResult.error ? "border-destructive/30 bg-destructive/10 text-destructive" : "border-success/30 bg-success/10 text-success"}`}>
                  {proxyTestResult.error ? `检测失败：${proxyTestResult.error}` : `代理可用，延迟 ${proxyTestResult.latency} ms`}
                  {proxyTestResult.status_code ? ` (HTTP ${proxyTestResult.status_code})` : ""}
                </div>
              )}
            </div>
          )}
        </div>

        <AdvancedSection
          title="高级参数"
          summary={embedded
            ? "外部回调与分享转存密钥已统一并入 Lux「API 令牌」· TMDB 语言与地区跟随 Lux 媒体策略"
            : `${trustedProxySummary} · 外部接口密钥${config.system.webhook_api_key ? "已配置" : "未配置"} · TMDB ${config.organizer?.language || "zh-CN"} / ${config.organizer?.region || "CN"}`}
        >
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            {!embedded && (
              <div className="space-y-3 sm:col-span-2 rounded-xl border border-border/60 bg-muted/20 p-3.5">
                <div className="flex items-start justify-between gap-3">
                  <div className="space-y-1">
                    <Label htmlFor="system_trust_private_proxies">信任私网前置代理（private_ranges）</Label>
                    <p className="text-xs text-muted-foreground">
                      仅当直连来源命中可信代理时，系统才从右向左剥离 X-Forwarded-For 并将单一真实客户端 IP 注入下游（Lux / Emby / Jellyfin）；未命中时忽略请求自带的 XFF，直接使用 remote_ip。
                    </p>
                  </div>
                  <Switch
                    id="system_trust_private_proxies"
                    checked={trustPrivateRanges}
                    onCheckedChange={checked => commitTrustedProxies(checked, splitTrustedProxyTokens(customTrustedProxiesText))}
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="system_trusted_proxies">指定前置可信代理 IP / CIDR</Label>
                  <Textarea
                    id="system_trusted_proxies"
                    rows={2}
                    value={customTrustedProxiesText}
                    onChange={e => {
                      const text = e.target.value
                      setCustomTrustedProxiesText(text)
                      commitTrustedProxies(trustPrivateRanges, splitTrustedProxyTokens(text))
                    }}
                    placeholder="例如：192.168.10.6/32（每行或逗号分隔，仅信任指定 Lucky / Nginx / Caddy 节点时填写）"
                  />
                </div>
              </div>
            )}
            {embedded ? (
              <div className="space-y-1 sm:col-span-2 rounded-xl border border-border/60 bg-muted/20 p-3.5 text-xs text-muted-foreground">
                外部回调与分享转存密钥已统一合并到 Lux「服务器设置 → API 令牌」，请前往创建并勾选「分享转存」或「外部回调」权限。
              </div>
            ) : (
              <div className="space-y-1.5 sm:col-span-2">
                <Label htmlFor="system_webhook_key">外部接口 API Key</Label>
                <div className="flex items-center gap-2">
                  <Input
                    id="system_webhook_key"
                    value={config.system.webhook_api_key}
                    onChange={e => updateConfig(["system", "webhook_api_key"], e.target.value)}
                    placeholder="Emby Webhook 与分享转存公开接口共用"
                    className="min-w-0 flex-1"
                  />
                  <Button type="button" variant="outline" size="sm" className="h-9 shrink-0" onClick={() => updateConfig(["system", "webhook_api_key"], generateWebhookAPIKey())}>生成</Button>
                </div>
              </div>
            )}
            {!embedded && (
              <>
                <div className="space-y-1.5">
                  <Label htmlFor="tmdb_language_inline">TMDB 语言</Label>
                  <Input
                    id="tmdb_language_inline"
                    value={config.organizer?.language ?? "zh-CN"}
                    onChange={e => updateConfig(["organizer", "language"], e.target.value)}
                    placeholder="zh-CN"
                  />
                </div>
                <div className="space-y-1.5">
                  <Label htmlFor="tmdb_region_inline">TMDB 地区</Label>
                  <Input
                    id="tmdb_region_inline"
                    value={config.organizer?.region ?? "CN"}
                    onChange={e => updateConfig(["organizer", "region"], e.target.value)}
                    placeholder="CN"
                  />
                </div>
              </>
            )}
          </div>
        </AdvancedSection>
      </CardContent>
    </Card>
  )
}
