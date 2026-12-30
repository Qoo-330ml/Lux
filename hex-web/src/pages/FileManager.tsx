import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react"
import {
  AlertCircle,
  ArrowDownUp,
  ChevronLeft,
  Cloud,
  Eye,
  HardDrive,
  Loader2,
  RefreshCw,
  Search,
  Settings,
} from "lucide-react"
import { Button } from "@/components/ui/button"
import { Card, CardContent } from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import { SegmentedControl } from "@/components/ui/segmented-control"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import SlidePanel from "@/components/SlidePanel"
import LocalRootsDrawer from "@/components/LocalRootsDrawer"
import { getErrorMessage } from "@/lib/config"
import { apiFetch } from "@/lib/utils"
import { usePolling } from "@/lib/usePolling"
import { FileBrowserCard } from "./file-manager/FileBrowserCard"
import { FileOperationMonitorDialog, FileOrganizeDialog } from "./file-manager/FileManagerDialogs"
import { useFileManagerActions } from "./file-manager/useFileManagerActions"
import {
  resolveCloudStorageId,
  type CloudStorageRoot,
  type FileManagerTarget,
  type FileSource,
  type ManagedFile,
  type OrganizerTask,
  type RapidTransferStatus,
  type RootResponse,
  type StorageKind,
} from "./file-manager/fileManagerUtils"

const UploadContent = lazy(() => import("@/pages/Upload").then(mod => ({ default: mod.UploadContent })))

export interface FileManagerPageProps {
  embedded?: boolean
  initialTarget?: FileManagerTarget | null
  onBackToPool?: () => void
  backLabel?: string
}

