import { memo, useEffect, useMemo, useState } from "react"
import {
  ArrowUpCircle,
  Calendar,
  Clock,
  Film,
  Pause,
  Play,
  Plus,
  Sparkles,
  Trash2,
  Tv,
  Zap,
} from "lucide-react"
import { cn, isEmbeddedInLux } from "@/lib/utils"
import { TMDB_THUMB_BASE } from "@/lib/tmdbImage"
import { Button } from "@/components/ui/button"
import { EmptyState } from "@/components/ui/empty-state"
import { Pagination } from "@/components/ui/pagination"
import {
  TMDB_IMAGE_BASE,
  formatCountdown,
  formatStorageCompactLabel,
  subscriptionStatusMeta,
} from "./constants"
import { formatEpisodeLabel, formatShortAirDate, getLocalTodayString } from "./scheduleUtils"
import type { StorageOption, SubscriptionSummary } from "./types"

const DEFAULT_PAGE_SIZE = 48
const PAGE_SIZE_OPTIONS = [24, 48, 96]

type Props = {
  subscriptions: SubscriptionSummary[]
  totalCount: number
  loading: boolean
  viewMode: "poster" | "card"
  batchMode: boolean
  selectedIds: Set<number>
  searchingIds: Set<number>
  storages: StorageOption[]
  defaultStorageId: string
  onOpenDiscover: () => void
  onOpenDetail: (id: number) => void
  onToggleSelect: (id: number) => void
  onSearchNow: (sub: SubscriptionSummary) => void
  onTogglePause: (sub: SubscriptionSummary) => void
  onRequestDelete: (target: { id: number; title: string }) => void
}

type CardItemProps = {
  sub: SubscriptionSummary
  todayStr: string
  batchMode: boolean
  isSelected: boolean
  isSearching: boolean
  deferred: boolean
  storages: StorageOption[]
  defaultStorageId: string
  onOpenDetail: (id: number) => void
  onToggleSelect: (id: number) => void
  onSearchNow: (sub: SubscriptionSummary) => void
  onTogglePause: (sub: SubscriptionSummary) => void
  onRequestDelete: (target: { id: number; title: string }) => void
}

