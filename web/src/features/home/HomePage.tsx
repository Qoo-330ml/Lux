import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Info, Play } from "lucide-react";
import { Link } from "react-router-dom";
import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../../lib/api/types";
import type { Library, LuxUser, MediaItem, PageResponse } from "../../lib/api/types";
import { readAccountSettings } from "../account/account-settings";
import {
  clearHomeCarouselCache,
  HERO_CAROUSEL_INTERVAL_MS,
  heroSlides,
  heroTitleScale,
  nextRecommendationBatchBoundaryMs,
  readHomeCarouselCache,
  recommendationBatchKeyAt,
  writeHomeCarouselCache,
} from "./carousel";
import { useImageVariants } from "../../lib/media/image-variants";
import { nextCarouselIndex, useDocumentHidden, useHeroCarouselAutoplay } from "./hero-carousel-autoplay";
import { useHeroOrientation } from "./hero-orientation";
import { heroBackdropUrl, useHeroBackdropPreload } from "./hero-preload";
import { ContinueWatchingRail, imageUrl, LibraryCard, MediaRail, mediaTitle, mediaTypeLabel, playbackPositionTicks, runtimeLabel } from "./media";
import { useRealtimeConnectionState, type RealtimeConnectionState } from "../../lib/realtime/connection-context";
import { prefetchLibraryPage } from "../library/prefetchLibrary";
import { LuxButton , luxButtonClass } from "../../components/ui";

const EMPTY_LIBRARIES: Library[] = [];
const EMPTY_MEDIA_ITEMS: MediaItem[] = [];

