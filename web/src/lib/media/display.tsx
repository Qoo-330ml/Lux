import { Folder, LoaderCircle } from "lucide-react";
import type { MediaItem } from "../api/types";
import { withImageWidth } from "./image-variants";

export function mediaTitle(item: MediaItem) {
  return item.title || item.name || "未命名媒体";
}

export function episodeTitle(
  item: MediaItem,
  seasonNumber?: number | null,
  fallbackEpisodeNumber?: number,
) {
  const season = paddedEpisodeNumber(seasonNumber ?? item.parentIndexNumber);
  const episode = paddedEpisodeNumber(item.indexNumber ?? fallbackEpisodeNumber);
  if (item.itemType !== "EPISODE" || season == null || episode == null) {
    return mediaTitle(item);
  }
  return `S${season}E${episode} · ${mediaTitle(item)}`;
}

function paddedEpisodeNumber(value?: number | null) {
  return value != null && Number.isInteger(value) && value >= 0
    ? String(value).padStart(2, "0")
    : undefined;
}

export function mediaTypeLabel(itemType?: string | null) {
  switch (itemType) {
    case "MOVIE": return "电影";
    case "SERIES": return "剧集";
    case "SEASON": return "季度";
    case "EPISODE": return "单集";
    case "BOX_SET": return "合集";
    case "VIDEO": return "其他视频";
    case "FOLDER": return "文件夹";
    default: return "媒体";
  }
}

export function imageUrl(
  item: MediaItem,
  type: "poster" | "fanart" | "thumb" | "logo" = "poster",
  width?: number,
) {
  const resolvedType = item.imageTags?.[type]
    ? type
    : type === "fanart" && item.imageTags?.thumb
      ? "thumb"
      : undefined;
  if (!resolvedType) return undefined;
  const tag = item.imageTags?.[resolvedType];
  const imageItemId = resolvedType === "poster" ? item.posterItemId ?? item.id : item.id;
  const path = `/api/v1/items/${encodeURIComponent(imageItemId)}/images/${resolvedType}`;
  return withImageWidth(tag ? `${path}?tag=${encodeURIComponent(tag)}` : path, width);
}

export function posterUrlWithFallback(item: MediaItem, series?: MediaItem, width?: number) {
  return imageUrl(item, "poster", width)
    ?? (item.itemType === "SEASON" && series?.itemType === "SERIES" ? imageUrl(series, "poster", width) : undefined);
}

/**
 * The image of one episode card in a season's list: a small landscape box, so it asks for the 360
 * variant (the season poster keeps 720). Falls back to the poster when the episode has no fanart.
 */
export function episodeCardImageUrl(episode: MediaItem, enabled: boolean) {
  return imageUrl(episode, "fanart", enabled ? 360 : undefined)
    ?? imageUrl(episode, "poster", enabled ? 360 : undefined);
}

/**
 * Detail-page backdrop: series, seasons and episodes share the series artwork, and any landscape
 * image (fanart, then thumb) wins over a poster. Seasons and episodes wait for the series to load
 * rather than flashing their own still first.
 */
export function detailBackdropUrl(item: MediaItem, series?: MediaItem, width?: number) {
  const inheritsSeries = item.itemType === "SEASON" || item.itemType === "EPISODE";
  if (inheritsSeries && !series && (item.seriesId ?? item.parentId)) return undefined;
  const sources = inheritsSeries && series ? [series, item] : [item];
  for (const source of sources) {
    const landscape = imageUrl(source, "fanart", width);
    if (landscape) return landscape;
  }
  for (const source of sources) {
    const poster = imageUrl(source, "poster", width);
    if (poster) return poster;
  }
  return undefined;
}

export function stillImageUrl(url: string, width?: number) {
  return withImageWidth(url, width);
}

export function runtimeLabel(ticks?: number | null) {
  if (ticks == null || !Number.isFinite(ticks) || ticks <= 0) return undefined;
  const minutes = Math.round(ticks / 10_000_000 / 60);
  if (!Number.isFinite(minutes) || minutes <= 0) return undefined;
  const hours = Math.floor(minutes / 60);
  return hours ? `${hours}h ${minutes % 60}m` : `${minutes}m`;
}

export function playbackPositionTicks(item: MediaItem) {
  const raw = item.userData?.positionTicks ?? item.userData?.playbackPositionTicks ?? 0;
  return Number.isFinite(raw) && raw > 0 ? raw : 0;
}

function runtimeTicks(item: MediaItem) {
  const raw = item.runtimeTicks
    ?? item.defaultDurationTicks
    ?? item.mediaSources?.find((source) => source.isDefault)?.durationTicks
    ?? item.mediaSources?.[0]?.durationTicks
    ?? 0;
  return Number.isFinite(raw) && raw > 0 ? raw : 0;
}

export function playbackProgress(item: MediaItem) {
  const duration = runtimeTicks(item);
  const position = playbackPositionTicks(item);
  if (duration <= 0 || position <= 0) return 0;
  const percent = Math.round((position / duration) * 100);
  return Number.isFinite(percent) ? Math.min(100, Math.max(0, percent)) : 0;
}

export function remainingRuntimeLabel(item: MediaItem) {
  const duration = runtimeTicks(item);
  const remaining = duration - playbackPositionTicks(item);
  return Number.isFinite(remaining) && remaining > 0 ? runtimeLabel(remaining) : undefined;
}

export function EpisodeCount({ item }: { item: MediaItem }) {
  if (item.itemType === "BOX_SET" && item.memberCount != null && Number.isFinite(item.memberCount) && item.memberCount >= 0) {
    const label = `${item.memberCount} 部`;
    return <span className="lux-media-episode-count" aria-label={label} title={label}>{label}</span>;
  }
  if (item.itemType !== "SERIES" && item.itemType !== "SEASON") return null;
  if (item.episodeCount == null || !Number.isFinite(item.episodeCount) || item.episodeCount < 0) return null;
  const label = `${item.episodeCount} 集`;
  return <span className="lux-media-episode-count" aria-label={label} title={label}>{label}</span>;
}

export function MediaPlaceholder({ item }: { item: MediaItem }) {
  const pending = item.localMetadataPending === true;
  return (
    <div className="lux-media-placeholder">
      {item.itemType === "FOLDER" ? <Folder size={30} aria-hidden="true" /> : pending ? (
        <span className="lux-media-placeholder-status" role="status" aria-label="正在读取本地海报和元数据">
          <LoaderCircle className="lux-media-placeholder-spinner" size={24} aria-hidden="true" />
        </span>
      ) : null}
      <span>{mediaTitle(item)}</span>
    </div>
  );
}

export function Rating({ value, placement = "default" }: { value?: number | null; placement?: "default" | "card" }) {
  if (value == null || !Number.isFinite(value) || value < 0 || value > 10) return null;
  const score = value.toFixed(1);
  return (
    <span className={["lux-rating", placement === "card" ? "lux-card-rating" : ""].filter(Boolean).join(" ")} aria-label={`评分 ${score}`} title={`评分 ${score}`}>
      <strong>{score}</strong>
    </span>
  );
}
