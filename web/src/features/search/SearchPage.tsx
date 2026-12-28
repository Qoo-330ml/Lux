import "./search.css";
import { useInfiniteQuery, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowRight, Clock, Search, UserRound, X } from "lucide-react";
import { FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { apiFetch } from "@/lib/utils";
import type { DiscoverCard } from "@/pages/subscriptions/types";
import { api, ApiError } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import {
  GLOBAL_COLLECTION_LIBRARY_ID,
  type Library,
  type MediaActor,
  type MediaItem,
} from "../../lib/api/types";
import { BrowsePageHeader } from "../../components/layout/BrowsePageHeader";
import { MediaCard } from "../home/media";
import { LibraryGrid } from "../library/LibraryGrid";
import { LuxTextField } from "../../components/ui";
import {
  addRecentSearch,
  clearRecentSearches,
  loadRecentSearches,
  removeRecentSearch,
} from "./recent-searches";
import { buildKeywordResourceCard, SearchDiscoverSection } from "./SearchDiscoverSection";

type SearchFilterKind = "all" | "people" | "discover" | "MOVIE" | "SERIES" | "BOX_SET" | "EPISODE" | "OTHER";

const FILTER_ORDER: Array<{ id: Exclude<SearchFilterKind, "all" | "people" | "discover">; label: string }> = [
  { id: "MOVIE", label: "电影" },
  { id: "SERIES", label: "剧集" },
  { id: "BOX_SET", label: "合集" },
  { id: "EPISODE", label: "单集" },
  { id: "OTHER", label: "其他" },
];

const CONTROL_CHARS_RE = /[\u0000-\u001f\u007f-\u009f]/;

/**
 * Mirrors backend `is_valid_person_lookup` so searching media titles like `Fate/Zero`
 * does not send guaranteed-400 people queries, waste retries, or mask empty states.
 */
export function isValidPeopleSearchQuery(raw: string): boolean {
  const trimmed = raw.trim();
  if (!trimmed || trimmed === "." || trimmed === "..") return false;
  if (trimmed.includes("/") || trimmed.includes("\\")) return false;
  if (CONTROL_CHARS_RE.test(trimmed)) return false;
  const byteLength = typeof TextEncoder !== "undefined"
    ? new TextEncoder().encode(trimmed).length
    : trimmed.length;
  return byteLength <= 128;
}

function classifyMediaItem(item: MediaItem): Exclude<SearchFilterKind, "all" | "people" | "discover"> {
  switch (item.itemType) {
    case "MOVIE":
      return "MOVIE";
    case "SERIES":
    case "SEASON":
      return "SERIES";
    case "BOX_SET":
      return "BOX_SET";
    case "EPISODE":
      return "EPISODE";
    default:
      return "OTHER";
  }
}

function libraryKindLabel(library: Library): string {
  if (library.id === GLOBAL_COLLECTION_LIBRARY_ID) return "合集";
  switch (library.kind) {
    case "MOVIE":
      return "电影";
    case "SERIES":
      return "剧集";
    case "HOMEVIDEOS":
      return "家庭视频";
    default:
      return "混合媒体";
  }
}

export function SearchPage() {
  const queryClient = useQueryClient();
  const [params, setParams] = useSearchParams();
  const initial = params.get("q") ?? "";
  const trimmedInitial = initial.trim();
  const session = useQuery({
    queryKey: queryKeys.me,
    queryFn: () => api.me(),
    enabled: false,
  });
  const userId = session.data?.user?.id;
  const canManageServer = Boolean(session.data?.user?.canManageServer);
  const prevUserIdRef = useRef<string | undefined>(userId);
  const [query, setQuery] = useState(initial);
  const [activeFilter, setActiveFilter] = useState<SearchFilterKind>("all");
  const [recentTerms, setRecentTerms] = useState<string[]>(() => loadRecentSearches(userId));
  const [directResourceMedia, setDirectResourceMedia] = useState<DiscoverCard | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    setQuery(initial);
    setActiveFilter("all");
  }, [initial]);

  useEffect(() => {
    const userChanged = prevUserIdRef.current !== userId;
    prevUserIdRef.current = userId;
    if (userChanged || userId) {
      setRecentTerms(loadRecentSearches(userId));
    }
  }, [initial, userId]);

  const peopleSearchEnabled = trimmedInitial.length > 0 && isValidPeopleSearchQuery(trimmedInitial);

  const result = useInfiniteQuery({
    queryKey: queryKeys.search(initial),
    queryFn: ({ pageParam }) => api.search(initial, pageParam),
    initialPageParam: 1,
    enabled: trimmedInitial.length > 0,
    getNextPageParam: (lastPage, allPages) => {
      if (typeof lastPage.hasNext === "boolean") {
        return lastPage.hasNext ? (lastPage.page ?? allPages.length) + 1 : undefined;
      }
      const page = lastPage.page ?? allPages.length;
      const pageSize = lastPage.pageSize ?? 24;
      const total = lastPage.total ?? 0;
      return (lastPage.items?.length ?? 0) > 0 && page * pageSize < total ? page + 1 : undefined;
    },
  });

  const people = useInfiniteQuery({
    queryKey: queryKeys.peopleSearch(initial),
    queryFn: async ({ pageParam }) => {
      try {
        return await api.searchPeople(initial, pageParam);
      } catch (error) {
        if (error instanceof ApiError && error.status === 400) {
          return { items: [], total: 0, page: pageParam, pageSize: 12, hasNext: false };
        }
        throw error;
      }
    },
    initialPageParam: 1,
    enabled: peopleSearchEnabled,
    getNextPageParam: (lastPage, allPages) => {
      if (typeof lastPage.hasNext === "boolean") {
        return lastPage.hasNext ? (lastPage.page ?? allPages.length) + 1 : undefined;
      }
      const page = lastPage.page ?? allPages.length;
      const pageSize = lastPage.pageSize ?? 12;
      const total = lastPage.total ?? 0;
      const loadedCount = allPages.reduce((sum, entry) => sum + (entry.items?.length ?? 0), 0);
      return (lastPage.items?.length ?? 0) > 0 && loadedCount < total && page * pageSize < total
        ? page + 1
        : undefined;
    },
  });

  const discoverSearchEnabled = canManageServer && trimmedInitial.length > 0;
  const discover = useQuery({
    queryKey: queryKeys.discoverSearch(trimmedInitial),
    queryFn: async () => {
      const res = await apiFetch(`/api/discover/search?q=${encodeURIComponent(trimmedInitial)}&kind=multi`);
      const data = await res.json().catch(() => ({}));
      if (!res.ok) {
        throw new Error(typeof data?.error === "string" && data.error ? data.error : "全网影视检索失败");
      }
      return Array.isArray(data?.results) ? (data.results as DiscoverCard[]) : [];
    },
    enabled: discoverSearchEnabled,
    staleTime: 60_000,
    retry: false,
  });

  const libraries = useQuery({
    queryKey: queryKeys.libraries,
    queryFn: () => api.libraries(),
    enabled: trimmedInitial.length === 0,
    staleTime: 60_000,
    retry: false,
  });

  const mediaItems = useMemo(() => {
    const seen = new Set<string>();
    const items: MediaItem[] = [];
    for (const page of result.data?.pages ?? []) {
      for (const item of page.items ?? []) {
        if (seen.has(item.id)) continue;
        seen.add(item.id);
        items.push(item);
      }
    }
    return items;
  }, [result.data]);

  const peopleItems = useMemo(() => {
    if (!peopleSearchEnabled) return [];
    const seen = new Set<string>();
    const items: MediaActor[] = [];
    for (const page of people.data?.pages ?? []) {
      for (const person of page.items ?? []) {
        const key = `${person.provider ?? "local"}-${person.id}`;
        if (seen.has(key)) continue;
        seen.add(key);
        items.push(person);
      }
    }
    return items;
  }, [people.data, peopleSearchEnabled]);

  const mediaTotal = Math.max(result.data?.pages[0]?.total ?? mediaItems.length, mediaItems.length);
  const peopleTotal = peopleSearchEnabled
    ? Math.max(people.data?.pages[0]?.total ?? peopleItems.length, peopleItems.length)
    : 0;
  const hasMoreMedia = Boolean(result.hasNextPage) || mediaItems.length < mediaTotal;
  const hasMorePeople = peopleSearchEnabled && (Boolean(people.hasNextPage) || peopleItems.length < peopleTotal);

  const discoverItems = useMemo(
    () => (discoverSearchEnabled ? (discover.data ?? []) : []),
    [discover.data, discoverSearchEnabled],
  );
  const discoverPending = discoverSearchEnabled && discover.isPending;
  const discoverErrorMessage = discoverSearchEnabled && discover.error
    ? (discover.error instanceof Error ? discover.error.message : String(discover.error))
    : null;

  const peopleInvalidQueryError = people.error instanceof ApiError && people.error.status === 400;
  const hasPeopleError = peopleSearchEnabled && Boolean(people.error) && !peopleInvalidQueryError;
  const mediaPending = trimmedInitial.length > 0 && result.isPending;
  const peoplePending = peopleSearchEnabled && people.isPending;
  const isAnyPending = mediaPending || peoplePending;
  const hasAnyResults = peopleItems.length > 0 || mediaItems.length > 0;
  const hasDiscoverResults = discoverItems.length > 0;
  const showSkeleton = isAnyPending && !hasAnyResults && !hasDiscoverResults;

  const filterPills = useMemo(() => {
    const counts = new Map<Exclude<SearchFilterKind, "all" | "people" | "discover">, number>();
    for (const item of mediaItems) {
      const bucket = classifyMediaItem(item);
      counts.set(bucket, (counts.get(bucket) ?? 0) + 1);
    }

    const categories: Array<{ id: SearchFilterKind; label: string; countText: string; title?: string }> = [];
    if (peopleItems.length > 0) {
      categories.push({ id: "people", label: "人物", countText: String(peopleTotal) });
    }
    for (const entry of FILTER_ORDER) {
      const count = counts.get(entry.id) ?? 0;
      if (count > 0) {
        categories.push({
          id: entry.id,
          label: entry.label,
          countText: hasMoreMedia ? `${count}+` : String(count),
          title: hasMoreMedia ? `${entry.label}：当前已加载 ${count} 项，加载更多可查看全部结果` : undefined,
        });
      }
    }
    if (discoverItems.length > 0) {
      categories.push({ id: "discover", label: "全网发现", countText: String(discoverItems.length) });
    }
    if (categories.length < 2) return [];
    return [
      { id: "all" as const, label: "全部", countText: String(peopleTotal + mediaTotal + discoverItems.length) },
      ...categories,
    ];
  }, [discoverItems.length, hasMoreMedia, mediaItems, mediaTotal, peopleItems.length, peopleTotal]);

  const effectiveFilter = filterPills.some((pill) => pill.id === activeFilter) ? activeFilter : "all";
  const showPeople = peopleItems.length > 0 && (effectiveFilter === "all" || effectiveFilter === "people");
  const showDiscover =
    discoverSearchEnabled
    && (effectiveFilter === "all" || effectiveFilter === "discover")
    && (discoverPending || hasDiscoverResults || Boolean(discoverErrorMessage));
  const visibleMedia = useMemo(() => {
    if (effectiveFilter === "people" || effectiveFilter === "discover") return [];
    if (effectiveFilter === "all") return mediaItems;
    return mediaItems.filter((item) => classifyMediaItem(item) === effectiveFilter);
  }, [effectiveFilter, mediaItems]);

  const showNoMatches =
    !isAnyPending
    && !discoverPending
    && trimmedInitial.length > 0
    && !hasAnyResults
    && !hasDiscoverResults
    && !discoverErrorMessage
    && !result.error
    && !hasPeopleError;

  const quickLibraries = libraries.data?.libraries ?? [];

  function runSearch(raw: string) {
    const value = raw.trim();
    if (!value) {
      resetSearch();
      return;
    }
    setRecentTerms((current) => addRecentSearch(current, value, userId));
    setQuery(value);
    setActiveFilter("all");
    setParams({ q: value });
  }

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    runSearch(query);
  }

  function resetSearch() {
    setQuery("");
    setActiveFilter("all");
    setParams({});
    inputRef.current?.focus();
  }

  const headerMeta = trimmedInitial.length === 0
    ? (canManageServer ? "搜库内影片、演职员，或库外影视直接订阅 / 搜资源" : "支持片名、别名与人物")
    : showSkeleton
      ? "正在检索…"
      : hasAnyResults && hasDiscoverResults
        ? `库内 ${peopleTotal + mediaTotal} 项 · 全网发现 ${discoverItems.length} 部`
        : hasAnyResults
          ? `找到 ${peopleTotal + mediaTotal} 项结果`
          : hasDiscoverResults
            ? `媒体库暂无 · 全网发现 ${discoverItems.length} 部`
            : discoverPending
              ? "正在检索全网影视…"
              : "0 项结果";

  const mediaSectionCountLabel = effectiveFilter === "all"
    ? (hasMoreMedia ? `已加载 ${mediaItems.length} / ${mediaTotal} 项` : `${mediaTotal} 项`)
    : (hasMoreMedia ? `已加载 ${visibleMedia.length} 项（共 ${mediaTotal} 项媒体）` : `${visibleMedia.length} 项`);

  return (
    <section className="lux-page lux-page-narrow">
      <BrowsePageHeader title="搜索" meta={headerMeta} />

      <div className="lux-search-workbench-bar">
        <form className="lux-search-panel" onSubmit={submit} role="search">
          <Search className="lux-search-panel-icon" size={18} aria-hidden="true" />
          <LuxTextField
            ref={inputRef}
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder={canManageServer ? "搜索库内影片、演员，或搜库外影视直接订阅 / 搜资源" : "搜索电影、剧集、演员或别名"}
            aria-label="搜索电影、剧集或演员"
          />
          {query ? (
            <button
              type="button"
              className="lux-search-clear"
              aria-label="清空搜索"
              onClick={resetSearch}
            >
              <X size={14} aria-hidden="true" />
            </button>
          ) : null}
          <button className="lux-search-submit" type="submit">搜索</button>
        </form>
      </div>

      {showSkeleton ? <SearchLoadingSkeleton /> : null}
      {result.error && !result.isFetchNextPageError && mediaItems.length === 0 ? (
        <p className="lux-error-copy" role="alert">媒体搜索失败：{result.error.message}</p>
      ) : null}
      {hasPeopleError && !people.isFetchNextPageError && peopleItems.length === 0 ? (
        <p className="lux-error-copy" role="alert">人物搜索失败：{people.error?.message}</p>
      ) : null}

      {trimmedInitial.length > 0 && !showSkeleton && filterPills.length > 0 ? (
        <div className="lux-search-filter-strip" role="tablist" aria-label="结果类型筛选">
          {filterPills.map((pill) => (
            <button
              key={pill.id}
              type="button"
              role="tab"
              aria-selected={effectiveFilter === pill.id}
              title={pill.title}
              className={`lux-search-filter-pill${effectiveFilter === pill.id ? " is-active" : ""}`}
              onClick={() => setActiveFilter(pill.id)}
            >
              <span>{pill.label}</span>
              <span className="lux-search-filter-count">{pill.countText}</span>
            </button>
          ))}
        </div>
      ) : null}

      {showPeople ? (
        <section className="lux-search-results-section" aria-labelledby="people-search-heading">
          <header className="lux-search-section-header">
            <h2 id="people-search-heading">人物</h2>
            <span className="lux-search-section-count">
              {hasMorePeople ? `已加载 ${peopleItems.length} / ${peopleTotal} 位` : `${peopleTotal} 位`}
            </span>
            <span className="lux-search-section-rule" aria-hidden="true" />
          </header>
          <div className="lux-person-search-grid">
            {peopleItems.map((person) => (
              <PersonSearchCard key={`${person.provider ?? "local"}-${person.id}`} person={person} />
            ))}
          </div>
          {people.hasNextPage || (hasPeopleError && people.isFetchNextPageError) ? (
            <div className="lux-load-more-row" style={{ flexDirection: "column", alignItems: "center", gap: "8px" }}>
              {hasPeopleError && people.isFetchNextPageError ? (
                <p className="lux-error-copy" role="alert" style={{ margin: 0 }}>
                  加载更多人物失败：{people.error?.message || "请稍后重试"}
                </p>
              ) : null}
              {people.hasNextPage ? (
                <button
                  type="button"
                  className="lux-browse-pill"
                  data-search-load-more-people
                  disabled={people.isFetchingNextPage}
                  onClick={() => void people.fetchNextPage()}
                >
                  {people.isFetchingNextPage ? "正在加载…" : people.isFetchNextPageError ? "重试加载人物" : "加载更多人物"}
                </button>
              ) : null}
            </div>
          ) : null}
        </section>
      ) : null}

      {visibleMedia.length > 0 ? (
        <section className="lux-search-results-section" aria-labelledby="media-search-heading">
          <header className="lux-search-section-header">
            <h2 id="media-search-heading">媒体</h2>
            <span className="lux-search-section-count">
              {mediaSectionCountLabel}
            </span>
            <span className="lux-search-section-rule" aria-hidden="true" />
          </header>
          <LibraryGrid
            key={`${trimmedInitial}:${effectiveFilter}`}
            layoutKey={showPeople ? peopleItems.length : 0}
            items={visibleMedia}
            renderItem={(item) => <MediaCard item={item} key={item.id} />}
          />
          {result.hasNextPage || result.isFetchNextPageError ? (
            <div className="lux-load-more-row" style={{ flexDirection: "column", alignItems: "center", gap: "8px" }}>
              {result.isFetchNextPageError ? (
                <p className="lux-error-copy" role="alert" style={{ margin: 0 }}>
                  加载更多媒体失败：{result.error?.message || "请稍后重试"}
                </p>
              ) : null}
              {result.hasNextPage ? (
                <button
                  type="button"
                  className="lux-browse-pill"
                  data-search-load-more-media
                  disabled={result.isFetchingNextPage}
                  onClick={() => void result.fetchNextPage()}
                >
                  {result.isFetchingNextPage ? "正在加载…" : result.isFetchNextPageError ? "重试加载更多" : "加载更多"}
                </button>
              ) : null}
            </div>
          ) : null}
        </section>
      ) : null}

      {discoverSearchEnabled ? (
        <SearchDiscoverSection
          query={trimmedInitial}
          items={discoverItems}
          localMediaItems={mediaItems}
          isPending={discoverPending}
          errorMessage={discoverErrorMessage}
          hasLocalResults={hasAnyResults}
          hiddenSection={!showDiscover}
          externalResourceMedia={directResourceMedia}
          onCloseExternalResourceMedia={() => setDirectResourceMedia(null)}
          onSubscriptionCreated={() => {
            void queryClient.invalidateQueries({ queryKey: queryKeys.discoverSearch(trimmedInitial) });
          }}
        />
      ) : null}

      {showNoMatches ? (
        <div className="lux-search-empty-panel" role="status">
          <div className="lux-search-empty-icon" aria-hidden="true">
            <Search size={22} />
          </div>
          <h2>没有找到与“{trimmedInitial}”相关的内容</h2>
          <p>可以试试缩短关键词、换用原名或英文别名，或者按演员与导演姓名检索。</p>
          <div style={{ display: "flex", flexWrap: "wrap", gap: "8px", justifyContent: "center" }}>
            {canManageServer ? (
              <button
                type="button"
                className="lux-browse-pill"
                onClick={() => setDirectResourceMedia(buildKeywordResourceCard(trimmedInitial))}
              >
                直接多源搜资源“{trimmedInitial}”
              </button>
            ) : null}
            <button type="button" className="lux-browse-pill lux-search-empty-reset" onClick={resetSearch}>
              清空并重新搜索
            </button>
          </div>
        </div>
      ) : null}

      {trimmedInitial.length === 0 ? (
        <div className="lux-search-idle-stage">
          {recentTerms.length > 0 ? (
            <section className="lux-search-idle-block" aria-labelledby="recent-searches-heading">
              <div className="lux-search-idle-head">
                <h2 id="recent-searches-heading" className="lux-search-idle-title">
                  <Clock size={14} aria-hidden="true" />
                  <span>最近搜索</span>
                </h2>
                <button
                  type="button"
                  className="lux-search-recent-clear"
                  onClick={() => setRecentTerms(clearRecentSearches(userId))}
                >
                  清空历史
                </button>
              </div>
              <div className="lux-search-recent-list">
                {recentTerms.map((term) => (
                  <span className="lux-search-recent-chip" key={term}>
                    <button
                      type="button"
                      className="lux-search-recent-term"
                      onClick={() => runSearch(term)}
                    >
                      {term}
                    </button>
                    <button
                      type="button"
                      className="lux-search-recent-remove"
                      aria-label={`移除最近搜索 ${term}`}
                      onClick={() => setRecentTerms((current) => removeRecentSearch(current, term, userId))}
                    >
                      <X size={12} aria-hidden="true" />
                    </button>
                  </span>
                ))}
              </div>
            </section>
          ) : null}

          {quickLibraries.length > 0 ? (
            <section className="lux-search-idle-block" aria-labelledby="quick-libraries-heading">
              <div className="lux-search-idle-head">
                <h2 id="quick-libraries-heading" className="lux-search-idle-title">
                  <span>快速浏览媒体库</span>
                </h2>
              </div>
              <div className="lux-search-quick-libs">
                {quickLibraries.map((library) => {
                  const meta = [
                    libraryKindLabel(library),
                    library.itemCount != null ? `${library.itemCount} 项` : undefined,
                  ].filter(Boolean).join(" · ");
                  const tone = library.id === GLOBAL_COLLECTION_LIBRARY_ID
                    ? "collection"
                    : library.kind === "MOVIE"
                      ? "movie"
                      : library.kind === "SERIES"
                        ? "series"
                        : library.kind === "HOMEVIDEOS"
                          ? "home"
                          : "mixed";
                  return (
                    <Link
                      key={library.id}
                      className="lux-search-quick-lib"
                      data-tone={tone}
                      to={`/libraries/${encodeURIComponent(library.id)}`}
                    >
                      <span className="lux-search-quick-lib-copy">
                        <strong>{library.name}</strong>
                        <span>{meta}</span>
                      </span>
                      <ArrowRight className="lux-search-quick-lib-arrow" size={15} aria-hidden="true" />
                    </Link>
                  );
                })}
              </div>
            </section>
          ) : null}

          {recentTerms.length === 0 && quickLibraries.length === 0 && !libraries.isPending ? (
            <p className="lux-muted-copy">输入关键词开始搜索。</p>
          ) : null}
        </div>
      ) : null}
    </section>
  );
}

