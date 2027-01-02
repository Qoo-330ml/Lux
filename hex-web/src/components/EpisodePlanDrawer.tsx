import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import {
  AlertTriangle,
  ArrowRight,
  Layers,
  Loader2,
  RefreshCw,
  Save,
  Trash2,
} from "lucide-react"
import SlidePanel from "@/components/SlidePanel"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Input } from "@/components/ui/input"
import { apiQuery, isAbortError } from "@/lib/query"
import { getErrorMessage } from "@/lib/config"
import {
  formatSEWithPart,
  resolveEpisodePlanDisplayMeta,
  summarizeEpisodePlanRows,
} from "@/lib/episodePlanTags"
import { useServerEvent } from "@/lib/sse"
import { useToast } from "@/lib/toast"

interface EpisodePlanSummary {
  plan_key: string
  subscription_id?: number
  tmdb_id: number
  media_type: string
  media_title: string
  total_files: number
  selected_files: number
  completed_files: number
  split_package_detected: boolean
  split_package_reason?: string
  updated_at: string
}

interface EpisodePlanRow {
  id: number
  plan_key: string
  file_index: number
  file_path: string
  file_size: number
  source_season: number
  source_episode: number
  library_season: number
  library_episode: number
  canonical_season: number
  canonical_episode: number
  selected: boolean
  organize_status: string
  target_path?: string
  split_package_detected: boolean
  split_package_reason?: string
  note?: string
  content_kind?: string
  episode_part_num?: number
  variant_label?: string
  air_date?: string
  archive_target?: string
}

interface EpisodePlanDrawerProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  initialPlanKey?: string
  onPlansCountChange?: (count: number) => void
}

