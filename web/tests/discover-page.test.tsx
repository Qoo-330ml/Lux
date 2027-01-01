// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { DiscoverPage } from "../src/features/discover/DiscoverPage";
import { api } from "../src/lib/api/client";
import type { DiscoverChartsResponse } from "../src/lib/api/types";
import { clearPosterTintCache, rememberPosterTint } from "../src/lib/media/poster-tint";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function buildMockCharts(): DiscoverChartsResponse {
  return {
    lang: "zh-CN",
    updatedAt: "2026-04-20T08:00:00Z",
    stale: false,
    tmdbConfigured: true,
    lists: [
      {
        id: "trending",
        title: "本周热门趋势",
        category: "global",
        source: "tmdb",
        items: [
          {
            id: "tmdb:movie:693134",
            tmdbId: 693134,
            kind: "movie",
            title: "沙丘2",
            originalTitle: "Dune: Part Two",
            year: 2024,
            rating: 8.3,
            votes: 5120,
            overview: "保罗·厄崔迪与弗雷曼人联手。",
            genres: ["科幻", "冒险"],
            releaseDate: "2024-02-27",
            posterUrl: "/api/v1/discover/images/tmdb/w500/dune2.jpg",
            backdropUrl: "/api/v1/discover/images/tmdb/w1280/dune2_bg.jpg",
            rank: 1,
            heatScore: 450.2,
            heatLabel: "5120 票",
            platforms: [],
            localItemId: "item-dune-2",
            subscribed: false,
            subscriptionId: null,
          },
          {
            id: "tmdb:series:95396",
            tmdbId: 95396,
            kind: "series",
            title: "人生切割术",
            originalTitle: "Severance",
            year: 2022,
            rating: 8.7,
            votes: 2100,
            overview: "卢蒙工业记忆分离实验。",
            genres: ["剧情", "科幻"],
            releaseDate: "2022-02-18",
            posterUrl: "/api/v1/discover/images/tmdb/w500/sev.jpg",
            backdropUrl: "/api/v1/discover/images/tmdb/w1280/sev_bg.jpg",
            rank: 2,
            heatScore: 310.0,
            heatLabel: "2100 票",
            platforms: [],
            localItemId: null,
            subscribed: false,
            subscriptionId: null,
          },
        ],
      },
      {
        id: "hot",
        title: "全网热播",
        category: "global",
        source: "tmdb",
        items: [
          {
            id: "tmdb:movie:1001",
            tmdbId: 1001,
            kind: "movie",
            title: "星际穿越",
            originalTitle: "Interstellar",
            year: 2014,
            rating: 9.2,
            votes: 32000,
            overview: "穿越虫洞寻找新家园。",
            genres: ["科幻", "剧情"],
            releaseDate: "2014-11-07",
            posterUrl: "/api/v1/discover/images/tmdb/w500/inter.jpg",
            backdropUrl: "/api/v1/discover/images/tmdb/w1280/inter_bg.jpg",
            rank: 1,
            heatScore: 500,
            heatLabel: "32000 票",
            platforms: [],
            localItemId: null,
            subscribed: true,
            subscriptionId: 42,
          },
        ],
      },
      {
        id: "new",
        title: "最新上线",
        category: "global",
        source: "tmdb",
        items: [
          {
            id: "tmdb:movie:2002",
            tmdbId: 2002,
            kind: "movie",
            title: "新片速递",
            originalTitle: null,
            year: 2026,
            rating: 7.9,
            votes: 220,
            overview: "最新上映动作大片。",
            genres: ["动作"],
            releaseDate: "2026-04-12",
            posterUrl: "/api/v1/discover/images/tmdb/w500/new.jpg",
            backdropUrl: null,
            rank: 1,
            heatScore: 180,
            heatLabel: "上映 2026-04-12",
            platforms: [],
            localItemId: null,
            subscribed: false,
            subscriptionId: null,
          },
        ],
      },
      {
        id: "cn_all",
        title: "国内全网热播",
        category: "cn",
        source: "cn_hotlist",
        items: [
          {
            id: "tmdb:series:88801",
            tmdbId: 88801,
            kind: "series",
            title: "山花烂漫时",
            originalTitle: null,
            year: 2024,
            rating: 9.6,
            votes: 800,
            overview: "张桂梅校长的故事。",
            genres: ["剧情"],
            releaseDate: "2024-09-10",
            posterUrl: "/api/v1/discover/images/remote/0123456789abcdef0123456789abcdef",
            backdropUrl: null,
            rank: 1,
            heatScore: 0.92,
            heatLabel: "豆瓣 9.6",
            platforms: ["douban", "tencent"],
            localItemId: null,
            subscribed: false,
            subscriptionId: null,
          },
        ],
      },
      {
        id: "cn_douban",
        title: "豆瓣热门",
        category: "cn",
        source: "cn_douban",
        items: [
          {
            id: "cn_douban:movie:好东西",
            tmdbId: null,
            kind: "movie",
            title: "好东西",
            originalTitle: null,
            year: 2024,
            rating: 9.1,
            votes: null,
            overview: null,
            genres: [],
            releaseDate: null,
            posterUrl: null,
            backdropUrl: null,
            rank: 1,
            heatScore: 9.1,
            heatLabel: "豆瓣 9.1",
            platforms: ["douban"],
            localItemId: null,
            subscribed: false,
            subscriptionId: null,
          },
        ],
      },
      { id: "cn_iqiyi", title: "爱奇艺热播", category: "cn", source: "cn_iqiyi", items: [] },
      { id: "cn_tencent", title: "腾讯视频热播", category: "cn", source: "cn_tencent", items: [] },
      {
        id: "cn_youku",
        title: "优酷热播",
        category: "cn",
        source: "cn_youku",
        items: [
          {
            id: "cn_youku:series:我们生活在南京",
            tmdbId: null,
            kind: "series",
            title: "我们生活在南京",
            originalTitle: null,
            year: null,
            rating: null,
            votes: null,
            overview: null,
            genres: [],
            releaseDate: null,
            posterUrl: null,
            backdropUrl: null,
            rank: 1,
            heatScore: null,
            heatLabel: null,
            platforms: ["youku"],
            localItemId: null,
            subscribed: false,
            subscriptionId: null,
          },
        ],
      },
      { id: "cn_bilibili", title: "B站热播", category: "cn", source: "cn_bilibili", items: [] },
      { id: "cn_mgtv", title: "芒果TV热播", category: "cn", source: "cn_mgtv", items: [] },
    ],
  };
}

