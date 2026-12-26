import "../library/libraries-and-favorites.css";
import "./watch-history.css";
import { useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Check, Clock, Play } from "lucide-react";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { MediaItem } from "../../lib/api/types";
import { BrowsePageHeader } from "../../components/layout/BrowsePageHeader";
import { LuxButton } from "../../components/ui";
import { MediaPlaceholder, imageUrl, remainingRuntimeLabel } from "../../lib/media/display";
import { useImageVariants } from "../../lib/media/image-variants";
import {
  groupWatchHistoryByDay,
  watchHistoryClockLabel,
  watchHistoryProgressLabel,
  watchHistoryProgressPercent,
  watchHistorySubtitle,
  watchHistoryTimeLabel,
  watchHistoryTitle,
} from "./watch-history-format";

const HISTORY_PAGE_SIZE = 24;
const SKELETON_CARD_COUNT = 6;

export function WatchHistoryPage() {
  const queryClient = useQueryClient();
  const [page, setPage] = useState(1);
  const history = useQuery({
    queryKey: [...queryKeys.watchHistory, page],
    queryFn: () => api.watchHistory(page),
  });

  const dataTotal = history.data?.total ?? 0;
  const dataPageSize = Math.max(1, history.data?.pageSize ?? HISTORY_PAGE_SIZE);
  const dataTotalPages = Math.max(1, Math.ceil(dataTotal / dataPageSize));
  const isOutOfRangePage = Boolean(history.data)
    && (history.data?.items?.length ?? 0) === 0
    && page > dataTotalPages;

  useEffect(() => {
    if (isOutOfRangePage) {
      void queryClient.invalidateQueries({ queryKey: [...queryKeys.watchHistory, dataTotalPages] });
      setPage(dataTotalPages);
    }
  }, [dataTotalPages, isOutOfRangePage, queryClient]);

  if (history.isPending) return <WatchHistoryLoadingState />;
  if (history.error && !history.data) {
    return (
      <section className="lux-page lux-page-narrow">
        <BrowsePageHeader title="观看历史" />
        <div className="lux-browse-empty-stage" role="alert">
          <div className="lux-browse-empty-icon" aria-hidden="true"><Clock size={24} /></div>
          <h2>观看历史加载失败</h2>
          <p>{history.error.message}</p>
          <LuxButton tone="secondary" type="button" onClick={() => void history.refetch()}>重试</LuxButton>
        </div>
      </section>
    );
  }
  if (!history.data || isOutOfRangePage) return <WatchHistoryLoadingState />;

  const items = history.data.items ?? [];
  const total = dataTotal;
  const pageSize = dataPageSize;
  const currentPage = Math.min(history.data.page ?? page, dataTotalPages);
  const totalPages = dataTotalPages;
  const hasPrevious = currentPage > 1;
  const hasNext = history.data.hasNext ?? currentPage * pageSize < total;
  const groups = groupWatchHistoryByDay(items);

  function goToPage(nextPage: number) {
    setPage(nextPage);
    if (typeof window !== "undefined" && window.scrollY > 0 && typeof window.scrollTo === "function") {
      window.scrollTo({ top: 0, behavior: "smooth" });
    }
  }

  return (
    <section className="lux-page lux-page-narrow">
      <BrowsePageHeader
        title="观看历史"
        meta={total > 0 ? `共 ${total} 项` : undefined}
        actions={totalPages > 1 ? (
          <div className="lux-browse-pager" aria-label="观看历史顶部翻页">
            <span>第 {currentPage} / {totalPages} 页</span>
            <button
              type="button"
              className="lux-browse-pill"
              disabled={!hasPrevious}
              onClick={() => goToPage(Math.max(1, currentPage - 1))}
            >
              上一页
            </button>
            <button
              type="button"
              className="lux-browse-pill"
              disabled={!hasNext}
              onClick={() => goToPage(currentPage + 1)}
            >
              下一页
            </button>
          </div>
        ) : undefined}
      />
      {history.error ? (
        <div className="lux-browse-inline-alert" role="alert">
          <span>观看历史刷新失败：{history.error.message}</span>
          <LuxButton tone="secondary" size="compact" type="button" onClick={() => void history.refetch()}>重试</LuxButton>
        </div>
      ) : null}
      {groups.length ? (
        <div className="lux-history-groups">
          {groups.map((group) => {
            const headingId = `lux-history-day-${group.key}`;
            return (
              <section className="lux-history-group" key={group.key} aria-labelledby={headingId}>
                <header className="lux-history-day-header">
                  <h2 className="lux-history-day-title" id={headingId}>{group.label}</h2>
                  <span className="lux-history-day-count">{group.items.length} 项</span>
                  <span className="lux-history-day-rule" aria-hidden="true" />
                </header>
                <ol className="lux-history-grid">
                  {group.items.map((item) => (
                    <WatchHistoryCard item={item} key={`${item.id}-${item.userData?.lastPlayedAt ?? 0}`} />
                  ))}
                </ol>
              </section>
            );
          })}
        </div>
      ) : (
        <div className="lux-browse-empty-stage">
          <div className="lux-browse-empty-icon" aria-hidden="true"><Clock size={24} /></div>
          <h2>还没有观看记录。</h2>
          <p>播放过的电影与剧集会自动按观看日期整理在这里，方便随时续播。</p>
          <Link className="lux-browse-empty-cta" to="/libraries">去媒体库看看</Link>
        </div>
      )}
      {total > 0 ? (
        <nav className="lux-history-pagination" aria-label="观看历史分页">
          <span>第 {currentPage} / {totalPages} 页 · 共 {total} 项</span>
          <div className="lux-history-pagination-actions">
            <button
              type="button"
              className="lux-browse-pill"
              disabled={!hasPrevious}
              onClick={() => goToPage(Math.max(1, currentPage - 1))}
            >
              上一页
            </button>
            <button
              type="button"
              className="lux-browse-pill"
              disabled={!hasNext}
              onClick={() => goToPage(currentPage + 1)}
            >
              下一页
            </button>
          </div>
        </nav>
      ) : null}
    </section>
  );
}