export default function FileManagerPage({
  embedded = false,
  initialTarget = null,
  onBackToPool,
  backLabel = "返回号池",
}: FileManagerPageProps = {}) {
  const [roots, setRoots] = useState<RootResponse>({ local_roots: [], accounts_115: [] })
  const [rootsLoaded, setRootsLoaded] = useState(false)
  const [source, setSource] = useState<FileSource>(() => initialTarget?.source ?? "local")
  const [root, setRoot] = useState("")
  const [driverName, setDriverName] = useState(() => initialTarget?.driverName ?? "")
  const [path, setPath] = useState("")
  const [query, setQuery] = useState("")
  const [files, setFiles] = useState<ManagedFile[]>([])
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [operationMonitorOpen, setOperationMonitorOpen] = useState(false)
  const [organizerTasks, setOrganizerTasks] = useState<OrganizerTask[]>([])
  const [organizeDialogOpen, setOrganizeDialogOpen] = useState(false)
  const [selectedOrganizerTask, setSelectedOrganizerTask] = useState("")
  const [loading, setLoading] = useState(true)
  const loadFilesSeqRef = useRef(0)
  const loadFilesAbortRef = useRef<AbortController | null>(null)
  const appliedTargetTokenRef = useRef<number | null>(null)
  const [cacheState, setCacheState] = useState<{ cached: boolean; updatedAt?: string } | null>(null)
  const [rapidStatus, setRapidStatus] = useState<RapidTransferStatus | null>(null)
  const [uploadMonitorOpen, setUploadMonitorOpen] = useState(false)
  const [localRootsOpen, setLocalRootsOpen] = useState(false)
  const [loadError, setLoadError] = useState<string | null>(null)

  const loadRoots = useCallback(async () => {
    const res = await apiFetch("/api/files/roots")
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    const cloudList: CloudStorageRoot[] = Array.isArray(data.cloud_storages)
      ? data.cloud_storages
      : (data.accounts_115 || []).map((acc: { id: string; name: string; role: "admin" | "guest" }) => ({
          id: acc.id,
          name: acc.name,
          role: acc.role,
          type: "115" as StorageKind,
        }))
    setRoots({ ...data, cloud_storages: cloudList })
    setRootsLoaded(true)
    const firstLocal = data.local_roots?.[0]?.name || ""
    const matchedTargetId = initialTarget?.source === "cloud"
      ? resolveCloudStorageId(cloudList, initialTarget)
      : ""
    const firstCloud = matchedTargetId || cloudList?.[0]?.id || ""
    setRoot(current => current || firstLocal)
    setDriverName(current => {
      if (matchedTargetId) return matchedTargetId
      if (current && cloudList.some(item => item.id === current)) return current
      return firstCloud
    })
    if (!firstLocal && !firstCloud) {
      setLoading(false)
    }
  }, [initialTarget])

  const cloudStorages = useMemo<CloudStorageRoot[]>(() => roots.cloud_storages || [], [roots.cloud_storages])

  useEffect(() => {
    if (!initialTarget || !rootsLoaded) return
    const token = initialTarget.token ?? 0
    if (appliedTargetTokenRef.current === token) return
    appliedTargetTokenRef.current = token
    const nextSource: FileSource = initialTarget.source ?? "cloud"
    setSource(nextSource)
    setPath("")
    setQuery("")
    setSelected(new Set())
    setCacheState(null)
    if (nextSource === "cloud") {
      const matched = resolveCloudStorageId(cloudStorages, initialTarget)
      if (matched) {
        setDriverName(matched)
      }
    }
  }, [cloudStorages, initialTarget, rootsLoaded])

  const activeCloudStorage = useMemo(
    () => cloudStorages.find(item => item.id === driverName),
    [cloudStorages, driverName],
  )

  const loadOrganizerTasks = useCallback(async () => {
    const res = await apiFetch("/api/config")
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    const tasks = Array.isArray(data.data?.organizer?.tasks) ? data.data.organizer.tasks : []
    setOrganizerTasks(tasks)
  }, [])

  const loadFiles = useCallback(
    async (refresh = false) => {
      loadFilesAbortRef.current?.abort()
      if (source === "local" && !root) {
        setFiles([])
        setLoading(false)
        return
      }
      if (source === "cloud" && !driverName) {
        setFiles([])
        setLoading(false)
        return
      }
      const seq = ++loadFilesSeqRef.current
      const controller = new AbortController()
      loadFilesAbortRef.current = controller
      setLoading(true)
      setLoadError(null)
      try {
        const params = new URLSearchParams({ path, query })
        if (source === "local") params.set("root", root)
        else {
          params.set("driver_name", driverName)
          if (refresh) params.set("refresh", "1")
        }
        const res = await apiFetch(`/api/files/${source}/list?${params}`, { signal: controller.signal })
        const data = await res.json()
        if (seq !== loadFilesSeqRef.current || controller.signal.aborted) return
        if (!res.ok) throw new Error(data.error)
        setFiles(data.files || [])
        setCacheState(source === "cloud" ? { cached: Boolean(data.cached), updatedAt: data.updated_at } : null)
        setSelected(new Set())
      } catch (err: unknown) {
        if (controller.signal.aborted || seq !== loadFilesSeqRef.current) return
        setLoadError(getErrorMessage(err, "读取目录失败"))
        setFiles([])
      } finally {
        if (seq === loadFilesSeqRef.current) setLoading(false)
      }
    },
    [driverName, path, query, root, source],
  )

  useEffect(() => {
    loadRoots().catch(err => setLoadError(getErrorMessage(err, "读取文件管理配置失败")))
    loadOrganizerTasks().catch(() => setOrganizerTasks([]))
  }, [loadOrganizerTasks, loadRoots])

  useEffect(() => {
    const timer = setTimeout(() => { void loadFiles() }, 150)
    return () => {
      clearTimeout(timer)
      loadFilesAbortRef.current?.abort()
    }
  }, [loadFiles])

  const loadRapidStatus = useCallback(async (signal?: AbortSignal) => {
    const res = await apiFetch("/api/files/115/rapid-transfer/status", { signal })
    const data = await res.json()
    if (!signal?.aborted && res.ok) setRapidStatus(data)
  }, [])

  useEffect(() => {
    loadRapidStatus().catch(() => undefined)
  }, [loadRapidStatus])

  usePolling(loadRapidStatus, 3000, {
    enabled: Boolean(rapidStatus?.running),
    // 首次状态由上面的 loadRapidStatus effect 拉取，这里不立即执行
    immediate: false,
  })

  const selectedFiles = useMemo(() => files.filter(file => selected.has(file.path)), [files, selected])
  const crumbs = useMemo(() => {
    const parts = path.split("/").filter(Boolean)
    return [
      { name: "根目录", path: "" },
      ...parts.map((name, index) => ({ name, path: parts.slice(0, index + 1).join("/") })),
    ]
  }, [path])

  const clearSelection = useCallback(() => setSelected(new Set()), [])

  const {
    clipboard,
    setClipboard,
    pasting,
    operations,
    organizing,
    makeDir,
    rename,
    transfer,
    pasteClipboard,
    remove,
    runManualOrganize,
    cancelRapidTransfer,
  } = useFileManagerActions({
    source,
    root,
    driverName,
    path,
    selectedFiles,
    activeCloudStorage,
    organizerTasks,
    clearSelection,
    loadFiles,
    loadRapidStatus,
  })

  const availableOrganizerTasks = useMemo(
    () =>
      organizerTasks
        .map((task, index) => ({ task, index }))
        .filter(({ task }) => (source === "local" ? task.task_type === "local" : task.task_type !== "local")),
    [organizerTasks, source],
  )

  const openOrganizeDialog = useCallback(() => {
    if (selectedFiles.length === 0) return
    const firstEnabled = availableOrganizerTasks.find(({ task }) => task.enabled !== false) || availableOrganizerTasks[0]
    setSelectedOrganizerTask(firstEnabled ? String(firstEnabled.index) : "")
    setOrganizeDialogOpen(true)
  }, [availableOrganizerTasks, selectedFiles.length])

  const handlePaste = useCallback(() => {
    void pasteClipboard()
  }, [pasteClipboard])

  const handleClearClipboard = useCallback(() => {
    setClipboard(null)
  }, [setClipboard])

  const switchSource = (next: FileSource) => {
    setSource(next)
    setPath("")
    setQuery("")
    setFiles([])
    setCacheState(null)
    setSelected(new Set())
  }

  const toggleSelected = useCallback((file: ManagedFile) => {
    setSelected(current => {
      const next = new Set(current)
      if (next.has(file.path)) next.delete(file.path)
      else next.add(file.path)
      return next
    })
  }, [])

  const canPaste = Boolean(clipboard && ((source === "local" && root) || (source === "cloud" && driverName)))
  const runningOperations = operations.filter(item => item.state === "running").length

  const allSelected = files.length > 0 && selected.size === files.length
  const toggleSelectAll = useCallback(() => {
    if (allSelected) setSelected(new Set())
    else setSelected(new Set(files.map(file => file.path)))
  }, [allSelected, files])

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        {embedded ? (
          onBackToPool || (source === "cloud" && activeCloudStorage) ? (
            <div className="flex flex-wrap items-center gap-2">
              {onBackToPool && (
                <Button variant="outline" size="sm" className="rounded-full" onClick={onBackToPool}>
                  <ChevronLeft className="h-3.5 w-3.5" />
                  {backLabel}
                </Button>
              )}
              {source === "cloud" && activeCloudStorage && (
                <span className="text-xs text-muted-foreground">
                  当前目录：<strong className="font-semibold text-foreground">{activeCloudStorage.name}</strong>
                </span>
              )}
            </div>
          ) : null
        ) : (
          <h1 className="text-[21px] sm:text-[24px] font-bold tracking-[-0.03em] text-foreground">文件管理</h1>
        )}
        <div className="flex flex-wrap items-center gap-2 sm:ml-auto">
          <Button variant="outline" size="sm" className="rounded-full" onClick={() => setLocalRootsOpen(true)}>
            <Settings className="h-3.5 w-3.5" />
            本地根目录
          </Button>
          <Button variant="outline" size="sm" className="rounded-full" onClick={() => setUploadMonitorOpen(true)}>
            <Eye className="h-3.5 w-3.5" />
            文件监控
          </Button>
          {(runningOperations > 0 || operations.length > 0 || rapidStatus?.running) && (
            <Button
              variant={runningOperations > 0 || rapidStatus?.running ? "default" : "outline"}
              size="sm"
              className="rounded-full"
              onClick={() => setOperationMonitorOpen(true)}
            >
              {runningOperations > 0 || rapidStatus?.running ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <ArrowDownUp className="h-3.5 w-3.5" />
              )}
              操作记录
              {(runningOperations > 0 || operations.length > 0) && (
                <span className="ml-0.5 text-[11px] tabular-nums opacity-85">
                  {runningOperations > 0 ? runningOperations : operations.length}
                </span>
              )}
            </Button>
          )}
          <Button variant="outline" size="sm" onClick={() => void loadFiles(source === "cloud")}>
            <RefreshCw className="h-3.5 w-3.5" />
            刷新
          </Button>
        </div>
      </div>

      <LocalRootsDrawer
        open={localRootsOpen}
        onClose={() => setLocalRootsOpen(false)}
        onSaved={() => {
          void loadRoots()
        }}
      />

      <SlidePanel
        open={uploadMonitorOpen}
        onClose={() => setUploadMonitorOpen(false)}
        title="文件监控"
        description="管理目录监控任务和上传结果"
        solid
      >
        {uploadMonitorOpen && (
          <Suspense fallback={<p className="text-sm text-muted-foreground">加载中...</p>}>
            <UploadContent embedded />
          </Suspense>
        )}
      </SlidePanel>

      {rapidStatus && (rapidStatus.running || rapidStatus.processed > 0 || rapidStatus.message) && (
        <Card>
          <CardContent className="flex flex-wrap items-center justify-between gap-3 py-3 text-xs text-muted-foreground">
            <div>
              <span className="font-medium text-foreground">跨账号复制任务</span>
              {rapidStatus.source_name && rapidStatus.target_name ? `：${rapidStatus.source_name} → ${rapidStatus.target_name}` : ""}
              <span className="ml-2">
                已处理 {rapidStatus.processed} 个，成功 {rapidStatus.transferred}，已存在 {rapidStatus.existed}，失败 {rapidStatus.failed}
              </span>
              {rapidStatus.message ? <span className="ml-2">{rapidStatus.message}</span> : null}
            </div>
            {rapidStatus.running && (
              <Button variant="outline" size="xs" onClick={() => void cancelRapidTransfer()}>
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
                停止任务
              </Button>
            )}
          </CardContent>
        </Card>
      )}

      <div className="flex flex-col gap-2 sm:flex-row sm:flex-wrap sm:items-center sm:gap-2.5">
        <SegmentedControl<FileSource>
          value={source}
          onChange={switchSource}
          className="w-fit"
          options={[
            {
              value: "local",
              label: (
                <span className="inline-flex items-center gap-1.5">
                  <HardDrive className="h-3.5 w-3.5" />
                  本地文件
                </span>
              ),
            },
            {
              value: "cloud",
              label: (
                <span className="inline-flex items-center gap-1.5">
                  <Cloud className="h-3.5 w-3.5" />
                  云端存储
                </span>
              ),
            },
          ]}
        />
        <div className="w-full sm:w-56">
          {source === "local" ? (
            <Select
              value={root}
              onValueChange={value => {
                setRoot(value)
                setPath("")
              }}
            >
              <SelectTrigger><SelectValue placeholder="选择本地目录" /></SelectTrigger>
              <SelectContent>
                {roots.local_roots.map(item => (
                  <SelectItem key={item.name} value={item.name}>
                    {item.name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          ) : (
            <Select
              value={driverName}
              onValueChange={value => {
                setDriverName(value)
                setPath("")
              }}
            >
              <SelectTrigger><SelectValue placeholder="选择云端存储" /></SelectTrigger>
              <SelectContent>
                {cloudStorages.map(storage => (
                  <SelectItem key={storage.id} value={storage.id}>
                    {storage.name}（
                    {storage.type === "115"
                      ? `115 · ${storage.role === "admin" ? "管理员" : "访客"}`
                      : storage.type === "openlist"
                        ? "OpenList"
                        : storage.type === "webdav"
                          ? "WebDAV"
                          : String(storage.type).toUpperCase()}
                    ）
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
        </div>
        <div className="relative w-full sm:min-w-52 sm:flex-1">
          <Search
            className="pointer-events-none absolute top-1/2 left-3 h-3.5 w-3.5 -translate-y-1/2 text-muted-foreground"
            aria-hidden="true"
          />
          <Input value={query} onChange={event => setQuery(event.target.value)} placeholder="筛选当前目录" className="pl-9" />
        </div>
      </div>

      {loadError && (
        <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-warning/35 bg-warning/10 px-4 py-2.5 text-xs text-foreground">
          <div className="flex min-w-0 items-center gap-2">
            <AlertCircle className="h-4 w-4 shrink-0 text-warning" />
            <span className="break-words">{loadError}</span>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            {source === "local" && (
              <Button variant="outline" size="xs" onClick={() => setLocalRootsOpen(true)}>
                配置本地根目录
              </Button>
            )}
            <Button variant="outline" size="xs" onClick={() => void loadFiles(source === "cloud")}>
              重试
            </Button>
          </div>
        </div>
      )}

      <FileBrowserCard
        source={source}
        path={path}
        crumbs={crumbs}
        cacheState={cacheState}
        clipboard={clipboard}
        canPaste={canPaste}
        pasting={pasting}
        loading={loading}
        files={files}
        selected={selected}
        selectedFiles={selectedFiles}
        allSelected={allSelected}
        onNavigate={setPath}
        onMakeDir={makeDir}
        onPaste={handlePaste}
        onClearClipboard={handleClearClipboard}
        onRename={rename}
        onTransfer={transfer}
        onOpenOrganizeDialog={openOrganizeDialog}
        onRemove={remove}
        onClearSelection={clearSelection}
        onToggleSelected={toggleSelected}
        onToggleSelectAll={toggleSelectAll}
      />

      <FileOrganizeDialog
        open={organizeDialogOpen}
        source={source}
        selectedCount={selectedFiles.length}
        organizerTasks={organizerTasks}
        availableOrganizerTasks={availableOrganizerTasks}
        selectedOrganizerTask={selectedOrganizerTask}
        organizing={organizing}
        onOpenChange={setOrganizeDialogOpen}
        onSelectTask={setSelectedOrganizerTask}
        onConfirm={() => void runManualOrganize(selectedOrganizerTask, () => setOrganizeDialogOpen(false))}
      />

      <FileOperationMonitorDialog
        open={operationMonitorOpen}
        rapidStatus={rapidStatus}
        operations={operations}
        onOpenChange={setOperationMonitorOpen}
      />
    </div>
  )
}
