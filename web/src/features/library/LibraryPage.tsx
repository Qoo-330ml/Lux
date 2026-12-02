import { keepPreviousData, useInfiniteQuery, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useParams, useSearchParams } from "react-router-dom";
import { useCallback, useEffect, useRef, useState } from "react";
import { LuxSelect } from "../../components/ui";
import { api, type LibrarySortBy, type LibrarySortOrder } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../../lib/api/types";
import type { Library } from "../../lib/api/types";
import { MediaCard, mediaTitle } from "../home/media";
import { LibraryGrid } from "./LibraryGrid";
import { LuxButton, LuxTextField } from "../../components/ui";
import {
  EMPTY_LIBRARY_FILTERS,
  LIBRARY_FILTER_YEAR_MAX,
  LIBRARY_FILTER_YEAR_MIN,
  clearLibraryFilterParams,
  isLibraryFilterYear,
  libraryFilterQueryKey,
  libraryFilterQueryOptions,
  libraryFiltersActive,
  libraryTypeFilterValues,
  readLibraryFilters,
  setLibraryFilterParam,
} from "./libraryFilters";

const LIBRARY_SORT_STORAGE_KEY = "lux.library.sort";
const DEFAULT_BROWSER_TITLE = "Lux Server - Lux";

type LibrarySortPreference = {
  sortBy: LibrarySortBy;
  sortOrder: LibrarySortOrder;
};

const DEFAULT_LIBRARY_SORT_PREFERENCE: LibrarySortPreference = {
  sortBy: "Name",
  sortOrder: "Ascending",
};

type HomeVideoFolderPathEntry = { id: string; title: string };

function homeVideoFolderPath(value: string | null): HomeVideoFolderPathEntry[] {
  if (!value) return [];
  try {
    const parsed: unknown = JSON.parse(value);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter((entry): entry is HomeVideoFolderPathEntry => Boolean(
        entry
        && typeof entry === "object"
        && "id" in entry
        && typeof entry.id === "string"
        && entry.id
        && "title" in entry
        && typeof entry.title === "string",
      ));
  } catch {
    return [];
  }
}

export function libraryItemTypeFilter(kind?: Library["kind"]) {
  if (kind === "SERIES") return "SERIES";
  if (kind === "MOVIE") return "MOVIE";
  if (kind === "MIXED") return "MOVIE,SERIES";
  return undefined;
}

function readLibrarySortPreference(libraryId: string): LibrarySortPreference {
  const storage = getStorage();
  if (!storage) return DEFAULT_LIBRARY_SORT_PREFERENCE;

  try {
    const stored = JSON.parse(storage.getItem(librarySortStorageKey(libraryId)) ?? "null") as Partial<LibrarySortPreference> | null;
    return {
      sortBy: isLibrarySortBy(stored?.sortBy) ? stored.sortBy : DEFAULT_LIBRARY_SORT_PREFERENCE.sortBy,
      sortOrder: isLibrarySortOrder(stored?.sortOrder) ? stored.sortOrder : DEFAULT_LIBRARY_SORT_PREFERENCE.sortOrder,
    };
  } catch {
    return DEFAULT_LIBRARY_SORT_PREFERENCE;
  }
}

function saveLibrarySortPreference(libraryId: string, preference: LibrarySortPreference): void {
  const storage = getStorage();
  if (!storage) return;

  try {
    storage.setItem(librarySortStorageKey(libraryId), JSON.stringify(preference));
  } catch {
    // Sort preferences are best-effort when browser storage is unavailable or full.
  }
}

function librarySortStorageKey(libraryId: string): string {
  return `${LIBRARY_SORT_STORAGE_KEY}:${encodeURIComponent(libraryId)}`;
}

function isLibrarySortBy(value: unknown): value is LibrarySortBy {
  return value === "Name" || value === "DateCreated" || value === "PremiereDate" || value === "CommunityRating";
}

function isLibrarySortOrder(value: unknown): value is LibrarySortOrder {
  return value === "Ascending" || value === "Descending";
}

