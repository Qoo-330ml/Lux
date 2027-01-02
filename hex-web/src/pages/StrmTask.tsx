import { useEffect, useState, useCallback } from "react"
import { Link } from "react-router-dom"
import { AlertTriangle, Clock, Pencil, Play, Plus, Square, Trash2 } from "lucide-react"
import { AlertBanner } from "@/components/ui/alert-banner"
import { AdvancedSection } from "@/components/ui/advanced-section"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { Label } from "@/components/ui/label"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Separator } from "@/components/ui/separator"
import { Switch } from "@/components/ui/switch"
import SlidePanel from "@/components/SlidePanel"
import SchedulePicker from "@/components/SchedulePicker"
import RemoteFolderPicker from "@/components/RemoteFolderPicker"
import { AutoSaveStatus } from "@/components/AutoSaveStatus"
import LifeEventsCard from "./strm/LifeEventsCard"
import { useToast } from "@/lib/toast"
import { apiFetch, hexRoute, isEmbeddedInLux, isUnifiedLuxSpa } from "@/lib/utils"
import {
  type ConfigData,
  type StrmTask,
  defaultConfig,
  effectivePlaybackPort,
  formatCloudDriverDisplayName,
  getErrorMessage,
  hasActiveCloudStorage,
  listCloudDriverOptions,
  mergeDefaults,
  resolveCloudDriverOptionValue,
} from "@/lib/config"
import { useAutoSave } from "@/lib/autoSave"
import { usePolling } from "@/lib/usePolling"

const defaultStrmTask: StrmTask = {
  name: "",
  enabled: true,
  path: "",
  driver_name: "",
  schedule: false,
  cron_expr: "0 */6 * * *",
  mode: "skip",
  output_dir: "",
  strm_format: "pickcode",
  media_type: "auto",
  redirect_port: 0,
  download_metadata: false,
  clean_orphans: true,
  hexpool_exclude: false,
}

function sanitizeConfig(config: ConfigData): ConfigData {
  const sanitized = structuredClone(config)
  sanitized.strm.tasks = sanitized.strm.tasks
    .filter((t: StrmTask) => t.name || t.path)
    .map((t: StrmTask) => ({ ...t, strm_format: t.strm_format || "pickcode" }))
  return sanitized
}

function normalizeStrmTasks(config: ConfigData): ConfigData {
  const normalized = structuredClone(config)
  normalized.strm.tasks = normalized.strm.tasks.map((t: StrmTask) => ({
    ...t,
    strm_format: t.strm_format || "pickcode",
    driver_name: t.driver_name ?? "",
    clean_orphans: t.clean_orphans ?? true,
  }))
  return normalized
}

