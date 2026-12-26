// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, createElement, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Link, MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LibraryPage } from "../src/features/library/LibraryPage";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import type { LibrariesResponse, MediaItem, PageResponse } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function LocationProbe() {
  const location = useLocation();
  return createElement("output", { "data-testid": "location-search" }, location.search);
}

function libraryPageTree(initialEntry: string): ReactNode {
  return createElement(
    QueryClientProvider,
    { client: new QueryClient({ defaultOptions: { queries: { retry: false } } }) },
    createElement(
      MemoryRouter,
      { initialEntries: [initialEntry] },
      createElement(
        "div",
        null,
        createElement(LocationProbe),
        createElement(
          Routes,
          null,
          createElement(Route, { path: "/libraries/:libraryId", element: createElement(LibraryPage) }),
        ),
      ),
    ),
  );
}

describe("LibraryPage filters", () => {
  beforeEach(() => {
    vi.spyOn(window, "scrollTo").mockImplementation(() => {});
  });

  let container: HTMLDivElement | undefined;
  let root: Root | undefined;
  let triggerIntersection: (() => void) | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    document.body.replaceChildren();
    localStorage.clear();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    triggerIntersection = undefined;
  });

  async function renderLibraryPage(initialEntry: string) {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(libraryPageTree(initialEntry));
    });
    return container;
  }

  function locationSearch() {
    return container?.querySelector("[data-testid='location-search']")?.textContent ?? "";
  }

  async function waitForCards(count: number) {
    await act(async () => {
      await vi.waitFor(() => expect(container?.querySelectorAll(".lux-media-card")).toHaveLength(count));
    });
  }

  async function openFilterPopover() {
    if (container?.querySelector(".lux-library-filter-toolbar")) return;
    const trigger = container?.querySelector<HTMLButtonElement>("button[data-action='toggle-library-filters']");
    expect(trigger, "filter popover trigger").toBeTruthy();
    await act(async () => trigger?.click());
  }

  async function chooseFilterChip(group: "type" | "played" | "favorite" | "metadata" | "year", optionValue: string) {
    await openFilterPopover();
    const chip = container?.querySelector<HTMLButtonElement>(`button[data-filter-group='${group}'][data-value='${optionValue}']`);
    expect(chip, `${group}=${optionValue} chip`).toBeTruthy();
    await act(async () => chip?.click());
  }

  function stubIntersectionObserver() {
    vi.stubGlobal("IntersectionObserver", class {
      constructor(callback: IntersectionObserverCallback) {
        triggerIntersection = () => callback(
          [{ isIntersecting: true } as IntersectionObserverEntry],
          this as unknown as IntersectionObserver,
        );
      }

      observe() {}

      disconnect() {}
    });
  }

  it("restores every filter from the URL and forwards it to the API", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "影视合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "筛选后的电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?type=MOVIE&year=2024&status=unplayed&favorite=1");
    await waitForCards(1);

    expect(libraryItems).toHaveBeenCalledWith("library-1", 1, "MOVIE", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
      year: 2024,
      isPlayed: false,
      isFavorite: true,
    });
    // 只有在库记录就绪后才发一次请求，不会先用未校验的 type 试探。
    expect(libraryItems).toHaveBeenCalledTimes(1);
    expect(container?.querySelector(".lux-browse-header")?.textContent).not.toContain("已加载");
    expect(container?.querySelector(".lux-active-filters")?.textContent).toContain("电影");
    expect(container?.querySelector(".lux-active-filters")?.textContent).toContain("2024 年");
    expect(container?.querySelector(".lux-active-filters")?.textContent).toContain("未看");
    expect(container?.querySelector(".lux-active-filters")?.textContent).toContain("仅收藏");
  });

  it("only shows a type filter for libraries that mix movies and series", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(1);
    await openFilterPopover();

    expect(container?.querySelector("[role='group'][aria-label='媒体类型']")).toBeNull();
    expect(container?.querySelector("input[aria-label='年份']")).not.toBeNull();
    expect(container?.querySelector("[role='group'][aria-label='观看状态']")).not.toBeNull();
    expect(container?.querySelector("button[aria-label='收藏筛选']")).not.toBeNull();
  });

  it("writes the selected type and watch state into the URL and refetches from the first page", async () => {
    stubIntersectionObserver();
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "影视合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockImplementation(async (_libraryId, page) => ({
      items: [{ id: `item-${page}`, title: `第 ${page} 页`, itemType: "MOVIE" }],
      page,
      pageSize: 24,
      total: 48,
    }));

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(1);

    await act(async () => {
      triggerIntersection?.();
      await vi.waitFor(() => expect(container?.querySelectorAll(".lux-media-card")).toHaveLength(2));
    });
    expect(libraryItems).toHaveBeenCalledWith("library-1", 2, "MOVIE,SERIES", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
    });

    await chooseFilterChip("type", "SERIES");
    await waitForCards(1);

    expect(locationSearch()).toContain("type=SERIES");
    expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "SERIES", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
    });

    await chooseFilterChip("played", "UNPLAYED");
    await waitForCards(1);

    expect(locationSearch()).toContain("status=unplayed");
    expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "SERIES", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
      isPlayed: false,
    });
    expect(container?.textContent).not.toContain("第 2 页");
  });

  it("applies a typed year after confirming the input", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(1);
    await openFilterPopover();

    const yearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']");
    expect(yearInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(yearInput, "2024");
      yearInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      yearInput?.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });

    await act(async () => {
      await vi.waitFor(() => expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "MOVIE,SERIES", {
        sortBy: "Name",
        sortOrder: "Ascending",
        fields: "card",
        count: false,
        year: 2024,
      }));
    });
    expect(locationSearch()).toContain("year=2024");
  });

  it("commits the typed year when the input loses focus", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(1);
    await openFilterPopover();

    const yearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']");
    expect(yearInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(yearInput, "1994");
      yearInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      yearInput?.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
    });

    await act(async () => {
      await vi.waitFor(() => expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "MOVIE,SERIES", {
        sortBy: "Name",
        sortOrder: "Ascending",
        fields: "card",
        count: false,
        year: 1994,
      }));
    });
    expect(locationSearch()).toContain("year=1994");
  });

  it("rolls an invalid year back to the active filter instead of requesting it", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?year=2024");
    await waitForCards(1);
    expect(libraryItems).toHaveBeenCalledTimes(1);
    await openFilterPopover();

    const yearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']");
    expect(yearInput?.value).toBe("2024");
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(yearInput, "202");
      yearInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      yearInput?.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });

    expect(locationSearch()).toContain("year=2024");
    expect(container?.querySelector<HTMLInputElement>("input[aria-label='年份']")?.value).toBe("2024");
    expect(libraryItems).toHaveBeenCalledTimes(1);
  });

  it("ignores a two-digit year in the URL", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?year=24");
    await waitForCards(1);

    expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "MOVIE,SERIES", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
    });
    expect(container?.querySelector("button[data-action='clear-library-filters']")).toBeNull();
    await openFilterPopover();
    expect(container?.querySelector<HTMLInputElement>("input[aria-label='年份']")?.value).toBe("");
  });

  it("keeps the filter toolbar and the year draft mounted while the filtered page loads", async () => {
    let resolveFiltered: ((value: PageResponse<MediaItem>) => void) | undefined;
    let calls = 0;
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "影视合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockImplementation(() => {
      calls += 1;
      if (calls === 1) {
        return Promise.resolve({
          items: [{ id: "movie-1", title: "第一份结果", itemType: "MOVIE" }],
          page: 1,
          pageSize: 24,
          total: 1,
        });
      }
      return new Promise<PageResponse<MediaItem>>((resolve) => { resolveFiltered = resolve; });
    });

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(1);
    await openFilterPopover();

    const yearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']");
    expect(yearInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(yearInput, "1999");
      yearInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(yearInput?.value).toBe("1999");

    // 筛选切换会换掉查询键，但新结果还在路上：工具条和年份草稿不能被卸载。
    await chooseFilterChip("played", "UNPLAYED");

    expect(calls).toBe(2);
    expect(container?.querySelector(".lux-library-filter-toolbar")).not.toBeNull();
    expect(container?.querySelector(".lux-library-page-loading")).toBeNull();
    const mountedYearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']");
    expect(mountedYearInput).toBe(yearInput);
    expect(mountedYearInput?.value).toBe("1999");
    expect(container?.textContent).toContain("第一份结果");
    expect(container?.textContent).toContain("正在更新列表");

    await act(async () => {
      resolveFiltered?.({
        items: [{ id: "movie-2", title: "筛选后的结果", itemType: "MOVIE" }],
        page: 1,
        pageSize: 24,
        total: 1,
      });
      await vi.waitFor(() => expect(container?.textContent).toContain("筛选后的结果"));
    });
  });

  it("waits for the library record before applying the URL type filter", async () => {
    let resolveLibraries: ((value: LibrariesResponse) => void) | undefined;
    vi.spyOn(api, "libraries").mockImplementation(() => new Promise<LibrariesResponse>((resolve) => {
      resolveLibraries = resolve;
    }));
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?type=SERIES");

    // 库记录未到达：不发请求，也就不会先用未校验的 type=SERIES 请求一次。
    expect(libraryItems).not.toHaveBeenCalled();
    expect(container?.querySelector(".lux-library-page-loading")).not.toBeNull();

    await act(async () => {
      resolveLibraries?.({ libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }] });
      await vi.waitFor(() => expect(libraryItems).toHaveBeenCalled());
    });

    expect(libraryItems).toHaveBeenCalledTimes(1);
    expect(libraryItems).toHaveBeenCalledWith("library-1", 1, "MOVIE,SERIES", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
    });
  });

  it("keeps folder-based HomeVideos libraries free of filters", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "home-videos", name: "其他视频", kind: "HOMEVIDEOS" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "folder-trips", title: "Trips", itemType: "FOLDER" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/home-videos?year=2024&status=played&favorite=1");
    await waitForCards(1);

    expect(container?.querySelector("button[data-action='toggle-library-filters']")).toBeNull();
    expect(container?.querySelector(".lux-library-filter-toolbar")).toBeNull();
    expect(libraryItems).toHaveBeenCalledWith("home-videos", 1, undefined, {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
      parentId: "root",
    });
  });

  it("clears every filter back to the unfiltered list", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "影视合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?type=SERIES&year=2024&status=played&favorite=1");
    await waitForCards(1);

    const clearButton = container?.querySelector<HTMLButtonElement>("button[data-action='clear-library-filters']");
    expect(clearButton).toBeTruthy();
    await act(async () => clearButton?.click());

    await act(async () => {
      await vi.waitFor(() => expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "MOVIE,SERIES", {
        sortBy: "Name",
        sortOrder: "Ascending",
        fields: "card",
        count: false,
      }));
    });
    expect(locationSearch()).toBe("");
    expect(container?.querySelector("button[data-action='clear-library-filters']")).toBeNull();
  });

  it("keeps unknown filter values out of the request", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "影视合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?type=VIDEO&year=abcd&status=maybe&favorite=0");
    await waitForCards(1);

    expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "MOVIE,SERIES", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
    });
    expect(container?.querySelector("button[data-action='clear-library-filters']")).toBeNull();
  });

  it("keeps the global collection library unfiltered even when the URL carries filter parameters", async () => {
    const collectionLibraryId = "00000000-0000-7000-8000-000000000538";
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: collectionLibraryId, name: "合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "collection-1", title: "飞驰人生", itemType: "BOX_SET" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage(`/libraries/${collectionLibraryId}?type=MOVIE&year=2024&status=played&favorite=1`);
    await waitForCards(1);

    expect(libraryItems).toHaveBeenLastCalledWith(collectionLibraryId, 1, "BOX_SET", {
      sortBy: "Name",
      sortOrder: "Ascending",
      fields: "card",
      count: false,
    });
    expect(container?.querySelector(".lux-library-filter-toolbar")).toBeNull();
  });

  it("explains an empty result that comes from an active filter", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [],
      page: 1,
      pageSize: 24,
      total: 0,
    });

    await renderLibraryPage("/libraries/library-1?year=2024");
    await act(async () => {
      await vi.waitFor(() => expect(container?.textContent).toContain("没有符合筛选条件的内容"));
    });
  });

  it("removes a single active filter chip and closes the filter popover on Escape", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "影视合集", kind: "MIXED" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    await renderLibraryPage("/libraries/library-1?type=SERIES&favorite=1");
    await waitForCards(1);

    await openFilterPopover();
    expect(container?.querySelector(".lux-library-filter-toolbar")).not.toBeNull();
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(container?.querySelector(".lux-library-filter-toolbar")).toBeNull();

    const removeFav = container?.querySelector<HTMLButtonElement>("button[data-remove-filter='favorite']");
    expect(removeFav).toBeTruthy();
    await act(async () => removeFav?.click());

    await act(async () => {
      await vi.waitFor(() => expect(libraryItems).toHaveBeenLastCalledWith("library-1", 1, "SERIES", {
        sortBy: "Name",
        sortOrder: "Ascending",
        fields: "card",
        count: false,
      }));
    });
    expect(locationSearch()).toBe("?type=SERIES");
  });

  it("stops intersection auto-loading after a next-page error until the user clicks retry", async () => {
    let activeObserverCallback: IntersectionObserverCallback | null = null;
    let disconnectCount = 0;
    vi.stubGlobal("IntersectionObserver", class {
      private readonly callback: IntersectionObserverCallback;

      constructor(callback: IntersectionObserverCallback) {
        this.callback = callback;
        activeObserverCallback = callback;
      }

      observe() {}

      disconnect() {
        disconnectCount += 1;
        if (activeObserverCallback === this.callback) activeObserverCallback = null;
      }
    });

    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影", kind: "MOVIE" }],
    });
    let page2Attempts = 0;
    const libraryItems = vi.spyOn(api, "libraryItems").mockImplementation(async (_libraryId, page) => {
      if (page === 1) {
        return {
          items: [{ id: "movie-1", title: "第一页电影", itemType: "MOVIE" }],
          page: 1,
          pageSize: 24,
          total: 48,
        };
      }
      page2Attempts += 1;
      if (page2Attempts === 1) throw new Error("网络异常");
      return {
        items: [{ id: "movie-2", title: "第二页电影", itemType: "MOVIE" }],
        page: 2,
        pageSize: 24,
        total: 48,
      };
    });

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(1);
    expect(activeObserverCallback).not.toBeNull();

    // First intersection triggers page 2, which fails.
    await act(async () => {
      activeObserverCallback?.(
        [{ isIntersecting: true } as IntersectionObserverEntry],
        {} as IntersectionObserver,
      );
      await vi.waitFor(() => expect(container?.textContent).toContain("加载更多失败：网络异常"));
    });

    expect(libraryItems).toHaveBeenCalledTimes(2);
    expect(disconnectCount).toBeGreaterThanOrEqual(1);
    expect(activeObserverCallback).toBeNull();

    const retryButton = [...(container?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
      .find((button) => button.textContent?.trim() === "重试");
    expect(retryButton).toBeTruthy();

    await act(async () => {
      retryButton?.click();
      await vi.waitFor(() => expect(container?.querySelectorAll(".lux-media-card")).toHaveLength(2));
    });
    expect(libraryItems).toHaveBeenCalledTimes(3);
  });

  it("drops previous library placeholder cards and clears batch notices when switching libraries", async () => {
    let resolveSecondLibrary: ((value: PageResponse<MediaItem>) => void) | undefined;
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [
        { id: "library-1", name: "电影库", kind: "MOVIE" },
        { id: "library-2", name: "剧集库", kind: "SERIES" },
      ],
    });
    vi.spyOn(api, "libraryItems").mockImplementation((libraryId) => {
      if (libraryId === "library-1") {
        return Promise.resolve({
          items: [{ id: "movie-1", title: "旧库电影", itemType: "MOVIE", metadataPending: true }],
          page: 1,
          pageSize: 24,
          total: 1,
        });
      }
      return new Promise<PageResponse<MediaItem>>((resolve) => {
        resolveSecondLibrary = resolve;
      });
    });
    vi.spyOn(api, "confirmAdminMetadata").mockResolvedValue({
      confirmedCount: 1,
      failedCount: 0,
      confirmedItemIds: ["movie-1"],
      failedItemIds: [],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        createElement(
          QueryClientProvider,
          { client: new QueryClient({ defaultOptions: { queries: { retry: false } } }) },
          createElement(
            MemoryRouter,
            { initialEntries: ["/libraries/library-1"] },
            createElement(
              "div",
              null,
              createElement(Link, { to: "/libraries/library-2", "data-testid": "switch-to-lib-2" }, "切换剧集库"),
              createElement(
                Routes,
                null,
                createElement(Route, { path: "/libraries/:libraryId", element: createElement(LibraryPage) }),
              ),
            ),
          ),
        ),
      );
    });
    await waitForCards(1);

    // Enable selection mode, select item, and confirm metadata so confirmNotice is displayed.
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[aria-label="开启媒体库多选"]')?.click();
    });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("button.lux-media-card-select-toggle")?.click();
    });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[data-action="batch-confirm-metadata"]')?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(container?.textContent).toContain("已确认 1 项元数据"));
    });

    // Navigate to library-2 while its request is still pending.
    await act(async () => {
      container?.querySelector<HTMLAnchorElement>('[data-testid="switch-to-lib-2"]')?.click();
    });

    expect(container?.querySelector(".lux-library-page-loading")).not.toBeNull();
    expect(container?.textContent).not.toContain("旧库电影");
    expect(container?.textContent).not.toContain("已确认 1 项元数据");

    await act(async () => {
      resolveSecondLibrary?.({
        items: [{ id: "series-1", title: "新库剧集", itemType: "SERIES" }],
        page: 1,
        pageSize: 24,
        total: 1,
      });
      await vi.waitFor(() => expect(container?.textContent).toContain("新库剧集"));
    });
    expect(container?.textContent).not.toContain("旧库电影");
    expect(container?.textContent).not.toContain("已确认 1 项元数据");
  });

  it("toggles selection when clicking a poster in selection mode without navigating to item detail", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE" }],
    });
    vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "可勾选电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        createElement(
          QueryClientProvider,
          { client: new QueryClient({ defaultOptions: { queries: { retry: false } } }) },
          createElement(
            MemoryRouter,
            { initialEntries: ["/libraries/library-1"] },
            createElement(
              Routes,
              null,
              createElement(Route, { path: "/libraries/:libraryId", element: createElement(LibraryPage) }),
              createElement(Route, { path: "/items/:itemId", element: createElement("div", { "data-testid": "item-detail" }, "详情页") }),
            ),
          ),
        ),
      );
    });
    await waitForCards(1);

    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[aria-label="开启媒体库多选"]')?.click();
    });
    expect(container?.textContent).toContain("点击海报勾选条目");

    const posterToggle = container?.querySelector<HTMLButtonElement>("button.lux-media-card-select-toggle");
    expect(posterToggle).not.toBeNull();
    expect(posterToggle?.getAttribute("aria-pressed")).toBe("false");

    await act(async () => {
      posterToggle?.click();
    });
    expect(container?.querySelector('[data-testid="item-detail"]')).toBeNull();
    expect(container?.textContent).toContain("已选 1 项");
    expect(container?.querySelector<HTMLButtonElement>("button.lux-media-card-select-toggle")?.getAttribute("aria-pressed")).toBe("true");
    expect(container?.querySelector<HTMLInputElement>(".lux-media-selection-checkbox")?.checked).toBe(true);

    await act(async () => {
      container?.querySelector<HTMLButtonElement>("button.lux-media-card-select-toggle")?.click();
    });
    expect(container?.textContent).toContain("点击海报勾选条目");
    expect(container?.querySelector<HTMLInputElement>(".lux-media-selection-checkbox")?.checked).toBe(false);
  });

  it("prunes ghost selections after a refresh removes an item and disambiguates same-named merge candidates", async () => {
    let fetchCount = 0;
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE", itemCount: 3 }],
    });
    vi.spyOn(api, "libraryItems").mockImplementation(async () => {
      fetchCount += 1;
      if (fetchCount === 1) {
        return {
          items: [
            {
              id: "movie-1",
              title: "沙丘",
              itemType: "MOVIE",
              productionYear: 2021,
              metadataPending: true,
              mediaSources: [{ id: "s1", qualityLabel: "4K", container: "mkv", isDefault: true }],
            },
            {
              id: "movie-2",
              title: "沙丘",
              itemType: "MOVIE",
              productionYear: 1984,
              metadataPending: true,
              mediaSources: [{ id: "s2", qualityLabel: "1080p", container: "mp4", isDefault: true }],
            },
            {
              id: "movie-3",
              title: "将被删除",
              itemType: "MOVIE",
              productionYear: 2020,
              metadataPending: false,
            },
          ],
          page: 1,
          pageSize: 24,
          total: 3,
        };
      }
      return {
        items: [
          {
            id: "movie-1",
            title: "沙丘",
            itemType: "MOVIE",
            productionYear: 2021,
            metadataPending: true,
            mediaSources: [{ id: "s1", qualityLabel: "4K", container: "mkv", isDefault: true }],
          },
          {
            id: "movie-2",
            title: "沙丘",
            itemType: "MOVIE",
            productionYear: 1984,
            metadataPending: true,
            mediaSources: [{ id: "s2", qualityLabel: "1080p", container: "mp4", isDefault: true }],
          },
        ],
        page: 1,
        pageSize: 24,
        total: 2,
      };
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        createElement(
          QueryClientProvider,
          { client: queryClient },
          createElement(
            MemoryRouter,
            { initialEntries: ["/libraries/library-1"] },
            createElement(
              Routes,
              null,
              createElement(Route, { path: "/libraries/:libraryId", element: createElement(LibraryPage) }),
            ),
          ),
        ),
      );
    });
    await waitForCards(3);

    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[aria-label="开启媒体库多选"]')?.click();
    });
    await act(async () => {
      container?.querySelectorAll<HTMLButtonElement>("button.lux-media-card-select-toggle").forEach((btn) => btn.click());
    });
    expect(container?.textContent).toContain("已选 3 项");
    expect(container?.querySelector<HTMLButtonElement>('button[data-action="batch-confirm-metadata"]')).toBeNull();

    // Refresh drops movie-3: ghost selection must be pruned so the remaining 2 pending items unlock batch actions.
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: queryKeys.libraryPrefix("library-1") });
    });
    await waitForCards(2);
    expect(container?.textContent).toContain("已选 2 项");
    expect(container?.querySelector<HTMLButtonElement>('button[data-action="batch-confirm-metadata"]')).not.toBeNull();
    expect(container?.querySelector<HTMLButtonElement>('button[data-action="batch-confirm-metadata"]')?.disabled).toBe(false);

    // Open merge dialog and verify same-named candidates show disambiguating year and source metadata.
    await act(async () => {
      container?.querySelector<HTMLButtonElement>('button[data-action="merge-items"]')?.click();
    });
    const mergeDialog = document.body.querySelector<HTMLElement>('[role="dialog"][aria-labelledby="lux-merge-items-title"]');
    expect(mergeDialog).not.toBeNull();
    expect(mergeDialog?.textContent).toContain("2021 · 电影 · 4K / MKV");
    expect(mergeDialog?.textContent).toContain("1984 · 电影 · 1080p / MP4");
  });

  it("does not fall back to unfiltered library itemCount in header when filters are active", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE", itemCount: 500 }],
    });
    vi.spyOn(api, "libraryItems").mockImplementation(async (_libraryId, _page, _types, options) => {
      if (options?.year === 2024) {
        return {
          items: [{ id: "movie-1", title: "2024 电影", itemType: "MOVIE" }],
          page: 1,
          pageSize: 24,
          hasNext: true,
        };
      }
      return {
        items: [{ id: "movie-2", title: "2023 电影", itemType: "MOVIE" }],
        page: 1,
        pageSize: 24,
        hasNext: false,
      };
    });

    await renderLibraryPage("/libraries/library-1?year=2024");
    await waitForCards(1);
    // With active filter + hasNext=true + no server total, header must NOT show unfiltered 500.
    expect(container?.querySelector(".lux-browse-header")?.textContent).not.toContain("500");

    // When hasNext=false and no server total, filtered count (1) is shown instead of 500.
    await openFilterPopover();
    const yearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']")!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(yearInput, "2023");
      yearInput.dispatchEvent(new Event("input", { bubbles: true }));
      yearInput.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true }));
    });
    await act(async () => {
      await vi.waitFor(() => expect(container?.textContent).toContain("2023 电影"));
    });
    expect(container?.querySelector(".lux-browse-meta")?.textContent).toBe("共 1 项");
    expect(container?.querySelector(".lux-browse-header")?.textContent).not.toContain("500");
  });

  it("discards uncommitted year draft and restores focus to trigger on Escape, and clamps narrow-desktop popover", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE" }],
    });
    const libraryItems = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }],
      page: 1,
      pageSize: 24,
      total: 1,
    });

    Object.defineProperty(window, "innerWidth", { configurable: true, value: 960 });
    Object.defineProperty(window, "innerHeight", { configurable: true, value: 700 });
    const origRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.classList.contains("lux-filter-anchor")) {
        return { left: 100, right: 170, top: 80, bottom: 114, width: 70, height: 34, x: 100, y: 80, toJSON: () => ({}) } as DOMRect;
      }
      if (this.classList.contains("lux-library-filter-toolbar")) {
        return { left: -278, right: 170, top: 124, bottom: 520, width: 448, height: 396, x: -278, y: 124, toJSON: () => ({}) } as DOMRect;
      }
      return origRect.call(this);
    });

    await renderLibraryPage("/libraries/library-1?year=2024");
    await waitForCards(1);
    expect(libraryItems).toHaveBeenCalledTimes(1);

    await openFilterPopover();
    const popover = container?.querySelector<HTMLElement>(".lux-library-filter-toolbar")!;
    expect(popover).not.toBeNull();
    // Narrow-desktop left clipping must flip/clamp to left: 0px; right: auto so it stays onscreen.
    expect(popover.style.right).toBe("auto");
    expect(popover.style.left).toBe("0px");

    const yearInput = container?.querySelector<HTMLInputElement>("input[aria-label='年份']")!;
    act(() => yearInput.focus());
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(yearInput, "2020");
      yearInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(yearInput.value).toBe("2020");

    // Pressing Escape must discard "2020", NOT commit it on blur, and restore focus to the filter trigger.
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(container?.querySelector(".lux-library-filter-toolbar")).toBeNull();
    expect(locationSearch()).toBe("?year=2024");
    expect(libraryItems).toHaveBeenCalledTimes(1);
    const trigger = container?.querySelector<HTMLButtonElement>("button[data-action='toggle-library-filters']");
    expect(document.activeElement).toBe(trigger);

    // Reopening shows active filter 2024 rather than discarded draft 2020.
    await openFilterPopover();
    expect(container?.querySelector<HTMLInputElement>("input[aria-label='年份']")?.value).toBe("2024");
  });

  it("deduplicates offset-paginated items by item.id across loaded pages", async () => {
    stubIntersectionObserver();
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE" }],
    });
    vi.spyOn(api, "libraryItems").mockImplementation(async (_libraryId, page) => {
      if (page === 1) {
        return {
          items: [
            { id: "movie-1", title: "电影一", itemType: "MOVIE" },
            { id: "movie-2", title: "电影二", itemType: "MOVIE" },
          ],
          page: 1,
          pageSize: 2,
          hasNext: true,
        };
      }
      return {
        items: [
          { id: "movie-2", title: "电影二", itemType: "MOVIE" },
          { id: "movie-3", title: "电影三", itemType: "MOVIE" },
        ],
        page: 2,
        pageSize: 2,
        hasNext: false,
      };
    });

    await renderLibraryPage("/libraries/library-1");
    await waitForCards(2);

    await act(async () => {
      triggerIntersection?.();
      await vi.waitFor(() => expect(container?.querySelectorAll(".lux-media-card")).toHaveLength(3));
    });
    const titles = [...(container?.querySelectorAll(".lux-media-copy strong") ?? [])].map((el) => el.textContent);
    expect(titles).toEqual(["电影一", "电影二", "电影三"]);
  });
});
