import { createContext, memo, useContext, useEffect, useState, type ReactNode } from "react";
import { Link, useNavigate } from "react-router-dom";
import { Check, LayoutGrid, List, Play } from "lucide-react";
import type { MediaItem } from "../../lib/api/types";
import {
  EpisodeCount,
  Rating,
  episodeCardImageUrl,
  episodeTitle,
  mediaTitle,
  playbackPositionTicks,
  playbackProgress,
  posterUrlWithFallback,
  runtimeLabel,
} from "../../lib/media/display";
import { useImageVariants } from "../../lib/media/image-variants";
import { useMediaEpisodes } from "./useMediaEpisodes";
import { LuxButton, luxButtonClass } from "../../components/ui";

const EpisodesContext = createContext<ReturnType<typeof useMediaEpisodes> | undefined>(undefined);

export function MediaEpisodesProvider({ item, children }: { item: MediaItem; children: ReactNode }) {
  const episodes = useMediaEpisodes(item);
  return <EpisodesContext value={episodes}>{children}</EpisodesContext>;
}

function useEpisodeData() {
  const episodes = useContext(EpisodesContext);
  if (!episodes) throw new Error("Episode data requires MediaEpisodesProvider");
  return episodes;
}

export const MediaEpisodesSection = memo(function MediaEpisodesSection({ item: media, children }: { item: MediaItem; children: ReactNode }) {
  const { seasonItems, activeSeason, selectedSeasonId, selectSeason, singleSeason, episodes, episodeItems } = useEpisodeData();
  const episodeTotal = Array.isArray(episodes.data?.pages) ? episodes.data.pages[0]?.total : undefined;
  const isSeries = media.itemType === "SERIES";
  const isSeason = media.itemType === "SEASON";
  const isEpisode = media.itemType === "EPISODE";
  const hasMultiSeasons = isSeries && seasonItems.length > 1;
  return <>
    {(!isSeries || singleSeason) ? (
      <div className="lux-detail-hierarchy">
        {isSeries && singleSeason ? (
          <SeasonEpisodes
            episodes={episodeItems}
            total={episodeTotal}
            seasonNumber={singleSeason.parentIndexNumber}
            episodesPending={episodes.isPending}
            hasNextPage={episodes.hasNextPage}
            isFetchingNextPage={episodes.isFetchingNextPage}
            isFetchNextPageError={episodes.isFetchNextPageError}
            error={episodes.error}
            onLoadMore={() => void episodes.fetchNextPage()}
          />
        ) : null}
        {isSeason ? (
          <SeasonEpisodes
            episodes={episodeItems}
            total={episodeTotal}
            seasonNumber={media.parentIndexNumber}
            episodesPending={episodes.isPending}
            hasNextPage={episodes.hasNextPage}
            isFetchingNextPage={episodes.isFetchingNextPage}
            isFetchNextPageError={episodes.isFetchNextPageError}
            error={episodes.error}
            onLoadMore={() => void episodes.fetchNextPage()}
          />
        ) : null}
        {isEpisode ? <EpisodeRail episodes={episodeItems} currentEpisodeId={media.id} seasonNumber={media.parentIndexNumber} episodesPending={episodes.isPending} /> : null}
      </div>
    ) : null}
    {children}
    {isSeries && !singleSeason ? (
      <div className="lux-detail-series-seasons">
        <SeriesChildren
          seasons={seasonItems}
          series={media}
          selectedSeasonId={selectedSeasonId}
          onSelectSeason={selectSeason}
        />
        {hasMultiSeasons && activeSeason ? (
          <SeasonEpisodes
            episodes={episodeItems}
            total={episodeTotal}
            seasonNumber={activeSeason.parentIndexNumber}
            episodesPending={episodes.isPending}
            hasNextPage={episodes.hasNextPage}
            isFetchingNextPage={episodes.isFetchingNextPage}
            isFetchNextPageError={episodes.isFetchNextPageError}
            error={episodes.error}
            onLoadMore={() => void episodes.fetchNextPage()}
            seasons={seasonItems}
            selectedSeasonId={selectedSeasonId}
            onSelectSeason={selectSeason}
            compactTop
          />
        ) : null}
      </div>
    ) : null}
  </>;
});