export function HomePage({ user }: { user: LuxUser }) {
  const queryClient = useQueryClient();
  const realtimeState = useRealtimeConnectionState();
  const accountSettings = useMemo(() => readAccountSettings(user.id), [user.id]);
  const cachedCarousel = useMemo(() => readHomeCarouselCache(user.id), [user.id]);
  const carousel = useQuery({
    queryKey: queryKeys.homeCarousel,
    queryFn: ({ signal }) => api.homeCarousel(signal),
    initialData: cachedCarousel?.data,
    initialDataUpdatedAt: cachedCarousel?.savedAt,
    staleTime: 30_000,
    retry: false,
    refetchInterval: (query) => homeRefetchInterval(query.state.data, realtimeState),
    refetchIntervalInBackground: false,
  });
  const librariesQuery = useQuery({
    queryKey: queryKeys.libraries,
    queryFn: ({ signal }) => api.homeLibraries(signal),
    staleTime: 30_000,
    retry: false,
    refetchInterval: (query) => homeRefetchInterval(query.state.data, realtimeState),
    refetchIntervalInBackground: false,
  });
  const continueWatchingQuery = useQuery({
    queryKey: queryKeys.homeContinueWatching,
    queryFn: ({ signal }) => api.homeContinueWatching(signal),
    staleTime: 30_000,
    retry: false,
    refetchInterval: (query) => homeRefetchInterval(query.state.data, realtimeState),
    refetchIntervalInBackground: false,
  });
  const libraries = librariesQuery.data?.libraries ?? EMPTY_LIBRARIES;
  const libraryIds = useMemo(() => libraries.map((library) => library.id), [libraries]);
  const latestLibrariesQuery = useQuery({
    queryKey: queryKeys.homeLatestLibraries(libraryIds),
    queryFn: ({ signal }) => api.homeLibrariesLatest(libraryIds, signal),
    enabled: libraryIds.length > 0,
    staleTime: 30_000,
    retry: false,
    refetchInterval: (query) => homeRefetchInterval(query.state.data, realtimeState),
    refetchIntervalInBackground: false,
  });
  const latestItemsByLibraryId = useMemo(() => {
    const itemsByLibraryId = new Map<string, MediaItem[]>();
    for (const latest of latestLibrariesQuery.data?.libraries ?? []) {
      itemsByLibraryId.set(latest.libraryId, latest.items);
    }
    return itemsByLibraryId;
  }, [latestLibrariesQuery.data]);

  useEffect(() => {
    if (carousel.data) writeHomeCarouselCache(user.id, carousel.data);
  }, [carousel.data, user.id]);

  // Open tabs and PWAs disable focus refetching and stop polling while WebSocket is connected.
  // Detect UTC 02:00 batch rollovers both when returning to the tab and right at the boundary so
  // yesterday's carousel does not linger on a long-lived page.
  useEffect(() => {
    if (!carousel.dataUpdatedAt) return;
    const loadedBatchKey = recommendationBatchKeyAt(carousel.dataUpdatedAt);
    let invalidated = false;
    const refreshIfBatchRolledOver = () => {
      if (invalidated) return;
      if (recommendationBatchKeyAt(Date.now()) === loadedBatchKey) return;
      invalidated = true;
      clearHomeCarouselCache();
      void queryClient.invalidateQueries({ queryKey: queryKeys.homeCarousel });
    };
    refreshIfBatchRolledOver();
    if (invalidated) return;

    const handleVisibilityChange = () => {
      if (document.visibilityState === "visible") refreshIfBatchRolledOver();
    };
    window.addEventListener("focus", refreshIfBatchRolledOver);
    document.addEventListener("visibilitychange", handleVisibilityChange);
    const delayMs = Math.min(
      24 * 3_600_000 + 1_000,
      Math.max(1_000, nextRecommendationBatchBoundaryMs(Date.now()) - Date.now() + 250),
    );
    const timer = window.setTimeout(refreshIfBatchRolledOver, delayMs);
    return () => {
      window.removeEventListener("focus", refreshIfBatchRolledOver);
      document.removeEventListener("visibilitychange", handleVisibilityChange);
      window.clearTimeout(timer);
    };
  }, [carousel.dataUpdatedAt, queryClient]);

  const [removingContinueIds, setRemovingContinueIds] = useState<ReadonlySet<string>>(() => new Set());
  const [continueRemoveError, setContinueRemoveError] = useState<string>();
  const handleRemoveContinueWatching = useCallback(async (item: MediaItem) => {
    setContinueRemoveError(undefined);
    setRemovingContinueIds((current) => {
      const next = new Set(current);
      next.add(item.id);
      return next;
    });
    await queryClient.cancelQueries({ queryKey: queryKeys.homeContinueWatching });
    const previous = queryClient.getQueryData<PageResponse<MediaItem>>(queryKeys.homeContinueWatching);
    if (previous) {
      const previousItems = previous.items ?? EMPTY_MEDIA_ITEMS;
      const remainingItems = previousItems.filter((entry) => entry.id !== item.id);
      const removedCount = previousItems.length - remainingItems.length;
      const previousTotal = previous.total ?? previousItems.length;
      queryClient.setQueryData<PageResponse<MediaItem>>(queryKeys.homeContinueWatching, {
        ...previous,
        items: remainingItems,
        total: Math.max(0, previousTotal - removedCount),
      });
    }
    try {
      await api.removeContinueWatching(item.id);
      void queryClient.invalidateQueries({ queryKey: queryKeys.homeContinueWatching });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    } catch (cause) {
      if (previous) {
        const previousItems = previous.items ?? EMPTY_MEDIA_ITEMS;
        queryClient.setQueryData<PageResponse<MediaItem>>(queryKeys.homeContinueWatching, (current) => {
          if (!current) return previous;
          const currentItems = current.items ?? EMPTY_MEDIA_ITEMS;
          if (currentItems.some((entry) => entry.id === item.id)) return current;
          const originalIndex = previousItems.findIndex((entry) => entry.id === item.id);
          const restored = [...currentItems];
          const insertAt = originalIndex >= 0 ? Math.min(originalIndex, restored.length) : restored.length;
          restored.splice(insertAt, 0, item);
          return {
            ...current,
            items: restored,
            total: Math.max(restored.length, (current.total ?? currentItems.length) + 1),
          };
        });
      }
      setContinueRemoveError(cause instanceof Error ? cause.message : "移除继续观看失败，请重试。");
    } finally {
      setRemovingContinueIds((current) => {
        const next = new Set(current);
        next.delete(item.id);
        return next;
      });
    }
  }, [queryClient]);

  const continueWatching = continueWatchingQuery.data?.items ?? EMPTY_MEDIA_ITEMS;
  const slides = useMemo(() => heroSlides({
    recommended: carousel.data?.recommended ?? EMPTY_MEDIA_ITEMS,
    continueWatching,
  }), [carousel.data?.recommended, continueWatching]);
  const heroIsLoading = slides.length === 0 && (
    carousel.isPending || carousel.isFetching ||
    librariesQuery.isPending || librariesQuery.isFetching ||
    continueWatchingQuery.isPending || continueWatchingQuery.isFetching
  );
  const showEmptyHero = slides.length === 0 && !heroIsLoading &&
    carousel.isSuccess && librariesQuery.isSuccess && continueWatchingQuery.isSuccess;
  return (
    <div className="lux-home">
      <HeroCarousel items={slides} continueWatching={continueWatching} isLoading={heroIsLoading} showEmptyState={showEmptyHero} />
      {carousel.error && !carousel.data ? (
        <div className="lux-editor-error" role="status">
          精选轮播加载失败。<LuxButton tone="secondary" type="button" onClick={() => void carousel.refetch()}>重试</LuxButton>
        </div>
      ) : null}
      <div className="lux-home-content">
        {accountSettings.showMediaLibraries ? (
          <section className="lux-section lux-library-section" aria-label="我的媒体库">
            <div className="lux-section-heading"><h2>我的媒体库</h2><span>{librariesQuery.data ? `${libraries.length} 个库` : ""}</span></div>
            <HorizontalScrollRail className="lux-home-rail" ariaLabel="我的媒体库">
              <div className="lux-library-rail">
                {librariesQuery.isPending && !librariesQuery.data ? <div className="lux-skeleton-row" /> : null}
                {librariesQuery.error && !librariesQuery.data ? (
                  <div className="lux-editor-error" role="alert">
                    媒体库加载失败。<LuxButton tone="secondary" type="button" onClick={() => void librariesQuery.refetch()}>重试</LuxButton>
                  </div>
                ) : null}
                {librariesQuery.data && libraries.length ? libraries.map((library) => (
                  <LibraryCard
                    key={library.id}
                    library={library}
                    coverItems={library.id === GLOBAL_COLLECTION_LIBRARY_ID ? latestItemsByLibraryId.get(library.id) : undefined}
                    onPrefetch={() => void prefetchLibraryPage(queryClient, library)}
                  />
                )) : null}
                {librariesQuery.data && !libraries.length ? <EmptyLibraries /> : null}
              </div>
            </HorizontalScrollRail>
          </section>
        ) : null}
        {accountSettings.showContinueWatching && continueWatchingQuery.isPending && !continueWatchingQuery.data ? (
          <section className="lux-section" aria-label="继续观看">
            <div className="lux-section-heading"><h2>继续观看</h2></div>
            <div className="lux-skeleton-row" />
          </section>
        ) : null}
        {accountSettings.showContinueWatching && continueWatching.length ? (
          <ContinueWatchingRail
            items={continueWatching}
            total={continueWatchingQuery.data?.total}
            onRemove={(item) => void handleRemoveContinueWatching(item)}
            removingIds={removingContinueIds}
            removeError={continueRemoveError}
          />
        ) : null}
        {accountSettings.showContinueWatching && !continueWatching.length && continueRemoveError ? (
          <div className="lux-editor-error" role="alert">{continueRemoveError}</div>
        ) : null}
        {accountSettings.showContinueWatching && continueWatchingQuery.error && !continueWatchingQuery.data ? (
          <div className="lux-editor-error" role="alert">
            继续观看加载失败。<LuxButton tone="secondary" type="button" onClick={() => void continueWatchingQuery.refetch()}>重试</LuxButton>
          </div>
        ) : null}
        {libraries.map((library) => (
          <HomeLatestRail
            key={library.id}
            library={library}
            items={latestItemsByLibraryId.get(library.id)}
            isPending={latestLibrariesQuery.isPending && !latestLibrariesQuery.data}
            hasError={latestLibrariesQuery.error !== null && !latestLibrariesQuery.data}
            onRetry={() => void latestLibrariesQuery.refetch()}
          />
        ))}
      </div>
    </div>
  );
}

