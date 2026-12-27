import { useCallback, useEffect, useMemo, useRef, useState, type ElementType } from "react"
import { History, Radar, Smartphone, Zap } from "lucide-react"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import { type ConfigData, type ConfigValue, defaultConfig, getErrorMessage, mergeDefaults, updateConfigByPath } from "@/lib/config"
import { useAutoSave } from "@/lib/autoSave"
import { usePolling } from "@/lib/usePolling"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import type { ClientCandidate, EmbyUserAccount, MainSection } from "./playback-monitor/types"
import { sortUsers } from "./playback-monitor/format"
import RealtimePanel from "./playback-monitor/RealtimePanel"
import ClientsPanel from "./playback-monitor/ClientsPanel"
import DirectCachePanel from "./playback-monitor/DirectCachePanel"
import ActivityPanel, { type ActivityPanelHandle } from "./playback-monitor/ActivityPanel"

export default function PlaybackMonitorPage({
  mode = "full",
  externalConfig,
  onExternalUpdateConfig,
  externalSavedTick = 0,
}: {
  mode?: "full" | "activity" | "rules"
  externalConfig?: ConfigData
  onExternalUpdateConfig?: (path: string[], value: ConfigValue) => void
  externalSavedTick?: number
} = {}) {
  const [config, setConfig] = useState<ConfigData>(defaultConfig)
  const [embyUsers, setEmbyUsers] = useState<EmbyUserAccount[]>([])
  const [monitorRunning, setMonitorRunning] = useState(false)
  const [clientCandidates, setClientCandidates] = useState<ClientCandidate[]>([])
  const [loaded, setLoaded] = useState(false)
  const [activeSection, setActiveSection] = useState<MainSection>(mode === "activity" ? "activity" : "realtime")
  const { toast } = useToast()
  const activityPanelRef = useRef<ActivityPanelHandle>(null)

  const hasExternalConfig = Boolean(externalConfig && onExternalUpdateConfig)
  const effectiveConfig = externalConfig ?? config

  const sortedUsers = useMemo(() => sortUsers(embyUsers), [embyUsers])
  const showMsg = useCallback((type: "success" | "error", text: string) => {
    toast({ text, variant: type })
  }, [toast])

  const updateConfig = useCallback((path: string[], value: ConfigValue) => {
    if (onExternalUpdateConfig) {
      onExternalUpdateConfig(path, value)
      return
    }
    setConfig(prev => updateConfigByPath(prev, path, value))
  }, [onExternalUpdateConfig])

  const loadConfig = useCallback(() => apiFetch("/api/config")
    .then(async r => {
      const data = await r.json().catch(() => ({}))
      if (!r.ok || !data?.data) throw new Error(data?.error || "加载播放风控配置失败")
      return data
    })
    .then(data => {
      setConfig(mergeDefaults(data.data))
      setLoaded(true)
    })
    .catch(err => {
      showMsg("error", getErrorMessage(err, "加载播放风控配置失败"))
    }), [showMsg])

  const loadEmbyUsers = useCallback(() => apiFetch("/api/users/emby").then(r => r.ok ? r.json() : null).then(data => {
    if (data) setEmbyUsers((data.data || []).filter((user: EmbyUserAccount) => (user.emby_user_id || "").trim()))
  }).catch(() => undefined), [])

  const loadMonitorData = useCallback((options?: { signal?: AbortSignal; includeCandidates?: boolean }) => {
    const signal = options?.signal
    const includeCandidates = options?.includeCandidates ?? true
    const reqs: Promise<unknown>[] = [
      apiFetch("/api/emby/monitor/status", { signal })
        .then(r => (r.ok ? r.json() : null))
        .then(data => { if (data && !signal?.aborted) setMonitorRunning(Boolean(data.running)) })
        .catch(() => undefined),
    ]
    if (includeCandidates) {
      reqs.push(
        apiFetch("/api/emby/client-candidates", { signal })
          .then(r => (r.ok ? r.json() : null))
          .then(data => { if (data && !signal?.aborted) setClientCandidates(data.data || []) })
          .catch(() => undefined),
      )
    }
    return Promise.all(reqs)
  }, [])

  const isActivityOnly = mode === "activity"

  useEffect(() => {
    loadEmbyUsers()
    if (isActivityOnly) {
      setLoaded(true)
      return
    }
    if (hasExternalConfig) {
      setLoaded(true)
    } else {
      loadConfig()
    }
    void loadMonitorData({ includeCandidates: true })
  }, [hasExternalConfig, isActivityOnly, loadConfig, loadMonitorData, loadEmbyUsers])

  useEffect(() => {
    if (hasExternalConfig && externalSavedTick > 0) {
      void loadMonitorData({ includeCandidates: true })
    }
  }, [externalSavedTick, hasExternalConfig, loadMonitorData])

  usePolling(
    signal => {
      if (mode === "rules") {
        return loadMonitorData({ signal, includeCandidates: true })
      }
      if (activeSection === "realtime") {
        return loadMonitorData({ signal, includeCandidates: false })
      }
      if (activeSection === "clients") {
        return loadMonitorData({ signal, includeCandidates: true })
      }
      if (activeSection === "activity") {
        return activityPanelRef.current?.refresh(signal)
      }
      return undefined
    },
    15_000,
    // 直链缓存面板走 SSE 推送，无需 15s 轮询；切换子页时重置计时并取消在途请求
    {
      enabled: mode === "rules" || activeSection !== "cache",
      immediate: false,
      restartKey: `${mode}:${activeSection}`,
    },
  )

  const persistConfig = async (nextConfig: ConfigData) => {
    const res = await apiFetch("/api/config", {
      method: "PUT",
      body: JSON.stringify({ data: nextConfig }),
    })
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    if (data.reload_error) showMsg("error", `配置已保存，但热加载失败: ${data.reload_error}`)
    await loadMonitorData()
  }

  const autoSaveStatus = useAutoSave(config, persistConfig, {
    enabled: loaded && !isActivityOnly && !hasExternalConfig,
    onError: err => showMsg("error", getErrorMessage(err)),
  })

  if (isActivityOnly) {
    return (
      <div className="space-y-5">
        <ActivityPanel ref={activityPanelRef} visible embyUsers={embyUsers} />
      </div>
    )
  }

  if (!loaded) {
    return (
      <div className="space-y-6">
        <div className="animate-pulse space-y-4">
          <div className="h-8 w-48 rounded bg-muted" />
          <div className="h-4 w-64 rounded bg-muted" />
          <div className="h-[420px] rounded-lg bg-muted" />
        </div>
      </div>
    )
  }

  const mainSections: { key: MainSection; label: string; icon: ElementType }[] =
    mode === "rules"
      ? [
          { key: "realtime", label: "IP 与并发管控", icon: Radar },
          { key: "clients", label: "客户端管控", icon: Smartphone },
        ]
      : [
          { key: "activity", label: "用户活跃", icon: History },
          { key: "cache", label: "直链缓存", icon: Zap },
          { key: "realtime", label: "IP 管控", icon: Radar },
          { key: "clients", label: "客户端管控", icon: Smartphone },
        ]

  if (mode === "rules") {
    return (
      <div className="space-y-4">
        {!hasExternalConfig && (
          <div className="flex items-center justify-end">
            <AutoSaveStatus status={autoSaveStatus} />
          </div>
        )}
        <RealtimePanel
          config={effectiveConfig}
          monitorRunning={monitorRunning}
          sortedUsers={sortedUsers}
          updateConfig={updateConfig}
        />
        <ClientsPanel
          config={effectiveConfig}
          clientCandidates={clientCandidates}
          setClientCandidates={setClientCandidates}
          updateConfig={updateConfig}
        />
      </div>
    )
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-col gap-4 border-b border-border pb-4 lg:flex-row lg:items-start lg:justify-between">
        <div className="min-w-0">
          <h1 className="text-xl font-semibold tracking-[-0.02em] text-foreground">播放监控</h1>
          <p className="mt-1 text-[13px] text-muted-foreground">多 IP 风控、客户端规则和播放审计集中在一个工作台。</p>
        </div>
        <div className="flex flex-wrap gap-2">
          <AutoSaveStatus status={autoSaveStatus} />
        </div>
      </div>

      <SegmentedControl
        value={activeSection}
        options={mainSections.map(section => ({ value: section.key, label: section.label }))}
        onChange={setActiveSection}
        className="w-fit max-w-full overflow-x-auto"
      />

      {activeSection === "realtime" && (
        <RealtimePanel
          config={config}
          monitorRunning={monitorRunning}
          sortedUsers={sortedUsers}
          updateConfig={updateConfig}
        />
      )}

      <ActivityPanel ref={activityPanelRef} visible={activeSection === "activity"} embyUsers={embyUsers} />

      {activeSection === "cache" && <DirectCachePanel />}

      {activeSection === "clients" && (
        <ClientsPanel
          config={config}
          clientCandidates={clientCandidates}
          setClientCandidates={setClientCandidates}
          updateConfig={updateConfig}
        />
      )}
    </div>
  )
}