export function MediaEpisodePlayButton({ item, onNotice }: { item: MediaItem; onNotice: (notice: string) => void }) {
  const { nextPlayableEpisode, nextPlayablePending } = useEpisodeData();
  const navigate = useNavigate();
  const [playRequested, setPlayRequested] = useState(false);
  const isContainer = item.itemType === "SERIES" || item.itemType === "SEASON";
  const nextEpisode = isContainer ? nextPlayableEpisode : undefined;
  const nextId = nextEpisode?.id;
  const hasResumeProgress = Boolean(
    nextEpisode
    && !nextEpisode.userData?.isPlayed
    && playbackPositionTicks(nextEpisode) > 0,
  );

  useEffect(() => {
    setPlayRequested(false);
  }, [item.id]);

  useEffect(() => {
    if (!playRequested || nextPlayablePending) return;
    if (nextId) navigate(`/watch/${nextId}`);
    else {
      setPlayRequested(false);
      onNotice(isContainer ? "没有可播放的单集。" : "暂无可播放的媒体源。");
    }
  }, [isContainer, navigate, nextId, nextPlayablePending, onNotice, playRequested]);

  if (nextId) {
    return (
      <Link className={luxButtonClass({ tone: "primary", size: "large" })} to={`/watch/${nextId}`}>
        <Play size={17} fill="currentColor" /> {hasResumeProgress ? "继续播放" : "播放"}
      </Link>
    );
  }
  return <LuxButton tone="primary" size="large" type="button" onClick={() => {
      if (!isContainer) {
        onNotice("暂无可播放的媒体源。");
        return;
      }
      setPlayRequested(nextPlayablePending);
      onNotice(nextPlayablePending ? "正在查找可播放单集，请稍候。" : "没有可播放的单集。");
    }}><Play size={17} fill="currentColor" /> 播放</LuxButton>;
}

function SeriesChildren({
  seasons,
  series,
  selectedSeasonId,
  onSelectSeason,
}: {
  seasons: MediaItem[];
  series: MediaItem;
  selectedSeasonId?: string;
  onSelectSeason: (seasonId: string) => void;
}) {
  const { enabled } = useImageVariants();
  const canSwitchInPlace = seasons.length > 1;
  return (
    <section className="lux-series-children" aria-labelledby="series-children-heading">
      <div className="lux-section-heading">
        <div className="lux-heading-lead">
          <h2 id="series-children-heading">播出季</h2>
        </div>
        <span>{seasons.length} 个季度</span>
      </div>
      <div className="lux-season-rail" role="list" aria-label="播出季">
        {seasons.map((season) => {
          const poster = posterUrlWithFallback(season, series, enabled ? 720 : undefined);
          const isSelected = canSwitchInPlace && season.id === selectedSeasonId;
          if (!canSwitchInPlace) {
            return (
              <Link
                className="lux-season-card"
                key={season.id}
                role="listitem"
                to={`/items/${season.id}`}
              >
                <span className="lux-season-card-art">
                  {poster ? <img src={poster} alt={`${mediaTitle(season)} 海报`} loading="lazy" /> : <span className="lux-season-card-placeholder">{mediaTitle(season)}</span>}
                  <Rating value={season.rating} placement="card" />
                  <EpisodeCount item={season} />
                </span>
                <strong>{mediaTitle(season)}</strong>
              </Link>
            );
          }
          return (
            <div
              className={`lux-season-card${isSelected ? " is-selected" : ""}`}
              key={season.id}
              role="listitem"
            >
              <button
                type="button"
                className="lux-season-card-select"
                aria-pressed={isSelected}
                onClick={() => onSelectSeason(season.id)}
              >
                <span className="lux-season-card-art">
                  {poster ? <img src={poster} alt={`${mediaTitle(season)} 海报`} loading="lazy" /> : <span className="lux-season-card-placeholder">{mediaTitle(season)}</span>}
                  <Rating value={season.rating} placement="card" />
                  <EpisodeCount item={season} />
                </span>
              </button>
              <div className="lux-season-card-footer">
                <strong>{mediaTitle(season)}</strong>
                <Link className="lux-season-card-detail-link" to={`/items/${season.id}`}>季详情 →</Link>
              </div>
            </div>
          );
        })}
      </div>
    </section>
  );
}

