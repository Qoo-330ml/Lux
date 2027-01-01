import { useEffect, useMemo, useState, useCallback } from "react"
import { useNavigate } from "react-router-dom"
import { Clock, FolderTree, Layers, Pencil, Play, Plus, Square } from "lucide-react"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Switch } from "@/components/ui/switch"
import SlidePanel from "@/components/SlidePanel"
import EpisodePlanDrawer from "@/components/EpisodePlanDrawer"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import { useToast } from "@/lib/toast"
import { apiFetch, hexRoute } from "@/lib/utils"
import { formatCloudDriverDisplayName, getErrorMessage, hasActiveCloudStorage, listCloudDriverOptions } from "@/lib/config"
import { useAutoSave } from "@/lib/autoSave"
import { usePolling } from "@/lib/usePolling"
import { useServerEvent } from "@/lib/sse"
import { defaultTask, noStrmTasks, organizerRecordFetchLimit } from "./organizer/constants"
import { normalizeOrganizerConfig } from "./organizer/config"
import type { LocalMetadataConfig, OrganizerConfig, OrganizerRecord, OrganizerTask } from "./organizer/types"
import TaskCard from "./organizer/TaskCard"
import MetadataSettingsDialog from "./organizer/MetadataSettingsDialog"
import RecordsPanel from "./organizer/RecordsPanel"
import ReorganizeDialog from "./organizer/ReorganizeDialog"

function localModeLabel(mode?: string) {
  if (mode === "move") return "本地移动"
  if (mode === "hardlink") return "本地硬链"
  return "本地复制"
}

