import { type ChangeEvent, type DragEvent, type ReactNode, useCallback, useEffect, useMemo, useRef, useState } from "react"
import {
  AlertTriangle,
  ArrowUpCircle,
  CheckCircle2,
  Download,
  HardDrive,
  Link2,
  Loader2,
  Package,
  RefreshCw,
  ShieldCheck,
  Trash2,
  Upload,
} from "lucide-react"
import { apiFetch, cn } from "@/lib/utils"
import { getErrorMessage, type PluginManifest } from "@/lib/config"
import { useToast } from "@/lib/toast"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card"
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Switch } from "@/components/ui/switch"

type HostEnvInfo = {
  os: string
  arch: string
  platform: string
  install_enabled: boolean
  install_root: string
}

type InstalledMeta = {
  id: string
  category: string
  display_name?: string
  version?: string
  binary_name: string
  binary_path: string
  sha256: string
  size?: number
  install_method: "upload" | "url" | "manifest_url" | string
  source_url?: string
  installed_at: string
  updated_at: string
}

type PluginPackageItem = {
  id: string
  running: boolean
  socket_path?: string
  binary_path?: string
  source?: "builtin" | "external" | "override" | "socket" | string
  removable?: boolean
  has_builtin_fallback?: boolean
  manifest: PluginManifest
  error?: string
  install_meta?: InstalledMeta
  can_upgrade?: boolean
}

type PackageListPayload = {
  host: HostEnvInfo
  packages: PluginPackageItem[]
}

type RegistryEntry = {
  id: string
  category?: string
  display_name?: string
  version?: string
  description?: string
  manifest_url: string
  installed?: boolean
  installed_version?: string
  installed_source?: string
  has_update?: boolean
}

type InspectURLPayload = {
  kind: "manifest" | "registry" | "artifact"
  url: string
  host_platform: string
  platform_supported: boolean
  available_platforms?: string[]
  manifest?: {
    id: string
    category?: string
    display_name?: string
    version?: string
    description?: string
    released_at?: string
  }
  matched_artifact?: {
    url: string
    sha256?: string
    size?: number
  }
  registry?: {
    name?: string
    updated_at?: string
    plugins: RegistryEntry[]
  }
  filename?: string
  content_length?: number
  existing?: boolean
  existing_version?: string
  existing_source?: string
  has_update?: boolean
}

type ConflictInfo = {
  plugin_id: string
  existing_version?: string
  incoming_version?: string
  existing_source?: string
  message: string
}

type Props = {
  tabBar?: ReactNode
  onCountChange?: (count: number) => void
  onChanged?: () => void
}

function formatCategoryLabel(cat?: string): string {
  switch ((cat || "").toLowerCase()) {
    case "source":
      return "资源源"
    case "downloader":
      return "下载器"
    default:
      return "存储驱动"
  }
}

function formatSourceBadge(source?: string): { label: string; variant: "default" | "blue" | "outline" | "success" | "warning" } {
  switch (source) {
    case "external":
      return { label: "外置安装", variant: "success" }
    case "override":
      return { label: "外置覆盖", variant: "warning" }
    case "socket":
      return { label: "外部挂载", variant: "blue" }
    default:
      return { label: "内置", variant: "outline" }
  }
}

function formatMethodLabel(method?: string): string {
  switch (method) {
    case "manifest_url":
      return "清单链接"
    case "url":
      return "直链安装"
    case "upload":
      return "手动上传"
    default:
      return "外置"
  }
}

