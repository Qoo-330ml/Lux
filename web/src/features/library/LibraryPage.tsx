import "./libraries-and-favorites.css";
import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowDownWideNarrow, ArrowLeft, ArrowUpNarrowWide, ListChecks } from "lucide-react";
import { Link, useParams, useSearchParams } from "react-router-dom";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { BrowsePageHeader } from "../../components/layout/BrowsePageHeader";
import { LuxButton, LuxSelect } from "../../components/ui";
import { api, type LibrarySortBy, type LibrarySortOrder } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type MediaItem } from "../../lib/api/types";
import { MediaCard } from "../home/media";
import { LibraryGrid } from "./LibraryGrid";
import {
  LibraryActiveFilterChips,
  LibraryFilterPopover,
  collectActiveLibraryFilterChips,
  type ActiveFilterChip,
} from "./LibraryFilterPopover";
import {
  EMPTY_LIBRARY_FILTERS,
  clearLibraryFilterParams,
  isLibraryFilterYear,
  libraryFilterQueryKey,
  libraryFilterQueryOptions,
  libraryFiltersActive,
  libraryTypeFilterValues,
  readLibraryFilters,
  setLibraryFilterParam,
} from "./libraryFilters";
import {
  LIBRARY_SORT_OPTIONS,
  defaultSortOrderFor,
  formatLibrarySortOrderLabel,
  homeVideoFolderPath,
  libraryItemTypeFilter,
  readLibrarySortFromSearchParams,
  readLibrarySortPreference,
  saveLibrarySortPreference,
  type LibrarySortPreference,
} from "./librarySort";
import { LibraryMergeDialog } from "./LibraryMergeDialog";
import { LibrarySelectionToolbar } from "./LibrarySelectionToolbar";

export { libraryItemTypeFilter };

const DEFAULT_BROWSER_TITLE = "Lux Server - Lux";

