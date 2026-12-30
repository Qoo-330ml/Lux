import { type ReactNode, useCallback, useEffect, useState } from "react"
import { useNavigate } from "react-router-dom"
import { Activity, Plus, RefreshCw } from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import PluginSandboxFrame from "@/components/PluginSandboxFrame"
import { Button } from "@/components/ui/button"
import { Dialog, DialogContent } from "@/components/ui/dialog"
import { DownloaderEditDialog, DownloaderPickerDialog } from "./DownloaderEditDialog"
import { DownloaderInstancesCard, DownloaderLandingHealthCard } from "./DownloaderInstancesCard"
import {
  buildDownloaderPayload,
  defaultFormForPlugin,
  type DownloaderFormState,
} from "./downloaderPanelUtils"
import type {
  DownloaderPathDetectResult,
  DownloaderStatus,
  LandingCheckResult,
  PluginDescriptor,
  PluginInstance,
  PTPollReport,
} from "./types"

type Props = {
  tabBar?: ReactNode
  onChanged?: () => void
  onCountChange?: (count: number) => void
  onOpenConsole?: (id: string) => void
}

type DownloadersPanelCache = {
  loaded: boolean
  plugins: PluginDescriptor[]
  instances: PluginInstance[]
  statuses: Record<string, DownloaderStatus | null>
  landingChecks: LandingCheckResult[]
}

const downloadersPanelCache: DownloadersPanelCache = {
  loaded: false,
  plugins: [],
  instances: [],
  statuses: {},
  landingChecks: [],
}