export function homeRefetchInterval(data: unknown, realtimeState: RealtimeConnectionState = "disconnected"): number | false {
  return data === undefined || realtimeState === "connected" ? false : queryRefreshIntervals.mediaSurface;
}

function HomeLatestRail({
  library,
  items,
  isPending,
  hasError,
  onRetry,
}: {
  library: Library;
  items?: MediaItem[];
  isPending: boolean;
  hasError: boolean;
  onRetry: () => void;
}) {
  const title = `最新${library.name}`;

  if (isPending) {
    return (
      <section className="lux-section" aria-label={title}>
        <div className="lux-section-heading"><h2>{title}</h2></div>
        <div className="lux-skeleton-row" />
      </section>
    );
  }
  if (hasError) {
    return (
      <section className="lux-section" aria-label={title}>
        <div className="lux-section-heading"><h2>{title}</h2></div>
        <div className="lux-editor-error" role="alert">
          最新资源加载失败。<LuxButton tone="secondary" type="button" onClick={onRetry}>重试</LuxButton>
        </div>
      </section>
    );
  }
  const linkTo = library.id === GLOBAL_COLLECTION_LIBRARY_ID
    ? `/libraries/${library.id}`
    : `/libraries/${library.id}?sortBy=DateCreated&sortOrder=Descending`;
  return <MediaRail title={title} items={items ?? []} linkTo={linkTo} />;
}

