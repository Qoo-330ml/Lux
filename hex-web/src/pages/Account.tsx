import { Suspense, lazy, useCallback, useEffect, useMemo, useRef, useState } from "react"
import { useSearchParams } from "react-router-dom"
import { TooltipProvider } from "@/components/ui/tooltip"
import { useToast } from "@/lib/toast"
import { apiFetch } from "@/lib/utils"
import {
  type ConfigData,
  type ConfigValue,
  type CookieEntry,
  type PluginInstance,
  getErrorMessage,
  isStoragePluginInstance,
  mergeDefaults,
  updateConfigByPath,
} from "@/lib/config"
import { useAutoSave } from "@/lib/autoSave"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import { defaultConfigLocal, sanitizeConfig } from "@/features/account/accountUtils"
import type { FileManagerTarget } from "@/pages/file-manager/fileManagerUtils"
import type { CookieType, EmbyUserAccount, EmbyUserGroup } from "./account/types"
import { isSlotActive } from "./account/cookieUtils"
import { useAccountCookies } from "./account/useAccountCookies"
import { AccountPoolToolbar, type StoragePoolTab } from "./account/AccountPoolToolbar"
import type { GuestFilter } from "./account/Account115Workspace"
import type { QrScanModalHandle } from "./account/QrScanModal"
import type { CredentialsDialogHandle } from "./account/CredentialsDialog"
import type { StoragePoolMeta, StoragePoolSectionHandle } from "./account/StoragePoolSection"

const Account115Workspace = lazy(() =>
  import("./account/Account115Workspace").then(m => ({ default: m.Account115Workspace })),
)
const StoragePoolSection = lazy(() => import("./account/StoragePoolSection"))
const QrScanModal = lazy(() => import("./account/QrScanModal"))
const CredentialsDialog = lazy(() => import("./account/CredentialsDialog"))
const TransferRouteSimulatorDrawer = lazy(() => import("./account/TransferRouteSimulatorDrawer"))
const FileManagerPage = lazy(() => import("@/pages/FileManager"))

function parsePoolTab(raw: string | null | undefined): StoragePoolTab {
  if (raw === "storages") return "storages"
  if (raw === "files") return "files"
  return "115"
}