export default function DownloadersPanel({ tabBar, onChanged, onCountChange, onOpenConsole }: Props) {
  const navigate = useNavigate()
  const { toast } = useToast()
  const notify = useCallback(
    (variant: "success" | "error" | "info", text: string) => {
      toast({ variant, text })
    },
    [toast],
  )
  const [plugins, setPlugins] = useState<PluginDescriptor[]>(() => downloadersPanelCache.plugins)
  const [instances, setInstances] = useState<PluginInstance[]>(() => downloadersPanelCache.instances)
  const [statuses, setStatuses] = useState<Record<string, DownloaderStatus | null>>(() => downloadersPanelCache.statuses)
  const [landingChecks, setLandingChecks] = useState<LandingCheckResult[]>(() => downloadersPanelCache.landingChecks)
  const [loading, setLoading] = useState(() => !downloadersPanelCache.loaded)
  const [polling, setPolling] = useState(false)
  const [addPickerOpen, setAddPickerOpen] = useState(false)

  useEffect(() => {
    onCountChange?.(instances.length)
  }, [instances.length, onCountChange])

  const [editOpen, setEditOpen] = useState(false)
  const [editingIsNew, setEditingIsNew] = useState(true)
  const [form, setForm] = useState<DownloaderFormState | null>(null)
  const [saving, setSaving] = useState(false)
  const [testing, setTesting] = useState(false)
  const [detecting, setDetecting] = useState(false)
  const [detectingInstanceID, setDetectingInstanceID] = useState<string | null>(null)
  const [detectResult, setDetectResult] = useState<DownloaderPathDetectResult | null>(null)
  const [sandboxTarget, setSandboxTarget] = useState<{
    pluginId: string
    instanceId: string
    manifest: PluginDescriptor["manifest"]
    title: string
  } | null>(null)

  const loadAll = useCallback(async (silent = downloadersPanelCache.loaded) => {
    const showSpinner = !silent && !downloadersPanelCache.loaded
    if (showSpinner) setLoading(true)
    try {
      const [plugRes, landRes] = await Promise.all([
        apiFetch("/api/plugins?category=downloader"),
        apiFetch("/api/downloaders/landing-health"),
      ])
      let loadedInstances: PluginInstance[] = []
      if (plugRes.ok) {
        const d = await plugRes.json()
        const nextPlugins = Array.isArray(d.plugins) ? d.plugins : []
        loadedInstances = Array.isArray(d.instances) ? d.instances : []
        downloadersPanelCache.plugins = nextPlugins
        downloadersPanelCache.instances = loadedInstances
        downloadersPanelCache.loaded = true
        setPlugins(nextPlugins)
        setInstances(loadedInstances)
      }
      if (landRes.ok) {
        const d = await landRes.json()
        const nextChecks = Array.isArray(d.checks) ? d.checks : []
        downloadersPanelCache.landingChecks = nextChecks
        setLandingChecks(nextChecks)
      }
      const nextStatuses: Record<string, DownloaderStatus | null> = {}
      await Promise.all(
        loadedInstances
          .filter(i => i.enabled)
          .map(async inst => {
            try {
              const r = await apiFetch(`/api/downloaders/${encodeURIComponent(inst.id)}/status`)
              if (r.ok) {
                nextStatuses[inst.id] = (await r.json()) as DownloaderStatus
              }
            } catch {
              nextStatuses[inst.id] = null
            }
          }),
      )
      downloadersPanelCache.statuses = nextStatuses
      setStatuses(nextStatuses)
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      if (showSpinner) setLoading(false)
    }
  }, [notify])

  useEffect(() => {
    void loadAll(downloadersPanelCache.loaded)
  }, [loadAll])

  const openCreate = (desc: PluginDescriptor) => {
    setEditingIsNew(true)
    setForm(defaultFormForPlugin(desc))
    setDetectResult(null)
    setEditOpen(true)
  }

  const openEdit = (inst: PluginInstance, initialDetect?: DownloaderPathDetectResult | null) => {
    setEditingIsNew(false)
    setForm({
      id: inst.id,
      name: inst.name,
      type: inst.type,
      enabled: inst.enabled,
      base_url: inst.base_url || "",
      username: inst.username || "",
      password: inst.password || "",
      insecure_tls: Boolean(inst.insecure_tls),
      use_proxy: Boolean(inst.use_proxy),
      extra: { ...(inst.extra || {}) },
    })
    setDetectResult(initialDetect ?? null)
    setEditOpen(true)
  }

  const handleTestDraft = async () => {
    if (!form) return
    setTesting(true)
    try {
      const res = await apiFetch(`/api/plugins/${encodeURIComponent(form.type)}/instances/test`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(buildDownloaderPayload(form)),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "连接测试失败")
      notify("success", data.message || "下载器连接正常")
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setTesting(false)
    }
  }

  const handleDetectDraftPath = async () => {
    if (!form) return
    if (!form.base_url.trim()) {
      notify("error", "请先填写下载器连接地址")
      return
    }
    setDetecting(true)
    setDetectResult(null)
    try {
      const res = await apiFetch("/api/downloaders/detect-path", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(buildDownloaderPayload(form)),
      })
      const data = (await res.json()) as { result?: DownloaderPathDetectResult; error?: string }
      if (!res.ok || !data.result) throw new Error(data.error || "路径自动检测失败")
      const r = data.result
      setDetectResult(r)
      setForm(prev => {
        if (!prev) return prev
        const nextExtra: Record<string, unknown> = { ...prev.extra }
        if (r.remote_save_path && !String(nextExtra.default_save_path || "").trim()) {
          nextExtra.default_save_path = r.remote_save_path
        }
        if (r.detected) {
          nextExtra.local_save_path = r.same_path ? "" : (r.suggested_local_field ?? r.local_save_path ?? "")
        }
        return { ...prev, extra: nextExtra }
      })
      notify(r.detected ? "success" : "info", r.message)
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setDetecting(false)
    }
  }

  const handleQuickDetectInstance = async (inst: PluginInstance) => {
    setDetectingInstanceID(inst.id)
    try {
      const res = await apiFetch("/api/downloaders/detect-path", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ instance_id: inst.id, auto_save: true }),
      })
      const data = (await res.json()) as { result?: DownloaderPathDetectResult; saved?: boolean; error?: string }
      if (!res.ok || !data.result) throw new Error(data.error || "路径自动检测失败")
      const r = data.result
      if (r.detected) {
        notify("success", data.saved ? `${r.message}（已自动保存配置）` : r.message)
        await loadAll()
        onChanged?.()
      } else {
        notify("info", r.message)
        openEdit(inst, r)
      }
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setDetectingInstanceID(null)
    }
  }

  const handleSave = async () => {
    if (!form) return
    if (!form.name.trim()) {
      notify("error", "请填写下载器实例名称")
      return
    }
    setSaving(true)
    try {
      const url = editingIsNew
        ? `/api/plugins/${encodeURIComponent(form.type)}/instances`
        : `/api/plugins/${encodeURIComponent(form.type)}/instances/${encodeURIComponent(form.id)}`
      const res = await apiFetch(url, {
        method: editingIsNew ? "POST" : "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(buildDownloaderPayload(form)),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "保存失败")
      notify("success", editingIsNew ? "已新增下载器实例" : "已更新下载器实例")
      setEditOpen(false)
      await loadAll()
      onChanged?.()
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setSaving(false)
    }
  }

  const handleDelete = async (inst: PluginInstance) => {
    if (!window.confirm(`确定删除下载器实例「${inst.name}」吗？`)) return
    try {
      const res = await apiFetch(`/api/plugins/${encodeURIComponent(inst.type)}/instances/${encodeURIComponent(inst.id)}`, {
        method: "DELETE",
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "删除失败")
      notify("success", "已删除下载器实例")
      await loadAll()
      onChanged?.()
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    }
  }

  const handlePollPT = async () => {
    setPolling(true)
    try {
      const res = await apiFetch("/api/subscriptions/poll-pt", { method: "POST" })
      const data = (await res.json()) as PTPollReport & { error?: string }
      if (!res.ok) throw new Error(data.error || "PT 轮询失败")
      notify(
        "success",
        `PT 巡检完成：检查 ${data.checked_attempts} 条 · 入云 ${data.staged_uploaded} · 试用换源 ${data.trial_started}/${data.trial_promoted} · 落点刹车 ${data.landing_braked}`,
      )
      await loadAll()
      onChanged?.()
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setPolling(false)
    }
  }

  const activeDesc = form ? plugins.find(p => p.id === form.type) : undefined

  const handleAddDownloaderClick = () => {
    if (plugins.length === 1) {
      openCreate(plugins[0])
      return
    }
    setAddPickerOpen(true)
  }

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        <div className="min-w-0">
          {tabBar || (
            <div>
              <h2 className="text-sm font-semibold">下载器与硬链暂存</h2>
              <p className="text-xs text-muted-foreground">
                qBittorrent / Transmission 仅作兜底与洗版缓冲，完成后通过硬链暂存上传至云盘并生成 Cloud STRM
              </p>
            </div>
          )}
        </div>
        <div className="flex flex-wrap items-center gap-1.5">
          <Button variant="secondary" size="sm" className="h-8 rounded-full px-3 text-xs" onClick={handlePollPT} disabled={polling}>
            <Activity className={`mr-1.5 h-3.5 w-3.5 ${polling ? "animate-pulse" : ""}`} />
            {polling ? "巡检中..." : "立即轮询队列"}
          </Button>
          <Button variant="secondary" size="icon-sm" className="h-8 w-8 rounded-full" onClick={() => void loadAll()} disabled={loading} title="刷新">
            <RefreshCw className={`h-3.5 w-3.5 ${loading ? "animate-spin" : ""}`} />
          </Button>
          <Button size="sm" className="h-8 rounded-full px-3.5 text-xs" onClick={handleAddDownloaderClick} disabled={plugins.length === 0}>
            <Plus className="mr-1 h-3.5 w-3.5" />
            添加下载器
          </Button>
        </div>
      </div>

      <DownloaderInstancesCard
        plugins={plugins}
        instances={instances}
        statuses={statuses}
        detectingInstanceID={detectingInstanceID}
        onCreatePlugin={openCreate}
        onOpenConsole={id => {
          if (onOpenConsole) {
            onOpenConsole(id)
          } else {
            navigate(`/downloaders/${encodeURIComponent(id)}`)
          }
        }}
        onOpenSandbox={setSandboxTarget}
        onQuickDetect={inst => void handleQuickDetectInstance(inst)}
        onEdit={inst => openEdit(inst)}
        onDelete={inst => void handleDelete(inst)}
      />

      <DownloaderPickerDialog
        open={addPickerOpen}
        plugins={plugins}
        onOpenChange={setAddPickerOpen}
        onSelectPlugin={openCreate}
      />

      <DownloaderLandingHealthCard checks={landingChecks} />

      <DownloaderEditDialog
        open={editOpen}
        editingIsNew={editingIsNew}
        form={form}
        activeDesc={activeDesc}
        detectResult={detectResult}
        saving={saving}
        testing={testing}
        detecting={detecting}
        onOpenChange={setEditOpen}
        onFormChange={setForm}
        onNotifyInfo={msg => notify("info", msg)}
        onTestDraft={() => void handleTestDraft()}
        onDetectDraftPath={() => void handleDetectDraftPath()}
        onSave={() => void handleSave()}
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
              onConfigSaved={() => {
                void loadAll()
                onChanged?.()
              }}
            />
          )}
        </DialogContent>
      </Dialog>
    </div>
  )
}
