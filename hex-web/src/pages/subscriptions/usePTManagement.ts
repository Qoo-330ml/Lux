import { useCallback, useEffect, useState } from "react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import type {
  PTCookieSyncConfigView,
  PTCookieSyncReport,
  PTKeepaliveStatusPayload,
  PTSiteCatalogItem,
} from "./types"

export type PTManagementState = {
  sites: PTSiteCatalogItem[]
  siteConfigDir: string
  catalogLoading: boolean
  syncConfig: PTCookieSyncConfigView | null
  syncLoading: boolean
  lastReport: PTCookieSyncReport | null
  keepaliveStatus: PTKeepaliveStatusPayload | null
  keepaliveLoading: boolean
  loadCatalog: () => Promise<void>
  loadSyncConfig: () => Promise<void>
  loadKeepaliveStatus: () => Promise<void>
  setLastReport: (rep: PTCookieSyncReport | null) => void
}

type PTManagementCache = {
  catalogLoaded: boolean
  sites: PTSiteCatalogItem[]
  siteConfigDir: string
  syncLoaded: boolean
  syncConfig: PTCookieSyncConfigView | null
  lastReport: PTCookieSyncReport | null
  keepaliveLoaded: boolean
  keepaliveStatus: PTKeepaliveStatusPayload | null
}

const ptManagementCache: PTManagementCache = {
  catalogLoaded: false,
  sites: [],
  siteConfigDir: "data/site-configs",
  syncLoaded: false,
  syncConfig: null,
  lastReport: null,
  keepaliveLoaded: false,
  keepaliveStatus: null,
}

export function usePTManagement(refreshKey = 0): PTManagementState {
  const { toast } = useToast()
  const [catalogLoading, setCatalogLoading] = useState(() => !ptManagementCache.catalogLoaded)
  const [sites, setSites] = useState<PTSiteCatalogItem[]>(() => ptManagementCache.sites)
  const [siteConfigDir, setSiteConfigDir] = useState(() => ptManagementCache.siteConfigDir)

  const [syncLoading, setSyncLoading] = useState(() => !ptManagementCache.syncLoaded)
  const [syncConfig, setSyncConfig] = useState<PTCookieSyncConfigView | null>(() => ptManagementCache.syncConfig)
  const [lastReport, setLastReport] = useState<PTCookieSyncReport | null>(() => ptManagementCache.lastReport)

  const [keepaliveLoading, setKeepaliveLoading] = useState(() => !ptManagementCache.keepaliveLoaded)
  const [keepaliveStatus, setKeepaliveStatus] = useState<PTKeepaliveStatusPayload | null>(
    () => ptManagementCache.keepaliveStatus,
  )

  const loadCatalog = useCallback(async () => {
    const showSpinner = !ptManagementCache.catalogLoaded
    if (showSpinner) setCatalogLoading(true)
    try {
      const res = await apiFetch("/api/pt/sites/catalog")
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `加载 PT 站点目录失败 (HTTP ${res.status})`)
      }
      const nextSites = (json.sites || []) as PTSiteCatalogItem[]
      ptManagementCache.sites = nextSites
      ptManagementCache.catalogLoaded = true
      setSites(nextSites)
      if (json.site_config_dir) {
        ptManagementCache.siteConfigDir = json.site_config_dir
        setSiteConfigDir(json.site_config_dir)
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载 PT 站点目录失败") })
    } finally {
      if (showSpinner) setCatalogLoading(false)
    }
  }, [toast])

  const loadSyncConfig = useCallback(async () => {
    const showSpinner = !ptManagementCache.syncLoaded
    if (showSpinner) setSyncLoading(true)
    try {
      const res = await apiFetch("/api/pt/cookie-sync/config")
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `加载 PT 策略配置失败 (HTTP ${res.status})`)
      }
      const data = json.data as PTCookieSyncConfigView
      ptManagementCache.syncConfig = data
      ptManagementCache.syncLoaded = true
      setSyncConfig(data)
      if (data?.last_sync) {
        ptManagementCache.lastReport = data.last_sync
        setLastReport(data.last_sync)
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载 PT 策略配置失败") })
    } finally {
      if (showSpinner) setSyncLoading(false)
    }
  }, [toast])

  const loadKeepaliveStatus = useCallback(async () => {
    const showSpinner = !ptManagementCache.keepaliveLoaded
    if (showSpinner) setKeepaliveLoading(true)
    try {
      const res = await apiFetch("/api/pt/keepalive/status")
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `加载 PT 保活状态失败 (HTTP ${res.status})`)
      }
      const nextStatus = (json.data as PTKeepaliveStatusPayload) || null
      ptManagementCache.keepaliveStatus = nextStatus
      ptManagementCache.keepaliveLoaded = true
      setKeepaliveStatus(nextStatus)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载 PT 保活状态失败") })
    } finally {
      if (showSpinner) setKeepaliveLoading(false)
    }
  }, [toast])

  useEffect(() => {
    void loadCatalog()
    void loadSyncConfig()
    void loadKeepaliveStatus()
  }, [loadCatalog, loadSyncConfig, loadKeepaliveStatus, refreshKey])

  return {
    sites,
    siteConfigDir,
    catalogLoading,
    syncConfig,
    syncLoading,
    lastReport,
    keepaliveStatus,
    keepaliveLoading,
    loadCatalog,
    loadSyncConfig,
    loadKeepaliveStatus,
    setLastReport,
  }
}
