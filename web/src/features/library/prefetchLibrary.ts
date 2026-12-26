import type { QueryClient } from "@tanstack/react-query";
import { api } from "../../lib/api/client";
import { queryKeys } from "../../lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID, type Library, type MediaItem, type PageResponse } from "../../lib/api/types";
import { readLibrarySortPreference } from "./librarySort";

export function prefetchLibraryPage(queryClient: QueryClient, library: Library) {
  const normalizedKind = String(library.kind ?? "").toUpperCase();
  const isGlobalCollectionLibrary = library.id === GLOBAL_COLLECTION_LIBRARY_ID
    || normalizedKind === "COLLECTIONS"
    || normalizedKind === "BOXSETS";
  const isHomeVideos = !isGlobalCollectionLibrary && library.kind === "HOMEVIDEOS";
  const itemTypes = isGlobalCollectionLibrary
    ? "BOX_SET"
    : isHomeVideos
      ? undefined
      : "MOVIE,SERIES";
  const parentId = isHomeVideos ? "root" : undefined;
  const { sortBy, sortOrder } = readLibrarySortPreference(library.id);
  const libraryQueryKey = queryKeys.library(library.id, 1, itemTypes, sortBy, sortOrder, "all");
  return queryClient.prefetchInfiniteQuery({
    queryKey: parentId ? [...libraryQueryKey, parentId] : libraryQueryKey,
    queryFn: ({ pageParam }) => api.libraryItems(library.id, pageParam, itemTypes, {
      sortBy,
      sortOrder,
      fields: "card",
      count: false,
      ...(parentId ? { parentId } : {}),
    }),
    initialPageParam: 1,
    getNextPageParam: (lastPage: PageResponse<MediaItem>) => {
      const page = lastPage.page ?? 1;
      if (typeof lastPage.hasNext === "boolean") return lastPage.hasNext ? page + 1 : undefined;
      const pageSize = lastPage.pageSize ?? 24;
      const total = lastPage.total ?? 0;
      return page * pageSize < total ? page + 1 : undefined;
    },
  });
}
