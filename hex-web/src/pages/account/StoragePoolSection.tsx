import { useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState, type Ref } from "react"
import { Cloud } from "lucide-react"
import PluginActionModal from "@/components/PluginActionModal"
import PluginAuthModal from "@/components/PluginAuthModal"
import PluginSandboxFrame from "@/components/PluginSandboxFrame"
import { Dialog, DialogContent } from "@/components/ui/dialog"
import {
  defaultPluginHostPolicy,
  getErrorMessage,
  normalizePluginType,
  type PluginActionSpec,
  type PluginDescriptor,
  type PluginHostPolicy,
  type PluginInstance,
  type PluginManifest,
} from "@/lib/config"
import { apiFetch } from "@/lib/utils"
import {
  buildPluginActionCacheKey,
  getCachedPluginAction,
  isCacheableReadAction,
  setCachedPluginAction,
} from "@/lib/pluginActionCache"
import StorageActionResultDialog from "./StorageActionResultDialog"
import StorageInstanceCard from "./StorageInstanceCard"
import StorageInstanceDrawer from "./StorageInstanceDrawer"
import StoragePoolSidebar from "./StoragePoolSidebar"
import {
  applyAuthResult,
  buildAuthStartParams,
  collectManifestDefaultFields,
  isInstanceUnconfigured,
  STANDARD_INSTANCE_KEYS,
  type StorageActionResultModalState,
  type StorageDrawerState,
  type StoragePendingAction,
  type StoragePendingAuth,
  type StoragePoolMeta,
  type StoragePoolSectionHandle,
  type StorageSandboxTarget,
  type StorageTestResult,
} from "./storagePoolUtils"
import type { EmbyUserAccount } from "./types"
import type { FileManagerTarget } from "@/pages/file-manager/fileManagerUtils"

export type { StoragePoolMeta, StoragePoolSectionHandle }

interface StoragePoolSectionProps {
  instances: PluginInstance[]
  embyUsers: EmbyUserAccount[]
  onChange: (next: PluginInstance[]) => void
  onNotify: (type: "success" | "error", text: string) => void
  onMetaChange?: (meta: StoragePoolMeta) => void
  onOpenInstanceFiles?: (target: FileManagerTarget) => void
  ref?: Ref<StoragePoolSectionHandle>
}

let cachedStorageDescriptors: PluginDescriptor[] = []
let storageDescriptorsLoaded = false

