import { Clock, Film, Tv } from "lucide-react"
import { cn, isEmbeddedInLux } from "@/lib/utils"
import { TMDB_THUMB_BASE } from "@/lib/tmdbImage"
import { wantedStatusMeta } from "./constants"
import {
  formatEpisodeLabel,
  formatEpisodeRangeLabel,
  formatScheduleDayParts,
  groupDayEntriesByShow,
  pad2,
} from "./scheduleUtils"
import { entryTone, summarizeGroupStatus, toneDotClass, toneTextClass } from "./scheduleViewUtils"
import type { ScheduleEntry } from "./types"

type ScheduleShowCardProps = {
  entries: ScheduleEntry[]
  highlightToday?: boolean
  onOpenSubscription: (subscriptionId: number) => void
}

export function ScheduleShowCard({
  entries,
  highlightToday = false,
  onOpenSubscription,
}: ScheduleShowCardProps) {
  const head = entries[0]
  const multi = entries.length > 1
  const rangeCode = formatEpisodeRangeLabel(entries)
  const statusSummary = summarizeGroupStatus(entries)
  const allEmby = entries.every(e => e.emby_synced)
  const hasQualityWait = entries.some(
    e => e.selection_state?.expected_import_at && e.status !== "fulfilled",
  )

  return (
    <button
      type="button"
      onClick={() => onOpenSubscription(head.subscription_id)}
      className={cn(
        "group flex w-full items-center gap-2.5 rounded-[13px] border p-2.5 pr-3 text-left transition-all duration-150 cursor-pointer",
        highlightToday
          ? "border-primary/30 bg-gradient-to-br from-primary/[0.07] via-card to-card shadow-[var(--hg-shadow-card)] hover:border-primary/55 hover:-translate-y-[1px]"
          : "border-border/85 bg-card/90 shadow-[var(--hg-shadow-card)] hover:border-primary/35 hover:bg-card hover:-translate-y-[1px]",
      )}
    >
      {/* Compact Poster */}
      <div className="h-[58px] w-[40px] shrink-0 overflow-hidden rounded-[7px] bg-muted shadow-xs">
        {head.poster_path ? (
          <img
            src={`${TMDB_THUMB_BASE}${head.poster_path}`}
            alt={head.title}
            loading="lazy"
            decoding="async"
            className="h-full w-full object-cover"
          />
        ) : (
          <div className="flex h-full w-full items-center justify-center text-muted-foreground">
            {head.kind === "movie" ? <Film className="h-4 w-4" /> : <Tv className="h-4 w-4" />}
          </div>
        )}
      </div>

      {/* Title + Episode(s) */}
      <div className="min-w-0 flex-1 space-y-1">
        <div className="flex items-center gap-1.5 min-w-0">
          <span className="truncate text-[13.5px] font-semibold text-foreground group-hover:text-primary transition-colors">
            {head.title}
          </span>
          <span className="shrink-0 rounded-[5px] bg-primary/10 px-1.5 py-0.5 font-mono text-[10.5px] font-semibold text-primary tabular-nums">
            {rangeCode}
          </span>
          {head.subscription_status === "paused" && (
            <span className="shrink-0 rounded border border-border px-1 text-[10px] text-muted-foreground">
              暂停
            </span>
          )}
        </div>

        {multi ? (
          <div className="flex flex-wrap items-center gap-1">
            {entries.map(ep => {
              const t = entryTone(ep.status)
              const epMeta = wantedStatusMeta(ep.status, ep.in_scope)
              const label =
                ep.kind === "movie"
                  ? "正片"
                  : ep.episode_number > 0
                    ? `E${pad2(ep.episode_number)}`
                    : formatEpisodeLabel(ep.kind, ep.season_number, ep.episode_number)
              return (
                <span
                  key={ep.wanted_id}
                  title={`${formatEpisodeLabel(ep.kind, ep.season_number, ep.episode_number)}${ep.episode_name ? ` · ${ep.episode_name}` : ""} · ${epMeta.label}`}
                  className="inline-flex h-5 items-center gap-1 rounded-[5px] bg-secondary/85 px-1.5 font-mono text-[10.5px] font-medium text-muted-foreground tabular-nums group-hover:bg-secondary"
                >
                  <span className={cn("h-1.5 w-1.5 rounded-full", toneDotClass(t))} />
                  {label}
                </span>
              )
            })}
          </div>
        ) : (
          <div className="flex items-center gap-1.5 text-[11.5px] text-muted-foreground min-w-0">
            <span className="truncate" title={head.episode_name || undefined}>
              {head.episode_name
                ? head.episode_name
                : head.kind === "movie"
                  ? "电影上映 / 发行日"
                  : `第 ${head.season_number} 季 · 第 ${head.episode_number} 集`}
            </span>
            {hasQualityWait && (
              <span className="inline-flex shrink-0 items-center gap-0.5 text-[10.5px] text-sky-600 dark:text-sky-400">
                <Clock className="h-3 w-3" />
                等画质
              </span>
            )}
          </div>
        )}
      </div>

      {/* Restrained Status Column */}
      <div className="flex shrink-0 flex-col items-end gap-0.5">
        <span
          className={cn(
            "inline-flex items-center gap-1.5 text-[11px] font-medium whitespace-nowrap tabular-nums",
            toneTextClass(statusSummary.tone),
          )}
        >
          <span className={cn("h-1.5 w-1.5 rounded-full", toneDotClass(statusSummary.tone))} />
          {statusSummary.label}
        </span>
        {allEmby && (
          <span className="text-[10px] font-medium text-emerald-600/85 dark:text-emerald-400/85">
            {isEmbeddedInLux() ? "库内" : "Emby"}
          </span>
        )}
      </div>
    </button>
  )
}

type ScheduleDaySectionProps = {
  dateStr: string
  dayItems: ScheduleEntry[]
  todayStr: string
  isToday?: boolean
  muted?: boolean
  onOpenSubscription: (subscriptionId: number) => void
}

export function ScheduleDaySection({
  dateStr,
  dayItems,
  todayStr,
  isToday = false,
  muted = false,
  onOpenSubscription,
}: ScheduleDaySectionProps) {
  const heading = formatScheduleDayParts(dateStr, todayStr)
  const showGroups = groupDayEntriesByShow(dayItems)

  return (
    <section className="space-y-2">
      <div className="flex items-center gap-2.5 px-0.5">
        <div className="flex items-baseline gap-1.5 shrink-0">
          <span
            className={cn(
              "text-[13.5px] font-bold tracking-tight",
              isToday
                ? "text-primary"
                : muted
                  ? "text-muted-foreground"
                  : "text-foreground",
            )}
          >
            {heading.title}
          </span>
          {heading.subtitle && (
            <span className="text-[11.5px] text-muted-foreground">{heading.subtitle}</span>
          )}
        </div>
        <div className="h-px flex-1 bg-border/80" />
        <span className="shrink-0 text-[11px] text-muted-foreground tabular-nums">
          {dayItems.length} 集{isToday ? "更新" : ""}
        </span>
      </div>

      <div className="grid grid-cols-1 md:grid-cols-2 gap-2.5">
        {showGroups.map(g => (
          <ScheduleShowCard
            key={`${g.subscriptionId}-${dateStr}`}
            entries={g.items}
            highlightToday={isToday}
            onOpenSubscription={onOpenSubscription}
          />
        ))}
      </div>
    </section>
  )
}