function LibraryPageLoadingState({ libraryName }: { libraryName?: string }) {
  return (
    <section className="lux-page lux-page-narrow lux-library-page-loading" aria-busy="true">
      <div className="lux-page-heading lux-browse-header">
        <div className="lux-browse-title-group">
          <span className="lux-skeleton-line lux-library-page-skeleton-title" aria-hidden="true" />
          <span className="lux-browse-meta">{libraryName ? `${libraryName} · 正在加载…` : "正在加载媒体库…"}</span>
        </div>
        <div className="lux-browse-controls" aria-hidden="true">
          <span className="lux-skeleton-line lux-library-page-skeleton-control" />
          <span className="lux-skeleton-line lux-library-page-skeleton-control" />
        </div>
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
  const savedSortPreference = sortState.libraryId === libraryId ? sortState.preference : readLibrarySortPreference(libraryId);
  const urlSortPreference = isGlobalCollectionLibrary ? {} : readLibrarySortFromSearchParams(searchParams);
  const sortPreference: LibrarySortPreference = {
    sortBy: urlSortPreference.sortBy ?? savedSortPreference.sortBy,
    sortOrder: urlSortPreference.sortOrder ?? savedSortPreference.sortOrder,
  };
  const { sortBy, sortOrder } = sortPreference;
  const libraries = useQuery({ queryKey: queryKeys.libraries, queryFn: () => api.libraries() });
  const session = useQuery({
    queryKey: queryKeys.me,
    queryFn: () => api.me(),
    enabled: false,
  });
  const currentUser = session.data?.user;
  const canManageServer = currentUser ? currentUser.canManageServer === true : true;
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
  const activeLibraryIdRef = useRef(libraryId);
  activeLibraryIdRef.current = libraryId;
  const liveSelectedIdsRef = useRef<string[]>([]);
  const confirmMetadata = useMutation({
    mutationFn: async (targetLibraryId: string) => ({
      targetLibraryId,
      result: await api.confirmAdminMetadata([...liveSelectedIdsRef.current]),
    }),
    onSuccess: ({ targetLibraryId, result }) => {
      if (activeLibraryIdRef.current === targetLibraryId) {
        setConfirmNotice(result.failedCount > 0
          ? `已确认 ${result.confirmedCount} 项，${result.failedCount} 项确认失败，请打开单项处理。`
          : `已确认 ${result.confirmedCount} 项元数据。`);
        if (result.confirmedCount > 0) {
          setSelectedIds(new Set());
          setSelectionMode(false);
        }
      }
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryPrefix(targetLibraryId) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
    },
  });
  const mergeItems = useMutation({
    mutationFn: async (targetLibraryId: string) => {
      if (!mergePrimaryId) throw new Error("请选择主条目");
      return {
        targetLibraryId,
        result: await api.mergeAdminItems({ itemIds: [...liveSelectedIdsRef.current], primaryItemId: mergePrimaryId }),
      };
    },
    onSuccess: ({ targetLibraryId, result }) => {
      if (activeLibraryIdRef.current === targetLibraryId) {
        setConfirmNotice(`已合并 ${result.mergedItemIds.length} 个其他版本。`);
        setMergeOpen(false);
        setMergePrimaryId(undefined);
        setSelectedIds(new Set());
        setSelectionMode(false);
      }
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraryPrefix(targetLibraryId) });
      void queryClient.invalidateQueries({ queryKey: queryKeys.libraries });
      void queryClient.invalidateQueries({ queryKey: queryKeys.home });
      for (const itemId of [result.primaryItemId, ...result.mergedItemIds]) {
        void queryClient.invalidateQueries({ queryKey: queryKeys.item(itemId) });
      }
    },
  });
  const resetBatchMutationsRef = useRef<() => void>(() => {});
  resetBatchMutationsRef.current = () => {
    confirmMetadata.reset();
    mergeItems.reset();
  };

  useEffect(() => {
    setConfirmNotice(undefined);
    resetBatchMutationsRef.current();
  }, [libraryId]);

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
    // 库记录就绪后再请求，避免用未校验的 type 发出一次错误请求。
    enabled: Boolean(libraryId) && Boolean(library),
    // 同库且同目录内切换筛选/排序时保留上一份结果，工具条和年份草稿不会被骨架屏卸载；
    // 跨媒体库或切换文件夹时丢弃旧占位数据，避免短暂展示上一个媒体库的卡片。
    placeholderData: (previousData, previousQuery) => (
      previousQuery?.queryKey[1] === libraryId && previousQuery?.queryKey[9] === parentId
        ? previousData
        : undefined
    ),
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
    // 占位数据属于上一组筛选，不能在它之上继续翻页；下一页失败时交由“重试”按钮触发，避免死循环。
    if (
      !sentinel
      || !pages.hasNextPage
      || pages.isFetchingNextPage
      || pages.isFetchNextPageError
      || pages.isPlaceholderData
      || typeof IntersectionObserver === "undefined"
    ) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) void pages.fetchNextPage();
    }, { rootMargin: "600px 0px" });
    observer.observe(sentinel);
    return () => observer.disconnect();
  }, [pages.fetchNextPage, pages.hasNextPage, pages.isFetchingNextPage, pages.isFetchNextPageError, pages.isPlaceholderData]);

  const loadedItems = useMemo(() => {
    const seen = new Set<string>();
    const items: MediaItem[] = [];
    for (const page of pages.data?.pages ?? []) {
      for (const item of page.items ?? []) {
        if (seen.has(item.id)) continue;
        seen.add(item.id);
        items.push(item);
      }
    }
    return items;
  }, [pages.data?.pages]);

  const loadedItemIds = useMemo(() => new Set(loadedItems.map((item) => item.id)), [loadedItems]);

  const selectedItems = useMemo(
    () => loadedItems.filter((item) => selectedIds.has(item.id)),
    [loadedItems, selectedIds],
  );
  liveSelectedIdsRef.current = selectedItems.map((item) => item.id);

  // Prune ghost selections if selected items disappear after deletion or background refresh.
  useEffect(() => {
    if (!pages.data || pages.isPlaceholderData) return;
    setSelectedIds((current) => {
      if (current.size === 0) return current;
      let changed = false;
      const next = new Set<string>();
      for (const id of current) {
        if (loadedItemIds.has(id)) {
          next.add(id);
        } else {
          changed = true;
        }
      }
      return changed ? next : current;
    });
  }, [loadedItemIds, pages.data, pages.isPlaceholderData]);

  useEffect(() => {
    if (!mergeOpen) return;
    if (selectedItems.length < 2) {
      setMergeOpen(false);
      setMergePrimaryId(undefined);
      return;
    }
    if (!mergePrimaryId || !selectedItems.some((item) => item.id === mergePrimaryId)) {
      setMergePrimaryId(selectedItems[0]?.id);
    }
  }, [mergeOpen, mergePrimaryId, selectedItems]);

  if (pages.error && !pages.data) return <section className="lux-page-state"><h1>媒体库加载失败</h1><p>{pages.error.message}</p></section>;
  if (!library && !libraries.isPending) return <section className="lux-page-state"><h1>媒体库不存在</h1><p>这个媒体库可能已被删除或你没有访问权限。</p></section>;
  if (pages.isPending) return <LibraryPageLoadingState libraryName={library?.name} />;

  const total = pages.data?.pages[0]?.total;
  const sortOrderLabel = formatLibrarySortOrderLabel(sortBy, sortOrder);
  const activeFilterChips = showFilters
    ? collectActiveLibraryFilterChips(filters, metadataStatus)
    : collectActiveLibraryFilterChips(EMPTY_LIBRARY_FILTERS, metadataStatus);
  const firstSelectedType = selectedItems[0]?.itemType;
  const canMergeSelectedItems = !isHomeVideos
    && selectedItems.length >= 2
    && (firstSelectedType === "MOVIE" || firstSelectedType === "SERIES")
    && selectedItems.every((item) => item.itemType === firstSelectedType);
  const allSelectedPending = selectedItems.length > 0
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

  function toggleSortOrder() {
    const nextSortOrder: LibrarySortOrder = sortOrder === "Ascending" ? "Descending" : "Ascending";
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

  function selectYearPreset(year: string) {
    setYearDraft(year);
    setSearchParams(setLibraryFilterParam(searchParams, "year", year || undefined));
  }

  function clearLibraryFilters() {
    setYearDraft("");
    const next = clearLibraryFilterParams(searchParams);
    next.delete("metadataStatus");
    setSearchParams(next);
  }

  function removeFilterChip(key: ActiveFilterChip["key"]) {
    if (key === "type") changeTypeFilter("ALL");
    else if (key === "year") selectYearPreset("");
    else if (key === "played") changePlayedFilter("ALL");
    else if (key === "favorite") changeFavoriteFilter("ALL");
    else if (key === "metadata") changeMetadataStatus("ALL");
  }

  function toggleSelectionMode() {
    setSelectionMode((value) => !value);
    setSelectedIds(new Set());
    setConfirmNotice(undefined);
    setMergeOpen(false);
    setMergePrimaryId(undefined);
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

  const isFilteredView = filtersActive || metadataStatus === "PENDING";
  const itemCount = total ?? (isFilteredView ? undefined : library?.itemCount);
  const headerMeta = isGlobalCollectionLibrary
    ? "按默认上映顺序"
    : isHomeVideos && folderPath.length > 0
      ? folderPath.at(-1)?.title
      : typeof itemCount === "number" && itemCount >= 0
        ? `共 ${itemCount.toLocaleString("zh-CN")} 项`
        : isFilteredView && !pages.hasNextPage
          ? `共 ${loadedItems.length.toLocaleString("zh-CN")} 项`
          : undefined;
  const showSelectionBar = !isGlobalCollectionLibrary
    && canManageServer
    && (selectionMode || Boolean(confirmNotice) || Boolean(confirmMetadata.error));
  const isAllQuickFilter = !filtersActive && metadataStatus !== "PENDING";

  return (
    <section className="lux-page lux-page-narrow">
      <BrowsePageHeader
        title={library?.name || "媒体库"}
        meta={headerMeta}
        leading={isHomeVideos && folderPath.length ? (
          <button
            type="button"
            className="lux-browse-pill lux-browse-back-pill"
            aria-label="返回上一级"
            onClick={goToParentFolder}
          >
            <ArrowLeft size={15} aria-hidden="true" />
            <span>上一级</span>
          </button>
        ) : null}
        actions={!isGlobalCollectionLibrary ? (
          <>
            <div className="lux-sort-combo" aria-label="媒体库排序">
              <LuxSelect
                className="lux-sort-combo-select"
                value={sortBy}
                options={LIBRARY_SORT_OPTIONS}
                onChange={changeSortBy}
                aria-label="排序方式"
              />
              <span className="lux-sort-combo-divider" aria-hidden="true" />
              <button
                type="button"
                className="lux-sort-dir-btn"
                aria-label="排序顺序"
                title={`当前：${sortOrderLabel}，点击切换顺序`}
                data-value={sortOrder}
                onClick={toggleSortOrder}
              >
                {sortOrder === "Descending"
                  ? <ArrowDownWideNarrow size={15} aria-hidden="true" />
                  : <ArrowUpNarrowWide size={15} aria-hidden="true" />}
                <span className="lux-sr-only">{sortOrderLabel}</span>
              </button>
            </div>
            {showFilters ? (
              <LibraryFilterPopover
                showTypeFilter={filterTypes.length > 1}
                showMetadataPending={showMetadataPending}
                filters={filters}
                metadataStatus={metadataStatus}
                yearDraft={yearDraft}
                onYearDraftChange={setYearDraft}
                onCommitYear={commitYearFilter}
                onSelectYearPreset={selectYearPreset}
                onChangeType={changeTypeFilter}
                onChangePlayed={changePlayedFilter}
                onChangeFavorite={changeFavoriteFilter}
                onChangeMetadataStatus={changeMetadataStatus}
                onClearAll={clearLibraryFilters}
              />
            ) : showMetadataPending ? (
              <button
                type="button"
                className={`lux-browse-pill${metadataStatus === "PENDING" ? " is-active" : ""}`}
                aria-label="元数据状态"
                aria-pressed={metadataStatus === "PENDING"}
                onClick={() => changeMetadataStatus(metadataStatus === "PENDING" ? "ALL" : "PENDING")}
              >
                <span>待确认</span>
              </button>
            ) : null}
            {canManageServer ? (
              <button
                type="button"
                className={`lux-browse-pill${selectionMode ? " is-active" : ""}`}
                aria-label={selectionMode ? "退出媒体库多选" : "开启媒体库多选"}
                aria-pressed={selectionMode}
                onClick={toggleSelectionMode}
              >
                <ListChecks size={15} aria-hidden="true" />
                <span>{selectionMode ? "退出多选" : "多选"}</span>
              </button>
            ) : null}
          </>
        ) : undefined}
      >
        {showFilters ? (
          <div className="lux-library-quick-pills" role="group" aria-label="快捷筛选">
            <button
              type="button"
              className={`lux-browse-filter-pill${isAllQuickFilter ? " is-active" : ""}`}
              aria-pressed={isAllQuickFilter}
              onClick={clearLibraryFilters}
            >
              全部
            </button>
            <button
              type="button"
              className={`lux-browse-filter-pill${filters.played === false ? " is-active" : ""}`}
              aria-pressed={filters.played === false}
              onClick={() => changePlayedFilter(filters.played === false ? "ALL" : "UNPLAYED")}
            >
              未观看
            </button>
            <button
              type="button"
              className={`lux-browse-filter-pill${filters.played === true ? " is-active" : ""}`}
              aria-pressed={filters.played === true}
              onClick={() => changePlayedFilter(filters.played === true ? "ALL" : "PLAYED")}
            >
              已观看
            </button>
            <button
              type="button"
              className={`lux-browse-filter-pill${filters.favoriteOnly ? " is-active" : ""}`}
              aria-pressed={filters.favoriteOnly}
              onClick={() => changeFavoriteFilter(filters.favoriteOnly ? "ALL" : "FAVORITE")}
            >
              已收藏
            </button>
            {filterTypes.length > 1 ? (
              <>
                <button
                  type="button"
                  className={`lux-browse-filter-pill${filters.itemType === "MOVIE" ? " is-active" : ""}`}
                  aria-pressed={filters.itemType === "MOVIE"}
                  onClick={() => changeTypeFilter(filters.itemType === "MOVIE" ? "ALL" : "MOVIE")}
                >
                  仅电影
                </button>
                <button
                  type="button"
                  className={`lux-browse-filter-pill${filters.itemType === "SERIES" ? " is-active" : ""}`}
                  aria-pressed={filters.itemType === "SERIES"}
                  onClick={() => changeTypeFilter(filters.itemType === "SERIES" ? "ALL" : "SERIES")}
                >
                  仅剧集
                </button>
              </>
            ) : null}
            {showMetadataPending ? (
              <button
                type="button"
                className={`lux-browse-filter-pill${metadataStatus === "PENDING" ? " is-active" : ""}`}
                aria-pressed={metadataStatus === "PENDING"}
                onClick={() => changeMetadataStatus(metadataStatus === "PENDING" ? "ALL" : "PENDING")}
              >
                待识别
              </button>
            ) : null}
          </div>
        ) : null}
        <LibraryActiveFilterChips
          chips={activeFilterChips}
          onRemove={removeFilterChip}
          onClearAll={clearLibraryFilters}
        />
        {showSelectionBar ? (
          <LibrarySelectionToolbar
            selectionMode={selectionMode}
            selectedCount={selectedItems.length}
            confirmNotice={confirmNotice}
            confirmErrorMessage={confirmMetadata.error?.message}
            canMergeSelectedItems={canMergeSelectedItems}
            allSelectedPending={allSelectedPending}
            mergePending={mergeItems.isPending}
            confirmPending={confirmMetadata.isPending}
            onOpenMerge={() => {
              mergeItems.reset();
              setMergePrimaryId(selectedItems[0]?.id);
              setMergeOpen(true);
            }}
            onConfirmMetadata={() => confirmMetadata.mutate(libraryId)}
            onExitSelectionMode={toggleSelectionMode}
          />
        ) : null}
      </BrowsePageHeader>
      {pages.isPlaceholderData && pages.isFetching ? <p className="lux-muted-copy lux-browse-updating" role="status">正在更新列表…</p> : null}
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
            selectionMode={!isGlobalCollectionLibrary && canManageServer && selectionMode}
            selected={selectedIds.has(item.id)}
            onSelectionChange={handleSelectionChange}
          />
        )}
      />
      {mergeOpen && canManageServer ? (
        <LibraryMergeDialog
          items={selectedItems}
          primaryId={mergePrimaryId}
          pending={mergeItems.isPending}
          errorMessage={mergeItems.error?.message}
          onSelectPrimary={setMergePrimaryId}
          onClose={() => {
            setMergeOpen(false);
            mergeItems.reset();
          }}
          onConfirm={() => mergeItems.mutate(libraryId)}
        />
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
      {!pages.hasNextPage && loadedItems.length ? <p className="lux-muted-copy lux-browse-end-hint" role="status">已加载全部 {total ?? loadedItems.length} 项</p> : null}
    </section>
  );
}
