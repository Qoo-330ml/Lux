import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card"
import { Button } from "@/components/ui/button"
import { Badge } from "@/components/ui/badge"
import { EmptyState } from "@/components/ui/empty-state"
import { FilterRow, type FilterOption } from "@/components/ui/filter-row"
import { Pagination } from "@/components/ui/pagination"
import { Separator } from "@/components/ui/separator"
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select"
import { Table, TableCell, TableHead, TableHeaderCell, TableRow, TableWrap } from "@/components/ui/table"
import { apiFetch } from "@/lib/utils"
import { strip115CookieAppSuffix } from "@/lib/config"
import { usePolling } from "@/lib/usePolling"
import { uiStyles } from "@/lib/ui-style"
import {
  List,
  FileText,
  Radio,
  CloudUpload,
  Play,
  RefreshCw,
  Loader2,
  Pencil,
  Plus,
  Filter,
  Trash2,
  Square,
  Zap,
  RotateCcw,
} from "lucide-react"
import UploadTaskDrawer from "@/components/UploadTaskDrawer"
import { getErrorMessage } from "@/lib/config"
import UploadRecordStatus from "@/features/upload/UploadRecordStatus"
import type { TaskProgress, UploadRecord, UploadTask } from "@/features/upload/types"
import { formatSize, formatTime, relativeTime, stableNegativeId, uploadFilterClass } from "@/features/upload/uploadUtils"

function canRetryRecord(record: UploadRecord) {
  return record.id > 0 && (record.status === "failed" || (record.status === "skipped" && record.message === "远程目录不存在"))
}

type UploadPageProps = {
  embedded?: boolean
}

