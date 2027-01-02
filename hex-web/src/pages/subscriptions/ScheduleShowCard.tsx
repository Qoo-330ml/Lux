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
  showDivider?: boolean
  onOpenSubscription: (subscriptionId: number) => void
}

export function ScheduleShowCard({
  entries,
  showDivider = false,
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
      className="group relative flex w-full items-center gap-3 px-3.5 py-3 text-left transition-colors duration-150 hover:bg-secondary/45 active:bg-secondary/65 cursor-pointer focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-foreground"
    >
      {showDivider && (
        <span
          aria-hidden="true"
          className="pointer-events-none absolute left-[68px] right-3.5 top-0 h-px bg-border/75"
        />
      )}

      {/* Borderless Poster */}
      <div className="h-[60px] w-[42px] shrink-0 overflow-hidden rounded-[8px] bg-secondary/70 shadow-[0_3px_10px_rgba(0,0,0,0.14)]">
        {head.poster_path ? (
          <img
            src={`${TMDB_THUMB_BASE}${head.poster_path}`}
            alt={head.title}
            width={42}
            height={60}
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
      <div className="min-w-0 flex-1 space-y-0.5">
        <div className="flex items-baseline gap-1.5 min-w-0">
          <span className="truncate text-[14px] font-semibold tracking-[-0.015em] text-foreground transition-colors group-hover:text-foreground">
            {head.title}
          </span>
          <span className="shrink-0 font-mono text-[11.5px] font-semibold text-muted-foreground tabular-nums">
            {rangeCode}
          </span>
          {head.subscription_status === "paused" && (
            <span className="shrink-0 text-[10.5px] font-medium text-muted-foreground/80">
              · 已暂停
            </span>
          )}
        </div>

        {multi ? (
          <div className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5 font-mono text-[11.5px] text-muted-foreground tabular-nums">
            {entries.map((ep, idx) => {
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
                  className={cn(
                    "inline-flex items-center gap-1.5",
                    t === "fulfilled" || t === "active" || t === "failed"
                      ? toneTextClass(t)
                      : "text-muted-foreground",
                  )}
                >
                  {idx > 0 && (
                    <span aria-hidden="true" className="text-muted-foreground/40">
                      ·
                    </span>
                  )}
                  {label}
                </span>
              )
            })}
            {hasQualityWait && (
              <span className="inline-flex items-center gap-0.5 font-sans text-[11px] text-sky-600 dark:text-sky-400">
                <Clock className="h-3 w-3" />
                等画质
              </span>
            )}
          </div>
        ) : (
          <div className="flex items-center gap-1.5 text-[12px] text-muted-foreground min-w-0">
            <span className="truncate" title={head.episode_name || undefined}>
              {head.episode_name
                ? head.episode_name
                : head.kind === "movie"
                  ? "电影上映 / 发行日"
                  : `第 ${head.season_number} 季 · 第 ${head.episode_number} 集`}
            </span>
            {hasQualityWait && (
              <span className="inline-flex shrink-0 items-center gap-0.5 text-[11px] text-sky-600 dark:text-sky-400">
                <Clock className="h-3 w-3" />
                等画质
              </span>
            )}
          </div>
        )}
      </div>

      {/* Restrained Status Column */}
      <div className="flex shrink-0 flex-col items-end gap-0.5 pl-1">
        <span
          className={cn(
            "inline-flex items-center gap-1.5 text-[11.5px] font-medium whitespace-nowrap tabular-nums",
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
      <div className="flex items-baseline justify-between gap-2 px-1">
        <div className="flex items-center gap-2 min-w-0">
          {isToday && (
            <span aria-hidden="true" className="h-[7px] w-[7px] shrink-0 rounded-full bg-info" />
          )}
          <span
            className={cn(
              "text-[15px] font-bold tracking-[-0.02em]",
              muted ? "text-muted-foreground" : "text-foreground",
            )}
          >
            {heading.title}
          </span>
          {heading.subtitle && (
            <span className="truncate text-[12.5px] font-medium text-muted-foreground">
              {heading.subtitle}
            </span>
          )}
        </div>
        <span className="shrink-0 text-[12px] text-muted-foreground tabular-nums">
          {dayItems.length} 集{isToday ? "更新" : ""}
        </span>
      </div>

      <div className="overflow-hidden rounded-[18px] bg-card">
        {showGroups.map((g, idx) => (
          <ScheduleShowCard
            key={`${g.subscriptionId}-${dateStr}`}
            entries={g.items}
            highlightToday={isToday}
            showDivider={idx > 0}
            onOpenSubscription={onOpenSubscription}
          />
        ))}
      </div>
    </section>
  )
}
