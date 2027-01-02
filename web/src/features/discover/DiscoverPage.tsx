import {
  Check,
  ChevronLeft,
  ChevronRight,
  Film,
  Info,
  Play,
  Plus,
  RefreshCw,
  Tv,
} from "lucide-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type KeyboardEvent,
  type RefObject,
} from "react";
import { Link, useNavigate } from "react-router-dom";
import { HorizontalScrollRail } from "../../components/layout/HorizontalScrollRail";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type {
  DiscoverChartItem,
  DiscoverChartList,
  DiscoverChartsResponse,
  LuxUser,
} from "../../lib/api/types";
import {
  cachedPosterTint,
  resolvePosterTintPalette,
  rgbToHex,
  sampleImageElementTint,
  useDocumentTheme,
  type LuxRgb,
} from "../../lib/media/poster-tint";
import { DiscoverDetailModal } from "./DiscoverDetailModal";
import "./discover.css";

type KindFilter = "all" | "movie" | "series";

const CN_PLATFORMS = [
  { id: "cn_all", label: "国内全网" },
  { id: "cn_douban", label: "豆瓣" },
  { id: "cn_iqiyi", label: "爱奇艺" },
  { id: "cn_tencent", label: "腾讯视频" },
  { id: "cn_youku", label: "优酷" },
  { id: "cn_bilibili", label: "B站" },
  { id: "cn_mgtv", label: "芒果TV" },
] as const;

const HERO_AUTOPLAY_MS = 6500;
const HERO_FADE_MS = 560;

interface PreviousHeroBackdrop {
  id: string;
  src: string;
  token: number;
}

