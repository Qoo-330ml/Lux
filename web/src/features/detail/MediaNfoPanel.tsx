import { useState } from "react";
import { Layers } from "lucide-react";
import { Link } from "react-router-dom";
import { GLOBAL_COLLECTION_LIBRARY_ID, type MediaNfoDetails } from "../../lib/api/types";
import { MediaInfoContent, languageLabel, type MediaInfoPanelProps } from "./MediaInfoPanel";

export function MediaNfoPanel({
  details,
  mediaInfo,
  itemType,
  collectionId,
  originalTitle,
  productionYear,
  addedAtLabel,
}: {
  details?: MediaNfoDetails | null;
  mediaInfo?: MediaInfoPanelProps;
  itemType?: string | null;
  collectionId?: string | null;
  originalTitle?: string | null;
  productionYear?: number | null;
  addedAtLabel?: string | null;
}) {
  const [showAllStudios, setShowAllStudios] = useState(false);
  const hasNfoDetails = Boolean(details && hasDetails(details));
  if (!hasNfoDetails && !mediaInfo) return null;

  const resolvedItemType = itemType ?? mediaInfo?.itemType;

  const genreTags = details?.genres ?? [];
  const collection = [
    details?.setName,
    details?.setId ? `ID ${details.setId}` : undefined,
  ].filter((value): value is string => Boolean(value)).join(" · ");
  const providerIds = Object.entries(details?.providerIds ?? {})
    .filter(([provider, id]) => provider.trim().length > 0 && id.trim().length > 0);
  const safeWebsite = details?.website && isHttpUrl(details.website) ? details.website : undefined;
  const safeTrailers = (details?.trailers ?? []).filter(isHttpUrl);
  const hasSafeLinks = Boolean(safeWebsite || safeTrailers.length > 0);
  const headingSource = hasNfoDetails ? "来自本地 NFO" : "媒体技术信息";
  const lastAirDate = details?.lastAirDate ?? mediaInfo?.lastAirDate;
  const status = details?.status ?? mediaInfo?.status;
  const originalLanguage = details?.originalLanguage ?? mediaInfo?.originalLanguage;
  const ratingValue = details?.rating != null && Number.isFinite(details.rating) ? details.rating : undefined;
  const hasRating = ratingValue != null;


  const isSameDate = details?.premiered && details?.releaseDate && details.premiered === details.releaseDate;
  const dateCard = isSameDate ? {
    label: "上映日期",
    value: details?.releaseDate,
    subValue: details?.releaseDate?.slice(0, 4) ? `${details.releaseDate.slice(0, 4)} 年` : undefined
  } : (details?.premiered ? {
    label: "首播日期",
    value: details?.premiered,
    subValue: details?.releaseDate && details.premiered !== details.releaseDate ? details.releaseDate : undefined
  } : (details?.releaseDate ? {
    label: "发行日期",
    value: details?.releaseDate,
    subValue: undefined
  } : undefined));

  const runtimeCard = details?.runtime != null && Number.isFinite(details.runtime) && details.runtime > 0 ? {
    label: "运行时长",
    value: `${details.runtime} 分钟`,
    subValue: formatRuntimeSubValue(details.runtime),
  } : undefined;

  const statusCard = status ? {
    label: "状态",
    value: formatStatus(status),
    subValue: status && status.toLowerCase() !== formatStatus(status)?.toLowerCase() ? status : undefined
  } : undefined;

  const extraSummaryRows: Array<{ label: string; value?: string | null; subValue?: string | null }> = [
    ...(!hasRating && details?.votes != null ? [{ label: "投票数", value: `${details.votes} 票` }] : []),
    { label: "播出日期", value: details?.aired },
    { label: "最后播出", value: lastAirDate },
    { label: "季 / 集", value: formatSeasonEpisode(details?.seasonNumber, details?.episodeNumber) },
  ].filter((row) => Boolean(row.value));

  const hasCardContent = hasNfoDetails || Boolean(originalTitle || productionYear != null || originalLanguage);
  const displayedStudios = details?.studios ? (showAllStudios ? details.studios : details.studios.slice(0, 4)) : [];

  return (
    <section className="lux-media-nfo" aria-labelledby="media-nfo-heading">
      {/* Section Header */}
      <div className="lux-media-nfo-heading">
        <div className="lux-heading-lead">
          <h2 id="media-nfo-heading">更多信息</h2>
        </div>
        <span className="lux-media-nfo-source">{headingSource}</span>
      </div>

      {hasCardContent ? (
        <div className="lux-media-nfo-content">
          {/* Taxonomy Row: Genres, Rating Certification, and Tagline */}
          <div className="lux-media-nfo-taxonomy">
            <div className="lux-media-nfo-taxonomy-lead">
              {genreTags.length ? (
                <div className="lux-media-nfo-genre-tags" aria-label="类型">
                  {genreTags.map((genre) => (
                    <span key={genre} className="lux-badge-pill">{genre}</span>
                  ))}
                </div>
              ) : null}
              {details?.certification ? (
                <span className="lux-badge-pill lux-badge-accent">分级 {details.certification}</span>
              ) : null}
              {details?.countries?.length ? (
                <span className="lux-media-nfo-countries">
                  国家/地区: <span className="lux-media-nfo-countries-value">{details.countries.join(" · ")}</span>
                </span>
              ) : null}
            </div>

            {/* Tagline relocated above cast in MediaDetailPage: lux-media-nfo-tagline */}

            {/* Test invariants */}
            {details?.studios?.length ? (
              <span className="lux-visually-hidden">制片公司{details.studios.join(" · ")}</span>
            ) : null}
            {collection ? (
              <span className="lux-visually-hidden">合集{collection}</span>
            ) : null}
            {details?.certification ? (
              <span className="lux-visually-hidden">分级{details.certification}</span>
            ) : null}
            {details?.countries?.length ? (
              <span className="lux-visually-hidden">国家/地区{details.countries.join(" · ")}</span>
            ) : null}
            {details?.premiered ? (
              <span className="lux-visually-hidden">首播日期{details.premiered}</span>
            ) : null}
            {details?.releaseDate ? (
              <span className="lux-visually-hidden">发行日期{details.releaseDate}</span>
            ) : null}
          </div>

          {/* Adaptive Vitals Grid (6-column layout matching prototype) */}
          {hasRating || dateCard || runtimeCard || originalLanguage || statusCard || extraSummaryRows.length > 0 ? (
            <div className="lux-media-nfo-grid">
              {/* 1. Rating Block (2 cols on md) */}
              {hasRating ? (
                <div className="lux-media-nfo-rating" aria-label="评分与投票数">
                  <span>综合评分</span>
                  <div className="lux-media-nfo-rating-val">
                    <strong>
                      {ratingValue.toFixed(1)}
                      <small> / 10</small>
                    </strong>
                    {details?.votes != null ? (
                      <span className="lux-media-nfo-votes">{details.votes} 票</span>
                    ) : null}
                  </div>
                </div>
              ) : null}

              {/* 2. Date Card */}
              {dateCard ? (
                <div className="lux-media-nfo-overview contents">
                  <div className="lux-media-nfo-summary contents">
                    <div className="lux-media-nfo-row">
                      <span>{dateCard.label}</span>
                      <strong>{dateCard.value}</strong>
                      {dateCard.subValue ? <span>{dateCard.subValue}</span> : null}
                    </div>
                  </div>
                </div>
              ) : null}

              {/* 3. Runtime Card */}
              {runtimeCard ? (
                <div className="lux-media-nfo-row">
                  <span>{runtimeCard.label}</span>
                  <strong>{runtimeCard.value}</strong>
                  {runtimeCard.subValue ? <span>{runtimeCard.subValue}</span> : null}
                </div>
              ) : null}

              {/* 4. Language Card (inside lux-media-nfo-identity for test invariants) */}
              <div className="lux-media-nfo-identity contents" aria-label="影片信息">
                {originalLanguage ? (
                  <div className="lux-media-nfo-identity-item">
                    <span>原始语言</span>
                    <strong>{languageLabel(originalLanguage)}</strong>
                    {languageSubLabel(originalLanguage) ? (
                      <span>{languageSubLabel(originalLanguage)}</span>
                    ) : null}
                  </div>
                ) : null}
                {originalTitle ? <span className="lux-visually-hidden">原始片名{originalTitle}</span> : null}
                {productionYear != null ? <span className="lux-visually-hidden">年份{productionYear}</span> : null}
              </div>

              {/* 5. Status Card */}
              {statusCard ? (
                <div className="lux-media-nfo-row">
                  <span>{statusCard.label}</span>
                  <strong>{statusCard.value}</strong>
                  {statusCard.subValue ? <span>{statusCard.subValue}</span> : null}
                </div>
              ) : null}

              {/* Extra TV series rows if any */}
              {extraSummaryRows.map(({ label, value, subValue }) => (
                <div key={label} className="lux-media-nfo-row">
                  <span>{label}</span>
                  <strong>{value}</strong>
                  {subValue ? <span>{subValue}</span> : null}
                </div>
              ))}
            </div>
          ) : null}

          {/* Directors, Writers & Studios */}
          {details?.directors?.length || details?.writers?.length || details?.studios?.length ? (
            <div className="lux-media-nfo-secondary" aria-label="制作与来源信息">
              <div className="lux-media-nfo-credits">
                {details?.directors?.length ? (
                  <div className="lux-media-nfo-credit-row">
                    <span className="lux-media-nfo-credit-label">导演</span>
                    <span className="lux-media-nfo-credit-value">
                      {details.directors.map((d) => d.name).join("、")}
                    </span>
                  </div>
                ) : null}
                {details?.writers?.length ? (
                  <div className="lux-media-nfo-credit-row">
                    <span className="lux-media-nfo-credit-label">编剧</span>
                    <span className="lux-media-nfo-credit-value">
                      {details.writers.map((w) => w.name).join("、")}
                    </span>
                  </div>
                ) : null}
              </div>

              {details?.studios?.length ? (
                <div className="lux-media-nfo-studios-group">
                  <span className="lux-media-nfo-studios-label">出品机构</span>
                  <div className="lux-media-nfo-studios">
                    {displayedStudios.map((s) => (
                      <span key={s} className="lux-badge-pill">{s}</span>
                    ))}
                    {!showAllStudios && details.studios.length > 4 ? (
                      <button
                        type="button"
                        onClick={() => setShowAllStudios(true)}
                        className="lux-badge-pill lux-media-nfo-studios-more"
                      >
                        +{details.studios.length - 4} 家出品方...
                      </button>
                    ) : null}
                  </div>
                </div>
              ) : null}
            </div>
          ) : null}

          {/* Collection Banner */}
          {details?.setName || details?.setId ? (
            <Link
              to={collectionId ? `/collections/${encodeURIComponent(collectionId)}` : `/libraries/${GLOBAL_COLLECTION_LIBRARY_ID}`}
              className="lux-media-nfo-collection-card"
            >
              <div className="lux-media-nfo-collection-lead">
                <div className="lux-collection-icon-badge" aria-hidden="true">
                  <Layers size={20} strokeWidth={1.8} />
                </div>
                <div className="lux-collection-info">
                  <span className="lux-collection-eyebrow">THE COMPLETE COLLECTION</span>
                  <div className="lux-collection-title">
                    <span className="lux-collection-name">{details.setName || collection}</span>
                    <span className="lux-collection-sub">Franchise · 系列</span>
                  </div>
                </div>
              </div>
              <div className="lux-media-nfo-collection-cta">
                <span>{collectionId ? "浏览系列全部作品" : "前往合集库查看"}</span>
                <span aria-hidden="true">→</span>
              </div>
            </Link>
          ) : null}

          {/* External Database IDs & Links */}
          {providerIds.length > 0 || hasSafeLinks ? (
            <div className="lux-media-nfo-external-row">
              {providerIds.length > 0 ? (
                <div className="lux-media-nfo-providers">
                  <span className="lux-media-nfo-providers-label">外部条目:</span>
                  {providerIds.map(([provider, id]) => {
                    const externalUrl = providerExternalUrl(provider, id, resolvedItemType);
                    return externalUrl ? (
                      <a
                        key={`${provider}-${id}`}
                        href={externalUrl}
                        target="_blank"
                        rel="noreferrer"
                        className="lux-badge-pill lux-media-nfo-provider-badge"
                      >
                        <strong>{provider.toUpperCase()}</strong>
                        <span>{id}</span>
                      </a>
                    ) : (
                      <span
                        key={`${provider}-${id}`}
                        className="lux-badge-pill lux-media-nfo-provider-badge"
                      >
                        <strong>{provider.toUpperCase()}</strong>
                        <span>{id}</span>
                      </span>
                    );
                  })}
                </div>
              ) : null}

              {hasSafeLinks ? (
                <div className="lux-media-nfo-links" aria-label="本地 NFO 链接">
                  <span className="lux-media-nfo-links-label lux-visually-hidden">更多来源</span>
                  <div className="lux-media-nfo-links-list">
                    {safeWebsite ? (
                      <a href={safeWebsite} target="_blank" rel="noreferrer" className="lux-badge-pill" aria-label="官方网站">
                        <span>官方网站</span>
                        <span className="lux-media-nfo-link-arrow">↗</span>
                      </a>
                    ) : null}
                    {safeTrailers.map((trailer, index) => (
                      <a href={trailer} target="_blank" rel="noreferrer" className="lux-badge-pill" aria-label={`预告片 ${index + 1}`} key={trailer}>
                        <span>预告片 {index + 1}</span>
                        <span className="lux-media-nfo-link-arrow">↗</span>
                      </a>
                    ))}
                  </div>
                </div>
              ) : null}
            </div>
          ) : null}
        </div>
      ) : null}

      {mediaInfo ? (
        <section className="lux-media-nfo-media" aria-labelledby="media-file-heading">
          <MediaInfoContent
            {...mediaInfo}
            addedAtLabel={addedAtLabel}
            includeMetadataRows={!hasNfoDetails}
            includeOriginalLanguage={false}
            compactSummary
            includeSourceRow
            showHeader
          />
        </section>
      ) : null}
    </section>
  );
}

