import { useEffect, useState, useCallback, type ReactNode } from "react"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { useToast } from "@/lib/toast"
import { apiFetch, fetchEmbeddedLuxTokenForScope, isEmbeddedInLux } from "@/lib/utils"
import {
  type ConfigData,
  type ConfigValue,
  defaultConfig,
  getErrorMessage,
  mergeDefaults,
  updateConfigByPath,
} from "@/lib/config"
import { useAutoSave } from "@/lib/autoSave"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import { configTabs, normalizePublicHost, type ConfigTab } from "./settings/configUtils"
import { SystemConfigSection } from "./settings/SystemConfigSection"
import { EmbyConfigSection } from "./settings/EmbyConfigSection"
import { NotificationConfigSection } from "./settings/NotificationConfigSection"

export interface ConfigRenderContext {
  config: ConfigData
  updateConfig: (path: string[], value: ConfigValue) => void
  savedTick: number
}

export default function ConfigPage({
  section,
  renderAfter,
}: {
  section?: ConfigTab
  renderAfter?: (ctx: ConfigRenderContext) => ReactNode
} = {}) {
  return <ConfigContent forcedSection={section} renderAfter={renderAfter} />
}

function ConfigContent({
  forcedSection,
  renderAfter,
}: {
  forcedSection?: ConfigTab
  renderAfter?: (ctx: ConfigRenderContext) => ReactNode
}) {
  const [config, setConfig] = useState<ConfigData>(defaultConfig)
  const { toast } = useToast()
  const [loaded, setLoaded] = useState(false)
  const [savedTick, setSavedTick] = useState(0)
  const [activeTab, setActiveTab] = useState<ConfigTab>(forcedSection ?? "system")
  const [embeddedWebhookToken, setEmbeddedWebhookToken] = useState<string | null>(null)
  const currentTab = forcedSection ?? activeTab

  const showMsg = useCallback((type: "success" | "error", text: string) => {
    toast({ text, variant: type })
  }, [toast])

  useEffect(() => {
    let active = true
    apiFetch("/api/config")
      .then(async r => {
        const data = await r.json().catch(() => ({}))
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载系统配置失败")
        return data
      })
      .then(data => {
        if (!active) return
        setConfig(mergeDefaults(data.data))
        setLoaded(true)
      })
      .catch(err => {
        if (active) showMsg("error", getErrorMessage(err, "加载系统配置失败"))
      })
    return () => { active = false }
  }, [showMsg])

  useEffect(() => {
    if (!isEmbeddedInLux()) return
    let active = true
    void fetchEmbeddedLuxTokenForScope("webhook").then(token => {
      if (active) setEmbeddedWebhookToken(token)
    })
    return () => { active = false }
  }, [])

  const persistConfig = async (nextConfig: ConfigData) => {
    const res = await apiFetch("/api/config", {
      method: "PUT",
      body: JSON.stringify({ data: nextConfig }),
    })
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    if (data.reload_error) showMsg("error", `配置已保存，但热加载失败: ${data.reload_error}`)
    setSavedTick(tick => tick + 1)
  }

  const autoSaveStatus = useAutoSave(config, persistConfig, {
    enabled: loaded,
    onError: err => showMsg("error", getErrorMessage(err)),
  })

  const updateConfig = useCallback((path: string[], value: ConfigValue) => {
    setConfig(prev => updateConfigByPath(prev, path, value))
  }, [])

  const embedded = isEmbeddedInLux()
  const originFallback = embedded && typeof window !== "undefined" ? window.location.origin : "http://你的Lux地址:8097"
  const apiPrefix = embedded ? "/api/hex" : "/api"
  const publicHost = normalizePublicHost(config.system.public_host)
  const effectiveWebhookKey = embedded ? embeddedWebhookToken : config.system.webhook_api_key
  const encodedWebhookKey = effectiveWebhookKey
    ? encodeURIComponent(effectiveWebhookKey)
    : (embedded ? "<请先在服务器设置→API 令牌中创建“外部回调”令牌>" : "<外部接口 API Key>")
  const embyWebhookPath = `${publicHost || originFallback}${apiPrefix}/emby/event?key=${encodedWebhookKey}`
  const wechatWorkCallbackPath = (index: number) => `${publicHost || originFallback}${apiPrefix}/wechatwork/callback/${index}?key=${encodedWebhookKey}`

  if (!loaded) {
    return (
      <div className="space-y-6">
        <div className="animate-pulse space-y-4">
          <div className="h-8 w-48 bg-muted rounded" />
          <div className="h-4 w-64 bg-muted rounded" />
          <div className="h-[500px] bg-muted rounded-lg" />
        </div>
      </div>
    )
  }

  return (
    <div className="flex h-full min-h-0 flex-col gap-4">
      {!forcedSection ? (
        <>
          <div className="flex shrink-0 items-center justify-between gap-3">
            <h1 className="text-xl font-semibold tracking-[-0.02em] text-foreground">系统设置</h1>
            <AutoSaveStatus status={autoSaveStatus} />
          </div>
          <div className="min-w-0 shrink-0 overflow-x-auto pb-1">
            <SegmentedControl<ConfigTab>
              value={activeTab}
              onChange={setActiveTab}
              options={configTabs}
              className="min-w-max"
            />
          </div>
        </>
      ) : (
        <div className="flex items-center justify-end">
          <AutoSaveStatus status={autoSaveStatus} />
        </div>
      )}

      <div className="min-h-0 flex-1 space-y-4">
        {currentTab === "system" && (
          <SystemConfigSection config={config} updateConfig={updateConfig} showMsg={showMsg} />
        )}

        {currentTab === "emby" && (
          <EmbyConfigSection
            config={config}
            setConfig={setConfig}
            updateConfig={updateConfig}
            embyWebhookPath={embyWebhookPath}
            showMsg={showMsg}
          />
        )}

        {currentTab === "tmdb" && (
          <Card>
            <CardHeader>
              <CardTitle>TMDB 刮削配置</CardTitle>
              <CardDescription>用于识别整理与资源订阅时的影视剧元数据匹配与海报抓取</CardDescription>
            </CardHeader>
            <CardContent className="space-y-4">
              <div className="grid grid-cols-1 sm:grid-cols-[2fr_1fr_1fr] gap-4">
                <div className="space-y-2">
                  <Label htmlFor="tmdb_api_key">API Key</Label>
                  <Input
                    id="tmdb_api_key"
                    value={config.organizer?.tmdb_api_key ?? ""}
                    onChange={e => updateConfig(["organizer", "tmdb_api_key"], e.target.value)}
                    placeholder="TMDB API Key"
                  />
                  <p className="text-xs text-muted-foreground">从 TMDB 官网申请的 API Key，用于识别整理时识别媒体信息</p>
                </div>
                <div className="space-y-2">
                  <Label htmlFor="tmdb_language">语言</Label>
                  <Input
                    id="tmdb_language"
                    value={config.organizer?.language ?? "zh-CN"}
                    onChange={e => updateConfig(["organizer", "language"], e.target.value)}
                    placeholder="zh-CN"
                  />
                </div>
                <div className="space-y-2">
                  <Label htmlFor="tmdb_region">地区</Label>
                  <Input
                    id="tmdb_region"
                    value={config.organizer?.region ?? "CN"}
                    onChange={e => updateConfig(["organizer", "region"], e.target.value)}
                    placeholder="CN"
                  />
                </div>
              </div>
            </CardContent>
          </Card>
        )}

        {currentTab === "notification" && (
          <NotificationConfigSection
            config={config}
            setConfig={setConfig}
            updateConfig={updateConfig}
            wechatWorkCallbackPath={wechatWorkCallbackPath}
            showMsg={showMsg}
          />
        )}

        {renderAfter?.({ config, updateConfig, savedTick })}
      </div>
    </div>
  )
}