export default function AccountPage({
  embedded = false,
  forcedTab,
  onRequestTabChange,
}: {
  embedded?: boolean
  forcedTab?: StoragePoolTab
  onRequestTabChange?: (next: StoragePoolTab) => void
} = {}) {
  const [config, setConfig] = useState<ConfigData>(defaultConfigLocal)
  const { toast } = useToast()
  const [loaded, setLoaded] = useState(false)
  const qrScanRef = useRef<QrScanModalHandle>(null)
  const credentialsRef = useRef<CredentialsDialogHandle>(null)
  const storagePoolRef = useRef<StoragePoolSectionHandle>(null)
  const [qrModalMounted, setQrModalMounted] = useState(false)
  const [credentialsMounted, setCredentialsMounted] = useState(false)
  const pendingQrOpenRef = useRef<Parameters<QrScanModalHandle["open"]>[0] | null>(null)
  const pendingCredentialsOpenRef = useRef<Parameters<CredentialsDialogHandle["open"]>[0] | null>(null)

  const bindQrScanRef = useCallback((handle: QrScanModalHandle | null) => {
    qrScanRef.current = handle
    if (handle && pendingQrOpenRef.current) {
      const pending = pendingQrOpenRef.current
      pendingQrOpenRef.current = null
      handle.open(pending)
    }
  }, [])

  const bindCredentialsRef = useCallback((handle: CredentialsDialogHandle | null) => {
    credentialsRef.current = handle
    if (handle && pendingCredentialsOpenRef.current) {
      const pending = pendingCredentialsOpenRef.current
      pendingCredentialsOpenRef.current = null
      handle.open(pending)
    }
  }, [])

  const [searchParams, setSearchParams] = useSearchParams()
  const [embyUsers, setEmbyUsers] = useState<EmbyUserAccount[]>([])
  const [embyGroups, setEmbyGroups] = useState<EmbyUserGroup[]>([])
  const [simulatorOpen, setSimulatorOpen] = useState(false)
  const [activePoolTab, setActivePoolTab] = useState<StoragePoolTab>(() => forcedTab ?? parsePoolTab(searchParams.get("tab")))
  const [fileTarget, setFileTarget] = useState<FileManagerTarget | null>(null)
  const [fileReturnTab, setFileReturnTab] = useState<"115" | "storages" | null>(null)
  const [guestFilter, setGuestFilter] = useState<GuestFilter>("all")

  const effectivePoolTab = forcedTab ?? activePoolTab

  useEffect(() => {
    if (forcedTab) {
      setActivePoolTab(forcedTab)
      if (forcedTab !== "files") {
        setFileReturnTab(null)
      }
      return
    }
    const paramTab = searchParams.get("tab")
    if (paramTab) {
      setActivePoolTab(parsePoolTab(paramTab))
    }
  }, [forcedTab, searchParams])

  const handlePoolTabChange = useCallback((next: StoragePoolTab) => {
    setActivePoolTab(next)
    if (next !== "files") {
      setFileReturnTab(null)
    }
    if (onRequestTabChange) {
      onRequestTabChange(next)
      return
    }
    setSearchParams(
      prev => {
        const nextParams = new URLSearchParams(prev)
        if (next === "115") nextParams.delete("tab")
        else nextParams.set("tab", next)
        return nextParams
      },
      { replace: true },
    )
  }, [onRequestTabChange, setSearchParams])

  const openAccountFiles = useCallback((target: FileManagerTarget, fromTab: "115" | "storages") => {
    setFileTarget({ ...target, source: target.source ?? "cloud", token: Date.now() })
    setFileReturnTab(fromTab)
    setActivePoolTab("files")
    if (onRequestTabChange) {
      onRequestTabChange("files")
      return
    }
    setSearchParams(
      prev => {
        const nextParams = new URLSearchParams(prev)
        nextParams.set("tab", "files")
        return nextParams
      },
      { replace: true },
    )
  }, [onRequestTabChange, setSearchParams])
  const [storageMeta, setStorageMeta] = useState<StoragePoolMeta>({
    availablePlugins: [],
    runningDrivers: 0,
    totalDrivers: 0,
    connectedCount: 0,
    loadingPlugins: true,
    testingAll: false,
  })

  const showMsg = useCallback((type: "success" | "error", text: string) => {
    toast({ text, variant: type })
  }, [toast])

  const handleCookieRemoved = useCallback((type: CookieType, index: number) => {
    credentialsRef.current?.onCookieRemoved(type, index)
  }, [])

  const {
    cookieAccountInfos,
    loadingCookieInfo,
    refreshingAll,
    signingInAll,
    signInResult,
    guestGroups,
    poolSummary,
    mainUsedApps,
    mainInfo,
    mainLoading,
    guestIssueCount,
    isGuestGroupIssue,
    hydrateAccountInfosFromConfig,
    fetchCookieAccountInfo,
    refreshAll115Accounts,
    handleSignInAll,
    handleCookieReady,
    addCookie,
    removeCookie,
    removeGuestGroup,
    updateCookie,
    renameGuestGroup,
    setGuestGroupPoolMode,
    addGuestPublicPoolGroup,
    removeGuestPublicPoolGroup,
    toggleGuestGroupCleanup,
    updateGuestGroupCleanupLow,
    updateGuestGroupCleanupHigh,
    addEmbyUserBinding,
    removeEmbyUserBinding,
    addGuestBoundGroup,
    removeGuestBoundGroup,
  } = useAccountCookies({
    config,
    setConfig,
    embyUsers,
    embyGroups,
    showMsg,
    onCookieRemoved: handleCookieRemoved,
  })

  const loadEmbyUsers = useCallback(() => {
    apiFetch("/api/users/emby").then(r => r.json()).then(data => {
      setEmbyUsers(data.data || [])
    }).catch(() => undefined)
    apiFetch("/api/users/emby/groups").then(r => r.json()).then(data => {
      setEmbyGroups(data.data || [])
    }).catch(() => undefined)
  }, [])

  useEffect(() => {
    let active = true
    apiFetch("/api/config")
      .then(async r => {
        const data = await r.json().catch(() => ({}))
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载存储池配置失败")
        return data
      })
      .then(data => {
        if (!active) return
        const merged = mergeDefaults(data.data)
        setConfig(merged)
        hydrateAccountInfosFromConfig(merged)
        setLoaded(true)
      })
      .catch(err => {
        if (active) showMsg("error", getErrorMessage(err, "加载存储池配置失败"))
      })
    loadEmbyUsers()
    return () => { active = false }
  }, [hydrateAccountInfosFromConfig, loadEmbyUsers, showMsg])

  const persistConfig = async (nextConfig: ConfigData) => {
    const res = await apiFetch("/api/config", {
      method: "PUT",
      body: JSON.stringify({ data: sanitizeConfig(nextConfig) }),
    })
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    if (data.reload_error) showMsg("error", `配置已保存，但热加载失败: ${data.reload_error}`)
  }

  const autoSaveStatus = useAutoSave(config, persistConfig, {
    enabled: loaded,
    onError: err => showMsg("error", getErrorMessage(err)),
  })

  const updateConfig = useCallback((path: string[], value: ConfigValue) => {
    setConfig(prev => updateConfigByPath(prev, path, value))
  }, [])

  const openQrReplace = useCallback((type: CookieType, index: number, usedApps?: string[], title?: string) => {
    const args = { type, index, usedApps, title }
    if (qrScanRef.current) {
      qrScanRef.current.open(args)
    } else {
      pendingQrOpenRef.current = args
      setQrModalMounted(true)
    }
  }, [])

  const openQrAppend = useCallback((type: CookieType, usedApps?: string[], title?: string, templateEntry?: CookieEntry) => {
    const args = { type, index: null, usedApps, title, templateEntry }
    if (qrScanRef.current) {
      qrScanRef.current.open(args)
    } else {
      pendingQrOpenRef.current = args
      setQrModalMounted(true)
    }
  }, [])

  const openCredentials = useCallback((type: CookieType, index: number, expandedIndex?: number) => {
    const args = { type, index, expandedIndex }
    if (credentialsRef.current) {
      credentialsRef.current.open(args)
    } else {
      pendingCredentialsOpenRef.current = args
      setCredentialsMounted(true)
    }
    const list = config.cookies[type]
    const activeIdx = type === "main_cookies"
      ? list.findIndex(isSlotActive)
      : index
    if (activeIdx >= 0) {
      void fetchCookieAccountInfo(type, activeIdx, false)
    }
  }, [config.cookies, fetchCookieAccountInfo])

  const updatePluginInstances = useCallback((nextStorageInstances: PluginInstance[]) => {
    setConfig(prev => {
      const preservedOther = (prev.plugins?.instances ?? []).filter(inst => !isStoragePluginInstance(inst))
      return {
        ...prev,
        plugins: {
          ...prev.plugins,
          instances: [...preservedOther, ...nextStorageInstances],
        },
      }
    })
  }, [])

  const storagePluginInstances = useMemo(
    () => (config.plugins?.instances ?? []).filter(isStoragePluginInstance),
    [config.plugins?.instances],
  )

  const pluginCount = useMemo(() => {
    return storagePluginInstances.filter(inst => {
      if (!inst.enabled || !inst.name.trim()) return false
      if (inst.type === "webdav" || inst.type === "openlist") return Boolean(inst.base_url?.trim())
      return true
    }).length
  }, [storagePluginInstances])

  if (!loaded) {
    return (
      <div className="animate-pulse space-y-4">
        <div className="h-7 w-44 rounded-lg bg-muted" />
        <div className="h-[360px] rounded-2xl border border-border bg-card" />
      </div>
    )
  }

  const mainOnlineCount = config.cookies.main_cookies.filter(isSlotActive).length

  const handleMainAddAndScan = () => {
    const emptyIdx = config.cookies.main_cookies.findIndex(c => !c.cookie?.trim())
    if (emptyIdx >= 0) {
      openQrReplace("main_cookies", emptyIdx, mainUsedApps, "为管理员主账号扫码添加 Cookie")
    } else {
      openQrAppend("main_cookies", mainUsedApps, "为管理员主账号新增终端 Cookie")
    }
  }

  return (
    <TooltipProvider>
      <div className="space-y-4">
        {/* Page Header (Standalone only) */}
        {!embedded && (
          <header className="flex flex-wrap items-end justify-between gap-3">
            <div className="min-w-0">
              <h1 className="hg-page-title">存储与文件</h1>
              <p className="mt-1 text-[13px] text-muted-foreground">
                115 主驱与多端号池、通用网盘驱动插件与文件管理
              </p>
            </div>
            <AutoSaveStatus status={autoSaveStatus} />
          </header>
        )}

        <AccountPoolToolbar
          embedded={embedded}
          hideTabs={Boolean(forcedTab)}
          autoSaveStatus={autoSaveStatus}
          activePoolTab={effectivePoolTab}
          onTabChange={handlePoolTabChange}
          active115AccountCount={poolSummary.activeAccountCount}
          pluginCount={pluginCount}
          mainOnlineCount={mainOnlineCount}
          mainTotalCount={config.cookies.main_cookies.length}
          guestGroupCount={guestGroups.length}
          playableVipGuestCount={poolSummary.playableVipGuestCount}
          ineligibleGuestCount={poolSummary.ineligibleGuestCount}
          onlineSlotCount={poolSummary.onlineSlotCount}
          totalSlotCount={poolSummary.totalSlotCount}
          refreshingAll={refreshingAll}
          signingInAll={signingInAll}
          storageMeta={storageMeta}
          storageInstanceCount={storagePluginInstances.length}
          onOpenSimulator={() => setSimulatorOpen(true)}
          onRefreshAll115={() => void refreshAll115Accounts()}
          onSignInAll={() => void handleSignInAll()}
          onAddGuestCookie={() => {
            addCookie("guest_cookies")
            setGuestFilter("all")
            showMsg("success", "已添加新访客小号，可直接扫码或粘贴 Cookie")
          }}
          onTestAllStorages={() => void storagePoolRef.current?.testAll()}
          onAddStorageInstance={pluginId => storagePoolRef.current?.addInstance(pluginId)}
        />

        {effectivePoolTab === "115" ? (
          <Suspense
            fallback={
              <div className="animate-pulse space-y-4">
                <div className="h-[340px] rounded-2xl border border-border bg-card" />
              </div>
            }
          >
            <Account115Workspace
              cookies={config.cookies}
              cookieAccountInfos={cookieAccountInfos}
              loadingCookieInfo={loadingCookieInfo}
              embyUsers={embyUsers}
              embyGroups={embyGroups}
              guestGroups={guestGroups}
              guestFilter={guestFilter}
              guestIssueCount={guestIssueCount}
              isGuestGroupIssue={isGuestGroupIssue}
              poolSummary={poolSummary}
              mainInfo={mainInfo}
              mainLoading={mainLoading}
              signingInAll={signingInAll}
              signInResult={signInResult}
              onGuestFilterChange={setGuestFilter}
              onUpdateConfig={updateConfig}
              onRenameMainPrimary={name => updateCookie("main_cookies", 0, "name", name)}
              onRefreshMainInfo={() => {
                const idx = config.cookies.main_cookies.findIndex(isSlotActive)
                void fetchCookieAccountInfo("main_cookies", idx >= 0 ? idx : 0, true)
              }}
              onMainAddAndScan={handleMainAddAndScan}
              onAddMainCookie={() => addCookie("main_cookies")}
              onAddGuestCookie={() => addCookie("guest_cookies")}
              onOpenCredentials={openCredentials}
              onRenameGuestGroup={renameGuestGroup}
              onSetGuestPoolMode={setGuestGroupPoolMode}
              onAddGuestPublicPoolGroup={addGuestPublicPoolGroup}
              onRemoveGuestPublicPoolGroup={removeGuestPublicPoolGroup}
              onRefreshGuestInfo={idx => void fetchCookieAccountInfo("guest_cookies", idx, true)}
              onGuestQrScanReplace={idx => openQrReplace("guest_cookies", idx, [], "扫码添加访客小号 Cookie")}
              onRemoveGuestGroup={removeGuestGroup}
              onAddEmbyUserBinding={addEmbyUserBinding}
              onRemoveEmbyUserBinding={removeEmbyUserBinding}
              onAddEmbyGroupBinding={addGuestBoundGroup}
              onRemoveEmbyGroupBinding={removeGuestBoundGroup}
              onSignInAll={() => void handleSignInAll()}
              onOpenAccountFiles={target => openAccountFiles(target, "115")}
            />
          </Suspense>
        ) : effectivePoolTab === "storages" ? (
          <Suspense
            fallback={
              <div className="animate-pulse space-y-4">
                <div className="h-[340px] rounded-2xl border border-border bg-card" />
              </div>
            }
          >
            <StoragePoolSection
              ref={storagePoolRef}
              instances={storagePluginInstances}
              embyUsers={embyUsers}
              onChange={updatePluginInstances}
              onNotify={showMsg}
              onMetaChange={setStorageMeta}
              onOpenInstanceFiles={target => openAccountFiles(target, "storages")}
            />
          </Suspense>
        ) : (
          <Suspense
            fallback={
              <div className="animate-pulse space-y-4">
                <div className="h-10 w-64 rounded-xl bg-muted" />
                <div className="h-[340px] rounded-2xl border border-border bg-card" />
              </div>
            }
          >
            <FileManagerPage
              embedded
              initialTarget={fileTarget}
              onBackToPool={fileReturnTab ? () => handlePoolTabChange(fileReturnTab) : undefined}
              backLabel={fileReturnTab === "storages" ? "返回网盘插件" : "返回 115 号池"}
            />
          </Suspense>
        )}

        {qrModalMounted && (
          <Suspense fallback={null}>
            <QrScanModal ref={bindQrScanRef} onCookieReady={handleCookieReady} />
          </Suspense>
        )}
        {simulatorOpen && (
          <Suspense fallback={null}>
            <TransferRouteSimulatorDrawer
              open={simulatorOpen}
              onClose={() => setSimulatorOpen(false)}
              cookies={config.cookies}
              guestGroups={guestGroups}
              cookieAccountInfos={cookieAccountInfos}
              embyUsers={embyUsers}
              embyGroups={embyGroups}
            />
          </Suspense>
        )}
        {credentialsMounted && (
          <Suspense fallback={null}>
            <CredentialsDialog
              ref={bindCredentialsRef}
              cookies={config.cookies}
              cookieAccountInfos={cookieAccountInfos}
              loadingCookieInfo={loadingCookieInfo}
              onFetchInfo={fetchCookieAccountInfo}
              onUpdateCookie={updateCookie}
              onAddCookie={addCookie}
              onRemoveCookie={removeCookie}
              onScanReplace={openQrReplace}
              onScanAppend={openQrAppend}
              onGuestCleanupToggle={toggleGuestGroupCleanup}
              onGuestCleanupLowChange={updateGuestGroupCleanupLow}
              onGuestCleanupHighChange={updateGuestGroupCleanupHigh}
            />
          </Suspense>
        )}
      </div>
    </TooltipProvider>
  )
}