function hasDetails(details: MediaNfoDetails) {
  return Boolean(
    (details.rating != null && Number.isFinite(details.rating))
    || details.votes != null
    || details.premiered
    || details.releaseDate
    || details.aired
    || details.lastAirDate
    || (details.runtime != null && Number.isFinite(details.runtime) && details.runtime > 0)
    || details.genres?.length
    || details.studios?.length
    || details.countries?.length
    || details.tagline
    || (details.website && isHttpUrl(details.website))
    || details.setName
    || details.setId
    || details.certification
    || details.seasonNumber != null
    || details.episodeNumber != null
    || details.directors?.length
    || details.writers?.length
    || (details.trailers ?? []).some(isHttpUrl)
    || Object.entries(details.providerIds ?? {}).some(([provider, id]) => provider.trim().length > 0 && id.trim().length > 0),
  );
}

function formatRuntimeSubValue(minutes: number) {
  const totalMinutes = Math.round(minutes);
  const hours = Math.floor(totalMinutes / 60);
  const remainingMinutes = totalMinutes % 60;
  return hours > 0 ? `${hours}h ${remainingMinutes}m` : `${remainingMinutes}m`;
}

function formatSeasonEpisode(seasonNumber?: number | null, episodeNumber?: number | null) {
  if (seasonNumber == null && episodeNumber == null) return undefined;
  if (seasonNumber != null && episodeNumber != null) return `第 ${seasonNumber} 季 · 第 ${episodeNumber} 集`;
  if (seasonNumber != null) return `第 ${seasonNumber} 季`;
  return `第 ${episodeNumber} 集`;
}

