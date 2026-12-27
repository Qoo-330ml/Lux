import { useCallback, useRef, useState } from "react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import type {
  SubscriptionActivity,
  SubscriptionAttempt,
  SubscriptionDetail,
} from "./types"

type NotifyFn = (variant: "success" | "error", text: string) => void

export function useSubscriptionDetail(
  notify: NotifyFn,
  refreshBase: () => Promise<void>,
  onAsyncSearchQueued?: (subId: number, title: string) => void,
) {
  const [open, setOpen] = useState(false)
  const [loading, setLoading] = useState(false)
  const [detail, setDetail] = useState<SubscriptionDetail | null>(null)
  const [activities, setActivities] = useState<SubscriptionActivity[]>([])
  const [attempts, setAttempts] = useState<SubscriptionAttempt[]>([])
  const [searchingSub, setSearchingSub] = useState(false)
  const [grabbingWantedId, setGrabbingWantedId] = useState<number>(0)
  const [reselectingWantedId, setReselectingWantedId] = useState<number>(0)
  const [restoringDeletionId, setRestoringDeletionId] = useState<number>(0)
  const [savingPolicy, setSavingPolicy] = useState(false)

  const openRef = useRef(false)
  const activeDetailIdRef = useRef<number>(0)
  const detailTitleRef = useRef<string>("")

  const fetchDetailPayload = useCallback(async (id: number, silent: boolean) => {
    if (!silent) {
      setOpen(true)
      openRef.current = true
      setLoading(true)
    }
    activeDetailIdRef.current = id
    try {
      const [detRes, actRes, attRes] = await Promise.all([
        apiFetch(`/api/subscriptions/${id}`),
        apiFetch(`/api/subscriptions/${id}/activities?limit=30`),
        apiFetch(`/api/subscriptions/${id}/attempts`),
      ])
      if (activeDetailIdRef.current !== id) return
      if (!detRes.ok) {
        const errData = await detRes.json().catch(() => ({}))
        if (!silent) {
          setOpen(false)
          openRef.current = false
          throw new Error(errData.error || `加载订阅详情失败 (HTTP ${detRes.status})`)
        }
        return
      }
      const d = await detRes.json()
      const nextDetail = (d.subscription || null) as SubscriptionDetail | null
      setDetail(nextDetail)
      detailTitleRef.current = nextDetail?.title || ""
      if (typeof d.searching === "boolean") {
        setSearchingSub(d.searching)
      }
      if (actRes.ok) {
        const a = await actRes.json()
        setActivities(Array.isArray(a.activities) ? a.activities : [])
      }
      if (attRes.ok) {
        const t = await attRes.json()
        setAttempts(Array.isArray(t.attempts) ? t.attempts : [])
      } else if (!silent) {
        setAttempts([])
      }
    } catch (err: unknown) {
      if (!silent) notify("error", getErrorMessage(err))
    } finally {
      if (!silent) setLoading(false)
    }
  }, [notify])

  const openDetail = useCallback(async (id: number, opts?: { initialSearching?: boolean }) => {
    setSearchingSub(Boolean(opts?.initialSearching))
    await fetchDetailPayload(id, false)
  }, [fetchDetailPayload])

  const closeDetail = useCallback(() => {
    setOpen(false)
    openRef.current = false
  }, [])

  const clearIfMatches = useCallback((id: number) => {
    setDetail(prev => {
      if (prev?.id === id) {
        setOpen(false)
        openRef.current = false
        activeDetailIdRef.current = 0
        detailTitleRef.current = ""
        setSearchingSub(false)
        return null
      }
      return prev
    })
  }, [])

  const reloadIfOpen = useCallback((id: number) => {
    if (openRef.current && activeDetailIdRef.current === id) {
      void fetchDetailPayload(id, true)
    }
  }, [fetchDetailPayload])

  const refreshOpenDetailSilent = useCallback(async () => {
    if (!openRef.current || activeDetailIdRef.current <= 0) return
    await fetchDetailPayload(activeDetailIdRef.current, true)
  }, [fetchDetailPayload])

  const handleSearchNow = useCallback(async (subId: number) => {
    setSearchingSub(true)
    try {
      const res = await apiFetch(`/api/subscriptions/${subId}/search-now?async=1`, { method: "POST" })
      const data = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(data.error || "立即搜源失败")
      const title = detailTitleRef.current || `订阅 #${subId}`
      onAsyncSearchQueued?.(subId, title)
      if (data.already_running) {
        notify("success", `《${title}》正在后台搜源中，完成后将自动更新`)
      } else {
        notify("success", `已开始后台搜源《${title}》，可继续操作其他内容`)
      }
      void refreshBase()
    } catch (err: unknown) {
      setSearchingSub(false)
      notify("error", getErrorMessage(err))
    }
  }, [notify, onAsyncSearchQueued, refreshBase])

  const handleEpisodeFloor = useCallback(async (
    subId: number,
    seasonNumber: number,
    floor: number,
    dismiss: boolean,
  ) => {
    try {
      const res = await apiFetch(`/api/subscriptions/${subId}/episode-floor`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ season_number: seasonNumber, floor, dismiss }),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "操作失败")
      notify("success", dismiss ? "已忽略提示" : `已将第 ${seasonNumber} 季扩展至至少 ${floor} 集`)
      setDetail(data.subscription)
      await refreshBase()
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    }
  }, [notify, refreshBase])

  const handleGrabWanted = useCallback(async (subId: number, wantedId: number) => {
    setGrabbingWantedId(wantedId)
    try {
      const res = await apiFetch(`/api/subscriptions/${subId}/wanted/${wantedId}/grab-now`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "单集抓取失败")
      notify("success", `单集抓取完成：命中 ${data.matched_items || 0} 条，投递 ${data.dispatched_units || 0} 单元`)
      await Promise.all([openDetail(subId), refreshBase()])
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setGrabbingWantedId(0)
    }
  }, [notify, openDetail, refreshBase])

  const handleReselectWanted = useCallback(async (subId: number, wantedId: number) => {
    setReselectingWantedId(wantedId)
    try {
      const res = await apiFetch(`/api/subscriptions/${subId}/wanted/${wantedId}/reselect`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "重选失败")
      notify("success", "已拉黑旧候选并重置工单为待选状态")
      if (data.subscription) setDetail(data.subscription)
      await refreshBase()
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setReselectingWantedId(0)
    }
  }, [notify, refreshBase])

  const handleRestoreDeletion = useCallback(async (deletionId: number) => {
    setRestoringDeletionId(deletionId)
    try {
      const res = await apiFetch(`/api/deletions/pending/${deletionId}/restore`, { method: "POST" })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "恢复失败")
      notify("success", `已从延迟回收站恢复旧云端文件 (#${deletionId})，取消自动清理`)
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setRestoringDeletionId(0)
    }
  }, [notify])

  const handleSavePolicy = useCallback(async (subId: number, payload: Record<string, unknown>) => {
    setSavingPolicy(true)
    try {
      const res = await apiFetch(`/api/subscriptions/${subId}`, {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(payload),
      })
      const data = await res.json()
      if (!res.ok) throw new Error(data.error || "更新订阅失败")
      notify("success", "订阅策略已更新并重新对账")
      if (data.subscription) setDetail(data.subscription)
      await Promise.all([openDetail(subId), refreshBase()])
    } catch (err: unknown) {
      notify("error", getErrorMessage(err))
    } finally {
      setSavingPolicy(false)
    }
  }, [notify, openDetail, refreshBase])

  return {
    open,
    loading,
    detail,
    activities,
    attempts,
    searchingSub,
    grabbingWantedId,
    reselectingWantedId,
    restoringDeletionId,
    savingPolicy,
    openDetail,
    closeDetail,
    clearIfMatches,
    reloadIfOpen,
    refreshOpenDetailSilent,
    handleSearchNow,
    handleEpisodeFloor,
    handleGrabWanted,
    handleReselectWanted,
    handleRestoreDeletion,
    handleSavePolicy,
  }
}
