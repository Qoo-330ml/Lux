import { useState } from "react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import { useToast } from "@/lib/toast"
import type { DownloaderLimits, PTPollReport } from "@/pages/subscriptions/types"

type UseDownloaderActionsParams = {
  selectedId: string
  limits: DownloaderLimits | null
  onLimitsUpdated: (next: DownloaderLimits) => void
  onRefresh: () => void
}

export function useDownloaderActions({
  selectedId,
  limits,
  onLimitsUpdated,
  onRefresh,
}: UseDownloaderActionsParams) {
  const { toast } = useToast()
  const [busyAction, setBusyAction] = useState<string | null>(null)
  const [pollingPT, setPollingPT] = useState(false)
  const [togglingAlt, setTogglingAlt] = useState(false)

  const runBatchAction = async (kind: "pause" | "resume" | "recheck" | "reannounce", hashes: string[]) => {
    if (!selectedId || hashes.length === 0) return
    setBusyAction(kind)
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/${kind}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "操作失败")
      const label =
        kind === "pause"
          ? `已暂停 ${hashes.length} 个任务`
          : kind === "resume"
            ? `已恢复 ${hashes.length} 个任务`
            : kind === "recheck"
              ? `已触发校验 ${hashes.length} 个任务`
              : `已向 Tracker 汇报 ${hashes.length} 个任务`
      toast({ variant: "success", text: label })
      onRefresh()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setBusyAction(null)
    }
  }

  const moveTasks = async (hashes: string[], savePath: string): Promise<boolean> => {
    if (!selectedId || hashes.length === 0) return false
    setBusyAction("move")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/move`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes, save_path: savePath }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "迁移目录失败")
      toast({ variant: "success", text: `已将 ${hashes.length} 个任务迁移至 ${savePath}` })
      onRefresh()
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const applyBatchCategory = async (hashes: string[], category: string): Promise<boolean> => {
    if (!selectedId || hashes.length === 0) return false
    setBusyAction("organize")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/category`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes, category }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "更新分类失败")
      toast({ variant: "success", text: `已更新 ${hashes.length} 个任务的分类` })
      onRefresh()
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const applyBatchTags = async (
    hashes: string[],
    tags: string[],
    mode: "add" | "remove" | "set",
  ): Promise<boolean> => {
    if (!selectedId || hashes.length === 0) return false
    setBusyAction("organize")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/tags`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes, tags, mode }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "更新标签失败")
      toast({ variant: "success", text: `已更新 ${hashes.length} 个任务的标签` })
      onRefresh()
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const applyBatchOption = async (
    hashes: string[],
    patch: {
      force_start?: boolean
      sequential_download?: boolean
      first_last_piece_prio?: boolean
      super_seeding?: boolean
      auto_tmm?: boolean
    },
  ) => {
    if (!selectedId || hashes.length === 0) return
    setBusyAction("strategy")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/options`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes, ...patch }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "批量更新下载策略失败")
      toast({ variant: "success", text: `已更新 ${hashes.length} 个任务的下载策略` })
      onRefresh()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setBusyAction(null)
    }
  }

  const batchQueueAction = async (hashes: string[], action: "top" | "up" | "down" | "bottom") => {
    if (!selectedId || hashes.length === 0) return
    setBusyAction("strategy")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/queue`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes, action }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "批量调整队列顺序失败")
      const label = action === "top" ? "置顶" : action === "up" ? "上移" : action === "down" ? "下移" : "置底"
      toast({ variant: "success", text: `已将 ${hashes.length} 个任务队列${label}` })
      onRefresh()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setBusyAction(null)
    }
  }

  const applyBatchShareLimits = async (
    hashes: string[],
    ratioLimit: number,
    seedingTimeMin: number,
  ): Promise<boolean> => {
    if (!selectedId || hashes.length === 0) return false
    setBusyAction("strategy")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/share-limits`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          hashes,
          ratio_limit: ratioLimit,
          seeding_time_limit_min: seedingTimeMin,
        }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "批量设置保种上限失败")
      toast({ variant: "success", text: `已更新 ${hashes.length} 个任务的分享率与保种上限` })
      onRefresh()
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const replaceTrackers = async (params: { hashes: string[]; find: string; replace: string }): Promise<boolean> => {
    if (!selectedId) return false
    setBusyAction("replace-tracker")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/trackers/replace`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(params),
      })
      const data = (await res.json()) as {
        matched_tasks?: number
        updated_tracks?: number
        skipped_tasks?: number
        error?: string
      }
      if (!res.ok) throw new Error(data.error || "批量替换 Tracker 失败")
      toast({
        variant: "success",
        text: `Tracker 替换完成：命中 ${data.matched_tasks ?? 0} 个任务 · 更新 ${data.updated_tracks ?? 0} 条地址`,
      })
      onRefresh()
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const deleteTasks = async (hashes: string[], deleteFiles: boolean): Promise<boolean> => {
    if (!selectedId || hashes.length === 0) return false
    setBusyAction("delete")
    try {
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/tasks/delete`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ hashes, delete_files: deleteFiles }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "删除任务失败")
      toast({
        variant: "success",
        text: deleteFiles ? `已删除 ${hashes.length} 个任务及本地文件` : `已移除 ${hashes.length} 个任务`,
      })
      onRefresh()
      return true
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
      return false
    } finally {
      setBusyAction(null)
    }
  }

  const toggleAltSpeed = async () => {
    if (!selectedId) return
    setTogglingAlt(true)
    try {
      const nextAlt = !limits?.alt_speed
      const res = await apiFetch(`/api/downloaders/${encodeURIComponent(selectedId)}/limits`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ alt_speed: nextAlt }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "切换备用限速失败")
      onLimitsUpdated(data as DownloaderLimits)
      toast({ variant: "success", text: nextAlt ? "已开启备用限速（龟速模式）" : "已关闭备用限速" })
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setTogglingAlt(false)
    }
  }

  const pollPT = async () => {
    setPollingPT(true)
    try {
      const res = await apiFetch("/api/subscriptions/poll-pt", { method: "POST" })
      const data = (await res.json()) as PTPollReport & { error?: string }
      if (!res.ok) throw new Error(data.error || "PT 巡检失败")
      toast({
        variant: "success",
        text: `PT 巡检完成：检查 ${data.checked_attempts} 条 · 入云 ${data.staged_uploaded} · 落点刹车 ${data.landing_braked}`,
      })
      if (selectedId) onRefresh()
    } catch (err: unknown) {
      toast({ variant: "error", text: getErrorMessage(err) })
    } finally {
      setPollingPT(false)
    }
  }

  return {
    busyAction,
    pollingPT,
    togglingAlt,
    runBatchAction,
    moveTasks,
    applyBatchCategory,
    applyBatchTags,
    applyBatchOption,
    batchQueueAction,
    applyBatchShareLimits,
    replaceTrackers,
    deleteTasks,
    toggleAltSpeed,
    pollPT,
  }
}
