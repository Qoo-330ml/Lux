// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, createElement, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { LibraryPage } from "../src/features/library/LibraryPage";
import { api } from "../src/lib/api/client";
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
});
