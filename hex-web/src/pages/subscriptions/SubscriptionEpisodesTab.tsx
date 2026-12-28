import { useMemo, useState } from "react"
import { Calendar, Clock, RefreshCw, RotateCcw, Zap } from "lucide-react"
import { cn, isEmbeddedInLux } from "@/lib/utils"
import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  formatCountdown,
  formatPartNumsLong,
  formatPartWindowRemaining,
  formatQualitySummary,
  getWantedPartSummary,
  wantedCellClass,
  wantedStatusMeta,
} from "./constants"
import { formatScheduleDayLabel, formatShortAirDate, getLocalTodayString } from "./scheduleUtils"
import type { SubscriptionDetail, WantedItemView } from "./types"

type SubscriptionEpisodesTabProps = {
  detail: SubscriptionDetail
  selectedWantedId: number
  onSelectWantedId: (id: number) => void
  grabbingWantedId: number
  reselectingWantedId: number
  restoringDeletionId: number
  onEpisodeFloor: (subId: number, seasonNumber: number, floor: number, dismiss: boolean) => Promise<void>
  onGrabWanted: (subId: number, wantedId: number) => Promise<void>
  onReselectWanted: (subId: number, wantedId: number) => Promise<void>
  onRestoreDeletion: (deletionId: number) => Promise<void>
}