function SearchLoadingSkeleton() {
  return (
    <div className="lux-search-skeleton" aria-busy="true">
      <p className="lux-sr-only" role="status">正在搜索…</p>
      <div className="lux-search-skeleton-section" aria-hidden="true">
        <div className="lux-skeleton-line lux-search-skeleton-heading" />
        <div className="lux-person-search-grid">
          {Array.from({ length: 4 }, (_, index) => (
            <div className="lux-search-skeleton-person" key={index}>
              <div className="lux-skeleton-block lux-search-skeleton-avatar" />
              <div className="lux-search-skeleton-person-copy">
                <div className="lux-skeleton-line lux-search-skeleton-title" />
                <div className="lux-skeleton-line lux-search-skeleton-sub" />
              </div>
            </div>
          ))}
        </div>
      </div>
      <div className="lux-search-skeleton-section" aria-hidden="true">
        <div className="lux-skeleton-line lux-search-skeleton-heading" />
        <div className="lux-search-skeleton-poster-grid">
          {Array.from({ length: 6 }, (_, index) => (
            <div className="lux-search-skeleton-card" key={index}>
              <div className="lux-skeleton-block lux-search-skeleton-poster" />
              <div className="lux-skeleton-line lux-search-skeleton-title" />
              <div className="lux-skeleton-line lux-search-skeleton-sub" />
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

function PersonSearchCard({ person }: { person: MediaActor }) {
  const [failedImageUrl, setFailedImageUrl] = useState<string | null>(null);
  const showImage = Boolean(person.imageUrl) && failedImageUrl !== person.imageUrl;

  return (
    <Link
      className="lux-person-search-card"
      to={`/people/${encodeURIComponent(person.id)}`}
      aria-label={`查看${person.name}的人物详情`}
    >
      <span className="lux-person-search-avatar">
        {showImage ? (
          <img
            src={person.imageUrl!}
            alt=""
            loading="lazy"
            decoding="async"
            onError={() => setFailedImageUrl(person.imageUrl ?? null)}
          />
        ) : (
          <UserRound size={24} aria-hidden="true" />
        )}
      </span>
      <span className="lux-person-search-copy">
        <strong>{person.name}</strong>
        <span>{person.provider ? `${person.provider} · 演员` : "演员"}</span>
      </span>
    </Link>
  );
}