export function UploadContent({ embedded = false }: UploadPageProps) {
  const [tasks, setTasks] = useState<UploadTask[]>([])
  const [progressMap, setProgressMap] = useState<Record<number, TaskProgress>>({})
  const [records, setRecords] = useState<UploadRecord[]>([])
  const [recordsTotal, setRecordsTotal] = useState(0)
  const [recordsPage, setRecordsPage] = useState(1)
  const [statusFilter, setStatusFilter] = useState("")
  const [clearScope, setClearScope] = useState<"all" | "uploaded">("uploaded")
  const [clearingRecords, setClearingRecords] = useState(false)
  const [retryingRecordId, setRetryingRecordId] = useState<number | null>(null)
  const [loading, setLoading] = useState(true)
  const [drawerOpen, setDrawerOpen] = useState(false)
  const [editingTaskIndex, setEditingTaskIndex] = useState<number | null>(null)
  const recordsAbortRef = useRef<AbortController | null>(null)
  const recordsSeqRef = useRef(0)

  const fetchTasks = useCallback(async () => {
    try {
      const res = await apiFetch("/api/tasks/upload")
      if (!res.ok) return
      const data = await res.json()
      setTasks(data.tasks || [])
    } catch {
      // Ignore transient task list failures.
    } finally {
      setLoading(false)
    }
  }, [])

  const fetchProgress = useCallback(async (signal?: AbortSignal) => {
    try {
      const res = await apiFetch("/api/tasks/upload/progress", { signal })
      if (!res.ok) return
      const data = await res.json()
      setProgressMap(data || {})
    } catch {
      // Ignore transient progress failures; the next poll can recover.
    }
  }, [])

  const fetchRecords = useCallback(async (signal?: AbortSignal, pageOverride?: number) => {
    const seq = ++recordsSeqRef.current
    recordsAbortRef.current?.abort()
    const controller = new AbortController()
    recordsAbortRef.current = controller

    const onExternalAbort = () => controller.abort()
    if (signal) {
      if (signal.aborted) {
        controller.abort()
      } else {
        signal.addEventListener("abort", onExternalAbort, { once: true })
      }
    }

    try {
      const targetPage = pageOverride ?? recordsPage
      const params = new URLSearchParams()
      params.set("page", String(targetPage))
      params.set("limit", "50")
      if (statusFilter) params.set("status", statusFilter)
      const res = await apiFetch(`/api/upload/records?${params}`, { signal: controller.signal })
      if (!res.ok) return
      const data = await res.json()
      if (recordsSeqRef.current !== seq || controller.signal.aborted) return
      setRecords(data.records || [])
      setRecordsTotal(data.total || 0)
    } catch {
      // Ignore transient record failures; the next poll can recover.
    } finally {
      if (signal) {
        signal.removeEventListener("abort", onExternalAbort)
      }
      if (recordsAbortRef.current === controller) {
        recordsAbortRef.current = null
      }
    }
  }, [recordsPage, statusFilter])

  useEffect(() => {
    const start = setTimeout(() => {
      fetchTasks()
    }, 0)
    return () => clearTimeout(start)
  }, [fetchTasks])

  const hasRunningUploads = tasks.some(t => {
    const progress = progressMap[t.index]
    return progress?.running || t.running
  })

  // 无上传任务时不轮询进度；空闲时降至 15s，有活跃上传任务时恢复 2s 高频进度刷新
  usePolling(signal => fetchProgress(signal), hasRunningUploads ? 2000 : 15_000, {
    enabled: tasks.length > 0,
    immediate: false,
  })

  useEffect(() => {
    const start = setTimeout(() => {
      void fetchRecords()
    }, 0)
    return () => {
      clearTimeout(start)
      recordsSeqRef.current += 1
      recordsAbortRef.current?.abort()
      recordsAbortRef.current = null
    }
  }, [fetchRecords])

  // 有正在运行的上传任务时才轮询上传记录
  usePolling(signal => fetchRecords(signal), 2000, { enabled: hasRunningUploads, immediate: false })

  const handleRunTask = async (index: number) => {
    try {
      const res = await apiFetch(`/api/tasks/upload/${index}/run`, { method: "POST" })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "启动上传任务失败")
      fetchTasks()
      fetchProgress()
    } catch (err: unknown) {
      alert(getErrorMessage(err, "启动上传任务失败"))
    }
  }

  const handleCancelTask = async (index: number) => {
    try {
      const res = await apiFetch(`/api/tasks/upload/${index}/cancel`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      fetchTasks()
      fetchProgress()
    } catch (err: unknown) {
      alert(getErrorMessage(err, "停止失败"))
    }
  }

  const handleDeleteTask = async (index: number) => {
    const task = tasks.find(t => t.index === index)
    const taskName = task?.name || `任务 #${index + 1}`
    if (!confirm(`确定要删除上传任务「${taskName}」吗？`)) return
    try {
      const res = await apiFetch(`/api/tasks/upload/${index}`, { method: "DELETE" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      fetchTasks()
      fetchProgress()
    } catch (err: unknown) {
      alert(getErrorMessage(err, "删除失败"))
    }
  }

  const handleClearRecords = async () => {
    const label = clearScope === "uploaded" ? "成功结果" : "所有结果"
    if (!confirm(`确定要清空${label}吗？`)) return
    setClearingRecords(true)
    try {
      const res = await apiFetch(`/api/upload/records?scope=${clearScope}`, { method: "DELETE" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      if (recordsPage !== 1) {
        setRecordsPage(1)
      } else {
        void fetchRecords(undefined, 1)
      }
    } catch (err: unknown) {
      alert(getErrorMessage(err, "清空失败"))
    } finally {
      setClearingRecords(false)
    }
  }

  const handleRetryRecord = async (record: UploadRecord) => {
    setRetryingRecordId(record.id)
    try {
      const res = await apiFetch(`/api/upload/records/${record.id}/retry`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error)
      fetchTasks()
      fetchProgress()
    } catch (err: unknown) {
      alert(getErrorMessage(err, "重试失败"))
    } finally {
      setRetryingRecordId(null)
    }
  }

  const inProgressRecords = useMemo(() => {
    if (statusFilter && statusFilter !== "uploading" && statusFilter !== "pending" && statusFilter !== "canceled") {
      return []
    }
    const list: UploadRecord[] = []
    for (const progress of Object.values(progressMap)) {
      if (progress.files) {
        progress.files.forEach((file, fi) => {
          if (file.status === "uploading" || file.status === "pending" || file.status === "canceled") {
            if (statusFilter && file.status !== statusFilter) return
            list.push({
              id: stableNegativeId(`${progress.task_name}:${file.rel_path}:${fi}`),
              task_name: progress.task_name,
              file_name: file.rel_path.split("/").pop() || file.rel_path,
              file_path: file.rel_path,
              remote_path: "",
              file_size: file.size,
              sha1: "",
              status: file.status,
              upload_type: "",
              message: file.message,
              created_at: progress.start_time || file.mod_time || "",
            })
          }
        })
      }
    }
    return list
  }, [progressMap, statusFilter])

  const allRecords = useMemo(() => {
    const combined = recordsPage === 1 ? [...inProgressRecords, ...records] : [...records]
    combined.sort((a, b) => new Date(b.created_at).getTime() - new Date(a.created_at).getTime())
    return combined
  }, [inProgressRecords, records, recordsPage])

  const allRecordsTotal = recordsTotal + inProgressRecords.length

  if (loading) {
    return (
      <div className="space-y-6">
        {!embedded && <h2 className="text-lg font-semibold tracking-tight text-foreground">文件监控</h2>}
        <p className="text-muted-foreground">加载中...</p>
      </div>
    )
  }

  const runningTasks = tasks.filter((t) => {
    const progress = progressMap[t.index]
    return progress?.running || t.running
  })
  const statusOptions: FilterOption[] = ["", "uploaded", "failed"].map(status => ({
    value: status,
    activeClass: status ? uploadFilterClass[status] : "bg-primary/10",
    label: status === "" ? "全部" : status === "uploaded" ? "成功" : "失败",
  }))

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-3">
        {embedded ? (
          <div className="flex items-center gap-2.5">
            <h3 className="text-[15px] font-semibold tracking-tight text-foreground">上传监控任务</h3>
            <span className="rounded-full bg-secondary px-2 py-0.5 text-[11px] font-medium text-muted-foreground tabular-nums">
              {tasks.length} 项
            </span>
            {runningTasks.length > 0 && (
              <Badge variant="blue">
                <Loader2 className="h-3 w-3 animate-spin" />
                {runningTasks.length} 个运行中
              </Badge>
            )}
          </div>
        ) : (
          <div>
            <h2 className="text-lg font-semibold tracking-tight text-foreground">文件监控</h2>
          </div>
        )}
        <div className="flex items-center gap-2">
          <Button variant="outline" size="xs" onClick={() => { fetchTasks(); fetchProgress(); fetchRecords(); }}>
            <RefreshCw className="h-3.5 w-3.5" /> 刷新
          </Button>
          <Button size="xs" onClick={() => { setEditingTaskIndex(null); setDrawerOpen(true) }}>
            <Plus className="h-3.5 w-3.5" /> 新建上传任务
          </Button>
        </div>
      </div>

      {!embedded && <Separator />}

      <section className="space-y-3">
        {!embedded && (
          <div className="flex items-center gap-2">
            <List className="h-5 w-5 text-muted-foreground" />
            <h3 className="text-base font-semibold text-muted-foreground">任务栏</h3>
            {runningTasks.length > 0 && (
              <Badge variant="blue">
                <Loader2 className="h-3 w-3 animate-spin" />
                {runningTasks.length} 个运行中
              </Badge>
            )}
          </div>
        )}
        {tasks.length === 0 ? (
          <div className="hg-inset-group flex flex-col items-center gap-3 p-8 text-center">
            <EmptyState title="暂无上传监控任务" className="border-0 bg-transparent p-0" />
            <Button size="xs" variant="secondary" className="rounded-full" onClick={() => { setEditingTaskIndex(null); setDrawerOpen(true) }}>
              <Plus className="h-3.5 w-3.5" /> 新建上传任务
            </Button>
          </div>
        ) : (
          <div className="space-y-3">
            {tasks.map((task) => {
              const progress = progressMap[task.index]
              const isRunning = progress?.running || task.running

              return (
                <div key={task.index} className={`${uiStyles.glassSubtle} bg-card`}>
                    <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-2 p-3">
                      <div className="flex items-center gap-3 min-w-0">
                        <div className="shrink-0">
                          {isRunning ? (
                            <Loader2 className="h-5 w-5 text-info animate-spin" />
                          ) : (
                            <FileText className="h-5 w-5 text-muted-foreground" />
                          )}
                        </div>
                        <div className="min-w-0 flex-1">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span className="max-w-full truncate font-medium text-sm">
                              {task.name || `任务 #${task.index + 1}`}
                            </span>
                            {!task.enabled && (
                              <Badge>未启用</Badge>
                            )}
                            {task.watch && task.enabled && (
                              <Badge variant="success">
                                <Radio className="h-3 w-3" />
                                监控中
                              </Badge>
                            )}
                            {task.rapid_upload && task.enabled && (
                              <Badge
                                variant="teal"
                                title={
                                  task.rapid_cooldown_mode === "immediate"
                                    ? "秒传未命中时不冷却，推迟到本批队尾立即转普通上传"
                                    : task.rapid_cooldown_mode === "rapid_only"
                                      ? "仅尝试秒传，未命中时跳过普通上传"
                                      : `秒传未命中后独立延迟冷却重试（${
                                          task.rapid_cooldown_minutes && task.rapid_cooldown_minutes.length > 0
                                            ? task.rapid_cooldown_minutes.join("/")
                                            : "30/90"
                                        } 分钟），不阻塞队列其他文件`
                                }
                              >
                                <Zap className="h-3 w-3" />
                                {task.rapid_cooldown_mode === "immediate"
                                  ? "秒传·免冷却"
                                  : task.rapid_cooldown_mode === "rapid_only"
                                    ? "仅秒传"
                                    : task.rapid_cooldown_minutes && task.rapid_cooldown_minutes.length > 0
                                      ? `秒传·${task.rapid_cooldown_minutes.join("/")}m`
                                      : "秒传"}
                              </Badge>
                            )}
                            {task.driver_name?.trim() && (
                              <Badge variant="outline">{strip115CookieAppSuffix(task.driver_name) || task.driver_name.trim()}</Badge>
                            )}
                            {task.generate_strm && task.enabled && (
                              <Badge variant="blue">STRM</Badge>
                            )}
                            {task.delete_after_upload && (
                              <Badge variant="warning" title="上传成功或云端 SHA1 一致后删除本地文件并清理空子目录">
                                传完清理
                              </Badge>
                            )}
                            {task.include_exts && task.include_exts.length > 0 && (
                              <Badge variant="outline" title={`仅上传: ${task.include_exts.join(", ")}`}>
                                仅含 {task.include_exts.length} 类后缀
                              </Badge>
                            )}
                            {task.exclude_exts && task.exclude_exts.length > 0 && (
                              <Badge variant="outline" title={`排除: ${task.exclude_exts.join(", ")}`}>
                                排除 {task.exclude_exts.length} 类后缀
                              </Badge>
                            )}
                            {task.exclude_dirs && task.exclude_dirs.length > 0 && (
                              <Badge variant="outline" title={`排除目录: ${task.exclude_dirs.join(", ")}`}>
                                排除 {task.exclude_dirs.length} 个目录
                              </Badge>
                            )}
                            {isRunning && (
                              <Badge variant="blue">运行中</Badge>
                            )}
                          </div>
                          <div className="text-xs text-muted-foreground mt-0.5 truncate">
                            {task.local_path} → {task.remote_path}
                          </div>
                        </div>
                      </div>
                      <div className="flex w-full flex-wrap items-center justify-between gap-x-2 gap-y-2 sm:w-auto sm:flex-nowrap sm:justify-end shrink-0">
                        {progress && progress.total > 0 ? (
                          <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1 sm:gap-3 text-xs sm:mr-2 tabular-nums">
                            <span className="whitespace-nowrap text-success">✓ {progress.completed}</span>
                            <span className="whitespace-nowrap text-warning">⊘ {progress.skipped}</span>
                            <span className="whitespace-nowrap text-destructive">✗ {progress.failed}</span>
                            <span className="whitespace-nowrap text-muted-foreground">
                              {progress.completed + progress.skipped + progress.failed}/{progress.total}
                            </span>
                          </div>
                        ) : <span className="sm:hidden" />}
                        <div className="ml-auto flex shrink-0 items-center gap-1.5 sm:ml-0">
                        {isRunning ? (
                          <Button
                            variant="outline"
                            size="xs"
                            className="border-destructive/25 text-destructive hover:bg-destructive/10"
                            onClick={() => handleCancelTask(task.index)}
                          >
                            <Square className="h-3.5 w-3.5" />
                            停止
                          </Button>
                        ) : (
                          <Button
                            variant="outline"
                            size="xs"
                            className="border-primary/25 text-primary hover:bg-primary/10"
                            disabled={!task.enabled}
                            onClick={() => handleRunTask(task.index)}
                          >
                            <Play className="h-3.5 w-3.5" />
                            执行
                          </Button>
                        )}
                        <Button
                          variant="ghost"
                          size="xs"
                          disabled={isRunning}
                          onClick={() => { setEditingTaskIndex(task.index); setDrawerOpen(true) }}
                          title="编辑任务"
                        >
                          <Pencil className="h-3.5 w-3.5 text-muted-foreground" />
                        </Button>
                        <Button
                          variant="ghost"
                          size="xs"
                          disabled={isRunning}
                          onClick={() => handleDeleteTask(task.index)}
                          title="删除任务"
                        >
                          <Trash2 className="h-3.5 w-3.5 text-destructive" />
                        </Button>
                        </div>
                      </div>
                    </div>

                    {isRunning && progress && progress.total > 0 && (
                      <div className="px-3 pb-3">
                        <div className="w-full h-1.5 bg-muted rounded-full overflow-hidden flex">
                          <>
                            <div
                              className="bg-success h-full"
                              style={{ width: `${(progress.completed / progress.total) * 100}%` }}
                            />
                            <div
                              className="bg-warning h-full"
                              style={{ width: `${(progress.skipped / progress.total) * 100}%` }}
                            />
                            <div
                              className="bg-destructive h-full"
                              style={{ width: `${(progress.failed / progress.total) * 100}%` }}
                            />
                          </>
                        </div>
                      </div>
                    )}
                </div>
              )
            })}
          </div>
        )}
      </section>

      <Card className="bg-card">
        <CardHeader className="pb-3">
          <div className="flex flex-col sm:flex-row sm:items-center justify-between gap-2">
            <div className="flex items-center gap-2">
              <CloudUpload className="h-5 w-5 text-muted-foreground" />
              <CardTitle className="text-base">上传结果</CardTitle>
              <span className="text-xs text-muted-foreground">共 {allRecordsTotal} 条记录</span>
            </div>
            <div className="flex flex-wrap items-center gap-1.5">
              <Select value={clearScope} onValueChange={(value) => setClearScope(value as "all" | "uploaded")}>
                <SelectTrigger className="h-8 w-[112px]">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="uploaded">成功结果</SelectItem>
                  <SelectItem value="all">所有结果</SelectItem>
                </SelectContent>
              </Select>
              <Button
                type="button"
                variant="outline"
                size="xs"
                onClick={handleClearRecords}
                disabled={clearingRecords || recordsTotal === 0}
                className="border-destructive/25 text-destructive hover:bg-destructive/10"
              >
                {clearingRecords ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Trash2 className="h-3.5 w-3.5" />}
                清空
              </Button>
              <FilterRow
                className="max-w-full"
                icon={<Filter className="h-3.5 w-3.5 text-muted-foreground" />}
                options={statusOptions}
                value={statusFilter}
                onChange={value => { setStatusFilter(value); setRecordsPage(1) }}
              />
            </div>
          </div>
        </CardHeader>
        <CardContent>
          {allRecords.length === 0 ? (
            <EmptyState icon={<CloudUpload />} title="暂无上传记录" description="执行上传任务后，记录将在此显示" />
          ) : (
            <>
              <TableWrap>
                <div className="hidden md:block">
                  <Table>
                    <TableHead>
                      <tr>
                        <TableHeaderCell className="text-left">文件名</TableHeaderCell>
                        <TableHeaderCell className="text-left">任务</TableHeaderCell>
                        <TableHeaderCell className="text-right">大小</TableHeaderCell>
                        <TableHeaderCell className="text-center">状态</TableHeaderCell>
                        <TableHeaderCell className="max-w-[200px] text-left">说明</TableHeaderCell>
                        <TableHeaderCell className="text-right">操作</TableHeaderCell>
                        <TableHeaderCell className="text-right">时间</TableHeaderCell>
                      </tr>
                    </TableHead>
                    <tbody>
                      {allRecords.map((record) => (
                        <TableRow key={record.id}>
                          <TableCell className="max-w-[250px] truncate font-mono text-xs" title={record.file_path}>
                            {record.file_name}
                          </TableCell>
                          <TableCell className="max-w-[120px] truncate text-xs text-muted-foreground" title={record.task_name}>
                            {record.task_name}
                          </TableCell>
                          <TableCell className="text-right text-xs text-muted-foreground">
                            {formatSize(record.file_size)}
                          </TableCell>
                          <TableCell className="text-center">
                            <UploadRecordStatus record={record} />
                          </TableCell>
                          <TableCell className="max-w-[200px] truncate text-xs text-muted-foreground" title={record.message}>
                            {record.message}
                          </TableCell>
                          <TableCell className="text-right">
                            {canRetryRecord(record) && (
                              <Button
                                type="button"
                                variant="ghost"
                                size="xs"
                                disabled={retryingRecordId === record.id}
                                onClick={() => handleRetryRecord(record)}
                                title="重试上传"
                              >
                                {retryingRecordId === record.id ? (
                                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                                ) : (
                                  <RotateCcw className="h-3.5 w-3.5" />
                                )}
                                重试
                              </Button>
                            )}
                          </TableCell>
                          <TableCell className="text-right">
                            <div className="text-xs text-muted-foreground" title={formatTime(record.created_at)}>
                              {relativeTime(record.created_at)}
                            </div>
                          </TableCell>
                        </TableRow>
                      ))}
                    </tbody>
                  </Table>
                </div>
                <div className="md:hidden divide-y">
                  {allRecords.map((record) => (
                    <div key={record.id} className="px-3 py-2.5 space-y-1">
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-mono text-xs truncate min-w-0 flex-1" title={record.file_path}>
                          {record.file_name}
                        </span>
                        <UploadRecordStatus record={record} />
                      </div>
                      <div className="flex items-center justify-between gap-2 text-xs text-muted-foreground">
                        <span className="min-w-0 truncate">{record.task_name} · {formatSize(record.file_size)}</span>
                        <span className="shrink-0 whitespace-nowrap" title={formatTime(record.created_at)}>{relativeTime(record.created_at)}</span>
                      </div>
                      {record.message && (
                        <div className="break-words line-clamp-2 text-xs text-muted-foreground" title={record.message}>
                          {record.message}
                        </div>
                      )}
                      {canRetryRecord(record) && (
                        <Button
                          type="button"
                          variant="outline"
                          size="xs"
                          disabled={retryingRecordId === record.id}
                          onClick={() => handleRetryRecord(record)}
                        >
                          {retryingRecordId === record.id ? (
                            <Loader2 className="h-3.5 w-3.5 animate-spin" />
                          ) : (
                            <RotateCcw className="h-3.5 w-3.5" />
                          )}
                          重试上传
                        </Button>
                      )}
                    </div>
                  ))}
                </div>
              </TableWrap>

              {allRecordsTotal > 50 && (
                <Pagination
                  page={recordsPage}
                  totalPages={Math.ceil(allRecordsTotal / 50)}
                  onPageChange={setRecordsPage}
                />
              )}
            </>
          )}
        </CardContent>
      </Card>
      <UploadTaskDrawer
        open={drawerOpen}
        taskIndex={editingTaskIndex}
        onClose={() => setDrawerOpen(false)}
        onSaved={() => { void fetchTasks() }}
      />
    </div>
  )
}

export default function UploadPage({ embedded = false }: UploadPageProps = {}) {
  return <UploadContent embedded={embedded} />
}