export function DiscoverPage({ user }: { user: LuxUser }) {
  const queryClient = useQueryClient();
  const discoverRootRef = useRef<HTMLDivElement>(null);
  const [kindFilter, setKindFilter] = useState<KindFilter>("all");
  const [activeCnPlatform, setActiveCnPlatform] = useState<string>("cn_all");
  const [expandedSections, setExpandedSections] = useState<Record<string, boolean>>({});
  const [selectedItem, setSelectedItem] = useState<DiscoverChartItem | null>(null);
  const [refreshing, setRefreshing] = useState(false);

  const chartsQuery = useQuery({
    queryKey: queryKeys.discoverCharts("zh-CN"),
    queryFn: ({ signal }) => api.discoverCharts("zh-CN", signal),
    staleTime: 5 * 60_000,
    retry: 1,
  });

  const listsById = useMemo(() => {
    const map = new Map<string, DiscoverChartList>();
    for (const list of chartsQuery.data?.lists ?? []) {
      map.set(list.id, list);
    }
    return map;
  }, [chartsQuery.data?.lists]);

  const filterItems = useCallback(
    (items: DiscoverChartItem[] | undefined): DiscoverChartItem[] => {
      if (!items) return [];
      if (kindFilter === "all") return items;
      return items.filter((item) => item.kind === kindFilter);
    },
    [kindFilter],
  );

  const trendingItems = useMemo(
    () => filterItems(listsById.get("trending")?.items),
    [listsById, filterItems],
  );
  const hotItems = useMemo(
    () => filterItems(listsById.get("hot")?.items),
    [listsById, filterItems],
  );
  const newItems = useMemo(
    () => filterItems(listsById.get("new")?.items),
    [listsById, filterItems],
  );
  const cnActiveItems = useMemo(
    () => filterItems(listsById.get(activeCnPlatform)?.items),
    [listsById, activeCnPlatform, filterItems],
  );

  // Hero slides: prefer `trending` top 5; gracefully fall back to `cn_all` top 5 when TMDb is unconfigured.
  const heroSlides = useMemo(() => {
    const primary = trendingItems.slice(0, 5);
    if (primary.length > 0) return primary;
    return filterItems(listsById.get("cn_all")?.items).slice(0, 5);
  }, [trendingItems, listsById, filterItems]);

  const toggleExpand = useCallback((sectionId: string) => {
    setExpandedSections((prev) => ({ ...prev, [sectionId]: !prev[sectionId] }));
  }, []);

  const handleCloseModal = useCallback(() => {
    setSelectedItem(null);
  }, []);

  const handleRefresh = useCallback(async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      const fresh = await api.refreshDiscoverCharts("zh-CN");
      queryClient.setQueryData(queryKeys.discoverCharts("zh-CN"), fresh);
    } catch {
      void chartsQuery.refetch();
    } finally {
      setRefreshing(false);
    }
  }, [chartsQuery, queryClient, refreshing]);

  const handleSubscribed = useCallback((
    tmdbId: number,
    kind: DiscoverChartItem["kind"],
    subscriptionId?: number,
    matchedItem?: { id: string; title: string },
  ) => {
    const normalizedMatchedTitle = matchedItem?.title.trim().toLowerCase();
    const matchesEntry = (entry: DiscoverChartItem): boolean => {
      if (entry.kind !== kind) return false;
      if (entry.tmdbId != null && entry.tmdbId === tmdbId) return true;
      if (!matchedItem) return false;
      if (entry.id === matchedItem.id) return true;
      return entry.tmdbId == null
        && Boolean(normalizedMatchedTitle)
        && entry.title.trim().toLowerCase() === normalizedMatchedTitle;
    };

    queryClient.setQueryData<DiscoverChartsResponse | undefined>(
      queryKeys.discoverCharts("zh-CN"),
      (current) => {
        if (!current) return current;
        return {
          ...current,
          lists: current.lists.map((list) => ({
            ...list,
            items: list.items.map((entry) =>
              matchesEntry(entry)
                ? {
                    ...entry,
                    tmdbId: entry.tmdbId ?? tmdbId,
                    subscribed: true,
                    subscriptionId: subscriptionId ?? entry.subscriptionId,
                  }
                : entry,
            ),
          })),
        };
      },
    );
    setSelectedItem((current) =>
      current && matchesEntry(current)
        ? {
            ...current,
            tmdbId: current.tmdbId ?? tmdbId,
            subscribed: true,
            subscriptionId: subscriptionId ?? current.subscriptionId,
          }
        : current,
    );
  }, [queryClient]);

  const updatedLabel = formatUpdatedTime(chartsQuery.data?.updatedAt);
  const isInitialLoading = chartsQuery.isPending && !chartsQuery.data;

  return (
    <div ref={discoverRootRef} className="lux-discover">
      <div className="lux-home-tint-bg" aria-hidden="true" />

      {isInitialLoading ? (
        <div className="lux-discover-skeleton-hero" aria-busy="true" aria-label="正在加载发现榜单" />
      ) : (
        <DiscoverHero
          heroSlides={heroSlides}
          kindFilter={kindFilter}
          canManageServer={user.canManageServer === true}
          modalOpen={selectedItem !== null}
          tintTargetRef={discoverRootRef}
          onSelectItem={setSelectedItem}
        />
      )}

      <div className="lux-home-content lux-discover-body">
        <div className="lux-discover-toolbar">
          <div className="lux-discover-segmented" role="group" aria-label="按媒体类型筛选">
            {(
              [
                { value: "all", label: "全部" },
                { value: "movie", label: "电影" },
                { value: "series", label: "剧集" },
              ] as const
            ).map((option) => (
              <button
                key={option.value}
                type="button"
                aria-pressed={kindFilter === option.value}
                className={
                  kindFilter === option.value
                    ? "lux-discover-segment-btn is-active"
                    : "lux-discover-segment-btn"
                }
                onClick={() => setKindFilter(option.value)}
              >
                {option.label}
              </button>
            ))}
          </div>

          <div className="lux-discover-toolbar-right">
            {updatedLabel ? (
              <span className="lux-discover-updated">更新于 {updatedLabel}</span>
            ) : null}
            <button
              type="button"
              className="lux-discover-refresh-btn"
              disabled={refreshing || chartsQuery.isFetching}
              onClick={() => void handleRefresh()}
            >
              <RefreshCw
                size={13}
                className={refreshing || chartsQuery.isFetching ? "lux-discover-spin" : undefined}
                aria-hidden="true"
              />
              <span>{refreshing ? "刷新中" : "刷新榜单"}</span>
            </button>
          </div>
        </div>

        {chartsQuery.data && !chartsQuery.data.tmdbConfigured && user.canManageServer ? (
          <div className="lux-discover-notice" role="status">
            <span>
              尚未配置 TMDb API Key，当前仅展示国内平台公开热播榜；配置 TMDb 后将自动解锁全球趋势榜与更完整的海报简介。
            </span>
            <Link className="lux-discover-notice-link" to="/admin/plugins">
              前往插件配置
            </Link>
          </div>
        ) : null}

        {chartsQuery.isError && !chartsQuery.data ? (
          <div className="lux-discover-empty" role="alert">
            榜单加载失败，请稍后点击「刷新榜单」重试。
          </div>
        ) : null}

        {/* 1. 全网热播 (16:9 宽屏横滑 / 展开网格) */}
        {isInitialLoading || hotItems.length > 0 ? (
          <section className="lux-section lux-discover-section" aria-label="全网热播">
            <div className="lux-section-heading">
              <h2>全网热播</h2>
              {hotItems.length > 6 ? (
                <button
                  type="button"
                  className="lux-section-action-link lux-discover-expand-btn"
                  onClick={() => toggleExpand("hot")}
                >
                  <span>{expandedSections.hot ? "收起" : "展开全部"}</span>
                  <ChevronRight size={14} aria-hidden="true" />
                </button>
              ) : null}
            </div>
            {isInitialLoading ? (
              <div className="lux-discover-grid--poster">
                {Array.from({ length: 6 }).map((_, idx) => (
                  <div key={idx} className="lux-discover-skeleton-card" />
                ))}
              </div>
            ) : expandedSections.hot ? (
              <div className="lux-discover-grid--landscape">
                {hotItems.map((item) => (
                  <DiscoverCard
                    key={`hot-${item.id}`}
                    item={item}
                    variant="landscape"
                    onSelect={setSelectedItem}
                  />
                ))}
              </div>
            ) : (
              <HorizontalScrollRail className="lux-home-rail" ariaLabel="全网热播">
                <div className="lux-media-rail lux-discover-rail--landscape">
                  {hotItems.map((item) => (
                    <DiscoverCard
                      key={`hot-${item.id}`}
                      item={item}
                      variant="landscape"
                      onSelect={setSelectedItem}
                    />
                  ))}
                </div>
              </HorizontalScrollRail>
            )}
          </section>
        ) : null}

        {/* 2. 国内热播榜 + 6 平台胶囊切换（移动端默认 3 列海报墙） */}
        <section className="lux-section lux-discover-section" aria-label="国内热播榜">
          <div className="lux-section-heading">
            <h2>国内热播榜</h2>
            {cnActiveItems.length > 12 ? (
              <button
                type="button"
                className="lux-section-action-link lux-discover-expand-btn"
                onClick={() => toggleExpand("cn")}
              >
                <span>{expandedSections.cn ? "收起" : `全部 ${cnActiveItems.length} 部`}</span>
                <ChevronRight size={14} aria-hidden="true" />
              </button>
            ) : null}
          </div>

          <div className="lux-discover-platform-bar" role="tablist" aria-label="国内平台榜单切换">
            {CN_PLATFORMS.map((platform) => {
              const count = filterItems(listsById.get(platform.id)?.items).length;
              const isActive = activeCnPlatform === platform.id;
              return (
                <button
                  key={platform.id}
                  type="button"
                  role="tab"
                  aria-selected={isActive}
                  className={
                    isActive
                      ? "lux-discover-platform-pill is-active"
                      : "lux-discover-platform-pill"
                  }
                  onClick={() => setActiveCnPlatform(platform.id)}
                >
                  <span>{platform.label}</span>
                  {count > 0 ? <span className="lux-discover-platform-count">{count}</span> : null}
                </button>
              );
            })}
          </div>

          {isInitialLoading ? (
            <div className="lux-discover-grid--poster">
              {Array.from({ length: 12 }).map((_, idx) => (
                <div key={idx} className="lux-discover-skeleton-card" />
              ))}
            </div>
          ) : cnActiveItems.length > 0 ? (
            <div className="lux-discover-grid--poster">
              {(expandedSections.cn ? cnActiveItems : cnActiveItems.slice(0, 12)).map((item) => (
                <DiscoverCard
                  key={`${activeCnPlatform}-${item.id}`}
                  item={item}
                  variant="poster"
                  showPlatformCount={activeCnPlatform === "cn_all"}
                  onSelect={setSelectedItem}
                />
              ))}
            </div>
          ) : (
            <div className="lux-discover-empty">
              当前筛选下暂无该平台榜单条目，可切换其他平台或点击「刷新榜单」。
            </div>
          )}
        </section>

        {/* 3. 本周热门趋势 */}
        {trendingItems.length > 0 ? (
          <section className="lux-section lux-discover-section" aria-label="本周热门趋势">
            <div className="lux-section-heading">
              <h2>本周热门趋势</h2>
              {trendingItems.length > 6 ? (
                <button
                  type="button"
                  className="lux-section-action-link lux-discover-expand-btn"
                  onClick={() => toggleExpand("trending")}
                >
                  <span>{expandedSections.trending ? "收起" : "展开全部"}</span>
                  <ChevronRight size={14} aria-hidden="true" />
                </button>
              ) : null}
            </div>
            {expandedSections.trending ? (
              <div className="lux-discover-grid--poster">
                {trendingItems.map((item) => (
                  <DiscoverCard
                    key={`trending-${item.id}`}
                    item={item}
                    variant="poster"
                    onSelect={setSelectedItem}
                  />
                ))}
              </div>
            ) : (
              <HorizontalScrollRail className="lux-home-rail" ariaLabel="本周热门趋势">
                <div className="lux-media-rail lux-discover-rail--poster">
                  {trendingItems.map((item) => (
                    <DiscoverCard
                      key={`trending-${item.id}`}
                      item={item}
                      variant="poster"
                      onSelect={setSelectedItem}
                    />
                  ))}
                </div>
              </HorizontalScrollRail>
            )}
          </section>
        ) : null}

        {/* 4. 最新上线 */}
        {newItems.length > 0 ? (
          <section className="lux-section lux-discover-section" aria-label="最新上线">
            <div className="lux-section-heading">
              <h2>最新上线</h2>
              {newItems.length > 6 ? (
                <button
                  type="button"
                  className="lux-section-action-link lux-discover-expand-btn"
                  onClick={() => toggleExpand("new")}
                >
                  <span>{expandedSections.new ? "收起" : "展开全部"}</span>
                  <ChevronRight size={14} aria-hidden="true" />
                </button>
              ) : null}
            </div>
            {expandedSections.new ? (
              <div className="lux-discover-grid--poster">
                {newItems.map((item) => (
                  <DiscoverCard
                    key={`new-${item.id}`}
                    item={item}
                    variant="poster"
                    preferReleaseDate
                    onSelect={setSelectedItem}
                  />
                ))}
              </div>
            ) : (
              <HorizontalScrollRail className="lux-home-rail" ariaLabel="最新上线">
                <div className="lux-media-rail lux-discover-rail--poster">
                  {newItems.map((item) => (
                    <DiscoverCard
                      key={`new-${item.id}`}
                      item={item}
                      variant="poster"
                      preferReleaseDate
                      onSelect={setSelectedItem}
                    />
                  ))}
                </div>
              </HorizontalScrollRail>
            )}
          </section>
        ) : null}
      </div>

      <DiscoverDetailModal
        item={selectedItem}
        canManageServer={user.canManageServer === true}
        onClose={handleCloseModal}
        onSubscribed={handleSubscribed}
      />
    </div>
  );
}