function WatchHistoryCard({ item }: { item: MediaItem }) {
  const { enabled } = useImageVariants();
  const image = imageUrl(item, "fanart", enabled ? 720 : undefined)
    ?? imageUrl(item, "thumb", enabled ? 720 : undefined)
    ?? imageUrl(item, "poster", enabled ? 360 : undefined);
  const [failedImageUrl, setFailedImageUrl] = useState<string | null>(null);
  const showImage = Boolean(image) && failedImageUrl !== image;
  const detailHref = `/items/${item.id}`;
  const title = watchHistoryTitle(item);
  const subtitle = watchHistorySubtitle(item);
  const watchedAt = watchHistoryTimeLabel(item.userData?.lastPlayedAt);
  const clockLabel = watchHistoryClockLabel(item.userData?.lastPlayedAt);
  const isFinished = Boolean(item.userData?.isPlayed);
  const progress = watchHistoryProgressPercent(item);
  const progressLabel = watchHistoryProgressLabel(item);
  const remaining = !isFinished && progress > 0 ? remainingRuntimeLabel(item) : undefined;
  const resumeLabel = isFinished ? "重新播放" : "继续播放";
  const secondaryMeta = [subtitle, remaining ? `剩余 ${remaining}` : undefined].filter(Boolean).join(" · ");

  return (
    <li className="lux-history-card">
      <div className={`lux-history-poster-shell${showImage ? "" : " is-placeholder"}`}>
        <Link className="lux-history-art" to={detailHref} aria-label={`查看 ${title} 详情`}>
          {showImage ? (
            <img
              src={image}
              alt=""
              loading="lazy"
              decoding="async"
              onError={() => setFailedImageUrl(image ?? null)}
            />
          ) : <MediaPlaceholder item={item} />}
        </Link>
        {!isFinished && progress > 0 ? (
          <span className="lux-progress lux-history-progress" aria-hidden="true">
            <span style={{ width: `${progress}%` }} />
          </span>
        ) : null}
      </div>
      <div className="lux-history-copy">
        <div className="lux-history-kicker">
          {clockLabel ? (
            <time className="lux-history-time" title={watchedAt}>{clockLabel}</time>
          ) : null}
          {progressLabel ? (
            <span className={`lux-history-status ${isFinished ? "is-done" : "is-watching"}`}>
              {isFinished ? <Check size={11} strokeWidth={2.75} aria-hidden="true" /> : null}
              {progressLabel}
            </span>
          ) : null}
        </div>
        <Link className="lux-history-title" to={detailHref} title={title}>{title}</Link>
        {secondaryMeta ? (
          <div className="lux-history-meta" title={secondaryMeta}>{secondaryMeta}</div>
        ) : null}
      </div>
      <Link
        className="lux-history-resume"
        to={`/watch/${item.id}`}
        aria-label={`${resumeLabel} ${title}`}
      >
        <Play size={13} fill="currentColor" aria-hidden="true" />
        <span>{resumeLabel}</span>
      </Link>
    </li>
  );
}

function WatchHistoryLoadingState() {
  return (
    <section className="lux-page lux-page-narrow" aria-busy="true">
      <BrowsePageHeader title="观看历史" />
      <p className="lux-sr-only" role="status">正在加载观看历史…</p>
      <div className="lux-history-groups" aria-hidden="true">
        <div className="lux-history-group">
          <div className="lux-history-day-header">
            <span className="lux-skeleton-line lux-history-skeleton-day" />
            <span className="lux-history-day-rule" />
          </div>
          <div className="lux-history-grid lux-history-skeleton-grid">
            {Array.from({ length: SKELETON_CARD_COUNT }, (_, index) => (
              <div className="lux-history-skeleton-card" key={index}>
                <div className="lux-skeleton-block lux-history-skeleton-poster" />
                <div className="lux-history-skeleton-copy">
                  <div className="lux-skeleton-line lux-history-skeleton-title" />
                  <div className="lux-skeleton-line lux-history-skeleton-sub" />
                </div>
              </div>
            ))}
          </div>
        </div>
      </div>
    </section>
  );
}