export default function EpisodePlanDrawer({ open, onOpenChange, initialPlanKey, onPlansCountChange }: EpisodePlanDrawerProps) {
  const { toast } = useToast()
  const [summaries, setSummaries] = useState<EpisodePlanSummary[]>([])
  const [activeKey, setActiveKey] = useState<string>(initialPlanKey || "")
  const [rows, setRows] = useState<EpisodePlanRow[]>([])
  const [splitDetected, setSplitDetected] = useState(false)
  const [splitReason, setSplitReason] = useState("")
  const [loadingList, setLoadingList] = useState(false)
  const [loadingDetail, setLoadingDetail] = useState(false)
  const [saving, setSaving] = useState(false)
  const [dirtyMap, setDirtyMap] = useState<Record<number, Partial<EpisodePlanRow>>>({})
  const [remoteUpdated, setRemoteUpdated] = useState(false)
  const [categoryFilter, setCategoryFilter] = useState<"all" | "main" | "extras">("all")
  const detailAbortRef = useRef<AbortController | null>(null)
  const detailReqIdRef = useRef(0)

  const loadSummaries = useCallback(async () => {
    setLoadingList(true)
    try {
      const data = await apiQuery<{ plans: EpisodePlanSummary[] }>("/api/organizer/plans")
      const list = data.plans || []
      setSummaries(list)
      onPlansCountChange?.(list.length)
      setActiveKey((prev) => prev || initialPlanKey || list[0]?.plan_key || "")
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "加载整理计划失败") })
    } finally {
      setLoadingList(false)
    }
  }, [initialPlanKey, onPlansCountChange, toast])

  const loadPlanDetail = useCallback(
    async (planKey: string) => {
      const reqId = ++detailReqIdRef.current
      detailAbortRef.current?.abort()
      if (!planKey) {
        detailAbortRef.current = null
        setLoadingDetail(false)
        setRows([])
        setDirtyMap({})
        setRemoteUpdated(false)
        return
      }
      const ac = new AbortController()
      detailAbortRef.current = ac
      setLoadingDetail(true)
      try {
        const data = await apiQuery<{
          items: EpisodePlanRow[]
          split_package_detected: boolean
          split_package_reason?: string
        }>(`/api/organizer/plans?plan_key=${encodeURIComponent(planKey)}`, { signal: ac.signal })
        if (detailReqIdRef.current !== reqId || ac.signal.aborted) return
        setRows(data.items || [])
        setSplitDetected(Boolean(data.split_package_detected))
        setSplitReason(data.split_package_reason || "")
        setDirtyMap({})
        setRemoteUpdated(false)
        setCategoryFilter("all")
      } catch (err) {
        if (detailReqIdRef.current !== reqId || ac.signal.aborted || isAbortError(err)) return
        toast({ variant: "error", text: getErrorMessage(err, "加载计划明细失败") })
      } finally {
        if (detailReqIdRef.current === reqId) {
          if (detailAbortRef.current === ac) detailAbortRef.current = null
          setLoadingDetail(false)
        }
      }
    },
    [toast],
  )

  const dirtyCount = Object.keys(dirtyMap).length

  useEffect(() => {
    if (open) {
      if (initialPlanKey) setActiveKey(initialPlanKey)
      void loadSummaries()
    }
  }, [open, initialPlanKey, loadSummaries])

  useEffect(() => {
    if (open && activeKey) {
      void loadPlanDetail(activeKey)
    } else {
      detailReqIdRef.current += 1
      detailAbortRef.current?.abort()
      detailAbortRef.current = null
      setRemoteUpdated(false)
    }
    return () => {
      detailReqIdRef.current += 1
      detailAbortRef.current?.abort()
      detailAbortRef.current = null
    }
  }, [open, activeKey, loadPlanDetail])

  useServerEvent(
    ["downloads"],
    () => {
      if (!open) return
      void loadSummaries()
      if (!activeKey) return
      if (dirtyCount > 0) {
        setRemoteUpdated(true)
      } else {
        void loadPlanDetail(activeKey)
      }
    },
    open,
  )

  const patchRowLocal = (id: number, patch: Partial<EpisodePlanRow>) => {
    setRows((prev) => prev.map((r) => (r.id === id ? { ...r, ...patch } : r)))
    setDirtyMap((prev) => ({ ...prev, [id]: { ...(prev[id] || {}), ...patch } }))
  }

  const categorySummary = useMemo(() => summarizeEpisodePlanRows(rows), [rows])

  const filteredRows = useMemo(() => {
    if (categoryFilter === "all") return rows
    return rows.filter((r) => {
      const meta = resolveEpisodePlanDisplayMeta(r)
      return categoryFilter === "extras" ? meta.isExtras : !meta.isExtras
    })
  }, [rows, categoryFilter])

  const toggleAllExtras = (nextSelected: boolean) => {
    const extraIds = new Set<number>()
    for (const r of rows) {
      if (resolveEpisodePlanDisplayMeta(r).isExtras && r.selected !== nextSelected) {
        extraIds.add(r.id)
      }
    }
    if (extraIds.size === 0) return
    setRows((prev) => prev.map((r) => (extraIds.has(r.id) ? { ...r, selected: nextSelected } : r)))
    setDirtyMap((prev) => {
      const next = { ...prev }
      for (const id of extraIds) {
        next[id] = { ...(next[id] || {}), selected: nextSelected }
      }
      return next
    })
  }

  const handleSave = async () => {
    if (!activeKey) return
    const entries = Object.entries(dirtyMap)
    if (entries.length === 0) return
    setSaving(true)
    try {
      const patches = entries.map(([idStr, p]) => ({
        id: Number(idStr),
        selected: p.selected,
        library_season: p.library_season,
        library_episode: p.library_episode,
      }))
      const data = await apiQuery<{ items: EpisodePlanRow[] }>(
        `/api/organizer/plans/${encodeURIComponent(activeKey)}`,
        { method: "PATCH", body: JSON.stringify({ patches }) },
      )
      setRows(data.items || [])
      setDirtyMap({})
      setRemoteUpdated(false)
      toast({ variant: "success", text: `三坐标计划已保存，共更新 ${patches.length} 条文件映射` })
      void loadSummaries()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "保存失败") })
    } finally {
      setSaving(false)
    }
  }

  const handleDeletePlan = async (planKey: string) => {
    try {
      await apiQuery(`/api/organizer/plans/${encodeURIComponent(planKey)}`, { method: "DELETE" })
      toast({ variant: "success", text: `已移除整理计划 ${planKey}` })
      if (activeKey === planKey) {
        setActiveKey("")
        setRows([])
        setDirtyMap({})
        setRemoteUpdated(false)
      }
      void loadSummaries()
    } catch (err) {
      toast({ variant: "error", text: getErrorMessage(err, "删除失败") })
    }
  }

  return (
    <SlidePanel
      open={open}
      onClose={() => onOpenChange(false)}
      title="三坐标逐文件整理计划"
      description="查看并调整每个文件的 源季集 → 入库季集 → TMDB 规范季集 映射，支持拆分合集逐集勾选"
      width="896px"
    >
      <div className="space-y-4">
        <div className="flex items-center justify-between gap-2">
          <div className="flex flex-wrap items-center gap-1.5">
            {summaries.map((s) => (
              <button
                key={s.plan_key}
                type="button"
                onClick={() => setActiveKey(s.plan_key)}
                className={`rounded-full px-3 py-1 text-xs border transition-all flex items-center gap-1.5 ${
                  activeKey === s.plan_key
                    ? "border-primary bg-primary/15 text-primary font-medium"
                    : "border-border/70 bg-card/50 text-muted-foreground hover:text-foreground"
                }`}
              >
                <span className="truncate max-w-[160px]">{s.media_title || s.plan_key}</span>
                <span className="text-[10px] opacity-80">
                  {s.selected_files}/{s.total_files}
                </span>
                {s.split_package_detected && <AlertTriangle className="h-3 w-3 text-amber-500" />}
              </button>
            ))}
          </div>
          <Button variant="ghost" size="sm" onClick={() => void loadSummaries()} disabled={loadingList}>
            <RefreshCw className={`h-3.5 w-3.5 ${loadingList ? "animate-spin" : ""}`} />
          </Button>
        </div>

        {summaries.length === 0 && !loadingList ? (
          <EmptyState
            icon={<Layers className="h-8 w-8 text-muted-foreground/60" />}
            title="暂无三坐标整理计划"
            description="通过「智能链接提交」或拆季任务生成计划后，可在此逐文件勾选与覆写入库季集。"
          />
        ) : (
          <div className="space-y-3">
            {remoteUpdated && (
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-blue-500/35 bg-blue-500/10 px-3.5 py-2 text-xs text-blue-700 dark:text-blue-300">
                <span>远端整理计划已更新，为保留未保存改动已暂停自动覆盖。</span>
                <Button
                  type="button"
                  variant="outline"
                  size="xs"
                  className="h-6 px-2 text-[11px]"
                  onClick={() => {
                    if (activeKey) void loadPlanDetail(activeKey)
                  }}
                >
                  <RefreshCw className="mr-1 h-3 w-3" />
                  点击刷新
                </Button>
              </div>
            )}

            {splitDetected && (
              <div className="rounded-xl border border-amber-500/35 bg-amber-500/10 px-3.5 py-2.5 text-xs text-amber-700 dark:text-amber-300 flex items-start gap-2">
                <AlertTriangle className="h-4 w-4 shrink-0 mt-0.5" />
                <div>
                  <div className="font-semibold">检测到拆分合集 / 跨季重映射</div>
                  {splitReason && <div className="mt-0.5 opacity-90">{splitReason}</div>}
                </div>
              </div>
            )}

            {!loadingDetail && (categorySummary.partCount > 0 || categorySummary.extrasCount > 0 || categorySummary.pilotOrDateCount > 0) && (
              <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-border/70 bg-muted/25 px-3 py-2 text-[11px]">
                <div className="flex flex-wrap items-center gap-1.5">
                  {categorySummary.partCount > 0 && (
                    <Badge variant="blue" className="text-[10px]">
                      分段堆叠 {categorySummary.partCount} 项
                    </Badge>
                  )}
                  {categorySummary.extrasCount > 0 && (
                    <Badge variant="outline" className="border-violet-500/35 bg-violet-500/10 text-violet-700 dark:text-violet-300 text-[10px]">
                      extras 衍生 {categorySummary.selectedExtrasCount}/{categorySummary.extrasCount}
                    </Badge>
                  )}
                  {categorySummary.pilotOrDateCount > 0 && (
                    <Badge variant="teal" className="text-[10px]">
                      先导/日期对齐 {categorySummary.pilotOrDateCount}
                    </Badge>
                  )}
                </div>
                <div className="flex flex-wrap items-center gap-1.5">
                  {categorySummary.extrasCount > 0 && (
                    <>
                      <div className="inline-flex items-center rounded-lg border border-border/70 bg-background/70 p-0.5 text-[10.5px]">
                        {(
                          [
                            { key: "all", label: `全部 (${rows.length})` },
                            { key: "main", label: `正片 (${rows.length - categorySummary.extrasCount})` },
                            { key: "extras", label: `extras (${categorySummary.extrasCount})` },
                          ] as const
                        ).map((opt) => (
                          <button
                            key={opt.key}
                            type="button"
                            onClick={() => setCategoryFilter(opt.key)}
                            className={`rounded-md px-2 py-0.5 transition-colors cursor-pointer ${
                              categoryFilter === opt.key
                                ? "bg-primary/15 text-primary font-medium"
                                : "text-muted-foreground hover:text-foreground"
                            }`}
                          >
                            {opt.label}
                          </button>
                        ))}
                      </div>
                      <Button
                        type="button"
                        variant="ghost"
                        size="xs"
                        className="h-6 px-2 text-[10.5px]"
                        onClick={() => toggleAllExtras(categorySummary.selectedExtrasCount < categorySummary.extrasCount)}
                      >
                        {categorySummary.selectedExtrasCount < categorySummary.extrasCount ? "全选 extras" : "取消 extras"}
                      </Button>
                    </>
                  )}
                </div>
              </div>
            )}

            {loadingDetail ? (
              <div className="py-12 flex items-center justify-center text-xs text-muted-foreground gap-2">
                <Loader2 className="h-4 w-4 animate-spin" />
                加载文件三坐标...
              </div>
            ) : (
              <div className="rounded-2xl border border-border/70 overflow-hidden bg-card/50">
                {/* 移动端堆叠卡片视图 */}
                <div className="max-h-[460px] overflow-y-auto divide-y divide-border/50 md:hidden">
                  {filteredRows.map((r) => {
                    const meta = resolveEpisodePlanDisplayMeta(r)
                    return (
                    <div
                      key={r.id}
                      className={`space-y-2 p-3 text-xs ${r.selected ? "" : "opacity-55"}`}
                    >
                      <div className="flex items-start gap-2">
                        <input
                          type="checkbox"
                          checked={r.selected}
                          onChange={(e) => patchRowLocal(r.id, { selected: e.target.checked })}
                          className="mt-0.5 shrink-0 rounded border-input accent-primary"
                        />
                        <div className="min-w-0 flex-1">
                          <div className="flex flex-wrap items-center gap-1">
                            {meta.partNum > 0 && (
                              <Badge variant="blue" className="px-1.5 py-0 text-[10px]">
                                Part {meta.partNum}
                              </Badge>
                            )}
                            {meta.isExtras && (
                              <Badge
                                variant="outline"
                                className="border-violet-500/35 bg-violet-500/10 px-1.5 py-0 text-[10px] text-violet-700 dark:text-violet-300"
                              >
                                extras{meta.variantLabel && meta.variantLabel !== "衍生内容" ? ` · ${meta.variantLabel}` : ""}
                              </Badge>
                            )}
                            {meta.isPilot && (
                              <Badge variant="teal" className="px-1.5 py-0 text-[10px]">
                                先导片 E00
                              </Badge>
                            )}
                            {meta.airDate && (
                              <Badge variant="outline" className="px-1.5 py-0 text-[10px] font-mono">
                                {meta.airDate}
                              </Badge>
                            )}
                          </div>
                          <div className="mt-0.5 break-all font-mono text-[11.5px] leading-snug text-foreground" title={r.file_path}>
                            {r.file_path}
                          </div>
                          {r.note && (
                            <div
                              className={`mt-0.5 break-words text-[10.5px] ${
                                meta.isNeutralNote
                                  ? "text-muted-foreground"
                                  : "text-amber-600 dark:text-amber-400"
                              }`}
                            >
                              {r.note}
                            </div>
                          )}
                        </div>
                        <Badge
                          variant={
                            r.organize_status === "completed"
                              ? "success"
                              : r.organize_status === "failed"
                                ? "destructive"
                                : r.selected
                                  ? "blue"
                                  : "outline"
                          }
                          className="shrink-0 text-[10px]"
                        >
                          {r.organize_status === "completed"
                            ? "已整理"
                            : r.organize_status === "failed"
                              ? "失败"
                              : r.selected
                                ? "待整理"
                                : "跳过"}
                        </Badge>
                      </div>
                      <div className="flex flex-wrap items-center justify-between gap-2 pl-5">
                        <div className="flex items-center gap-1.5 font-mono text-[11px] text-muted-foreground">
                          <span>源 {formatSEWithPart(r.source_season, r.source_episode, meta.partNum)}</span>
                          <ArrowRight className="h-3 w-3 opacity-60" />
                          <span className={meta.isExtras ? "text-violet-600 dark:text-violet-300" : "text-primary"}>
                            {meta.isExtras
                              ? "extras/"
                              : `TMDB ${formatSEWithPart(r.canonical_season, r.canonical_episode, meta.partNum)}`}
                          </span>
                        </div>
                        <div className="flex items-center gap-1.5">
                          <span className="text-[11px] text-muted-foreground">S</span>
                          <Input
                            type="number"
                            min={0}
                            value={r.library_season}
                            onChange={(e) => patchRowLocal(r.id, { library_season: Number(e.target.value) || 0 })}
                            className="h-8 w-14 px-2 py-1 text-center text-xs font-mono [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
                          />
                          <span className="text-[11px] text-muted-foreground">E</span>
                          <Input
                            type="number"
                            min={0}
                            value={r.library_episode}
                            onChange={(e) => patchRowLocal(r.id, { library_episode: Number(e.target.value) || 0 })}
                            className="h-8 w-14 px-2 py-1 text-center text-xs font-mono [appearance:textfield] [&::-webkit-inner-spin-button]:appearance-none [&::-webkit-outer-spin-button]:appearance-none"
                          />
                        </div>
                      </div>
                    </div>
                  )})}
                </div>

                {/* 桌面端六列表格视图 */}
                <div className="hidden md:block overflow-x-auto">
                  <div className="min-w-[680px]">
                    <div className="grid grid-cols-[28px_1fr_104px_138px_112px_72px] gap-2 px-3 py-2 text-[11px] font-medium text-muted-foreground border-b border-border/60 bg-muted/30">
                      <span>选</span>
                      <span>文件路径</span>
                      <span>源坐标</span>
                      <span>入库坐标（可改）</span>
                      <span>TMDB 规范</span>
                      <span>状态</span>
                    </div>
                    <div className="max-h-[420px] overflow-y-auto divide-y divide-border/50">
                      {filteredRows.map((r) => {
                        const meta = resolveEpisodePlanDisplayMeta(r)
                        return (
                        <div
                          key={r.id}
                          className={`grid grid-cols-[28px_1fr_104px_138px_112px_72px] gap-2 items-center px-3 py-2 text-xs ${
                            r.selected ? "" : "opacity-55"
                          }`}
                        >
                          <input
                            type="checkbox"
                            checked={r.selected}
                            onChange={(e) => patchRowLocal(r.id, { selected: e.target.checked })}
                            className="rounded border-input accent-primary"
                          />
                          <div className="min-w-0">
                            <div className="flex items-center gap-1.5 min-w-0">
                              <div className="truncate font-mono text-[11px]" title={r.file_path}>
                                {r.file_path}
                              </div>
                              {meta.partNum > 0 && (
                                <Badge variant="blue" className="shrink-0 px-1.5 py-0 text-[10px]">
                                  Part {meta.partNum}
                                </Badge>
                              )}
                              {meta.isExtras && (
                                <Badge
                                  variant="outline"
                                  className="shrink-0 border-violet-500/35 bg-violet-500/10 px-1.5 py-0 text-[10px] text-violet-700 dark:text-violet-300"
                                >
                                  extras{meta.variantLabel && meta.variantLabel !== "衍生内容" ? ` · ${meta.variantLabel}` : ""}
                                </Badge>
                              )}
                              {meta.isPilot && (
                                <Badge variant="teal" className="shrink-0 px-1.5 py-0 text-[10px]">
                                  先导片
                                </Badge>
                              )}
                              {meta.airDate && (
                                <Badge variant="outline" className="shrink-0 px-1.5 py-0 text-[10px] font-mono">
                                  {meta.airDate}
                                </Badge>
                              )}
                            </div>
                            {r.note && (
                              <div
                                className={`text-[10px] truncate ${
                                  meta.isNeutralNote
                                    ? "text-muted-foreground"
                                    : "text-amber-600 dark:text-amber-400"
                                }`}
                                title={r.target_path ? `${r.note} → ${r.target_path}` : r.note}
                              >
                                {r.note}
                              </div>
                            )}
                          </div>
                          <div className="font-mono text-[11px] text-muted-foreground">
                            {formatSEWithPart(r.source_season, r.source_episode, meta.partNum)}
                          </div>
                          <div className="flex items-center gap-1">
                            <span className="text-[10px] text-muted-foreground">S</span>
                            <Input
                              type="number"
                              min={0}
                              value={r.library_season}
                              onChange={(e) => patchRowLocal(r.id, { library_season: Number(e.target.value) || 0 })}
                              className="h-7 w-12 px-1.5 py-0.5 text-[11px] font-mono"
                            />
                            <span className="text-[10px] text-muted-foreground">E</span>
                            <Input
                              type="number"
                              min={0}
                              value={r.library_episode}
                              onChange={(e) => patchRowLocal(r.id, { library_episode: Number(e.target.value) || 0 })}
                              className="h-7 w-12 px-1.5 py-0.5 text-[11px] font-mono"
                            />
                          </div>
                          <div className={`font-mono text-[11px] flex items-center gap-1 ${meta.isExtras ? "text-violet-600 dark:text-violet-300" : "text-primary"}`}>
                            <ArrowRight className="h-3 w-3 shrink-0 opacity-60" />
                            <span className="truncate">
                              {meta.isExtras
                                ? "extras/"
                                : formatSEWithPart(r.canonical_season, r.canonical_episode, meta.partNum)}
                            </span>
                          </div>
                          <div>
                            <Badge
                              variant={
                                r.organize_status === "completed"
                                  ? "success"
                                  : r.organize_status === "failed"
                                    ? "destructive"
                                    : r.selected
                                      ? "blue"
                                      : "outline"
                              }
                              className="text-[10px]"
                            >
                              {r.organize_status === "completed"
                                ? "已整理"
                                : r.organize_status === "failed"
                                  ? "失败"
                                  : r.selected
                                    ? "待整理"
                                    : "跳过"}
                            </Badge>
                          </div>
                        </div>
                      )})}
                    </div>
                  </div>
                </div>
              </div>
            )}

            <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
              {activeKey ? (
                <Button
                  variant="ghost"
                  size="sm"
                  className="text-destructive hover:text-destructive gap-1.5"
                  onClick={() => void handleDeletePlan(activeKey)}
                >
                  <Trash2 className="h-3.5 w-3.5" />
                  删除该计划
                </Button>
              ) : (
                <div />
              )}
              <div className="ml-auto flex items-center gap-2">
                <Button variant="outline" size="sm" onClick={() => onOpenChange(false)}>
                  关闭
                </Button>
                <Button size="sm" onClick={handleSave} disabled={saving || dirtyCount === 0} className="gap-1.5">
                  {saving ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Save className="h-3.5 w-3.5" />}
                  保存改动{dirtyCount > 0 ? ` (${dirtyCount})` : ""}
                </Button>
              </div>
            </div>
          </div>
        )}
      </div>
    </SlidePanel>
  )
}
