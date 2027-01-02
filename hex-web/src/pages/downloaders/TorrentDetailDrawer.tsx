import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import {
  AlertCircle,
  FolderInput,
  HardDrive,
  Loader2,
  Pause,
  Play,
  Radio,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from "lucide-react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import SlidePanel from "@/components/SlidePanel"
import { Button } from "@/components/ui/button"
import { SegmentedControl } from "@/components/ui/segmented-control"
import type { DownloaderFile, DownloaderPeer, DownloaderTask, DownloaderTracker } from "@/pages/subscriptions/types"
import TorrentFilesTab from "./TorrentFilesTab"
import TorrentOverviewTab, { type ShareLimitMode, type TorrentOptionKey } from "./TorrentOverviewTab"
import TorrentPeersTab from "./TorrentPeersTab"
import TorrentTrackersTab from "./TorrentTrackersTab"
import { formatBytes, getTaskStateMeta, isTaskPaused, isVideoFilename, parseTagInput } from "./utils"

type Props = {
  open: boolean
  onClose: () => void
  downloaderId: string
  downloaderType: string
  task: DownloaderTask | null
  existingCategories: string[]
  onActionDone: () => void
  onRequestMove: (task: DownloaderTask) => void
  onRequestDelete: (task: DownloaderTask) => void
}

type DetailTab = "overview" | "files" | "trackers" | "peers"

function parseShareMode(val?: number): { mode: ShareLimitMode; value: string } {
  if (val === undefined || val === null || val <= -1.5) return { mode: "global", value: "" }
  if (val < 0) return { mode: "unlimited", value: "" }
  return { mode: "custom", value: String(val) }
}

export default function TorrentDetailDrawer({
  open,
  onClose,
  downloaderId,
  downloaderType,
  task,
  existingCategories,
  onActionDone,
  onRequestMove,
  onRequestDelete,
}: Props) {
  const { toast } = useToast()
  const isQB = downloaderType === "qbittorrent"

  const [tab, setTab] = useState<DetailTab>("overview")
  const [detail, setDetail] = useState<DownloaderTask | null>(null)
  const [loadingDetail, setLoadingDetail] = useState(false)
  const [actionBusy, setActionBusy] = useState<string | null>(null)
  const [copiedHash, setCopiedHash] = useState(false)

  // Metadata editing state
  const [catInput, setCatInput] = useState("")
  const [tagsInput, setTagsInput] = useState("")
  const [dlLimitKB, setDlLimitKB] = useState("0")
  const [upLimitKB, setUpLimitKB] = useState("0")

  // Share limits state
  const [ratioMode, setRatioMode] = useState<ShareLimitMode>("global")
  const [ratioInput, setRatioInput] = useState("2.0")
  const [seedTimeMode, setSeedTimeMode] = useState<ShareLimitMode>("global")
  const [seedTimeInput, setSeedTimeInput] = useState("10080")

  // Tracker editing state
  const [addingTrackers, setAddingTrackers] = useState(false)
  const [newTrackerURLs, setNewTrackerURLs] = useState("")
  const [editingTrackerURL, setEditingTrackerURL] = useState<string | null>(null)
  const [editTrackerDraft, setEditTrackerDraft] = useState("")

  // Peer search state
  const [peerQuery, setPeerQuery] = useState("")

  // File selection state
  const [fileQuery, setFileQuery] = useState("")
  const [fileFilter, setFileFilter] = useState<"all" | "video" | "selected">("all")
  const [selectedSet, setSelectedSet] = useState<Set<number>>(new Set())
  const [filesDirty, setFilesDirty] = useState(false)

  const detailAbortRef = useRef<AbortController | null>(null)
  const detailReqIdRef = useRef(0)

  const currentTask = detail && task && detail.info_hash === task.info_hash ? detail : task

  const fetchDetail = useCallback(async (hash: string) => {
    const reqId = ++detailReqIdRef.current
    detailAbortRef.current?.abort()
    const ac = new AbortController()
    detailAbortRef.current = ac

    setLoadingDetail(true)
    try {
      const res = await apiFetch(
        `/api/downloaders/${encodeURIComponent(downloaderId)}/tasks/${encodeURIComponent(hash)}?include_files=1&include_trackers=1&include_peers=1`,
        { signal: ac.signal },
      )
      const data = await res.json()
      if (detailReqIdRef.current !== reqId || ac.signal.aborted) return
      if (!res.ok) throw new Error(data.error || "加载种子详情失败")
      const t = data.task as DownloaderTask
      setDetail(t)
      const sel = new Set<number>()
      for (const f of t.files || []) {
        if (f.selected) sel.add(f.index)
      }
      setSelectedSet(sel)
      setFilesDirty(false)
    } catch (err: unknown) {
      if (
        detailReqIdRef.current !== reqId ||
        ac.signal.aborted ||
        (err instanceof DOMException && err.name === "AbortError")
      ) {
        return
      }
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      if (detailReqIdRef.current === reqId) {
        if (detailAbortRef.current === ac) detailAbortRef.current = null
        setLoadingDetail(false)
      }
    }
  }, [downloaderId, toast])

  const taskHash = task?.info_hash || ""

  useEffect(() => {
    if (!open || !taskHash) {
      detailReqIdRef.current += 1
      detailAbortRef.current?.abort()
      detailAbortRef.current = null
      setLoadingDetail(false)
      setDetail(null)
      setFilesDirty(false)
      return
    }
    setTab("overview")
    setFileQuery("")
    setFileFilter("all")
    setPeerQuery("")
    setAddingTrackers(false)
    setNewTrackerURLs("")
    setEditingTrackerURL(null)
    void fetchDetail(taskHash)
    return () => {
      detailReqIdRef.current += 1
      detailAbortRef.current?.abort()
      detailAbortRef.current = null
    }
  }, [open, taskHash, fetchDetail])

  useEffect(() => {
    if (!detail || !taskHash || detail.info_hash !== taskHash) return
    setCatInput(detail.category || "")
    setTagsInput((detail.tags || []).join(", "))
    setDlLimitKB(String(Math.round((detail.download_limit || 0) / 1024)))
    setUpLimitKB(String(Math.round((detail.upload_limit || 0) / 1024)))
    const r = parseShareMode(detail.ratio_limit)
    setRatioMode(r.mode)
    setRatioInput(r.value || "2.0")
    const s = parseShareMode(detail.seeding_time_limit_min)
    setSeedTimeMode(s.mode)
    setSeedTimeInput(s.value || "10080")
  }, [detail, taskHash])

  const postTaskMutation = async (
    busyKey: string,
    endpoint: string,
    body: Record<string, unknown>,
    successMsg: string,
    fallbackErr: string,
  ): Promise<boolean> => {
    if (!currentTask) return false
    setActionBusy(busyKey)
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(downloaderId)}/tasks/${endpoint}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(body),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || fallbackErr)
      toast({ variant: "success", text: successMsg })
      onActionDone()
      void fetchDetail(currentTask.info_hash)
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setActionBusy(null)
    }
  }

  const runQuickAction = async (kind: "pause" | "resume" | "recheck" | "reannounce") => {
    if (!currentTask) return
    const label =
      kind === "pause"
        ? "已暂停任务"
        : kind === "resume"
          ? "已恢复任务"
          : kind === "recheck"
            ? "已触发强制校验"
            : "已向 Tracker 重新汇报"
    await postTaskMutation(kind, kind, { info_hash: currentTask.info_hash }, label, "操作失败")
  }

  const handleSaveOrg = async () => {
    if (!currentTask) return
    setActionBusy("org")
    try {
      if (isQB) {
        const resCat = await apiFetch(`/api/downloaders/${encodeURIComponent(downloaderId)}/tasks/category`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ info_hash: currentTask.info_hash, category: catInput.trim() }),
        })
        const dCat = await resCat.json()
        if (!resCat.ok) throw new Error(dCat.error || "更新分类失败")
      }
      const resTags = await apiFetch(`/api/downloaders/${encodeURIComponent(downloaderId)}/tasks/tags`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          info_hash: currentTask.info_hash,
          tags: parseTagInput(tagsInput),
          mode: "set",
        }),
      })
      const dTags = await resTags.json()
      if (!resTags.ok) throw new Error(dTags.error || "更新标签失败")
      toast({ variant: "success", text: "已保存分类与标签" })
      onActionDone()
      void fetchDetail(currentTask.info_hash)
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setActionBusy(null)
    }
  }

  const handleSaveTaskLimits = async () => {
    if (!currentTask) return
    await postTaskMutation(
      "limits",
      "limits",
      {
        info_hash: currentTask.info_hash,
        download_bps: Math.max(0, Math.round((Number(dlLimitKB) || 0) * 1024)),
        upload_bps: Math.max(0, Math.round((Number(upLimitKB) || 0) * 1024)),
      },
      "已更新单任务限速",
      "保存单任务限速失败",
    )
  }

  const handleSaveFileSelection = async () => {
    if (!currentTask) return
    const ok = await postTaskMutation(
      "files",
      "files",
      { info_hash: currentTask.info_hash, selected_indices: Array.from(selectedSet) },
      `已保存文件勾选（选中 ${selectedSet.size} 个文件）`,
      "更新文件勾选失败",
    )
    if (ok) setFilesDirty(false)
  }

  const handleToggleOption = async (key: TorrentOptionKey, nextVal: boolean) => {
    if (!currentTask) return
    await postTaskMutation(
      `opt:${key}`,
      "options",
      { info_hash: currentTask.info_hash, [key]: nextVal },
      "已更新任务下载策略",
      "更新下载策略失败",
    )
  }

  const handleQueueAction = async (action: "top" | "up" | "down" | "bottom") => {
    if (!currentTask) return
    const label = action === "top" ? "置顶" : action === "up" ? "上移" : action === "down" ? "下移" : "置底"
    await postTaskMutation(
      `queue:${action}`,
      "queue",
      { info_hash: currentTask.info_hash, action },
      `已将任务队列${label}`,
      "调整队列顺序失败",
    )
  }

  const handleSaveShareLimits = async () => {
    if (!currentTask) return
    const ratio_limit =
      ratioMode === "global" ? -2 : ratioMode === "unlimited" ? -1 : Math.max(0, Number(ratioInput) || 0)
    const seeding_time_limit_min =
      seedTimeMode === "global"
        ? -2
        : seedTimeMode === "unlimited"
          ? -1
          : Math.max(0, Math.round(Number(seedTimeInput) || 0))
    await postTaskMutation(
      "share",
      "share-limits",
      { info_hash: currentTask.info_hash, ratio_limit, seeding_time_limit_min },
      "已保存单任务保种上限",
      "保存分享率与保种上限失败",
    )
  }

  const handleAddTrackers = async () => {
    if (!currentTask) return
    const urls = newTrackerURLs.split(/\r?\n/).map(s => s.trim()).filter(Boolean)
    if (urls.length === 0) return
    const ok = await postTaskMutation(
      "trk:add",
      "trackers",
      { info_hash: currentTask.info_hash, action: "add", urls },
      `已添加 ${urls.length} 条 Tracker`,
      "添加 Tracker 失败",
    )
    if (ok) {
      setNewTrackerURLs("")
      setAddingTrackers(false)
    }
  }

  const handleEditTracker = async (oldURL: string) => {
    if (!currentTask) return
    const nextURL = editTrackerDraft.trim()
    if (!nextURL || nextURL === oldURL) {
      setEditingTrackerURL(null)
      return
    }
    const ok = await postTaskMutation(
      "trk:edit",
      "trackers",
      { info_hash: currentTask.info_hash, action: "edit", old_url: oldURL, new_url: nextURL },
      "已修改 Tracker 地址",
      "修改 Tracker 失败",
    )
    if (ok) setEditingTrackerURL(null)
  }

  const handleRemoveTracker = async (url: string) => {
    if (!currentTask) return
    await postTaskMutation(
      `trk:rm:${url}`,
      "trackers",
      { info_hash: currentTask.info_hash, action: "remove", urls: [url] },
      "已删除 Tracker",
      "删除 Tracker 失败",
    )
  }

  const files: DownloaderFile[] = useMemo(() => currentTask?.files || [], [currentTask?.files])
  const trackers: DownloaderTracker[] = useMemo(() => currentTask?.trackers || [], [currentTask?.trackers])
  const peers: DownloaderPeer[] = useMemo(() => currentTask?.peers || [], [currentTask?.peers])

  const filteredPeers = useMemo(() => {
    const q = peerQuery.trim().toLowerCase()
    if (!q) return peers
    return peers.filter(
      p =>
        p.ip.toLowerCase().includes(q) ||
        (p.client || "").toLowerCase().includes(q) ||
        (p.country || "").toLowerCase().includes(q) ||
        (p.country_code || "").toLowerCase().includes(q),
    )
  }, [peers, peerQuery])

  const filteredFiles = useMemo(() => {
    const q = fileQuery.trim().toLowerCase()
    return files.filter(f => {
      if (fileFilter === "video" && !isVideoFilename(f.name)) return false
      if (fileFilter === "selected" && !selectedSet.has(f.index)) return false
      if (q && !f.name.toLowerCase().includes(q)) return false
      return true
    })
  }, [files, fileQuery, fileFilter, selectedSet])

  const selectedBytes = useMemo(() => {
    let total = 0
    for (const f of files) {
      if (selectedSet.has(f.index)) total += f.size
    }
    return total
  }, [files, selectedSet])

  const toggleFile = (idx: number) => {
    setSelectedSet(prev => {
      const next = new Set(prev)
      if (next.has(idx)) next.delete(idx)
      else next.add(idx)
      return next
    })
    setFilesDirty(true)
  }

  const applyBatchFileSelect = (mode: "all" | "none" | "video") => {
    const next = new Set<number>()
    if (mode === "all") {
      for (const f of files) next.add(f.index)
    } else if (mode === "video") {
      for (const f of files) {
        if (isVideoFilename(f.name)) next.add(f.index)
      }
    }
    setSelectedSet(next)
    setFilesDirty(true)
  }

  const copyHash = () => {
    if (!currentTask) return
    void navigator.clipboard?.writeText(currentTask.info_hash)
    setCopiedHash(true)
    setTimeout(() => setCopiedHash(false), 1500)
  }

  const stateMeta = getTaskStateMeta(currentTask?.state || "")
  const paused = currentTask ? isTaskPaused(currentTask) : false
  const pct = currentTask ? Math.min(100, Math.max(0, currentTask.progress * 100)) : 0

  return (
    <SlidePanel
      open={open}
      onClose={onClose}
      title={currentTask?.name || "种子详情"}
      description={currentTask ? `${stateMeta.label} · ${pct.toFixed(1)}% · ${formatBytes(currentTask.total_size)}` : undefined}
      width="700px"
    >
      {!currentTask ? null : (
        <div className="space-y-4">
          {/* Quick Actions Bar */}
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-1.5">
              {paused ? (
                <Button size="sm" className="h-8 text-xs" disabled={actionBusy !== null} onClick={() => void runQuickAction("resume")}>
                  {actionBusy === "resume" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Play className="mr-1.5 h-3.5 w-3.5" />}
                  开始
                </Button>
              ) : (
                <Button size="sm" variant="outline" className="h-8 text-xs" disabled={actionBusy !== null} onClick={() => void runQuickAction("pause")}>
                  {actionBusy === "pause" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Pause className="mr-1.5 h-3.5 w-3.5" />}
                  暂停
                </Button>
              )}
              <Button size="sm" variant="outline" className="h-8 text-xs" disabled={actionBusy !== null} onClick={() => void runQuickAction("recheck")}>
                {actionBusy === "recheck" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <ShieldCheck className="mr-1.5 h-3.5 w-3.5" />}
                校验
              </Button>
              <Button size="sm" variant="outline" className="h-8 text-xs" disabled={actionBusy !== null} onClick={() => void runQuickAction("reannounce")}>
                {actionBusy === "reannounce" ? <Loader2 className="mr-1.5 h-3.5 w-3.5 animate-spin" /> : <Radio className="mr-1.5 h-3.5 w-3.5" />}
                汇报
              </Button>
              <Button size="sm" variant="outline" className="h-8 text-xs" disabled={actionBusy !== null} onClick={() => onRequestMove(currentTask)}>
                <FolderInput className="mr-1.5 h-3.5 w-3.5" />
                移动目录
              </Button>
            </div>
            <div className="flex items-center gap-1.5">
              <Button
                size="icon-sm"
                variant="ghost"
                className="h-8 w-8"
                onClick={() => void fetchDetail(currentTask.info_hash)}
                disabled={loadingDetail}
                title="刷新详情"
              >
                <RefreshCw className={`h-3.5 w-3.5 ${loadingDetail ? "animate-spin" : ""}`} />
              </Button>
              <Button
                size="sm"
                variant="ghost"
                className="h-8 px-2.5 text-xs text-destructive hover:bg-destructive/10 hover:text-destructive"
                onClick={() => onRequestDelete(currentTask)}
              >
                <Trash2 className="mr-1 h-3.5 w-3.5" />
                删除
              </Button>
            </div>
          </div>

          {/* Error Callout */}
          {currentTask.error_message && (
            <div className="flex items-start gap-2.5 rounded-xl border border-destructive/30 bg-destructive/8 p-3 text-xs text-destructive">
              <AlertCircle className="mt-0.5 h-4 w-4 shrink-0" />
              <div className="min-w-0 break-all">{currentTask.error_message}</div>
            </div>
          )}

          {/* Segmented Tabs */}
          <SegmentedControl<DetailTab>
            value={tab}
            onChange={setTab}
            options={[
              {
                value: "overview",
                label: (
                  <>
                    <span className="sm:hidden">概览</span>
                    <span className="hidden sm:inline">概览与设置</span>
                  </>
                ),
              },
              { value: "files", label: `文件 (${files.length})` },
              { value: "trackers", label: `Tracker (${trackers.length})` },
              { value: "peers", label: `节点 (${peers.length})` },
            ]}
            className="w-fit max-w-full"
          />

          {tab === "overview" && (
            <TorrentOverviewTab
              task={currentTask}
              isQB={isQB}
              pct={pct}
              copiedHash={copiedHash}
              existingCategories={existingCategories}
              actionBusy={actionBusy}
              catInput={catInput}
              tagsInput={tagsInput}
              dlLimitKB={dlLimitKB}
              upLimitKB={upLimitKB}
              ratioMode={ratioMode}
              ratioInput={ratioInput}
              seedTimeMode={seedTimeMode}
              seedTimeInput={seedTimeInput}
              onCopyHash={copyHash}
              onChangeCat={setCatInput}
              onChangeTags={setTagsInput}
              onSaveOrg={() => void handleSaveOrg()}
              onChangeDlLimit={setDlLimitKB}
              onChangeUpLimit={setUpLimitKB}
              onSaveLimits={() => void handleSaveTaskLimits()}
              onQueueAction={act => void handleQueueAction(act)}
              onToggleOption={(key, nextVal) => void handleToggleOption(key, nextVal)}
              onChangeRatioMode={setRatioMode}
              onChangeRatioInput={setRatioInput}
              onChangeSeedTimeMode={setSeedTimeMode}
              onChangeSeedTimeInput={setSeedTimeInput}
              onSaveShareLimits={() => void handleSaveShareLimits()}
            />
          )}

          {tab === "files" && (
            <TorrentFilesTab
              files={files}
              filteredFiles={filteredFiles}
              fileQuery={fileQuery}
              fileFilter={fileFilter}
              selectedSet={selectedSet}
              selectedBytes={selectedBytes}
              filesDirty={filesDirty}
              loadingDetail={loadingDetail}
              actionBusy={actionBusy}
              onChangeFileQuery={setFileQuery}
              onChangeFileFilter={setFileFilter}
              onBatchSelect={applyBatchFileSelect}
              onToggleFile={toggleFile}
              onSaveSelection={() => void handleSaveFileSelection()}
            />
          )}

          {tab === "trackers" && (
            <TorrentTrackersTab
              trackers={trackers}
              loadingDetail={loadingDetail}
              actionBusy={actionBusy}
              addingTrackers={addingTrackers}
              newTrackerURLs={newTrackerURLs}
              editingTrackerURL={editingTrackerURL}
              editTrackerDraft={editTrackerDraft}
              onToggleAdding={() => setAddingTrackers(v => !v)}
              onChangeNewTrackerURLs={setNewTrackerURLs}
              onAddTrackers={() => void handleAddTrackers()}
              onReannounce={() => void runQuickAction("reannounce")}
              onStartEdit={url => {
                setEditingTrackerURL(url)
                setEditTrackerDraft(url)
              }}
              onCancelEdit={() => setEditingTrackerURL(null)}
              onChangeEditDraft={setEditTrackerDraft}
              onSaveEdit={oldURL => void handleEditTracker(oldURL)}
              onRemoveTracker={url => void handleRemoveTracker(url)}
            />
          )}

          {tab === "peers" && (
            <TorrentPeersTab
              peers={peers}
              filteredPeers={filteredPeers}
              peerQuery={peerQuery}
              loadingDetail={loadingDetail}
              onChangePeerQuery={setPeerQuery}
              onRefresh={() => void fetchDetail(currentTask.info_hash)}
            />
          )}

          {/* Footer Path Hint */}
          <div className="flex items-center gap-1.5 pt-2 text-[11px] text-muted-foreground">
            <HardDrive className="h-3.5 w-3.5 shrink-0" />
            <span>所有操作通过 Lux 宿主连接池直达下载器，不会离开当前工作台</span>
          </div>
        </div>
      )}
    </SlidePanel>
  )
}
