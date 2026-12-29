import type { LibraryKind, PageResponse } from "./common";
import type { ActorView } from "../generated/ActorView";

export type { ActorView } from "../generated/ActorView";
export type { LuxPeopleSearchResponse } from "../generated/LuxPeopleSearchResponse";
export type { DiscoverChartKind } from "../generated/DiscoverChartKind";
export type { DiscoverChartItem } from "../generated/DiscoverChartItem";
export type { DiscoverChartList } from "../generated/DiscoverChartList";
export type { DiscoverChartsResponse } from "../generated/DiscoverChartsResponse";

export type Library = {
  id: string;
  name: string;
  kind: LibraryKind;
  coverImageUrl?: string | null;
  itemCount?: number;
  latest?: MediaItem[];
};

export type LibrariesResponse = {
  libraries?: Library[];
  showMetadataPending?: boolean;
};

export type ImageTags = Partial<Record<"poster" | "fanart" | "backdrop" | "thumb" | "logo", string>>;

export type UserData = {
  isPlayed?: boolean;
  isFavorite?: boolean;
  playCount?: number;
  positionTicks?: number;
  lastPlayedAt?: number | null;
  /** @deprecated Older Web clients used this name; prefer positionTicks. */
  playbackPositionTicks?: number;
};

export type MediaStream = {
  index: number;
  type?: string | null;
  codec?: string | null;
  language?: string | null;
  title?: string | null;
  isExternal?: boolean;
  isDefault?: boolean;
  isForced?: boolean;
  details?: Record<string, unknown>;
};

export type MediaChapter = {
  startPositionTicks: number;
  name?: string | null;
  markerType: string;
  chapterIndex: number;
};

export type MediaSource = {
  id: string;
  sourceKind?: string | null;
  qualityLabel?: string | null;
  editionName?: string | null;
  container?: string | null;
  size?: number | null;
  bitrate?: number | null;
  durationTicks?: number | null;
  externalUrl?: string | null;
  probeStatus?: string | null;
  isDefault?: boolean;
  /** Parts of one version (cd1, cd2 ...) share a key; absent in older responses. */
  versionKey?: string;
  partIndex?: number | null;
  streams?: MediaStream[];
  /** Chapters belong to this media source; absent in older cached responses. */
  chapters?: MediaChapter[];
};

export type MediaActor = Pick<ActorView, "id" | "name"> &
  Partial<Omit<ActorView, "id" | "name">>;

export type PersonDetail = MediaActor;

export type MediaNfoCredit = {
  providerId?: string | null;
  name: string;
};

export type MediaNfoDetails = {
  rating?: number | null;
  votes?: number | null;
  tagline?: string | null;
  premiered?: string | null;
  releaseDate?: string | null;
  aired?: string | null;
  lastAirDate?: string | null;
  runtime?: number | null;
  status?: string | null;
  originalLanguage?: string | null;
  website?: string | null;
  setName?: string | null;
  setId?: string | null;
  certification?: string | null;
  countries?: string[];
  genres?: string[];
  studios?: string[];
  providerIds?: Record<string, string> | null;
  directors?: MediaNfoCredit[];
  writers?: MediaNfoCredit[];
  seasonNumber?: number | null;
  episodeNumber?: number | null;
  trailers?: string[];
};

export type MediaItem = {
  id: string;
  libraryId?: string | null;
  title?: string | null;
  name?: string | null;
  sortTitle?: string | null;
  originalTitle?: string | null;
  overview?: string | null;
  itemType?: "MOVIE" | "SERIES" | "SEASON" | "EPISODE" | "BOX_SET" | string;
  premiereDate?: string | null;
  lastAirDate?: string | null;
  status?: string | null;
  originalLanguage?: string | null;
  productionYear?: number | null;
  rating?: number | null;
  ratingSource?: string | null;
  genres?: string[];
  providerIds?: Record<string, string> | null;
  seasonCount?: number | null;
  episodeCount?: number | null;
  runtimeTicks?: number | null;
  defaultDurationTicks?: number | null;
  addedAt?: number | null;
  imageTags?: ImageTags;
  userData?: UserData;
  mediaSources?: MediaSource[];
  actors?: MediaActor[];
  nfo?: MediaNfoDetails | null;
  parentId?: string | null;
  seriesId?: string | null;
  seriesName?: string | null;
  indexNumber?: number | null;
  parentIndexNumber?: number | null;
  memberCount?: number | null;
  posterItemId?: string | null;
  metadataPending?: boolean;
  localMetadataPending?: boolean;
};

