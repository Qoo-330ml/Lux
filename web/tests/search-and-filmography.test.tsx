// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { PersonDetailPage } from "../src/features/detail/PersonDetailPage";
import { isValidPeopleSearchQuery, SearchPage } from "../src/features/search/SearchPage";
import { partitionDiscoverItems } from "../src/features/search/SearchDiscoverSection";
import { resolveTmdbPosterUrl, TMDB_POSTER_BASE, TMDB_THUMB_BASE } from "@/lib/tmdbImage";
import { TMDB_IMAGE_BASE } from "@/pages/subscriptions/constants";
import { addRecentSearch, loadRecentSearches } from "../src/features/search/recent-searches";
import { api, ApiError } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { clearSessionCaches } from "../src/lib/api/session";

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

  it("skips invalid people search queries like Fate/Zero, avoids overlaying media results, and keeps empty state working", async () => {
    expect(isValidPeopleSearchQuery("Fate/Zero")).toBe(false);
    expect(isValidPeopleSearchQuery("a\\b")).toBe(false);
    expect(isValidPeopleSearchQuery("..")).toBe(false);
    expect(isValidPeopleSearchQuery("诺兰")).toBe(true);

    const searchPeople = vi.spyOn(api, "searchPeople").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 12 });
    const search = vi.spyOn(api, "search")
      .mockResolvedValueOnce({
        items: [{ id: "anime-1", title: "Fate/Zero", itemType: "SERIES" }],
        total: 1,
        page: 1,
        pageSize: 24,
      })
      .mockResolvedValueOnce({
        items: [],
        total: 0,
        page: 1,
        pageSize: 24,
      });

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=Fate/Zero"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    expect(search).toHaveBeenCalledWith("Fate/Zero", 1);
    expect(searchPeople).not.toHaveBeenCalled();
    expect(container?.querySelector(".lux-search-skeleton")).toBeNull();
    expect(container?.querySelector(".lux-error-copy")).toBeNull();
    expect(container?.textContent).toContain("Fate/Zero");

    // Empty media results for a slash query still render the empty panel.
    await act(async () => {
      root?.render(
        <QueryClientProvider key="missing" client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter key="missing" initialEntries={["/search?q=Missing/Title"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();
    expect(searchPeople).not.toHaveBeenCalled();
    expect(container?.querySelector(".lux-search-empty-panel")?.textContent)
      .toContain("没有找到与“Missing/Title”相关的内容");

    // Defense-in-depth: a 400 from people search does not render an error banner or block empty state.
    searchPeople.mockRejectedValueOnce(new ApiError("人物搜索关键词无效", { status: 400 }));
    search.mockResolvedValueOnce({ items: [], total: 0, page: 1, pageSize: 24 });
    await act(async () => {
      root?.render(
        <QueryClientProvider key="bad-people" client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter key="bad-people" initialEntries={["/search?q=普通词"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();
    expect(container?.querySelector(".lux-error-copy")).toBeNull();
    expect(container?.querySelector(".lux-search-empty-panel")).not.toBeNull();

    // Media results must not be overlaid with skeleton while people search is still pending.
    search.mockResolvedValueOnce({
      items: [{ id: "m-fast", title: "快速命中的影片", itemType: "MOVIE" }],
      total: 1,
      page: 1,
      pageSize: 24,
    });
    searchPeople.mockImplementationOnce(() => new Promise(() => {}));
    await act(async () => {
      root?.render(
        <QueryClientProvider key="slow-people" client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter key="slow-people" initialEntries={["/search?q=快速命中"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();
    expect(container?.textContent).toContain("快速命中的影片");
    expect(container?.querySelector(".lux-search-skeleton")).toBeNull();
  });

  it("paginates people results, deduplicates offset media pages, shows accurate multi-page stats, and places load-more errors next to the button", async () => {
    const searchPeople = vi.spyOn(api, "searchPeople").mockImplementation(async (_q, page = 1) => {
      if (page === 1) {
        return {
          items: Array.from({ length: 12 }, (_, idx) => ({
            id: `p-${idx + 1}`,
            name: `演员 ${idx + 1}`,
            imageUrl: idx === 0 ? "/api/v1/people/tmdb/1/image" : undefined,
          })),
          total: 14,
          page: 1,
          pageSize: 12,
          hasNext: true,
        };
      }
      return {
        items: [
          { id: "p-12", name: "演员 12" },
          { id: "p-13", name: "演员 13" },
          { id: "p-14", name: "演员 14" },
        ],
        total: 14,
        page: 2,
        pageSize: 12,
        hasNext: false,
      };
    });

    let mediaPage2Attempts = 0;
    vi.spyOn(api, "search").mockImplementation(async (_q, page = 1) => {
      if (page === 1) {
        return {
          items: [
            { id: "m-1", title: "电影一", itemType: "MOVIE" },
            { id: "s-1", title: "剧集一", itemType: "SERIES" },
          ],
          total: 4,
          page: 1,
          pageSize: 2,
          hasNext: true,
        };
      }
      mediaPage2Attempts += 1;
      if (mediaPage2Attempts === 1) throw new Error("分页请求超时");
      return {
        items: [
          { id: "s-1", title: "剧集一", itemType: "SERIES" },
          { id: "m-2", title: "电影二", itemType: "MOVIE" },
        ],
        total: 4,
        page: 2,
        pageSize: 2,
        hasNext: false,
      };
    });

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=演员"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    // Person avatar onError degrades cleanly to UserRound SVG placeholder.
    const avatarImg = container?.querySelector<HTMLImageElement>(".lux-person-search-avatar img")!;
    expect(avatarImg).not.toBeNull();
    act(() => avatarImg.dispatchEvent(new Event("error")));
    expect(container?.querySelector(".lux-person-search-avatar img")).toBeNull();
    expect(container?.querySelector(".lux-person-search-avatar svg")).not.toBeNull();

    // Multi-page category stats show 1+ on media category pills when more media pages remain.
    const pills = [...(container?.querySelectorAll<HTMLButtonElement>(".lux-search-filter-pill") ?? [])];
    expect(pills.find((p) => p.textContent?.includes("电影"))?.textContent).toContain("1+");
    expect(container?.querySelector("section[aria-labelledby='people-search-heading']")?.textContent).toContain("已加载 12 / 14 位");

    // Load page 2 of people beyond the 12-item cap (deduplicating p-12).
    const loadMorePeopleBtn = container?.querySelector<HTMLButtonElement>("[data-search-load-more-people]")!;
    expect(loadMorePeopleBtn).not.toBeNull();
    await act(async () => loadMorePeopleBtn.click());
    await flushReact();
    await flushReact();
    expect(searchPeople).toHaveBeenCalledWith("演员", 2);
    expect(container?.querySelectorAll(".lux-person-search-card")).toHaveLength(14);

    // Triggering media load-more error places alert inside .lux-load-more-row right next to the button.
    const loadMoreMediaBtn = container?.querySelector<HTMLButtonElement>("[data-search-load-more-media]")!;
    await act(async () => loadMoreMediaBtn.click());
    await flushReact();
    await flushReact();
    const mediaLoadMoreRow = container?.querySelector("section[aria-labelledby='media-search-heading'] .lux-load-more-row");
    expect(mediaLoadMoreRow?.querySelector('[role="alert"]')?.textContent).toContain("分页请求超时");
    expect(mediaLoadMoreRow?.querySelector("[data-search-load-more-media]")?.textContent).toContain("重试加载更多");

    // Retrying succeeds and deduplicates overlapping s-1.
    await act(async () => mediaLoadMoreRow?.querySelector<HTMLButtonElement>("[data-search-load-more-media]")?.click());
    await flushReact();
    await flushReact();
    const mediaTitles = [...(container?.querySelectorAll(".lux-media-copy strong") ?? [])].map((el) => el.textContent);
    expect(mediaTitles).toEqual(["电影一", "剧集一", "电影二"]);

    // Switching category tabs resets/remounts LibraryGrid so scrollMargin recalculates without people section.
    const gridBefore = container?.querySelector(".lux-library-virtual-grid");
    const movieTab = [...(container?.querySelectorAll<HTMLButtonElement>(".lux-search-filter-pill") ?? [])]
      .find((btn) => btn.textContent?.includes("电影"));
    await act(async () => movieTab?.click());
    const gridAfter = container?.querySelector(".lux-library-virtual-grid");
    expect(gridAfter).not.toBeNull();
    expect(gridAfter).not.toBe(gridBefore);
    expect([...(container?.querySelectorAll(".lux-media-copy strong") ?? [])].map((el) => el.textContent))
      .toEqual(["电影一", "电影二"]);
  });

  it("isolates recent searches per userId and clears them on logout", async () => {
    addRecentSearch([], "用户甲的搜索", "user-a");
    addRecentSearch([], "用户乙的搜索", "user-b");
    expect(loadRecentSearches("user-a")).toEqual(["用户甲的搜索"]);
    expect(loadRecentSearches("user-b")).toEqual(["用户乙的搜索"]);
    expect(loadRecentSearches(undefined)).toEqual([]);

    // No-user calls must not persist into localStorage.
    const keysBefore = Object.keys(window.localStorage).sort();
    addRecentSearch([], "匿名搜索", undefined);
    expect(Object.keys(window.localStorage).sort()).toEqual(keysBefore);

    // SearchPage reads user-a's recent searches from queryKeys.me.
    vi.spyOn(api, "libraries").mockResolvedValue({ libraries: [] });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    queryClient.setQueryData(queryKeys.me, { user: { id: "user-a", usernameNormalized: "a" } });
    root = createRoot(container!);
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
    expect(container?.textContent).toContain("用户甲的搜索");
    expect(container?.textContent).not.toContain("用户乙的搜索");

    // Session clear wipes user-a's stored recent searches while keeping user-b isolated.
    clearSessionCaches(queryClient, { broadcast: false });
    expect(loadRecentSearches("user-a")).toEqual([]);
    expect(loadRecentSearches("user-b")).toEqual(["用户乙的搜索"]);

    // Direct api.logout clears remaining stored recent searches.
    vi.spyOn(globalThis, "fetch").mockResolvedValueOnce(new Response(null, { status: 204 }));
    await api.logout();
    expect(loadRecentSearches("user-b")).toEqual([]);
  });

  it("searches out-of-library TMDB titles for admins and triggers prepare subscription / resource search in place", async () => {
    const partitioned = partitionDiscoverItems(
      [
        { kind: "movie", tmdb_id: 100, title: "库内电影", year: 2024, subscribed: false },
        { kind: "tv", tmdb_id: 200, title: "未入库新剧", year: 2025, subscribed: false },
      ],
      [{ id: "local-100", title: "库内电影", itemType: "MOVIE", productionYear: 2024, providerIds: { Tmdb: "100" } }],
    );
    expect(partitioned.map((entry) => entry.item.title)).toEqual(["未入库新剧", "库内电影"]);
    expect(partitioned[0]?.inLibrary).toBe(false);
    expect(partitioned[1]?.inLibrary).toBe(true);
    expect(partitioned[1]?.localItemId).toBe("local-100");

    vi.spyOn(api, "search").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 24 });
    vi.spyOn(api, "searchPeople").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 12 });

    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/discover/search")) {
        return new Response(
          JSON.stringify({
            results: [
              {
                kind: "tv",
                tmdb_id: 95396,
                title: "人生切割术",
                year: 2022,
                original_language: "en",
                subscribed: false,
              },
            ],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.includes("/subscriptions/prepare")) {
        return new Response(
          JSON.stringify({
            kind: "tv",
            tmdb_id: 95396,
            title: "人生切割术",
            year: 2022,
            seasons: [{ season_number: 1, name: "第 1 季", episode_count: 9, aired_count: 9, emby_owned: 0 }],
            emby_owned_total: 0,
            smart_policy: {
              target_resolution: "2160p",
              target_source: "web",
              strict_resolution: false,
              allow_upgrade: true,
              watchable_languages: ["zh"],
              movie_wait_hours: 12,
              episode_wait_hours: 6,
              exclude_dv_p5: true,
            },
            smart_explanation: "智能策略",
            default_storage_id: "115",
            default_delivery_order: ["share_transfer"],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      if (url.includes("/subscription-rules")) {
        return new Response(JSON.stringify({ rules: [] }), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      if (url.includes("/subscriptions/settings")) {
        return new Response(JSON.stringify({ data: { available_sources: [], source_order: [] } }), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      if (url.includes("/storages")) {
        return new Response(JSON.stringify({ storages: [] }), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { "Content-Type": "application/json" } });
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    queryClient.setQueryData(queryKeys.me, {
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true },
    });
    root = createRoot(container!);

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=人生切割术"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    // Local library missed, but out-of-library discover results replace the empty state cleanly.
    expect(container?.querySelector(".lux-search-empty-panel")).toBeNull();
    expect(container?.textContent).toContain("全网影视 · 订阅与资源搜索");
    expect(container?.textContent).toContain("人生切割术");
    expect(container?.textContent).toContain("未入库");

    const subBtn = [...(container?.querySelectorAll<HTMLButtonElement>(".lux-search-discover-btn") ?? [])]
      .find((btn) => btn.textContent?.includes("订阅"));
    expect(subBtn).not.toBeUndefined();
    await act(async () => subBtn?.click());
    await flushReact();
    await flushReact();

    expect(fetchSpy.mock.calls.some(([req]) => String(req).includes("/subscriptions/prepare"))).toBe(true);
  });

  it("routes discover posters through Lux's TMDB image proxy, prefers local library posters when owned, and falls back cleanly on image error", async () => {
    expect(TMDB_THUMB_BASE).toBe("/api/v1/discover/images/tmdb/w185");
    expect(TMDB_POSTER_BASE).toBe("/api/v1/discover/images/tmdb/w342");
    expect(TMDB_IMAGE_BASE).toBe("/api/v1/discover/images/tmdb/w342");
    expect(resolveTmdbPosterUrl("/nanjing.jpg", "w342")).toBe("/api/v1/discover/images/tmdb/w342/nanjing.jpg");
    expect(resolveTmdbPosterUrl("nanjing.jpg", "w185")).toBe("/api/v1/discover/images/tmdb/w185/nanjing.jpg");
    expect(resolveTmdbPosterUrl("https://image.tmdb.org/t/p/w500/nanjing.jpg", "w342")).toBe(
      "/api/v1/discover/images/tmdb/w342/nanjing.jpg",
    );
    expect(resolveTmdbPosterUrl("https://img1.doubanio.com/view/photo/s_ratio_poster/public/p1.jpg")).toBe(
      "https://img1.doubanio.com/view/photo/s_ratio_poster/public/p1.jpg",
    );
    expect(resolveTmdbPosterUrl("../etc/passwd")).toBeNull();

    vi.spyOn(api, "search").mockResolvedValue({
      items: [
        {
          id: "series-nanjing",
          title: "我们生活在南京",
          itemType: "SERIES",
          productionYear: 2026,
          providerIds: { Tmdb: "301" },
          imageTags: { poster: "tag-local-1" },
        },
      ],
      total: 1,
      page: 1,
      pageSize: 24,
    });
    vi.spyOn(api, "searchPeople").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 12 });
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/discover/search")) {
        return new Response(
          JSON.stringify({
            results: [
              {
                kind: "tv",
                tmdb_id: 301,
                title: "我们生活在南京",
                year: 2026,
                original_language: "zh",
                poster_path: "/tv_nanjing.jpg",
                subscribed: false,
              },
              {
                kind: "movie",
                tmdb_id: 302,
                title: "我们生活在南京",
                year: 0,
                original_language: "zh",
                poster_path: "/movie_nanjing.jpg",
                subscribed: false,
              },
            ],
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({}), { status: 200, headers: { "Content-Type": "application/json" } });
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    queryClient.setQueryData(queryKeys.me, {
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true },
    });
    root = createRoot(container!);

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/search?q=我们生活在南京"]}>
            <Routes><Route path="search" element={<SearchPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushReact();
    await flushReact();

    const discoverImgs = [...(container?.querySelectorAll<HTMLImageElement>(".lux-search-discover-poster-img") ?? [])];
    expect(discoverImgs).toHaveLength(2);
    // Out-of-library card appears first and uses Lux's server-side TMDB proxy instead of direct image.tmdb.org.
    expect(discoverImgs[0]?.getAttribute("src")).toBe("/api/v1/discover/images/tmdb/w342/movie_nanjing.jpg");
    // In-library reconciled card reuses the local Lux poster first.
    expect(discoverImgs[1]?.getAttribute("src")).toBe("/api/v1/items/series-nanjing/images/poster?tag=tag-local-1&w=360");

    // If the local poster fails, it falls back to Lux's TMDB proxy; if that also fails, it renders the fallback icon cleanly.
    await act(async () => {
      discoverImgs[1]?.dispatchEvent(new Event("error"));
    });
    expect(discoverImgs[1]?.getAttribute("src")).toBe("/api/v1/discover/images/tmdb/w342/tv_nanjing.jpg");

    await act(async () => {
      discoverImgs[0]?.dispatchEvent(new Event("error"));
      discoverImgs[1]?.dispatchEvent(new Event("error"));
    });
    expect(container?.querySelectorAll(".lux-search-discover-poster-img")).toHaveLength(0);
    expect(container?.querySelectorAll(".lux-search-discover-poster-fallback")).toHaveLength(2);
  });
});
