import { useCallback, useState } from "react"
import { apiFetch } from "@/lib/utils"
import { getErrorMessage } from "@/lib/config"
import {
  getCachedPluginAction,
  setCachedPluginAction,
} from "@/lib/pluginActionCache"
import { useToast } from "@/lib/toast"
import { usePolling } from "@/lib/usePolling"
import type { HistoryStatusPayload } from "./SourceAuxDialogs"
import type { PluginInstance } from "./types"

export function useTGHistoryIndex() {
  const { toast } = useToast()
  const [target, setTarget] = useState<PluginInstance | null>(null)
  const [loading, setLoading] = useState(false)
  const [busy, setBusy] = useState(false)
  const [syncing, setSyncing] = useState(false)
  const [data, setData] = useState<HistoryStatusPayload | null>(null)
  const [backfillPages, setBackfillPages] = useState("20")
  const [backfillReset, setBackfillReset] = useState(false)

  const fetchStatus = useCallback(
    async (inst: PluginInstance, silent = false, signal?: AbortSignal) => {
      if (!silent) setLoading(true)
      try {
        const res = await apiFetch(
          `/api/plugins/${encodeURIComponent(inst.type)}/instances/${encodeURIComponent(inst.id)}/actions/history_status`,
          { method: "POST", body: JSON.stringify({}), signal },
        )
        const json = await res.json().catch(() => ({}))
        if (!res.ok) {
          throw new Error(json.error || `读取历史索引状态失败 (HTTP ${res.status})`)
        }
        if (signal?.aborted) return
        const payload = (json.data || {}) as HistoryStatusPayload
        setCachedPluginAction(
          inst.type,
          inst.id,
          "history_status",
          payload as unknown as Record<string, unknown>,
          typeof json.message === "string" ? json.message : "",
        )
        setData(payload)
        if (!silent && payload.default_backfill_pages && payload.default_backfill_pages > 0) {
          setBackfillPages(String(payload.default_backfill_pages))
        }
      } catch (err) {
        if (err instanceof DOMException && err.name === "AbortError") return
        if (!silent) {
          toast({ variant: "error", text: getErrorMessage(err, "读取历史索引状态失败") })
        }
      } finally {
        if (!silent && !signal?.aborted) setLoading(false)
      }
    },
    [toast],
  )

  const openDialog = useCallback(
    (inst: PluginInstance) => {
      setTarget(inst)
      const cached = getCachedPluginAction(inst.type, inst.id, "history_status")
      const cachedPayload = (cached?.data as unknown as HistoryStatusPayload) || null
      setData(cachedPayload)
      if (cachedPayload?.default_backfill_pages && cachedPayload.default_backfill_pages > 0) {
        setBackfillPages(String(cachedPayload.default_backfill_pages))
      }
      setBackfillReset(false)
      void fetchStatus(inst, false)
    },
    [fetchStatus],
  )

  const isBackfilling = Boolean(data?.backfill?.running)
  const isSyncing = Boolean(data?.sync?.running)
  const isRealtimeActive = Boolean(
    data?.realtime?.enabled &&
    data.realtime.state !== "stopped" &&
    data.realtime.state !== "disabled",
  )

  usePolling(
    signal => {
      if (!target) return
      return fetchStatus(target, true, signal)
    },
    isBackfilling || isSyncing ? 2000 : 4000,
    {
      enabled: Boolean(target) && (isBackfilling || isSyncing || isRealtimeActive),
      immediate: false,
      restartKey: `${target?.id ?? ""}:${isBackfilling ? "bf" : isSyncing ? "sync" : "rt"}`,
    },
  )

  const startBackfill = useCallback(async () => {
    if (!target) return
    setBusy(true)
    try {
      const pages = Math.max(1, Math.min(200, Number(backfillPages) || 20))
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(target.type)}/instances/${encodeURIComponent(target.id)}/actions/start_backfill`,
        { method: "POST", body: JSON.stringify({ max_pages: pages, reset: backfillReset }) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `启动历史回溯失败 (HTTP ${res.status})`)
      toast({ variant: "success", text: json.message || "已启动后台历史回溯" })
      await fetchStatus(target, true)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "启动历史回溯失败") })
    } finally {
      setBusy(false)
    }
  }, [target, backfillPages, backfillReset, toast, fetchStatus])

  const stopBackfill = useCallback(async () => {
    if (!target) return
    setBusy(true)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(target.type)}/instances/${encodeURIComponent(target.id)}/actions/stop_backfill`,
        { method: "POST", body: JSON.stringify({}) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `停止回溯失败 (HTTP ${res.status})`)
      toast({ variant: "info", text: json.message || "已发送停止信号" })
      await fetchStatus(target, true)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "停止回溯失败") })
    } finally {
      setBusy(false)
    }
  }, [target, toast, fetchStatus])

  const syncLatest = useCallback(async () => {
    if (!target) return
    setSyncing(true)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(target.type)}/instances/${encodeURIComponent(target.id)}/actions/sync_latest`,
        { method: "POST", body: JSON.stringify({}) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `追新同步失败 (HTTP ${res.status})`)
      toast({ variant: "success", text: json.message || "增量追新完成" })
      await fetchStatus(target, true)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "追新同步失败") })
    } finally {
      setSyncing(false)
    }
  }, [target, toast, fetchStatus])

  const clearIndex = useCallback(async () => {
    if (!target) return
    if (!window.confirm(`确定清空「${target.name}」的本地历史索引记录与回溯游标吗？`)) return
    setBusy(true)
    try {
      const res = await apiFetch(
        `/api/plugins/${encodeURIComponent(target.type)}/instances/${encodeURIComponent(target.id)}/actions/clear_history`,
        { method: "POST", body: JSON.stringify({ all: false }) },
      )
      const json = await res.json().catch(() => ({}))
      if (!res.ok) throw new Error(json.error || `清空历史索引失败 (HTTP ${res.status})`)
      toast({ variant: "success", text: json.message || "已清空本地历史索引" })
      await fetchStatus(target, true)
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "清空历史索引失败") })
    } finally {
      setBusy(false)
    }
  }, [target, toast, fetchStatus])

  return {
    target,
    loading,
    busy,
    syncing,
    data,
    backfillPages,
    backfillReset,
    setBackfillPages,
    setBackfillReset,
    openDialog,
    closeDialog: () => setTarget(null),
    refresh: () => {
      if (target) void fetchStatus(target, false)
    },
    startBackfill,
    stopBackfill,
    syncLatest,
    clearIndex,
  }
}