export function SubscriptionEpisodesTab({
  detail,
  selectedWantedId,
  onSelectWantedId,
  grabbingWantedId,
  reselectingWantedId,
  restoringDeletionId,
  onEpisodeFloor,
  onGrabWanted,
  onReselectWanted,
  onRestoreDeletion,
}: SubscriptionEpisodesTabProps) {
  const [episodeViewMode, setEpisodeViewMode] = useState<"grid" | "schedule">("grid")

  const groupedWanted = useMemo(() => {
    const map = new Map<number, WantedItemView[]>()
    for (const w of detail.wanted_items) {
      const list = map.get(w.season_number) || []
      list.push(w)
      map.set(w.season_number, list)
    }
    return Array.from(map.entries()).sort((a, b) => a[0] - b[0])
  }, [detail])

  const selectedWanted = useMemo(() => {
    if (detail.wanted_items.length === 0) return null
    return detail.wanted_items.find(w => w.id === selectedWantedId) || detail.wanted_items[0]
  }, [detail, selectedWantedId])

  const selectedPartSummary = useMemo(
    () => getWantedPartSummary(selectedWanted?.selection_state),
    [selectedWanted]
  )

  return (
    <div className="space-y-4">
      {detail.pending_hints && detail.pending_hints.length > 0 && (
        <div className="space-y-2 rounded-xl border border-amber-500/40 bg-amber-500/10 p-3">
          <div className="font-semibold text-amber-700 dark:text-amber-300">TMDB 集数少录提醒（集数下限纠偏）</div>
          {detail.pending_hints.map(hint => (
            <div key={hint.season_number} className="flex flex-wrap items-center justify-between gap-2">
              <span>
                {hint.season_number === 0 ? "特别篇（S00）" : `第 ${hint.season_number} 季`} TMDB 仅录 {hint.known_count} 集，候选资源已出现第 {hint.suggested} 集
              </span>
              <div className="flex items-center gap-1.5">
                <Button size="xs" onClick={() => void onEpisodeFloor(detail.id, hint.season_number, hint.suggested, false)}>
                  扩展至 {hint.suggested} 集
                </Button>
                <Button size="xs" variant="ghost" onClick={() => void onEpisodeFloor(detail.id, hint.season_number, hint.suggested, true)}>
                  忽略
                </Button>
              </div>
            </div>
          ))}
        </div>
      )}

      <div className="space-y-2.5 rounded-xl border border-border bg-card p-3.5 shadow-[var(--hg-shadow-card)]">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="space-y-0.5">
            <h3 className="font-semibold text-foreground">单集缺口矩阵（点选查看版本、失败原因与重选）</h3>
            <span className="block text-[11px] text-muted-foreground">
              绿=已入库 · 蓝=进行中 · 黄=等待 · 红=失败
            </span>
          </div>
          <div className="inline-flex items-center rounded-lg bg-secondary p-0.5 text-[11px]">
            <button
              type="button"
              onClick={() => setEpisodeViewMode("grid")}
              className={cn(
                "rounded-md px-2 py-0.5 font-medium transition-all cursor-pointer",
                episodeViewMode === "grid"
                  ? "bg-card text-foreground shadow-xs"
                  : "text-muted-foreground hover:text-foreground"
              )}
            >
              网格视图
            </button>
            <button
              type="button"
              onClick={() => setEpisodeViewMode("schedule")}
              className={cn(
                "inline-flex items-center gap-1 rounded-md px-2 py-0.5 font-medium transition-all cursor-pointer",
                episodeViewMode === "schedule"
                  ? "bg-card text-foreground shadow-xs"
                  : "text-muted-foreground hover:text-foreground"
              )}
            >
              <Calendar className="h-3 w-3" />
              更新排期
            </button>
          </div>
        </div>

        {episodeViewMode === "grid" ? (
          <div className="space-y-2.5">
            {groupedWanted.map(([seasonNum, items]) => (
              <div key={seasonNum} className="space-y-1.5 rounded-xl border border-border/70 bg-background/60 p-2.5">
                <div className="text-xs font-medium text-foreground">
                  {detail.kind === "movie"
                    ? "电影本体"
                    : seasonNum === 0
                      ? "第 0 季 · 特别篇"
                      : `第 ${seasonNum} 季`}（
                  {items.filter(i => i.in_scope && i.status === "fulfilled").length}/
                  {items.filter(i => i.in_scope).length}）
                </div>
                <div className="flex flex-wrap gap-1.5">
                  {items.map(w => {
                    const isSelected = selectedWanted?.id === w.id
                    const todayStr = getLocalTodayString()
                    const shortDate = w.air_date ? formatShortAirDate(w.air_date, todayStr) : ""
                    const partSummary = getWantedPartSummary(w.selection_state)
                    const tipParts = [
                      detail.kind === "movie"
                        ? "电影正片"
                        : `S${String(w.season_number).padStart(2, "0")}E${String(w.episode_number).padStart(2, "0")}`,
                      w.episode_name,
                      w.air_date ? `播出：${w.air_date}` : "",
                      partSummary.fulfilledParts.length > 0
                        ? `已入库：${formatPartNumsLong(partSummary.fulfilledParts)}`
                        : "",
                      partSummary.activeParts.length > 0
                        ? `追更中：${formatPartNumsLong(partSummary.activeParts)}`
                        : "",
                      partSummary.isWindowActive
                        ? `后续 Part 观察期（${formatPartWindowRemaining(partSummary.windowUntil)}）`
                        : "",
                    ].filter(Boolean)
                    return (
                      <button
                        key={w.id}
                        type="button"
                        title={tipParts.join(" · ")}
                        onClick={() => onSelectWantedId(w.id)}
                        className={cn(
                          "relative flex flex-col items-center rounded-lg border px-2.5 py-1 text-[11px] font-semibold tabular-nums transition-all cursor-pointer",
                          wantedCellClass(w.status, w.in_scope),
                          partSummary.isWindowActive && w.status === "fulfilled" && "border-sky-500/60",
                          isSelected && "ring-2 ring-primary ring-offset-1 ring-offset-background"
                        )}
                      >
                        {(partSummary.isFollowupPending || partSummary.isWindowActive) && (
                          <span
                            className={cn(
                              "absolute -top-1 -right-1 h-2 w-2 rounded-full ring-2 ring-background",
                              partSummary.isFollowupPending ? "bg-sky-500 animate-pulse" : "bg-sky-400"
                            )}
                          />
                        )}
                        <span>
                          {grabbingWantedId === w.id
                            ? "..."
                            : detail.kind === "movie"
                              ? "正片"
                              : `E${String(w.episode_number).padStart(2, "0")}`}
                          {w.status === "failed" ? "!" : ""}
                        </span>
                        {partSummary.compactLabel ? (
                          <span className="text-[9px] font-medium leading-tight opacity-90">
                            {partSummary.compactLabel}
                          </span>
                        ) : shortDate ? (
                          <span className="text-[9px] font-normal opacity-75 leading-tight">
                            {shortDate}
                          </span>
                        ) : null}
                      </button>
                    )
                  })}
                </div>
              </div>
            ))}
          </div>
        ) : (
          <div className="space-y-2.5">
            {groupedWanted.map(([seasonNum, items]) => {
              const todayStr = getLocalTodayString()
              return (
                <div key={seasonNum} className="space-y-1.5 rounded-xl border border-border/70 bg-background/60 p-2.5">
                  <div className="text-xs font-medium text-foreground">
                    {detail.kind === "movie" ? "电影本体" : `第 ${seasonNum} 季`}（
                    {items.filter(i => i.in_scope && i.status === "fulfilled").length}/
                    {items.filter(i => i.in_scope).length}）
                  </div>
                  <div className="divide-y divide-border/50 rounded-lg border border-border/60 bg-card/70">
                    {items.map(w => {
                      const isSelected = selectedWanted?.id === w.id
                      const stMeta = wantedStatusMeta(w.status, w.in_scope)
                      const partSummary = getWantedPartSummary(w.selection_state)
                      const epLabel = detail.kind === "movie"
                        ? "正片"
                        : `E${String(w.episode_number).padStart(2, "0")}`
                      const isTodayAir = w.air_date === todayStr
                      return (
                        <button
                          key={w.id}
                          type="button"
                          onClick={() => onSelectWantedId(w.id)}
                          className={cn(
                            "flex w-full flex-col gap-1 px-2.5 py-2 text-left text-[11.5px] transition-colors cursor-pointer hover:bg-primary/[0.04] sm:flex-row sm:items-center sm:justify-between sm:gap-2",
                            isSelected && "bg-primary/[0.08]"
                          )}
                        >
                          <div className="flex w-full min-w-0 items-center justify-between gap-2 sm:w-auto sm:flex-1">
                            <div className="flex min-w-0 flex-1 items-center gap-2">
                              <span className="w-9 shrink-0 font-mono font-semibold text-foreground tabular-nums sm:w-10">
                                {epLabel}
                              </span>
                              <span className="min-w-0 flex-1 truncate text-foreground/90" title={w.episode_name || undefined}>
                                {w.episode_name || (detail.kind === "movie" ? detail.title : `第 ${w.episode_number} 集`)}
                              </span>
                              {partSummary.compactLabel && (
                                <Badge variant={partSummary.isFollowupPending ? "blue" : "outline"} className="shrink-0 px-1.5 py-0 text-[10px]">
                                  {partSummary.compactLabel}
                                </Badge>
                              )}
                            </div>
                            <Badge variant={stMeta.variant} className="shrink-0 text-[10px] sm:hidden">
                              {stMeta.label}
                            </Badge>
                          </div>
                          <div className="flex shrink-0 items-center gap-2 pl-11 sm:pl-0">
                            <span
                              className={cn(
                                "text-[11px] tabular-nums",
                                isTodayAir ? "font-semibold text-emerald-600 dark:text-emerald-400" : "text-muted-foreground"
                              )}
                            >
                              {w.air_date ? formatScheduleDayLabel(w.air_date, todayStr) : "日期待定"}
                            </span>
                            {partSummary.isWindowActive && !partSummary.isFollowupPending && (
                              <Badge variant="blue" className="hidden text-[10px] sm:inline-flex">
                                追更观察
                              </Badge>
                            )}
                            <Badge variant={stMeta.variant} className="hidden text-[10px] sm:inline-flex">
                              {stMeta.label}
                            </Badge>
                          </div>
                        </button>
                      )
                    })}
                  </div>
                </div>
              )
            })}
          </div>
        )}

        {/* Inline Single-Episode Inspector */}
        {selectedWanted && (
          <div className="space-y-2.5 rounded-xl border border-primary/30 bg-primary/[0.06] p-3">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex flex-wrap items-center gap-1.5">
                <span className="font-semibold text-foreground">
                  单集 Inspector ·{" "}
                  {detail.kind === "movie"
                    ? "电影正片"
                    : `S${String(selectedWanted.season_number).padStart(2, "0")}E${String(selectedWanted.episode_number).padStart(2, "0")}`}
                </span>
                {selectedWanted.episode_name && (
                  <span className="text-[11.5px] font-medium text-foreground/85">
                    {selectedWanted.episode_name}
                  </span>
                )}
                <Badge variant={wantedStatusMeta(selectedWanted.status, selectedWanted.in_scope).variant}>
                  {wantedStatusMeta(selectedWanted.status, selectedWanted.in_scope).label}
                </Badge>
                {selectedPartSummary.fulfilledParts.length > 0 && (
                  <Badge variant="success">
                    已入库 {selectedPartSummary.fulfilledLabel}
                  </Badge>
                )}
                {selectedPartSummary.isFollowupPending && (
                  <Badge variant="blue">
                    {selectedPartSummary.activeParts.length > 0
                      ? `追更 ${selectedPartSummary.activeLabel} 中`
                      : "追更后续分段中"}
                  </Badge>
                )}
                {selectedWanted.emby_synced && <Badge variant="success">{isEmbeddedInLux() ? "媒体库已对齐" : "Emby 已对齐"}</Badge>}
              </div>
              {selectedWanted.air_date && (
                <span className="text-[11px] text-muted-foreground tabular-nums">
                  播出：{selectedWanted.air_date}
                </span>
              )}
            </div>

            <div className="space-y-2 rounded-xl border border-border bg-card p-3">
              <div className="space-y-1">
                <div className="font-medium text-foreground">
                  {formatQualitySummary(selectedWanted.current_quality) ||
                    selectedWanted.selection_state?.best_candidate_quality ||
                    (selectedWanted.status === "fulfilled" ? "已入库（未记录指纹细节）" : "暂未入库")}
                </div>
                <div className="flex flex-wrap gap-x-3 gap-y-1 text-[11px] text-muted-foreground">
                  {selectedWanted.current_storage_id && <span>云盘：{selectedWanted.current_storage_id}</span>}
                  {selectedWanted.locked_series_key && <span>同季跟组：{selectedWanted.locked_series_key}</span>}
                  {selectedWanted.search_attempts > 0 && <span>已尝试搜源：{selectedWanted.search_attempts} 次</span>}
                </div>
                {selectedWanted.current_file_path && (
                  <div className="truncate font-mono text-[10.5px] text-muted-foreground" title={selectedWanted.current_file_path}>
                    路径：{selectedWanted.current_file_path}
                  </div>
                )}
              </div>

              {selectedPartSummary.hasPartTracking && (
                <div className="space-y-1.5 rounded-lg border border-sky-500/30 bg-sky-500/[0.06] p-2.5 text-[11px]">
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <span className="font-semibold text-foreground">
                      同集多 Part 堆叠追更
                    </span>
                    {selectedPartSummary.windowUntil && (
                      <span className="inline-flex items-center gap-1 text-[10.5px] text-sky-700 dark:text-sky-300">
                        <Clock className="h-3 w-3" />
                        后续分段观察期：{formatPartWindowRemaining(selectedPartSummary.windowUntil)}
                      </span>
                    )}
                  </div>
                  <div className="flex flex-wrap items-center gap-1.5">
                    {Array.from(
                      new Set([
                        1,
                        2,
                        ...selectedPartSummary.fulfilledParts,
                        ...selectedPartSummary.activeParts,
                        ...(selectedPartSummary.fulfilledParts.length >= 2 ||
                        selectedPartSummary.activeParts.some(p => p >= 3)
                          ? [3]
                          : []),
                      ])
                    )
                      .sort((a, b) => a - b)
                      .map(partNum => {
                        const isDone = selectedPartSummary.fulfilledParts.includes(partNum)
                        const isActive = selectedPartSummary.activeParts.includes(partNum)
                        return (
                          <span
                            key={partNum}
                            className={cn(
                              "inline-flex items-center gap-1 rounded-md border px-2 py-0.5 text-[10.5px] font-medium",
                              isDone
                                ? "border-emerald-500/40 bg-emerald-500/15 text-emerald-700 dark:text-emerald-300"
                                : isActive
                                  ? "border-sky-500/45 bg-sky-500/15 text-sky-700 dark:text-sky-300"
                                  : "border-dashed border-border bg-background/60 text-muted-foreground"
                            )}
                          >
                            Part {partNum}
                            <span className="text-[9.5px] opacity-85">
                              {isDone ? "已入库" : isActive ? "抓取整理中" : "待发现"}
                            </span>
                          </span>
                        )
                      })}
                  </div>
                  <p className="text-[10.5px] text-muted-foreground">
                    已入库分段保留原文件，后续分段自动按 <code className="font-mono">- partN</code> 堆叠入库，不会触发旧段覆盖或删除。
                  </p>
                </div>
              )}

              {selectedWanted.selection_state &&
                (selectedWanted.selection_state.reason ||
                  selectedWanted.selection_state.best_candidate_title ||
                  selectedWanted.selection_state.wait_until ||
                  selectedWanted.selection_state.expected_import_at ||
                  selectedWanted.selection_state.prediction) && (
                <div className="space-y-1 rounded-lg border border-border/70 bg-background/80 p-2 text-[11px]">
                  {selectedWanted.selection_state.reason && (
                    <p className="text-foreground">{selectedWanted.selection_state.reason}</p>
                  )}
                  {selectedWanted.selection_state.best_candidate_title && (
                    <p className="break-all font-mono text-[10.5px] text-muted-foreground">
                      当前候选：{selectedWanted.selection_state.best_candidate_title}
                    </p>
                  )}
                  <div className="flex flex-wrap gap-3 text-[10.5px] text-muted-foreground">
                    {selectedWanted.selection_state.wait_until && (
                      <span className="inline-flex items-center gap-1">
                        <Clock className="h-3 w-3" />
                        等待截止：{formatCountdown(selectedWanted.selection_state.wait_until)}
                      </span>
                    )}
                    {selectedWanted.selection_state.expected_import_at && (
                      <span>预计入库：{formatCountdown(selectedWanted.selection_state.expected_import_at)}</span>
                    )}
                    {selectedWanted.selection_state.prediction && (
                      <span>
                        历史准时：{selectedWanted.selection_state.prediction.on_time_samples || 0}/
                        {selectedWanted.selection_state.prediction.mature_samples || 0}
                      </span>
                    )}
                  </div>
                </div>
              )}

              {selectedWanted.in_scope && (
                <div className="flex flex-wrap items-center gap-1.5 pt-0.5">
                  {(selectedWanted.status === "wanted" ||
                    selectedWanted.status === "waiting" ||
                    selectedWanted.status === "awaiting_subtitles" ||
                    selectedWanted.status === "failed") && (
                    <Button
                      size="xs"
                      disabled={grabbingWantedId === selectedWanted.id}
                      onClick={() => void onGrabWanted(detail.id, selectedWanted.id)}
                    >
                      <Zap className="h-3 w-3" />
                      {selectedWanted.status === "waiting" || selectedWanted.status === "awaiting_subtitles"
                        ? "跳过等待立即抓"
                        : "立即补抓本集"}
                    </Button>
                  )}
                  {selectedWanted.status !== "wanted" && (
                    <Button
                      size="xs"
                      variant="outline"
                      disabled={reselectingWantedId === selectedWanted.id}
                      onClick={() => void onReselectWanted(detail.id, selectedWanted.id)}
                    >
                      <RefreshCw className="h-3 w-3" />
                      {reselectingWantedId === selectedWanted.id ? "重置中..." : "拉黑旧源并重选"}
                    </Button>
                  )}
                  {selectedWanted.selection_state?.pending_deletion_id ? (
                    <Button
                      size="xs"
                      variant="outline"
                      disabled={restoringDeletionId === selectedWanted.selection_state.pending_deletion_id}
                      onClick={() => void onRestoreDeletion(selectedWanted.selection_state!.pending_deletion_id!)}
                    >
                      <RotateCcw className="h-3 w-3" />
                      恢复旧文件 #{selectedWanted.selection_state.pending_deletion_id}
                    </Button>
                  ) : null}
                </div>
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  )
}
