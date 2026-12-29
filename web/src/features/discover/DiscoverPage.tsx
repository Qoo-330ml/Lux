import {
  Check,
  ChevronLeft,
  ChevronRight,
  Film,
  Info,
  Play,
  Plus,
  RefreshCw,
  Star,
  Tv,
} from "lucide-react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { Link, useNavigate } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import type {
  DiscoverChartItem,
  DiscoverChartList,
  DiscoverChartsResponse,
  LuxUser,
} from "../../lib/api/types";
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

const HERO_AMBIENT_PALETTES = [
  { top: "#1c2436", bottom: "#0b0e16", glow: "rgba(96, 165, 250, 0.34)" },
  { top: "#2c1d2e", bottom: "#0e0a12", glow: "rgba(217, 70, 239, 0.30)" },
  { top: "#192b2a", bottom: "#0a1111", glow: "rgba(45, 212, 191, 0.30)" },
  { top: "#2e2219", bottom: "#110d09", glow: "rgba(251, 146, 60, 0.30)" },
  { top: "#1e2238", bottom: "#0b0d17", glow: "rgba(129, 140, 248, 0.32)" },
];

export function DiscoverPage({ user }: { user: LuxUser }) {
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const [kindFilter, setKindFilter] = useState<KindFilter>("all");
  const [activeCnPlatform, setActiveCnPlatform] = useState<string>("cn_all");
  const [heroIndex, setHeroIndex] = useState(0);
  const [heroPaused, setHeroPaused] = useState(false);
  const [expandedSections, setExpandedSections] = useState<Record<string, boolean>>({});
  const [selectedItem, setSelectedItem] = useState<DiscoverChartItem | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const touchStartXRef = useRef<number | null>(null);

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

  const filterItems = (items: DiscoverChartItem[] | undefined): DiscoverChartItem[] => {
    if (!items) return [];
    if (kindFilter === "all") return items;
    return items.filter((item) => item.kind === kindFilter);
  };

  const trendingItems = useMemo(
    () => filterItems(listsById.get("trending")?.items),
    [listsById, kindFilter],
  );
  const hotItems = useMemo(
    () => filterItems(listsById.get("hot")?.items),
    [listsById, kindFilter],
  );
  const newItems = useMemo(
    () => filterItems(listsById.get("new")?.items),
    [listsById, kindFilter],
  );
  const cnActiveItems = useMemo(
    () => filterItems(listsById.get(activeCnPlatform)?.items),
    [listsById, activeCnPlatform, kindFilter],
  );

  // Hero slides: prefer `trending` top 5; gracefully fall back to `cn_all` top 5 when TMDb is unconfigured.
  const heroSlides = useMemo(() => {
    const primary = trendingItems.slice(0, 5);
    if (primary.length > 0) return primary;
    return filterItems(listsById.get("cn_all")?.items).slice(0, 5);
  }, [trendingItems, listsById, kindFilter]);

  useEffect(() => {
    setHeroIndex(0);
  }, [kindFilter, heroSlides.length]);

  useEffect(() => {
    if (heroSlides.length <= 1 || heroPaused || selectedItem) return;
    const timer = window.setInterval(() => {
      setHeroIndex((prev) => (prev + 1) % heroSlides.length);
    }, 6500);
    return () => window.clearInterval(timer);
  }, [heroSlides.length, heroPaused, selectedItem]);

  const currentHero = heroSlides[heroIndex] ?? heroSlides[0] ?? null;
  const heroPalette = HERO_AMBIENT_PALETTES[heroIndex % HERO_AMBIENT_PALETTES.length];
  const rootStyle = {
    "--lux-discover-tint-top": heroPalette.top,
    "--lux-discover-tint-bottom": heroPalette.bottom,
    "--lux-discover-tint-glow": heroPalette.glow,
  } as CSSProperties;

  const toggleExpand = (sectionId: string) => {
    setExpandedSections((prev) => ({ ...prev, [sectionId]: !prev[sectionId] }));
  };

  const handleRefresh = async () => {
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
  };

  const handleSubscribed = (
    tmdbId: number,
    kind: DiscoverChartItem["kind"],
    subscriptionId?: number,
  ) => {
    queryClient.setQueryData<DiscoverChartsResponse | undefined>(
      queryKeys.discoverCharts("zh-CN"),
      (current) => {
        if (!current) return current;
        return {
          ...current,
          lists: current.lists.map((list) => ({
            ...list,
            items: list.items.map((entry) =>
              entry.tmdbId === tmdbId && entry.kind === kind
                ? { ...entry, subscribed: true, subscriptionId: subscriptionId ?? entry.subscriptionId }
                : entry,
            ),
          })),
        };
      },
    );
    setSelectedItem((current) =>
      current && current.tmdbId === tmdbId && current.kind === kind
        ? { ...current, subscribed: true, subscriptionId: subscriptionId ?? current.subscriptionId }
        : current,
    );
  };

  const updatedLabel = formatUpdatedTime(chartsQuery.data?.updatedAt);
  const isInitialLoading = chartsQuery.isPending && !chartsQuery.data;

  return (
    <div className="lux-discover" style={rootStyle}>
      <div className="lux-discover-tint-bg" aria-hidden="true" />

      {isInitialLoading ? (
        <div className="lux-discover-skeleton-hero" aria-busy="true" aria-label="正在加载发现榜单" />
      ) : currentHero ? (
        <section
          className="lux-discover-hero"
          aria-label="精选热门榜单"
          onMouseEnter={() => setHeroPaused(true)}
          onMouseLeave={() => setHeroPaused(false)}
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
              setHeroIndex((prev) => (prev + 1) % heroSlides.length);
            } else if (delta > 42) {
              setHeroIndex((prev) => (prev - 1 + heroSlides.length) % heroSlides.length);
            }
          }}
        >
          <div className="lux-discover-hero-stage" aria-hidden="true">
            {currentHero.backdropUrl || currentHero.posterUrl ? (
              <img
                key={currentHero.id}
                src={currentHero.backdropUrl || currentHero.posterUrl || undefined}
                alt=""
                className="lux-discover-hero-backdrop"
              />
            ) : (
              <div className="lux-discover-hero-backdrop-fallback" />
            )}
          </div>
          <div className="lux-discover-hero-scrim" aria-hidden="true" />

          {heroSlides.length > 1 ? (
            <>
              <button
                type="button"
                className="lux-discover-hero-nav lux-discover-hero-nav--prev"
                aria-label="上一部推荐"
                onClick={() =>
                  setHeroIndex((prev) => (prev - 1 + heroSlides.length) % heroSlides.length)
                }
              >
                <ChevronLeft size={20} />
              </button>
              <button
                type="button"
                className="lux-discover-hero-nav lux-discover-hero-nav--next"
                aria-label="下一部推荐"
                onClick={() => setHeroIndex((prev) => (prev + 1) % heroSlides.length)}
              >
                <ChevronRight size={20} />
              </button>
            </>
          ) : null}

          <div className="lux-discover-hero-content">
            <div className="lux-discover-hero-kicker">
              <span className="lux-discover-hero-rank-dot" aria-hidden="true" />
              <span>本周热门 TOP {currentHero.rank}</span>
            </div>

            <h1 className="lux-discover-hero-title">{currentHero.title}</h1>

            <div className="lux-discover-hero-meta">
              <span>{currentHero.kind === "movie" ? "电影" : "剧集"}</span>
              {currentHero.year ? <span>{currentHero.year}</span> : null}
              {currentHero.rating != null ? (
                <span className="lux-discover-hero-rating">
                  <Star size={13} fill="currentColor" aria-hidden="true" />
                  {currentHero.rating.toFixed(1)}
                </span>
              ) : null}
              {currentHero.genres.slice(0, 3).map((genre) => (
                <span key={genre} className="lux-discover-hero-genre">
                  {genre}
                </span>
              ))}
            </div>

            {currentHero.overview ? (
              <p className="lux-discover-hero-overview">{currentHero.overview}</p>
            ) : null}

            <div className="lux-discover-hero-actions">
              {currentHero.localItemId ? (
                <button
                  type="button"
                  className="lux-discover-hero-btn lux-discover-hero-btn--primary"
                  onClick={() => navigate(`/items/${encodeURIComponent(currentHero.localItemId!)}`)}
                >
                  <Play size={15} fill="currentColor" />
                  <span>立即查看</span>
                </button>
              ) : user.canManageServer ? (
                <button
                  type="button"
                  className="lux-discover-hero-btn lux-discover-hero-btn--primary"
                  onClick={() => setSelectedItem(currentHero)}
                >
                  {currentHero.subscribed ? <Check size={15} /> : <Plus size={15} />}
                  <span>{currentHero.subscribed ? "已订阅" : "订阅追更"}</span>
                </button>
              ) : null}

              <button
                type="button"
                className="lux-discover-hero-btn lux-discover-hero-btn--glass"
                onClick={() => setSelectedItem(currentHero)}
              >
                <Info size={15} />
                <span>查看详情</span>
              </button>
            </div>

            {heroSlides.length > 1 ? (
              <div className="lux-discover-hero-dots" role="tablist" aria-label="热门轮播切换">
                {heroSlides.map((slide, index) => (
                  <button
                    key={slide.id}
                    type="button"
                    role="tab"
                    aria-selected={index === heroIndex}
                    aria-label={`切换到 ${slide.title}`}
                    className={
                      index === heroIndex
                        ? "lux-discover-hero-dot is-active"
                        : "lux-discover-hero-dot"
                    }
                    onClick={() => setHeroIndex(index)}
                  />
                ))}
              </div>
            ) : null}
          </div>
        </section>
      ) : null}

      <div className="lux-discover-body">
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
                size={14}
                className={refreshing || chartsQuery.isFetching ? "lux-discover-spin" : undefined}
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
        {(isInitialLoading || hotItems.length > 0) ? (
          <section className="lux-discover-section" aria-label="全网热播">
            <div className="lux-discover-section-head">
              <h2 className="lux-discover-section-title">全网热播</h2>
              {hotItems.length > 6 ? (
                <button
                  type="button"
                  className="lux-discover-expand-btn"
                  onClick={() => toggleExpand("hot")}
                >
                  <span>{expandedSections.hot ? "收起" : "展开全部"}</span>
                  <ChevronRight size={15} />
                </button>
              ) : null}
            </div>
            {isInitialLoading ? (
              <div className="lux-discover-grid--poster">
                {Array.from({ length: 6 }).map((_, idx) => (
                  <div key={idx} className="lux-discover-skeleton-card" />
                ))}
              </div>
            ) : (
              <div
                className={
                  expandedSections.hot
                    ? "lux-discover-grid--landscape"
                    : "lux-discover-rail lux-discover-rail--landscape"
                }
              >
                {hotItems.map((item) => (
                  <DiscoverCard
                    key={`hot-${item.id}`}
                    item={item}
                    variant="landscape"
                    onSelect={setSelectedItem}
                  />
                ))}
              </div>
            )}
          </section>
        ) : null}

        {/* 2. 国内热播榜 + 6 平台胶囊切换（移动端默认 3 列海报墙） */}
        <section className="lux-discover-section" aria-label="国内热播榜">
          <div className="lux-discover-section-head">
            <h2 className="lux-discover-section-title">国内热播榜</h2>
            {cnActiveItems.length > 12 ? (
              <button
                type="button"
                className="lux-discover-expand-btn"
                onClick={() => toggleExpand("cn")}
              >
                <span>{expandedSections.cn ? "收起" : `全部 ${cnActiveItems.length} 部`}</span>
                <ChevronRight size={15} />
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
          <section className="lux-discover-section" aria-label="本周热门趋势">
            <div className="lux-discover-section-head">
              <h2 className="lux-discover-section-title">本周热门趋势</h2>
              {trendingItems.length > 6 ? (
                <button
                  type="button"
                  className="lux-discover-expand-btn"
                  onClick={() => toggleExpand("trending")}
                >
                  <span>{expandedSections.trending ? "收起" : "展开全部"}</span>
                  <ChevronRight size={15} />
                </button>
              ) : null}
            </div>
            <div
              className={
                expandedSections.trending
                  ? "lux-discover-grid--poster"
                  : "lux-discover-rail lux-discover-rail--poster"
              }
            >
              {trendingItems.map((item) => (
                <DiscoverCard
                  key={`trending-${item.id}`}
                  item={item}
                  variant="poster"
                  onSelect={setSelectedItem}
                />
              ))}
            </div>
          </section>
        ) : null}

        {/* 4. 最新上线 */}
        {newItems.length > 0 ? (
          <section className="lux-discover-section" aria-label="最新上线">
            <div className="lux-discover-section-head">
              <h2 className="lux-discover-section-title">最新上线</h2>
              {newItems.length > 6 ? (
                <button
                  type="button"
                  className="lux-discover-expand-btn"
                  onClick={() => toggleExpand("new")}
                >
                  <span>{expandedSections.new ? "收起" : "展开全部"}</span>
                  <ChevronRight size={15} />
                </button>
              ) : null}
            </div>
            <div
              className={
                expandedSections.new
                  ? "lux-discover-grid--poster"
                  : "lux-discover-rail lux-discover-rail--poster"
              }
            >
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
          </section>
        ) : null}
      </div>

      <DiscoverDetailModal
        item={selectedItem}
        canManageServer={user.canManageServer === true}
        onClose={() => setSelectedItem(null)}
        onSubscribed={handleSubscribed}
      />
    </div>
  );
}

type DiscoverCardProps = {
  item: DiscoverChartItem;
  variant: "poster" | "landscape";
  showPlatformCount?: boolean;
  preferReleaseDate?: boolean;
  onSelect: (item: DiscoverChartItem) => void;
};

function DiscoverCard({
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
            className="lux-discover-card-img"
            onError={() => setImgFailed(true)}
          />
        ) : (
          <div className="lux-discover-card-placeholder">
            <KindIcon size={22} />
            <span>{item.title}</span>
          </div>
        )}

        <span className={rankClass}>{item.rank}</span>

        {item.rating != null ? (
          <span className="lux-discover-rating-badge">{item.rating.toFixed(1)}</span>
        ) : null}

        {item.localItemId ? (
          <span className="lux-discover-status-badge is-owned">已入库</span>
        ) : item.subscribed ? (
          <span className="lux-discover-status-badge is-subscribed">已订阅</span>
        ) : null}
      </div>

      <div className="lux-discover-card-info">
        <span className="lux-discover-card-title">{item.title}</span>
        <span className="lux-discover-card-sub">{subtitleParts.join(" · ")}</span>
      </div>
    </button>
  );
}

function formatUpdatedTime(iso: string | undefined): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  return date.toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" });
}