const DiscoverHero = memo(function DiscoverHero({
  heroSlides,
  kindFilter,
  canManageServer,
  modalOpen,
  tintTargetRef,
  onSelectItem,
}: {
  heroSlides: DiscoverChartItem[];
  kindFilter: KindFilter;
  canManageServer: boolean;
  modalOpen: boolean;
  tintTargetRef: RefObject<HTMLDivElement | null>;
  onSelectItem: (item: DiscoverChartItem) => void;
}) {
  const navigate = useNavigate();
  const theme = useDocumentTheme();
  const [heroIndex, setHeroIndex] = useState(0);
  const [heroHovered, setHeroHovered] = useState(false);
  const [heroFocusWithin, setHeroFocusWithin] = useState(false);
  const [pausedByDot, setPausedByDot] = useState(false);
  const [heroTint, setHeroTint] = useState<LuxRgb | undefined>(undefined);
  const [failedHeroImages, setFailedHeroImages] = useState<ReadonlySet<string>>(() => new Set());
  const [previousBackdrop, setPreviousBackdrop] = useState<PreviousHeroBackdrop | null>(null);
  const backdropRef = useRef<HTMLImageElement>(null);
  const backdropTokenRef = useRef(0);
  const touchStartXRef = useRef<number | null>(null);

  const safeHeroIndex = heroSlides.length ? heroIndex % heroSlides.length : 0;
  const currentHero = heroSlides[safeHeroIndex] ?? heroSlides[0] ?? null;
  const rawHeroImage = currentHero ? (currentHero.backdropUrl || currentHero.posterUrl || undefined) : undefined;
  const heroImage = rawHeroImage && !failedHeroImages.has(rawHeroImage) ? rawHeroImage : undefined;

  useEffect(() => {
    setHeroIndex(0);
    setPausedByDot(false);
    setPreviousBackdrop(null);
  }, [kindFilter, heroSlides.length]);

  const goToSlide = useCallback(
    (targetIndex: number) => {
      if (!heroSlides.length) return;
      const wrapped = (targetIndex + heroSlides.length) % heroSlides.length;
      if (wrapped === safeHeroIndex) return;
      if (heroImage && currentHero) {
        backdropTokenRef.current += 1;
        setPreviousBackdrop({
          id: currentHero.id,
          src: heroImage,
          token: backdropTokenRef.current,
        });
      }
      setPausedByDot(false);
      setHeroIndex(wrapped);
    },
    [currentHero, heroImage, heroSlides.length, safeHeroIndex],
  );

  useEffect(() => {
    if (!previousBackdrop) return undefined;
    const timer = window.setTimeout(() => {
      setPreviousBackdrop((current) => (current?.token === previousBackdrop.token ? null : current));
    }, HERO_FADE_MS);
    return () => window.clearTimeout(timer);
  }, [previousBackdrop]);

  // Preload adjacent hero slides so transitions stay instant without flashes.
  useEffect(() => {
    if (heroSlides.length <= 1 || typeof Image === "undefined") return;
    const nextSlide = heroSlides[(safeHeroIndex + 1) % heroSlides.length];
    const prevSlide = heroSlides[(safeHeroIndex - 1 + heroSlides.length) % heroSlides.length];
    for (const slide of [nextSlide, prevSlide]) {
      const url = slide?.backdropUrl || slide?.posterUrl;
      if (!url || failedHeroImages.has(url)) continue;
      const img = new Image();
      img.decoding = "async";
      img.src = url;
    }
  }, [failedHeroImages, heroSlides, safeHeroIndex]);

  const heroPaused = heroHovered || heroFocusWithin || pausedByDot || modalOpen;

  useEffect(() => {
    if (heroSlides.length <= 1 || heroPaused) return undefined;
    if (typeof window !== "undefined" && window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) {
      return undefined;
    }
    const timer = window.setInterval(() => {
      if (typeof document !== "undefined" && document.hidden) return;
      goToSlide(safeHeroIndex + 1);
    }, HERO_AUTOPLAY_MS);
    return () => window.clearInterval(timer);
  }, [goToSlide, heroPaused, heroSlides.length, safeHeroIndex]);

  // Sample vivid tint from the current hero artwork, matching HomePage's adaptive light/dark ambient tint.
  useEffect(() => {
    if (!heroImage) {
      setHeroTint(undefined);
      return;
    }
    const cached = cachedPosterTint(heroImage);
    if (cached !== undefined) {
      setHeroTint(cached);
      return;
    }
    const element = backdropRef.current;
    if (element && element.complete && element.naturalWidth > 0 && imageElementMatchesUrl(element, heroImage)) {
      setHeroTint(sampleImageElementTint(element, heroImage));
    }
  }, [heroImage]);

  useEffect(() => {
    const target = tintTargetRef.current;
    if (!target) return;
    const palette = resolvePosterTintPalette(heroTint, theme);
    target.style.setProperty("--lux-hero-tint-top", rgbToHex(palette.top));
    target.style.setProperty("--lux-hero-tint-bottom", rgbToHex(palette.bottom));
    target.style.setProperty("--lux-hero-tint-glow", rgbToHex(palette.glow));
  }, [heroTint, theme, tintTargetRef]);

  const markHeroImageFailed = useCallback((url: string) => {
    setFailedHeroImages((current) => {
      if (current.has(url)) return current;
      const next = new Set(current);
      next.add(url);
      return next;
    });
  }, []);

  const handleHeroKeyDown = useCallback((event: KeyboardEvent<HTMLElement>) => {
    if (heroSlides.length < 2) return;
    if (event.target instanceof Element && event.target.closest("input, textarea, select")) return;
    if (event.key === "ArrowLeft") {
      event.preventDefault();
      goToSlide(safeHeroIndex - 1);
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      goToSlide(safeHeroIndex + 1);
    }
  }, [goToSlide, heroSlides.length, safeHeroIndex]);

  if (!currentHero) return null;

  const heroTitleClassName = `lux-hero-title lux-hero-title--${discoverHeroTitleScale(currentHero.title)}`;
  const heroGenreSummary = currentHero.genres?.filter(Boolean).slice(0, 2).join(" / ");
  const heroTypeLabel = currentHero.kind === "movie" ? "电影" : "剧集";
  const heroTypeWithGenres = heroGenreSummary ? `${heroTypeLabel} · ${heroGenreSummary}` : heroTypeLabel;
  const heroRatingText =
    typeof currentHero.rating === "number" && Number.isFinite(currentHero.rating) && currentHero.rating > 0
      ? currentHero.rating.toFixed(1)
      : undefined;

  return (
    <section
      className="lux-hero lux-discover-hero"
      aria-label="精选热门榜单"
      aria-roledescription="carousel"
      onPointerEnter={(event) => {
        if (event.pointerType === "mouse") setHeroHovered(true);
      }}
      onPointerLeave={(event) => {
        if (event.pointerType === "mouse") setHeroHovered(false);
      }}
      onFocus={(event) => {
        setHeroFocusWithin(isKeyboardFocus(event.target));
      }}
      onBlur={(event) => {
        const nextFocus = event.relatedTarget;
        if (!(nextFocus instanceof Node) || !event.currentTarget.contains(nextFocus)) {
          setHeroFocusWithin(false);
        }
      }}
      onKeyDown={handleHeroKeyDown}
      onTouchStart={(event) => {
        touchStartXRef.current = event.touches[0]?.clientX ?? null;
      }}
      onTouchEnd={(event) => {
        const startX = touchStartXRef.current;
        const endX = event.changedTouches[0]?.clientX ?? null;
        touchStartXRef.current = null;
        if (startX == null || endX == null || heroSlides.length <= 1) return;
        const delta = endX - startX;
        if (delta < -42) {
          goToSlide(safeHeroIndex + 1);
        } else if (delta > 42) {
          goToSlide(safeHeroIndex - 1);
        }
      }}
    >
      <div className="lux-hero-art-stage" aria-hidden="true">
        {previousBackdrop && !failedHeroImages.has(previousBackdrop.src) ? (
          <img
            key={`prev-${previousBackdrop.id}-${previousBackdrop.token}`}
            src={previousBackdrop.src}
            alt=""
            aria-hidden="true"
            decoding="async"
            className="lux-hero-backdrop lux-hero-backdrop-previous"
            onError={() => markHeroImageFailed(previousBackdrop.src)}
          />
        ) : null}
        {heroImage ? (
          <img
            ref={backdropRef}
            key={`backdrop-${currentHero.id}-${heroImage}`}
            src={heroImage}
            alt=""
            decoding="async"
            fetchPriority="high"
            className="lux-hero-backdrop lux-hero-backdrop-animated"
            onLoad={(event) => {
              if (!imageElementMatchesUrl(event.currentTarget, heroImage)) return;
              setHeroTint(sampleImageElementTint(event.currentTarget, heroImage));
            }}
            onError={() => {
              markHeroImageFailed(heroImage);
              setHeroTint(undefined);
            }}
          />
        ) : (
          <div className="lux-hero-backdrop lux-hero-backdrop-empty" />
        )}
      </div>
      <div className="lux-hero-overlay" aria-hidden="true" />

      <button
        type="button"
        className="lux-hero-card-link lux-discover-hero-surface-btn"
        aria-label={`查看 ${currentHero.title} 详情`}
        onClick={() => onSelectItem(currentHero)}
      />

      {heroSlides.length > 1 ? (
        <div className="lux-hero-arrows">
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--prev"
            aria-label="上一部推荐"
            onClick={() => goToSlide(safeHeroIndex - 1)}
          >
            <ChevronLeft size={20} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="lux-hero-arrow lux-hero-arrow--next"
            aria-label="下一部推荐"
            onClick={() => goToSlide(safeHeroIndex + 1)}
          >
            <ChevronRight size={20} aria-hidden="true" />
          </button>
        </div>
      ) : null}

      <div
        key={currentHero.id}
        className="lux-hero-copy lux-hero-copy-animated lux-discover-hero-copy"
        role="group"
        aria-roledescription="slide"
        aria-label={`第 ${safeHeroIndex + 1} 条热门，共 ${heroSlides.length} 条：${currentHero.title}`}
      >
        <div className="lux-eyebrow lux-discover-hero-kicker">
          <span className="lux-discover-hero-rank-dot" aria-hidden="true" />
          <span>本周热门 TOP {currentHero.rank}</span>
        </div>

        <h1 className={heroTitleClassName}>
          <span className="lux-hero-title-text">{currentHero.title}</span>
        </h1>

        <div className="lux-hero-meta">
          {currentHero.year ? <span>{currentHero.year}</span> : null}
          {heroTypeWithGenres ? <span>{heroTypeWithGenres}</span> : null}
        </div>

        {heroRatingText ? (
          <div className="lux-hero-ratings" aria-label={`评分 ${heroRatingText}`}>
            <span className="lux-rating-badge">
              <i className="lux-hero-rating-star" aria-hidden="true">★</i>
              <strong>{heroRatingText}</strong>
              <small>{currentHero.tmdbId ? "TMDB" : "评分"}</small>
            </span>
          </div>
        ) : null}

        {currentHero.overview ? <p>{currentHero.overview}</p> : null}

        <div className="lux-discover-hero-actions">
          {currentHero.localItemId ? (
            <button
              type="button"
              className="lux-button lux-button-compact lux-button-primary lux-discover-hero-action"
              onClick={() => navigate(`/items/${encodeURIComponent(currentHero.localItemId!)}`)}
            >
              <Play size={13} fill="currentColor" aria-hidden="true" />
              <span>立即查看</span>
            </button>
          ) : canManageServer ? (
            <button
              type="button"
              className="lux-button lux-button-compact lux-button-primary lux-discover-hero-action"
              onClick={() => onSelectItem(currentHero)}
            >
              {currentHero.subscribed ? (
                <Check size={14} aria-hidden="true" />
              ) : (
                <Plus size={14} aria-hidden="true" />
              )}
              <span>{currentHero.subscribed ? "已订阅" : "订阅追更"}</span>
            </button>
          ) : null}

          <button
            type="button"
            className="lux-button lux-button-compact lux-button-glass lux-discover-hero-action"
            onClick={() => onSelectItem(currentHero)}
          >
            <Info size={14} aria-hidden="true" />
            <span>查看详情</span>
          </button>
        </div>
      </div>

      {heroSlides.length > 1 ? (
        <div className="lux-hero-carousel-controls" aria-label="热门轮播切换">
          <div className="lux-hero-dots">
            {heroSlides.map((slide, index) => {
              const isActive = index === safeHeroIndex;
              const dotSize = `${discoverDotDiameterPx(index - safeHeroIndex)}px`;
              return (
                <button
                  key={slide.id}
                  type="button"
                  aria-current={isActive ? "true" : undefined}
                  aria-pressed={isActive ? pausedByDot : undefined}
                  aria-label={`切换到 ${slide.title}`}
                  style={{ "--lux-hero-dot-size": dotSize } as CSSProperties}
                  className={
                    isActive
                      ? heroPaused
                        ? "lux-hero-dot is-active is-paused"
                        : "lux-hero-dot is-active"
                      : "lux-hero-dot"
                  }
                  onClick={() => {
                    if (isActive) {
                      setPausedByDot((current) => !current);
                    } else {
                      goToSlide(index);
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

type DiscoverCardProps = {
  item: DiscoverChartItem;
  variant: "poster" | "landscape";
  showPlatformCount?: boolean;
  preferReleaseDate?: boolean;
  onSelect: (item: DiscoverChartItem) => void;
};

const DiscoverCard = memo(function DiscoverCard({
  item,
  variant,
  showPlatformCount = false,
  preferReleaseDate = false,
  onSelect,
}: DiscoverCardProps) {
  const [imgFailed, setImgFailed] = useState(false);
  const src = variant === "landscape"
    ? (item.backdropUrl || item.posterUrl)
    : (item.posterUrl || item.backdropUrl);
  const KindIcon = item.kind === "movie" ? Film : Tv;

  const rankClass =
    item.rank === 1
      ? "lux-discover-rank-badge is-top-1"
      : item.rank === 2
        ? "lux-discover-rank-badge is-top-2"
        : item.rank === 3
          ? "lux-discover-rank-badge is-top-3"
          : "lux-discover-rank-badge";

  const subtitleParts: string[] = [];
  if (preferReleaseDate && item.releaseDate) {
    subtitleParts.push(item.releaseDate);
  } else if (item.year) {
    subtitleParts.push(String(item.year));
  }
  if (showPlatformCount && item.platforms.length > 1) {
    subtitleParts.push(`${item.platforms.length} 平台热播`);
  } else if (item.heatLabel) {
    subtitleParts.push(item.heatLabel);
  } else {
    subtitleParts.push(item.kind === "movie" ? "电影" : "剧集");
  }

  return (
    <button
      type="button"
      className={
        variant === "landscape"
          ? "lux-discover-card lux-discover-card--landscape"
          : "lux-discover-card lux-discover-card--poster"
      }
      onClick={() => onSelect(item)}
    >
      <div className="lux-discover-card-art">
        {src && !imgFailed ? (
          <img
            src={src}
            alt={item.title}
            loading="lazy"
            decoding="async"
            className="lux-discover-card-img"
            onError={() => setImgFailed(true)}
          />
        ) : (
          <div className="lux-discover-card-placeholder">
            <KindIcon size={22} aria-hidden="true" />
            <span>{item.title}</span>
          </div>
        )}

        <span className={rankClass} aria-label={`排名第 ${item.rank}`}>
          #{item.rank}
        </span>

        {item.rating != null && item.rating > 0 ? (
          <span className="lux-rating" aria-label={`评分 ${item.rating.toFixed(1)}`}>
            <strong>{item.rating.toFixed(1)}</strong>
          </span>
        ) : null}

        {item.localItemId ? (
          <span className="lux-discover-status-badge is-owned">
            <span className="lux-discover-status-dot" aria-hidden="true" />
            <span>已入库</span>
          </span>
        ) : item.subscribed ? (
          <span className="lux-discover-status-badge is-subscribed">
            <span className="lux-discover-status-dot" aria-hidden="true" />
            <span>已订阅</span>
          </span>
        ) : null}
      </div>

      <div className="lux-discover-card-info">
        <strong className="lux-discover-card-title">{item.title}</strong>
        <span className="lux-discover-card-sub">{subtitleParts.join(" · ")}</span>
      </div>
    </button>
  );
});

function discoverHeroTitleScale(title: string): "default" | "compact" | "small" {
  const length = title.trim().length;
  if (length >= 26) return "small";
  if (length >= 14) return "compact";
  return "default";
}

function discoverDotDiameterPx(distance: number): number {
  const safeDistance = Math.max(0, Math.abs(distance));
  const raw = 8 - 0.8 * safeDistance;
  return Math.max(5, Math.round(raw * 10) / 10);
}

function isKeyboardFocus(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return true;
  try {
    return target.matches(":focus-visible");
  } catch {
    return true;
  }
}

function imageElementMatchesUrl(element: HTMLImageElement, expectedUrl: string): boolean {
  if (element.getAttribute("src") !== expectedUrl) return false;
  const currentSrc = element.currentSrc;
  if (!currentSrc) return true;
  if (currentSrc === expectedUrl || currentSrc === element.src) return true;
  try {
    return currentSrc === new URL(expectedUrl, window.location.href).href;
  } catch {
    return false;
  }
}

function formatUpdatedTime(iso: string | undefined): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" });
}
