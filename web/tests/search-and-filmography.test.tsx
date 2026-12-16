// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { PersonDetailPage } from "../src/features/detail/PersonDetailPage";
import { SearchPage } from "../src/features/search/SearchPage";
import { api } from "../src/lib/api/client";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

async function flushReact() {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

describe("actor search and filmography", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    window.localStorage.clear();
    container = document.createElement("div");
    document.body.append(container);
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    window.localStorage.clear();
    vi.restoreAllMocks();
  });

  it("shows actor results alongside media results and links to the person page", async () => {
    vi.spyOn(api, "search").mockResolvedValue({
      items: [
        { id: "movie-1", title: "演员甲电影", itemType: "MOVIE", rating: 7.5, ratingSource: "TMDb" },
        { id: "video-1", title: "家庭聚会", itemType: "VIDEO" },
      ],
      total: 2,
      page: 1,
      pageSize: 24,
    });
    vi.spyOn(api, "searchPeople").mockResolvedValue({
      items: [{ id: "42", name: "演员甲", imageUrl: "/api/v1/people/tmdb/42/image" }],
      total: 1,
      page: 1,
      pageSize: 12,
    });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=演员甲"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    const personLink = container?.querySelector<HTMLAnchorElement>(".lux-person-search-card");
    expect(personLink?.textContent).toContain("演员甲");
    expect(personLink?.getAttribute("href")).toBe("/people/42");
    expect(container?.textContent).toContain("演员甲电影");
    expect(container?.textContent).toContain("家庭聚会");
    const mediaResults = container?.querySelector("section[aria-labelledby='media-search-heading']");
    expect(mediaResults?.textContent).toContain("其他视频");
    expect(mediaResults?.querySelector("a[href='/items/video-1']")).not.toBeNull();
    expect(mediaResults?.querySelector(".lux-rating")).not.toBeNull();
    expect(mediaResults?.querySelector(".lux-rating svg")).toBeNull();
  });

  it("virtualizes large search result sets", async () => {
    const items = Array.from({ length: 500 }, (_, index) => ({
      id: `movie-${index}`,
      title: `电影 ${index}`,
      itemType: "MOVIE",
    }));
    vi.spyOn(api, "search").mockResolvedValue({ items, total: 500, page: 1, pageSize: 24 });
    vi.spyOn(api, "searchPeople").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 12 });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=电影"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    const cards = container?.querySelectorAll(".lux-media-card") ?? [];
    expect(cards.length).toBeGreaterThan(0);
    expect(cards.length).toBeLessThan(50);
  });

  it("shows recent searches and quick library shortcuts in the idle workbench and clears input", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [
        { id: "lib-1", name: "每日更新", kind: "SERIES", itemCount: 120 },
        { id: "lib-2", name: "高分电影", kind: "MOVIE", itemCount: 86 },
      ],
    });
    vi.spyOn(api, "search").mockResolvedValue({
      items: [{ id: "movie-9", title: "星际穿越", itemType: "MOVIE", productionYear: 2014 }],
      total: 1,
      page: 1,
      pageSize: 24,
    });
    vi.spyOn(api, "searchPeople").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 12 });

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    const quickLibs = container?.querySelectorAll<HTMLAnchorElement>(".lux-search-quick-lib");
    expect(quickLibs).toHaveLength(2);
    expect(quickLibs?.[0]?.getAttribute("href")).toBe("/libraries/lib-1");
    expect(quickLibs?.[0]?.textContent).toContain("每日更新");

    const input = container?.querySelector<HTMLInputElement>(".lux-search-panel input");
    expect(input).not.toBeNull();
    const form = container?.querySelector<HTMLFormElement>(".lux-search-panel");
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    await act(async () => {
      setter?.call(input, "诺兰");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      form?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    await flushReact();
    await flushReact();

    expect(api.search).toHaveBeenCalledWith("诺兰", 1);

    const clearBtn = container?.querySelector<HTMLButtonElement>(".lux-search-clear");
    expect(clearBtn).not.toBeNull();
    await act(async () => {
      clearBtn?.click();
    });
    await flushReact();

    const recentBtn = container?.querySelector<HTMLButtonElement>(".lux-search-recent-term");
    expect(recentBtn?.textContent).toBe("诺兰");

    const clearAllRecents = container?.querySelector<HTMLButtonElement>(".lux-search-recent-clear");
    await act(async () => {
      clearAllRecents?.click();
    });
    expect(container?.querySelector(".lux-search-recent-term")).toBeNull();
  });

  it("filters mixed search results by category pills", async () => {
    vi.spyOn(api, "search").mockResolvedValue({
      items: [
        { id: "movie-1", title: "奥本海默", itemType: "MOVIE", productionYear: 2023 },
        { id: "series-1", title: "西部世界", itemType: "SERIES", productionYear: 2016 },
      ],
      total: 2,
      page: 1,
      pageSize: 24,
    });
    vi.spyOn(api, "searchPeople").mockResolvedValue({
      items: [{ id: "42", name: "克里斯托弗·诺兰" }],
      total: 1,
      page: 1,
      pageSize: 12,
    });

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=诺兰"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    const filterButtons = Array.from(container?.querySelectorAll<HTMLButtonElement>(".lux-search-filter-pill") ?? []);
    expect(filterButtons.map((btn) => btn.textContent?.replace(/\d+/g, "").trim())).toEqual(["全部", "人物", "电影", "剧集"]);

    const peopleTab = filterButtons.find((btn) => btn.textContent?.includes("人物"));
    await act(async () => {
      peopleTab?.click();
    });
    expect(container?.querySelector("section[aria-labelledby='people-search-heading']")).not.toBeNull();
    expect(container?.querySelector("section[aria-labelledby='media-search-heading']")).toBeNull();

    const movieTab = filterButtons.find((btn) => btn.textContent?.includes("电影"));
    await act(async () => {
      movieTab?.click();
    });
    expect(container?.querySelector("section[aria-labelledby='people-search-heading']")).toBeNull();
    expect(container?.textContent).toContain("奥本海默");
    expect(container?.textContent).not.toContain("西部世界");
  });

  it("shows a loading skeleton while searching and an actionable empty panel when nothing matches", async () => {
    let resolveMedia: ((value: Awaited<ReturnType<typeof api.search>>) => void) | undefined;
    let resolvePeople: ((value: Awaited<ReturnType<typeof api.searchPeople>>) => void) | undefined;
    vi.spyOn(api, "search").mockImplementation(() => new Promise((resolve) => { resolveMedia = resolve; }));
    vi.spyOn(api, "searchPeople").mockImplementation(() => new Promise((resolve) => { resolvePeople = resolve; }));
    vi.spyOn(api, "libraries").mockResolvedValue({ libraries: [] });

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=不存在的片名"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    expect(container?.querySelector(".lux-search-skeleton")).not.toBeNull();

    await act(async () => {
      resolveMedia?.({ items: [], total: 0, page: 1, pageSize: 24 });
      resolvePeople?.({ items: [], total: 0, page: 1, pageSize: 12 });
    });
    await flushReact();

    expect(container?.querySelector(".lux-search-empty-panel")?.textContent).toContain("没有找到与“不存在的片名”相关的内容");
    const resetBtn = container?.querySelector<HTMLButtonElement>(".lux-search-empty-reset");
    expect(resetBtn).not.toBeNull();
    await act(async () => {
      resetBtn?.click();
    });
    await flushReact();
    expect(container?.querySelector<HTMLInputElement>(".lux-search-panel input")?.value).toBe("");
  });

  it("loads and displays the actor's accessible movie and series works", async () => {
    vi.spyOn(api, "person").mockResolvedValue({ id: "42", name: "演员甲" });
    vi.spyOn(api, "personItems").mockResolvedValue({
      items: [
        { id: "movie-1", title: "演员甲电影", itemType: "MOVIE", rating: 7.5, ratingSource: "TMDb" },
        { id: "series-1", title: "演员甲剧集", itemType: "SERIES", rating: 8.2, ratingSource: "TMDb" },
      ],
      total: 2,
      page: 1,
      pageSize: 24,
    });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/42"]}>
            <Routes><Route path="people/:personId" element={<PersonDetailPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    expect(container?.querySelector(".lux-person-works")?.textContent).toContain("参演作品");
    expect(container?.textContent).toContain("演员甲电影");
    expect(container?.textContent).toContain("演员甲剧集");
    expect(container?.querySelectorAll(".lux-person-works .lux-rating")).toHaveLength(2);
    expect(container?.querySelectorAll(".lux-person-works .lux-rating svg")).toHaveLength(0);
    expect(api.personItems).toHaveBeenCalledWith("42", 1);
  });

  it("loads the next page when the actor has more than one page of works", async () => {
    vi.spyOn(api, "person").mockResolvedValue({ id: "42", name: "演员甲" });
    const personItems = vi.spyOn(api, "personItems").mockImplementation(async (_personId, page = 1) => ({
      items: page === 1
        ? [{ id: "movie-1", title: "演员甲电影", itemType: "MOVIE" }]
        : [{ id: "series-2", title: "演员甲第二部剧集", itemType: "SERIES" }],
      total: 25,
      page,
      pageSize: 24,
    }));
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/42"]}>
            <Routes><Route path="people/:personId" element={<PersonDetailPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    const loadMore = container?.querySelector<HTMLButtonElement>(".lux-person-works-actions button");
    expect(loadMore?.textContent).toContain("加载更多");
    await act(async () => loadMore?.click());
    await flushReact();
    await flushReact();

    expect(container?.textContent).toContain("演员甲第二部剧集");
    expect(personItems).toHaveBeenNthCalledWith(2, "42", 2);
  });
});