function defaultSortOrderFor(sortBy: LibrarySortBy): LibrarySortOrder {
  return sortBy === "Name" ? "Ascending" : "Descending";
}

function readLibrarySortFromSearchParams(params: URLSearchParams): Partial<LibrarySortPreference> {
  const rawSortBy = params.get("sortBy");
  const rawSortOrder = params.get("sortOrder");
  const sortBy = isLibrarySortBy(rawSortBy) ? rawSortBy : undefined;
  const sortOrder = isLibrarySortOrder(rawSortOrder) ? rawSortOrder : undefined;
  if (sortBy) {
    return {
      sortBy,
      sortOrder: sortOrder ?? defaultSortOrderFor(sortBy),
    };
  }
  return sortOrder ? { sortOrder } : {};
}

function getStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

function LibraryPageLoadingState({ libraryName }: { libraryName?: string }) {
  return (
    <section className="lux-page lux-page-narrow lux-library-page-loading" aria-busy="true">
      <div className="lux-page-heading">
        <span className="lux-skeleton-line lux-library-page-skeleton-title" aria-hidden="true" />
        {libraryName ? <p>{libraryName} · 正在加载首屏内容…</p> : <p>正在加载媒体库…</p>}
      </div>
      <div className="lux-library-sort-toolbar" aria-hidden="true">
        <span className="lux-skeleton-line lux-library-page-skeleton-control" />
        <span className="lux-skeleton-line lux-library-page-skeleton-control" />
        <span className="lux-skeleton-line lux-library-page-skeleton-control" />
      </div>
      <div className="lux-poster-grid" aria-hidden="true">
        {Array.from({ length: 12 }, (_, index) => <span className="lux-library-page-skeleton-card" key={index} />)}
      </div>
    </section>
  );
}

