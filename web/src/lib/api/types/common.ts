export type LibraryKind = "MOVIE" | "SERIES" | "MIXED" | "HOMEVIDEOS";

export const GLOBAL_COLLECTION_LIBRARY_ID = "00000000-0000-7000-8000-000000000538";

export type PageResponse<T> = {
  items?: T[];
  page?: number;
  pageSize?: number;
  total?: number;
  hasNext?: boolean;
};

export type AdminUserLibraryAccessMode = "ALL" | "SELECTED" | "NONE";

export type AdminIpLocation = {
  location?: string | null;
  district?: string | null;
  street?: string | null;
  isp?: string | null;
};

export type MetadataRefreshMode = "FILL_MISSING" | "FULL_REFRESH";

export type { ApiError } from "../generated/ApiError";
export type { ApiErrorCode } from "../generated/ApiErrorCode";
export type { ApiErrorEnvelope } from "../generated/ApiErrorEnvelope";

export type ApiErrorBody = {
  error?: {
    code?: string;
    message?: string;
    requestId?: string;
  };
};

export type LibrarySortBy = "Name" | "DateCreated" | "PremiereDate" | "CommunityRating";
export type LibrarySortOrder = "Ascending" | "Descending";
export type LibraryItemsOptions = {
  sortBy?: LibrarySortBy;
  sortOrder?: LibrarySortOrder;
  metadataStatus?: "PENDING";
  /** 按发行年份筛选；参数名与 `LuxPageQuery::year` 一致。 */
  year?: number;
  /** 按已看/未看筛选；以 `is_played` 下发。 */
  isPlayed?: boolean;
  /** 只看收藏；以 `is_favorite` 下发。 */
  isFavorite?: boolean;
  pageSize?: number;
  parentId?: string;
  fields?: "card";
  count?: boolean;
};

export type AdminDirectoryEntry = {
  name: string;
  path: string;
};

export type AdminDirectoryPage = {
  path: string;
  parentPath: string | null;
  directories: AdminDirectoryEntry[];
  page: number;
  pageSize: number;
  hasMore: boolean;
};
