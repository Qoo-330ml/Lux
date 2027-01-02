import { createContext, memo, useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { ArrowLeft, Sparkles, Star, X } from "lucide-react";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import type { MediaItem } from "../../lib/api/types";
import { detailBackdropUrl, episodeTitle, imageUrl, mediaTitle, posterUrlWithFallback, runtimeLabel } from "../../lib/media/display";
import { useImageVariants } from "../../lib/media/image-variants";
import {
  cachedPosterTint,
  sampleImageElementTint,
  type LuxRgb,
} from "../../lib/media/poster-tint";
import { useMediaSource, useOptionalMediaSource } from "./MediaSourcePanel";
import { sourceBadges } from "./media-source";
import { useRealtimeConnectionState } from "../../lib/realtime/connection-context";

export function detailAddedAt(media: MediaItem) {
  const addedAtCandidate = typeof media.addedAt === "number" && Number.isFinite(media.addedAt)
    ? new Date(media.addedAt * 1000)
    : undefined;
  const addedAt = addedAtCandidate && Number.isFinite(addedAtCandidate.getTime())
    ? addedAtCandidate
    : undefined;
  const addedAtLabel = addedAt?.toLocaleString("zh-CN", {
    year: "numeric",
    month: "numeric",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });
  return { addedAt, addedAtLabel };
}
const SeriesContext = createContext<MediaItem | undefined>(undefined);

export function MediaSeriesProvider({ media, children }: { media: MediaItem; children: ReactNode }) {
  const realtimeState = useRealtimeConnectionState();
  const refetchInterval = realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface;
  const seriesId = media.itemType !== "SERIES" ? media.seriesId ?? media.parentId ?? undefined : undefined;
  const series = useQuery({
    queryKey: queryKeys.item(seriesId ?? ""), queryFn: () => api.item(seriesId ?? ""),
    enabled: Boolean(seriesId), refetchInterval, refetchIntervalInBackground: false,
  }).data;
  return <SeriesContext value={series}>{children}</SeriesContext>;
}

export function useSeriesContext() {
  return useContext(SeriesContext);
}

function useDetailIdentity(media: MediaItem) {
  const series = useSeriesContext();
  const { enabled } = useImageVariants();
  const backdropWidth = enabled ? 1280 : undefined;
  const posterWidth = enabled ? 720 : undefined;
  const seriesImageFallback = media.itemType === "SEASON" ? series : undefined;
  const backdrop = detailBackdropUrl(media, series, backdropWidth);
  const landscape = imageUrl(media, "fanart", backdropWidth) ?? imageUrl(media, "poster", backdropWidth)
    ?? (seriesImageFallback
      ? imageUrl(seriesImageFallback, "fanart", backdropWidth) ?? imageUrl(seriesImageFallback, "poster", backdropWidth)
      : undefined);
  const poster = posterUrlWithFallback(media, seriesImageFallback, posterWidth);
  return { series, backdrop, landscape, poster };
}

export const MediaDetailArtwork = memo(function MediaDetailArtwork({
  media,
  placement,
  onTintChange,
}: {
  media: MediaItem;
  placement: "backdrop" | "poster";
  onTintChange?: (tint: LuxRgb | undefined) => void;
}) {
  const { backdrop, landscape, poster } = useDetailIdentity(media);
  const sourceSelection = useOptionalMediaSource();
  const source = sourceSelection?.source;
  const selectedAudioStreamIndex = sourceSelection?.selectedAudioStreamIndex;
  const isEpisode = media.itemType === "EPISODE";
  const imageRef = useRef<HTMLImageElement>(null);
  const posterTintSource = isEpisode ? (poster ?? landscape) : poster;
  const shouldSample = placement === "poster"
    ? Boolean(posterTintSource)
    : Boolean(backdrop && !posterTintSource);
  const tintSourceUrl = placement === "poster" ? posterTintSource : (shouldSample ? backdrop : undefined);
  const primaryBadge = !isEpisode && placement === "poster"
    ? (source?.qualityLabel?.trim() || sourceBadges(source, selectedAudioStreamIndex)[0]?.label)
    : undefined;

  useEffect(() => {
    if (!onTintChange || !shouldSample || !tintSourceUrl) return;
    const cached = cachedPosterTint(tintSourceUrl);
    if (cached !== undefined) {
      onTintChange(cached);
      return;
    }
    const element = imageRef.current;
    if (element && element.complete && element.naturalWidth > 0) {
      onTintChange(sampleImageElementTint(element, tintSourceUrl));
    }
  }, [onTintChange, shouldSample, tintSourceUrl]);

  const handleTintLoad = (element: HTMLImageElement, url: string | undefined) => {
    if (!onTintChange || !shouldSample || !url) return;
    onTintChange(sampleImageElementTint(element, url));
  };

  if (placement === "backdrop") {
    return backdrop
      ? <div className="lux-detail-backdrop-frame">
        <img
          ref={shouldSample ? imageRef : undefined}
          className="lux-detail-backdrop"
          src={backdrop}
          alt=""
          decoding="async"
          fetchPriority="high"
          onLoad={shouldSample ? (event) => handleTintLoad(event.currentTarget, backdrop) : undefined}
        />
        <div className="lux-detail-overlay" />
      </div>
      : null;
  }
  return (
          <div className="lux-detail-poster-column">
            <div className={`lux-detail-poster${isEpisode ? " is-landscape" : ""}${isEpisode && poster ? " has-portrait" : ""}`}>
              {primaryBadge ? <span className="lux-detail-poster-tag">{primaryBadge}</span> : null}
              {isEpisode && landscape
                ? <>
                  <img
                    ref={!poster ? imageRef : undefined}
                    className="lux-detail-poster-landscape"
                    src={landscape}
                    alt={`${mediaTitle(media)} 剧照`}
                    decoding="async"
                    fetchPriority="high"
                    onLoad={!poster ? (event) => handleTintLoad(event.currentTarget, landscape) : undefined}
                  />
                  {poster ? (
                    <img
                      ref={imageRef}
                      className="lux-detail-poster-portrait"
                      src={poster}
                      alt={`${mediaTitle(media)} 海报`}
                      decoding="async"
                      fetchPriority="high"
                      onLoad={(event) => handleTintLoad(event.currentTarget, poster)}
                    />
                  ) : null}
                </>
                : poster
                  ? (
                    <img
                      ref={imageRef}
                      src={poster}
                      alt={`${mediaTitle(media)} 海报`}
                      decoding="async"
                      fetchPriority="high"
                      onLoad={(event) => handleTintLoad(event.currentTarget, poster)}
                    />
                  )
                  : <span><Sparkles size={32} />{mediaTitle(media)}</span>}
            </div>
          </div>
  );
});

const selectLogo = (response: Awaited<ReturnType<typeof api.itemImages>>) =>
  response.images?.find((image) => image.imageType.toUpperCase() === "LOGO")?.url ?? null;

function formatCompactFileSize(bytes?: number | null) {
  if (!bytes || !Number.isFinite(bytes) || bytes <= 0) return undefined;
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1).replace(/\.0$/, "")} GB`;
  if (bytes >= 1024 ** 2) return `${Math.round(bytes / 1024 ** 2)} MB`;
  return undefined;
}

export const MediaDetailHero = memo(function MediaDetailHero({ media, collectionId }: { media: MediaItem; collectionId?: string }) {
  const series = useSeriesContext();
  const { source, selectedAudioStreamIndex } = useMediaSource();
  const realtimeState = useRealtimeConnectionState();
  const refetchInterval = realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface;
  const logo = useQuery({
    queryKey: queryKeys.itemImages(media.id), queryFn: () => api.itemImages(media.id),
    refetchInterval, refetchIntervalInBackground: false, select: selectLogo,
  });
  const logoUrl = logo.data ?? imageUrl(media, "logo");
  const isSeries = media.itemType === "SERIES";
  const isSeason = media.itemType === "SEASON";
  const isEpisode = media.itemType === "EPISODE";
  const isVideo = media.itemType === "VIDEO";
  const detailTitle = isSeason || isEpisode ? mediaTitle(series ?? media) : mediaTitle(media);
  const detailOriginalTitle = media.originalTitle?.trim();
  const { addedAt, addedAtLabel } = detailAddedAt(media);
  const premiereDate = media.premiereDate ?? media.nfo?.premiered ?? media.nfo?.releaseDate;
  const releaseYear = media.productionYear ?? (premiereDate ? String(premiereDate).match(/^\d{4}/)?.[0] : undefined);
  const rating = media.rating ?? media.nfo?.rating;
  const runtimeTicks = media.runtimeTicks ?? runtimeTicksFromMinutes(media.nfo?.runtime);
  const runtimeText = runtimeLabel(runtimeTicks);
  const fileSizeText = formatCompactFileSize(source?.size);
  const genres = (media.genres?.length ? media.genres : media.nfo?.genres ?? []).filter(Boolean).slice(0, 3);
  const certification = media.nfo?.certification?.trim();
  const badges = sourceBadges(source, selectedAudioStreamIndex);
  const seasonNumber = media.parentIndexNumber ?? media.indexNumber;
  const seasonName = (media.title || media.name)?.trim();
  const detailSubtitle = isSeason
    ? (seasonNumber != null && Number.isFinite(seasonNumber) && seasonNumber >= 0
      ? `第 ${seasonNumber} 季`
      : (seasonName && seasonName !== detailTitle ? seasonName : "未知季"))
    : isEpisode
      ? episodeTitle(media)
      : undefined;
  const hasSpecs = Boolean(runtimeText || fileSizeText || badges.length);
  return <>
            {collectionId ? <Link className="lux-detail-collection-return" to={`/collections/${encodeURIComponent(collectionId)}`}><ArrowLeft size={15} aria-hidden="true" /> 返回合集</Link> : null}
            <div className="lux-detail-title-row" data-has-logo={logoUrl ? "true" : undefined}>
              {logoUrl ? <img className="lux-detail-logo" src={logoUrl} alt={`${mediaTitle(media)} 徽标`} decoding="async" /> : null}
              <div className="lux-detail-title-names">
                <h1>{detailTitle}</h1>
                {detailOriginalTitle && detailOriginalTitle !== detailTitle
                  ? <span className="lux-detail-original-title">{detailOriginalTitle}</span>
                  : null}
              </div>
              {detailSubtitle ? <p className="lux-detail-subtitle">{detailSubtitle}</p> : null}
            </div>
            <div className="lux-detail-meta">
              {rating != null && Number.isFinite(rating) ? (
                <span className="lux-detail-meta-rating">
                  <Star size={13} className="lux-rating-star" fill="currentColor" aria-hidden="true" />
                  <span>{rating.toFixed(1)} 评分</span>
                </span>
              ) : null}
              {isVideo ? <span>其他视频</span> : null}
              {isSeries ? (
                premiereDate ? (
                  <span>首播 {premiereDate}</span>
                ) : releaseYear ? (
                  <span>{releaseYear}</span>
                ) : null
              ) : releaseYear ? (
                <span>{releaseYear}</span>
              ) : null}
              {isVideo && !releaseYear && addedAt && addedAtLabel ? (
                <span>添加于 <time dateTime={addedAt.toISOString()}>{addedAtLabel}</time></span>
              ) : null}
              {isSeries && media.seasonCount != null ? <span>{media.seasonCount} 季</span> : null}
              {isSeries && media.episodeCount != null ? <span>{media.episodeCount} 集</span> : null}
              {genres.length ? <span className="lux-detail-meta-genres">{genres.join(" / ")}</span> : null}
              {certification ? <span className="lux-rating-cert">{certification}</span> : null}
            </div>
            {hasSpecs ? (
              <div className="lux-detail-specs" aria-label="媒体规格">
                {runtimeText ? <span className="lux-detail-spec-item">{runtimeText}</span> : null}
                {fileSizeText ? <span className="lux-detail-spec-item">{fileSizeText}</span> : null}
                {badges.length ? (
                  <span className="lux-detail-meta-badges" aria-label="音画规格">
                    {badges.map((badge) => (
                      <span
                        key={badge.key}
                        className={`lux-badge-pill lux-detail-badge ${badge.className ?? ""}`}
                        title={badge.title}
                      >
                        {badge.label}
                      </span>
                    ))}
                  </span>
                ) : null}
              </div>
            ) : null}
  </>;
});

export const MediaDetailOverview = memo(function MediaDetailOverview({ overview, tagline }: { overview?: string | null; tagline?: string }) {
  return <>
    <ExpandableOverview overview={overview || "暂无简介。"} />
    {tagline ? (
      <p className="lux-detail-tagline lux-media-nfo-tagline">
        <span className="lux-tagline-text">{tagline}</span>
      </p>
    ) : null}
  </>;
});

function runtimeTicksFromMinutes(minutes?: number | null) {
  if (minutes == null || !Number.isFinite(minutes) || minutes < 0) return undefined;
  return minutes * 60 * 10_000_000;
}

function ExpandableOverview({ overview }: { overview: string }) {
  const [isOpen, setIsOpen] = useState(false);
  const [isOverflowing, setIsOverflowing] = useState(overview.length > 120);
  const overviewTextRef = useRef<HTMLParagraphElement>(null);
  const moreButtonRef = useRef<HTMLButtonElement>(null);
  const closeButtonRef = useRef<HTMLButtonElement>(null);
  const wasOpenRef = useRef(false);

  useEffect(() => {
    const element = overviewTextRef.current;
    if (!element) return undefined;

    const measureOverflow = () => {
      if (element.scrollHeight === 0 && element.clientHeight === 0) return;
      setIsOverflowing(element.scrollHeight > element.clientHeight + 1);
    };
    measureOverflow();
    if (typeof ResizeObserver === "undefined") return undefined;
    const observer = new ResizeObserver(measureOverflow);
    observer.observe(element);
    return () => observer.disconnect();
  }, [overview]);

  useEffect(() => {
    if (!isOpen) {
      if (wasOpenRef.current) moreButtonRef.current?.focus();
      wasOpenRef.current = false;
      return undefined;
    }

    wasOpenRef.current = true;
    closeButtonRef.current?.focus();
    const previousOverflow = document.body.style.overflow;
    document.body.style.overflow = "hidden";
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setIsOpen(false);
    };
    document.addEventListener("keydown", closeOnEscape);

    return () => {
      document.removeEventListener("keydown", closeOnEscape);
      document.body.style.overflow = previousOverflow;
    };
  }, [isOpen]);

  return (
    <>
      <div className="lux-detail-overview">
        <p ref={overviewTextRef} className="lux-detail-overview-text">{overview}</p>
        {isOverflowing ? (
          <span className="lux-detail-overview-more-wrap">
            <span aria-hidden="true">...</span>
            <button
              ref={moreButtonRef}
              className="lux-detail-overview-more is-underlined"
              type="button"
              onClick={() => setIsOpen(true)}
              aria-haspopup="dialog"
            >
              更多
            </button>
          </span>
        ) : null}
      </div>
      {isOpen ? createPortal(
        <div
          className="lux-detail-overview-dialog-backdrop"
          onMouseDown={(event) => {
            if (event.target === event.currentTarget) setIsOpen(false);
          }}
        >
          <section className="lux-detail-overview-dialog" role="dialog" aria-modal="true" aria-labelledby="detail-overview-heading">
            <header className="lux-detail-overview-dialog-header">
              <div>
                <h2 id="detail-overview-heading">详细简介</h2>
              </div>
              <button ref={closeButtonRef} className="lux-detail-overview-dialog-close" type="button" aria-label="关闭详细信息" onClick={() => setIsOpen(false)}>
                <X size={19} />
              </button>
            </header>
            <div className="lux-detail-overview-dialog-body">
              <p>{overview}</p>
            </div>
          </section>
        </div>,
        document.body,
      ) : null}
    </>
  );
}
