import "./detail.css";
import { useCallback, useMemo, useState, type CSSProperties } from "react";
import { useQuery } from "@tanstack/react-query";
import { Navigate, useNavigate, useParams, useSearchParams } from "react-router-dom";
import { AlertCircle, RotateCw } from "lucide-react";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type MediaItem } from "../../lib/api/types";
import { LuxButton } from "../../components/ui";
import { MediaSourcePanel, MediaSourceProvider, useMediaSource } from "./MediaSourcePanel";
import { MediaCastSection, MediaNfoSection, MediaStillsSection } from "./MediaDetailSections";
import { mediaTitle } from "../../lib/media/display";
import {
  resolvePosterTintPalette,
  rgbToHex,
  useDocumentTheme,
  type LuxRgb,
} from "../../lib/media/poster-tint";
import { MediaDetailActions, MediaDetailActionControls, MediaDetailMobileHeader } from "./MediaDetailActions";
import { MediaEpisodesProvider, MediaEpisodesSection } from "./MediaEpisodesSection";
import { MediaSimilarSection } from "./MediaSimilarSection";
import { MediaDetailArtwork, MediaDetailHero, MediaSeriesProvider } from "./MediaDetailHero";
import { useRealtimeConnectionState } from "../../lib/realtime/connection-context";

export function MediaDetailPage() {
  const { itemId = "" } = useParams();
  const navigate = useNavigate();
  const realtimeState = useRealtimeConnectionState();
  const refetchInterval = realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface;
  const [routeParams] = useSearchParams();
  const item = useQuery({
    queryKey: queryKeys.item(itemId),
    queryFn: () => api.item(itemId),
    enabled: Boolean(itemId),
    refetchInterval,
    refetchIntervalInBackground: false,
  });
  if (item.isPending) return <MediaDetailSkeleton />;
  if (item.error) {
    return (
      <section className="lux-page-state lux-detail-error-stage" role="alert">
        <div className="lux-detail-error-card">
          <span className="lux-detail-error-icon" aria-hidden="true">
            <AlertCircle size={22} />
          </span>
          <h1>媒体详情加载失败</h1>
          <p>{item.error.message}</p>
          <div className="lux-detail-error-actions">
            <LuxButton
              tone="primary"
              type="button"
              data-action="retry-detail"
              onClick={() => void item.refetch()}
            >
              <RotateCw size={15} aria-hidden="true" /> 重试加载
            </LuxButton>
            <LuxButton
              tone="secondary"
              type="button"
              onClick={() => navigate(-1)}
            >
              返回上一页
            </LuxButton>
          </div>
        </div>
      </section>
    );
  }
  if (item.data.itemType === "BOX_SET" && item.data.libraryId === GLOBAL_COLLECTION_LIBRARY_ID) {
    return <Navigate replace to={`/collections/${encodeURIComponent(item.data.id)}`} />;
  }
  return <MediaSourceProvider key={itemId} item={item.data} requestedSourceId={routeParams.get("sourceId") ?? undefined}>
    <MediaSeriesProvider media={item.data}>
    <MediaEpisodesProvider item={item.data}>
    <MediaDetailActions item={item.data} pendingReview={routeParams.get("metadataStatus")?.toUpperCase() === "PENDING"}>
      <MediaDetailContent media={item.data} />
    </MediaDetailActions>
    </MediaEpisodesProvider>
    </MediaSeriesProvider>
  </MediaSourceProvider>;
}