function formatBytes(n?: number): string {
  if (!n || n <= 0) return ""
  if (n < 1024) return `${n} B`
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`
  return `${(n / (1024 * 1024)).toFixed(1)} MB`
}

export default function PluginPackagesPanel({ tabBar, onCountChange, onChanged }: Props) {
  const { toast } = useToast()
  const fileInputRef = useRef<HTMLInputElement | null>(null)

  const [host, setHost] = useState<HostEnvInfo | null>(null)
  const [packages, setPackages] = useState<PluginPackageItem[]>([])
  const [loading, setLoading] = useState(true)
  const [categoryFilter, setCategoryFilter] = useState<"all" | "source" | "storage" | "downloader">("all")

  // Upload dialog state
  const [uploadOpen, setUploadOpen] = useState(false)
  const [uploadFile, setUploadFile] = useState<File | null>(null)
  const [uploadSHA, setUploadSHA] = useState("")
  const [uploading, setUploading] = useState(false)
  const [uploadConflict, setUploadConflict] = useState<ConflictInfo | null>(null)
  const [dragOver, setDragOver] = useState(false)

  // URL install dialog state
  const [urlOpen, setUrlOpen] = useState(false)
  const [remoteURL, setRemoteURL] = useState("")
  const [remoteSHA, setRemoteSHA] = useState("")
  const [remoteAuth, setRemoteAuth] = useState("")
  const [remoteUseProxy, setRemoteUseProxy] = useState(false)
  const [inspecting, setInspecting] = useState(false)
  const [inspectResult, setInspectResult] = useState<InspectURLPayload | null>(null)
  const [installingURL, setInstallingURL] = useState(false)
  const [installingPluginId, setInstallingPluginId] = useState("")
  const [urlConflict, setUrlConflict] = useState<(ConflictInfo & { targetPluginId?: string }) | null>(null)

  // Upgrade & uninstall state
  const [checkingId, setCheckingId] = useState("")
  const [upgradingId, setUpgradingId] = useState("")
  const [updateMap, setUpdateMap] = useState<Record<string, { latest: string; hasUpdate: boolean }>>({})
  const [uninstallTarget, setUninstallTarget] = useState<PluginPackageItem | null>(null)
  const [uninstallDeleteInstances, setUninstallDeleteInstances] = useState(false)
  const [uninstallDeleteState, setUninstallDeleteState] = useState(false)
  const [uninstalling, setUninstalling] = useState(false)

  const loadPackages = useCallback(async () => {
    setLoading(true)
    try {
      const res = await apiFetch("/api/plugins/packages")
      const data = (await res.json().catch(() => ({}))) as Partial<PackageListPayload> & { error?: string }
      if (!res.ok) {
        throw new Error(data.error || `加载插件包列表失败 (HTTP ${res.status})`)
      }
      const list = Array.isArray(data.packages) ? data.packages : []
      setHost(data.host || null)
      setPackages(list)
      onCountChange?.(list.length)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载插件包列表失败") })
    } finally {
      setLoading(false)
    }
  }, [onCountChange, toast])

  useEffect(() => {
    void loadPackages()
  }, [loadPackages])

  const filteredPackages = useMemo(() => {
    return packages.filter(pkg => {
      if (categoryFilter === "all") return true
      const cat = (pkg.manifest?.category || "storage").toLowerCase()
      return cat === categoryFilter
    })
  }, [packages, categoryFilter])

  const externalCount = useMemo(
    () => packages.filter(p => p.source === "external" || p.source === "override").length,
    [packages],
  )

  const resetUploadDialog = () => {
    setUploadFile(null)
    setUploadSHA("")
    setUploadConflict(null)
    setDragOver(false)
  }

  const submitUpload = async (allowOverwrite = false) => {
    if (!uploadFile) {
      toast({ variant: "error", text: "请先选择插件文件" })
      return
    }
    setUploading(true)
    setUploadConflict(null)
    try {
      const form = new FormData()
      form.append("file", uploadFile)
      if (uploadSHA.trim()) form.append("sha256", uploadSHA.trim())
      if (allowOverwrite) form.append("allow_overwrite", "true")

      const res = await apiFetch("/api/plugins/packages/install/upload", {
        method: "POST",
        body: form,
      })
      const data = await res.json().catch(() => ({}))
      if (res.status === 409 && data.conflict) {
        setUploadConflict({
          plugin_id: data.plugin_id,
          existing_version: data.existing_version,
          incoming_version: data.incoming_version,
          existing_source: data.existing_source,
          message: data.error || "插件已存在",
        })
        return
      }
      if (!res.ok) {
        throw new Error(data.error || `安装失败 (HTTP ${res.status})`)
      }
      const installedName = data.package?.manifest?.display_name || data.package?.id || "插件"
      toast({
        variant: "success",
        text: data.replaced ? `已覆盖升级「${installedName}」` : `已安装插件「${installedName}」`,
      })
      setUploadOpen(false)
      resetUploadDialog()
      await loadPackages()
      onChanged?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "上传安装失败") })
    } finally {
      setUploading(false)
    }
  }

  const handleFileChange = (e: ChangeEvent<HTMLInputElement>) => {
    const f = e.target.files?.[0] || null
    setUploadFile(f)
    setUploadConflict(null)
  }

  const handleDrop = (e: DragEvent<HTMLDivElement>) => {
    e.preventDefault()
    setDragOver(false)
    const f = e.dataTransfer.files?.[0] || null
    if (f) {
      setUploadFile(f)
      setUploadConflict(null)
    }
  }

  const resetUrlDialog = () => {
    setRemoteURL("")
    setRemoteSHA("")
    setRemoteAuth("")
    setRemoteUseProxy(true)
    setInspectResult(null)
    setUrlConflict(null)
    setInstallingPluginId("")
  }

  const handleInspectURL = async () => {
    const trimmed = remoteURL.trim()
    if (!trimmed) {
      toast({ variant: "error", text: "请输入插件清单或压缩包链接" })
      return
    }
    setInspecting(true)
    setInspectResult(null)
    setUrlConflict(null)
    try {
      const res = await apiFetch("/api/plugins/packages/inspect-url", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          url: trimmed,
          auth_header: remoteAuth.trim() || undefined,
          use_proxy: remoteUseProxy,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(data.error || `解析链接失败 (HTTP ${res.status})`)
      }
      setInspectResult(data as InspectURLPayload)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "解析链接失败") })
    } finally {
      setInspecting(false)
    }
  }

  const submitInstallURL = async (targetPluginId = "", allowOverwrite = false) => {
    const trimmed = remoteURL.trim()
    if (!trimmed) {
      toast({ variant: "error", text: "请输入下载链接" })
      return
    }
    setInstallingURL(true)
    setInstallingPluginId(targetPluginId)
    setUrlConflict(null)
    try {
      const res = await apiFetch("/api/plugins/packages/install/url", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          url: trimmed,
          plugin_id: targetPluginId || undefined,
          sha256: remoteSHA.trim() || undefined,
          auth_header: remoteAuth.trim() || undefined,
          use_proxy: remoteUseProxy,
          allow_overwrite: allowOverwrite,
        }),
      })
      const data = await res.json().catch(() => ({}))
      if (res.status === 409 && data.conflict) {
        setUrlConflict({
          plugin_id: data.plugin_id,
          existing_version: data.existing_version,
          incoming_version: data.incoming_version,
          existing_source: data.existing_source,
          message: data.error || "插件已存在",
          targetPluginId,
        })
        return
      }
      if (!res.ok) {
        throw new Error(data.error || `安装失败 (HTTP ${res.status})`)
      }
      const installedName = data.package?.manifest?.display_name || data.package?.id || "插件"
      toast({
        variant: "success",
        text: data.replaced ? `已覆盖升级「${installedName}」` : `已安装插件「${installedName}」`,
      })
      await loadPackages()
      onChanged?.()
      if (inspectResult?.kind === "registry") {
        // Refresh registry view so user can continue installing other entries.
        await handleInspectURL()
      } else {
        setUrlOpen(false)
        resetUrlDialog()
      }
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "链接安装失败") })
    } finally {
      setInstallingURL(false)
      setInstallingPluginId("")
    }
  }

  const handleCheckUpdate = async (pkg: PluginPackageItem) => {
    setCheckingId(pkg.id)
    try {
      const res = await apiFetch(`/api/plugins/packages/${encodeURIComponent(pkg.id)}/check-update`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(data.error || `检查更新失败 (HTTP ${res.status})`)
      }
      setUpdateMap(prev => ({
        ...prev,
        [pkg.id]: {
          latest: String(data.latest_version || ""),
          hasUpdate: Boolean(data.has_update),
        },
      }))
      toast({
        variant: data.has_update ? "info" : "success",
        text: data.has_update
          ? `「${pkg.manifest.display_name || pkg.id}」发现新版本 v${data.latest_version}`
          : `「${pkg.manifest.display_name || pkg.id}」已是最新版本`,
      })
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "检查更新失败") })
    } finally {
      setCheckingId("")
    }
  }

  const handleUpgrade = async (pkg: PluginPackageItem) => {
    setUpgradingId(pkg.id)
    try {
      const res = await apiFetch(`/api/plugins/packages/${encodeURIComponent(pkg.id)}/upgrade`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({}),
      })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(data.error || `升级失败 (HTTP ${res.status})`)
      }
      setUpdateMap(prev => {
        const next = { ...prev }
        delete next[pkg.id]
        return next
      })
      toast({
        variant: "success",
        text: `已升级「${pkg.manifest.display_name || pkg.id}」至 v${data.package?.manifest?.version || ""}`,
      })
      await loadPackages()
      onChanged?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "升级插件失败") })
    } finally {
      setUpgradingId("")
    }
  }

  const confirmUninstall = async () => {
    if (!uninstallTarget) return
    setUninstalling(true)
    try {
      const qs = new URLSearchParams()
      if (uninstallDeleteInstances) qs.set("delete_instances", "true")
      if (uninstallDeleteState) qs.set("delete_state", "true")
      const res = await apiFetch(
        `/api/plugins/packages/${encodeURIComponent(uninstallTarget.id)}?${qs.toString()}`,
        { method: "DELETE" },
      )
      const data = await res.json().catch(() => ({}))
      if (!res.ok) {
        throw new Error(data.error || `卸载失败 (HTTP ${res.status})`)
      }
      toast({
        variant: "success",
        text: data.fallback_builtin
          ? `已移除外置覆盖并回退内置版本「${uninstallTarget.id}」`
          : `已卸载外置插件「${uninstallTarget.manifest.display_name || uninstallTarget.id}」`,
      })
      setUninstallTarget(null)
      setUninstallDeleteInstances(false)
      setUninstallDeleteState(false)
      await loadPackages()
      onChanged?.()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "卸载插件失败") })
    } finally {
      setUninstalling(false)
    }
  }

  const installDisabled = host !== null && !host.install_enabled

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2.5">
        {tabBar}
        <div className="flex flex-wrap items-center gap-2">
          {host && (
            <Badge variant="outline" className="gap-1 font-mono text-[11px]">
              <HardDrive className="h-3 w-3" />
              {host.platform}
            </Badge>
          )}
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-8 gap-1.5 text-xs"
            onClick={() => void loadPackages()}
            disabled={loading}
          >
            <RefreshCw className={cn("h-3.5 w-3.5", loading && "animate-spin")} />
            刷新
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            className="h-8 gap-1.5 text-xs"
            disabled={installDisabled}
            onClick={() => {
              resetUrlDialog()
              setUrlOpen(true)
            }}
          >
            <Link2 className="h-3.5 w-3.5" />
            链接安装
          </Button>
          <Button
            type="button"
            size="sm"
            className="h-8 gap-1.5 text-xs"
            disabled={installDisabled}
            onClick={() => {
              resetUploadDialog()
              setUploadOpen(true)
            }}
          >
            <Upload className="h-3.5 w-3.5" />
            上传插件
          </Button>
        </div>
      </div>

      {installDisabled && (
        <div className="flex items-start gap-2.5 rounded-xl border border-amber-500/30 bg-amber-500/8 px-3.5 py-2.5 text-xs text-amber-700 dark:text-amber-300">
          <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
          <span>当前运行环境已通过环境变量禁用在线插件安装（LUX_ALLOW_PLUGIN_INSTALL=false），已禁用在线上传、链接安装与卸载。</span>
        </div>
      )}

      <Card className="overflow-hidden">
        <CardHeader className="border-b border-border py-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div>
              <CardTitle className="flex items-center gap-2 text-sm font-semibold">
                <Package className="h-4 w-4 text-primary" />
                已装载插件包
                <Badge variant="default" className="text-[11px]">
                  共 {packages.length} · 外置 {externalCount}
                </Badge>
              </CardTitle>
              <CardDescription className="mt-0.5 text-xs">
                支持手动上传单文件 / .tar.gz / .zip，或粘贴私有清单 JSON / 仓库索引链接免重启热安装
              </CardDescription>
            </div>
            <div className="flex flex-wrap items-center gap-1">
              {(
                [
                  { id: "all", label: "全部" },
                  { id: "source", label: "资源源" },
                  { id: "storage", label: "存储驱动" },
                  { id: "downloader", label: "下载器" },
                ] as const
              ).map(opt => (
                <button
                  key={opt.id}
                  type="button"
                  onClick={() => setCategoryFilter(opt.id)}
                  className={cn(
                    "h-7 cursor-pointer rounded-lg border px-2.5 text-xs font-medium transition-colors",
                    categoryFilter === opt.id
                      ? "border-transparent bg-primary/12 text-primary"
                      : "border-border bg-transparent text-muted-foreground hover:text-foreground",
                  )}
                >
                  {opt.label}
                </button>
              ))}
            </div>
          </div>
        </CardHeader>

        <CardContent className="p-0">
          {loading && packages.length === 0 ? (
            <div className="flex items-center justify-center gap-2 py-12 text-xs text-muted-foreground">
              <Loader2 className="h-4 w-4 animate-spin" />
              正在扫描已安装的插件二进制...
            </div>
          ) : filteredPackages.length === 0 ? (
            <div className="py-12 text-center text-xs text-muted-foreground">
              当前分类下暂无已装载的插件包
            </div>
          ) : (
            <div className="divide-y divide-border">
              {filteredPackages.map(pkg => {
                const srcBadge = formatSourceBadge(pkg.source)
                const upd = updateMap[pkg.id]
                const isChecking = checkingId === pkg.id
                const isUpgrading = upgradingId === pkg.id
                return (
                  <div
                    key={pkg.id}
                    className="flex flex-wrap items-center justify-between gap-3 px-4 py-3.5 transition-colors hover:bg-muted/20"
                  >
                    <div className="min-w-0 flex-1 space-y-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="text-[13.5px] font-medium text-foreground">
                          {pkg.manifest?.display_name || pkg.id}
                        </span>
                        <code className="rounded bg-muted px-1.5 py-0.5 font-mono text-[11px] text-muted-foreground">
                          {pkg.id}
                        </code>
                        {pkg.manifest?.version && (
                          <Badge variant="outline" className="font-mono text-[11px]">
                            v{pkg.manifest.version}
                          </Badge>
                        )}
                        <Badge variant="default" className="text-[11px]">
                          {formatCategoryLabel(pkg.manifest?.category)}
                        </Badge>
                        <Badge variant={srcBadge.variant} className="text-[11px]">
                          {srcBadge.label}
                        </Badge>
                        {pkg.running ? (
                          <Badge variant="success" className="gap-1 text-[11px]">
                            <CheckCircle2 className="h-3 w-3" />
                            运行中
                          </Badge>
                        ) : (
                          <Badge variant="destructive" className="text-[11px]">
                            未就绪
                          </Badge>
                        )}
                        {upd?.hasUpdate && (
                          <Badge variant="warning" className="gap-1 text-[11px]">
                            <ArrowUpCircle className="h-3 w-3" />
                            可升级 v{upd.latest}
                          </Badge>
                        )}
                      </div>

                      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
                        {pkg.install_meta ? (
                          <>
                            <span>来源：{formatMethodLabel(pkg.install_meta.install_method)}</span>
                            {pkg.install_meta.size ? <span>体积：{formatBytes(pkg.install_meta.size)}</span> : null}
                            {pkg.install_meta.sha256 && (
                              <span className="font-mono">SHA256: {pkg.install_meta.sha256.slice(0, 12)}…</span>
                            )}
                            {pkg.install_meta.source_url && (
                              <span className="max-w-[280px] truncate" title={pkg.install_meta.source_url}>
                                {pkg.install_meta.source_url}
                              </span>
                            )}
                          </>
                        ) : (
                          <span className="truncate font-mono" title={pkg.binary_path || ""}>
                            {pkg.binary_path || "内置/外部挂载"}
                          </span>
                        )}
                      </div>

                      {pkg.error && (
                        <div className="text-[11px] text-destructive">{pkg.error}</div>
                      )}
                    </div>

                    <div className="flex flex-wrap items-center gap-1.5">
                      {pkg.can_upgrade && !installDisabled && (
                        <>
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            className="h-7 px-2.5 text-xs"
                            disabled={isChecking || isUpgrading}
                            onClick={() => void handleCheckUpdate(pkg)}
                          >
                            {isChecking ? <Loader2 className="mr-1 h-3 w-3 animate-spin" /> : null}
                            检查更新
                          </Button>
                          {upd?.hasUpdate && (
                            <Button
                              type="button"
                              size="sm"
                              className="h-7 gap-1 px-2.5 text-xs"
                              disabled={isUpgrading}
                              onClick={() => void handleUpgrade(pkg)}
                            >
                              {isUpgrading ? (
                                <Loader2 className="h-3 w-3 animate-spin" />
                              ) : (
                                <ArrowUpCircle className="h-3 w-3" />
                              )}
                              升级
                            </Button>
                          )}
                        </>
                      )}

                      {pkg.removable && !installDisabled && (
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          className="h-7 gap-1 px-2.5 text-xs text-destructive hover:text-destructive"
                          onClick={() => {
                            setUninstallTarget(pkg)
                            setUninstallDeleteInstances(false)
                            setUninstallDeleteState(false)
                          }}
                        >
                          <Trash2 className="h-3 w-3" />
                          {pkg.has_builtin_fallback ? "回退内置" : "卸载"}
                        </Button>
                      )}
                    </div>
                  </div>
                )
              })}
            </div>
          )}
        </CardContent>
      </Card>

      {/* Local Upload Install Dialog */}
      <Dialog
        open={uploadOpen}
        onOpenChange={open => {
          setUploadOpen(open)
          if (!open) resetUploadDialog()
        }}
      >
        <DialogContent className="max-w-lg">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2 text-base">
              <Upload className="h-4 w-4 text-primary" />
              上传安装插件包
            </DialogTitle>
            <DialogDescription className="text-xs">
              支持单个可执行二进制、.tar.gz 或 .zip 压缩包。安装前会自动校验本机架构（{host?.platform || "当前平台"}）并执行沙箱预检。
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-3 text-xs">
            <div
              onDragOver={e => {
                e.preventDefault()
                setDragOver(true)
              }}
              onDragLeave={() => setDragOver(false)}
              onDrop={handleDrop}
              onClick={() => fileInputRef.current?.click()}
              className={cn(
                "flex cursor-pointer flex-col items-center justify-center gap-2 rounded-xl border-2 border-dashed p-6 text-center transition-colors",
                dragOver ? "border-primary bg-primary/5" : "border-border hover:border-primary/50 hover:bg-muted/30",
              )}
            >
              <Upload className="h-6 w-6 text-muted-foreground" />
              {uploadFile ? (
                <div className="space-y-0.5">
                  <div className="font-medium text-foreground">{uploadFile.name}</div>
                  <div className="text-[11px] text-muted-foreground">{formatBytes(uploadFile.size)}</div>
                </div>
              ) : (
                <div className="space-y-0.5">
                  <div className="font-medium text-foreground">点击选择或拖拽插件文件到此处</div>
                  <div className="text-[11px] text-muted-foreground">最大支持 128 MB，自动识别插件 ID 与分类</div>
                </div>
              )}
              <input
                ref={fileInputRef}
                type="file"
                className="hidden"
                onChange={handleFileChange}
              />
            </div>

            <div className="space-y-1">
              <Label className="text-xs">期望 SHA-256 校验值（可选）</Label>
              <Input
                value={uploadSHA}
                onChange={e => setUploadSHA(e.target.value)}
                placeholder="留空跳过校验，填写则强制比对文件摘要"
                className="font-mono text-xs"
              />
            </div>

            {uploadConflict && (
              <div className="space-y-2 rounded-xl border border-amber-500/40 bg-amber-500/10 p-3 text-xs">
                <div className="flex items-center gap-1.5 font-medium text-amber-700 dark:text-amber-300">
                  <AlertTriangle className="h-4 w-4 shrink-0" />
                  插件「{uploadConflict.plugin_id}」已存在
                </div>
                <p className="text-[11px] text-muted-foreground">
                  当前版本：{uploadConflict.existing_version || "未知"}（{uploadConflict.existing_source === "builtin" ? "内置" : "外置"}）
                  → 待安装版本：{uploadConflict.incoming_version || "未知"}。覆盖安装会保留已有实例配置并热重载插件。
                </p>
              </div>
            )}
          </div>

          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => setUploadOpen(false)}>
              取消
            </Button>
            {uploadConflict ? (
              <Button
                type="button"
                size="sm"
                disabled={uploading}
                onClick={() => void submitUpload(true)}
              >
                {uploading && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
                确认覆盖升级
              </Button>
            ) : (
              <Button
                type="button"
                size="sm"
                disabled={!uploadFile || uploading}
                onClick={() => void submitUpload(false)}
              >
                {uploading && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
                校验并安装
              </Button>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Remote URL Install Dialog */}
      <Dialog
        open={urlOpen}
        onOpenChange={open => {
          setUrlOpen(open)
          if (!open) resetUrlDialog()
        }}
      >
        <DialogContent className="max-w-xl">
          <DialogHeader>
            <DialogTitle className="flex items-center gap-2 text-base">
              <Link2 className="h-4 w-4 text-primary" />
              通过链接安装插件
            </DialogTitle>
            <DialogDescription className="text-xs">
              支持插件清单 JSON（自动匹配 {host?.platform || "当前架构"} 并支持后续一键升级）、多插件仓库索引 JSON，或压缩包/二进制直链。
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-3 text-xs">
            <div className="space-y-1">
              <Label className="text-xs">插件清单 / 仓库索引 / 压缩包链接</Label>
              <div className="flex gap-2">
                <Input
                  value={remoteURL}
                  onChange={e => {
                    setRemoteURL(e.target.value)
                    setInspectResult(null)
                    setUrlConflict(null)
                  }}
                  placeholder="https://example.com/registry.json（支持 https://<token>@... 或 ?token=... 免填 Header）"
                  className="text-xs"
                />
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="shrink-0"
                  disabled={inspecting || !remoteURL.trim()}
                  onClick={() => void handleInspectURL()}
                >
                  {inspecting ? <Loader2 className="mr-1 h-3.5 w-3.5 animate-spin" /> : null}
                  解析预览
                </Button>
              </div>
            </div>

            <div className="grid gap-3 sm:grid-cols-2">
              <div className="space-y-1">
                <Label className="text-xs">私有仓库认证 Header（可选，链接自带 Token 时可留空）</Label>
                <Input
                  type="password"
                  value={remoteAuth}
                  onChange={e => setRemoteAuth(e.target.value)}
                  placeholder="Bearer ghp_xxx 或 Header: Value"
                  className="text-xs"
                />
              </div>
              <div className="space-y-1">
                <Label className="text-xs">期望 SHA-256（可选，直链时生效）</Label>
                <Input
                  value={remoteSHA}
                  onChange={e => setRemoteSHA(e.target.value)}
                  placeholder="清单模式会自动使用清单内摘要"
                  className="font-mono text-xs"
                />
              </div>
            </div>

            <label className="flex items-center gap-2 text-xs text-muted-foreground">
              <Switch checked={remoteUseProxy} onCheckedChange={setRemoteUseProxy} />
              <span>下载时使用系统代理（默认直连）</span>
            </label>

            {inspectResult && inspectResult.kind === "manifest" && inspectResult.manifest && (
              <div className="space-y-2 rounded-xl border border-border bg-muted/25 p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex items-center gap-2">
                    <ShieldCheck className="h-4 w-4 text-primary" />
                    <span className="font-medium text-foreground">
                      {inspectResult.manifest.display_name || inspectResult.manifest.id}
                    </span>
                    <Badge variant="outline" className="font-mono text-[11px]">
                      v{inspectResult.manifest.version || "?"}
                    </Badge>
                    <Badge variant="default" className="text-[11px]">
                      {formatCategoryLabel(inspectResult.manifest.category)}
                    </Badge>
                  </div>
                  {inspectResult.platform_supported ? (
                    <Badge variant="success" className="text-[11px]">
                      已匹配 {inspectResult.host_platform}
                    </Badge>
                  ) : (
                    <Badge variant="destructive" className="text-[11px]">
                      不支持 {inspectResult.host_platform}
                    </Badge>
                  )}
                </div>
                {inspectResult.manifest.description && (
                  <p className="text-[11px] text-muted-foreground">{inspectResult.manifest.description}</p>
                )}
                {inspectResult.matched_artifact?.sha256 && (
                  <div className="font-mono text-[11px] text-muted-foreground">
                    SHA256: {inspectResult.matched_artifact.sha256}
                  </div>
                )}
                {!inspectResult.platform_supported && inspectResult.available_platforms && (
                  <div className="text-[11px] text-destructive">
                    可用平台：{inspectResult.available_platforms.join(", ") || "无"}
                  </div>
                )}
              </div>
            )}

            {inspectResult && inspectResult.kind === "registry" && inspectResult.registry && (
              <div className="space-y-2 rounded-xl border border-border bg-muted/25 p-3">
                <div className="flex items-center justify-between">
                  <span className="font-medium text-foreground">
                    {inspectResult.registry.name || "插件仓库索引"}
                  </span>
                  <Badge variant="default" className="text-[11px]">
                    {inspectResult.registry.plugins.length} 个可用插件
                  </Badge>
                </div>
                <div className="max-h-60 space-y-1.5 overflow-y-auto pr-1">
                  {inspectResult.registry.plugins.map(entry => {
                    const busy = installingURL && installingPluginId === entry.id
                    return (
                      <div
                        key={entry.id}
                        className="flex items-center justify-between gap-2 rounded-lg border border-border/70 bg-background px-3 py-2"
                      >
                        <div className="min-w-0">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="font-medium text-foreground">
                              {entry.display_name || entry.id}
                            </span>
                            <code className="text-[11px] text-muted-foreground">{entry.id}</code>
                            {entry.version && (
                              <Badge variant="outline" className="font-mono text-[10px]">
                                v{entry.version}
                              </Badge>
                            )}
                            {entry.installed && (
                              <Badge variant={entry.has_update ? "warning" : "success"} className="text-[10px]">
                                {entry.has_update
                                  ? `已装 v${entry.installed_version} · 可升级`
                                  : `已装 v${entry.installed_version || "?"}`}
                              </Badge>
                            )}
                          </div>
                          {entry.description && (
                            <div className="mt-0.5 truncate text-[11px] text-muted-foreground">
                              {entry.description}
                            </div>
                          )}
                        </div>
                        <Button
                          type="button"
                          size="sm"
                          variant={entry.installed && !entry.has_update ? "outline" : "default"}
                          className="h-7 shrink-0 gap-1 px-2.5 text-xs"
                          disabled={installingURL}
                          onClick={() => void submitInstallURL(entry.id, Boolean(entry.installed))}
                        >
                          {busy ? <Loader2 className="h-3 w-3 animate-spin" /> : <Download className="h-3 w-3" />}
                          {entry.installed ? (entry.has_update ? "升级" : "重装") : "安装"}
                        </Button>
                      </div>
                    )
                  })}
                </div>
              </div>
            )}

            {inspectResult && inspectResult.kind === "artifact" && (
              <div className="rounded-xl border border-border bg-muted/25 p-3 text-[11px] text-muted-foreground">
                识别为直链文件：<span className="font-medium text-foreground">{inspectResult.filename || "plugin.bin"}</span>
                {inspectResult.content_length && inspectResult.content_length > 0
                  ? `（${formatBytes(inspectResult.content_length)}）`
                  : ""}
                ，下载后将自动校验本机架构与 Manifest。
              </div>
            )}

            {urlConflict && (
              <div className="space-y-1.5 rounded-xl border border-amber-500/40 bg-amber-500/10 p-3 text-xs">
                <div className="flex items-center gap-1.5 font-medium text-amber-700 dark:text-amber-300">
                  <AlertTriangle className="h-4 w-4 shrink-0" />
                  插件「{urlConflict.plugin_id}」已存在
                </div>
                <p className="text-[11px] text-muted-foreground">
                  当前版本：{urlConflict.existing_version || "未知"} → 待安装版本：{urlConflict.incoming_version || "未知"}。
                </p>
              </div>
            )}
          </div>

          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => setUrlOpen(false)}>
              关闭
            </Button>
            {urlConflict ? (
              <Button
                type="button"
                size="sm"
                disabled={installingURL}
                onClick={() => void submitInstallURL(urlConflict.targetPluginId || "", true)}
              >
                {installingURL && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
                确认覆盖升级
              </Button>
            ) : inspectResult?.kind !== "registry" ? (
              <Button
                type="button"
                size="sm"
                disabled={
                  installingURL ||
                  !remoteURL.trim() ||
                  (inspectResult?.kind === "manifest" && !inspectResult.platform_supported)
                }
                onClick={() => void submitInstallURL("", Boolean(inspectResult?.existing))}
              >
                {installingURL && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
                {inspectResult?.existing ? "覆盖升级" : "下载并安装"}
              </Button>
            ) : null}
          </DialogFooter>
        </DialogContent>
      </Dialog>

      {/* Uninstall Confirm Dialog */}
      <Dialog open={Boolean(uninstallTarget)} onOpenChange={open => !open && setUninstallTarget(null)}>
        <DialogContent className="max-w-md">
          <DialogHeader>
            <DialogTitle className="text-base">
              {uninstallTarget?.has_builtin_fallback ? "移除外置覆盖并回退内置" : "卸载外置插件"}
            </DialogTitle>
            <DialogDescription className="text-xs">
              {uninstallTarget?.has_builtin_fallback
                ? `将删除「${uninstallTarget?.manifest.display_name || uninstallTarget?.id}」的外置安装包并自动切回内置版本。`
                : `将停止并删除「${uninstallTarget?.manifest.display_name || uninstallTarget?.id}」的外部可执行文件。`}
            </DialogDescription>
          </DialogHeader>

          <div className="space-y-2.5 text-xs">
            <label className="flex items-center justify-between gap-3 rounded-lg border border-border px-3 py-2">
              <span>同时删除关联的插件实例配置</span>
              <Switch checked={uninstallDeleteInstances} onCheckedChange={setUninstallDeleteInstances} />
            </label>
            <label className="flex items-center justify-between gap-3 rounded-lg border border-border px-3 py-2">
              <span>同时清理插件运行状态与本地缓存</span>
              <Switch checked={uninstallDeleteState} onCheckedChange={setUninstallDeleteState} />
            </label>
          </div>

          <DialogFooter>
            <Button type="button" variant="outline" size="sm" onClick={() => setUninstallTarget(null)}>
              取消
            </Button>
            <Button
              type="button"
              variant="destructive"
              size="sm"
              disabled={uninstalling}
              onClick={() => void confirmUninstall()}
            >
              {uninstalling && <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" />}
              确认{uninstallTarget?.has_builtin_fallback ? "回退" : "卸载"}
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </div>
  )
}
