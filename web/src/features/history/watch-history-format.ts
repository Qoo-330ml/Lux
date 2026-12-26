import { episodeTitle, mediaTitle, playbackProgress } from "../../lib/media/display";
import type { MediaItem } from "../../lib/api/types";

const dayMilliseconds = 86_400_000;
const weekdayLabels = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"] as const;

export type WatchHistoryDayDescriptor = {
  key: string;
  label: string;
};

export type WatchHistoryDayGroup = WatchHistoryDayDescriptor & {
  items: MediaItem[];
};

function pad(value: number) {
  return String(value).padStart(2, "0");
}

function startOfLocalDay(value: Date) {
  return Date.UTC(value.getFullYear(), value.getMonth(), value.getDate());
}

function parseWatchTimestamp(lastPlayedAt?: number | null): Date | undefined {
  if (lastPlayedAt == null || !Number.isSafeInteger(lastPlayedAt) || lastPlayedAt <= 0) return undefined;
  const playedAt = new Date(lastPlayedAt * 1000);
  if (!Number.isFinite(playedAt.getTime())) return undefined;
  return playedAt;
}

/**
 * When the user last watched an entry, in the words a history list reads best: the clock time for
 * today and yesterday, the day count inside the last week, and an explicit date afterwards.
 * Unknown or nonsensical timestamps render nothing rather than a fake date.
 */
export function watchHistoryTimeLabel(lastPlayedAt?: number | null, now = new Date()): string | undefined {
  const playedAt = parseWatchTimestamp(lastPlayedAt);
  if (!playedAt) return undefined;
  const clock = `${pad(playedAt.getHours())}:${pad(playedAt.getMinutes())}`;
  const elapsedDays = Math.round((startOfLocalDay(now) - startOfLocalDay(playedAt)) / dayMilliseconds);
  if (elapsedDays === 0) return `今天 ${clock}`;
  if (elapsedDays === 1) return `昨天 ${clock}`;
  if (elapsedDays > 1 && elapsedDays < 7) return `${elapsedDays} 天前`;
  const year = playedAt.getFullYear() === now.getFullYear() ? "" : `${playedAt.getFullYear()}-`;
  return `${year}${pad(playedAt.getMonth() + 1)}-${pad(playedAt.getDate())} ${clock}`;
}

/** Compact HH:MM clock label shown beside a card title inside a day-grouped poster wall. */
export function watchHistoryClockLabel(lastPlayedAt?: number | null): string | undefined {
  const playedAt = parseWatchTimestamp(lastPlayedAt);
  if (!playedAt) return undefined;
  return `${pad(playedAt.getHours())}:${pad(playedAt.getMinutes())}`;
}

/** Day section key and heading for one watch timestamp ("今天", "昨天", "2月20日 · 周五", etc.). */
export function watchHistoryDayGroup(lastPlayedAt?: number | null, now = new Date()): WatchHistoryDayDescriptor {
  const playedAt = parseWatchTimestamp(lastPlayedAt);
  if (!playedAt) return { key: "unknown", label: "更早" };
  const year = playedAt.getFullYear();
  const month = playedAt.getMonth() + 1;
  const day = playedAt.getDate();
  const key = `${year}-${pad(month)}-${pad(day)}`;
  const elapsedDays = Math.round((startOfLocalDay(now) - startOfLocalDay(playedAt)) / dayMilliseconds);
  if (elapsedDays === 0) return { key, label: "今天" };
  if (elapsedDays === 1) return { key, label: "昨天" };
  const weekday = weekdayLabels[playedAt.getDay()];
  const prefix = year === now.getFullYear() ? "" : `${year}年`;
  return { key, label: `${prefix}${month}月${day}日 · ${weekday}` };
}

/** Groups consecutive server-ordered watch history entries into day sections. */
export function groupWatchHistoryByDay(items: MediaItem[], now = new Date()): WatchHistoryDayGroup[] {
  const groups: WatchHistoryDayGroup[] = [];
  for (const item of items) {
    const descriptor = watchHistoryDayGroup(item.userData?.lastPlayedAt, now);
    const previous = groups[groups.length - 1];
    if (previous && previous.key === descriptor.key) {
      previous.items.push(item);
    } else {
      groups.push({ ...descriptor, items: [item] });
    }
  }
  return groups;
}

/**
 * Display progress percentage for a history item. Unplayed items are clamped to at most 99% so
 * rounding (e.g. 99.6% -> 100%) never misclassifies an unwatched entry as finished.
 */
export function watchHistoryProgressPercent(item: MediaItem): number {
  if (item.userData?.isPlayed) return 100;
  const progress = playbackProgress(item);
  if (progress <= 0) return 0;
  return Math.min(99, progress);
}

/** What a history row says about watching progress: finished, a percentage, or nothing yet. */
export function watchHistoryProgressLabel(item: MediaItem): string {
  if (item.userData?.isPlayed) return "已看完";
  const progress = watchHistoryProgressPercent(item);
  if (progress <= 0) return "";
  return `已看 ${progress}%`;
}

/** Row title: an episode stays grouped under its series, a movie uses its own title. */
export function watchHistoryTitle(item: MediaItem): string {
  if (item.itemType === "EPISODE" && item.seriesName) return item.seriesName;
  return mediaTitle(item);
}

/** Row subtitle: the season/episode line for episodes, the kind and year for everything else. */
export function watchHistorySubtitle(item: MediaItem): string {
  if (item.itemType === "EPISODE") return episodeTitle(item).replace(" · ", "·");
  return item.productionYear != null ? String(item.productionYear) : "";
}
