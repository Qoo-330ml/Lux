import { type ReactNode, lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react"
import { ChevronRight, HeartPulse, Plus, SlidersHorizontal } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog"
import SlidePanel from "@/components/SlidePanel"
import {
  defaultConfig as defaultHexPoolConfig,
  type HexPoolConfig,
  type HexPoolStatus,
  type HexPoolTab,
} from "@/pages/hexpool/hexPoolTypes"
import type { PTPolicyDrawerTab } from "./PTManagementPanel"
import type { CustomPTAdapterView } from "./CustomSiteAdapterDialog"
import { usePTManagement } from "./usePTManagement"
import { useTGHistoryIndex } from "./useTGHistoryIndex"
import UnifiedSourcesCard, { type UnifiedSourceItem } from "./UnifiedSourcesCard"
import SourceIcon from "./SourceIcon"
import {
  buildCreateDraft,
  buildCustomAdapterDraft,
  buildEditDraft,
  buildPTSitePresetDraft,
  sourceTypeMeta,
  type SourceEditorDraft,
  type SourceSandboxTarget,
} from "./sourcePluginUtils"
import type {
  PluginDescriptor,
  PluginInstance,
  PTKeepaliveSiteStatus,
  PTSiteCatalogItem,
  SourceDiagnoseResponse,
  SourceFeedDemand,
} from "./types"

const HexPoolPage = lazy(() => import("@/pages/HexPool"))
const PluginSandboxFrame = lazy(() => import("@/components/PluginSandboxFrame"))
const PTPolicyDrawer = lazy(() => import("./PTManagementPanel").then(m => ({ default: m.PTPolicyDrawer })))
const PTSiteCatalogModal = lazy(() => import("./PTManagementPanel").then(m => ({ default: m.PTSiteCatalogModal })))
const CustomSiteAdapterDialog = lazy(() => import("./CustomSiteAdapterDialog"))
const DiagnoseResultDialog = lazy(() => import("./SourceAuxDialogs").then(m => ({ default: m.DiagnoseResultDialog })))
const EngineStatusDialog = lazy(() => import("./SourceAuxDialogs").then(m => ({ default: m.EngineStatusDialog })))
const TGHistoryIndexDialog = lazy(() => import("./SourceAuxDialogs").then(m => ({ default: m.TGHistoryIndexDialog })))
const SourceInstanceEditorDrawer = lazy(() => import("./SourceInstanceEditorDrawer"))

type Props = {
  tabBar?: ReactNode
  initialOpenHexPool?: boolean
  onChanged?: () => void
  onTotalCountChange?: (count: number) => void
}

function normalizeSourceIdKey(raw: string): string {
  const lower = raw.trim().toLowerCase()
  return lower === "hexpool_rapid" ? "hexpool" : lower
}

type SourcePanelCache = {
  loaded: boolean
  plugins: PluginDescriptor[]
  instances: PluginInstance[]
  sourceOrder: string[]
  feedDemands: SourceFeedDemand[]
  hexpoolStatus: HexPoolStatus | null
  hexpoolConfig: HexPoolConfig | null
}

const sourcePanelCache: SourcePanelCache = {
  loaded: false,
  plugins: [],
  instances: [],
  sourceOrder: [],
  feedDemands: [],
  hexpoolStatus: null,
  hexpoolConfig: null,
}

export default function SourcePluginsPanel({
  tabBar,
  initialOpenHexPool = false,
  onChanged,
  onTotalCountChange,
}: Props) {
  const { toast } = useToast()
  const [plugins, setPlugins] = useState<PluginDescriptor[]>(() => sourcePanelCache.plugins)
  const [instances, setInstances] = useState<PluginInstance[]>(() => sourcePanelCache.instances)
  const [sourceOrder, setSourceOrder] = useState<string[]>(() => sourcePanelCache.sourceOrder)
  const [feedDemands, setFeedDemands] = useState<SourceFeedDemand[]>(() => sourcePanelCache.feedDemands)
  const [hexpoolStatus, setHexpoolStatus] = useState<HexPoolStatus | null>(() => sourcePanelCache.hexpoolStatus)
  const [hexpoolConfig, setHexpoolConfig] = useState<HexPoolConfig | null>(() => sourcePanelCache.hexpoolConfig)
  const [loading, setLoading] = useState(() => !sourcePanelCache.loaded)
  const [reordering, setReordering] = useState(false)
  const [togglingId, setTogglingId] = useState("")
  const [removingHexPool, setRemovingHexPool] = useState(false)

  // Dialogs & drawers
  const [addPickerOpen, setAddPickerOpen] = useState(false)
  const [engineModalOpen, setEngineModalOpen] = useState(false)
  const [ptCatalogOpen, setPtCatalogOpen] = useState(false)
  const [ptPolicyDrawerOpen, setPtPolicyDrawerOpen] = useState(false)
  const [ptPolicyInitialTab, setPtPolicyInitialTab] = useState<PTPolicyDrawerTab>("policy")
  const [customAdapterOpen, setCustomAdapterOpen] = useState(false)
  const [hexpoolDrawerOpen, setHexpoolDrawerOpen] = useState(false)
  const [hexpoolDrawerTab, setHexpoolDrawerTab] = useState<HexPoolTab>("config")
  const [sandboxTarget, setSandboxTarget] = useState<SourceSandboxTarget | null>(null)
  const [editorDraft, setEditorDraft] = useState<SourceEditorDraft | null>(null)

  const [discoveringInstanceId, setDiscoveringInstanceId] = useState("")
  const [copiedRSSKey, setCopiedRSSKey] = useState("")
  const [diagTarget, setDiagTarget] = useState("")
  const [diagResult, setDiagResult] = useState<{ name: string; data: SourceDiagnoseResponse } | null>(null)
  const [checkinTarget, setCheckinTarget] = useState("")
  const [ptCatalogRefreshKey, setPtCatalogRefreshKey] = useState(0)

  const openedInitialHexPoolRef = useRef(false)

  const ptState = usePTManagement(ptCatalogRefreshKey)
  const history = useTGHistoryIndex()

  useEffect(() => {
    if (initialOpenHexPool && !openedInitialHexPoolRef.current) {
      openedInitialHexPoolRef.current = true
      setHexpoolDrawerTab("config")
      setHexpoolDrawerOpen(true)
    }
  }, [initialOpenHexPool])

  const loadSources = useCallback(async (silent = sourcePanelCache.loaded) => {
    const showSpinner = !silent && !sourcePanelCache.loaded
    if (showSpinner) setLoading(true)

    // Non-blocking secondary fetches so slow demand/HexPool telemetry never stalls the source list.
    const demandPromise = apiFetch("/api/subscriptions/feed-demand")
      .then(async demandRes => {
        if (!demandRes.ok) return
        const demandData = await demandRes.json().catch(() => ({}))
        const nextDemands = Array.isArray(demandData.sources) ? demandData.sources : []
        sourcePanelCache.feedDemands = nextDemands
        setFeedDemands(nextDemands)
      })
      .catch(() => undefined)

    const hpPromise = apiFetch("/api/hexpool/status?cached_only=1")
      .then(async hpRes => {
        if (!hpRes.ok) return
        const hpData = await hpRes.json().catch(() => ({}))
        const nextStatus = hpData.status || null
        const nextConfig = hpData.config ? { ...defaultHexPoolConfig, ...hpData.config } : null
        sourcePanelCache.hexpoolStatus = nextStatus
        sourcePanelCache.hexpoolConfig = nextConfig
        setHexpoolStatus(nextStatus)
        setHexpoolConfig(nextConfig)
      })
      .catch(() => undefined)

    try {
      const res = await apiFetch("/api/plugins?category=source")
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(data.error || `加载资源源插件失败 (HTTP ${res.status})`)
      }
      const nextPlugins = data.plugins || []
      const nextInstances = data.instances || []
      const nextOrder = Array.isArray(data.source_order) ? data.source_order : []
      sourcePanelCache.plugins = nextPlugins
      sourcePanelCache.instances = nextInstances
      sourcePanelCache.sourceOrder = nextOrder
      sourcePanelCache.loaded = true
      setPlugins(nextPlugins)
      setInstances(nextInstances)
      setSourceOrder(nextOrder)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载资源源插件失败") })
    } finally {
      if (showSpinner) setLoading(false)
    }

    await Promise.allSettled([demandPromise, hpPromise])
  }, [toast])

  useEffect(() => {
    void loadSources(sourcePanelCache.loaded)
  }, [loadSources])

  const feedDemandById = useMemo(() => {
    const map = new Map<string, SourceFeedDemand>()
    for (const d of feedDemands) {
      map.set(d.source_id, d)
    }
    return map
  }, [feedDemands])

  const ptInstances = useMemo(() => instances.filter(i => i.type === "pt"), [instances])

  const isHexPoolPresent = useMemo(() => {
    const hasInOrder = sourceOrder.some(id => normalizeSourceIdKey(id) === "hexpool")
    const configured = Boolean(
      hexpoolStatus?.enabled ||
        hexpoolStatus?.ws_connected ||
        hexpoolStatus?.approval_status ||
        hexpoolConfig?.pool_url?.trim() ||
        (hexpoolConfig?.node_id?.trim() && hexpoolConfig?.node_token?.trim()),
    )
    return configured || hasInOrder
  }, [sourceOrder, hexpoolStatus, hexpoolConfig])

  const unifiedItems = useMemo<UnifiedSourceItem[]>(() => {
    const byKey = new Map<string, UnifiedSourceItem>()
    for (const inst of instances) {
      byKey.set(inst.id.toLowerCase(), { kind: "plugin", id: inst.id, instance: inst })
    }
    if (isHexPoolPresent) {
      byKey.set("hexpool", {
        kind: "hexpool",
        id: "hexpool",
        status: hexpoolStatus,
        config: hexpoolConfig,
      })
    }

    const ordered: UnifiedSourceItem[] = []
    const used = new Set<string>()
    for (const rawId of sourceOrder) {
      const key = normalizeSourceIdKey(rawId)
      if (!key || used.has(key)) continue
      const found = byKey.get(key)
      if (found) {
        ordered.push(found)
        used.add(key)
      }
    }
    for (const inst of instances) {
      const key = inst.id.toLowerCase()
      if (!used.has(key)) {
        ordered.push({ kind: "plugin", id: inst.id, instance: inst })
        used.add(key)
      }
    }
    if (isHexPoolPresent && !used.has("hexpool")) {
      ordered.push({
        kind: "hexpool",
        id: "hexpool",
        status: hexpoolStatus,
        config: hexpoolConfig,
      })
    }
    return ordered
  }, [instances, sourceOrder, isHexPoolPresent, hexpoolStatus, hexpoolConfig])

  useEffect(() => {
    onTotalCountChange?.(unifiedItems.length)
  }, [unifiedItems.length, onTotalCountChange])

  const cloudPlugins = useMemo(() => {
    const builtinOrder = ["tg", "pansou"]
    return plugins
      .filter(p => p.id !== "pt" && p.id !== "anime")
      .sort((a, b) => {
        const ia = builtinOrder.indexOf(a.id)
        const ib = builtinOrder.indexOf(b.id)
        if (ia !== -1 || ib !== -1) {
          return (ia === -1 ? -1 : ia) - (ib === -1 ? -1 : ib)
        }
        return (a.manifest.display_name || a.id).localeCompare(b.manifest.display_name || b.id)
      })
  }, [plugins])

  const animePlugin = useMemo(() => plugins.find(p => p.id === "anime") || null, [plugins])
  const ptPlugin = useMemo(() => plugins.find(p => p.id === "pt") || null, [plugins])

  const runningEngineCount = useMemo(() => plugins.filter(p => p.running).length, [plugins])

  const pluginById = useMemo(() => {
    const map = new Map<string, PluginDescriptor>()
    for (const p of plugins) {
      map.set(p.id.toLowerCase(), p)
    }
    return map
  }, [plugins])

  const catalogById = useMemo(() => {
    const map = new Map<string, PTSiteCatalogItem>()
    for (const s of ptState.sites) {
      map.set(s.id.toLowerCase(), s)
    }
    return map
  }, [ptState.sites])

  const keepaliveById = useMemo(() => {
    const map = new Map<string, PTKeepaliveSiteStatus>()
    for (const item of ptState.keepaliveStatus?.items || []) {
      map.set(item.instance_id, item)
    }
    return map
  }, [ptState.keepaliveStatus])

  const ptKeepaliveAttention = ptState.keepaliveStatus?.summary?.need_attention ?? 0

  const openPTPolicyDrawer = useCallback((tab: PTPolicyDrawerTab = "policy") => {
    setPtPolicyInitialTab(tab)
    setPtPolicyDrawerOpen(true)
  }, [])

  const persistSourceOrder = useCallback(
    async (nextIds: string[], showSuccessToast = true) => {
      const prevOrder = sourceOrder
      setSourceOrder(nextIds)
      setReordering(true)
      try {
        const res = await apiFetch("/api/sources/order", {
          method: "PUT",
          body: JSON.stringify({ source_ids: nextIds }),
        })
        const json = await res.json().catch(() => ({}))
        if (!res.ok) {
          throw new Error(json.error || `保存资源源排序失败 (HTTP ${res.status})`)
        }
        if (Array.isArray(json.source_order)) {
          setSourceOrder(json.source_order)
        }
        if (showSuccessToast) {
          toast({ variant: "success", text: "资源源优先级已保存，订阅与主动搜索已按新顺序生效" })
        }
        onChanged?.()
      } catch (err) {
        setSourceOrder(prevOrder)
        toast({ variant: "error", text: getErrorMessage(err, "保存资源源排序失败") })
      } finally {
        setReordering(false)
      }
    },
    [sourceOrder, toast, onChanged],
  )

  const openCreateModal = (plugin: PluginDescriptor) => {
    setAddPickerOpen(false)
    setEditorDraft(buildCreateDraft(plugin))
  }

  const openEditModal = (inst: PluginInstance) => {
    setEditorDraft(buildEditDraft(inst, plugins))
  }

  const openHexPoolDrawer = (tab: HexPoolTab = "config") => {
    setAddPickerOpen(false)
    setHexpoolDrawerTab(tab)
    setHexpoolDrawerOpen(true)
  }

  const handleSelectPTSitePreset = (site: PTSiteCatalogItem) => {
    if (site.configured && site.instance_id) {
      const existing = instances.find(inst => inst.id === site.instance_id)
      if (existing) {
        openEditModal(existing)
        return
      }
    }
    if (!ptPlugin) {
      toast({
        variant: "error",
        text: "未检测到 hexgate-source-pt 插件，请先运行 make build-sources 构建 PT 源插件",
      })
      return
    }
    setEditorDraft(buildPTSitePresetDraft(site, ptPlugin))
  }

  const handleCreateInstanceFromAdapter = (adapter: CustomPTAdapterView) => {
    if (!ptPlugin) {
      toast({
        variant: "error",
        text: "未检测到 hexgate-source-pt 插件，请先运行 make build-sources 构建 PT 源插件",
      })
      return
    }
    setCustomAdapterOpen(false)
    setEditorDraft(buildCustomAdapterDraft(adapter, ptPlugin))
  }

  const togglePluginEnabled = async (inst: PluginInstance, nextEnabled: boolean) => {
    setTogglingId(inst.id)
    try {
      const cleanExtra: Record<string, unknown> = { ...(inst.extra || {}) }
      if ("passkey" in cleanExtra) {
        cleanExtra.passkey = ""
      }
      const payload: Record<string, unknown> = {
        id: inst.id,
        name: inst.name,
        category: inst.category || "source",
        type: inst.type,
        enabled: nextEnabled,
        base_url: inst.base_url || "",
        root_path: inst.root_path || "",
        username: inst.username || "",
        stream_mode: inst.stream_mode || "",
        insecure_tls: Boolean(inst.insecure_tls),
        use_proxy: Boolean(inst.use_proxy),
        host_policy: inst.host_policy || {},
        extra: cleanExtra,
      }
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(inst.type)}/instances/${encodeURIComponent(inst.id)}`,
        { method: "PUT", body: JSON.stringify(payload) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || "切换启用状态失败")
      }
      setInstances(prev => prev.map(x => (x.id === inst.id ? { ...x, enabled: nextEnabled } : x)))
      setPtCatalogRefreshKey(k => k + 1)
      toast({ variant: "success", text: `${inst.name} 已${nextEnabled ? "启用" : "停用"}` })
      onChanged?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "切换启用状态失败") })
    } finally {
      setTogglingId("")
    }
  }

  const toggleHexPoolEnabled = async (nextEnabled: boolean) => {
    setTogglingId("hexpool")
    try {
      const base: HexPoolConfig = {
        ...defaultHexPoolConfig,
        ...(hexpoolConfig || {}),
        enabled: nextEnabled,
        assist_enabled: true,
        exclude_dirs: Array.isArray(hexpoolConfig?.exclude_dirs) ? hexpoolConfig.exclude_dirs : [],
        min_file_size_mb: Math.max(0, Number(hexpoolConfig?.min_file_size_mb) || 0),
      }
      const res = await apiFetch("/api/hexpool/config", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(base),
      })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || "切换 HexPool 状态失败")
      }
      if (json.status) {
        setHexpoolStatus(prev => ({
          ...json.status,
          pool_total_resources: json.status?.pool_total_resources ?? prev?.pool_total_resources,
          pool_online_resources: json.status?.pool_online_resources ?? prev?.pool_online_resources,
        }))
      }
      setHexpoolConfig(base)
      toast({ variant: "success", text: `HexPool 协作池已${nextEnabled ? "启用" : "停用"}` })
      onChanged?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "切换 HexPool 状态失败") })
    } finally {
      setTogglingId("")
    }
  }

  const removeHexPoolConnection = async () => {
    if (!window.confirm("确定从资源源列表移除 HexPool 吗？将断开网关连接并清空本机节点凭据。")) {
      return
    }
    setRemovingHexPool(true)
    try {
      const res = await apiFetch("/api/hexpool/connection", { method: "DELETE" })
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `移除 HexPool 失败 (HTTP ${res.status})`)
      }
      setHexpoolDrawerOpen(false)
      toast({ variant: "success", text: json.message || "已从资源源列表移除 HexPool" })
      await loadSources()
      onChanged?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "移除 HexPool 失败") })
    } finally {
      setRemovingHexPool(false)
    }
  }

  const copyRSSLink = async (key: string, url: string) => {
    const trimmed = url.trim()
    if (!trimmed) return
    try {
      await navigator.clipboard.writeText(trimmed)
      setCopiedRSSKey(key)
      toast({ variant: "success", text: "已复制 RSS 链接到剪贴板" })
      window.setTimeout(() => {
        setCopiedRSSKey(prev => (prev === key ? "" : prev))
      }, 2000)
    } catch {
      toast({ variant: "error", text: "复制失败，请手动复制" })
    }
  }

  const discoverInstanceRSS = async (inst: PluginInstance) => {
    setDiscoveringInstanceId(inst.id)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(inst.type)}/instances/${encodeURIComponent(inst.id)}/actions/discover_rss`,
        { method: "POST", body: JSON.stringify({ params: { force: true } }) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok || json.ok === false) {
        throw new Error(json.error || json.message || `提取 RSS 失败 (HTTP ${res.status})`)
      }
      toast({ variant: "success", text: json.message || "已提取 Passkey 并生成自动 RSS 链接" })
      await loadSources()
      setPtCatalogRefreshKey(k => k + 1)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "提取 RSS 失败") })
    } finally {
      setDiscoveringInstanceId("")
    }
  }

  const runDiagnose = async (inst: PluginInstance) => {
    setDiagTarget(inst.id)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(inst.type)}/instances/${encodeURIComponent(inst.id)}/diagnose`,
        { method: "POST" },
      )
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "体检请求失败")
      setDiagResult({ name: inst.name, data })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "源站体检失败") })
    } finally {
      setDiagTarget("")
    }
  }

  const runCheckin = async (inst: PluginInstance) => {
    setCheckinTarget(inst.id)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(inst.type)}/instances/${encodeURIComponent(inst.id)}/actions/checkin`,
        { method: "POST", body: JSON.stringify({}) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `签到失败 (HTTP ${res.status})`)
      }
      toast({ variant: "success", text: json.message || "签到成功" })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "签到失败") })
    } finally {
      setCheckinTarget("")
    }
  }

  const pluginSupportsHistory = useCallback(
    (pluginType: string) => {
      const plug = plugins.find(p => p.id === pluginType)
      return Boolean(plug?.manifest.actions?.some(a => a.id === "history_status"))
    },
    [plugins],
  )

  const pluginSupportsCheckin = useCallback(
    (pluginType: string) => {
      const plug = plugins.find(p => p.id === pluginType)
      return Boolean(plug?.manifest.actions?.some(a => a.id === "checkin"))
    },
    [plugins],
  )

  const handleAfterMutation = useCallback(async () => {
    await loadSources()
    setPtCatalogRefreshKey(k => k + 1)
    onChanged?.()
  }, [loadSources, onChanged])

  const hexpoolMeta = sourceTypeMeta("hexpool")
  const ptMeta = sourceTypeMeta("pt")

  return (
    <div className="space-y-4">
      {/* Unified Top Bar: Tab Switcher on Left, Engine Status + Optional PT Policy + Single Primary Add CTA on Right */}
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <div className="min-w-0">{tabBar}</div>
        <div className="flex flex-wrap items-center gap-2">
          <button
            type="button"
            onClick={() => setEngineModalOpen(true)}
            className="inline-flex h-8 items-center gap-1.5 rounded-full border border-border bg-card px-3 text-xs text-muted-foreground transition-colors hover:border-border/80 hover:bg-muted/50 hover:text-foreground cursor-pointer"
            title="查看外置源插件引擎运行状态"
          >
            <span
              className={`h-2 w-2 rounded-full ${
                plugins.length > 0 && runningEngineCount === plugins.length
                  ? "bg-emerald-500"
                  : runningEngineCount > 0
                    ? "bg-amber-500"
                    : "bg-muted-foreground/50"
              }`}
            />
            <span>{loading ? "检测引擎..." : `${runningEngineCount}/${plugins.length} 引擎`}</span>
          </button>

          {ptInstances.length > 0 && (
            <>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-8 text-xs"
                onClick={() => openPTPolicyDrawer("keepalive")}
              >
                <HeartPulse className="mr-1.5 h-3.5 w-3.5" />
                保活签到
                {ptKeepaliveAttention > 0 && (
                  <span className="ml-1.5 inline-flex h-4 min-w-4 items-center justify-center rounded-full bg-amber-500 px-1 text-[10px] font-semibold text-white">
                    {ptKeepaliveAttention}
                  </span>
                )}
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                className="h-8 text-xs"
                onClick={() => openPTPolicyDrawer("policy")}
              >
                <SlidersHorizontal className="mr-1.5 h-3.5 w-3.5" />
                PT 策略
                {ptState.syncConfig?.cookiecloud_enabled && (
                  <span className="ml-1.5 h-1.5 w-1.5 rounded-full bg-emerald-500" title="CookieCloud 自动同步已开启" />
                )}
              </Button>
            </>
          )}

          <Button
            type="button"
            size="sm"
            className="h-8 text-xs"
            onClick={() => setAddPickerOpen(true)}
          >
            <Plus className="mr-1 h-3.5 w-3.5" />
            添加源
          </Button>
        </div>
      </div>

      {/* Unified Sortable Resource Sources Card */}
      <UnifiedSourcesCard
        items={unifiedItems}
        catalogById={catalogById}
        pluginById={pluginById}
        feedDemandById={feedDemandById}
        keepaliveById={keepaliveById}
        loading={loading}
        reordering={reordering}
        togglingId={togglingId}
        diagTarget={diagTarget}
        checkinTarget={checkinTarget}
        copiedRSSKey={copiedRSSKey}
        discoveringInstanceId={discoveringInstanceId}
        pluginSupportsHistory={pluginSupportsHistory}
        pluginSupportsCheckin={pluginSupportsCheckin}
        onRefresh={() => {
          void loadSources()
          void ptState.loadCatalog()
          void ptState.loadKeepaliveStatus()
        }}
        onOpenAddPicker={() => setAddPickerOpen(true)}
        onOpenPTKeepalive={() => openPTPolicyDrawer("keepalive")}
        onReorder={nextIds => void persistSourceOrder(nextIds)}
        onEditPlugin={openEditModal}
        onTogglePluginEnabled={(inst, checked) => void togglePluginEnabled(inst, checked)}
        onToggleHexPoolEnabled={checked => void toggleHexPoolEnabled(checked)}
        onOpenHexPool={openHexPoolDrawer}
        onCopyRSSLink={(key, url) => void copyRSSLink(key, url)}
        onDiscoverRSS={inst => void discoverInstanceRSS(inst)}
        onDiagnose={inst => void runDiagnose(inst)}
        onCheckin={inst => void runCheckin(inst)}
        onOpenHistory={history.openDialog}
        onOpenSandbox={setSandboxTarget}
      />

      {/* Unified Add Source Picker Modal */}
      <Dialog open={addPickerOpen} onOpenChange={setAddPickerOpen}>
        <DialogContent className="max-w-2xl">
          <DialogHeader>
            <DialogTitle>添加资源源</DialogTitle>
            <DialogDescription>
              选择要接入的源类型；添加后会出现在统一列表中，可随时拖拽调整订阅与主动搜索顺序
            </DialogDescription>
          </DialogHeader>

          <div className="max-h-[65vh] space-y-5 overflow-y-auto pr-1 text-xs">
            {/* Group 1: 网盘与聚合源 */}
            <div className="space-y-2">
              <div className="text-[11px] font-semibold uppercase tracking-wide text-muted-foreground">
                网盘与聚合源
              </div>
              {cloudPlugins.length === 0 ? (
                <p className="rounded-xl border border-dashed border-border py-4 text-center text-muted-foreground">
                  未发现网盘/聚合源插件（请运行 <code className="rounded bg-muted px-1">make build-sources</code>）
                </p>
              ) : (
                <div className="grid gap-2.5 sm:grid-cols-2">
                  {cloudPlugins.map(plug => {
                    const meta = sourceTypeMeta(plug.id, plug.manifest)
                    return (
                      <button
                        key={plug.id}
                        type="button"
                        onClick={() => openCreateModal(plug)}
                        className="group flex items-start gap-3 rounded-xl border border-border bg-card p-3.5 text-left transition-all hover:border-primary hover:bg-primary/5 cursor-pointer"
                      >
                        <SourceIcon type={plug.id} manifest={plug.manifest} lowPriority />
                        <div className="min-w-0 flex-1">
                          <div className="flex items-center justify-between gap-2">
                            <span className="truncate text-[13px] font-semibold text-foreground">{meta.label}</span>
                            <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform group-hover:translate-x-0.5 group-hover:text-primary" />
                          </div>
                          <p className="mt-1 line-clamp-2 text-[11px] leading-relaxed text-muted-foreground">
                            {meta.desc}
                          </p>
                          <div className="mt-2 flex items-center gap-1.5">
                            <span className={`h-1.5 w-1.5 rounded-full ${plug.running ? "bg-emerald-500" : "bg-amber-500"}`} />
                            <span className="text-[10px] text-muted-foreground">
                              {plug.running ? `v${plug.manifest.version || "1.0.0"}` : "待启动"}
                            </span>
                          </div>
                        </div>
                      </button>
                    )
                  })}
                </div>
              )}
            </div>

            {/* Group 2: 协作互助源 (Card size strictly matches all other cards in 2-col grid) */}
            <div className="space-y-2">
              <div className="text-[11px] font-semibold uppercase tracking-wide text-muted-foreground">
                协作互助源
              </div>
              <div className="grid gap-2.5 sm:grid-cols-2">
                <button
                  type="button"
                  onClick={() => openHexPoolDrawer("config")}
                  className="group flex items-start gap-3 rounded-xl border border-border bg-card p-3.5 text-left transition-all hover:border-primary hover:bg-primary/5 cursor-pointer"
                >
                  <SourceIcon type="hexpool" lowPriority />
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center justify-between gap-2">
                      <span className="truncate text-[13px] font-semibold text-foreground">{hexpoolMeta.label}</span>
                      {isHexPoolPresent ? (
                        <Badge variant="success" className="shrink-0 px-1.5 py-0 text-[10px]">
                          已接入
                        </Badge>
                      ) : (
                        <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform group-hover:translate-x-0.5 group-hover:text-primary" />
                      )}
                    </div>
                    <p className="mt-1 line-clamp-2 text-[11px] leading-relaxed text-muted-foreground">
                      {hexpoolMeta.desc}
                    </p>
                    <div className="mt-2 flex items-center gap-1.5">
                      <span
                        className={`h-1.5 w-1.5 rounded-full ${
                          hexpoolStatus?.ws_connected
                            ? "bg-emerald-500"
                            : hexpoolStatus?.approval_status === "pending"
                              ? "bg-amber-500"
                              : "bg-teal-500/70"
                        }`}
                      />
                      <span className="text-[10px] text-muted-foreground">
                        {hexpoolStatus?.ws_connected
                          ? "网关已连接 · 点击管理"
                          : hexpoolStatus?.approval_status === "pending"
                            ? "等待审批 · 点击查看"
                            : "115 圈内互助秒传"}
                      </span>
                    </div>
                  </div>
                </button>
              </div>
            </div>

            {/* Group 3: BT 与 PT 站点 */}
            <div className="space-y-2">
              <div className="text-[11px] font-semibold uppercase tracking-wide text-muted-foreground">
                BT 与 PT 站点
              </div>
              <div className="grid gap-2.5 sm:grid-cols-2">
                {animePlugin && (
                  <button
                    type="button"
                    onClick={() => openCreateModal(animePlugin)}
                    className="group flex items-start gap-3 rounded-xl border border-border bg-card p-3.5 text-left transition-all hover:border-primary hover:bg-primary/5 cursor-pointer"
                  >
                    <SourceIcon type="anime" lowPriority />
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center justify-between gap-2">
                        <span className="truncate text-[13px] font-semibold text-foreground">
                          {sourceTypeMeta("anime").label}
                        </span>
                        <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform group-hover:translate-x-0.5 group-hover:text-primary" />
                      </div>
                      <p className="mt-1 line-clamp-2 text-[11px] leading-relaxed text-muted-foreground">
                        {sourceTypeMeta("anime").desc}
                      </p>
                      <div className="mt-2 flex items-center gap-1.5">
                        <span className={`h-1.5 w-1.5 rounded-full ${animePlugin.running ? "bg-emerald-500" : "bg-amber-500"}`} />
                        <span className="text-[10px] text-muted-foreground">
                          {animePlugin.running ? `v${animePlugin.manifest.version || "1.0.0"}` : "待启动"}
                        </span>
                      </div>
                    </div>
                  </button>
                )}

                <button
                  type="button"
                  onClick={() => {
                    setAddPickerOpen(false)
                    setPtCatalogOpen(true)
                  }}
                  className="group flex items-start gap-3 rounded-xl border border-border bg-card p-3.5 text-left transition-all hover:border-primary hover:bg-primary/5 cursor-pointer"
                >
                  <SourceIcon type="pt" lowPriority />
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center justify-between gap-2">
                      <span className="truncate text-[13px] font-semibold text-foreground">{ptMeta.label}</span>
                      <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground transition-transform group-hover:translate-x-0.5 group-hover:text-primary" />
                    </div>
                    <p className="mt-1 line-clamp-2 text-[11px] leading-relaxed text-muted-foreground">
                      {ptMeta.desc}
                    </p>
                    <div className="mt-2 flex items-center gap-1.5">
                      <span className={`h-1.5 w-1.5 rounded-full ${ptPlugin?.running ? "bg-emerald-500" : "bg-indigo-500/70"}`} />
                      <span className="text-[10px] text-muted-foreground">
                        内置 {ptState.sites.length || 28} 站 · 已接入 {ptInstances.length} 站
                      </span>
                    </div>
                  </div>
                </button>
              </div>
            </div>
          </div>

          <DialogFooter className="flex-wrap items-center justify-between gap-2 sm:justify-between">
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-8 text-xs text-muted-foreground hover:text-foreground"
                onClick={() => {
                  setAddPickerOpen(false)
                  openPTPolicyDrawer("cookiecloud")
                }}
              >
                CookieCloud 批量同步
              </Button>
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="h-8 text-xs text-muted-foreground hover:text-foreground"
                onClick={() => {
                  setAddPickerOpen(false)
                  setCustomAdapterOpen(true)
                }}
              >
                自定义 PT 脚本
              </Button>
            </div>
            <Button variant="outline" onClick={() => setAddPickerOpen(false)}>取消</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* HexPool Management Slide-over Drawer */}
      <SlidePanel
        open={hexpoolDrawerOpen}
        onClose={() => setHexpoolDrawerOpen(false)}
        title="HexPool 协作池"
        description="配置网关接入、按需检索圈内 115 互助秒传资源与查看传输记录"
        width="max-w-3xl"
      >
        {hexpoolDrawerOpen && (
          <Suspense
            fallback={
              <div className="space-y-3 py-4">
                <div className="h-24 animate-pulse rounded-xl bg-muted/40" />
                <div className="h-44 animate-pulse rounded-xl bg-muted/40" />
              </div>
            }
          >
            <HexPoolPage
              defaultTab={hexpoolDrawerTab}
              onStatusChanged={() => {
                void loadSources()
                onChanged?.()
              }}
              onRemoveConnection={() => void removeHexPoolConnection()}
              removingConnection={removingHexPool}
            />
          </Suspense>
        )}
      </SlidePanel>

      {/* Engine Status & Diagnose Modals */}
      {engineModalOpen && (
        <Suspense fallback={null}>
          <EngineStatusDialog
            open={engineModalOpen}
            onOpenChange={setEngineModalOpen}
            plugins={plugins}
            loading={loading}
            onRefresh={() => void loadSources()}
            getTypeMeta={type => sourceTypeMeta(type, pluginById.get(type.toLowerCase())?.manifest)}
          />
        </Suspense>
      )}

      {diagResult && (
        <Suspense fallback={null}>
          <DiagnoseResultDialog result={diagResult} onClose={() => setDiagResult(null)} />
        </Suspense>
      )}

      {/* PT Built-in Catalog Modal & Slide-over Policy Drawer */}
      {ptCatalogOpen && (
        <Suspense fallback={null}>
          <PTSiteCatalogModal
            open={ptCatalogOpen}
            onOpenChange={setPtCatalogOpen}
            sites={ptState.sites}
            siteConfigDir={ptState.siteConfigDir}
            loading={ptState.catalogLoading}
            onRefresh={() => void ptState.loadCatalog()}
            onSelectSitePreset={handleSelectPTSitePreset}
            onOpenPolicyDrawer={() => openPTPolicyDrawer("policy")}
            onOpenCustomAdapters={() => setCustomAdapterOpen(true)}
          />
        </Suspense>
      )}

      {ptPolicyDrawerOpen && (
        <Suspense fallback={null}>
          <PTPolicyDrawer
            open={ptPolicyDrawerOpen}
            onClose={() => setPtPolicyDrawerOpen(false)}
            ptState={ptState}
            initialTab={ptPolicyInitialTab}
            onOpenCustomAdapters={() => setCustomAdapterOpen(true)}
            onSynced={() => {
              void loadSources()
              onChanged?.()
            }}
          />
        </Suspense>
      )}

      {customAdapterOpen && (
        <Suspense fallback={null}>
          <CustomSiteAdapterDialog
            open={customAdapterOpen}
            onOpenChange={setCustomAdapterOpen}
            onCreateInstanceFromAdapter={handleCreateInstanceFromAdapter}
          />
        </Suspense>
      )}

      {/* Plugin Sandbox UI Dialog */}
      {sandboxTarget && (
        <Dialog open={Boolean(sandboxTarget)} onOpenChange={open => { if (!open) setSandboxTarget(null) }}>
          <DialogContent
            hideClose
            className="w-[95vw] max-w-none overflow-hidden border-0 bg-transparent p-0 shadow-none"
            style={{ maxWidth: sandboxTarget.manifest.ui_entry?.width || "56rem" }}
          >
            <Suspense fallback={null}>
              <PluginSandboxFrame
                pluginId={sandboxTarget.pluginId}
                instanceId={sandboxTarget.instanceId}
                manifest={sandboxTarget.manifest}
                title={sandboxTarget.title}
                onClose={() => setSandboxTarget(null)}
                onConfigSaved={() => {
                  void loadSources()
                  onChanged?.()
                }}
                onDataChanged={() => {
                  onChanged?.()
                }}
              />
            </Suspense>
          </DialogContent>
        </Dialog>
      )}

      {/* Create / Edit Source Instance Drawer */}
      {editorDraft && (
        <Suspense fallback={null}>
          <SourceInstanceEditorDrawer
            draft={editorDraft}
            copiedRSSKey={copiedRSSKey}
            onCopyRSSLink={(key, url) => void copyRSSLink(key, url)}
            onClose={() => setEditorDraft(null)}
            onSaved={handleAfterMutation}
            onDeleted={handleAfterMutation}
            onCatalogRefresh={() => {
              void loadSources()
              setPtCatalogRefreshKey(k => k + 1)
            }}
          />
        </Suspense>
      )}

      {/* Local History Index & Backfill Manager Dialog */}
      {history.target && (
        <Suspense fallback={null}>
          <TGHistoryIndexDialog
            target={history.target}
            loading={history.loading}
            busy={history.busy}
            syncing={history.syncing}
            data={history.data}
            backfillPages={history.backfillPages}
            backfillReset={history.backfillReset}
            onChangePages={history.setBackfillPages}
            onChangeReset={history.setBackfillReset}
            onStartBackfill={() => void history.startBackfill()}
            onStopBackfill={() => void history.stopBackfill()}
            onSyncLatest={() => void history.syncLatest()}
            onRefresh={history.refresh}
            onClear={() => void history.clearIndex()}
            onClose={history.closeDialog}
          />
        </Suspense>
      )}
    </div>
  )
}