export type CollectionSourceVersion = {
  id: string;
  editionName?: string | null;
  qualityLabel?: string | null;
  container?: string | null;
};

export type CollectionSourceCopy = {
  itemId: string;
  libraryId: string;
  libraryName: string;
  title: string;
  posterImageTag?: string | null;
  versions: CollectionSourceVersion[];
};

export type CollectionMember = MediaItem & {
  sources: CollectionSourceCopy[];
  preferredSourceItemId?: string | null;
  preferredMediaSourceId?: string | null;
};

export type CollectionDetailResponse = {
  collection: MediaItem;
  items: CollectionMember[];
  page: number;
  pageSize: number;
  total: number;
};

// The item metadata and image types are generated from the Rust DTOs so a renamed or
// removed field fails `tsc` instead of a request at runtime. Regenerate with
// `scripts/generate-api-types.sh`; `scripts/check-api-types.sh` fails on stale output.
// The exported names below are unchanged for the rest of the Web app.
export type { MetadataField as MetadataFieldName } from "../generated/MetadataField";

export type { ItemMetadata } from "../generated/ItemMetadata";

export type { ItemImage } from "../generated/ItemImage";

export type { ItemImagesResponse } from "../generated/ItemImagesResponse";

export type { ItemImageSelectResponse } from "../generated/ItemImageSelectResponse";

// `GET /api/v1/tags` has no Web consumer yet; the bindings are generated from the Rust DTO so a
// future page cannot drift from the endpoint.
export type { LuxTag } from "../generated/LuxTag";

export type { LuxTagsResponse } from "../generated/LuxTagsResponse";

export type { ImageSearchResult } from "../generated/ImageSearchResult";

export type { ImageSearchResponse } from "../generated/ImageSearchResponse";

export type HomeResponse = {
  libraries?: Library[];
  recommended?: MediaItem[];
  continueWatching?: MediaItem[];
  continueWatchingTotal?: number;
  recentlyAdded?: MediaItem[];
  recentlyAddedTotal?: number;
};

export type HomeCarouselResponse = {
  recommended?: MediaItem[];
};

export type HomeLatestLibrariesResponse = {
  libraries: Array<{
    libraryId: string;
    items: MediaItem[];
  }>;
};

/** Query options for `GET /api/v1/items/{item_id}/similar`; the Web section only asks for one page. */
export type SimilarItemsQuery = {
  limit?: number;
};

/** Similar items reuse the standard catalog page envelope (LUX-899). */
export type SimilarItemsResponse = PageResponse<MediaItem>;

export type AdminMetadataBatchConfirmation = {
  confirmedCount: number;
  failedCount: number;
  failedItemIds: string[];
};

export type AdminItemMergeResult = {
  primaryItemId: string;
  mergedItemIds: string[];
};

export type AdminItemMergeRecord = {
  id: string;
  mergedItemId: string;
  mergedItemTitle: string;
  itemType: string;
  origin: string;
  mergedAt: number;
  undoneAt: number | null;
  sourceCount: number;
};

export type AdminItemUnmergeResult = {
  primaryItemId: string;
  mergedItemId: string;
  libraryId: string;
  itemType: string;
  restoredItemIds: string[];
  restoredSourceCount: number;
  userStateRestored: boolean;
};

export type AdminMetadataCandidate = {
  id: string;
  itemId: string;
  itemTitle: string;
  provider: string;
  providerId: string;
  candidate: Record<string, unknown>;
  score: number;
  status: string;
  expiresAt?: string | null;
  fieldDiffs: Array<{ field: string; current?: unknown; candidate?: unknown; provenance?: unknown }>;
};

export type ItemSubtitlePluginSummary = {
  id: string;
  name: string;
  version: string;
  description?: string | null;
};

export type ItemSubtitlePluginsResponse = {
  plugins: ItemSubtitlePluginSummary[];
};

export type ItemSubtitleSearchCandidate = {
  id: string;
  title: string;
  language: string;
  format: string;
  hearingImpaired?: boolean;
  forced?: boolean;
  score?: number | null;
  downloads?: number | null;
  provider?: string | null;
  release?: string | null;
};

export type ItemSubtitleSearchResponse = {
  pluginId: string;
  candidates: ItemSubtitleSearchCandidate[];
};

export type ItemSubtitleDownloadResponse = {
  pluginId: string;
  itemId: string;
  sourceId: string;
  streamIndex: number;
  language: string;
  format: string;
  bytes: number;
  title?: string | null;
  isDefault: boolean;
  isForced: boolean;
};