function SeasonEpisodes({
  episodes,
  total,
  seasonNumber,
  episodesPending,
  hasNextPage,
  isFetchingNextPage,
  isFetchNextPageError,
  error,
  onLoadMore,
  seasons,
  selectedSeasonId,
  onSelectSeason,
  compactTop,
}: {
  episodes: MediaItem[];
  total?: number;
  seasonNumber?: number | null;
  episodesPending: boolean;
  hasNextPage: boolean;
  isFetchingNextPage: boolean;
  isFetchNextPageError: boolean;
  error: Error | null;
  onLoadMore: () => void;
  seasons?: MediaItem[];
  selectedSeasonId?: string;
  onSelectSeason?: (seasonId: string) => void;
  compactTop?: boolean;
}) {
  const [viewMode, setViewMode] = useState<"list" | "grid">("list");
  const hasSeasonTabs = Boolean(seasons && seasons.length > 1 && onSelectSeason);
  return (
    <section
      className={`lux-season-episodes${compactTop ? " is-in-series" : ""}`}
      aria-labelledby="season-episodes-heading"
    >
      <div className="lux-section-heading">
        <div className="lux-heading-lead">
          <h2 id="season-episodes-heading">单集</h2>
        </div>
        <div className="lux-season-episodes-head-right">
          <span>{total ?? episodes.length} 集</span>
          {!episodesPending && episodes.length > 0 ? (
            <div className="lux-episode-view-switch" role="group" aria-label="单集视图">
              <button
                type="button"
                className={`lux-episode-view-btn${viewMode === "list" ? " is-active" : ""}`}
                data-episode-view="list"
                aria-pressed={viewMode === "list"}
                onClick={() => setViewMode("list")}
              >
                <List size={14} aria-hidden="true" /> 列表
              </button>
              <button
                type="button"
                className={`lux-episode-view-btn${viewMode === "grid" ? " is-active" : ""}`}
                data-episode-view="grid"
                aria-pressed={viewMode === "grid"}
                onClick={() => setViewMode("grid")}
              >
                <LayoutGrid size={14} aria-hidden="true" /> 网格
              </button>
            </div>
          ) : null}
        </div>
      </div>
      {hasSeasonTabs && seasons && onSelectSeason ? (
        <div className="lux-season-tabs" role="tablist" aria-label="切换播出季">
          {seasons.map((season) => {
            const active = season.id === selectedSeasonId;
            return (
              <button
                key={season.id}
                type="button"
                role="tab"
                aria-selected={active}
                className={`lux-season-tab${active ? " is-active" : ""}`}
                onClick={() => onSelectSeason(season.id)}
              >
                {mediaTitle(season)}
                {season.episodeCount != null ? <span className="lux-season-tab-count">{season.episodeCount} 集</span> : null}
              </button>
            );
          })}
        </div>
      ) : null}
      {episodesPending ? <p className="lux-muted-copy">正在加载单集…</p> : null}
      {error && !isFetchNextPageError ? <p className="lux-error-copy" role="alert">单集加载失败：{error.message}</p> : null}
      {!episodesPending && episodes.length ? (
        <div className={`lux-season-episode-list${viewMode === "grid" ? " is-grid" : ""}`} role="list">
          {episodes.map((episode, index) => <SeasonEpisodeRow episode={episode} seasonNumber={seasonNumber} fallbackNumber={index + 1} key={episode.id} />)}
        </div>
      ) : null}
      {isFetchNextPageError ? <p className="lux-error-copy" role="alert">加载更多单集失败：{error?.message || "请重试"}</p> : null}
      {!episodesPending && !episodes.length && !error ? <p className="lux-muted-copy">这个季度还没有可播放的单集。</p> : null}
      {hasNextPage ? (
        <div className="lux-person-works-actions">
          <LuxButton tone="secondary"
            type="button"
            data-action="load-more-episodes"
            onClick={onLoadMore}
            disabled={isFetchingNextPage}
          >
            {isFetchingNextPage ? "加载中…" : isFetchNextPageError ? "重试加载" : `加载更多单集（${Math.max(0, (total ?? episodes.length) - episodes.length)} 集）`}
          </LuxButton>
        </div>
      ) : null}
    </section>
  );
}

function episodeRuntimeTicks(episode: MediaItem) {
  return episode.runtimeTicks
    ?? episode.mediaSources?.find((source) => source.isDefault)?.durationTicks
    ?? episode.mediaSources?.[0]?.durationTicks
    ?? undefined;
}

