import type {
  AdminJob,
  AdminMetadataReidentifyStart,
  CollectionDetailResponse,
  DiscoverChartsResponse,
  HomeCarouselResponse,
  HomeLatestLibrariesResponse,
  HomeResponse,
  LibrariesResponse,
  MediaActor,
  MediaItem,
  ItemMetadata,
  ItemImagesResponse,
  ItemImageSelectResponse,
  ItemSubtitleDownloadResponse,
  ItemSubtitlePluginsResponse,
  ItemSubtitleSearchResponse,
  ImageSearchResponse,
  MetadataFieldName,
  PageResponse,
  SimilarItemsQuery,
  SimilarItemsResponse,
  PersonDetail,
  MetadataRefreshMode,
  LibraryItemsOptions,
} from "../types";
import { AuthApiClient } from "./auth";
import { withHomeRequestTimeout } from "../transport";

export class CatalogApiClient extends AuthApiClient {
  home(signal?: AbortSignal) {
    return withHomeRequestTimeout(
      (requestSignal) => this.request<HomeResponse>("/api/v1/home", { signal: requestSignal }),
      signal,
    );
  }

  discoverCharts(lang = "zh-CN", signal?: AbortSignal) {
    const params = new URLSearchParams({ lang });
    return this.request<DiscoverChartsResponse>(`/api/v1/discover/charts?${params}`, { signal });
  }

  refreshDiscoverCharts(lang = "zh-CN") {
    const params = new URLSearchParams({ lang });
    return this.request<DiscoverChartsResponse>(`/api/v1/discover/charts/refresh?${params}`, {
      method: "POST",
    });
  }

  searchHexDiscover(query: string, kind: "movie" | "tv" | "multi" = "multi", year?: number) {
    const params = new URLSearchParams({ q: query, kind });
    if (year != null && year > 0) params.set("year", String(year));
    return this.request<{
      results?: Array<{
        kind?: string;
        tmdb_id?: number;
        douban_id?: string;
        title?: string;
        original_title?: string;
        year?: number;
        subscribed?: boolean;
        subscription_id?: number;
      }>;
      source?: string;
      tmdb_warning?: string | null;
      warning?: string | null;
    }>(`/api/hex/discover/search?${params}`);
  }

  prepareHexSubscription(kind: "movie" | "tv", tmdbId: number) {
    return this.request<{
      kind: "movie" | "tv";
      tmdb_id: number;
      title: string;
      existing_subscription_id?: number | null;
      existing_subscription?: { id: number } | null;
      selection_mode?: string;
      default_selection_mode?: string;
      matched_rule_set_id?: number | null;
      default_rule_set_id?: number | null;
      default_storage_id?: string;
      default_target_storage_id?: string;
      default_source_ids?: string[];
      seasons?: Array<{ season_number: number }>;
      available_seasons?: Array<{ season_number: number }>;
    }>("/api/hex/subscriptions/prepare", {
      method: "POST",
      body: JSON.stringify({ kind, tmdb_id: tmdbId }),
    });
  }

  createHexSubscription(payload: {
    kind: "movie" | "tv";
    tmdb_id: number;
    selection_mode?: string;
    rule_set_id?: number | null;
    seasons?: number[];
    follow_future?: boolean;
    target_storage_id?: string;
    source_ids?: string[];
    upgrade_enabled?: boolean;
    search_immediately?: boolean;
  }) {
    return this.request<{
      reused?: boolean;
      search_running?: boolean;
      subscription?: { id: number };
    }>("/api/hex/subscriptions", {
      method: "POST",
      body: JSON.stringify(payload),
    });
  }

  homeCarousel(signal?: AbortSignal) {
    return withHomeRequestTimeout(
      (requestSignal) => this.request<HomeCarouselResponse>("/api/v1/home/carousel", { signal: requestSignal }),
      signal,
    );
  }

  homeLibraries(signal?: AbortSignal) {
    return withHomeRequestTimeout(
      (requestSignal) => this.request<LibrariesResponse>("/api/v1/libraries", { signal: requestSignal }),
      signal,
    );
  }

  homeContinueWatching(signal?: AbortSignal) {
    const params = new URLSearchParams({ page: "1", pageSize: "10" });
    return withHomeRequestTimeout(
      (requestSignal) => this.request<PageResponse<MediaItem>>(
        `/api/v1/continue-watching?${params}`,
        { signal: requestSignal },
      ),
      signal,
    );
  }

  removeContinueWatching(itemId: string) {
    return this.request<void>(
      `/api/v1/continue-watching/${encodeURIComponent(itemId)}`,
      { method: "DELETE" },
    );
  }