function MediaDetailSkeleton() {
  return (
    <article className="lux-detail-page lux-detail-skeleton" aria-busy="true" aria-label="正在加载媒体详情">
      <div className="lux-detail-content">
        <div className="lux-detail-grid">
          <div className="lux-detail-poster-column">
            <div className="lux-detail-skel lux-detail-skel-poster" />
          </div>
          <div className="lux-detail-skel-copy">
            <div className="lux-detail-skel lux-detail-skel-title" />
            <div className="lux-detail-skel lux-detail-skel-meta" />
            <div className="lux-detail-skel lux-detail-skel-overview" />
            <div className="lux-detail-skel-actions">
              <div className="lux-detail-skel lux-detail-skel-cta" />
              <div className="lux-detail-skel lux-detail-skel-pill-btn" />
              <div className="lux-detail-skel lux-detail-skel-circle" />
            </div>
            <div className="lux-detail-skel-controls">
              <div className="lux-detail-skel lux-detail-skel-control" />
              <div className="lux-detail-skel lux-detail-skel-control" />
            </div>
          </div>
        </div>
        <div className="lux-detail-skel-cast-section">
          <div className="lux-detail-skel lux-detail-skel-heading" />
          <div className="lux-detail-skel-cast-rail">
            {Array.from({ length: 6 }, (_, index) => (
              <div className="lux-detail-skel-cast-item" key={index}>
                <div className="lux-detail-skel lux-detail-skel-avatar" />
                <div className="lux-detail-skel lux-detail-skel-card-line" />
                <div className="lux-detail-skel lux-detail-skel-card-sub" />
              </div>
            ))}
          </div>
        </div>
      </div>
    </article>
  );
}

function MediaDetailContent({ media }: { media: MediaItem }) {
  const [searchParams] = useSearchParams();
  const collectionId = searchParams.get("collectionId") ?? undefined;
  const { source } = useMediaSource();
  const theme = useDocumentTheme();
  const [tintState, setTintState] = useState<{ itemId: string; tint?: LuxRgb }>(() => ({
    itemId: media.id,
  }));
  const detailTint = tintState.itemId === media.id ? tintState.tint : undefined;
  const handleDetailTintChange = useCallback(
    (tint: LuxRgb | undefined) => {
      setTintState({ itemId: media.id, tint });
    },
    [media.id],
  );
  const detailTintStyle = useMemo(() => {
    const palette = resolvePosterTintPalette(detailTint, theme);
    return {
      "--lux-hero-tint-top": rgbToHex(palette.top),
      "--lux-hero-tint-bottom": rgbToHex(palette.bottom),
      "--lux-hero-tint-glow": rgbToHex(palette.glow),
    } as CSSProperties;
  }, [detailTint, theme]);
  const detailKind = ({ VIDEO: "video", SERIES: "series", SEASON: "season", EPISODE: "episode" } as Record<string, string>)[media.itemType ?? ""] ?? "movie";
  const showStills = media.itemType === "MOVIE" || media.itemType === "SERIES";
  const mediaTagline = media.nfo?.tagline?.trim();

  return (
    <article className={`lux-detail-page lux-detail-page-${detailKind}`} style={detailTintStyle}>
      <div className="lux-detail-tint-bg" aria-hidden="true" />
      <MediaDetailMobileHeader />
      <MediaDetailArtwork media={media} placement="backdrop" onTintChange={handleDetailTintChange} />
      <div className="lux-detail-content">
        <div className="lux-detail-grid">
          <MediaDetailArtwork media={media} placement="poster" onTintChange={handleDetailTintChange} />
          <div className="lux-detail-copy">
            <MediaDetailHero media={media} collectionId={collectionId} />
            <MediaDetailActionControls />
            <MediaSourcePanel />
          </div>
        </div>
        <div className="lux-detail-sections">
          <MediaEpisodesSection item={media}>
          {mediaTagline ? (
            <div className="lux-detail-tagline-wrap">
              <div className="lux-detail-tagline lux-media-nfo-tagline">
                <span className="lux-tagline-quote" aria-hidden="true">“</span>
                <span className="lux-tagline-text">{mediaTagline}</span>
                <span className="lux-tagline-quote" aria-hidden="true">”</span>
              </div>
            </div>
          ) : null}
          <div className="lux-detail-cast">
            <MediaCastSection actors={media.actors} />
          </div>
          </MediaEpisodesSection>
          <MediaSimilarSection item={media} />
          {showStills ? <MediaStillsSection itemId={media.id} title={mediaTitle(media)} /> : null}
          <div className="lux-detail-nfo">
            <MediaNfoSection item={media} source={source} />
          </div>
        </div>
      </div>
    </article>
  );
}
