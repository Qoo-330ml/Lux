import { ChevronRight } from "lucide-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { api } from "../../lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../../lib/api/query-keys";
import { HOME_LIBRARY_IDS_STORAGE_PREFIX } from "../../lib/api/session";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../../lib/api/types";
import type { Library, LuxUser, MediaItem, PageResponse } from "../../lib/api/types";
import { readAccountSettings } from "../account/account-settings";
import {
  clearHomeCarouselCache,
  heroSlides,
  nextRecommendationBatchBoundaryMs,
  readHomeCarouselCache,
  recommendationBatchKeyAt,
  writeHomeCarouselCache,
} from "./carousel";
import { HeroCarousel } from "./HeroCarousel";
import {
  resolveHeroTintPalette,
  resolveInterpolatedTintPalette,
  rgbToHex,
  useDocumentTheme,
  type HeroTintBlend,
  type LuxRgb,
} from "./hero-tint";
import { ContinueWatchingRail, LibraryCard, MediaRail } from "./media";
import { useRealtimeConnectionState, type RealtimeConnectionState } from "../../lib/realtime/connection-context";
import { prefetchLibraryPage } from "../library/prefetchLibrary";
import { LuxButton } from "../../components/ui";

const EMPTY_LIBRARIES: Library[] = [];
const EMPTY_MEDIA_ITEMS: MediaItem[] = [];
const EMPTY_LIBRARY_IDS: string[] = [];

function readCachedHomeLibraryIds(userId: string): string[] {
  if (typeof window === "undefined") return EMPTY_LIBRARY_IDS;
  try {
    const raw = window.sessionStorage.getItem(`${HOME_LIBRARY_IDS_STORAGE_PREFIX}${encodeURIComponent(userId)}`);
    if (!raw) return EMPTY_LIBRARY_IDS;
    const parsed = JSON.parse(raw);
    if (!Array.isArray(parsed)) return EMPTY_LIBRARY_IDS;
    const ids = parsed.filter((id): id is string => typeof id === "string" && id.length > 0);
    return ids.length ? ids : EMPTY_LIBRARY_IDS;
  } catch {
    return EMPTY_LIBRARY_IDS;
  }
}

function writeCachedHomeLibraryIds(userId: string, ids: readonly string[]) {
  if (typeof window === "undefined") return;
  try {
    const key = `${HOME_LIBRARY_IDS_STORAGE_PREFIX}${encodeURIComponent(userId)}`;
    if (!ids.length) {
      window.sessionStorage.removeItem(key);
      return;
    }
    window.sessionStorage.setItem(key, JSON.stringify(ids));
  } catch {
    // Ignore storage quota / privacy mode errors.
  }
}