export function LibraryPage({ serverName }: { serverName?: string | null } = {}) {
  const { libraryId = "" } = useParams();
  const isGlobalCollectionLibrary = libraryId === GLOBAL_COLLECTION_LIBRARY_ID;
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const metadataStatus = !isGlobalCollectionLibrary && searchParams.get("metadataStatus")?.toUpperCase() === "PENDING"
    ? "PENDING" as const
    : undefined;
  const [sortState, setSortState] = useState(() => ({
    libraryId,
    preference: readLibrarySortPreference(libraryId),
  }));
  const [selectionMode, setSelectionMode] = useState(false);
  const [selectedIds, setSelectedIds] = useState<Set<string>>(() => new Set());
  const handleSelectionChange = useCallback((itemId: string, selected: boolean) => {
    setSelectedIds((current) => {
      const next = new Set(current);
      if (selected) next.add(itemId);
      else next.delete(itemId);
      return next;
    });
  }, []);
  const [confirmNotice, setConfirmNotice] = useState<string>();
  const [mergeOpen, setMergeOpen] = useState(false);
  const [mergePrimaryId, setMergePrimaryId] = useState<string>();
  const mergeCloseButtonRef = useRef<HTMLButtonElement | null>(null);
  const savedSortPreference = sortState.libraryId === libraryId ? sortState.preference : readLibrarySortPreference(libraryId);
  const urlSortPreference = isGlobalCollectionLibrary ? {} : readLibrarySortFromSearchParams(searchParams);
  const sortPreference: LibrarySortPreference = {
    sortBy: urlSortPreference.sortBy ?? savedSortPreference.sortBy,
    sortOrder: urlSortPreference.sortOrder ?? savedSortPreference.sortOrder,
  };
  const { sortBy, sortOrder } = sortPreference;
  const libraries = useQuery({ queryKey: queryKeys.libraries, queryFn: () => api.libraries() });
  const library = libraries.data?.libraries?.find((entry) => entry.id === libraryId);
  const isHomeVideos = library?.kind === "HOMEVIDEOS";
  // 有意决定：文件夹浏览（其他视频）不是电影/剧集目录，筛选 UNSET 的 FOLDER
  // 与「已看/未看」语义也不明确，因此这里始终不显示筛选行，仅保留排序/元数据；
  // 全局合集库（虚拟媒体库）同样不提供筛选。改动前请先确认产品口径。
  const showFilters = !isGlobalCollectionLibrary && library?.kind !== "HOMEVIDEOS";
  const filterTypes = libraryTypeFilterValues(library?.kind);
  const filters = showFilters ? readLibraryFilters(searchParams, library?.kind) : EMPTY_LIBRARY_FILTERS;
  const filtersActive = libraryFiltersActive(filters);
  const filterQueryKey = libraryFilterQueryKey(filters);
  const [yearDraft, setYearDraft] = useState<string>("");
  const folderPath = isHomeVideos ? homeVideoFolderPath(searchParams.get("folderPath")) : [];
  const parentId = isHomeVideos ? folderPath.at(-1)?.id ?? "root" : undefined;
  const showMetadataPending = libraries.data?.showMetadataPending ?? true;
  // 库记录就绪后才决定 itemType：未校验的 `type` 不能用来发出首个请求，否则会
  // 先发一次错误请求、再因为 kind 校验换键重发。库记录到来前保持默认集合。
  const itemTypes = isGlobalCollectionLibrary
    ? "BOX_SET"
    : library?.kind === "HOMEVIDEOS"
      ? undefined
      : "MOVIE,SERIES";
  // 类型筛选直接在请求的 itemType 上收窄，不再叠加第二层类型参数。
  const requestItemTypes = filters.itemType ?? itemTypes;
  const confirmMetadata = useMutation({
    mutationFn: () => api.confirmAdminMetadata([...selectedIds]),
    onSuccess: (result) => {
      setConfirmNotice(result.failedCount > 0
        ? `已确认 ${result.confirmedCount} 项，${result.failedCount} 项确认失败，请打开单项处理。`
        : `已确认 ${result.confirmedCount} 项元数据。`);
      if (result.confirmedCount > 0) {
        setSelectedIds(new Set());
        setSelectionMode(false);
      }
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryPrefix(libraryId) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
    },
  });
  const mergeItems = useMutation({
    mutationFn: () => {
      if (!mergePrimaryId) throw new Error("请选择主条目");
      return api.mergeAdminItems({ itemIds: [...selectedIds], primaryItemId: mergePrimaryId });
    },
    onSuccess: (result) => {
      setConfirmNotice(`已合并 ${result.mergedItemIds.length} 个其他版本。`);
      setMergeOpen(false);
      setMergePrimaryId(undefined);
      setSelectedIds(new Set());
      setSelectionMode(false);
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryPrefix(libraryId) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
    },
  });

  useEffect(() => {
    setSelectedIds(new Set());
    setSelectionMode(false);
    setMergeOpen(false);
    setMergePrimaryId(undefined);
  }, [libraryId, metadataStatus, parentId, sortBy, sortOrder, filterQueryKey]);

  useEffect(() => {
    setYearDraft(filters.year != null ? String(filters.year) : "");
  }, [filters.year]);

  useEffect(() => {
    if (mergeOpen) mergeCloseButtonRef.current?.focus();
  }, [mergeOpen]);

  useEffect(() => {
    if (typeof document === "undefined") return;

    const libraryName = library?.name.trim();
    const serverNameValue = serverName?.trim();
    const serverTitle = serverNameValue ? `${serverNameValue} - Lux` : DEFAULT_BROWSER_TITLE;
    document.title = libraryName ? `${libraryName} - Lux` : serverTitle;
    return () => {
      document.title = serverTitle;
    };
  }, [library?.name, serverName]);

  const libraryQueryKey = queryKeys.library(libraryId, 1, requestItemTypes, sortBy, sortOrder, metadataStatus ?? "all", 24, filterQueryKey);
  const pages = useInfiniteQuery({
    queryKey: parentId ? [...libraryQueryKey, parentId] : libraryQueryKey,
    queryFn: ({ pageParam }) => api.libraryItems(libraryId, pageParam, requestItemTypes, {
      sortBy,
      sortOrder,
      fields: "card",
      count: false,
      ...libraryFilterQueryOptions(filters),
      ...(metadataStatus ? { metadataStatus } : {}),
      ...(parentId ? { parentId } : {}),
    }),
    initialPageParam: 1,
    maxPages: 5,
    // 库记录就绪后再请求，避免用未校验的 type 发出一次错误请求。
    enabled: Boolean(libraryId) && Boolean(library),
    // 切换筛选/排序时保留上一份结果，工具条和年份草稿不会被骨架屏卸载。
    placeholderData: keepPreviousData,
    getNextPageParam: (lastPage) => {
      const page = lastPage.page ?? 1;
      if (typeof lastPage.hasNext === "boolean") return lastPage.hasNext ? page + 1 : undefined;
      const pageSize = lastPage.pageSize ?? 24;
      const total = lastPage.total ?? 0;
      return page * pageSize < total ? page + 1 : undefined;
    },
  });
  const loadMoreRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const sentinel = loadMoreRef.current;
    // 占位数据属于上一组筛选，不能在它之上继续翻页。
    if (!sentinel || !pages.hasNextPage || pages.isFetchingNextPage || pages.isPlaceholderData || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) void pages.fetchNextPage();
    }, { rootMargin: "600px 0px" });
    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [pages.fetchNextPage, pages.hasNextPage, pages.isFetchingNextPage, pages.isPlaceholderData]);

  if (pages.error && !pages.data) return <section className="lux-page-state"><h1>媒体库加载失败</h1><p>{pages.error.message}</p></section>;
  if (!library && !libraries.isPending) return <section className="lux-page-state"><h1>媒体库不存在</h1><p>这个媒体库可能已被删除或你没有访问权限。</p></section>;
  if (pages.isPending) return <LibraryPageLoadingState libraryName={library?.name} />;

  const loadedItems = pages.data?.pages.flatMap((page) => page.items ?? []) ?? [];
  const total = pages.data?.pages[0]?.total;
  const loadedCountLabel = (unit: string) =>
    total != null ? `${total} ${unit}` : `已加载 ${loadedItems.length} ${unit}`;
  const sortOptions = [
    { value: "Name", label: "标题" },
    { value: "DateCreated", label: "最近添加" },
    { value: "PremiereDate", label: "发行日期" },
    { value: "CommunityRating", label: "评分" },
  ] as const;
  const ascendingLabel = sortBy === "Name" ? "A → Z" : sortBy === "CommunityRating" ? "从低到高" : "从旧到新";
  const descendingLabel = sortBy === "Name" ? "Z → A" : sortBy === "CommunityRating" ? "从高到低" : "从新到旧";
  const orderOptions = [
    { value: "Ascending", label: ascendingLabel },
    { value: "Descending", label: descendingLabel },
  ] as const;
  const metadataOptions = [
    { value: "ALL", label: "全部内容" },
    { value: "PENDING", label: "待确认" },
  ] as const;
  const typeOptions = [
    { value: "ALL", label: "全部类型" },
    { value: "MOVIE", label: "电影" },
    { value: "SERIES", label: "剧集" },
  ] as const;
  const playedOptions = [
    { value: "ALL", label: "全部" },
    { value: "UNPLAYED", label: "未看" },
    { value: "PLAYED", label: "已看" },
  ] as const;
  const playedValue = filters.played === true ? "PLAYED" : filters.played === false ? "UNPLAYED" : "ALL";
  const favoriteOptions = [
    { value: "ALL", label: "全部" },
    { value: "ONLY", label: "仅收藏" },
  ] as const;
  const favoriteValue = filters.favoriteOnly ? "ONLY" : "ALL";
  const selectedItems = loadedItems.filter((item) => selectedIds.has(item.id));
  const canMergeSelectedItems = selectedItems.length >= 2 && selectedItems.length === selectedIds.size;
  const allSelectedPending = selectedIds.size > 0
    && selectedItems.length === selectedIds.size
    && selectedItems.every((item) => item.metadataPending === true);

  function updateSortPreference(preference: LibrarySortPreference) {
    setSortState({ libraryId, preference });
    saveLibrarySortPreference(libraryId, preference);
    if (searchParams.has("sortBy") || searchParams.has("sortOrder")) {
      const next = new URLSearchParams(searchParams);
      next.set("sortBy", preference.sortBy);
      next.set("sortOrder", preference.sortOrder);
      setSearchParams(next, { replace: true });
    }
  }

  function changeSortBy(value: string) {
    const nextSortBy = value as LibrarySortBy;
    updateSortPreference({ sortBy: nextSortBy, sortOrder: defaultSortOrderFor(nextSortBy) });
  }

  function changeSortOrder(value: string) {
    const nextSortOrder = value as LibrarySortOrder;
    updateSortPreference({ sortBy, sortOrder: nextSortOrder });
  }

  function changeMetadataStatus(value: string) {
    const next = new URLSearchParams(searchParams);
    if (value === "PENDING") next.set("metadataStatus", "pending");
    else next.delete("metadataStatus");
    setSearchParams(next);
  }

  function changeTypeFilter(value: string) {
    setSearchParams(setLibraryFilterParam(searchParams, "type", value === "ALL" ? undefined : value));
  }

  function changePlayedFilter(value: string) {
    setSearchParams(setLibraryFilterParam(searchParams, "status", value === "ALL" ? undefined : value.toLowerCase()));
  }

  function changeFavoriteFilter(value: string) {
    setSearchParams(setLibraryFilterParam(searchParams, "favorite", value === "ALL" ? undefined : "1"));
  }

  function commitYearFilter() {
    const trimmed = yearDraft.trim();
    if (!trimmed) {
      if (searchParams.has("year")) setSearchParams(setLibraryFilterParam(searchParams, "year", undefined));
      return;
    }
    if (!isLibraryFilterYear(trimmed)) {
      setYearDraft(filters.year != null ? String(filters.year) : "");
      return;
    }
    const nextYear = String(Number(trimmed));
    if (searchParams.get("year") === nextYear) return;
    setSearchParams(setLibraryFilterParam(searchParams, "year", nextYear));
  }

  function clearLibraryFilters() {
    setYearDraft("");
    setSearchParams(clearLibraryFilterParams(searchParams));
  }

  function folderHref(item: { id: string; title?: string | null; name?: string | null }) {
    const next = new URLSearchParams(searchParams);
    const nextPath = [...folderPath, { id: item.id, title: item.title || item.name || "未命名文件夹" }];
    next.set("folderPath", JSON.stringify(nextPath));
    return `?${next.toString()}`;
  }

  function goToParentFolder() {
    const next = new URLSearchParams(searchParams);
    const nextPath = folderPath.slice(0, -1);
    if (nextPath.length) next.set("folderPath", JSON.stringify(nextPath));
    else next.delete("folderPath");
    setSearchParams(next);
  }

  return (
    <section className="lux-page lux-page-narrow">
      {isHomeVideos && folderPath.length ? <LuxButton tone="secondary" type="button" aria-label="返回上一级" onClick={goToParentFolder}>返回上一级</LuxButton> : null}
      <div className="lux-page-heading">
        <h1>{library?.name || "媒体库"}</h1>
        <p>{metadataStatus ? loadedCountLabel("项待确认内容") : isGlobalCollectionLibrary ? `${loadedCountLabel("个系列")} · 按默认上映顺序` : isHomeVideos ? `${folderPath.at(-1)?.title ?? "根目录"} · ${loadedCountLabel("项内容")}` : loadedCountLabel("项内容")}</p>
      </div>
      {!isGlobalCollectionLibrary ? <div className="lux-library-selection-toolbar" aria-label="媒体库批量操作">
        <LuxButton tone="secondary"
          type="button"
          aria-label={selectionMode ? "退出媒体库多选" : "开启媒体库多选"}
          aria-pressed={selectionMode}
          onClick={() => {
            setSelectionMode((value) => !value);
            setSelectedIds(new Set());
            setConfirmNotice(undefined);
            setMergeOpen(false);
            setMergePrimaryId(undefined);
          }}
        >
          {selectionMode ? "退出多选" : "多选"}
        </LuxButton>
        {selectionMode && selectedIds.size > 0 ? <span>{`已选 ${selectedIds.size} 项`}</span> : null}
        {canMergeSelectedItems ? <LuxButton tone="primary" type="button" data-action="merge-items" disabled={mergeItems.isPending} onClick={() => { mergeItems.reset(); setMergePrimaryId(selectedItems[0]?.id); setMergeOpen(true); }}>{mergeItems.isPending ? "合并中…" : "合并为其他版本"}</LuxButton> : null}
        {allSelectedPending ? <LuxButton tone="primary" type="button" data-action="batch-confirm-metadata" disabled={confirmMetadata.isPending} onClick={() => confirmMetadata.mutate()}>{confirmMetadata.isPending ? "确认中…" : "批量确认"}</LuxButton> : null}
        {confirmNotice ? <span className="lux-muted-copy" role="status">{confirmNotice}</span> : null}
        {confirmMetadata.error ? <span className="lux-error-copy" role="alert">{confirmMetadata.error.message}</span> : null}
      </div> : null}
      {!isGlobalCollectionLibrary ? <div className="lux-library-sort-toolbar" aria-label="媒体库排序">
        <div className="lux-library-sort-control"><span>元数据</span><LuxSelect value={metadataStatus ?? "ALL"} options={metadataOptions} onChange={changeMetadataStatus} aria-label="元数据状态" /></div>
        <div className="lux-library-sort-control"><span>排序</span><LuxSelect value={sortBy} options={sortOptions} onChange={changeSortBy} aria-label="排序方式" /></div>
        <div className="lux-library-sort-control"><span>顺序</span><LuxSelect value={sortOrder} options={orderOptions} onChange={changeSortOrder} aria-label="排序顺序" /></div>
      </div> : null}
      {showFilters ? <div className="lux-library-filter-toolbar" aria-label="媒体库筛选">
        {filterTypes.length > 1 ? <div className="lux-library-sort-control"><span>类型</span><LuxSelect value={filters.itemType ?? "ALL"} options={typeOptions} onChange={changeTypeFilter} aria-label="媒体类型" /></div> : null}
        <div className="lux-library-sort-control">
          <span>年份</span>
          <LuxTextField
            className="lux-library-filter-year"
            type="number"
            inputMode="numeric"
            min={LIBRARY_FILTER_YEAR_MIN}
            max={LIBRARY_FILTER_YEAR_MAX}
            step={1}
            placeholder="全部"
            aria-label="年份"
            value={yearDraft}
            onChange={(event) => setYearDraft(event.target.value)}
            onBlur={commitYearFilter}
            onKeyDown={(event) => {
              if (event.key !== "Enter") return;
              event.preventDefault();
              commitYearFilter();
            }}
          />
        </div>
        <div className="lux-library-sort-control"><span>观看</span><LuxSelect value={playedValue} options={playedOptions} onChange={changePlayedFilter} aria-label="观看状态" /></div>
        <div className="lux-library-sort-control"><span>收藏</span><LuxSelect value={favoriteValue} options={favoriteOptions} onChange={changeFavoriteFilter} aria-label="收藏筛选" /></div>
        {filtersActive ? <LuxButton tone="secondary" type="button" data-action="clear-library-filters" onClick={clearLibraryFilters}>清除筛选</LuxButton> : null}
      </div> : null}
      {pages.isPlaceholderData && pages.isFetching ? <p className="lux-muted-copy" role="status">正在更新列表…</p> : null}
      <LibraryGrid
        key={JSON.stringify([libraryQueryKey, parentId])}
        items={loadedItems}
        renderItem={(item) => (
          <MediaCard
            item={item}
            key={item.id}
            detailHref={isGlobalCollectionLibrary ? `/collections/${encodeURIComponent(item.id)}` : undefined}
            readOnly={isGlobalCollectionLibrary}
            folderHref={isHomeVideos && item.itemType === "FOLDER" ? folderHref(item) : undefined}
            metadataAttention={!isGlobalCollectionLibrary && showMetadataPending && Boolean(item.metadataPending)}
            detailSearch={metadataStatus === "PENDING" ? "?metadataStatus=pending" : undefined}
            selectionMode={!isGlobalCollectionLibrary && selectionMode}
            selected={selectedIds.has(item.id)}
            onSelectionChange={handleSelectionChange}
          />
        )}
      />
      {mergeOpen ? (
        <div className="lux-library-dialog-backdrop" role="presentation">
          <section
            className="lux-library-dialog"
            role="dialog"
            aria-modal="true"
            aria-labelledby="lux-merge-items-title"
            onKeyDown={(event) => {
              if (event.key === "Escape") {
                setMergeOpen(false);
                mergeItems.reset();
              }
            }}
          >
            <div className="lux-library-dialog-header">
              <div><span className="lux-eyebrow">媒体库操作</span><h2 id="lux-merge-items-title">选择主条目</h2></div>
              <button ref={mergeCloseButtonRef} className="lux-library-dialog-close" type="button" aria-label="关闭合并对话框" onClick={() => { setMergeOpen(false); mergeItems.reset(); }}>×</button>
            </div>
            <div className="lux-library-dialog-scroll">
              <p className="lux-muted-copy">主条目会保留为目录入口，其余条目将作为它的其他版本。媒体文件不会被删除。</p>
              <div className="lux-library-dialog-section">
                <div className="lux-library-dialog-root-list">
                  {selectedItems.map((item) => (
                    <label className="lux-library-dialog-root-row" key={item.id}>
                      <span>{mediaTitle(item)}</span>
                      <input
                        type="radio"
                        name="merge-primary-item"
                        value={item.id}
                        aria-label={`将 ${mediaTitle(item)} 设为主条目`}
                        checked={mergePrimaryId === item.id}
                        onChange={() => setMergePrimaryId(item.id)}
                      />
                    </label>
                  ))}
                </div>
              </div>
              {mergeItems.error ? <p className="lux-error-copy" role="alert">合并失败：{mergeItems.error.message}</p> : null}
              <div className="lux-library-dialog-actions">
                <LuxButton tone="secondary" type="button" onClick={() => { setMergeOpen(false); mergeItems.reset(); }}>取消</LuxButton>
                <LuxButton tone="primary" type="button" data-action="confirm-merge-items" disabled={!mergePrimaryId || mergeItems.isPending} onClick={() => mergeItems.mutate()}>{mergeItems.isPending ? "合并中…" : "确认合并"}</LuxButton>
              </div>
            </div>
          </section>
        </div>
      ) : null}
      {!loadedItems.length ? <div className="lux-empty-card"><span>{isGlobalCollectionLibrary ? "当前没有可见的合集。" : isHomeVideos && folderPath.length ? "此文件夹没有可浏览内容。" : filtersActive ? "没有符合筛选条件的内容。" : "这个媒体库还没有内容。"}</span>{!(isHomeVideos && folderPath.length) ? <Link to="/libraries">返回媒体库</Link> : null}</div> : null}
      <div ref={loadMoreRef} aria-hidden="true" />
      {pages.isFetchingNextPage ? <p className="lux-muted-copy" role="status">正在加载更多…</p> : null}
      {pages.isFetchNextPageError ? (
        <p className="lux-error-copy" role="alert">
          加载更多失败：{pages.error?.message || "请稍后重试"}
          <LuxButton tone="secondary" type="button" onClick={() => void pages.fetchNextPage()}>重试</LuxButton>
        </p>
      ) : null}
      {!pages.hasNextPage && loadedItems.length ? <p className="lux-muted-copy" role="status">已加载全部 {total ?? loadedItems.length} 项</p> : null}
    </section>
  );
}