const SubscriptionPosterItem = memo(function SubscriptionPosterItem({
  sub,
  todayStr,
  batchMode,
  isSelected,
  isSearching,
  deferred,
  onOpenDetail,
  onToggleSelect,
  onSearchNow,
  onTogglePause,
  onRequestDelete,
}: CardItemProps) {
  const total = sub.total_units || 0
  const donePct = total > 0 ? Math.min(100, Math.round((sub.fulfilled_units / total) * 100)) : 0
  const waitPct = total > 0 ? Math.min(100 - donePct, Math.round((sub.waiting_units / total) * 100)) : 0
  const isWaitingLive = sub.waiting_units > 0 && Boolean(sub.next_expected_import_at)
  const isFulfilled = total > 0 && sub.fulfilled_units >= total && sub.missing_units === 0 && !sub.upgrading_units
  const isTodayAir = Boolean(sub.next_episode && sub.next_episode.air_date === todayStr)

  let subtitle = ""
  if (isSearching) {
    subtitle = "后台搜源中..."
  } else if (isWaitingLive) {
    subtitle = `预计 ${formatCountdown(sub.next_expected_import_at)}`
  } else if (sub.upgrading_units) {
    subtitle = `洗版 ${sub.upgrading_units} 集`
  } else if (sub.pending_hints && sub.pending_hints.length > 0) {
    subtitle = `站点已出 ${sub.pending_hints[0].suggested} 集`
  } else if (sub.next_episode) {
    const dateLabel = formatShortAirDate(sub.next_episode.air_date, todayStr)
    const epLabel = formatEpisodeLabel(sub.kind, sub.next_episode.season_number, sub.next_episode.episode_number)
    subtitle = isTodayAir ? `今日 ${epLabel}` : `${dateLabel} ${epLabel}`
  } else if (sub.missing_units > 0) {
    subtitle = `缺 ${sub.missing_units} 集`
  } else if (sub.status === "paused") {
    subtitle = sub.year > 0 ? `${sub.year} · 已暂停` : "已暂停"
  } else if (isFulfilled) {
    subtitle = sub.year > 0 ? `${sub.year} · 已收齐` : "已收齐"
  } else {
    subtitle = sub.year > 0
      ? `${sub.year} · ${sub.kind === "movie" ? "电影" : "剧集"}`
      : sub.kind === "movie"
        ? "电影"
        : "剧集"
  }

  let liveBadge: { text: string; tone: "primary" | "emerald" | "amber" | "violet" } | null = null
  if (isSearching) {
    liveBadge = { text: "搜源中", tone: "primary" }
  } else if (isTodayAir) {
    liveBadge = { text: "今日", tone: "emerald" }
  } else if (sub.upgrading_units) {
    liveBadge = { text: "洗版", tone: "violet" }
  } else if (sub.missing_units > 0) {
    liveBadge = { text: `缺 ${sub.missing_units}`, tone: "amber" }
  }

  return (
    <article
      onClick={() => {
        if (batchMode) {
          onToggleSelect(sub.id)
          return
        }
        onOpenDetail(sub.id)
      }}
      className={cn("group flex min-w-0 flex-col cursor-pointer", deferred && "hg-cv-card")}
    >
      {/* Lux Cinema 2:3 Poster Artwork with Integrated Progress & Minimal Glass Pills */}
      <div
        className={cn(
          "hg-poster-frame relative aspect-[2/3] w-full overflow-hidden !rounded-[12px] sm:!rounded-[14px] bg-secondary transition-transform duration-200 group-hover:-translate-y-0.5",
          isSelected && "ring-2 ring-primary ring-offset-2 ring-offset-background",
        )}
      >
        {sub.poster_path ? (
          <img
            src={`${TMDB_IMAGE_BASE}${sub.poster_path}`}
            alt={sub.title}
            loading="lazy"
            decoding="async"
            className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
          />
        ) : (
          <div className="flex h-full w-full flex-col items-center justify-center gap-1.5 sm:gap-2 bg-secondary p-2.5 sm:p-4 text-center text-muted-foreground">
            {sub.kind === "movie" ? <Film className="h-6 w-6 sm:h-7 sm:w-7 opacity-60" /> : <Tv className="h-6 w-6 sm:h-7 sm:w-7 opacity-60" />}
            <span className="line-clamp-3 break-words text-[11px] sm:text-xs font-semibold text-foreground/80">{sub.title}</span>
          </div>
        )}

        {/* Top-Left Live Status Pill (Shown Only When Urgent / Updating) */}
        {!batchMode && liveBadge && (
          <span
            className={cn(
              "pointer-events-none absolute left-1.5 top-1.5 sm:left-2 sm:top-2 inline-flex items-center rounded-full px-1.5 py-[2px] text-[10px] font-semibold leading-tight shadow-sm",
              liveBadge.tone === "emerald" && "bg-emerald-600/92 text-white",
              liveBadge.tone === "amber" && "bg-amber-500/95 text-black",
              liveBadge.tone === "violet" && "bg-violet-600/92 text-white",
              liveBadge.tone === "primary" && "bg-black/80 text-white",
            )}
          >
            {liveBadge.text}
          </span>
        )}

        {/* Top-Right Compact Progress / State Pill */}
        {batchMode ? (
          <input
            type="checkbox"
            checked={isSelected}
            readOnly
            className="pointer-events-none absolute right-2 top-2 h-4.5 w-4.5 accent-primary"
          />
        ) : sub.status === "paused" ? (
          <span className="pointer-events-none absolute right-1.5 top-1.5 sm:right-2 sm:top-2 rounded-full bg-black/78 px-1.5 py-[2px] text-[10px] font-semibold leading-tight text-white/90">
            暂停
          </span>
        ) : isFulfilled ? (
          <span className="pointer-events-none absolute right-1.5 top-1.5 sm:right-2 sm:top-2 rounded-full bg-emerald-600/92 px-1.5 py-[2px] text-[10px] font-semibold leading-tight text-white">
            已收齐
          </span>
        ) : total > 0 ? (
          <span className="pointer-events-none absolute right-1.5 top-1.5 sm:right-2 sm:top-2 rounded-full bg-black/76 px-1.5 py-[2px] text-[10px] font-semibold leading-tight text-white/95 tabular-nums">
            {sub.fulfilled_units}/{sub.total_units}
          </span>
        ) : null}

        {/* Integrated Sleek Bottom-Edge Progress Bar */}
        {total > 0 && !isFulfilled && (
          <div className="pointer-events-none absolute inset-x-0 bottom-0 h-[3px] bg-black/45">
            <div className="flex h-full w-full">
              {donePct > 0 && (
                <div
                  className="h-full bg-white/90 transition-all duration-300"
                  style={{ width: `${donePct}%` }}
                />
              )}
              {waitPct > 0 && (
                <div
                  className="hg-stripe-waiting h-full transition-all duration-300"
                  style={{ width: `${waitPct}%` }}
                />
              )}
            </div>
          </div>
        )}

        {/* Hover Quick Actions Pill (Desktop Only — Zero Resting Clutter) */}
        {!batchMode && (
          <div
            className="absolute inset-0 hidden sm:flex items-center justify-center bg-black/26 opacity-0 transition-opacity duration-150 group-hover:opacity-100"
            onClick={e => e.stopPropagation()}
          >
            <div className="flex items-center gap-1 rounded-full border border-white/18 bg-black/82 p-1 shadow-lg">
              <button
                type="button"
                title={isSearching ? "后台搜源中..." : "立即搜源"}
                disabled={isSearching}
                onClick={() => onSearchNow(sub)}
                className="flex h-7 w-7 items-center justify-center rounded-full text-white transition-colors hover:bg-white/20 cursor-pointer"
              >
                <Zap className={cn("h-3.5 w-3.5", isSearching && "animate-pulse")} />
              </button>
              <button
                type="button"
                title={sub.status === "paused" ? "恢复订阅" : "暂停订阅"}
                onClick={() => onTogglePause(sub)}
                className="flex h-7 w-7 items-center justify-center rounded-full text-white transition-colors hover:bg-white/20 cursor-pointer"
              >
                {sub.status === "paused" ? <Play className="h-3.5 w-3.5" /> : <Pause className="h-3.5 w-3.5" />}
              </button>
              <button
                type="button"
                title="删除订阅"
                onClick={() => onRequestDelete({ id: sub.id, title: sub.title })}
                className="flex h-7 w-7 items-center justify-center rounded-full text-white transition-colors hover:bg-destructive cursor-pointer"
              >
                <Trash2 className="h-3.5 w-3.5" />
              </button>
            </div>
          </div>
        )}
      </div>

      {/* Clean 2-Line Caption Underneath Poster */}
      <div className="mt-2 min-w-0 space-y-0.5 px-0.5">
        <h3
          className="line-clamp-1 break-words text-[12.5px] sm:text-[13.5px] font-semibold leading-snug tracking-[-0.012em] text-foreground"
          title={sub.title}
        >
          {sub.title}
        </h3>
        <p className="truncate text-[11px] sm:text-[11.5px] leading-tight text-muted-foreground tabular-nums">
          {subtitle}
        </p>
      </div>
    </article>
  )
})