  homeLibraryLatest(libraryId: string, signal?: AbortSignal) {
    return withHomeRequestTimeout(
      (requestSignal) => this.request<PageResponse<MediaItem>>(
        `/api/v1/libraries/${encodeURIComponent(libraryId)}/latest`,
        { signal: requestSignal },
      ),
      signal,
    );
  }

  homeLibrariesLatest(libraryIds: readonly string[], signal?: AbortSignal) {
    const params = new URLSearchParams();
    for (const libraryId of libraryIds) {
      params.append("libraryId", libraryId);
    }
    return withHomeRequestTimeout(
      (requestSignal) => this.request<HomeLatestLibrariesResponse>(
        `/api/v1/home/libraries/latest?${params}`,
        { signal: requestSignal },
      ),
      signal,
    );
  }

  favorites(page = 1) {
    const params = new URLSearchParams({ page: String(page), pageSize: "24" });
    return this.request<PageResponse<MediaItem>>(`/api/v1/favorites?${params}`);
  }

  watchHistory(page = 1) {
    const params = new URLSearchParams({ page: String(page), pageSize: "24" });
    return this.request<PageResponse<MediaItem>>(`/api/v1/watch-history?${params}`);
  }

  libraries() {
    return this.request<LibrariesResponse>("/api/v1/libraries");
  }

