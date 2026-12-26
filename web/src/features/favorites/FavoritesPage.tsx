import "../library/libraries-and-favorites.css";
import { useCallback, useEffect, useMemo, useState } from "react";
import { Link } from "react-router-dom";
import { useInfiniteQuery, useQueryClient } from "@tanstack/react-query";
import { Heart, Loader2 } from "lucide-react";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type { MediaItem } from "../../lib/api/types";
import { BrowsePageHeader } from "../../components/layout/BrowsePageHeader";
import { MediaCard, mediaTitle } from "../home/media";
import { LibraryGrid } from "../library/LibraryGrid";
import { LuxButton } from "../../components/ui";

type FavoriteTypeFilter = "ALL" | "MOVIE" | "SERIES" | "OTHER";
type FavoriteSortBy = "recent" | "rating" | "year";

function favoriteTypeGroup(item: MediaItem): Exclude<FavoriteTypeFilter, "ALL"> {
  if (item.itemType === "MOVIE") return "MOVIE";
  if (item.itemType === "SERIES") return "SERIES";
  return "OTHER";
}

export function FavoritesPage() {
  const queryClient = useQueryClient();
  const [typeFilter, setTypeFilter] = useState<FavoriteTypeFilter>("ALL");
  const [sortBy, setSortBy] = useState<FavoriteSortBy>("recent");
  const [removedIds, setRemovedIds] = useState<ReadonlySet<string>>(() => new Set());
  const [pendingUnfavIds, setPendingUnfavIds] = useState<ReadonlySet<string>>(() => new Set());
  const [notice, setNotice] = useState<{ kind: "status" | "error"; message: string } | null>(null);

  const favorites = useInfiniteQuery({
    queryKey: [...queryKeys.favorites, "infinite"],
    initialPageParam: 1,
    queryFn: ({ pageParam }) => api.favorites(pageParam),
    getNextPageParam: (lastPage, allPages) => {
      const loadedCount = allPages.reduce((sum, page) => sum + (page.items?.length ?? 0), 0);
      const total = lastPage.total ?? loadedCount;
      const currentPage = lastPage.page ?? allPages.length;
      if (lastPage.hasNext === true) return currentPage + 1;
      if (lastPage.hasNext === false) return undefined;
      if (loadedCount < total && (lastPage.items?.length ?? 0) > 0) return currentPage + 1;
      return undefined;
    },
  });

  const loadedServerIds = useMemo(() => {
    const ids = new Set<string>();
    for (const page of favorites.data?.pages ?? []) {
      for (const item of page.items ?? []) {
        ids.add(item.id);
      }
    }
    return ids;
  }, [favorites.data?.pages]);

  useEffect(() => {
    setRemovedIds((current) => {
      if (current.size === 0) return current;
      let changed = false;
      const next = new Set<string>();
      for (const id of current) {
        if (pendingUnfavIds.has(id) || loadedServerIds.has(id)) {
          next.add(id);
        } else {
          changed = true;
        }
      }
      return changed ? next : current;
    });
  }, [loadedServerIds, pendingUnfavIds]);

  const allLoadedItems = useMemo(() => {
    const seen = new Set<string>();
    const items: MediaItem[] = [];
    for (const page of favorites.data?.pages ?? []) {
      for (const item of page.items ?? []) {
        if (seen.has(item.id) || removedIds.has(item.id)) continue;
        seen.add(item.id);
        items.push(item);
      }
    }
    return items;
  }, [favorites.data?.pages, removedIds]);

  const removedPresentCount = useMemo(() => {
    let count = 0;
    for (const id of removedIds) {
      if (loadedServerIds.has(id)) count += 1;
    }
    return count;
  }, [loadedServerIds, removedIds]);

  const rawTotal = favorites.data?.pages[0]?.total ?? allLoadedItems.length;
  const effectiveTotal = Math.max(allLoadedItems.length, rawTotal - removedPresentCount);

  const filterTabs = useMemo(() => {
    const counts: Record<Exclude<FavoriteTypeFilter, "ALL">, number> = {
      MOVIE: 0,
      SERIES: 0,
      OTHER: 0,
    };
    for (const item of allLoadedItems) {
      counts[favoriteTypeGroup(item)] += 1;
    }
    const nonEmpty = (["MOVIE", "SERIES", "OTHER"] as const).filter((key) => counts[key] > 0);
    if (nonEmpty.length < 2) return [];
    const labels: Record<Exclude<FavoriteTypeFilter, "ALL">, string> = {
      MOVIE: "电影",
      SERIES: "剧集",
      OTHER: "其他",
    };
    return [
      { key: "ALL" as const, label: "全部", count: allLoadedItems.length },
      ...nonEmpty.map((key) => ({ key, label: labels[key], count: counts[key] })),
    ];
  }, [allLoadedItems]);

  const activeTypeFilter: FavoriteTypeFilter = filterTabs.some((tab) => tab.key === typeFilter) ? typeFilter : "ALL";

  const visibleItems = useMemo(() => {
    const filtered = activeTypeFilter === "ALL"
      ? allLoadedItems
      : allLoadedItems.filter((item) => favoriteTypeGroup(item) === activeTypeFilter);
    if (sortBy === "recent") return filtered;
    const copy = [...filtered];
    if (sortBy === "rating") {
      copy.sort((a, b) => (b.rating ?? -1) - (a.rating ?? -1));
    } else if (sortBy === "year") {
      copy.sort((a, b) => (b.productionYear ?? -1) - (a.productionYear ?? -1));
    }
    return copy;
  }, [activeTypeFilter, allLoadedItems, sortBy]);

  const handleUnfavorite = useCallback(async (item: MediaItem) => {
    const title = mediaTitle(item);
    setNotice(null);
    setPendingUnfavIds((current) => {
      const next = new Set(current);
      next.add(item.id);
      return next;
    });
    setRemovedIds((current) => {
      const next = new Set(current);
      next.add(item.id);
      return next;
    });
    try {
      await api.setFavorite(item.id, false);
      setNotice({ kind: "status", message: `已将「${title}」移出收藏` });
      void queryClient.invalidateQueries({ queryKey: queryKeys.favorites });
      void queryClient.invalidateQueries({ queryKey: queryKeys.item(item.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.playback(item.id) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryRoot });
    } catch (cause) {
      setRemovedIds((current) => {
        const next = new Set(current);
        next.delete(item.id);
        return next;
      });
      setNotice({
        kind: "error",
        message: cause instanceof Error ? `取消收藏失败：${cause.message}` : "取消收藏失败，请重试。",
      });
    } finally {
      setPendingUnfavIds((current) => {
        const next = new Set(current);
        next.delete(item.id);
        return next;
      });
    }
  }, [queryClient]);

  useEffect(() => {
    if (
      allLoadedItems.length === 0
      && favorites.hasNextPage
      && pendingUnfavIds.size === 0
      && !favorites.isFetching
      && !favorites.isFetchingNextPage
      && !favorites.isFetchNextPageError
    ) {
      void favorites.fetchNextPage();
    }
  }, [
    allLoadedItems.length,
    favorites.fetchNextPage,
    favorites.hasNextPage,
    favorites.isFetchNextPageError,
    favorites.isFetching,
    favorites.isFetchingNextPage,
    pendingUnfavIds.size,
  ]);

  if (favorites.isPending) return <FavoritesLoadingSkeleton />;
  if (favorites.error && !favorites.data) {
    return (
      <section className="lux-page lux-page-narrow">
        <BrowsePageHeader title="我的收藏" />
        <div className="lux-browse-empty-stage" role="alert">
          <div className="lux-browse-empty-icon is-favorite" aria-hidden="true"><Heart size={24} /></div>
          <h2>收藏加载失败</h2>
          <p>{favorites.error.message}</p>
          <LuxButton tone="secondary" type="button" onClick={() => void favorites.refetch()}>重试</LuxButton>
        </div>
      </section>
    );
  }

  const remainingCount = Math.max(0, effectiveTotal - allLoadedItems.length);
  const hasMoreFavorites = Boolean(favorites.hasNextPage) || favorites.isFetchNextPageError;
  const showControls = filterTabs.length > 0 || allLoadedItems.length >= 2;
  const showFooter = allLoadedItems.length > 0 || hasMoreFavorites;
  const isWaitingNextFavoritesPage = allLoadedItems.length === 0
    && (favorites.isFetchingNextPage || (Boolean(favorites.hasNextPage) && (favorites.isFetching || pendingUnfavIds.size > 0)));

  return (
    <section className="lux-page lux-page-narrow lux-favorites-page">
      <BrowsePageHeader
        title="我的收藏"
        meta={effectiveTotal > 0 ? `共 ${effectiveTotal} 项` : undefined}
        actions={showControls ? (
          <div className="lux-favorites-controls">
            {filterTabs.length > 0 ? (
              <div className="lux-browse-filter-pills" role="group" aria-label="按类型筛选已加载收藏">
                {filterTabs.map((tab) => (
                  <button
                    key={tab.key}
                    type="button"
                    className={`lux-browse-filter-pill${activeTypeFilter === tab.key ? " is-active" : ""}`}
                    aria-pressed={activeTypeFilter === tab.key}
                    data-favorites-type-filter={tab.key}
                    onClick={() => setTypeFilter(tab.key)}
                  >
                    <span>{tab.label}</span>
                    <span className="lux-browse-filter-count">{tab.count}</span>
                  </button>
                ))}
              </div>
            ) : null}
            {allLoadedItems.length >= 2 ? (
              <select
                className="lux-favorites-sort-select"
                aria-label="收藏排序方式"
                data-favorites-sort
                value={sortBy}
                onChange={(event) => setSortBy(event.target.value as FavoriteSortBy)}
              >
                <option value="recent">默认收藏顺序</option>
                <option value="rating">评分最高</option>
                <option value="year">最新上映</option>
              </select>
            ) : null}
          </div>
        ) : undefined}
      />

      {notice ? (
        <p
          className={`lux-favorites-feedback${notice.kind === "error" ? " is-error" : ""}`}
          role={notice.kind === "error" ? "alert" : "status"}
        >
          {notice.message}
        </p>
      ) : null}

      {allLoadedItems.length === 0 && !hasMoreFavorites ? (
        <div className="lux-browse-empty-stage">
          <div className="lux-browse-empty-icon is-favorite" aria-hidden="true"><Heart size={24} /></div>
          <h2>还没有收藏内容</h2>
          <p>在电影、剧集或合集详情页点击「收藏」，把想重温的作品收纳到这里。</p>
          <Link className="lux-browse-empty-cta" to="/libraries">去媒体库逛逛</Link>
        </div>
      ) : allLoadedItems.length === 0 ? (
        <div className="lux-browse-empty-stage" role="status">
          <div className="lux-browse-empty-icon is-favorite" aria-hidden="true">
            {isWaitingNextFavoritesPage
              ? <Loader2 size={24} className="lux-favorites-spinner" />
              : <Heart size={24} />}
          </div>
          <h2>{isWaitingNextFavoritesPage ? "正在加载剩余收藏…" : "当前页的收藏已全部移出"}</h2>
          <p>
            {remainingCount > 0
              ? `还有 ${remainingCount} 项收藏未加载，可继续加载下一页。`
              : "还有更多收藏项可加载。"}
          </p>
        </div>
      ) : visibleItems.length === 0 ? (
        <div className="lux-browse-empty-stage">
          <div className="lux-browse-empty-icon is-favorite" aria-hidden="true"><Heart size={24} /></div>
          <h2>当前筛选下没有收藏项</h2>
          <p>可以切回「全部」，或继续加载更多收藏内容。</p>
          <button
            type="button"
            className="lux-browse-empty-cta"
            onClick={() => setTypeFilter("ALL")}
          >
            查看全部已加载收藏
          </button>
        </div>
      ) : (
        <LibraryGrid
          items={visibleItems}
          renderItem={(item) => (
            <MediaCard
              item={item}
              key={item.id}
              artOverlay={(
                <button
                  type="button"
                  className="lux-favorite-card-toggle"
                  data-unfavorite-item={item.id}
                  aria-label={`取消收藏 ${mediaTitle(item)}`}
                  title="取消收藏"
                  disabled={pendingUnfavIds.has(item.id)}
                  onClick={(event) => {
                    event.preventDefault();
                    event.stopPropagation();
                    void handleUnfavorite(item);
                  }}
                >
                  <Heart size={14} fill="currentColor" aria-hidden="true" />
                </button>
              )}
            />
          )}
        />
      )}

      {showFooter ? (
        <div className="lux-favorites-footer">
          {favorites.isFetchNextPageError ? (
            <p className="lux-favorites-feedback is-error" role="alert">
              加载更多收藏失败：{favorites.error?.message || "请稍后重试"}{" "}
              <LuxButton tone="secondary" size="compact" type="button" onClick={() => void favorites.fetchNextPage()}>
                重试
              </LuxButton>
            </p>
          ) : null}
          {favorites.hasNextPage ? (
            <>
              <button
                type="button"
                className="lux-favorites-load-more"
                data-favorites-load-more
                disabled={favorites.isFetchingNextPage}
                onClick={() => void favorites.fetchNextPage()}
              >
                {favorites.isFetchingNextPage ? (
                  <><Loader2 size={15} className="lux-favorites-spinner" aria-hidden="true" />正在加载更多…</>
                ) : (
                  <>加载更多收藏{remainingCount > 0 ? `（剩余 ${remainingCount} 项）` : ""}</>
                )}
              </button>
              <span className="lux-favorites-footer-hint">
                已加载 {allLoadedItems.length} / {effectiveTotal}
              </span>
            </>
          ) : effectiveTotal > 0 ? (
            <span className="lux-favorites-footer-hint">
              已展示全部 {effectiveTotal} 项收藏
            </span>
          ) : null}
        </div>
      ) : null}
    </section>
  );
}

function FavoritesLoadingSkeleton() {
  return (
    <section className="lux-page lux-page-narrow lux-favorites-skeleton" aria-busy="true" aria-label="正在加载收藏">
      <div className="lux-browse-head-wrap">
        <div className="lux-browse-header">
          <div className="lux-browse-title-group">
            <span className="lux-skel-block lux-skel-title" />
            <span className="lux-skel-block lux-skel-pill" />
          </div>
        </div>
      </div>
      <div className="lux-poster-grid lux-favorites-skeleton-grid">
        {Array.from({ length: 12 }, (_, index) => (
          <div key={index} className="lux-poster-skeleton-card">
            <div className="lux-skel-block lux-poster-skeleton-art" />
            <div className="lux-skel-block lux-poster-skeleton-title" />
            <div className="lux-skel-block lux-poster-skeleton-meta" />
          </div>
        ))}
      </div>
    </section>
  );
}