function SeasonEpisodeRow({ episode, seasonNumber, fallbackNumber }: { episode: MediaItem; seasonNumber?: number | null; fallbackNumber: number }) {
  const { enabled } = useImageVariants();
  const image = episodeCardImageUrl(episode, enabled);
  const number = episode.indexNumber ?? fallbackNumber;
  const detailHref = `/items/${episode.id}`;
  const watchHref = `/watch/${episode.id}`;
  const runtime = runtimeLabel(episodeRuntimeTicks(episode));
  const isPlayed = Boolean(episode.userData?.isPlayed);
  const progress = isPlayed ? 0 : playbackProgress(episode);
  const showProgress = !isPlayed && progress > 0 && progress < 100;
  const episodeCode = seasonNumber != null ? `S${seasonNumber} · E${number}` : `E${number}`;
  const kickerParts = [
    `第 ${number} 集`,
    runtime,
    episode.productionYear ? String(episode.productionYear) : undefined,
    showProgress ? `已看 ${progress}%` : isPlayed ? "已看完" : undefined,
  ].filter(Boolean);

  return (
    <article className="lux-season-episode-row" role="listitem">
      <Link className="lux-season-episode-thumb lux-season-episode-play" to={watchHref} aria-label={`播放 ${mediaTitle(episode)}`}>
        {image ? <img src={image} alt="" loading="lazy" /> : <span className="lux-season-episode-placeholder">{mediaTitle(episode)}</span>}
        {isPlayed ? (
          <span className="lux-season-episode-watched">
            <Check size={11} strokeWidth={2.8} aria-hidden="true" /> 已看
          </span>
        ) : (
          <span className="lux-season-episode-code" aria-hidden="true">{episodeCode}</span>
        )}
        {runtime ? <span className="lux-season-episode-runtime">{runtime}</span> : null}
        <span className="lux-season-episode-play-icon" aria-hidden="true"><Play size={22} fill="currentColor" /></span>
        {showProgress ? (
          <span className="lux-season-episode-progress" aria-label={`已观看 ${progress}%`}>
            <span style={{ width: `${progress}%` }} />
          </span>
        ) : null}
      </Link>
      <Link className="lux-season-episode-copy" to={detailHref}>
        <small className="lux-season-episode-kicker">{kickerParts.join(" · ")}</small>
        <strong>{episodeTitle(episode, seasonNumber, number)}</strong>
        {episode.overview ? <p>{episode.overview}</p> : null}
      </Link>
      <Link className="lux-season-episode-arrow lux-episode-play-cta" to={watchHref} aria-label={`播放 ${episodeTitle(episode, seasonNumber, number)}`}>
        <Play size={12} fill="currentColor" aria-hidden="true" /> 播放
      </Link>
    </article>
  );
}

function EpisodeRail({
  episodes,
  currentEpisodeId,
  seasonNumber,
  episodesPending,
}: {
  episodes: MediaItem[];
  currentEpisodeId: string;
  seasonNumber?: number | null;
  episodesPending: boolean;
}) {
  const { enabled } = useImageVariants();
  const otherEpisodes = episodes.filter((episode) => episode.id !== currentEpisodeId);
  if (episodesPending || !otherEpisodes.length) return null;
  const railHeading = seasonNumber != null && Number.isFinite(seasonNumber) && seasonNumber >= 0
    ? `更多来自第 ${seasonNumber} 季`
    : "更多同季单集";
  return (
    <section className="lux-episode-rail" aria-labelledby="episode-rail-heading">
      <div className="lux-section-heading">
        <div className="lux-heading-lead">
          <h2 id="episode-rail-heading">{railHeading}</h2>
        </div>
        <span>{otherEpisodes.length} 集</span>
      </div>
      <div className="lux-episode-card-rail" role="list">
        {otherEpisodes.map((episode) => {
          const image = episodeCardImageUrl(episode, enabled);
          const detailHref = `/items/${episode.id}`;
          return (
            <article className="lux-episode-card" role="listitem" key={episode.id}>
              <Link className="lux-episode-card-art lux-episode-card-play" to={`/watch/${episode.id}`} aria-label={`播放 ${mediaTitle(episode)}`}>
                {image ? <img src={image} alt="" loading="lazy" /> : <span className="lux-episode-card-placeholder">{mediaTitle(episode)}</span>}
                <span className="lux-episode-card-play-icon" aria-hidden="true"><Play size={22} fill="currentColor" /></span>
              </Link>
              <Link className="lux-episode-card-copy" to={detailHref}><strong>{episodeTitle(episode, seasonNumber)}</strong></Link>
            </article>
          );
        })}
      </div>
    </section>
  );
}
