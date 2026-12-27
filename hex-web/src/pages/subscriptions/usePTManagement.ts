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

export function usePTManagement(refreshKey = 0): PTManagementState {
  const { toast } = useToast()
  const [catalogLoading, setCatalogLoading] = useState(true)
  const [sites, setSites] = useState<PTSiteCatalogItem[]>([])
  const [siteConfigDir, setSiteConfigDir] = useState("data/site-configs")

  const [syncLoading, setSyncLoading] = useState(true)
  const [syncConfig, setSyncConfig] = useState<PTCookieSyncConfigView | null>(null)
  const [lastReport, setLastReport] = useState<PTCookieSyncReport | null>(null)

  const [keepaliveLoading, setKeepaliveLoading] = useState(true)
  const [keepaliveStatus, setKeepaliveStatus] = useState<PTKeepaliveStatusPayload | null>(null)

  const loadCatalog = useCallback(async () => {
    setCatalogLoading(true)
    try {
      const res = await apiFetch("/api/pt/sites/catalog")
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `加载 PT 站点目录失败 (HTTP ${res.status})`)
      }
      setSites(json.sites || [])
      if (json.site_config_dir) {
        setSiteConfigDir(json.site_config_dir)
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载 PT 站点目录失败") })
    } finally {
      setCatalogLoading(false)
    }
  }, [toast])

  const loadSyncConfig = useCallback(async () => {
    setSyncLoading(true)
    try {
      const res = await apiFetch("/api/pt/cookie-sync/config")
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `加载 PT 策略配置失败 (HTTP ${res.status})`)
      }
      const data = json.data as PTCookieSyncConfigView
      setSyncConfig(data)
      if (data?.last_sync) {
        setLastReport(data.last_sync)
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载 PT 策略配置失败") })
    } finally {
      setSyncLoading(false)
    }
  }, [toast])

  const loadKeepaliveStatus = useCallback(async () => {
    setKeepaliveLoading(true)
    try {
      const res = await apiFetch("/api/pt/keepalive/status")
      const json = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(json.error || `加载 PT 保活状态失败 (HTTP ${res.status})`)
      }
      setKeepaliveStatus((json.data as PTKeepaliveStatusPayload) || null)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载 PT 保活状态失败") })
    } finally {
      setKeepaliveLoading(false)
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