const SubscriptionCardItem = memo(function SubscriptionCardItem({
  sub,
  todayStr,
  batchMode,
  isSelected,
  isSearching,
  deferred,
  storages,
  defaultStorageId,
  onOpenDetail,
  onToggleSelect,
  onSearchNow,
  onTogglePause,
  onRequestDelete,
}: CardItemProps) {
  const total = sub.total_units || 0
  const donePct = total > 0 ? Math.min(100, Math.round((sub.fulfilled_units / total) * 100)) : 0
  const waitPct = total > 0 ? Math.min(100 - donePct, Math.round((sub.waiting_units / total) * 100)) : 0
  const stMeta = subscriptionStatusMeta(sub.status)
  const isWaitingLive = sub.waiting_units > 0 && Boolean(sub.next_expected_import_at)

  return (
    <article
      onClick={() => {
        if (batchMode) {
          onToggleSelect(sub.id)
          return
        }
        onOpenDetail(sub.id)
      }}
      className={cn(
        "group relative flex gap-3.5 py-3.5 md:border-b md:border-border transition-colors duration-150 cursor-pointer hover:bg-[var(--color-surface-hover)] md:px-2 md:rounded-[10px]",
        deferred && "hg-cv-card",
        isSelected && "ring-2 ring-primary/40 bg-primary/5 rounded-[10px] px-2",
      )}
    >
      {/* Pure 2:3 Poster Thumbnail — Zero Overlay Stickers */}
      <div className="hg-poster-frame relative aspect-[2/3] w-[62px] sm:w-[70px] shrink-0 self-start overflow-hidden rounded-[8px] bg-secondary">
        {sub.poster_path ? (
          <img
            src={`${TMDB_THUMB_BASE}${sub.poster_path}`}
            alt={sub.title}
            loading="lazy"
            decoding="async"
            className="h-full w-full object-cover transition-transform duration-300 group-hover:scale-[1.03]"
          />
        ) : (
          <div className="flex h-full w-full items-center justify-center text-muted-foreground">
            {sub.kind === "movie" ? <Film className="h-5 w-5 opacity-60" /> : <Tv className="h-5 w-5 opacity-60" />}
          </div>
        )}
        {batchMode && (
          <input
            type="checkbox"
            checked={isSelected}
            readOnly
            className="pointer-events-none absolute right-1.5 top-1.5 h-4 w-4 accent-primary"
          />
        )}
      </div>

      {/* Right Metadata + Progress Column */}
      <div className="relative z-10 flex min-w-0 flex-1 flex-col justify-between">
        <div className="min-w-0">
          <div className="flex items-center justify-between gap-2 text-[11px] text-muted-foreground">
            <div className="flex min-w-0 items-center gap-1.5 overflow-hidden">
              <span className={cn("h-1.5 w-1.5 shrink-0 rounded-full", stMeta.dotClass)} />
              <span className="shrink-0 font-medium text-foreground/85">{stMeta.label}</span>
              <span className="text-muted-foreground/40">·</span>
              <span className="truncate">
                {sub.selection_mode === "smart" ? "智能模式" : sub.rule_set_name || "规则组"}
              </span>
              <span className="text-muted-foreground/40">·</span>
              <span
                className="truncate"
                title={`目标云盘：${formatStorageCompactLabel(storages, sub.target_storage_id, defaultStorageId)}`}
              >
                {formatStorageCompactLabel(storages, sub.target_storage_id, defaultStorageId)}
              </span>
            </div>
            {sub.year > 0 && (
              <span className="shrink-0 font-medium tabular-nums">
                {sub.year}
              </span>
            )}
          </div>

          <h3
            className="mt-1.5 line-clamp-2 break-words text-[14px] sm:text-[14.5px] font-semibold leading-[1.35] tracking-[-0.015em] text-foreground"
            title={sub.title}
          >
            {sub.title}
          </h3>

          {/* Actionable live hint */}
          <div className="mt-1.5 min-h-[22px] flex items-center">
            {isSearching ? (
              <span className="inline-flex max-w-full items-center gap-1 rounded-lg bg-primary/12 px-2 py-0.5 text-[11px] font-semibold text-primary">
                <Zap className="h-3 w-3 shrink-0 animate-pulse" />
                <span className="truncate">后台搜源中...</span>
              </span>
            ) : isWaitingLive ? (
              <span className="inline-flex max-w-full items-center gap-1 rounded-lg bg-sky-500/12 px-2 py-0.5 text-[11px] font-semibold text-sky-600 dark:text-sky-400">
                <Clock className="h-3 w-3 shrink-0" />
                <span className="truncate">预计入库：{formatCountdown(sub.next_expected_import_at)}</span>
              </span>
            ) : sub.upgrading_units ? (
              <span className="inline-flex max-w-full items-center gap-1 rounded-lg bg-violet-500/12 px-2 py-0.5 text-[11px] font-semibold text-violet-600 dark:text-violet-400">
                <ArrowUpCircle className="h-3 w-3 shrink-0" />
                <span className="truncate">正在无痛洗版 {sub.upgrading_units} 单元</span>
              </span>
            ) : sub.pending_hints && sub.pending_hints.length > 0 ? (
              <span className="inline-flex max-w-full items-center gap-1 rounded-lg bg-amber-500/12 px-2 py-0.5 text-[11px] font-semibold text-amber-600 dark:text-amber-400">
                <span className="truncate">站点已出 {sub.pending_hints[0].suggested} 集 · 点此扩展</span>
              </span>
            ) : sub.next_episode ? (
              (() => {
                const isTodayAir = sub.next_episode.air_date === todayStr
                const dateLabel = formatShortAirDate(sub.next_episode.air_date, todayStr)
                const epLabel = formatEpisodeLabel(sub.kind, sub.next_episode.season_number, sub.next_episode.episode_number)
                return (
                  <span
                    className={cn(
                      "inline-flex max-w-full items-center gap-1 rounded-lg px-2 py-0.5 text-[11px] font-semibold",
                      isTodayAir
                        ? "bg-emerald-500/14 text-emerald-700 dark:text-emerald-300"
                        : "bg-secondary text-foreground",
                    )}
                    title={
                      sub.next_episode.name
                        ? `${sub.next_episode.air_date} ${epLabel} · ${sub.next_episode.name}`
                        : `${sub.next_episode.air_date} ${epLabel}`
                    }
                  >
                    <Calendar className="h-3 w-3 shrink-0" />
                    <span className="truncate tabular-nums">
                      {isTodayAir ? `今日更新 ${epLabel}` : `${dateLabel} 更新 ${epLabel}`}
                    </span>
                  </span>
                )
              })()
            ) : sub.missing_units > 0 ? (
              <span className="truncate text-[11.5px] text-muted-foreground">
                自动补搜中 · 缺 {sub.missing_units} 单元
              </span>
            ) : (
              <span className="truncate text-[11.5px] text-muted-foreground">
                {isEmbeddedInLux() ? "云端 STRM 与媒体库已就绪" : "Cloud STRM 与 Emby 影子库就绪"}
              </span>
            )}
          </div>
        </div>

        <div className="mt-2 space-y-1.5">
          <div className="flex items-baseline justify-between text-[11.5px] tabular-nums">
            <span className="font-semibold text-foreground">
              {sub.fulfilled_units}/{sub.total_units}
              <span className="ml-1 font-normal text-muted-foreground">已入库</span>
            </span>
            <span className="text-[11px] font-medium text-muted-foreground">{donePct}%</span>
          </div>

          <div
            className="flex h-1.5 w-full gap-[1.5px] overflow-hidden rounded-full bg-muted"
            title={`已入库 ${sub.fulfilled_units} · 等待 ${sub.waiting_units} · 缺口 ${sub.missing_units}`}
          >
            {donePct > 0 && (
              <div
                className="h-full rounded-full bg-primary transition-all duration-300"
                style={{ width: `${donePct}%` }}
              />
            )}
            {waitPct > 0 && (
              <div
                className="hg-stripe-waiting h-full rounded-full transition-all duration-300"
                style={{ width: `${waitPct}%` }}
              />
            )}
          </div>

          <div className="flex flex-wrap items-center justify-between gap-x-2 gap-y-1 pt-0.5 text-[11px] text-muted-foreground">
            <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5 tabular-nums">
              {sub.missing_units > 0 && (
                <span className="inline-flex shrink-0 items-center gap-1 whitespace-nowrap">
                  <span className="h-1.5 w-1.5 rounded-full bg-amber-500" />
                  缺口 {sub.missing_units}
                </span>
              )}
              {sub.waiting_units > 0 && (
                <span className="inline-flex shrink-0 items-center gap-1 whitespace-nowrap">
                  <span className="h-1.5 w-1.5 rounded-full bg-sky-500" />
                  等待 {sub.waiting_units}
                </span>
              )}
              {sub.missing_units === 0 && sub.waiting_units === 0 && (
                <span className="whitespace-nowrap">目标已达标</span>
              )}
            </div>

            <div
              className="ml-auto flex shrink-0 items-center gap-0.5 opacity-85 transition-opacity sm:opacity-50 sm:group-hover:opacity-100"
              onClick={e => e.stopPropagation()}
            >
              <Button
                variant="ghost"
                size="icon-sm"
                className="h-7 w-7 sm:h-6.5 sm:w-6.5"
                title={isSearching ? "后台搜源中..." : "立即搜源"}
                disabled={isSearching}
                onClick={() => onSearchNow(sub)}
              >
                <Zap className={cn("h-3.5 w-3.5 sm:h-3 sm:w-3", isSearching && "animate-pulse text-primary")} />
              </Button>
              <Button
                variant="ghost"
                size="icon-sm"
                className="h-7 w-7 sm:h-6.5 sm:w-6.5"
                title={sub.status === "paused" ? "恢复订阅" : "暂停订阅"}
                onClick={() => onTogglePause(sub)}
              >
                {sub.status === "paused" ? (
                  <Play className="h-3.5 w-3.5 sm:h-3 sm:w-3" />
                ) : (
                  <Pause className="h-3.5 w-3.5 sm:h-3 sm:w-3" />
                )}
              </Button>
              <Button
                variant="ghost"
                size="icon-sm"
                className="h-7 w-7 sm:h-6.5 sm:w-6.5 text-muted-foreground hover:bg-destructive/12 hover:text-destructive"
                title="删除订阅"
                onClick={() => onRequestDelete({ id: sub.id, title: sub.title })}
              >
                <Trash2 className="h-3.5 w-3.5 sm:h-3 sm:w-3" />
              </Button>
            </div>
          </div>
        </div>
      </div>
    </article>
  )
})