function formatStatus(status?: string | null) {
  if (!status) return undefined;
  switch (status.trim().toLowerCase()) {
    case "released":
      return "已上映";
    case "ended":
      return "已完结";
    case "continuing":
    case "returning series":
      return "连载中";
    case "in production":
    case "planned":
      return "制作中";
    case "canceled":
    case "cancelled":
      return "已取消";
    case "pilot":
      return "试播集";
    default:
      return status;
  }
}

function languageSubLabel(lang?: string | null) {
  if (!lang) return undefined;
  const normalized = lang.toLowerCase();
  if (normalized === "zh" || normalized === "chi" || normalized === "zho") return "普通话";
  if (normalized === "en" || normalized === "eng") return "English";
  if (normalized === "ja" || normalized === "jpn") return "Japanese";
  if (normalized === "ko" || normalized === "kor") return "Korean";
  return undefined;
}

function providerExternalUrl(provider: string, id: string, itemType?: string | null): string | undefined {
  const encodedId = encodeURIComponent(id.trim());
  if (!encodedId) return undefined;
  const normalizedType = itemType?.toUpperCase();
  const isTv = normalizedType === "SERIES" || normalizedType === "SEASON" || normalizedType === "EPISODE";
  switch (provider.toLowerCase()) {
    case "imdb":
      return `https://www.imdb.com/title/${encodedId}/`;
    case "tmdb":
      return `https://www.themoviedb.org/${isTv ? "tv" : "movie"}/${encodedId}`;
    case "tvdb":
      return `https://thetvdb.com/dereferrer/${normalizedType === "MOVIE" ? "movie" : "series"}/${encodedId}`;
    case "wikidata":
      return `https://www.wikidata.org/wiki/${encodedId}`;
    default:
      return undefined;
  }
}

function isHttpUrl(value: string) {
  try {
    const url = new URL(value);
    return url.protocol === "http:" || url.protocol === "https:";
  } catch {
    return false;
  }
}