export default function StoragePoolSection({
  instances,
  embyUsers,
  onChange,
  onNotify,
  onMetaChange,
  onOpenInstanceFiles,
  ref,
}: StoragePoolSectionProps) {
  const [descriptors, setDescriptors] = useState<PluginDescriptor[]>(() => cachedStorageDescriptors)
  const [loadingPlugins, setLoadingPlugins] = useState(() => !storageDescriptorsLoaded)
  const [testingIndex, setTestingIndex] = useState<number | null>(null)
  const [testingAll, setTestingAll] = useState(false)
  const [runningActionKey, setRunningActionKey] = useState<string | null>(null)
  const [testResults, setTestResults] = useState<Record<number, StorageTestResult>>({})
  const [filterType, setFilterType] = useState<string>("all")
  const [bindMenuIndex, setBindMenuIndex] = useState<number | null>(null)
  const [drawerState, setDrawerState] = useState<StorageDrawerState | null>(null)
  const [pendingAction, setPendingAction] = useState<StoragePendingAction | null>(null)
  const [actionResultModal, setActionResultModal] = useState<StorageActionResultModalState | null>(null)
  const [pendingAuth, setPendingAuth] = useState<StoragePendingAuth | null>(null)
  const [sandboxTarget, setSandboxTarget] = useState<StorageSandboxTarget | null>(null)
  const popoverContainerRef = useRef<HTMLDivElement>(null)

  useEffect(() => {
    let active = true
    ;(async () => {
      try {
        const res = await apiFetch("/api/plugins?category=storage")
        const data = await res.json().catch(() => ({}))
        if (!res.ok) {
          throw new Error(data.error || `加载存储插件列表失败 (HTTP ${res.status})`)
        }
        if (active && Array.isArray(data.plugins)) {
          cachedStorageDescriptors = data.plugins
          storageDescriptorsLoaded = true
          setDescriptors(data.plugins)
        }
      } catch (err: unknown) {
        if (active) {
          onNotify("error", getErrorMessage(err, "加载存储插件列表失败"))
        }
      } finally {
        if (active) setLoadingPlugins(false)
      }
    })()
    return () => {
      active = false
    }
  }, [onNotify])

  useEffect(() => {
    if (bindMenuIndex === null) return
    const handleOutside = (e: MouseEvent) => {
      if (popoverContainerRef.current && !popoverContainerRef.current.contains(e.target as Node)) {
        setBindMenuIndex(null)
      }
    }
    document.addEventListener("mousedown", handleOutside)
    return () => document.removeEventListener("mousedown", handleOutside)
  }, [bindMenuIndex])

  useEffect(() => {
    if (!drawerState) return
    const handleKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setDrawerState(null)
    }
    window.addEventListener("keydown", handleKey)
    return () => window.removeEventListener("keydown", handleKey)
  }, [drawerState])

  const manifestMap = useMemo(() => {
    const map: Record<string, PluginManifest> = {}
    for (const d of descriptors) {
      if (d?.id && d.manifest) {
        map[normalizePluginType(d.id)] = d.manifest
      }
    }
    return map
  }, [descriptors])

  const descriptorMap = useMemo(() => {
    const map: Record<string, PluginDescriptor> = {}
    for (const d of descriptors) {
      if (d?.id) map[normalizePluginType(d.id)] = d
    }
    return map
  }, [descriptors])

  const availablePlugins = useMemo(() => {
    const ordered: PluginManifest[] = []
    const seen = new Set<string>()
    for (const d of descriptors) {
      const id = normalizePluginType(d.id)
      if (!id || id === "115" || seen.has(id) || !d.manifest) continue
      seen.add(id)
      ordered.push(d.manifest)
    }
    return ordered
  }, [descriptors])

  const runningDrivers = useMemo(
    () => availablePlugins.filter(plug => descriptorMap[plug.id]?.running).length,
    [availablePlugins, descriptorMap],
  )

  const connectedCount = useMemo(
    () => instances.filter((inst, idx) => inst.enabled && testResults[idx]?.ok).length,
    [instances, testResults],
  )

  useEffect(() => {
    onMetaChange?.({
      availablePlugins,
      runningDrivers,
      totalDrivers: availablePlugins.length,
      connectedCount,
      loadingPlugins,
      testingAll,
    })
  }, [availablePlugins, runningDrivers, connectedCount, loadingPlugins, testingAll, onMetaChange])

  const addInstance = useCallback((pluginID: string) => {
    const normType = normalizePluginType(pluginID) || "webdav"
    const manifest = manifestMap[normType]
    const sameTypeCount = instances.filter(item => normalizePluginType(item.type) === normType).length + 1
    const baseName = `${normType}-${sameTypeCount}`

    const extra: Record<string, unknown> = {}
    const next: PluginInstance = {
      id: `${normType}-${baseName}-${Date.now().toString(36).slice(-4)}`,
      name: baseName,
      category: "storage",
      type: normType,
      enabled: true,
      base_url: "",
      root_path: "/",
      username: "",
      password: "",
      token: "",
      stream_mode: "auto",
      insecure_tls: false,
      use_proxy: false,
      extra,
      host_policy: {
        ...defaultPluginHostPolicy,
        qps: manifest?.default_policy?.api_qps ?? 0,
        download_qps: manifest?.default_policy?.download_qps ?? 0,
        max_concurrent: manifest?.default_policy?.max_concurrent ?? 0,
      },
    }

    for (const field of collectManifestDefaultFields(manifest)) {
      if (field.default === undefined) continue
      if (STANDARD_INSTANCE_KEYS.has(field.key)) {
        ;(next as unknown as Record<string, unknown>)[field.key] = field.default
      } else {
        extra[field.key] = field.default
      }
    }

    const nextIndex = instances.length
    onChange([...instances, next])
    setFilterType("all")
    setDrawerState({ index: nextIndex, subTab: "config" })
  }, [instances, manifestMap, onChange])

  const updateInstance = useCallback((index: number, updater: (cur: PluginInstance) => PluginInstance) => {
    onChange(instances.map((item, idx) => (idx === index ? updater(item) : item)))
    setTestResults(prev => {
      if (!(index in prev)) return prev
      const copy = { ...prev }
      delete copy[index]
      return copy
    })
  }, [instances, onChange])

  const updateField = (index: number, key: string, value: unknown) => {
    updateInstance(index, cur => {
      if (key === "name" || key === "enabled" || key === "id" || key === "type" || STANDARD_INSTANCE_KEYS.has(key)) {
        return { ...cur, [key]: value }
      }
      return {
        ...cur,
        extra: { ...(cur.extra ?? {}), [key]: value },
      }
    })
  }

  const updatePolicy = <K extends keyof PluginHostPolicy>(index: number, key: K, value: PluginHostPolicy[K]) => {
    updateInstance(index, cur => ({
      ...cur,
      host_policy: {
        ...defaultPluginHostPolicy,
        ...(cur.host_policy ?? {}),
        [key]: value,
      },
    }))
  }

  const addEmbyBinding = (index: number, userID: string) => {
    const user = embyUsers.find(u => u.emby_user_id === userID)
    if (!user) return
    updateInstance(index, cur => {
      const existing = cur.host_policy?.bound_emby_users ?? []
      if (existing.some(u => u.id === user.emby_user_id)) return cur
      return {
        ...cur,
        host_policy: {
          ...defaultPluginHostPolicy,
          ...(cur.host_policy ?? {}),
          bound_emby_users: [
            ...existing,
            { id: user.emby_user_id, name: user.display_name || user.emby_user_name || user.emby_user_id },
          ],
        },
      }
    })
  }

  const removeEmbyBinding = (index: number, userID: string) => {
    updateInstance(index, cur => ({
      ...cur,
      host_policy: {
        ...defaultPluginHostPolicy,
        ...(cur.host_policy ?? {}),
        bound_emby_users: (cur.host_policy?.bound_emby_users ?? []).filter(u => u.id !== userID),
      },
    }))
  }

  const removeInstance = (index: number) => {
    onChange(instances.filter((_, idx) => idx !== index))
    setTestResults({})
    setDrawerState(prev => {
      if (!prev) return null
      if (prev.index === index) return null
      if (prev.index > index) return { ...prev, index: prev.index - 1 }
      return prev
    })
  }

  const testInstance = useCallback(async (index: number, silent = false): Promise<boolean> => {
    const inst = instances[index]
    if (!inst) return false
    const pType = normalizePluginType(inst.type) || "webdav"
    if ((pType === "webdav" || pType === "openlist") && !(inst.base_url ?? "").trim()) {
      const msg = "请先填写服务地址 Base URL"
      setTestResults(prev => ({ ...prev, [index]: { ok: false, message: msg } }))
      if (!silent) onNotify("error", msg)
      return false
    }
    setTestingIndex(index)
    try {
      const res = await apiFetch(`/api/plugins/${encodeURIComponent(pType)}/instances/test`, {
        method: "POST",
        body: JSON.stringify(inst),
      })
      const data = await res.json()
      if (!res.ok) {
        throw new Error(data.error || "连接测试失败")
      }
      const msg = `连接成功 · 根目录共 ${data.root_entries ?? 0} 项`
      setTestResults(prev => ({ ...prev, [index]: { ok: true, message: msg } }))
      if (!silent) onNotify("success", `${inst.name || pType} ${msg}`)
      return true
    } catch (err: unknown) {
      const msg = getErrorMessage(err, "连接测试失败")
      setTestResults(prev => ({ ...prev, [index]: { ok: false, message: msg } }))
      if (!silent) onNotify("error", msg)
      return false
    } finally {
      setTestingIndex(null)
    }
  }, [instances, onNotify])

  const testAll = useCallback(async () => {
    const enabledIndices = instances
      .map((inst, idx) => ({ inst, idx }))
      .filter(({ inst }) => inst.enabled)
      .map(({ idx }) => idx)

    if (enabledIndices.length === 0) {
      onNotify("error", "暂无已启用的网盘插件实例可测试")
      return
    }

    setTestingAll(true)
    let okCount = 0
    try {
      for (const idx of enabledIndices) {
        const ok = await testInstance(idx, true)
        if (ok) okCount += 1
      }
      onNotify(
        okCount === enabledIndices.length ? "success" : "error",
        `批量测试完成：${okCount}/${enabledIndices.length} 个启用实例连通`,
      )
    } finally {
      setTestingAll(false)
    }
  }, [instances, onNotify, testInstance])

  useImperativeHandle(ref, () => ({
    addInstance,
    testAll,
  }), [addInstance, testAll])

  const executeActionRequest = async (inst: PluginInstance, action: PluginActionSpec, params: Record<string, unknown>) => {
    const pType = normalizePluginType(inst.type)
    const instId = inst.id || inst.name
    const key = `${inst.id}:${action.id}`
    const cacheable = isCacheableReadAction(action.id) && Object.keys(params).length === 0
    const cacheKey = buildPluginActionCacheKey(pType, instId, action.id)
    let showedCached = false

    if (cacheable) {
      const cached = getCachedPluginAction(pType, instId, action.id)
      if (cached && Object.keys(cached.data).length > 0) {
        showedCached = true
        setActionResultModal({
          title: action.title,
          instanceName: inst.name || pType,
          message: cached.message || "已显示缓存结果",
          data: cached.data,
          cacheKey,
          fromCache: true,
          refreshing: true,
        })
      }
    }

    setRunningActionKey(key)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(pType)}/instances/${encodeURIComponent(instId)}/actions/${encodeURIComponent(action.id)}`,
        { method: "POST", body: JSON.stringify({ params }) },
      )
      const data = await res.json()
      if (!res.ok) {
        throw new Error(data.error || `${action.title} 执行失败`)
      }
      const msg = data.message || `${action.title} 执行完成`
      if (!showedCached) {
        onNotify("success", msg)
      }
      setPendingAction(null)
      if (data.data && typeof data.data === "object" && !Array.isArray(data.data) && Object.keys(data.data as Record<string, unknown>).length > 0) {
        const payload = data.data as Record<string, unknown>
        if (cacheable) {
          setCachedPluginAction(pType, instId, action.id, payload, msg)
        }
        const nextModal: StorageActionResultModalState = {
          title: action.title,
          instanceName: inst.name || pType,
          message: msg,
          data: payload,
          cacheKey,
          fromCache: false,
          refreshing: false,
        }
        if (showedCached) {
          setActionResultModal(prev => (prev && prev.cacheKey === cacheKey ? nextModal : prev))
        } else {
          setActionResultModal(nextModal)
        }
      } else if (showedCached) {
        setActionResultModal(prev =>
          prev && prev.cacheKey === cacheKey
            ? { ...prev, message: msg, fromCache: false, refreshing: false, refreshError: undefined }
            : prev,
        )
      }
    } catch (err: unknown) {
      const errMsg = getErrorMessage(err, `${action.title} 执行失败`)
      if (showedCached) {
        setActionResultModal(prev =>
          prev && prev.cacheKey === cacheKey
            ? { ...prev, refreshing: false, refreshError: errMsg }
            : prev,
        )
      } else {
        onNotify("error", errMsg)
      }
    } finally {
      setRunningActionKey(null)
    }
  }

  const runAction = async (inst: PluginInstance, action: PluginActionSpec) => {
    if ((action.input_schema?.fields?.length ?? 0) > 0) {
      setPendingAction({ inst, action })
      return
    }
    await executeActionRequest(inst, action, {})
  }

  const applyAuthResultToInstance = (index: number, result: Record<string, unknown>) => {
    updateInstance(index, cur => applyAuthResult(cur, result))
    onNotify("success", "插件认证凭证已自动回填，已加入自动保存队列")
  }

  const presentTypes = useMemo(() => {
    const seen = new Map<string, { id: string; label: string; count: number }>()
    for (const inst of instances) {
      const pType = normalizePluginType(inst.type) || "webdav"
      const cur = seen.get(pType)
      if (cur) {
        cur.count += 1
      } else {
        seen.set(pType, {
          id: pType,
          label: manifestMap[pType]?.display_name || pType.toUpperCase(),
          count: 1,
        })
      }
    }
    return Array.from(seen.values())
  }, [instances, manifestMap])

  const filteredInstances = useMemo(() => {
    return instances
      .map((inst, index) => ({ inst, index }))
      .filter(({ inst, index }) => {
        if (filterType === "all") return true
        if (filterType === "issue") {
          const pType = normalizePluginType(inst.type) || "webdav"
          return !inst.enabled || isInstanceUnconfigured(inst, pType) || Boolean(testResults[index] && !testResults[index].ok)
        }
        return (normalizePluginType(inst.type) || "webdav") === filterType
      })
  }, [instances, filterType, testResults])

  const drawerInst = drawerState ? instances[drawerState.index] : null
  const drawerType = drawerInst ? (normalizePluginType(drawerInst.type) || "webdav") : "webdav"

  return (
    <div className="grid grid-cols-1 items-start gap-4 xl:grid-cols-[minmax(0,1fr)_328px]">
      {/* Left Main Column: Instance Cards */}
      <div className="min-w-0 space-y-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="text-[13.5px] font-bold text-foreground">已配置网盘插件实例</h3>
            <div className="flex flex-wrap items-center gap-1">
              <button
                type="button"
                onClick={() => setFilterType("all")}
                className={`h-6 rounded-full border px-2.5 text-[11.5px] font-medium transition-colors ${
                  filterType === "all"
                    ? "border-primary/30 bg-primary/10 font-semibold text-primary"
                    : "border-transparent text-muted-foreground hover:bg-muted/60 hover:text-foreground"
                }`}
              >
                全部 ({instances.length})
              </button>
              {presentTypes.map(item => (
                <button
                  key={item.id}
                  type="button"
                  onClick={() => setFilterType(item.id)}
                  className={`h-6 rounded-full border px-2.5 text-[11.5px] font-medium transition-colors ${
                    filterType === item.id
                      ? "border-primary/30 bg-primary/10 font-semibold text-primary"
                      : "border-transparent text-muted-foreground hover:bg-muted/60 hover:text-foreground"
                  }`}
                >
                  {item.label} ({item.count})
                </button>
              ))}
              <button
                type="button"
                onClick={() => setFilterType("issue")}
                className={`h-6 rounded-full border px-2.5 text-[11.5px] font-medium transition-colors ${
                  filterType === "issue"
                    ? "border-primary/30 bg-primary/10 font-semibold text-primary"
                    : "border-transparent text-muted-foreground hover:bg-muted/60 hover:text-foreground"
                }`}
              >
                待处理 / 禁用
              </button>
            </div>
          </div>
          <span className="text-[11px] text-muted-foreground">点击卡片进入文件夹，点「⚙」编辑参数与宿主限流</span>
        </div>

        {instances.length === 0 ? (
          <div className="hg-inset-group space-y-2.5 px-6 py-10 text-center">
            <Cloud className="mx-auto h-7 w-7 text-muted-foreground/70" />
            <div className="space-y-1">
              <p className="text-sm font-medium text-foreground">暂未配置外部网盘插件实例</p>
              <p className="text-xs text-muted-foreground">
                从右上角「添加存储实例」或右侧「已加载存储驱动」一键创建，支持动态 Schema 与统一流控 / 用户绑定
              </p>
            </div>
          </div>
        ) : filteredInstances.length === 0 ? (
          <div className="hg-inset-group px-4 py-8 text-center text-xs text-muted-foreground">
            当前筛选下没有网盘插件实例
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-2.5 md:grid-cols-2">
            {filteredInstances.map(({ inst, index }) => {
              const pType = normalizePluginType(inst.type) || "webdav"
              return (
                <StorageInstanceCard
                  key={inst.id || index}
                  inst={inst}
                  index={index}
                  manifest={manifestMap[pType]}
                  descriptor={descriptorMap[pType]}
                  testResult={testResults[index]}
                  isTesting={testingIndex === index}
                  runningActionKey={runningActionKey}
                  embyUsers={embyUsers}
                  bindMenuOpen={bindMenuIndex === index}
                  popoverContainerRef={popoverContainerRef}
                  onOpenDrawer={subTab => setDrawerState({ index, subTab })}
                  onOpenFiles={
                    onOpenInstanceFiles
                      ? () => {
                          const instName = inst.name.trim()
                          if (!instName) return
                          onOpenInstanceFiles({
                            source: "cloud",
                            driverName: `storage:${instName}`,
                            storageType: pType,
                            name: instName,
                          })
                        }
                      : undefined
                  }
                  onTest={() => void testInstance(index)}
                  onToggleEnabled={v => updateField(index, "enabled", v)}
                  onRemove={() => removeInstance(index)}
                  onToggleLoadBalance={v => updatePolicy(index, "load_balance_enabled", v)}
                  onAddEmbyBinding={userID => addEmbyBinding(index, userID)}
                  onRemoveEmbyBinding={userID => removeEmbyBinding(index, userID)}
                  onToggleBindMenu={() => setBindMenuIndex(prev => (prev === index ? null : index))}
                  onCloseBindMenu={() => setBindMenuIndex(null)}
                  onOpenSandbox={setSandboxTarget}
                  onStartAuth={(pluginId, flow) => setPendingAuth({ index, pluginId, flow })}
                  onRunAction={(targetInst, action) => void runAction(targetInst, action)}
                />
              )
            })}
          </div>
        )}
      </div>

      {/* Right Sticky Rail */}
      <StoragePoolSidebar
        instances={instances}
        availablePlugins={availablePlugins}
        descriptorMap={descriptorMap}
        loadingPlugins={loadingPlugins}
        connectedCount={connectedCount}
        runningDrivers={runningDrivers}
        onAddInstance={addInstance}
      />

      {/* Slide-over Configuration Drawer */}
      {drawerState && drawerInst && (
        <StorageInstanceDrawer
          drawerState={drawerState}
          instance={drawerInst}
          manifest={manifestMap[drawerType]}
          descriptor={descriptorMap[drawerType]}
          availablePlugins={availablePlugins}
          embyUsers={embyUsers}
          testResult={testResults[drawerState.index]}
          isTesting={testingIndex === drawerState.index}
          runningActionKey={runningActionKey}
          onClose={() => setDrawerState(null)}
          onChangeSubTab={subTab => setDrawerState(prev => (prev ? { ...prev, subTab } : null))}
          onUpdateField={(key, value) => updateField(drawerState.index, key, value)}
          onUpdateInstance={updater => updateInstance(drawerState.index, updater)}
          onUpdatePolicy={(key, value) => updatePolicy(drawerState.index, key, value)}
          onAddEmbyBinding={userID => addEmbyBinding(drawerState.index, userID)}
          onRemoveEmbyBinding={userID => removeEmbyBinding(drawerState.index, userID)}
          onRemove={() => removeInstance(drawerState.index)}
          onTest={() => void testInstance(drawerState.index)}
          onOpenSandbox={setSandboxTarget}
          onStartAuth={(pluginId, flow) => setPendingAuth({ index: drawerState.index, pluginId, flow })}
          onRunAction={(targetInst, action) => void runAction(targetInst, action)}
        />
      )}

      <PluginActionModal
        open={Boolean(pendingAction)}
        pluginId={pendingAction ? (normalizePluginType(pendingAction.inst.type) || pendingAction.inst.type) : ""}
        instanceName={pendingAction?.inst.name || ""}
        action={pendingAction?.action || null}
        running={Boolean(pendingAction && runningActionKey === `${pendingAction.inst.id}:${pendingAction.action.id}`)}
        onClose={() => setPendingAction(null)}
        onSubmit={params => {
          if (pendingAction) {
            void executeActionRequest(pendingAction.inst, pendingAction.action, params)
          }
        }}
      />

      <PluginAuthModal
        open={Boolean(pendingAuth)}
        pluginId={pendingAuth?.pluginId || ""}
        flow={pendingAuth?.flow || null}
        startParams={pendingAuth ? buildAuthStartParams(instances[pendingAuth.index]) : undefined}
        onClose={() => setPendingAuth(null)}
        onCompleted={result => {
          if (pendingAuth) {
            applyAuthResultToInstance(pendingAuth.index, result)
          }
        }}
      />

      <StorageActionResultDialog
        result={actionResultModal}
        onClose={() => setActionResultModal(null)}
        onNotify={onNotify}
      />

      <Dialog open={Boolean(sandboxTarget)} onOpenChange={open => { if (!open) setSandboxTarget(null) }}>
        <DialogContent hideClose className="max-w-4xl overflow-hidden border-0 bg-transparent p-0 shadow-none">
          {sandboxTarget && (
            <PluginSandboxFrame
              pluginId={sandboxTarget.pluginId}
              instanceId={sandboxTarget.instanceId}
              manifest={sandboxTarget.manifest}
              title={sandboxTarget.title}
              onClose={() => setSandboxTarget(null)}
            />
          )}
        </DialogContent>
      </Dialog>
    </div>
  )
}