const SubscriptionCardsGrid = memo(function SubscriptionCardsGrid({
  subscriptions,
  totalCount,
  loading,
  viewMode,
  batchMode,
  selectedIds,
  searchingIds,
  storages,
  defaultStorageId,
  onOpenDiscover,
  onOpenDetail,
  onToggleSelect,
  onSearchNow,
  onTogglePause,
  onRequestDelete,
}: Props) {
  const [page, setPage] = useState(1)
  const [pageSize, setPageSize] = useState(DEFAULT_PAGE_SIZE)
  const totalPages = Math.max(1, Math.ceil(subscriptions.length / pageSize))
  const safePage = Math.min(page, totalPages)

  useEffect(() => {
    if (page > totalPages) {
      setPage(totalPages)
    }
  }, [page, totalPages])

  const visibleSubscriptions = useMemo(() => {
    if (subscriptions.length <= pageSize) return subscriptions
    const start = (safePage - 1) * pageSize
    return subscriptions.slice(start, start + pageSize)
  }, [pageSize, safePage, subscriptions])

  if (subscriptions.length === 0 && !loading) {
    return (
      <EmptyState
        icon={<Sparkles className="h-6 w-6" />}
        title={totalCount === 0 ? "暂无资源订阅" : "当前筛选下暂无订阅"}
        description={
          totalCount === 0
            ? "点击「+ 订阅」搜索任意电影或剧集（支持片名 / TMDB ID / 豆瓣链接），即可创建 Cloud-First 自动追更订阅。"
            : "尝试切换到「全部」或清空片名筛选词查看完整列表。"
        }
      >
        {totalCount === 0 && (
          <Button size="sm" className="rounded-full" onClick={onOpenDiscover}>
            <Plus className="h-3.5 w-3.5" />
            搜索并订阅影视
          </Button>
        )}
      </EmptyState>
    )
  }

  const todayStr = getLocalTodayString()
  const showPagination = subscriptions.length > PAGE_SIZE_OPTIONS[0] && (subscriptions.length > pageSize || pageSize !== DEFAULT_PAGE_SIZE)

  if (viewMode === "poster") {
    return (
      <div>
        <div className="grid grid-cols-3 gap-x-3 gap-y-4 sm:grid-cols-4 sm:gap-x-4 sm:gap-y-6 md:grid-cols-5 lg:grid-cols-6 xl:grid-cols-7 2xl:grid-cols-8">
          {visibleSubscriptions.map((sub, index) => (
            <SubscriptionPosterItem
              key={sub.id}
              sub={sub}
              todayStr={todayStr}
              batchMode={batchMode}
              isSelected={selectedIds.has(sub.id)}
              isSearching={searchingIds.has(sub.id)}
              deferred={index >= 16}
              storages={storages}
              defaultStorageId={defaultStorageId}
              onOpenDetail={onOpenDetail}
              onToggleSelect={onToggleSelect}
              onSearchNow={onSearchNow}
              onTogglePause={onTogglePause}
              onRequestDelete={onRequestDelete}
            />
          ))}
        </div>
        {showPagination && (
          <Pagination
            page={safePage}
            totalPages={totalPages}
            totalItems={subscriptions.length}
            pageSize={pageSize}
            pageSizeOptions={PAGE_SIZE_OPTIONS}
            onPageChange={setPage}
            onPageSizeChange={nextSize => {
              setPageSize(nextSize)
              setPage(1)
            }}
          />
        )}
      </div>
    )
  }

  return (
    <div>
      <div className="grid gap-x-6 divide-y divide-border md:grid-cols-2 md:divide-y-0 md:gap-y-4">
        {visibleSubscriptions.map((sub, index) => (
          <SubscriptionCardItem
            key={sub.id}
            sub={sub}
            todayStr={todayStr}
            batchMode={batchMode}
            isSelected={selectedIds.has(sub.id)}
            isSearching={searchingIds.has(sub.id)}
            deferred={index >= 16}
            storages={storages}
            defaultStorageId={defaultStorageId}
            onOpenDetail={onOpenDetail}
            onToggleSelect={onToggleSelect}
            onSearchNow={onSearchNow}
            onTogglePause={onTogglePause}
            onRequestDelete={onRequestDelete}
          />
        ))}
      </div>
      {showPagination && (
        <Pagination
          page={safePage}
          totalPages={totalPages}
          totalItems={subscriptions.length}
          pageSize={pageSize}
          pageSizeOptions={PAGE_SIZE_OPTIONS}
          onPageChange={setPage}
          onPageSizeChange={nextSize => {
            setPageSize(nextSize)
            setPage(1)
          }}
        />
      )}
    </div>
  )
})

export default SubscriptionCardsGrid