const HeroCarousel = memo(function HeroCarousel({ items, continueWatching, isLoading, showEmptyState }: {
  items: MediaItem[];
  continueWatching: MediaItem[];
  isLoading: boolean;
  showEmptyState: boolean;
}) {
  const [activeIndex, setActiveIndex] = useState(0);
  const { enabled } = useImageVariants();
  const [hovered, setHovered] = useState(false);
  const [focusWithin, setFocusWithin] = useState(false);
  const documentHidden = useDocumentHidden();
  const slideKey = useMemo(() => items.map((item) => item.id).join("|"), [items]);
  const [slideKeyState, setSlideKeyState] = useState(slideKey);
  // Adjust the index during render when the slide list changes: React re-renders before
  // committing, so the commit that carries the new list already shows its first slide and no
  // remount is needed (focus and entrance animations survive).
  if (slideKeyState !== slideKey) {
    setSlideKeyState(slideKey);
    setActiveIndex(0);
  }
  // WCAG 2.2.2: moving content stops while the user points at it, reads it with the keyboard,
  // or switches to another tab. Resuming keeps the remaining time instead of restarting.
  const paused = hovered || focusWithin || documentHidden;

  useHeroCarouselAutoplay({
    slideCount: items.length,
    paused,
    restartToken: activeIndex,
    onAdvance: () => setActiveIndex((index) => nextCarouselIndex(index, items.length)),
  });

  const safeIndex = items.length ? activeIndex % items.length : 0;
  const item = items[safeIndex];
  const logo = item ? imageUrl(item, "logo") : undefined;
  // The artwork follows the shape of the hero box: poster in a tall box, fanart in a wide one.
  const heroRef = useRef<HTMLElement>(null);
  const orientation = useHeroOrientation(heroRef);
  const image = orientation ? heroBackdropUrl(item, enabled, orientation) : undefined;
  useHeroBackdropPreload({ items, activeIndex: safeIndex, variantsEnabled: enabled, orientation });
  const title = item ? mediaTitle(item) : "你的私人影院";
  const titleClassName = logo
    ? "lux-hero-title has-logo"
    : `lux-hero-title lux-hero-title--${heroTitleScale(title)}`;
  const playbackItem = item ? heroPlaybackItem(item, continueWatching) : undefined;
  const playbackHref = playbackItem
    ? `/watch/${playbackItem.id}`
    : item
      ? `/items/${item.id}`
      : "/libraries";
  const playbackLabel = playbackItem && playbackPositionTicks(playbackItem) > 0 ? "继续播放" : "播放";
  const goTo = (index: number) => setActiveIndex((index + items.length) % items.length);

  return (
    <section
      ref={heroRef}
      className="lux-hero"
      aria-label="精选媒体轮播"
      aria-roledescription="carousel"
      aria-busy={isLoading}
      onPointerEnter={(event) => {
        if (event.pointerType === "mouse") setHovered(true);
      }}
      onPointerLeave={(event) => {
        if (event.pointerType === "mouse") setHovered(false);
      }}
      onFocus={(event) => {
        // A mouse click focuses the dot but leaves no way out of the hero, so only keyboard
        // focus pauses; anything unrecognised stays conservative and pauses. The flag follows
        // every focus change, otherwise a keyboard pause would survive a later mouse click.
        setFocusWithin(isKeyboardFocus(event.target));
      }}
      onBlur={(event) => {
        const nextFocus = event.relatedTarget;
        if (!(nextFocus instanceof Node) || !event.currentTarget.contains(nextFocus)) setFocusWithin(false);
      }}
    >
      {image ? (
        <img
          key={`backdrop-${item?.id}`}
          className={orientation === "portrait" ? "lux-hero-backdrop lux-hero-backdrop-animated lux-hero-backdrop-portrait" : "lux-hero-backdrop lux-hero-backdrop-animated"}
          src={image}
          alt=""
          decoding="async"
          fetchPriority="high"
        />
      ) : <div className="lux-hero-backdrop lux-hero-backdrop-empty" />}
      <div className="lux-hero-overlay" />
      {item || showEmptyState ? (
          <div key={item?.id ?? "empty"} className="lux-hero-copy lux-hero-copy-animated" role="group" aria-roledescription="slide" aria-label={item ? `第 ${safeIndex + 1} 条精选，共 ${items.length} 条：${mediaTitle(item)}` : "Lux 精选内容"}>
            <h1 className={titleClassName}>
              {logo ? <img className="lux-hero-logo" src={logo} alt={item ? mediaTitle(item) : "Lux 精选内容"} decoding="async" /> : <span className="lux-hero-title-text">{title}</span>}
            </h1>
            <div className="lux-hero-meta">
              {item?.productionYear ? <span>{item.productionYear}</span> : null}
              {item?.itemType ? <span>{mediaTypeLabel(item.itemType)}</span> : null}
              {runtimeLabel(item?.runtimeTicks) ? <span>{runtimeLabel(item?.runtimeTicks)}</span> : null}
            </div>
            <p>{item?.overview || "在属于你的空间里，继续观看收藏的电影与剧集。"}</p>
            <div className="lux-hero-action-row">
              <div className="lux-hero-actions">
                <Link className={luxButtonClass({ tone: "primary", size: "large" })} to={playbackHref}><Play size={17} fill="currentColor" /> {item ? playbackLabel : "浏览媒体库"}</Link>
                {item ? <Link className={luxButtonClass({ tone: "glass", size: "large" })} to={`/items/${item.id}`}><Info size={17} /> 详情</Link> : null}
              </div>
              {items.length > 1 ? <div className="lux-hero-carousel-controls" aria-label="选择精选媒体"><div className="lux-hero-dots">{items.map((slide, index) => <button key={slide.id} className={index === safeIndex ? "lux-hero-dot is-active" : "lux-hero-dot"} type="button" aria-label={`显示第 ${index + 1} 条精选：${mediaTitle(slide)}`} aria-current={index === safeIndex ? "true" : undefined} onClick={() => goTo(index)}>{index === safeIndex ? <span className={paused ? "lux-hero-dot-progress is-paused" : "lux-hero-dot-progress"} aria-hidden="true" style={{ animationDuration: `${HERO_CAROUSEL_INTERVAL_MS}ms` }} /> : null}</button>)}</div></div> : null}
            </div>
          </div>
      ) : null}
    </section>
  );
});

function heroPlaybackItem(item: MediaItem, continueWatching: MediaItem[]) {
  if (item.itemType === "SERIES") {
    return continueWatching.find((candidate) => candidate.itemType === "EPISODE" && candidate.seriesId === item.id);
  }
  return item.itemType === "MOVIE" || item.itemType === "EPISODE" ? item : undefined;
}

/** True for keyboard focus; mouse clicks on a dot must not pause the carousel forever. */
function isKeyboardFocus(target: EventTarget | null) {
  if (!(target instanceof Element)) return true;
  try {
    return target.matches(":focus-visible");
  } catch {
    return true;
  }
}

function EmptyLibraries() {
  return <div className="lux-empty-card"><span>还没有可访问的媒体库</span><Link to="/libraries">查看设置</Link></div>;
}