  libraryItems(
    libraryId: string,
    page = 1,
    itemTypes?: string,
    options: LibraryItemsOptions = {},
  ) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(options.pageSize ?? 24) });
    if (itemTypes) params.set("itemType", itemTypes);
    if (options.sortBy) params.set("sortBy", options.sortBy);
    if (options.sortOrder) params.set("sortOrder", options.sortOrder);
    if (options.metadataStatus) params.set("metadataStatus", options.metadataStatus);
    if (options.year != null) params.set("year", String(options.year));
    if (options.isPlayed != null) params.set("is_played", String(options.isPlayed));
    if (options.isFavorite != null) params.set("is_favorite", String(options.isFavorite));
    if (options.parentId) params.set("parentId", options.parentId);
    if (options.fields) params.set("fields", options.fields);
    if (options.count === false) params.set("count", "false");
    return this.request<PageResponse<MediaItem>>(
      `/api/v1/libraries/${encodeURIComponent(libraryId)}/items?${params}`,
    );
  }

  collection(collectionId: string, page = 1, pageSize = 24) {
    const params = new URLSearchParams({ page: String(page), pageSize: String(pageSize) });
    return this.request<CollectionDetailResponse>(
      `/api/v1/collections/${encodeURIComponent(collectionId)}?${params}`,
    );
  }

  setCollectionSourcePreference(
    collectionId: string,
    workItemId: string,
    selection: { sourceItemId: string; mediaSourceId?: string | null },
  ) {
    return this.request<void>(
      `/api/v1/collections/${encodeURIComponent(collectionId)}/items/${encodeURIComponent(workItemId)}/source`,
      { method: "PUT", body: JSON.stringify(selection) },
    );
  }

  search(query: string, page = 1) {
    const params = new URLSearchParams({ q: query, page: String(page), pageSize: "24" });
    return this.request<PageResponse<MediaItem>>(`/api/v1/search?${params}`);
  }

  searchPeople(query: string, page = 1) {
    const params = new URLSearchParams({ q: query, page: String(page), pageSize: "12" });
    return this.request<PageResponse<MediaActor>>(`/api/v1/people?${params}`);
  }

  item(itemId: string) {
    return this.request<MediaItem>(`/api/v1/items/${encodeURIComponent(itemId)}`);
  }

  similarItems(itemId: string, options: SimilarItemsQuery = {}) {
    const params = new URLSearchParams({ limit: String(options.limit ?? 12) });
    return this.request<SimilarItemsResponse>(
      `/api/v1/items/${encodeURIComponent(itemId)}/similar?${params}`,
    );
  }

  person(personId: string) {
    return this.request<PersonDetail>(`/api/v1/people/${encodeURIComponent(personId)}`);
  }

  personItems(personId: string, page = 1) {
    const params = new URLSearchParams({ page: String(page), pageSize: "24" });
    return this.request<PageResponse<MediaItem>>(
      `/api/v1/people/${encodeURIComponent(personId)}/items?${params}`,
    );
  }

  setPersonFavorite(personId: string, favorite: boolean) {
    return this.request<void>(`/api/v1/people/${encodeURIComponent(personId)}/favorite`, {
      method: "PUT",
      body: JSON.stringify({ favorite }),
    });
  }

  updatePerson(
    personId: string,
    input: {
      name: string;
      biography?: string;
      birthday?: string;
      deathday?: string;
      knownForDepartment?: string;
      placeOfBirth?: string;
      providerIds?: Record<string, string>;
      genres?: string[];
      tags?: string[];
      productionLocations?: string[];
      premiereDate?: string;
      productionYear?: number;
      taglines?: string[];
    },
  ) {
    return this.request<PersonDetail>(`/api/v1/people/${encodeURIComponent(personId)}`, {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  itemMetadata(itemId: string) {
    return this.request<ItemMetadata>(`/api/v1/items/${encodeURIComponent(itemId)}/metadata`);
  }

  updateItemMetadata(
    itemId: string,
    input: {
      title: string;
      originalTitle?: string;
      overview?: string;
      productionYear?: number;
      lockedFields: MetadataFieldName[];
    },
  ) {
    return this.request<ItemMetadata>(`/api/v1/items/${encodeURIComponent(itemId)}/metadata`, {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  async setItemMetadataLock(itemId: string, locked: boolean) {
    const metadata = await this.itemMetadata(itemId);
    return this.updateItemMetadata(itemId, {
      title: metadata.title,
      originalTitle: metadata.originalTitle ?? undefined,
      overview: metadata.overview ?? undefined,
      productionYear: metadata.productionYear ?? undefined,
      lockedFields: locked ? ["title", "originalTitle", "overview", "productionYear"] : [],
    });
  }

  startItemMetadataRefresh(itemId: string, mode: MetadataRefreshMode) {
    return this.request<AdminMetadataReidentifyStart>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/metadata/refresh`,
      {
        method: "POST",
        body: JSON.stringify({ mode }),
      },
    );
  }

  startItemFolderScan(itemId: string) {
    return this.request<{ job: AdminJob }>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/scan`,
      { method: "POST" },
    );
  }

  updateItemSubtitle(
    itemId: string,
    streamIndex: number,
    input: {
      sourceId: string;
      title?: string;
      language?: string;
      isDefault: boolean;
      isForced: boolean;
    },
  ) {
    return this.request<{
      sourceId: string;
      streamIndex: number;
      title?: string | null;
      language?: string | null;
      isDefault: boolean;
      isForced: boolean;
    }>(`/api/v1/admin/items/${encodeURIComponent(itemId)}/subtitles/${streamIndex}`, {
      method: "PATCH",
      body: JSON.stringify(input),
    });
  }

  itemSubtitlePlugins(itemId: string) {
    return this.request<ItemSubtitlePluginsResponse>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/subtitles/plugins`,
    );
  }

  searchItemSubtitles(
    itemId: string,
    input: {
      pluginId?: string;
      query?: string;
      languages?: string[];
    } = {},
  ) {
    return this.request<ItemSubtitleSearchResponse>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/subtitles/search`,
      {
        method: "POST",
        body: JSON.stringify(input),
      },
    );
  }

  downloadItemSubtitle(
    itemId: string,
    input: {
      pluginId?: string;
      candidateId: string;
      sourceId?: string;
      language?: string;
      format?: string;
      title?: string;
      isDefault?: boolean;
      isForced?: boolean;
      overwrite?: boolean;
    },
  ) {
    return this.request<ItemSubtitleDownloadResponse>(
      `/api/v1/admin/items/${encodeURIComponent(itemId)}/subtitles/download`,
      {
        method: "POST",
        body: JSON.stringify(input),
      },
    );
  }

  deleteItem(itemId: string, sourceId?: string) {
    const query = sourceId ? `?sourceId=${encodeURIComponent(sourceId)}` : "";
    return this.request<void>(`/api/v1/admin/items/${encodeURIComponent(itemId)}${query}`, {
      method: "DELETE",
    });
  }

  itemImages(itemId: string) {
    return this.request<ItemImagesResponse>(`/api/v1/items/${encodeURIComponent(itemId)}/images`);
  }

  searchItemImages(itemId: string, input: { imageType: string; language: string; source: string }) {
    return this.request<ImageSearchResponse>(
      `/api/v1/items/${encodeURIComponent(itemId)}/images/search`,
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  selectItemImage(itemId: string, input: { imageType: string; url: string; language?: string | null }) {
    return this.request<ItemImageSelectResponse>(
      `/api/v1/items/${encodeURIComponent(itemId)}/images/select`,
      { method: "POST", body: JSON.stringify(input) },
    );
  }

  children(itemId: string, options: { itemType?: string; seasonId?: string; page?: number; pageSize?: number } = {}) {
    const params = new URLSearchParams({ page: String(options.page ?? 1), pageSize: String(options.pageSize ?? 100) });
    if (options.itemType) params.set("itemType", options.itemType);
    if (options.seasonId) params.set("seasonId", options.seasonId);
    return this.request<PageResponse<MediaItem>>(
      `/api/v1/items/${encodeURIComponent(itemId)}/children?${params}`,
    );
  }
}