describe("DiscoverPage", () => {
  let container: HTMLDivElement | null = null;
  let root: Root | null = null;

  afterEach(() => {
    vi.restoreAllMocks();
    clearPosterTintCache();
    document.documentElement.removeAttribute("data-lux-theme");
    if (root) {
      act(() => {
        root?.unmount();
      });
      root = null;
    }
    container?.remove();
    container = null;
  });

  it("renders clean Lux sections without developer slug subtitles, switches CN platforms, filters by kind, and supports one-click subscribe", async () => {
    const mockCharts = buildMockCharts();
    const chartsSpy = vi.spyOn(api, "discoverCharts").mockResolvedValue(mockCharts);
    const refreshSpy = vi.spyOn(api, "refreshDiscoverCharts").mockResolvedValue({
      ...mockCharts,
      updatedAt: "2026-04-20T09:30:00Z",
    });
    const prepareSpy = vi.spyOn(api, "prepareHexSubscription").mockResolvedValue({
      kind: "tv",
      tmdb_id: 88801,
      title: "山花烂漫时",
      default_selection_mode: "smart",
      default_rule_set_id: 1,
      default_target_storage_id: "local",
      default_source_ids: ["src-1"],
      available_seasons: [{ season_number: 1 }],
    });
    const createSpy = vi.spyOn(api, "createHexSubscription").mockResolvedValue({
      reused: false,
      search_running: true,
      subscription: { id: 99 },
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root!.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/discover"]}>
            <Routes>
              <Route
                path="/discover"
                element={
                  <DiscoverPage
                    user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }}
                  />
                }
              />
              <Route path="/items/:itemId" element={<div>detail-route</div>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await vi.waitFor(
      () => {
        expect(container?.textContent).toContain("沙丘2");
      },
      { timeout: 3000 },
    );

    expect(chartsSpy).toHaveBeenCalledWith("zh-CN", expect.any(AbortSignal));

    const pageText = container.textContent ?? "";
    expect(pageText).toContain("沙丘2");
    expect(pageText).toContain("全网热播");
    expect(pageText).toContain("国内热播榜");
    expect(pageText).toContain("本周热门趋势");
    expect(pageText).toContain("最新上线");
    expect(pageText).toContain("山花烂漫时");
    // Ensure technical source/algorithm subtitles remain absent
    expect(pageText).not.toContain("cn_all");
    expect(pageText).not.toContain("6 平台倒数排名融合");
    expect(pageText).not.toContain("trending ·");

    // Trigger manual refresh
    const refreshBtn = [...container.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("刷新榜单"),
    ) as HTMLButtonElement | undefined;
    expect(refreshBtn).toBeDefined();
    await act(async () => {
      refreshBtn!.click();
    });
    expect(refreshSpy).toHaveBeenCalledWith("zh-CN");

    // Open detail modal on a CN item matched to TMDb and trigger one-click subscribe
    const cnCard = [...container.querySelectorAll("button.lux-discover-card")].find((btn) =>
      btn.textContent?.includes("山花烂漫时"),
    ) as HTMLButtonElement | undefined;
    expect(cnCard).toBeDefined();

    await act(async () => {
      cnCard!.click();
    });

    const subscribeBtn = [...container.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("一键订阅追更"),
    ) as HTMLButtonElement | undefined;
    expect(subscribeBtn).toBeDefined();

    await act(async () => {
      subscribeBtn!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await vi.waitFor(() => {
      expect(container?.textContent).toContain("已加入订阅追更《山花烂漫时》");
    });

    expect(prepareSpy).toHaveBeenCalledWith("tv", 88801);
    expect(createSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "tv",
        tmdb_id: 88801,
        seasons: [1],
        search_immediately: true,
      }),
    );

    // Close modal and switch to Douban platform pill
    const closeBtn = container.querySelector('button[aria-label="关闭详情"]') as HTMLButtonElement | null;
    await act(async () => {
      closeBtn?.click();
    });

    const doubanTab = [...container.querySelectorAll('button[role="tab"]')].find((btn) =>
      btn.textContent?.includes("豆瓣"),
    ) as HTMLButtonElement | undefined;
    expect(doubanTab).toBeDefined();

    await act(async () => {
      doubanTab!.click();
    });
    expect(container.textContent).toContain("好东西");

    // Filter to 剧集 only -> movie "好东西" should be hidden on Douban tab
    const seriesFilterBtn = [...container.querySelectorAll("button.lux-discover-segment-btn")].find(
      (btn) => btn.textContent === "剧集",
    ) as HTMLButtonElement | undefined;
    expect(seriesFilterBtn).toBeDefined();

    await act(async () => {
      seriesFilterBtn!.click();
    });
    expect(container.textContent).not.toContain("好东西");

    queryClient.clear();
  });

  it("shows TMDb configuration notice for admins when unconfigured and hides subscribe action for viewers", async () => {
    const mockCharts = buildMockCharts();
    mockCharts.tmdbConfigured = false;
    vi.spyOn(api, "discoverCharts").mockResolvedValue(mockCharts);

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root!.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/discover"]}>
            <Routes>
              <Route
                path="/discover"
                element={
                  <DiscoverPage
                    user={{ id: "viewer-1", usernameNormalized: "viewer", canManageServer: false }}
                  />
                }
              />
              <Route path="/items/:itemId" element={<div>detail-route</div>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await vi.waitFor(() => {
      expect(container?.textContent).toContain("沙丘2");
    });

    // Viewer should not see admin TMDb notice
    expect(container.textContent).not.toContain("前往插件配置");

    // Viewer clicking unowned item should not see one-click subscribe button
    const cnCard = [...container.querySelectorAll("button.lux-discover-card")].find((btn) =>
      btn.textContent?.includes("山花烂漫时"),
    ) as HTMLButtonElement | undefined;
    expect(cnCard).toBeDefined();
    await act(async () => {
      cnCard!.click();
    });
    expect(container.textContent).not.toContain("一键订阅追更");

    // Close modal and click owned hero button -> navigates to /items/item-dune-2
    const closeBtn = container.querySelector('button[aria-label="关闭详情"]') as HTMLButtonElement | null;
    await act(async () => {
      closeBtn?.click();
    });

    const playNowBtn = [...container.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("立即查看"),
    ) as HTMLButtonElement | undefined;
    expect(playNowBtn).toBeDefined();
    await act(async () => {
      playNowBtn!.click();
    });
    expect(container.textContent).toContain("detail-route");

    queryClient.clear();
  });

  it("adapts ambient hero tint to light/dark themes and aligns Hero and horizontal rails with HomePage", async () => {
    document.documentElement.setAttribute("data-lux-theme", "light");
    rememberPosterTint("/api/v1/discover/images/tmdb/w1280/dune2_bg.jpg", { r: 0.2, g: 0.65, b: 0.72 });
    vi.spyOn(api, "discoverCharts").mockResolvedValue(buildMockCharts());

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root!.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/discover"]}>
            <DiscoverPage
              user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }}
            />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const rootEl = container.querySelector<HTMLElement>(".lux-discover");
    expect(rootEl).not.toBeNull();

    // Light theme must resolve to a bright pastel tint (never dark hex like #1c2436 / #2c1d2e).
    const lightTop = rootEl!.style.getPropertyValue("--lux-hero-tint-top");
    expect(lightTop).toMatch(/^#[0-9a-f]{6}$/);
    const lr = Number.parseInt(lightTop.slice(1, 3), 16);
    const lg = Number.parseInt(lightTop.slice(3, 5), 16);
    const lb = Number.parseInt(lightTop.slice(5, 7), 16);
    expect(Math.min(lr, lg, lb)).toBeGreaterThan(170);

    // Home-aligned continuous backdrop tint, transparent overlay, and HorizontalScrollRail shelves.
    expect(container.querySelector(".lux-home-tint-bg")).not.toBeNull();
    expect(container.querySelector(".lux-discover-hero-scrim")).toBeNull();
    expect(container.querySelector(".lux-hero-overlay")).not.toBeNull();
    expect(container.querySelector(".lux-home-content.lux-discover-body")).not.toBeNull();
    expect(container.querySelectorAll(".lux-horizontal-scroll-rail").length).toBe(3);

    // Hero slide switch advances cleanly via Home-style arrow control.
    const nextBtn = container.querySelector<HTMLButtonElement>('button[aria-label="下一部推荐"]');
    expect(nextBtn).not.toBeNull();
    await act(async () => {
      nextBtn!.click();
    });
    expect(container.querySelector(".lux-hero-title")?.textContent).toContain("人生切割术");

    // Switching to dark theme updates the CSS tint tokens to dark ambient values.
    await act(async () => {
      document.documentElement.setAttribute("data-lux-theme", "dark");
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await vi.waitFor(() => {
      const darkTop = rootEl!.style.getPropertyValue("--lux-hero-tint-top");
      const dr = Number.parseInt(darkTop.slice(1, 3), 16);
      const dg = Number.parseInt(darkTop.slice(3, 5), 16);
      const db = Number.parseInt(darkTop.slice(5, 7), 16);
      expect(Math.max(dr, dg, db)).toBeLessThan(120);
    });

    queryClient.clear();
  });

  it("shows one-click subscribe for domestic chart items without tmdbId and resolves TMDB on demand", async () => {
    vi.spyOn(api, "discoverCharts").mockResolvedValue(buildMockCharts());
    const searchSpy = vi.spyOn(api, "searchHexDiscover").mockResolvedValue({
      source: "tmdb",
      results: [
        {
          kind: "tv",
          tmdb_id: 245678,
          title: "我们生活在南京",
          year: 2026,
          subscribed: false,
        },
      ],
    });
    const prepareSpy = vi.spyOn(api, "prepareHexSubscription").mockResolvedValue({
      kind: "tv",
      tmdb_id: 245678,
      title: "我们生活在南京",
      selection_mode: "smart",
      matched_rule_set_id: 7,
      default_storage_id: "115",
      seasons: [{ season_number: 0 }, { season_number: 1 }],
    });
    const createSpy = vi.spyOn(api, "createHexSubscription").mockResolvedValue({
      reused: false,
      search_running: true,
      subscription: { id: 188 },
    });

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root!.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/discover"]}>
            <Routes>
              <Route
                path="/discover"
                element={
                  <DiscoverPage
                    user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }}
                  />
                }
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const youkuTab = [...container.querySelectorAll('button[role="tab"]')].find((btn) =>
      btn.textContent?.includes("优酷"),
    ) as HTMLButtonElement | undefined;
    expect(youkuTab).toBeDefined();
    await act(async () => {
      youkuTab!.click();
    });

    const youkuCard = [...container.querySelectorAll("button.lux-discover-card")].find((btn) =>
      btn.textContent?.includes("我们生活在南京"),
    ) as HTMLButtonElement | undefined;
    expect(youkuCard).toBeDefined();
    await act(async () => {
      youkuCard!.click();
    });

    const subscribeBtn = [...container.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("一键订阅追更"),
    ) as HTMLButtonElement | undefined;
    expect(subscribeBtn).toBeDefined();

    await act(async () => {
      subscribeBtn!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await vi.waitFor(() => {
      expect(container?.textContent).toContain("已加入订阅追更《我们生活在南京》");
    });

    expect(searchSpy).toHaveBeenCalledWith("我们生活在南京", "tv", undefined);
    expect(prepareSpy).toHaveBeenCalledWith("tv", 245678);
    expect(createSpy).toHaveBeenCalledWith(
      expect.objectContaining({
        kind: "tv",
        tmdb_id: 245678,
        selection_mode: "smart",
        rule_set_id: 7,
        target_storage_id: "115",
        seasons: [1],
        follow_future: true,
        search_immediately: true,
      }),
    );
    expect(container.textContent).toContain("已订阅 · 前往管理");

    const closeBtn = container.querySelector('button[aria-label="关闭详情"]') as HTMLButtonElement | null;
    await act(async () => {
      closeBtn?.click();
    });
    expect(container.textContent).toContain("已订阅");

    queryClient.clear();
  });

  it("shows fallback action when on-demand TMDB match fails and reuses existing_subscription_id from prepare", async () => {
    vi.spyOn(api, "discoverCharts").mockResolvedValue(buildMockCharts());
    const searchSpy = vi.spyOn(api, "searchHexDiscover").mockResolvedValue({
      source: "douban",
      results: [{ kind: "tv", tmdb_id: 0, douban_id: "123", title: "我们生活在南京" }],
    });
    const prepareSpy = vi.spyOn(api, "prepareHexSubscription").mockResolvedValue({
      kind: "tv",
      tmdb_id: 88801,
      title: "山花烂漫时",
      existing_subscription_id: 303,
      seasons: [{ season_number: 1 }],
    });
    const createSpy = vi.spyOn(api, "createHexSubscription");

    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root!.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/discover"]}>
            <Routes>
              <Route
                path="/discover"
                element={
                  <DiscoverPage
                    user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }}
                  />
                }
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // 1. Existing subscription detected via backend `existing_subscription_id`
    const cnCard = [...container.querySelectorAll("button.lux-discover-card")].find((btn) =>
      btn.textContent?.includes("山花烂漫时"),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      cnCard!.click();
    });
    const subscribeMatchedBtn = [...container.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("一键订阅追更"),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      subscribeMatchedBtn!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await vi.waitFor(() => {
      expect(container?.textContent).toContain("《山花烂漫时》已在订阅列表中。");
    });
    expect(prepareSpy).toHaveBeenCalledWith("tv", 88801);
    expect(createSpy).not.toHaveBeenCalled();

    const closeBtn = container.querySelector('button[aria-label="关闭详情"]') as HTMLButtonElement | null;
    await act(async () => {
      closeBtn?.click();
    });

    // 2. Unmatched item without TMDB result shows actionable error + fallback link
    const youkuTab = [...container.querySelectorAll('button[role="tab"]')].find((btn) =>
      btn.textContent?.includes("优酷"),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      youkuTab!.click();
    });
    const youkuCard = [...container.querySelectorAll("button.lux-discover-card")].find((btn) =>
      btn.textContent?.includes("我们生活在南京"),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      youkuCard!.click();
    });
    const subscribeUnmatchedBtn = [...container.querySelectorAll("button")].find((btn) =>
      btn.textContent?.includes("一键订阅追更"),
    ) as HTMLButtonElement | undefined;
    await act(async () => {
      subscribeUnmatchedBtn!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await vi.waitFor(() => {
      expect(container?.textContent).toContain("未能从 TMDB 匹配《我们生活在南京》");
    });
    expect(searchSpy).toHaveBeenCalledTimes(1);
    expect(container.textContent).toContain("前往订阅管理");

    queryClient.clear();
  });
});
