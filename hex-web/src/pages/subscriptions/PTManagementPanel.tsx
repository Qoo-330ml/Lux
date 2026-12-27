import { useEffect, useState } from "react"
import { Cloud, Code2, HeartPulse, Puzzle, Rss, SlidersHorizontal } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import SlidePanel from "@/components/SlidePanel"
import { PTKeepaliveTab } from "./PTKeepaliveTab"
import {
  PTCookieCloudTab,
  PTExtensionSyncTab,
  PTSearchPolicyTab,
  PTSyncReportCard,
} from "./PTPolicyTabs"
import type { PTManagementState } from "./usePTManagement"
import type { PTCookieSyncConfigView, PTCookieSyncReport } from "./types"

export type PTPolicyDrawerTab = "policy" | "keepalive" | "cookiecloud" | "extension"

export { PTSiteCatalogModal } from "./PTSiteCatalogModal"

function ptSearchModeLabel(mode?: string): string {
  switch (mode) {
    case "rss_only":
      return "仅被动 RSS"
    case "always_active":
      return "持续主动补搜"
    default:
      return "首搜后转纯 RSS"
  }
}

function formatRelativeSyncTime(iso?: string): string {
  if (!iso) return ""
  const ts = Date.parse(iso)
  if (!Number.isFinite(ts)) return ""
  const diffMin = Math.max(0, Math.round((Date.now() - ts) / 60000))
  if (diffMin < 1) return "刚刚同步"
  if (diffMin < 60) return `${diffMin} 分钟前同步`
  const diffHour = Math.round(diffMin / 60)
  if (diffHour < 24) return `${diffHour} 小时前同步`
  return new Date(ts).toLocaleDateString()
}

export function PTPolicySummaryStrip({
  syncConfig,
  syncLoading,
  lastReport,
  onOpenDrawer,
  onOpenCustomAdapters,
}: {
  syncConfig: PTCookieSyncConfigView | null
  syncLoading: boolean
  lastReport: PTCookieSyncReport | null
  onOpenDrawer: () => void
  onOpenCustomAdapters?: () => void
}) {
  const ccEnabled = Boolean(syncConfig?.cookiecloud_enabled)
  const verifyRSS = syncConfig?.pt_verify_rss_metadata !== false
  const pollMin = syncConfig?.feed_poll_interval_minutes || 20
  const lastSyncRel = formatRelativeSyncTime(lastReport?.synced_at)

  return (
    <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-border bg-card px-4 py-2.5 text-xs shadow-xs">
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1.5 text-muted-foreground">
        <span className="inline-flex items-center gap-1.5">
          <span className="h-2 w-2 rounded-full bg-emerald-500" />
          <span>
            策略：<strong className="font-medium text-foreground">{syncLoading ? "加载中..." : ptSearchModeLabel(syncConfig?.pt_search_mode)}</strong>
            {!syncLoading && `（${pollMin} 分钟轮询）`}
          </span>
        </span>
        <span className="inline-flex items-center gap-1.5">
          <span className={`h-2 w-2 rounded-full ${ccEnabled ? "bg-emerald-500" : "bg-muted-foreground/40"}`} />
          <span>
            CookieCloud：<strong className="font-medium text-foreground">{ccEnabled ? "已启用" : "未启用"}</strong>
            {ccEnabled && lastSyncRel ? `（${lastSyncRel}）` : ""}
          </span>
        </span>
        <span className="inline-flex items-center gap-1.5">
          <span>
            详情核验：<strong className="font-medium text-foreground">{verifyRSS ? "自动校验 Free / H&R" : "已关闭"}</strong>
          </span>
        </span>
      </div>
      <div className="flex flex-wrap items-center gap-2">
        {onOpenCustomAdapters && (
          <Button type="button" variant="outline" size="sm" className="h-7 px-2.5 text-xs" onClick={onOpenCustomAdapters}>
            <Code2 className="mr-1.5 h-3.5 w-3.5" />
            自定义脚本适配
          </Button>
        )}
        <Button type="button" variant="outline" size="sm" className="h-7 px-2.5 text-xs" onClick={onOpenDrawer}>
          <SlidersHorizontal className="mr-1.5 h-3.5 w-3.5" />
          配置策略与同步
        </Button>
      </div>
    </div>
  )
}