export default function StrmTaskPage({ embedded = false, configVersion = 0 }: { embedded?: boolean; configVersion?: number } = {}) {
  const [config, setConfig] = useState<ConfigData>(defaultConfig)
  const [strmRunning, setStrmRunning] = useState(false)
  const [singleTaskRunning, setSingleTaskRunning] = useState<number | null>(null)
  const [editingIndex, setEditingIndex] = useState<number | null>(null)
  const { toast } = useToast()
  const [loaded, setLoaded] = useState(false)
  const [configResetKey, setConfigResetKey] = useState(0)
  const [strmMissing, setStrmMissing] = useState<string[]>([])
  const [luxLibraryRoots, setLuxLibraryRoots] = useState<string[]>([])
  const inEmbeddedLux = isEmbeddedInLux()

  const folderBrowseDisabledReason = hasActiveCloudStorage(config)
    ? ""
    : "未配置可用的 115 Cookie 账号或 WebDAV / OpenList 存储，无法浏览云端目录；你仍可手动输入路径。"
  const driverOptions = listCloudDriverOptions(config)

  const showMsg = useCallback((type: "success" | "error", text: string) => {
    toast({ text, variant: type })
  }, [toast])

  useEffect(() => {
    let active = true
    apiFetch("/api/config")
      .then(async r => {
        const data = await r.json().catch(() => ({}))
        if (!r.ok || !data?.data) throw new Error(data?.error || "加载 STRM 配置失败")
        return data
      })
      .then(data => {
        if (!active) return
        setConfig(normalizeStrmTasks(mergeDefaults(data.data)))
        setConfigResetKey(prev => prev + 1)
        setLoaded(true)
      })
      .catch(err => {
        if (active) showMsg("error", getErrorMessage(err, "加载 STRM 配置失败"))
      })
    return () => { active = false }
  }, [showMsg, configVersion])

  useEffect(() => {
    if (!loaded) return
    apiFetch("/api/tasks/strm/check")
      .then(r => (r.ok ? r.json() : null))
      .then(data => {
        if (data) setStrmMissing(data.missing || [])
      })
      .catch(() => undefined)
  }, [loaded])

  useEffect(() => {
    if (!inEmbeddedLux) return
    fetch("/api/v1/admin/libraries", { credentials: "same-origin" })
      .then(r => (r.ok ? r.json() : null))
      .then(data => {
        const libs = Array.isArray(data?.libraries) ? data.libraries : []
        const roots: string[] = []
        for (const lib of libs) {
          if (Array.isArray(lib?.roots)) {
            for (const root of lib.roots) {
              const p = String(root?.canonicalPath || root?.displayPath || "").trim().replace(/\/+$/, "")
              if (p) roots.push(p)
            }
          }
        }
        setLuxLibraryRoots(roots)
      })
      .catch(() => undefined)
  }, [inEmbeddedLux])

  const fetchStrmStatus = useCallback(async (signal?: AbortSignal) => {
    try {
      const r = await apiFetch("/api/tasks/strm/status", { signal })
      if (!r.ok) return
      const data = await r.json()
      if (!data) return
      setStrmRunning(Boolean(data.running))
      if (!data.running) {
        setSingleTaskRunning(null)
      }
    } catch {
      // Ignore transient/aborted status errors.
    }
  }, [])

  useEffect(() => {
    const ac = new AbortController()
    void fetchStrmStatus(ac.signal)
    return () => ac.abort()
  }, [fetchStrmStatus])

  usePolling(signal => fetchStrmStatus(signal), 2000, {
    enabled: strmRunning,
    immediate: false,
  })

  const persistConfig = async (nextConfig: ConfigData) => {
    const res = await apiFetch("/api/config", {
      method: "PUT",
      body: JSON.stringify({ data: sanitizeConfig(nextConfig) }),
    })
    const data = await res.json()
    if (!res.ok) throw new Error(data.error)
    if (data.reload_error) showMsg("error", `配置已保存，但热加载失败: ${data.reload_error}`)
    apiFetch("/api/tasks/strm/check").then(r => r.json()).then(d => setStrmMissing(d.missing || []))
  }

  const autoSaveStatus = useAutoSave(config, persistConfig, {
    enabled: loaded,
    resetKey: configResetKey,
    onError: err => showMsg("error", getErrorMessage(err)),
  })

  const handleGenSingleStrm = async (index: number) => {
    try {
      const res = await apiFetch(`/api/tasks/strm/${index}/run`, { method: "POST" })
      const data = await res.json()
      if (res.status === 409) {
        showMsg("error", data.error)
        return
      }
      if (!res.ok) throw new Error(data.error)
      setSingleTaskRunning(index)
      setStrmRunning(true)
      showMsg("success", data.message)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    }
  }

  const handleCancelStrm = async () => {
    try {
      const res = await apiFetch("/api/tasks/strm/cancel", { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      showMsg("success", data.message)
      setStrmRunning(false)
      setSingleTaskRunning(null)
    } catch (err: unknown) {
      showMsg("error", getErrorMessage(err))
    }
  }

  const addTask = () => {
    const nextIndex = config.strm.tasks.length
    setConfig(prev => {
      const next = structuredClone(prev)
      const taskNumber = next.strm.tasks.length + 1
      next.strm.tasks = [...next.strm.tasks, { ...defaultStrmTask, name: `STRM任务${taskNumber}` }]
      return next
    })
    setEditingIndex(nextIndex)
  }

  const removeTask = (index: number) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      next.strm.tasks = next.strm.tasks.filter((_, i) => i !== index)
      return next
    })
    setEditingIndex(prev => {
      if (prev === null) return null
      if (prev === index) return null
      return prev > index ? prev - 1 : prev
    })
  }

  const updateTask = <K extends keyof StrmTask>(index: number, field: K, value: StrmTask[K]) => {
    setConfig(prev => {
      const next = structuredClone(prev)
      next.strm.tasks[index][field] = value
      return next
    })
  }

  if (!loaded) {
    return (
      <div className="space-y-4">
        <div className="animate-pulse space-y-3">
          <div className="h-7 w-40 rounded-lg bg-muted" />
          <div className="h-52 rounded-2xl bg-muted" />
        </div>
      </div>
    )
  }

  const editingTask = editingIndex !== null ? config.strm.tasks[editingIndex] ?? null : null
  const defaultOutRoot = config.strm.output_dir || "/strm"
  const mainPlaybackPort = effectivePlaybackPort(config)

  return (
    <div className="space-y-4">
      {!embedded && (
        <>
          <div className="flex items-center justify-between gap-3">
            <h2 className="text-lg font-semibold tracking-tight text-foreground">STRM 任务</h2>
            <AutoSaveStatus status={autoSaveStatus} />
          </div>
          <Separator />
        </>
      )}

      {strmMissing.length > 0 && (
        <AlertBanner variant="warning">
          <div className="mb-1 flex items-center gap-2 font-medium">
            <AlertTriangle className="h-3.5 w-3.5" />
            前置配置未完成，暂时无法运行 STRM 任务
          </div>
          <ul className="ml-6 list-disc list-inside space-y-0.5 text-xs">
            {strmMissing.map((m, i) => (
              <li key={i}>{m}</li>
            ))}
          </ul>
          <p className="mt-1.5 text-xs opacity-90">
            请前往{" "}
            <Link to={hexRoute("/settings/general")} className="font-medium underline underline-offset-2">
              {isUnifiedLuxSpa() ? "服务器设置" : "基础与 TMDB"}
            </Link>
            {" "}或{" "}
            <Link to={hexRoute("/storage")} className="font-medium underline underline-offset-2">
              {isUnifiedLuxSpa() ? "115 号池 / 网盘驱动" : "存储与文件"}
            </Link>
            {" "}完成后重试
          </p>
        </AlertBanner>
      )}

      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex min-w-0 flex-1 items-center gap-2">
          <span className="text-xs font-medium text-muted-foreground break-words">
            共 {config.strm.tasks.length} 个 STRM 任务 · 默认输出至{" "}
            <span className="break-all font-mono text-foreground">{defaultOutRoot}</span>
          </span>
        </div>
        <div className="flex items-center gap-2">
          {embedded && <AutoSaveStatus status={autoSaveStatus} />}
          <Button size="xs" onClick={addTask}>
            <Plus className="h-3.5 w-3.5" />新建任务
          </Button>
        </div>
      </div>

      {config.strm.tasks.length === 0 ? (
        <div className="hg-inset-group flex flex-col items-center gap-3 p-8 text-center">
          <EmptyState title="暂无 STRM 生成任务" className="border-0 bg-transparent p-0" />
          <Button size="xs" variant="secondary" className="rounded-full" onClick={addTask}>
            <Plus className="h-3.5 w-3.5" />新建第一个任务
          </Button>
        </div>
      ) : (
        <div className="hg-inset-group divide-y divide-border">
          {config.strm.tasks.map((task, i) => {
            const isThisRunning = singleTaskRunning === i && strmRunning
            const outputPreview = task.output_dir?.trim() || defaultOutRoot
            const normalizedSelfOut = outputPreview.replace(/\/+$/, "")
            const isSharedOutputDir =
              normalizedSelfOut.length > 0 &&
              config.strm.tasks.filter(
                t => (t.output_dir?.trim() || defaultOutRoot).replace(/\/+$/, "") === normalizedSelfOut,
              ).length > 1
            return (
              <div
                key={i}
                className="flex flex-col gap-3 px-4 py-3.5 transition-colors hover:bg-[var(--color-surface-hover)] sm:flex-row sm:items-center sm:justify-between"
              >
                <div className="flex min-w-0 flex-1 items-center gap-3">
                  <Switch
                    checked={task.enabled}
                    onCheckedChange={v => updateTask(i, "enabled", v)}
                    aria-label={`启用 ${task.name || `任务 #${i + 1}`}`}
                  />
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <span className="truncate text-[13.5px] font-semibold text-foreground">
                        {task.name || `STRM 任务 #${i + 1}`}
                      </span>
                      <Badge variant="outline">
                        {formatCloudDriverDisplayName(driverOptions, task.driver_name, "默认存储")}
                      </Badge>
                      {task.schedule && (
                        <Badge variant="primary" className="gap-1">
                          <Clock className="h-2.5 w-2.5" />
                          {task.cron_expr || "定时"}
                        </Badge>
                      )}
                      {!inEmbeddedLux && task.redirect_port > 0 && task.redirect_port !== mainPlaybackPort && (
                        <Badge variant="outline" className="font-mono">
                          :{task.redirect_port}
                        </Badge>
                      )}
                      {inEmbeddedLux && (() => {
                        const normalizedOut = outputPreview.trim().replace(/\/+$/, "")
                        const covered = normalizedOut.length > 0 && luxLibraryRoots.some(
                          root => normalizedOut === root || normalizedOut.startsWith(`${root}/`) || root.startsWith(`${normalizedOut}/`),
                        )
                        return covered ? (
                          <Badge variant="outline" className="border-success/40 text-success">
                            已关联 Lux 媒体库
                          </Badge>
                        ) : (
                          <Link
                            to="/admin/libraries"
                            className="inline-flex items-center rounded-full border border-warning/40 bg-warning/10 px-2 py-0.5 text-[11px] font-medium text-warning hover:underline"
                          >
                            未加入 Lux 媒体库 → 去添加
                          </Link>
                        )
                      })()}
                      {isSharedOutputDir && (
                        <Badge
                          variant="outline"
                          title="多个 STRM 任务共用同一输出目录；系统会自动清理本任务基线已记录的旧 STRM，建议为各任务设置独立输出子目录以获得完整目录对账"
                        >
                          共用输出目录
                        </Badge>
                      )}
                      {task.clean_orphans === false && (
                        <Badge variant="outline">不清理旧 STRM</Badge>
                      )}
                      {task.hexpool_exclude && (
                        <Badge variant="outline">不共享至 HexPool</Badge>
                      )}
                      {!task.enabled && <Badge>已停用</Badge>}
                    </div>
                    <div className="mt-1 truncate font-mono text-xs text-muted-foreground">
                      {task.path || "未选择云端路径"} → {outputPreview}
                    </div>
                  </div>
                </div>

                <div className="flex shrink-0 items-center justify-end gap-1.5">
                  {isThisRunning ? (
                    <Button
                      variant="outline"
                      size="xs"
                      className="border-destructive/30 text-destructive hover:bg-destructive/10"
                      onClick={handleCancelStrm}
                    >
                      <Square className="h-3 w-3" />
                      停止
                    </Button>
                  ) : (
                    <Button
                      variant="outline"
                      size="xs"
                      onClick={() => handleGenSingleStrm(i)}
                      disabled={strmRunning || strmMissing.length > 0}
                      title={strmMissing.length > 0 ? "前置配置未完成，无法运行" : "立即生成 STRM"}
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

      <LifeEventsCard
        config={config}
        autoSaveStatus={autoSaveStatus}
        onUpdateLifeEvents={patch =>
          setConfig(prev => ({
            ...prev,
            strm: {
              ...prev.strm,
              life_events: {
                ...prev.strm.life_events,
                ...patch,
              },
            },
          }))
        }
      />

      <div className="glass-surface rounded-2xl border border-border/65 p-4">
        <div className="flex items-start justify-between gap-3">
          <div className="min-w-0 flex-1 space-y-1">
            <div className="flex flex-wrap items-center gap-2">
              <Trash2 className="h-4 w-4 shrink-0 text-primary" />
              <h2 className="text-[14.5px] font-semibold text-foreground">STRM 删除联动</h2>
              <Badge
                variant={config.emby.delete_remote_115_enabled ? "warning" : "default"}
                className="text-[11px]"
              >
                {config.emby.delete_remote_115_enabled ? "已开启" : "已关闭"}
              </Badge>
            </div>
            <div className="text-[13px] font-medium text-foreground">同步删除远端网盘源文件</div>
            <p className="text-xs text-muted-foreground">
              {inEmbeddedLux
                ? "在 Lux 删除 STRM 媒体条目时，清理直链缓存并将对应 115 云端源文件排入 24 小时延迟清理队列（默认关闭，请谨慎开启）。"
                : "触发 Emby 删除同步时，一并将对应 115 云端源文件排入延迟清理队列（默认关闭，请谨慎开启）。"}
            </p>
          </div>
          <div className="flex shrink-0 items-center pt-0.5">
            <Switch
              aria-label="同步删除远端网盘源文件"
              checked={config.emby.delete_remote_115_enabled}
              onCheckedChange={v =>
                setConfig(prev => ({
                  ...prev,
                  emby: {
                    ...prev.emby,
                    delete_remote_115_enabled: v,
                  },
                }))
              }
            />
          </div>
        </div>
      </div>

      {/* Slide-over Edit Drawer */}
      <SlidePanel
        open={editingIndex !== null && editingTask !== null}
        onClose={() => setEditingIndex(null)}
        title={editingTask ? `编辑 · ${editingTask.name || `STRM 任务 #${(editingIndex ?? 0) + 1}`}` : "编辑 STRM 任务"}
        description="修改后自动保存生效，高级选项按需展开"
        width="520px"
      >
        {editingIndex !== null && editingTask && (
          <div className="space-y-4">
            <div className="flex items-center justify-between">
              <label className="flex cursor-pointer items-center gap-2 text-sm font-medium">
                <Switch
                  checked={editingTask.enabled}
                  onCheckedChange={v => updateTask(editingIndex, "enabled", v)}
                />
                启用任务
              </label>
              <AutoSaveStatus status={autoSaveStatus} />
            </div>

            <div className="space-y-1.5">
              <Label>任务名称</Label>
              <Input
                value={editingTask.name}
                onChange={e => updateTask(editingIndex, "name", e.target.value)}
                placeholder={`STRM任务${editingIndex + 1}`}
              />
            </div>

            {(() => {
              const resolvedDriver = resolveCloudDriverOptionValue(driverOptions, editingTask.driver_name)
              const hasMatchedDriver = resolvedDriver !== "" && driverOptions.some(opt => opt.value === resolvedDriver)
              return (
                <div className="space-y-1.5">
                  <Label>云存储源</Label>
                  <Select
                    value={resolvedDriver || "__default__"}
                    onValueChange={v => updateTask(editingIndex, "driver_name", v === "__default__" ? "" : v)}
                  >
                    <SelectTrigger>
                      <SelectValue placeholder="自动（默认存储）" />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="__default__">自动（优先 115，否则默认云存储）</SelectItem>
                      {driverOptions.map(opt => (
                        <SelectItem key={opt.value} value={opt.value}>{opt.label}</SelectItem>
                      ))}
                      {resolvedDriver && !hasMatchedDriver && (
                        <SelectItem value={resolvedDriver}>{resolvedDriver}（未匹配到已启用配置）</SelectItem>
                      )}
                    </SelectContent>
                  </Select>
                </div>
              )
            })()}

            <div className="space-y-1.5">
              <Label>云端来源目录</Label>
              <RemoteFolderPicker
                value={editingTask.path}
                driverName={editingTask.driver_name || ""}
                placeholder="从云端根目录选择"
                browseDisabledReason={folderBrowseDisabledReason}
                onChange={path => updateTask(editingIndex, "path", path)}
              />
            </div>

            <div className="space-y-1.5">
              <Label>输出子路径</Label>
              <Input
                value={editingTask.output_dir}
                onChange={e => updateTask(editingIndex, "output_dir", e.target.value)}
                placeholder={`留空默认直接输出到 ${defaultOutRoot}（多任务建议填写独立子目录，如 ${defaultOutRoot}/${editingTask.name || "任务名"}）`}
                className="font-mono"
              />
              <p className="text-[11px] text-muted-foreground">
                留空时会直接输出到全局目录 <span className="font-mono text-foreground">{defaultOutRoot}</span>。若配置了多个 STRM 任务，建议各自填写独立子目录，避免目录互相重叠。
              </p>
            </div>

            <AdvancedSection
              title="高级选项"
              summary={`${inEmbeddedLux ? "内置协议 lux://" : `端口 ${editingTask.redirect_port > 0 ? editingTask.redirect_port : `跟随主端口(${mainPlaybackPort})`}`} · ${editingTask.mode === "overwrite" ? "覆盖" : "跳过"} · ${editingTask.schedule ? "已定时" : "手动"}${editingTask.hexpool_exclude ? " · 不入 HexPool" : ""}`}
              contentClassName="space-y-4"
            >
              <div className="grid grid-cols-1 gap-3 sm:grid-cols-2">
                <div className="space-y-1.5">
                  <Label className="text-xs">媒体类型</Label>
                  <Select value={editingTask.media_type || "auto"} onValueChange={v => updateTask(editingIndex, "media_type", v)}>
                    <SelectTrigger><SelectValue /></SelectTrigger>
                    <SelectContent>
                      <SelectItem value="auto">自动判断</SelectItem>
                      <SelectItem value="movie">电影</SelectItem>
                      <SelectItem value="tv">剧集</SelectItem>
                    </SelectContent>
                  </Select>
                </div>
                <div className="space-y-1.5">
                  <Label className="text-xs">文件冲突处理</Label>
                  <Select value={editingTask.mode || "skip"} onValueChange={v => updateTask(editingIndex, "mode", v)}>
                    <SelectTrigger><SelectValue /></SelectTrigger>
                    <SelectContent>
                      <SelectItem value="skip">跳过已存在</SelectItem>
                      <SelectItem value="overwrite">覆盖已存在</SelectItem>
                    </SelectContent>
                  </Select>
                </div>
                {inEmbeddedLux ? (
                  <div className="sm:col-span-2 rounded-lg border border-border/70 bg-muted/30 px-3 py-2 text-xs text-muted-foreground">
                    当前为 Lux 内嵌模式，生成的 <span className="font-mono text-foreground">.strm</span> 自动使用零依赖内置协议 <span className="font-mono text-foreground">lux://</span>，无需配置独立 302 跳转端口。
                  </div>
                ) : (
                  <div className="space-y-1.5 sm:col-span-2">
                    <Label className="text-xs">302 跳转端口（留空跟随主端口 {mainPlaybackPort}）</Label>
                    <Input
                      type="number"
                      min={1}
                      max={65535}
                      value={editingTask.redirect_port > 0 ? editingTask.redirect_port : ""}
                      placeholder={`跟随主端口（当前 ${mainPlaybackPort}）`}
                      onChange={e => {
                        const raw = e.target.value.trim()
                        if (!raw) {
                          updateTask(editingIndex, "redirect_port", 0)
                          return
                        }
                        const parsed = Math.trunc(Number(raw))
                        if (Number.isFinite(parsed) && parsed >= 0 && parsed <= 65535) {
                          updateTask(editingIndex, "redirect_port", parsed)
                        }
                      }}
                      className="font-mono"
                    />
                    <p className="text-[11px] text-muted-foreground">
                      留空时自动跟随系统「主 302 播放端口」（当前 {mainPlaybackPort}）；仅需为附加 Emby 等场景单独指定端口时填写。
                    </p>
                  </div>
                )}
              </div>

              <div className="divide-y divide-border overflow-hidden rounded-xl border border-border bg-secondary/25">
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
                  <div className="min-w-0 flex-1">
                    <div>自动清理已移走或删除的旧 STRM</div>
                    <div className="text-[11px] text-muted-foreground">
                      在 115 移动、重命名或删除媒体文件后，自动移除本地残留的旧 .strm 文件并清理空目录
                    </div>
                  </div>
                  <Switch
                    checked={editingTask.clean_orphans !== false}
                    onCheckedChange={v => updateTask(editingIndex, "clean_orphans", v)}
                  />
                </label>
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
                  <span>同步下载元数据（字幕 / NFO / 海报）</span>
                  <Switch
                    checked={editingTask.download_metadata}
                    onCheckedChange={v => updateTask(editingIndex, "download_metadata", v)}
                  />
                </label>
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
                  <div className="min-w-0 flex-1">
                    <div>加入 HexPool 共享池</div>
                    <div className="text-[11px] text-muted-foreground">
                      关闭后仅用于生成 STRM，不上报至 HexPool（适合私人视频、学习课程等非影视目录）
                    </div>
                  </div>
                  <Switch
                    checked={!editingTask.hexpool_exclude}
                    onCheckedChange={v => updateTask(editingIndex, "hexpool_exclude", !v)}
                  />
                </label>
                <label className="flex cursor-pointer items-center justify-between gap-3 px-3.5 py-2.5 text-sm">
                  <span className="flex items-center gap-1.5">
                    <Clock className="h-3.5 w-3.5 text-muted-foreground" />
                    定时执行
                  </span>
                  <Switch
                    checked={editingTask.schedule}
                    onCheckedChange={v => updateTask(editingIndex, "schedule", v)}
                  />
                </label>
              </div>

              {editingTask.schedule && (
                <SchedulePicker
                  schedule={editingTask.schedule}
                  cronExpr={editingTask.cron_expr || "0 */6 * * *"}
                  onScheduleChange={v => updateTask(editingIndex, "schedule", v)}
                  onCronExprChange={v => updateTask(editingIndex, "cron_expr", v)}
                  noHeader
                />
              )}
            </AdvancedSection>

            <div className="flex items-center justify-between border-t border-border pt-4">
              <Button
                type="button"
                variant="ghost"
                size="sm"
                className="text-destructive hover:bg-destructive/10 hover:text-destructive"
                onClick={() => removeTask(editingIndex)}
              >
                <Trash2 className="h-3.5 w-3.5" />
                删除任务
              </Button>
              <Button type="button" size="sm" onClick={() => setEditingIndex(null)}>
                完成
              </Button>
            </div>
          </div>
        )}
      </SlidePanel>
    </div>
  )
}
