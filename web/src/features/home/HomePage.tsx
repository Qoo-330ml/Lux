import { useQuery, useQueryClient } from "@tanstack/react-query";
import { ChevronLeft, ChevronRight } from "lucide-react";
import { Link } from "react-router-dom";
import { memo, useCallback, useEffect, useMemo, useRef, useState, type CSSProperties, type MouseEvent, type PointerEvent } from "react";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../../lib/api/types";
import type { Library, LuxUser, MediaItem, PageResponse } from "../../lib/api/types";
import { readAccountSettings } from "../account/account-settings";
import {
  clearHomeCarouselCache,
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
import {
  cachedHeroTint,
  heroDotDiameterPx,
  resolveHeroTintPalette,
  rgbToHex,
  sampleImageElementTint,
  useDocumentTheme,
  type LuxRgb,
} from "./hero-tint";
import { ContinueWatchingRail, imageUrl, LibraryCard, MediaRail, mediaTitle, mediaTypeLabel, runtimeLabel } from "./media";
import { useRealtimeConnectionState, type RealtimeConnectionState } from "../../lib/realtime/connection-context";
import { prefetchLibraryPage } from "../library/prefetchLibrary";
import { LuxButton } from "../../components/ui";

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

  const theme = useDocumentTheme();
  const [heroTint, setHeroTint] = useState<LuxRgb | undefined>(undefined);
  const homeTintStyle = useMemo(() => {
    const palette = resolveHeroTintPalette(heroTint, theme);
    return {
      "--lux-hero-tint-top": rgbToHex(palette.top),
      "--lux-hero-tint-bottom": rgbToHex(palette.bottom),
      "--lux-hero-tint-glow": rgbToHex(palette.glow),
    } as CSSProperties;
  }, [heroTint, theme]);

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
    <div className="lux-home" style={homeTintStyle}>
      <div className="lux-home-tint-bg" aria-hidden="true" />
      <HeroCarousel items={slides} isLoading={heroIsLoading} showEmptyState={showEmptyHero} onTintChange={setHeroTint} />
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

const HERO_SWIPE_THRESHOLD_PX = 48;

const HeroCarousel = memo(function HeroCarousel({ items, isLoading, showEmptyState, onTintChange }: {
  items: MediaItem[];
  isLoading: boolean;
  showEmptyState: boolean;
  onTintChange: (tint: LuxRgb | undefined) => void;
}) {
  const [activeIndex, setActiveIndex] = useState(0);
  const { enabled } = useImageVariants();
  const [hovered, setHovered] = useState(false);
  const [focusWithin, setFocusWithin] = useState(false);
  const [pausedByDot, setPausedByDot] = useState(false);
  const [failedLogos, setFailedLogos] = useState<ReadonlySet<string>>(() => new Set());
  const documentHidden = useDocumentHidden();
  const slideKey = useMemo(() => items.map((item) => item.id).join("|"), [items]);
  const [slideKeyState, setSlideKeyState] = useState(slideKey);
  // Adjust the index during render when the slide list changes: React re-renders before
  // committing, so the commit that carries the new list already shows its first slide and no
  // remount is needed (focus and entrance animations survive).
  if (slideKeyState !== slideKey) {
    setSlideKeyState(slideKey);
    setActiveIndex(0);
    setPausedByDot(false);
  }
  // WCAG 2.2.2: moving content stops while the user points at it, reads it with the keyboard,
  // pauses on the active dot, or switches to another tab. Resuming keeps the remaining time.
  const paused = hovered || focusWithin || documentHidden || pausedByDot;

  useHeroCarouselAutoplay({
    slideCount: items.length,
    paused,
    restartToken: activeIndex,
    onAdvance: () => setActiveIndex((index) => nextCarouselIndex(index, items.length)),
  });

  const safeIndex = items.length ? activeIndex % items.length : 0;
  const item = items[safeIndex];
  const rawLogo = item ? imageUrl(item, "logo") : undefined;
  const logo = rawLogo && !failedLogos.has(rawLogo) ? rawLogo : undefined;
  // The artwork follows the shape of the hero box: poster in a tall box, fanart in a wide one.
  const heroRef = useRef<HTMLElement>(null);
  const backdropRef = useRef<HTMLImageElement>(null);
  const dragStartXRef = useRef<number | null>(null);
  const suppressCardClickRef = useRef(false);
  const orientation = useHeroOrientation(heroRef);
  const image = orientation ? heroBackdropUrl(item, enabled, orientation) : undefined;
  useHeroBackdropPreload({ items, activeIndex: safeIndex, variantsEnabled: enabled, orientation });

  useEffect(() => {
    if (!image) {
      onTintChange(undefined);
      return;
    }
    const cached = cachedHeroTint(image);
    if (cached !== undefined) {
      onTintChange(cached);
      return;
    }
    const element = backdropRef.current;
    if (element && element.complete && element.naturalWidth > 0) {
      onTintChange(sampleImageElementTint(element, image));
    }
  }, [image, onTintChange]);

  const title = item ? mediaTitle(item) : "你的私人影院";
  const titleClassName = logo
    ? "lux-hero-title has-logo"
    : `lux-hero-title lux-hero-title--${heroTitleScale(title)}`;
  const detailHref = item ? `/items/${item.id}` : "/libraries";
  const genreSummary = item?.genres?.filter(Boolean).slice(0, 2).join(" / ");
  const typeWithGenres = item?.itemType
    ? (genreSummary ? `${mediaTypeLabel(item.itemType)} · ${genreSummary}` : mediaTypeLabel(item.itemType))
    : genreSummary;
  const ratingText = typeof item?.rating === "number" && Number.isFinite(item.rating) && item.rating > 0
    ? item.rating.toFixed(1)
    : undefined;

  const goTo = (index: number) => {
    if (!items.length) return;
    setPausedByDot(false);
    setActiveIndex((index + items.length) % items.length);
  };

  const handlePointerDown = (event: PointerEvent<HTMLElement>) => {
    if (items.length < 2) return;
    if (event.target instanceof Element && event.target.closest("button")) return;
    dragStartXRef.current = event.clientX;
    suppressCardClickRef.current = false;
  };

  const handlePointerUp = (event: PointerEvent<HTMLElement>) => {
    const startX = dragStartXRef.current;
    dragStartXRef.current = null;
    if (startX === null || items.length < 2) return;
    const deltaX = event.clientX - startX;
    if (Math.abs(deltaX) >= HERO_SWIPE_THRESHOLD_PX) {
      suppressCardClickRef.current = true;
      goTo(deltaX < 0 ? safeIndex + 1 : safeIndex - 1);
    }
  };

  const handleCardLinkClick = (event: MouseEvent<HTMLAnchorElement>) => {
    if (suppressCardClickRef.current) {
      suppressCardClickRef.current = false;
      event.preventDefault();
    }
  };

  return (
    <section
      ref={heroRef}
      className="lux-hero"
      aria-label="精选媒体轮播"
      aria-roledescription="carousel"
      aria-busy={isLoading}
      onPointerDown={handlePointerDown}
      onPointerUp={handlePointerUp}
      onPointerCancel={() => {
        dragStartXRef.current = null;
      }}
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
          ref={backdropRef}
          key={`backdrop-${item?.id}`}
          className={orientation === "portrait" ? "lux-hero-backdrop lux-hero-backdrop-animated lux-hero-backdrop-portrait" : "lux-hero-backdrop lux-hero-backdrop-animated"}
          src={image}
          alt=""
          decoding="async"
          fetchPriority="high"
          onLoad={(event) => onTintChange(sampleImageElementTint(event.currentTarget, image))}
        />
      ) : <div className="lux-hero-backdrop lux-hero-backdrop-empty" />}
      <div className="lux-hero-overlay" />
      {item || showEmptyState ? (
        <Link
          className="lux-hero-card-link"
          to={detailHref}
          aria-label={item ? `查看 ${title} 详情` : "浏览媒体库"}
          onClick={handleCardLinkClick}
        />
      ) : null}
      {items.length > 1 ? (
        <div className="lux-hero-arrows">
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--prev"
            aria-label="上一条精选"
            onClick={() => goTo(safeIndex - 1)}
          >
            <ChevronLeft size={20} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--next"
            aria-label="下一条精选"
            onClick={() => goTo(safeIndex + 1)}
          >
            <ChevronRight size={20} aria-hidden="true" />
          </button>
        </div>
      ) : null}
      {item || showEmptyState ? (
        <div
          key={item?.id ?? "empty"}
          className="lux-hero-copy lux-hero-copy-animated"
          role="group"
          aria-roledescription="slide"
          aria-label={item ? `第 ${safeIndex + 1} 条精选，共 ${items.length} 条：${mediaTitle(item)}` : "Lux 精选内容"}
        >
          <h1 className={titleClassName}>
            {logo ? (
              <img
                className="lux-hero-logo"
                src={logo}
                alt={item ? mediaTitle(item) : "Lux 精选内容"}
                decoding="async"
                onError={() => {
                  setFailedLogos((current) => {
                    if (current.has(logo)) return current;
                    const next = new Set(current);
                    next.add(logo);
                    return next;
                  });
                }}
              />
            ) : <span className="lux-hero-title-text">{title}</span>}
          </h1>
          <div className="lux-hero-meta">
            {item?.productionYear ? <span>{item.productionYear}</span> : null}
            {typeWithGenres ? <span>{typeWithGenres}</span> : null}
            {runtimeLabel(item?.runtimeTicks) ? <span>{runtimeLabel(item?.runtimeTicks)}</span> : null}
            {ratingText ? <span className="lux-hero-rating"><i className="lux-hero-rating-star" aria-hidden="true">★</i>{ratingText}</span> : null}
          </div>
          <p>{item?.overview || "在属于你的空间里，继续观看收藏的电影与剧集。"}</p>
        </div>
      ) : null}
      {items.length > 1 ? (
        <div className="lux-hero-carousel-controls" aria-label="选择精选媒体">
          <div className="lux-hero-dots">
            {items.map((slide, index) => {
              const isActive = index === safeIndex;
              const dotSize = `${heroDotDiameterPx(index - safeIndex)}px`;
              return (
                <button
                  key={slide.id}
                  className={isActive ? (paused ? "lux-hero-dot is-active is-paused" : "lux-hero-dot is-active") : "lux-hero-dot"}
                  type="button"
                  style={{ "--lux-hero-dot-size": dotSize } as CSSProperties}
                  aria-label={`显示第 ${index + 1} 条精选：${mediaTitle(slide)}`}
                  aria-current={isActive ? "true" : undefined}
                  aria-pressed={isActive ? pausedByDot : undefined}
                  onClick={() => {
                    if (isActive) {
                      setPausedByDot((current) => !current);
                    } else {
                      goTo(index);
                    }
                  }}
                >
                  <span className="lux-hero-dot-circle" aria-hidden="true" />
                </button>
              );
            })}
          </div>
        </div>
      ) : null}
    </section>
  );
});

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