export function PTPolicyDrawer({
  open,
  onClose,
  ptState,
  initialTab = "policy",
  onSynced,
  onOpenCustomAdapters,
}: {
  open: boolean
  onClose: () => void
  ptState: PTManagementState
  initialTab?: PTPolicyDrawerTab
  onSynced?: () => void
  onOpenCustomAdapters?: () => void
}) {
  const { toast } = useToast()
  const {
    syncConfig,
    syncLoading,
    lastReport,
    keepaliveStatus,
    keepaliveLoading,
    setLastReport,
    loadCatalog,
    loadSyncConfig,
    loadKeepaliveStatus,
  } = ptState

  const [syncTab, setSyncTab] = useState<PTPolicyDrawerTab>(initialTab)
  useEffect(() => {
    if (open) {
      setSyncTab(initialTab)
      void loadKeepaliveStatus()
    }
  }, [open, initialTab, loadKeepaliveStatus])
  const [ccEnabled, setCcEnabled] = useState(false)
  const [ccURL, setCcURL] = useState("")
  const [ccUUID, setCcUUID] = useState("")
  const [ccPassword, setCcPassword] = useState("")
  const [ccInterval, setCcInterval] = useState("60")
  const [ccAutoCreate, setCcAutoCreate] = useState(true)
  const [ccUseProxy, setCcUseProxy] = useState(false)
  const [ccUserAgent, setCcUserAgent] = useState("")
  const [extAutoCreate, setExtAutoCreate] = useState(true)
  const [ptSearchMode, setPtSearchMode] = useState<"initial_then_rss" | "rss_only" | "always_active">("initial_then_rss")
  const [ptFallback24h, setPtFallback24h] = useState(false)
  const [ptVerifyRSS, setPtVerifyRSS] = useState(true)
  const [feedPollInterval, setFeedPollInterval] = useState("20")

  const [savingSync, setSavingSync] = useState(false)
  const [runningSync, setRunningSync] = useState(false)
  const [rotatingToken, setRotatingToken] = useState(false)
  const [freshExtToken, setFreshExtToken] = useState("")
  const [copiedKey, setCopiedKey] = useState("")

  useEffect(() => {
    if (!syncConfig) return
    setCcEnabled(Boolean(syncConfig.cookiecloud_enabled))
    setCcURL(syncConfig.cookiecloud_url || "")
    setCcUUID(syncConfig.cookiecloud_uuid || "")
    setCcPassword("")
    setCcInterval(String(syncConfig.cookiecloud_interval_min || 60))
    setCcAutoCreate(Boolean(syncConfig.cookiecloud_auto_create))
    setCcUseProxy(Boolean(syncConfig.cookiecloud_use_proxy))
    setCcUserAgent(syncConfig.cookiecloud_user_agent || "")
    setExtAutoCreate(Boolean(syncConfig.extension_auto_create))
    const mode = syncConfig.pt_search_mode
    if (mode === "rss_only" || mode === "always_active" || mode === "initial_then_rss") {
      setPtSearchMode(mode)
    } else {
      setPtSearchMode("initial_then_rss")
    }
    setPtFallback24h(Boolean(syncConfig.pt_fallback_24h_enabled))
    setPtVerifyRSS(syncConfig.pt_verify_rss_metadata !== false)
    setFeedPollInterval(String(syncConfig.feed_poll_interval_minutes || 20))
  }, [syncConfig])

  const saveSyncSettings = async () => {
    setSavingSync(true)
    try {
      const res = await apiFetch("/api/pt/cookie-sync/config", {
        method: "PUT",
        body: JSON.stringify({
          cookiecloud_enabled: ccEnabled,
          cookiecloud_url: ccURL.trim(),
          cookiecloud_uuid: ccUUID.trim(),
          cookiecloud_password: ccPassword.trim(),
          cookiecloud_interval_min: Number(ccInterval) || 60,
          cookiecloud_auto_create: ccAutoCreate,
          cookiecloud_use_proxy: ccUseProxy,
          cookiecloud_user_agent: ccUserAgent.trim(),
          extension_auto_create: extAutoCreate,
          pt_search_mode: ptSearchMode,
          pt_fallback_24h_enabled: ptFallback24h,
          pt_verify_rss_metadata: ptVerifyRSS,
          feed_poll_interval_minutes: Math.max(1, Number(feedPollInterval) || 20),
        }),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || "保存 PT 策略配置失败")
      toast({ variant: "success", text: json.message || "PT 策略与同步配置已保存" })
      setCcPassword("")
      await loadSyncConfig()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "保存失败") })
    } finally {
      setSavingSync(false)
    }
  }

  const runCookieCloudNow = async (dryRun: boolean) => {
    setRunningSync(true)
    try {
      const res = await apiFetch("/api/pt/cookie-sync/run", {
        method: "POST",
        body: JSON.stringify({
          dry_run: dryRun,
          auto_create: ccAutoCreate,
          cookiecloud_url: ccURL.trim(),
          cookiecloud_uuid: ccUUID.trim(),
          cookiecloud_password: ccPassword.trim(),
          cookiecloud_use_proxy: ccUseProxy,
          cookiecloud_user_agent: ccUserAgent.trim(),
        }),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || "CookieCloud 同步失败")
      const rep = json.data as PTCookieSyncReport
      setLastReport(rep)
      toast({
        variant: "success",
        text: `${dryRun ? "试运行完成" : "CookieCloud 同步完成"}：${rep.summary}`,
      })
      if (!dryRun && (rep.updated > 0 || rep.created > 0)) {
        await Promise.all([loadCatalog(), loadKeepaliveStatus()])
        onSynced?.()
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "CookieCloud 同步失败") })
    } finally {
      setRunningSync(false)
    }
  }

  const rotateExtensionToken = async () => {
    setRotatingToken(true)
    try {
      const res = await apiFetch("/api/pt/cookie-sync/extension-token/rotate", { method: "POST" })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || "生成扩展同步令牌失败")
      setFreshExtToken(String(json.token || ""))
      toast({ variant: "success", text: "已生成新的浏览器扩展同步令牌，请立即复制保存" })
      await loadSyncConfig()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "生成令牌失败") })
    } finally {
      setRotatingToken(false)
    }
  }

  const revokeExtensionToken = async () => {
    if (!window.confirm("确定吊销浏览器扩展同步令牌吗？已连接的浏览器扩展将无法继续推送 Cookie。")) return
    setRotatingToken(true)
    try {
      const res = await apiFetch("/api/pt/cookie-sync/extension-token", { method: "DELETE" })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || "吊销令牌失败")
      setFreshExtToken("")
      toast({ variant: "success", text: json.message || "扩展同步令牌已吊销" })
      await loadSyncConfig()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "吊销令牌失败") })
    } finally {
      setRotatingToken(false)
    }
  }

  const copyText = async (key: string, text: string) => {
    try {
      await navigator.clipboard.writeText(text)
      setCopiedKey(key)
      setTimeout(() => setCopiedKey(prev => (prev === key ? "" : prev)), 1500)
      toast({ variant: "success", text: "已复制到剪贴板" })
    } catch {
      toast({ variant: "error", text: "复制失败，请手动复制" })
    }
  }

  const origin = typeof window !== "undefined" ? window.location.origin : "http://your-hexgate"
  const pushCurlExample = `curl -X POST "${origin}/api/pt/extension/cookies" \\
  -H "X-Sync-Token: ${freshExtToken || "<你的扩展同步令牌>"}" \\
  -H "Content-Type: application/json" \\
  -d '{"url":"https://hdsky.me","cookie":"c_secure_uid=...; c_secure_pass=...","auto_create":true}'`

  const attentionCount = keepaliveStatus?.summary?.need_attention ?? 0

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title="PT 策略、保活与同步"
      description="管理 PT 找种策略、防封号保活与签到状态、CookieCloud 与浏览器扩展同步"
      width="600px"
    >
      <div className="space-y-4 text-xs">
        <SegmentedControl
          value={syncTab}
          onChange={setSyncTab}
          options={[
            {
              value: "policy",
              label: (
                <span className="inline-flex items-center gap-1.5">
                  <Rss className="hidden sm:inline h-3.5 w-3.5" />
                  <span>RSS 策略</span>
                </span>
              ),
            },
            {
              value: "keepalive",
              label: (
                <span className="inline-flex items-center gap-1.5">
                  <HeartPulse className="hidden sm:inline h-3.5 w-3.5" />
                  <span>保活签到</span>
                  {attentionCount > 0 && (
                    <span className="h-1.5 w-1.5 rounded-full bg-amber-500" title={`${attentionCount} 个站点需关注`} />
                  )}
                </span>
              ),
            },
            {
              value: "cookiecloud",
              label: (
                <span className="inline-flex items-center gap-1.5">
                  <Cloud className="hidden sm:inline h-3.5 w-3.5" />
                  <span>CookieCloud</span>
                </span>
              ),
            },
            {
              value: "extension",
              label: (
                <span className="inline-flex items-center gap-1.5">
                  <Puzzle className="hidden sm:inline h-3.5 w-3.5" />
                  <span>扩展同步</span>
                </span>
              ),
            },
          ]}
          className="w-full"
        />

        {syncTab === "keepalive" ? (
          <PTKeepaliveTab
            status={keepaliveStatus}
            loading={keepaliveLoading}
            onRefresh={loadKeepaliveStatus}
          />
        ) : syncLoading ? (
          <p className="py-8 text-center text-muted-foreground">正在加载 PT 策略与同步配置...</p>
        ) : syncTab === "policy" ? (
          <PTSearchPolicyTab
            ptSearchMode={ptSearchMode}
            onSearchModeChange={setPtSearchMode}
            ptVerifyRSS={ptVerifyRSS}
            onVerifyRSSChange={setPtVerifyRSS}
            ptFallback24h={ptFallback24h}
            onFallback24hChange={setPtFallback24h}
            feedPollInterval={feedPollInterval}
            onFeedPollIntervalChange={setFeedPollInterval}
            savingSync={savingSync}
            onSave={() => void saveSyncSettings()}
          />
        ) : syncTab === "cookiecloud" ? (
          <PTCookieCloudTab
            syncConfig={syncConfig}
            ccEnabled={ccEnabled}
            onCcEnabledChange={setCcEnabled}
            ccAutoCreate={ccAutoCreate}
            onCcAutoCreateChange={setCcAutoCreate}
            ccUseProxy={ccUseProxy}
            onCcUseProxyChange={setCcUseProxy}
            ccURL={ccURL}
            onCcURLChange={setCcURL}
            ccUUID={ccUUID}
            onCcUUIDChange={setCcUUID}
            ccInterval={ccInterval}
            onCcIntervalChange={setCcInterval}
            ccPassword={ccPassword}
            onCcPasswordChange={setCcPassword}
            ccUserAgent={ccUserAgent}
            onCcUserAgentChange={setCcUserAgent}
            savingSync={savingSync}
            runningSync={runningSync}
            onSave={() => void saveSyncSettings()}
            onRunNow={dryRun => void runCookieCloudNow(dryRun)}
          />
        ) : (
          <PTExtensionSyncTab
            syncConfig={syncConfig}
            freshExtToken={freshExtToken}
            extAutoCreate={extAutoCreate}
            onExtAutoCreateChange={setExtAutoCreate}
            rotatingToken={rotatingToken}
            savingSync={savingSync}
            copiedKey={copiedKey}
            origin={origin}
            pushCurlExample={pushCurlExample}
            onRotateToken={() => void rotateExtensionToken()}
            onRevokeToken={() => void revokeExtensionToken()}
            onCopyText={(key, text) => void copyText(key, text)}
            onSave={() => void saveSyncSettings()}
          />
        )}

        {syncTab !== "keepalive" && lastReport && <PTSyncReportCard report={lastReport} />}

        {onOpenCustomAdapters && (
          <div className="flex items-center justify-between gap-3 rounded-xl border border-border bg-muted/25 px-3.5 py-2.5">
            <div className="min-w-0">
              <div className="font-medium text-foreground">自定义 PT 脚本适配</div>
              <div className="text-[11px] text-muted-foreground">为未收录的小众或私有站点编写自定义解析脚本</div>
            </div>
            <Button
              type="button"
              variant="outline"
              size="sm"
              className="h-7 shrink-0 px-2.5 text-xs"
              onClick={() => {
                onClose()
                onOpenCustomAdapters()
              }}
            >
              <Code2 className="mr-1.5 h-3.5 w-3.5" />
              脚本适配
            </Button>
          </div>
        )}
      </div>
    </SlidePanel>
  )
}