export default function OrganizerPage({ embedded = false, configVersion = 0 }: { embedded?: boolean; configVersion?: number } = {}) {
  const navigate = useNavigate()
  const [config, setConfig] = useState<OrganizerConfig | null>(null)
  const [loaded, setLoaded] = useState(false)
  const [configResetKey, setConfigResetKey] = useState(0)
  const [editingIndex, setEditingIndex] = useState<number | null>(null)
  const [metadataSettingsTask, setMetadataSettingsTask] = useState<number | null>(null)
  const [running, setRunning] = useState(false)
  const [runningIndex, setRunningIndex] = useState<number | null>(null)
  const { toast } = useToast()
  const [records, setRecords] = useState<OrganizerRecord[]>([])
  const [recordsLoading, setRecordsLoading] = useState(false)
  const [reorganizeTarget, setReorganizeTarget] = useState<{ record: OrganizerRecord; records: OrganizerRecord[] } | null>(null)
  const [episodePlanOpen, setEpisodePlanOpen] = useState(false)
  const [initialPlanKey, setInitialPlanKey] = useState<string | undefined>(undefined)
  const [planCount, setPlanCount] = useState(0)
  const strmTasks = useMemo(() => (Array.isArray(config?.strm?.tasks) ? config.strm.tasks : noStrmTasks), [config])

  const showMsg = useCallback((type: "success" | "error", text: string) => {
    toast({ text, variant: type })
  }, [toast])

  useEffect(() => {
    let active = true
    apiFetch("/api/config")
      .then(async r => {
        const data = await r.json().catch(() => ({}))
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载整理配置失败")
        return data
      })
      .then(data => {
        if (!active) return
        const raw = normalizeOrganizerConfig(data.data)
        setConfig(raw)
        setConfigResetKey(prev => prev + 1)
        setLoaded(true)
      })
      .catch(err => {
        if (active) showMsg("error", getErrorMessage(err, "加载整理配置失败"))
      })
    return () => { active = false }
  }, [showMsg, configVersion])

  const fetchRecords = useCallback(async () => {
    setRecordsLoading(true)
    try {
      const res = await apiFetch(`/api/organizer/records?page=1&limit=${organizerRecordFetchLimit}`)
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      setRecords(Array.isArray(data.records) ? data.records : [])
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    } finally {
      setRecordsLoading(false)
    }
  }, [showMsg])

  const fetchPlanCount = useCallback(async () => {
    try {
      const res = await apiFetch("/api/organizer/plans")
      if (!res.ok) return
      const data = await res.json().catch(() => ({}))
      setPlanCount(Array.isArray(data.plans) ? data.plans.length : 0)
    } catch {
      // Ignore transient plan summary lookup failures.
    }
  }, [])

  useEffect(() => {
    const start = setTimeout(() => {
      void fetchRecords()
      void fetchPlanCount()
    }, 0)
    return () => clearTimeout(start)
  }, [fetchRecords, fetchPlanCount])

  useServerEvent(["downloads"], () => {
    void fetchPlanCount()
  })

  useEffect(() => {
    const onLinkSubmitted = (event: Event) => {
      const detail = (event as CustomEvent<{ plan_key?: string }>).detail
      void fetchRecords()
      void fetchPlanCount()
      if (detail?.plan_key) {
        setInitialPlanKey(detail.plan_key)
        setEpisodePlanOpen(true)
      }
    }
    window.addEventListener("hexgate:link-submitted", onLinkSubmitted)
    return () => window.removeEventListener("hexgate:link-submitted", onLinkSubmitted)
  }, [fetchPlanCount, fetchRecords])

  usePolling(
    signal =>
      apiFetch("/api/tasks/organizer/status", { signal })
        .then(r => (r.ok ? r.json() : null))
        .then(data => {
          if (!data) return
          setRunning(Boolean(data.running))
          setRunningIndex(data.running ? data.task_index : null)
        }),
    running ? 2500 : 15_000,
  )

  const updateTask = useCallback(<K extends keyof OrganizerTask,>(index: number, field: K, value: OrganizerTask[K]) => {
    setConfig(prev => {
      if (!prev) return prev
      const tasks = [...prev.organizer.tasks]
      tasks[index] = { ...tasks[index], [field]: value }
      return { ...prev, organizer: { ...prev.organizer, tasks } }
    })
  }, [])

  const updateTaskFields = useCallback((index: number, values: Partial<OrganizerTask>) => {
    setConfig(prev => {
      if (!prev) return prev
      const tasks = [...prev.organizer.tasks]
      tasks[index] = { ...tasks[index], ...values }
      return { ...prev, organizer: { ...prev.organizer, tasks } }
    })
  }, [])

  const updateTaskMetadata = useCallback(<K extends keyof LocalMetadataConfig,>(index: number, field: K, value: LocalMetadataConfig[K]) => {
    setConfig(prev => {
      if (!prev) return prev
      const tasks = [...prev.organizer.tasks]
      tasks[index] = {
        ...tasks[index],
        metadata: { ...defaultTask.metadata, ...tasks[index].metadata, [field]: value },
      }
      return { ...prev, organizer: { ...prev.organizer, tasks } }
    })
  }, [])

  const closeMetadataSettings = useCallback(() => setMetadataSettingsTask(null), [])

  const addTask = useCallback(() => {
    setConfig(prev => {
      if (!prev) return prev
      const nextIdx = prev.organizer.tasks.length
      setEditingIndex(nextIdx)
      return {
        ...prev,
        organizer: {
          ...prev.organizer,
          tasks: [...prev.organizer.tasks, { ...defaultTask, name: `整理任务 #${nextIdx + 1}` }],
        },
      }
    })
  }, [])

  const removeTask = useCallback((index: number) => {
    setConfig(prev => prev && ({
      ...prev,
      organizer: { ...prev.organizer, tasks: prev.organizer.tasks.filter((_: OrganizerTask, i: number) => i !== index) },
    }))
    setEditingIndex(prev => {
      if (prev === null) return null
      if (prev === index) return null
      return prev > index ? prev - 1 : prev
    })
  }, [])

  const persistConfig = async (nextConfig: OrganizerConfig) => {
    const res = await apiFetch("/api/config", {
      method: "PUT",
      body: JSON.stringify({ data: nextConfig }),
    })
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    if (data.reload_error) showMsg("error", `配置已保存，但热加载失败: ${data.reload_error}`)
  }

  const autoSaveStatus = useAutoSave(config, async value => {
    if (value) await persistConfig(value)
  }, {
    enabled: loaded,
    resetKey: configResetKey,
    onError: err => showMsg("error", getErrorMessage(err)),
  })

  const runTask = useCallback(async (index: number) => {
    try {
      const res = await apiFetch(`/api/tasks/organizer/${index}/run`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      showMsg("success", data.message)
      setRunning(true)
      setRunningIndex(index)
      setTimeout(fetchRecords, 1200)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    }
  }, [fetchRecords, showMsg])

  const openReorganize = useCallback((record: OrganizerRecord, batch: OrganizerRecord[] = [record]) => {
    setReorganizeTarget({ record, records: batch })
  }, [])

  const closeReorganize = useCallback(() => {
    setReorganizeTarget(null)
  }, [])

  const cancelTask = useCallback(async () => {
    try {
      const res = await apiFetch("/api/tasks/organizer/cancel", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      showMsg("success", data.message)
      setRunning(false)
      setRunningIndex(null)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    }
  }, [showMsg])

  if (!config) {
    return <div className="h-48 animate-pulse rounded-2xl bg-muted" />
  }

  const tasks: OrganizerTask[] = config.organizer.tasks
  const editingTask = editingIndex !== null ? tasks[editingIndex] ?? null : null
  const folderBrowseDisabledReason = hasActiveCloudStorage(config)
    ? ""
    : "未配置可用的 115 Cookie 账号或 WebDAV / OpenList 存储，无法浏览云端目录；你仍可手动输入路径。"
  const driverOptions = listCloudDriverOptions(config)

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        {embedded ? (
          <span className="text-xs font-medium text-muted-foreground">
            共 {tasks.length} 个识别整理任务
          </span>
        ) : (
          <h2 className="text-lg font-semibold tracking-tight text-foreground">识别整理</h2>
        )}
        <div className="flex flex-wrap items-center gap-2">
          <AutoSaveStatus status={autoSaveStatus} />
          <Button
            size="xs"
            variant="outline"
            onClick={() => navigate(hexRoute("/rules"))}
            title="独立配置电影/剧集精细分类目录、全局重命名结构与自定义模板"
          >
            <FolderTree className="h-3.5 w-3.5" />
            分类与命名
          </Button>
          {planCount > 0 && (
            <Button
              size="xs"
              variant="outline"
              onClick={() => {
                setInitialPlanKey(undefined)
                setEpisodePlanOpen(true)
              }}
              title="查看或微调三坐标（源→入库→TMDB 规范）逐集整理计划"
            >
              <Layers className="h-3.5 w-3.5" />
              整理计划
              <Badge variant="default" className="ml-0.5 px-1.5 py-0 text-[10px]">
                {planCount}
              </Badge>
            </Button>
          )}
          <Button size="xs" onClick={addTask}>
            <Plus className="h-3.5 w-3.5" />新建任务
          </Button>
        </div>
      </div>

      {tasks.length === 0 ? (
        <div className="hg-inset-group flex flex-col items-center gap-3 p-8 text-center">
          <EmptyState title="暂无识别整理任务" className="border-0 bg-transparent p-0" />
          <Button size="xs" variant="secondary" className="rounded-full" onClick={addTask}>
            <Plus className="h-3.5 w-3.5" />新建整理任务
          </Button>
        </div>
      ) : (
        <div className="hg-inset-group divide-y divide-border">
          {tasks.map((task, i) => {
            const isThisRunning = running && runningIndex === i
            const destSummary = [task.movie_dest_path, task.tv_dest_path].filter(Boolean).join(" · ") || "未设目标目录"
            return (
              <div
                key={i}
                className="flex flex-col gap-3 px-4 py-3.5 transition-colors hover:bg-[var(--color-surface-hover)] sm:flex-row sm:items-center sm:justify-between"
              >
                <div className="flex min-w-0 flex-1 items-center gap-3">
                  <Switch
                    checked={task.enabled}
                    onCheckedChange={v => updateTask(i, "enabled", v)}
                    aria-label={`启用 ${task.name || `整理任务 #${i + 1}`}`}
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="truncate text-[13.5px] font-semibold text-foreground">
                        {task.name || `整理任务 #${i + 1}`}
                      </span>
                      <Badge variant="primary">
                        {task.task_type === "local" ? localModeLabel(task.local_mode) : formatCloudDriverDisplayName(driverOptions, task.driver_name, "云端整理")}
                      </Badge>
                      {task.task_type === "cloud" && task.auto_generate_strm && (
                        <Badge variant="success">自动 STRM</Badge>
                      )}
                      {task.schedule && (
                        <Badge variant="outline" className="gap-1">
                          <Clock className="h-2.5 w-2.5" />
                          {task.cron_expr || "定时"}
                        </Badge>
                      )}
                      {task.dry_run && <Badge variant="warning">演练</Badge>}
                      {!task.enabled && <Badge>已停用</Badge>}
                    </div>
                    <div className="mt-1 truncate font-mono text-xs text-muted-foreground">
                      {task.source_path || "未选择来源目录"} → {destSummary}
                    </div>
                  </div>
                </div>

                <div className="flex shrink-0 items-center justify-end gap-1.5">
                  {isThisRunning ? (
                    <Button
                      variant="outline"
                      size="xs"
                      className="border-destructive/30 text-destructive hover:bg-destructive/10"
                      onClick={cancelTask}
                    >
                      <Square className="h-3 w-3" />
                      停止
                    </Button>
                  ) : (
                    <Button
                      variant="outline"
                      size="xs"
                      onClick={() => runTask(i)}
                      disabled={running}
                    >
                      <Play className="h-3 w-3" />
                      运行
                    </Button>
                  )}
                  <Button
                    variant="ghost"
                    size="xs"
                    onClick={() => setEditingIndex(i)}
                  >
                    <Pencil className="h-3.5 w-3.5" />
                    编辑
                  </Button>
                </div>
              </div>
            )
          })}
        </div>
      )}

      {/* Slide-over Edit Drawer */}
      <SlidePanel
        open={editingIndex !== null && editingTask !== null}
        onClose={() => setEditingIndex(null)}
        title={editingTask ? `编辑 · ${editingTask.name || `整理任务 #${(editingIndex ?? 0) + 1}`}` : "编辑整理任务"}
        description="修改后自动保存生效，命名规则与定时配置位于高级选项"
        width="560px"
      >
        {editingIndex !== null && editingTask && (
          <TaskCard
            index={editingIndex}
            task={editingTask}
            driverOptions={driverOptions}
            strmTasks={strmTasks}
            folderBrowseDisabledReason={folderBrowseDisabledReason}
            onUpdateTask={updateTask}
            onUpdateTaskFields={updateTaskFields}
            onUpdateTaskMetadata={updateTaskMetadata}
            onRemoveTask={removeTask}
            onOpenMetadataSettings={setMetadataSettingsTask}
            onDone={() => setEditingIndex(null)}
          />
        )}
      </SlidePanel>

      <MetadataSettingsDialog
        taskIndex={metadataSettingsTask}
        tasks={tasks}
        onUpdateTaskMetadata={updateTaskMetadata}
        onClose={closeMetadataSettings}
      />

      <RecordsPanel
        records={records}
        recordsLoading={recordsLoading}
        onRefresh={fetchRecords}
        onReorganize={openReorganize}
      />

      {reorganizeTarget && (
        <ReorganizeDialog
          target={reorganizeTarget}
          onClose={closeReorganize}
          onSubmitted={fetchRecords}
          showMsg={showMsg}
        />
      )}

      <EpisodePlanDrawer
        open={episodePlanOpen}
        onOpenChange={setEpisodePlanOpen}
        initialPlanKey={initialPlanKey}
        onPlansCountChange={setPlanCount}
      />
    </div>
  )
}
