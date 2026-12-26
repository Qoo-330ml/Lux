// @vitest-environment jsdom

import { QueryClient } from "@tanstack/react-query";
import { afterEach, describe, expect, it, vi } from "vitest";
import { prefetchLibraryPage } from "../src/features/library/prefetchLibrary";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../src/lib/api/types";

describe("prefetchLibraryPage", () => {
  afterEach(() => {
    localStorage.clear();
    vi.restoreAllMocks();
  });

  it("prefetches the global Collections library using BOX_SET and the matching LibraryPage query key", async () => {
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "col-1", title: "指环王系列", itemType: "BOX_SET" }],
      page: 1,
      pageSize: 24,
      total: 1,
      hasNext: false,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await prefetchLibraryPage(queryClient, {
      id: GLOBAL_COLLECTION_LIBRARY_ID,
      name: "合集",
      kind: "MIXED",
    });

    expect(libraryItems).toHaveBeenCalledWith(
      GLOBAL_COLLECTION_LIBRARY_ID,
      1,
      "BOX_SET",
      expect.objectContaining({
        sortBy: "Name",
        sortOrder: "Ascending",
        fields: "card",
        count: false,
      }),
    );
    const cached = queryClient.getQueryData(
      queryKeys.library(GLOBAL_COLLECTION_LIBRARY_ID, 1, "BOX_SET", "Name", "Ascending", "all"),
    );
    expect(cached).toBeDefined();
    expect(queryClient.getQueryData(
      queryKeys.library(GLOBAL_COLLECTION_LIBRARY_ID, 1, "MOVIE,SERIES", "Name", "Ascending", "all"),
    )).toBeUndefined();
  });

  it("prefetches HOMEVIDEOS libraries with root parentId and MOVIE libraries with MOVIE,SERIES", async () => {
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [],
      page: 1,
      pageSize: 24,
      total: 0,
      hasNext: false,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await prefetchLibraryPage(queryClient, { id: "home-lib", name: "家庭影像", kind: "HOMEVIDEOS" });
    expect(libraryItems).toHaveBeenLastCalledWith(
      "home-lib",
      1,
      undefined,
      expect.objectContaining({ parentId: "root", fields: "card", count: false }),
    );
    expect(queryClient.getQueryData([
      ...queryKeys.library("home-lib", 1, undefined, "Name", "Ascending", "all"),
      "root",
    ])).toBeDefined();

    await prefetchLibraryPage(queryClient, { id: "movie-lib", name: "电影", kind: "MOVIE" });
    expect(libraryItems).toHaveBeenLastCalledWith(
      "movie-lib",
      1,
      "MOVIE,SERIES",
      expect.objectContaining({ fields: "card", count: false }),
    );
    expect(queryClient.getQueryData(
      queryKeys.library("movie-lib", 1, "MOVIE,SERIES", "Name", "Ascending", "all"),
    )).toBeDefined();
  });
});