export function HomePage({ user }: { user: LuxUser }) {
  const queryClient = useQueryClient();
  const realtimeState = useRealtimeConnectionState();
  const accountSettings = useMemo(() => readAccountSettings(user.id), [user.id]);
  const cachedCarousel = useMemo(() => readHomeCarouselCache(user.id), [user.id]);
  const carousel = useQuery({
    queryKey: queryKeys.homeCarousel,
    queryFn: async ({ signal }) => {
      const fresh = await api.homeCarousel(signal);
      if (!signal?.aborted) writeHomeCarouselCache(user.id, fresh);
      return fresh;
    },
    initialData: cachedCarousel?.data,
    initialDataUpdatedAt: cachedCarousel?.savedAt,
    staleTime: 30_000,
    retry: false,
    refetchInterval: (query) => homeRefetchInterval(query.state.data, realtimeState),
    refetchIntervalInBackground: false,
  });
  const cachedLibraryIds = useMemo(() => readCachedHomeLibraryIds(user.id), [user.id]);
  const librariesQuery = useQuery({
    queryKey: queryKeys.libraries,
    queryFn: async ({ signal }) => {
      const response = await api.homeLibraries(signal);
      if (!signal?.aborted) {
        writeCachedHomeLibraryIds(user.id, (response.libraries ?? EMPTY_LIBRARIES).map((library) => library.id));
      }
      return response;
    },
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
  const libraryIds = useMemo(
    () => (librariesQuery.data ? libraries.map((library) => library.id) : cachedLibraryIds),
    [cachedLibraryIds, libraries, librariesQuery.data],
  );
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
      void queryClient.invalidateQueries({ queryKey: queryKeys.watchHistory });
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
  const themeRef = useRef(theme);
  themeRef.current = theme;
  const tintBgRef = useRef<HTMLDivElement>(null);
  const heroTintRef = useRef<LuxRgb | undefined>(undefined);
  const heroTintBlendRef = useRef<HeroTintBlend | undefined>(undefined);
  const tintRafRef = useRef<number | null>(null);

  const applyTintToDom = useCallback(() => {
    const tintEl = tintBgRef.current;
    if (!tintEl) return;
    const activeBlend = heroTintBlendRef.current;
    const activeTheme = themeRef.current;
    const palette = activeBlend
      ? resolveInterpolatedTintPalette(activeBlend.from, activeBlend.to, activeBlend.progress, activeTheme)
      : resolveHeroTintPalette(heroTintRef.current, activeTheme);
    tintEl.classList.toggle("is-dragging", Boolean(activeBlend?.dragging));
    tintEl.style.setProperty("--lux-hero-tint-top", rgbToHex(palette.top));
    tintEl.style.setProperty("--lux-hero-tint-bottom", rgbToHex(palette.bottom));
    tintEl.style.setProperty("--lux-hero-tint-glow", rgbToHex(palette.glow));
  }, []);

  const scheduleTintApply = useCallback(() => {
    if (typeof window === "undefined" || typeof window.requestAnimationFrame !== "function") {
      applyTintToDom();
      return;
    }
    if (tintRafRef.current !== null) return;
    tintRafRef.current = window.requestAnimationFrame(() => {
      tintRafRef.current = null;
      applyTintToDom();
    });
  }, [applyTintToDom]);

  useEffect(() => {
    applyTintToDom();
  }, [applyTintToDom, theme]);

  useEffect(() => () => {
    if (tintRafRef.current !== null && typeof window !== "undefined") {
      window.cancelAnimationFrame(tintRafRef.current);
      tintRafRef.current = null;
    }
  }, []);

  const handleHeroTintChange = useCallback((nextTint: LuxRgb | undefined) => {
    heroTintRef.current = nextTint;
    applyTintToDom();
  }, [applyTintToDom]);

  const handleHeroTintBlendChange = useCallback((nextBlend: HeroTintBlend | undefined) => {
    heroTintBlendRef.current = nextBlend;
    if (!nextBlend) {
      if (tintRafRef.current !== null && typeof window !== "undefined") {
        window.cancelAnimationFrame(tintRafRef.current);
        tintRafRef.current = null;
      }
      applyTintToDom();
      return;
    }
    scheduleTintApply();
  }, [applyTintToDom, scheduleTintApply]);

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
      <div ref={tintBgRef} className="lux-home-tint-bg" aria-hidden="true" />
      <HeroCarousel
        items={slides}
        isLoading={heroIsLoading}
        showEmptyState={showEmptyHero}
        onTintChange={handleHeroTintChange}
        onTintBlendChange={handleHeroTintBlendChange}
      />
      {carousel.error && !carousel.data ? (
        <div className="lux-editor-error" role="status">
          精选轮播加载失败。<LuxButton tone="secondary" type="button" onClick={() => void carousel.refetch()}>重试</LuxButton>
        </div>
      ) : null}
      <div className="lux-home-content">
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
        {accountSettings.showMediaLibraries ? (
          <section className="lux-section lux-library-section" aria-label="我的媒体库">
            <div className="lux-section-heading">
              <h2>
                <Link className="lux-section-title-link" to="/libraries">
                  <span>我的媒体库</span>
                  <ChevronRight size={17} className="lux-section-title-chevron" aria-hidden="true" />
                </Link>
              </h2>
              <Link className="lux-section-action-link" to="/libraries">
                {librariesQuery.data ? `${libraries.length} 个库` : "全部"}
                <ChevronRight size={14} aria-hidden="true" />
              </Link>
            </div>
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

function EmptyLibraries() {
  return <div className="lux-empty-card"><span>还没有可访问的媒体库</span><Link to="/libraries">查看设置</Link></div>;
}
