import "./search.css";
import { useInfiniteQuery, useQuery } from "@tanstack/react-query";
import { ArrowRight, Clock, Search, UserRound, X } from "lucide-react";
import { FormEvent, useEffect, useMemo, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { api } from "../../lib/api/client";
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

type SearchFilterKind = "all" | "people" | "MOVIE" | "SERIES" | "BOX_SET" | "EPISODE" | "OTHER";

const FILTER_ORDER: Array<{ id: Exclude<SearchFilterKind, "all" | "people">; label: string }> = [
  { id: "MOVIE", label: "电影" },
  { id: "SERIES", label: "剧集" },
  { id: "BOX_SET", label: "合集" },
  { id: "EPISODE", label: "单集" },
  { id: "OTHER", label: "其他" },
];

function classifyMediaItem(item: MediaItem): Exclude<SearchFilterKind, "all" | "people"> {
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
  const [params, setParams] = useSearchParams();
  const initial = params.get("q") ?? "";
  const trimmedInitial = initial.trim();
  const [query, setQuery] = useState(initial);
  const [activeFilter, setActiveFilter] = useState<SearchFilterKind>("all");
  const [recentTerms, setRecentTerms] = useState<string[]>(() => loadRecentSearches());
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    setQuery(initial);
    setActiveFilter("all");
  }, [initial]);

  const result = useInfiniteQuery({
    queryKey: queryKeys.search(initial),
    queryFn: ({ pageParam }) => api.search(initial, pageParam),
    initialPageParam: 1,
    maxPages: 5,
    enabled: trimmedInitial.length > 0,
    getNextPageParam: (lastPage) => {
      const page = lastPage.page ?? 1;
      const pageSize = lastPage.pageSize ?? 24;
      const total = lastPage.total ?? 0;
      return page * pageSize < total ? page + 1 : undefined;
    },
  });

  const people = useQuery({
    queryKey: queryKeys.peopleSearch(initial),
    queryFn: () => api.searchPeople(initial),
    enabled: trimmedInitial.length > 0,
  });

  const libraries = useQuery({
    queryKey: queryKeys.libraries,
    queryFn: () => api.libraries(),
    enabled: trimmedInitial.length === 0,
    staleTime: 60_000,
    retry: false,
  });

  const mediaItems = useMemo(
    () => result.data?.pages.flatMap((page) => page.items ?? []) ?? [],
    [result.data],
  );
  const peopleItems = useMemo(() => people.data?.items ?? [], [people.data]);
  const mediaTotal = result.data?.pages[0]?.total ?? mediaItems.length;
  const peopleTotal = people.data?.total ?? peopleItems.length;
  const isSearching = trimmedInitial.length > 0 && (result.isPending || people.isPending);

  const filterPills = useMemo(() => {
    const counts = new Map<Exclude<SearchFilterKind, "all" | "people">, number>();
    for (const item of mediaItems) {
      const bucket = classifyMediaItem(item);
      counts.set(bucket, (counts.get(bucket) ?? 0) + 1);
    }

    const categories: Array<{ id: SearchFilterKind; label: string; count: number }> = [];
    if (peopleItems.length > 0) {
      categories.push({ id: "people", label: "人物", count: peopleTotal });
    }
    for (const entry of FILTER_ORDER) {
      const count = counts.get(entry.id) ?? 0;
      if (count > 0) {
        categories.push({ id: entry.id, label: entry.label, count });
      }
    }
    if (categories.length < 2) return [];
    return [{ id: "all" as const, label: "全部", count: peopleTotal + mediaTotal }, ...categories];
  }, [mediaItems, mediaTotal, peopleItems.length, peopleTotal]);

  const effectiveFilter = filterPills.some((pill) => pill.id === activeFilter) ? activeFilter : "all";
  const showPeople = peopleItems.length > 0 && (effectiveFilter === "all" || effectiveFilter === "people");
  const visibleMedia = useMemo(() => {
    if (effectiveFilter === "people") return [];
    if (effectiveFilter === "all") return mediaItems;
    return mediaItems.filter((item) => classifyMediaItem(item) === effectiveFilter);
  }, [effectiveFilter, mediaItems]);

  const hasAnyResults = peopleItems.length > 0 || mediaItems.length > 0;
  const showNoMatches =
    !isSearching
    && trimmedInitial.length > 0
    && !hasAnyResults
    && !result.error
    && !people.error;

  const quickLibraries = libraries.data?.libraries ?? [];

  function runSearch(raw: string) {
    const value = raw.trim();
    if (!value) {
      resetSearch();
      return;
    }
    setRecentTerms((current) => addRecentSearch(current, value));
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
    ? "支持片名、别名与人物"
    : isSearching
      ? "正在检索…"
      : hasAnyResults
        ? `找到 ${peopleTotal + mediaTotal} 项结果`
        : "0 项结果";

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
            placeholder="搜索电影、剧集、演员或别名"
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

      {isSearching ? <SearchLoadingSkeleton /> : null}
      {result.error ? <p className="lux-error-copy">媒体搜索失败：{result.error.message}</p> : null}
      {people.error ? <p className="lux-error-copy">人物搜索失败：{people.error.message}</p> : null}

      {trimmedInitial.length > 0 && !isSearching && filterPills.length > 0 ? (
        <div className="lux-search-filter-strip" role="tablist" aria-label="结果类型筛选">
          {filterPills.map((pill) => (
            <button
              key={pill.id}
              type="button"
              role="tab"
              aria-selected={effectiveFilter === pill.id}
              className={`lux-search-filter-pill${effectiveFilter === pill.id ? " is-active" : ""}`}
              onClick={() => setActiveFilter(pill.id)}
            >
              <span>{pill.label}</span>
              <span className="lux-search-filter-count">{pill.count}</span>
            </button>
          ))}
        </div>
      ) : null}

      {showPeople ? (
        <section className="lux-search-results-section" aria-labelledby="people-search-heading">
          <header className="lux-search-section-header">
            <h2 id="people-search-heading">人物</h2>
            <span className="lux-search-section-count">{peopleTotal} 位</span>
            <span className="lux-search-section-rule" aria-hidden="true" />
          </header>
          <div className="lux-person-search-grid">
            {peopleItems.map((person) => (
              <PersonSearchCard key={`${person.provider ?? "local"}-${person.id}`} person={person} />
            ))}
          </div>
        </section>
      ) : null}

      {visibleMedia.length > 0 ? (
        <section className="lux-search-results-section" aria-labelledby="media-search-heading">
          <header className="lux-search-section-header">
            <h2 id="media-search-heading">媒体</h2>
            <span className="lux-search-section-count">
              {effectiveFilter === "all" ? mediaTotal : visibleMedia.length} 项
            </span>
            <span className="lux-search-section-rule" aria-hidden="true" />
          </header>
          <LibraryGrid items={visibleMedia} renderItem={(item) => <MediaCard item={item} key={item.id} />} />
          {result.hasNextPage ? (
            <div className="lux-load-more-row">
              <button
                type="button"
                className="lux-browse-pill"
                disabled={result.isFetchingNextPage}
                onClick={() => void result.fetchNextPage()}
              >
                {result.isFetchingNextPage ? "正在加载…" : "加载更多"}
              </button>
            </div>
          ) : null}
        </section>
      ) : null}

      {showNoMatches ? (
        <div className="lux-search-empty-panel" role="status">
          <div className="lux-search-empty-icon" aria-hidden="true">
            <Search size={22} />
          </div>
          <h2>没有找到与“{trimmedInitial}”相关的内容</h2>
          <p>可以试试缩短关键词、换用原名或英文别名，或者按演员与导演姓名检索。</p>
          <button type="button" className="lux-browse-pill lux-search-empty-reset" onClick={resetSearch}>
            清空并重新搜索
          </button>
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
                  onClick={() => setRecentTerms(clearRecentSearches())}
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
                      onClick={() => setRecentTerms((current) => removeRecentSearch(current, term))}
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
  return (
    <Link
      className="lux-person-search-card"
      to={`/people/${encodeURIComponent(person.id)}`}
      aria-label={`查看${person.name}的人物详情`}
    >
      <span className="lux-person-search-avatar">
        {person.imageUrl ? <img src={person.imageUrl} alt="" loading="lazy" decoding="async" /> : <UserRound size={24} aria-hidden="true" />}
      </span>
      <span className="lux-person-search-copy">
        <strong>{person.name}</strong>
        <span>{person.provider ? `${person.provider} · 演员` : "演员"}</span>
      </span>
    </Link>
  );
}
