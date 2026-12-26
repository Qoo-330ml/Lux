import "./libraries-and-favorites.css";
import { useMemo, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { FolderOpen } from "lucide-react";
import { Link } from "react-router-dom";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type Library, type MediaItem } from "../../lib/api/types";
import { BrowsePageHeader } from "../../components/layout/BrowsePageHeader";
import { LuxButton } from "../../components/ui";
import { LibraryCard, mediaTitle } from "../home/media";
import { prefetchLibraryPage } from "./prefetchLibrary";

type LibraryFilterKey = "ALL" | "MOVIE" | "SERIES" | "OTHER";

function libraryFilterGroup(library: Library): Exclude<LibraryFilterKey, "ALL"> {
  if (library.id === GLOBAL_COLLECTION_LIBRARY_ID) return "OTHER";
  if (library.kind === "MOVIE") return "MOVIE";
  if (library.kind === "SERIES") return "SERIES";
  return "OTHER";
}

function librarySubtitle(library: Library, latestItems?: MediaItem[]) {
  if (latestItems && latestItems.length > 0) {
    const names = latestItems
      .map((item) => mediaTitle(item).trim())
      .filter(Boolean)
      .slice(0, 3);
    if (names.length > 0) return `近期更新 · ${names.join(" / ")}`;
  }
  if (library.id === GLOBAL_COLLECTION_LIBRARY_ID) return "跨媒体库聚合的系列作品与典藏合集";
  if (library.kind === "HOMEVIDEOS") return "按文件夹浏览私人影像与拍摄记录";
  return undefined;
}

export function LibrariesPage() {
  const queryClient = useQueryClient();
  const [kindFilter, setKindFilter] = useState<LibraryFilterKey>("ALL");
  const libraries = useQuery({ queryKey: queryKeys.libraries, queryFn: () => api.libraries() });
  const items = libraries.data?.libraries ?? [];
  const libraryIds = useMemo(() => items.map((library) => library.id), [items]);
  const latestLibraries = useQuery({
    queryKey: queryKeys.homeLatestLibraries(libraryIds),
    queryFn: ({ signal }) => api.homeLibrariesLatest(libraryIds, signal),
    enabled: libraryIds.length > 0,
    staleTime: 30_000,
    retry: false,
  });

  const latestItemsByLibraryId = useMemo(() => {
    const map = new Map<string, MediaItem[]>();
    for (const entry of latestLibraries.data?.libraries ?? []) {
      map.set(entry.libraryId, entry.items);
    }
    return map;
  }, [latestLibraries.data?.libraries]);

  const filterTabs = useMemo(() => {
    const counts: Record<Exclude<LibraryFilterKey, "ALL">, number> = {
      MOVIE: 0,
      SERIES: 0,
      OTHER: 0,
    };
    for (const library of items) {
      counts[libraryFilterGroup(library)] += 1;
    }
    const nonEmptyGroups = (["MOVIE", "SERIES", "OTHER"] as const).filter((key) => counts[key] > 0);
    if (nonEmptyGroups.length < 2) return [];
    const labels: Record<Exclude<LibraryFilterKey, "ALL">, string> = {
      MOVIE: "电影",
      SERIES: "剧集",
      OTHER: "合集与影像",
    };
    return [
      { key: "ALL" as const, label: "全部", count: items.length },
      ...nonEmptyGroups.map((key) => ({ key, label: labels[key], count: counts[key] })),
    ];
  }, [items]);

  const activeFilter: LibraryFilterKey = filterTabs.some((tab) => tab.key === kindFilter) ? kindFilter : "ALL";
  const visibleItems = useMemo(
    () => activeFilter === "ALL" ? items : items.filter((library) => libraryFilterGroup(library) === activeFilter),
    [activeFilter, items],
  );

  if (libraries.isPending) return <LibrariesLoadingSkeleton />;
  if (libraries.error && !libraries.data) {
    return (
      <section className="lux-page lux-page-narrow">
        <BrowsePageHeader title="媒体库" />
        <div className="lux-browse-empty-stage" role="alert">
          <div className="lux-browse-empty-icon" aria-hidden="true"><FolderOpen size={24} /></div>
          <h2>媒体库加载失败</h2>
          <p>{libraries.error.message}</p>
          <LuxButton tone="secondary" type="button" onClick={() => void libraries.refetch()}>重试</LuxButton>
        </div>
      </section>
    );
  }

  return (
    <section className="lux-page lux-page-narrow lux-libraries-page">
      <BrowsePageHeader
        title="媒体库"
        meta={items.length > 0 ? `${items.length} 个媒体库` : undefined}
        actions={filterTabs.length > 0 ? (
          <div className="lux-browse-filter-pills" role="group" aria-label="按类型筛选媒体库">
            {filterTabs.map((tab) => (
              <button
                key={tab.key}
                type="button"
                className={`lux-browse-filter-pill${activeFilter === tab.key ? " is-active" : ""}`}
                aria-pressed={activeFilter === tab.key}
                data-library-kind-filter={tab.key}
                onClick={() => setKindFilter(tab.key)}
              >
                <span>{tab.label}</span>
                <span className="lux-browse-filter-count">{tab.count}</span>
              </button>
            ))}
          </div>
        ) : undefined}
      />

      {libraries.error ? (
        <div className="lux-browse-inline-alert" role="alert">
          <span>媒体库刷新失败：{libraries.error.message}</span>
          <LuxButton tone="secondary" size="compact" type="button" onClick={() => void libraries.refetch()}>重试</LuxButton>
        </div>
      ) : null}

      {visibleItems.length > 0 ? (
        <div className="lux-libraries-gallery">
          {visibleItems.map((library) => {
            const latestItems = latestItemsByLibraryId.get(library.id);
            return (
              <LibraryCard
                key={library.id}
                library={library}
                variant="gallery"
                coverItems={latestItems}
                subtitle={librarySubtitle(library, latestItems)}
                onPrefetch={() => void prefetchLibraryPage(queryClient, library)}
              />
            );
          })}
        </div>
      ) : (
        <div className="lux-browse-empty-stage">
          <div className="lux-browse-empty-icon" aria-hidden="true"><FolderOpen size={24} /></div>
          <h2>还没有可访问的媒体库</h2>
          <p>管理员分配媒体库访问权限后，你的电影、剧集与私人影像会出现在这里。</p>
          <Link className="lux-browse-empty-cta" to="/">返回首页</Link>
        </div>
      )}
    </section>
  );
}

function LibrariesLoadingSkeleton() {
  return (
    <section className="lux-page lux-page-narrow lux-libraries-skeleton" aria-busy="true" aria-label="正在加载媒体库">
      <div className="lux-browse-head-wrap">
        <div className="lux-browse-header">
          <div className="lux-browse-title-group">
            <span className="lux-skel-block lux-skel-title" />
            <span className="lux-skel-block lux-skel-pill" />
          </div>
        </div>
      </div>
      <div className="lux-libraries-gallery">
        {Array.from({ length: 6 }, (_, index) => (
          <div key={index} className="lux-library-skeleton-card">
            <div className="lux-skel-block lux-library-skeleton-cover" />
            <div className="lux-skel-block lux-library-skeleton-name" />
            <div className="lux-skel-block lux-library-skeleton-sub" />
          </div>
        ))}
      </div>
    </section>
  );
}
