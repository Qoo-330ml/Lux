// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { MediaDetailPage } from "../src/features/detail/MediaDetailPage";
import { PlayerPage } from "../src/features/player/PlayerPage";
import { api } from "../src/lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../src/lib/api/query-keys";
import type { ItemImage, MediaItem } from "../src/lib/api/types";
import { mockPlaybackBootstrap } from "./player-test-helpers";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaDetailPage series hierarchy", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    notifyManager.setScheduler(queueMicrotask);
    mockPlaybackBootstrap();
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    vi.spyOn(api, "createWebPlaybackSession").mockImplementation(async (itemId, sourceId, capabilities) => ({
      sessionId: `web-${sourceId}`,
      playSessionId: `lux-web:web-${sourceId}`,
      sourceId,
      tier: capabilities.directPlay ? 0 : 4,
      expiresAt: 1_900_000_000,
      plan: capabilities.directPlay
        ? {
            type: "DIRECT",
            url: `/api/v1/playback/sessions/web-${sourceId}/direct?expires=1900000000&signature=test`,
          }
        : { type: "UNSUPPORTED", reason: "BROWSER_CANNOT_CONSUME_HLS" },
    }));
    vi.spyOn(api, "webPlaybackEvent").mockResolvedValue({ accepted: true, duplicate: false, stale: false });
    vi.spyOn(api, "stopWebPlaybackSession").mockResolvedValue(undefined);
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
    notifyManager.setScheduler((callback) => setTimeout(callback, 0));
  });

  async function renderDetail(item: MediaItem, images: ItemImage[] = [], initialEntry = `/items/${item.id}`) {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.spyOn(api, "item").mockResolvedValue(item);
    vi.mocked(api.itemImages).mockResolvedValue({ images });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 100 });

    const rendered = document.createElement("div");
    container = rendered;
    document.body.append(rendered);
    root = createRoot(rendered);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={[initialEntry]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    return rendered;
  }

  function mediaImage(itemId: string, id: string, imageType: string, imageIndex = 0): ItemImage {
    return {
      id,
      itemId,
      imageType,
      imageIndex,
      url: `/api/v1/items/${itemId}/images/${id}`,
    };
  }

  function detailItem(id: string, itemType: string): MediaItem {
    return {
      id,
      title: "剧照测试条目",
      itemType,
      actors: [{ id: "person-1", name: "演员甲" }],
      mediaSources: [{ id: "source-1", isDefault: true, container: "mkv" }],
    };
  }

  it("shows all still image types for movies in a stable order between cast and more information", async () => {
    const itemId = "movie-stills";
    const rendered = await renderDetail(detailItem(itemId, "MOVIE"), [
      mediaImage(itemId, "wallpaper-0", "WALLPAPER"),
      mediaImage(itemId, "poster-0", "POSTER"),
      mediaImage(itemId, "fanart-1", "fanart", 1),
      mediaImage(itemId, "thumb-0", "THUMB"),
      mediaImage(itemId, "fanart-0", "FANART", 0),
      mediaImage(itemId, "logo-0", "LOGO"),
    ]);

    const gallery = rendered.querySelector(".lux-detail-stills");
    const images = [...(gallery?.querySelectorAll<HTMLImageElement>("img") ?? [])];
    expect(images.map((image) => image.getAttribute("src"))).toEqual([
      `/api/v1/items/${itemId}/images/fanart-0`,
      `/api/v1/items/${itemId}/images/fanart-1`,
      `/api/v1/items/${itemId}/images/thumb-0`,
      `/api/v1/items/${itemId}/images/wallpaper-0`,
    ]);
    expect(images.every((image, index) => image.alt === `剧照测试条目 剧照 ${index + 1}`)).toBe(true);
    expect(images.every((image) => image.getAttribute("loading") === "lazy")).toBe(true);

    const cast = rendered.querySelector(".lux-media-cast");
    const moreInfo = rendered.querySelector(".lux-media-nfo");
    expect(gallery?.querySelector("h2")?.textContent).toBe("剧照");
    expect(cast && gallery && (cast.compareDocumentPosition(gallery) & Node.DOCUMENT_POSITION_FOLLOWING)).toBeTruthy();
    expect(gallery && moreInfo && (gallery.compareDocumentPosition(moreInfo) & Node.DOCUMENT_POSITION_FOLLOWING)).toBeTruthy();
  });

  it("shows stills on series details", async () => {
    const itemId = "series-stills";
    const rendered = await renderDetail(detailItem(itemId, "SERIES"), [
      mediaImage(itemId, "series-fanart", "FANART"),
    ]);

    expect(rendered.querySelector(".lux-detail-stills img")?.getAttribute("src"))
      .toBe(`/api/v1/items/${itemId}/images/series-fanart`);
  });

  it("does not show stills on seasons, episodes, videos, or other item types", async () => {
    for (const itemType of ["SEASON", "EPISODE", "VIDEO", "BOX_SET"]) {
      const itemId = `excluded-${itemType.toLowerCase()}`;
      const rendered = await renderDetail(detailItem(itemId, itemType), [
        mediaImage(itemId, "fanart-0", "FANART"),
      ]);

      expect(rendered.querySelector(".lux-detail-stills"), itemType).toBeNull();
    }
  });

  it("hides the stills section when there are no supported images", async () => {
    const itemId = "movie-no-stills";
    const noImages = await renderDetail(detailItem(itemId, "MOVIE"));
    expect(noImages.querySelector(".lux-detail-stills")).toBeNull();

    const posterOnly = await renderDetail(detailItem(itemId, "MOVIE"), [
      mediaImage(itemId, "poster-0", "POSTER"),
      mediaImage(itemId, "logo-0", "LOGO"),
    ]);
    expect(posterOnly.querySelector(".lux-detail-stills")).toBeNull();
  });

  it("presents HomeVideos entries as regular videos with playback, NFO, and manual metadata editing", async () => {
    const addedAt = Date.parse("2026-09-24T01:35:00+08:00") / 1000;
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });
    vi.spyOn(api, "item").mockResolvedValue(Object.assign({
      id: "video-1",
      title: "家庭聚会",
      itemType: "VIDEO",
      overview: "本地视频简介",
      nfo: { tagline: "家庭录像" },
      mediaSources: [{ id: "source-1", sourceKind: "LOCAL_FILE", container: "mp4", isDefault: true }],
    }, { addedAt }));
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "itemMetadata").mockResolvedValue({ title: "家庭聚会", lockedFields: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/video-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-detail-page-video")).not.toBeNull();
    expect(container.querySelector(".lux-detail-title-row h1")?.textContent).toBe("家庭聚会");
    expect(container.querySelector(".lux-detail-meta")?.textContent).toContain("其他视频");
    const addedAtTime = container.querySelector(".lux-detail-meta time");
    expect(addedAtTime).not.toBeNull();
    expect(addedAtTime?.parentElement?.textContent ?? "").toContain("添加于");
    expect(addedAtTime?.getAttribute("datetime")).toBe(new Date(addedAt * 1000).toISOString());
    expect(addedAtTime?.textContent).toContain("2026");
    expect(container.querySelector(".lux-hero-actions a")?.getAttribute("href")).toBe("/watch/video-1?sourceId=source-1");
    expect(container.querySelector(".lux-media-nfo-tagline")?.textContent).toContain("家庭录像");

    await act(async () => container.querySelector<HTMLButtonElement>(".lux-detail-inline-menu .lux-media-actions-trigger")?.click());
    expect(document.body.querySelector("[data-action=edit-metadata]")).not.toBeNull();
    await act(async () => document.body.querySelector<HTMLElement>("[data-action=edit-metadata]")?.click());
    await act(async () => { await vi.dynamicImportSettled(); });
    expect(document.body.querySelector(".lux-metadata-editor[role=dialog]")).not.toBeNull();
  });

  it("lists the parts of one version as a single selectable version", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "分段电影",
      itemType: "MOVIE",
      mediaSources: [
        { id: "a-cd1", editionName: "有码 4K cd1", versionKey: "有码 4k", partIndex: 1, isDefault: true },
        { id: "a-cd2", editionName: "有码 4K cd2", versionKey: "有码 4k", partIndex: 2 },
        { id: "b", editionName: "破解", versionKey: "破解", partIndex: null },
      ],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector("#media-source-heading + span")?.textContent).toBe("2 个版本");
  });

  it("shows portrait season cards on a multi-season detail", async () => {
    vi.spyOn(api, "item").mockResolvedValue(Object.assign({
      id: "series-1",
      title: "示例剧集",
      itemType: "SERIES",
      rating: 7.6,
      ratingSource: "TMDb",
      productionYear: 2020,
      actors: [{ id: "actor-1", name: "演员甲" }],
      mediaSources: [],
    }, { addedAt: Number.NaN }));
    vi.mocked(api.itemImages).mockResolvedValue({
      images: [mediaImage("series-1", "series-fanart", "FANART")],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => ({
      items: options?.itemType === "SEASON"
        ? [
          { id: "season-1", title: "第一季", itemType: "SEASON", episodeCount: 8, rating: 7.1, ratingSource: "TMDb", imageTags: { poster: "season-poster" } },
          { id: "season-2", title: "第二季", itemType: "SEASON", episodeCount: 6 },
        ]
        : [],
      total: 2,
      page: 1,
      pageSize: 60,
    }));

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-detail-copy .lux-eyebrow")).toBeNull();
    expect(container.querySelector(".lux-detail-meta")?.textContent).not.toContain("添加于");
    expect(container.querySelector(".lux-detail-poster .lux-rating")).toBeNull();
    expect(container.querySelector(".lux-season-rail")?.textContent).toContain("第一季");
    expect(container.querySelectorAll(".lux-season-card")).toHaveLength(2);
    expect(container.querySelector(".lux-season-card img")?.getAttribute("src"))
      .toBe("/api/v1/items/season-1/images/poster?tag=season-poster");
    expect(container.querySelector(".lux-season-card .lux-rating")).not.toBeNull();
    expect(container.querySelector(".lux-season-card .lux-rating svg")).toBeNull();
    expect(container.querySelector(".lux-season-card .lux-media-episode-count")?.textContent).toBe("8 集");
    const castSection = container.querySelector(".lux-detail-cast");
    const seasonSection = container.querySelector(".lux-detail-series-seasons");
    const stillsSection = container.querySelector(".lux-detail-stills");
    const nfoSection = container.querySelector(".lux-detail-nfo");
    expect(castSection && seasonSection && (castSection.compareDocumentPosition(seasonSection) & Node.DOCUMENT_POSITION_FOLLOWING)).toBeTruthy();
    expect(seasonSection && stillsSection && (seasonSection.compareDocumentPosition(stillsSection) & Node.DOCUMENT_POSITION_FOLLOWING)).toBeTruthy();
    expect(stillsSection && nfoSection && (stillsSection.compareDocumentPosition(nfoSection) & Node.DOCUMENT_POSITION_FOLLOWING)).toBeTruthy();
    expect(queryClient.getQueryCache().find({ queryKey: queryKeys.item("series-1") })?.options.refetchInterval)
      .toBe(queryRefreshIntervals.mediaSurface);
    expect(queryClient.getQueryCache().find({ queryKey: queryKeys.itemImages("series-1") })?.options.refetchInterval)
      .toBe(queryRefreshIntervals.mediaSurface);
    expect(container.querySelectorAll(".lux-season-tab")).toHaveLength(2);
    expect(container.querySelector(".lux-season-tab.is-active")?.textContent).toContain("第一季");
    expect(container.querySelector(".lux-season-episode-list")).toBeNull();
  });

  it("shows the single season episodes directly on a series detail", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-1",
      title: "单季剧集",
      itemType: "SERIES",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    const children = vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => options?.itemType === "SEASON"
      ? {
        items: [{ id: "season-1", title: "第一季", itemType: "SEASON", parentIndexNumber: 1, episodeCount: 2 }],
        total: 1,
        page: 1,
        pageSize: 60,
      }
      : {
        items: [
          { id: "episode-1", title: "第一集", itemType: "EPISODE", indexNumber: 1 },
          { id: "episode-2", title: "第二集", itemType: "EPISODE", indexNumber: 2 },
        ],
        total: 2,
        page: 1,
        pageSize: 60,
      });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-season-rail")).toBeNull();
    expect(container.querySelector(".lux-detail-meta")?.textContent).not.toContain("添加于");
    expect(container.querySelector(".lux-season-episodes")?.textContent).toContain("2 集");
    expect(container.querySelectorAll(".lux-season-episode-row")).toHaveLength(2);
    expect(container.querySelector(".lux-season-episode-copy")?.getAttribute("href")).toBe("/items/episode-1");
    expect(container.querySelector(".lux-season-episode-play")?.getAttribute("href")).toBe("/watch/episode-1");
    expect(children).toHaveBeenCalledWith("series-1", { page: 1, itemType: "EPISODE", seasonId: "season-1" });
  });

  it("loads later episode pages and reports the complete episode count", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-1",
      title: "长篇单季剧集",
      itemType: "SERIES",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    const firstPageEpisodes: MediaItem[] = Array.from({ length: 100 }, (_, index) => ({
      id: `episode-${index + 1}`,
      title: `第${index + 1}集`,
      itemType: "EPISODE",
      indexNumber: index + 1,
    }));
    const children = vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => {
      if (options?.itemType === "SEASON") {
        return {
          items: [{ id: "season-1", title: "第一季", itemType: "SEASON", parentIndexNumber: 1 }],
          total: 1,
          page: 1,
          pageSize: 100,
        };
      }
      const page = options?.page ?? 1;
      return {
        items: page === 1
          ? firstPageEpisodes
          : [{ id: "episode-101", title: "第一百零一集", itemType: "EPISODE", indexNumber: 101 }],
        total: 101,
        page,
        pageSize: 100,
      };
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-season-episodes .lux-section-heading")?.textContent).toContain("101 集");
    expect(container.querySelectorAll(".lux-season-episode-row")).toHaveLength(100);
    const loadMore = container.querySelector<HTMLButtonElement>("[data-action='load-more-episodes']");
    expect(loadMore).not.toBeNull();

    await act(async () => loadMore?.click());
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelectorAll(".lux-season-episode-row")).toHaveLength(101);
    expect(container.querySelector(".lux-season-episode-list")?.textContent).toContain("第一百零一集");
    expect(container.querySelector("[data-action='load-more-episodes']")).toBeNull();
    expect(children).toHaveBeenCalledWith("series-1", {
      itemType: "EPISODE",
      seasonId: "season-1",
      page: 2,
    });
  });

  it("uses the series poster for season cards without their own poster", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-1",
      title: "示例剧集",
      itemType: "SERIES",
      imageTags: { poster: "series-poster" },
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => ({
      items: options?.itemType === "SEASON"
        ? [
          { id: "season-1", title: "第一季", itemType: "SEASON", episodeCount: 8 },
          { id: "season-2", title: "第二季", itemType: "SEASON", episodeCount: 6 },
        ]
        : [],
      total: 2,
      page: 1,
      pageSize: 60,
    }));

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-season-card img")?.getAttribute("src"))
      .toBe("/api/v1/items/series-1/images/poster?tag=series-poster");
  });

  it("starts the first unplayed playable episode from a series detail", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-1",
      title: "示例剧集",
      itemType: "SERIES",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => ({
      items: options?.itemType === "SEASON"
        ? [{ id: "season-1", title: "第一季", itemType: "SEASON" }]
        : [
          { id: "episode-1", title: "第一集", itemType: "EPISODE", mediaSources: [{ id: "source-1" }], userData: { isPlayed: true } },
          { id: "episode-2", title: "第二集", itemType: "EPISODE", mediaSources: [{ id: "source-2" }] },
        ],
      total: 2,
      page: 1,
      pageSize: 60,
    }));

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector<HTMLAnchorElement>(".lux-detail-copy a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/episode-2");
  });

  it("continues to the first playable episode after play was requested while episodes load", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-1",
      title: "示例剧集",
      itemType: "SERIES",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    let resolveEpisodes: ((value: { items: MediaItem[]; total: number; page: number; pageSize: number }) => void) | undefined;
    const episodeResponse = new Promise<{ items: MediaItem[]; total: number; page: number; pageSize: number }>((resolve) => {
      resolveEpisodes = resolve;
    });
    vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => {
      if (options?.itemType === "SEASON") {
        return { items: [{ id: "season-1", title: "第一季", itemType: "SEASON" }], total: 1, page: 1, pageSize: 60 };
      }
      return episodeResponse;
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
              <Route path="watch/:itemId" element={<div data-route="watch" />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const playButton = container.querySelector<HTMLButtonElement>(".lux-detail-copy button.lux-button-primary");
    expect(playButton).not.toBeNull();

    await act(async () => playButton?.click());
    expect(container.textContent).toContain("正在查找可播放单集，请稍候。");

    await act(async () => {
      resolveEpisodes?.({
        items: [{ id: "episode-1", title: "第一集", itemType: "EPISODE", mediaSources: [{ id: "source-1" }] }],
        total: 1,
        page: 1,
        pageSize: 60,
      });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await vi.waitFor(() => expect(container.querySelector('[data-route="watch"]')).not.toBeNull());
  });

  it("starts the first unplayed playable episode from a season detail", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "season-1",
      title: "第一季",
      itemType: "SEASON",
      parentId: "series-1",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({
      items: [
        { id: "episode-1", title: "第一集", itemType: "EPISODE", mediaSources: [{ id: "source-1" }], userData: { isPlayed: true } },
        { id: "episode-2", title: "第二集", itemType: "EPISODE", mediaSources: [{ id: "source-2" }] },
      ],
      total: 2,
      page: 1,
      pageSize: 60,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/season-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector<HTMLAnchorElement>(".lux-detail-copy a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/episode-2");
  });

  it("falls back to the first playable episode when every episode is played", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "season-1",
      title: "第一季",
      itemType: "SEASON",
      parentId: "series-1",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({
      items: [
        { id: "episode-1", title: "第一集", itemType: "EPISODE", mediaSources: [{ id: "source-1" }], userData: { isPlayed: true } },
        { id: "episode-2", title: "第二集", itemType: "EPISODE", mediaSources: [{ id: "source-2" }], userData: { isPlayed: true } },
      ],
      total: 2,
      page: 1,
      pageSize: 60,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/season-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector<HTMLAnchorElement>(".lux-detail-copy a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/episode-1");
  });

  it("shows the available series metadata in the detail hero", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-1",
      title: "示例剧集",
      originalTitle: "Rick and Morty",
      itemType: "SERIES",
      premiereDate: "2013-12-02",
      lastAirDate: "2025-05-25",
      status: "Ended",
      originalLanguage: "en",
      rating: 8.68,
      ratingSource: "TMDb",
      providerIds: { tmdb: "60625" },
      seasonCount: 7,
      episodeCount: 91,
      mediaSources: [{ id: "source-1", sourceKind: "LOCAL_FILE", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 60 });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-detail-title-row h1")?.textContent).toBe("示例剧集");
    expect(container.querySelector(".lux-detail-original-title")?.textContent).toBe("Rick and Morty");
    expect(container.querySelector(".lux-detail-meta")?.textContent).toContain("首播 2013-12-02");
    expect(container.querySelector(".lux-detail-meta")?.textContent).toContain("7 季");
    expect(container.querySelector(".lux-detail-meta")?.textContent).not.toContain("TMDb");
    expect(container.querySelector(".lux-detail-meta")?.textContent).toContain("8.7 评分");
    expect(container.querySelector(".lux-detail-poster .lux-rating")).toBeNull();
    expect(container.querySelector(".lux-media-file-summary")?.textContent).toContain("最后播出2025-05-25");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).toContain("状态Ended");
    expect(container.querySelector(".lux-media-nfo-identity")?.textContent).toContain("原始语言英语");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).not.toContain("原始语言");
    expect((container.querySelector(".lux-media-nfo")?.textContent?.match(/原始语言/g) ?? [])).toHaveLength(1);
    expect(container.querySelector(".lux-season-rail")).not.toBeNull();
  });

  it("shows rich local NFO details on a movie page", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "本地电影",
      originalTitle: "本地电影原名",
      itemType: "MOVIE",
      productionYear: 2026,
      addedAt: Date.UTC(2026, 7, 28, 12) / 1000,
      nfo: {
        rating: 8.1,
        votes: 123,
        tagline: "大漠路远",
        premiered: "2026-02-17",
        releaseDate: "2026-02-20",
        aired: "2026-02-21",
        lastAirDate: "2026-03-01",
        runtime: 126,
        status: "Released",
        originalLanguage: "zh",
        website: "https://example.com/movie",
        setName: "镖人",
        setId: "77",
        certification: "PG-13",
        countries: ["中国"],
        genres: ["动作", "剧情"],
        studios: ["示例影业"],
        providerIds: { tmdb: "1462229" },
        directors: [{ providerId: "18899", name: "导演甲" }],
        writers: [{ providerId: "19999", name: "编剧甲" }],
        trailers: ["https://example.com/trailer"],
      },
      mediaSources: [{ id: "source-1", sourceKind: "LOCAL_FILE", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const taglineEl = container.querySelector(".lux-detail-tagline");
    const castEl = container.querySelector(".lux-detail-cast");
    expect(taglineEl?.textContent).toContain("大漠路远");
    expect(taglineEl && castEl && Boolean(taglineEl.compareDocumentPosition(castEl) & Node.DOCUMENT_POSITION_FOLLOWING)).toBe(true);
    expect(container.querySelector(".lux-media-nfo-content")).not.toBeNull();
    expect(container.querySelector(".lux-media-nfo-content")?.querySelector(".lux-surface-panel, .lux-media-nfo-card")).toBeNull();
    expect(container.querySelector(".lux-media-nfo-taxonomy")?.className).not.toContain("border-b");
    expect(container.querySelector(".lux-media-nfo-secondary")?.className).not.toContain("border-t");
    expect(container.querySelector(".lux-media-nfo-tagline")?.className).toContain("lux-detail-tagline");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("动作");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("导演甲");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("编剧甲");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("123 票");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("评分8.1 / 10");
    expect(container.querySelector(".lux-media-nfo-rating")?.textContent).toContain("8.1 / 10");
    expect(container.querySelector(".lux-media-nfo-rating")?.textContent).toContain("123 票");
    expect(container.querySelector(".lux-media-nfo-rating-val > strong")).not.toBeNull();
    expect(container.querySelector(".lux-media-nfo-overview .lux-media-nfo-summary")?.textContent)
      .not.toContain("评分");
    expect(container.querySelector(".lux-media-nfo-taxonomy")?.textContent).toContain("国家/地区中国");
    expect(container.querySelector(".lux-media-nfo-taxonomy")?.textContent).toContain("制片公司示例影业");
    expect(container.querySelector(".lux-media-nfo-taxonomy")?.textContent).toContain("分级PG-13");
    expect(container.querySelector(".lux-media-nfo-taxonomy")?.textContent).toContain("合集镖人");
    expect(container.querySelector(".lux-collection-name")?.textContent).toBe("镖人");
    const identity = container.querySelector(".lux-media-nfo-identity")?.textContent;
    expect(identity).toContain("原始片名本地电影原名");
    expect(identity).toContain("年份2026");
    expect(identity).toContain("原始语言中文");
    expect(identity).not.toContain("添加于");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).toContain("2026");
    expect(container.querySelector(".lux-media-nfo-taxonomy")?.textContent).toContain("ID 77");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("首播日期2026-02-17");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("发行日期2026-02-20");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("播出日期2026-02-21");
    expect(container.querySelector(".lux-media-nfo")?.textContent).toContain("最后播出2026-03-01");
    expect(container.querySelector("a[aria-label=\"官方网站\"]")?.getAttribute("href"))
      .toBe("https://example.com/movie");
    expect(container.querySelector("a[aria-label=\"预告片 1\"]")?.getAttribute("href"))
      .toBe("https://example.com/trailer");
    expect(container.querySelector(".lux-media-nfo-links-label")?.textContent).toBe("更多来源");
    expect(container.querySelector(".lux-media-nfo-links-list")?.querySelectorAll("a")).toHaveLength(2);
    expect(container.querySelectorAll(".lux-media-nfo")).toHaveLength(1);
    expect(container.querySelector(".lux-media-nfo-media-heading")?.textContent).toBe("媒体文件");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).toContain("本地媒体文件");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).not.toContain("来源");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).not.toContain("类型");
    expect(container.querySelector(".lux-media-file-summary")?.textContent).not.toContain("版本");
    expect(container.querySelector(".lux-media-info")).toBeNull();
  });

  it("shows landscape episode rows on a season detail", async () => {
    vi.spyOn(api, "item").mockImplementation(async (itemId) => itemId === "season-1"
      ? {
        id: "season-1",
        title: "第三季",
        itemType: "SEASON",
        parentId: "series-1",
        seriesId: "series-1",
        parentIndexNumber: 3,
        imageTags: { poster: "season-poster" },
        mediaSources: [],
      }
      : { id: "series-1", title: "示例剧集", itemType: "SERIES", mediaSources: [] });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({
      items: [
        { id: "episode-1", title: "第一集", itemType: "EPISODE", indexNumber: 1, imageTags: { fanart: "episode-fanart" } },
        { id: "episode-2", title: "第二集", itemType: "EPISODE", indexNumber: 2, imageTags: { fanart: "episode-fanart-2" } },
      ],
      total: 2,
      page: 1,
      pageSize: 60,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/season-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-detail-page-season")).not.toBeNull();
    expect(container.querySelector(".lux-detail-title-row h1")?.textContent).toBe("示例剧集");
    expect(container.querySelector(".lux-detail-subtitle")?.textContent).toContain("第 3 季");
    expect(container.querySelectorAll(".lux-season-episode-row")).toHaveLength(2);
    expect(container.querySelector(".lux-season-episode-row strong")?.textContent).toBe("S03E01 · 第一集");
    expect(container.querySelector(".lux-season-episode-thumb img")?.getAttribute("src"))
      .toBe("/api/v1/items/episode-1/images/fanart?tag=episode-fanart");
    expect(container.querySelector(".lux-season-episode-play")?.getAttribute("href")).toBe("/watch/episode-1");
    expect(container.querySelector(".lux-season-episode-play")?.getAttribute("aria-label")).toBe("播放 第一集");
    expect(container.querySelector(".lux-season-episode-play-icon")).not.toBeNull();
    expect(container.querySelector(".lux-season-episode-copy")?.getAttribute("href")).toBe("/items/episode-1");
    expect(container.querySelector(".lux-season-episode-arrow")?.getAttribute("href")).toBe("/watch/episode-1");
  });

  it("uses the series poster on a season detail without a season poster", async () => {
    vi.spyOn(api, "item").mockImplementation(async (itemId) => itemId === "season-1"
      ? {
        id: "season-1",
        title: "第一季",
        itemType: "SEASON",
        parentId: "series-1",
        seriesId: "series-1",
        parentIndexNumber: 1,
        mediaSources: [],
      }
      : {
        id: "series-1",
        title: "示例剧集",
        itemType: "SERIES",
        imageTags: { poster: "series-poster" },
        mediaSources: [],
      });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 60 });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/season-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-detail-poster > img")?.getAttribute("src"))
      .toBe("/api/v1/items/series-1/images/poster?tag=series-poster");
  });

  it("provides a portrait poster for episode detail while keeping the desktop hero", async () => {
    vi.spyOn(api, "item").mockImplementation(async (itemId) => {
      if (itemId === "episode-3") {
        return {
          id: "episode-3",
          title: "第三集标题",
          itemType: "EPISODE",
          parentId: "season-1",
          seriesId: "series-1",
          parentIndexNumber: 3,
          indexNumber: 3,
          imageTags: { fanart: "episode-fanart-3", poster: "episode-poster-3" },
          mediaSources: [],
        };
      }
      return { id: "series-1", title: "示例剧集", itemType: "SERIES", mediaSources: [] };
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({
      items: [
        { id: "episode-2", title: "第二集", itemType: "EPISODE", indexNumber: 2, imageTags: { fanart: "episode-fanart-2" } },
        { id: "episode-3", title: "第三集标题", itemType: "EPISODE", indexNumber: 3, imageTags: { fanart: "episode-fanart-3" } },
      ],
      total: 2,
      page: 1,
      pageSize: 60,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/episode-3"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-detail-page-episode")).not.toBeNull();
    expect(container.querySelector(".lux-detail-poster.is-landscape")).not.toBeNull();
    expect(container.querySelector(".lux-detail-poster.is-landscape img")?.getAttribute("src"))
      .toBe("/api/v1/items/episode-3/images/fanart?tag=episode-fanart-3");
    expect(container.querySelector(".lux-detail-poster-portrait")?.getAttribute("src"))
      .toBe("/api/v1/items/episode-3/images/poster?tag=episode-poster-3");
    expect(container.querySelector(".lux-detail-poster.has-portrait")).not.toBeNull();
    expect(container.querySelector(".lux-detail-title-row h1")?.textContent).toBe("示例剧集");
    expect(container.querySelector(".lux-detail-subtitle")?.textContent).toContain("S03E03 · 第三集标题");
    expect(container.querySelector(".lux-episode-rail")?.textContent).toContain("更多来自第 3 季");
    expect(container.querySelectorAll(".lux-episode-card")).toHaveLength(1);
    expect(container.querySelector(".lux-episode-card strong")?.textContent).toBe("S03E02 · 第二集");
    expect(container.querySelector(".lux-episode-card img")?.getAttribute("src"))
      .toBe("/api/v1/items/episode-2/images/fanart?tag=episode-fanart-2");
    expect(container.querySelector(".lux-episode-card-play")?.getAttribute("href")).toBe("/watch/episode-2");
    expect(container.querySelector(".lux-episode-card-play")?.getAttribute("aria-label")).toBe("播放 第二集");
    expect(container.querySelector(".lux-episode-card-play-icon")).not.toBeNull();
    expect(container.querySelector(".lux-episode-card-copy")?.getAttribute("href")).toBe("/items/episode-2");
  });

  it("uses the server playback state for an icon-only watched indicator", async () => {
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      rating: 8.2,
      ratingSource: "TMDb",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ isPlayed: true });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const watched = container.querySelector(".lux-detail-watched-status");
    expect(watched?.classList.contains("is-played")).toBe(true);
    expect(watched?.getAttribute("aria-label")).toBe("已看");
    expect(watched?.querySelector(".lux-detail-action-label")?.textContent).toBe("已看");
    expect(container.querySelector(".lux-detail-poster .lux-rating")).toBeNull();

    expect(container.querySelector(".lux-detail-mobile-header .lux-media-actions-trigger")).not.toBeNull();
    expect(container.querySelector(".lux-detail-copy > .lux-hero-actions .lux-media-actions-trigger")).not.toBeNull();
    expect(container.querySelector(".lux-detail-inline-menu .lux-media-actions-trigger")?.getAttribute("aria-label")).toBe("更多");
    expect(container.querySelector(".lux-detail-inline-menu .lux-media-actions-trigger-label")?.textContent).toBe("更多");
  });

  it("writes favorite and played state and refreshes dependent shelves", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ isFavorite: false, isPlayed: false });
    const setFavorite = vi.spyOn(api, "setFavorite").mockResolvedValue(undefined);
    const setPlayed = vi.spyOn(api, "setPlayed").mockResolvedValue(undefined);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const favorite = container.querySelector<HTMLButtonElement>("[data-action=toggle-favorite]");
    const played = container.querySelector<HTMLButtonElement>("[data-action=toggle-played]");
    expect(favorite).not.toBeNull();
    expect(played).not.toBeNull();

    await act(async () => favorite?.click());
    await act(async () => played?.click());

    expect(setFavorite).toHaveBeenCalledWith("movie-1", true);
    expect(setPlayed).toHaveBeenCalledWith("movie-1", true);
    expect(invalidateQueries).toHaveBeenCalledWith({ queryKey: queryKeys.playback("movie-1") });
    expect(invalidateQueries).toHaveBeenCalledWith({ queryKey: queryKeys.home });
    expect(invalidateQueries).toHaveBeenCalledWith({ queryKey: queryKeys.favorites });
  });

  it("shows identified actors with local portraits or initial placeholders", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      actors: [
        { id: "9", name: "演员甲", character: "角色甲", imageUrl: "/api/v1/people/9/image" },
        { id: "10", name: "演员乙", character: "角色乙", imageUrl: null },
      ],
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const cast = container.querySelector(".lux-media-cast");
    expect(cast?.querySelector("h2")?.textContent).toBe("演职人员");
    expect(cast?.querySelector(".lux-eyebrow")).toBeNull();
    expect(cast?.querySelector(".lux-media-cast-heading")?.textContent).toContain("2 位");
    expect(cast?.querySelector(".lux-horizontal-scroll-viewport")).not.toBeNull();
    expect(cast?.querySelectorAll(".lux-media-cast-card")).toHaveLength(2);
    expect(cast?.querySelector<HTMLImageElement>(".lux-media-cast-avatar img")?.src)
      .toContain("/api/v1/people/9/image");
    expect(cast?.textContent).toContain("演员甲");
    expect(cast?.textContent).toContain("角色甲");
    expect(cast?.querySelector(".lux-media-cast-initials")).not.toBeNull();
  });

  it("opens the complete overview from the three-line summary", async () => {
    const overview = "这是一段足够长的剧情简介，用来验证详情页只展示三行内容，并在末尾提供更多入口。".repeat(5);
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      overview,
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const more = container.querySelector<HTMLButtonElement>(".lux-detail-overview-more");
    expect(more?.textContent).toBe("更多");
    expect(more?.classList.contains("is-underlined")).toBe(true);

    await act(async () => more?.click());

    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(document.body.querySelector('[role="dialog"]')?.textContent).toContain(overview);
    const close = document.body.querySelector<HTMLButtonElement>('[role="dialog"] button[aria-label="关闭详细信息"]');
    expect(close).toBeDefined();

    await act(async () => close?.click());
    expect(document.body.querySelector('[role="dialog"]')).toBeNull();
  });

  it("lets a movie or episode detail choose the source passed to the player", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-1",
      title: "第一集",
      itemType: "EPISODE",
      mediaSources: [
        {
          id: "source-sdr",
          qualityLabel: "1080p",
          container: "mkv",
          isDefault: true,
          streams: [{ index: 0, type: "VIDEO", codec: "h264", details: { VideoRangeType: "SDR", BitDepth: 8 } }],
        },
        {
          id: "source-hdr",
          qualityLabel: "2160p",
          container: "mkv",
          isDefault: false,
          streams: [{ index: 0, type: "VIDEO", codec: "hevc", details: { VideoRangeType: "HDR10", BitDepth: 10 } }],
        },
      ],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/episode-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const sourceSelect = container.querySelector<HTMLButtonElement>(".lux-source-selector [role=\"combobox\"]");
    expect(sourceSelect?.textContent).toContain("1080p · H.264 · SDR · 8-bit");
    expect(sourceSelect?.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".lux-detail-meta-badges")?.textContent).toContain("1080P");
    expect(container.querySelector(".lux-detail-meta-badges")?.textContent).toContain("H.264");
    expect(container.querySelector(".lux-detail-meta-badges")?.textContent).toContain("SDR");

    await act(async () => sourceSelect?.click());

    expect(sourceSelect?.getAttribute("aria-expanded")).toBe("true");
    const hdrOption = [...document.querySelectorAll<HTMLButtonElement>("[role=\"option\"]")]
      .find((button) => button.textContent?.includes("2160p · HEVC · HDR10 · 10-bit"));
    expect(hdrOption).toBeDefined();
    await act(async () => hdrOption?.click());

    expect(sourceSelect?.textContent).toContain("2160p · HEVC · HDR10 · 10-bit");
    expect(sourceSelect?.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".lux-detail-meta-badges")?.textContent).toContain("4K UHD");
    expect(container.querySelector(".lux-detail-meta-badges")?.textContent).toContain("HEVC");
    expect(container.querySelector(".lux-detail-meta-badges")?.textContent).toContain("HDR10");
    expect(container.querySelector<HTMLAnchorElement>("a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/episode-1?sourceId=source-hdr");
  });

  it("shows source-scoped audio and subtitle selectors and resets them when the source changes", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-1",
      title: "第一集",
      itemType: "EPISODE",
      mediaSources: [
        {
          id: "source-default",
          qualityLabel: "1080p",
          container: "mkv",
          isDefault: true,
          streams: [
            { index: 0, type: "VIDEO", codec: "h264" },
            { index: 1, type: "AUDIO", codec: "aac", title: "国语", language: "zho", isDefault: true },
            { index: 2, type: "SUBTITLE", codec: "subrip", title: "简体中文", language: "zho", isDefault: true },
          ],
        },
        {
          id: "source-alternate",
          qualityLabel: "2160p",
          container: "mkv",
          streams: [
            { index: 0, type: "VIDEO", codec: "hevc" },
            { index: 1, type: "AUDIO", codec: "aac", title: "国语", language: "zho" },
            { index: 2, type: "AUDIO", codec: "eac3", title: "英语", language: "eng", isDefault: true },
            { index: 3, type: "SUBTITLE", codec: "subrip", title: "English", language: "eng", isDefault: true },
            { index: 4, type: "SUBTITLE", codec: "ass", title: "简体中文", language: "zho" },
          ],
        },
      ],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/episode-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const audioSelect = container.querySelector<HTMLButtonElement>("[data-track-selector=audio] [role=combobox]");
    const subtitleSelect = container.querySelector<HTMLButtonElement>("[data-track-selector=subtitle] [role=combobox]");
    expect(audioSelect?.textContent).toContain("国语");
    expect(subtitleSelect?.textContent).toContain("简体中文");
    expect(audioSelect?.disabled).toBe(true);
    expect(subtitleSelect?.disabled).toBe(true);

    const sourceSelect = container.querySelector<HTMLButtonElement>(".lux-source-selector [role=combobox]");
    await act(async () => sourceSelect?.click());
    const alternateOption = [...document.querySelectorAll<HTMLButtonElement>("[role=option]")]
      .find((button) => button.textContent?.includes("2160p"));
    await act(async () => alternateOption?.click());

    expect(audioSelect?.textContent).toContain("英语");
    expect(subtitleSelect?.textContent).toContain("English");
    expect(audioSelect?.disabled).toBe(false);
    expect(subtitleSelect?.disabled).toBe(false);
    expect(container.querySelector<HTMLAnchorElement>("a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/episode-1?sourceId=source-alternate&subtitleStreamIndex=3");
    await act(async () => audioSelect?.click());
    expect(document.querySelector(".lux-select-menu.lux-track-select-menu")).not.toBeNull();
    const chineseAudioOption = [...document.querySelectorAll<HTMLButtonElement>("[role=option]")]
      .find((button) => button.textContent?.includes("国语"));
    await act(async () => chineseAudioOption?.click());
    await act(async () => subtitleSelect?.click());
    const chineseSubtitleOption = [...document.querySelectorAll<HTMLButtonElement>("[role=option]")]
      .find((button) => button.textContent?.includes("简体中文"));
    await act(async () => chineseSubtitleOption?.click());
    expect(container.querySelector<HTMLAnchorElement>("a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/episode-1?sourceId=source-alternate&audioStreamIndex=1&subtitleStreamIndex=4");
  });

  it("shows source metadata and detailed video, audio, and subtitle tracks", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-1",
        sourceKind: "STRM_URL",
        container: "mkv",
        size: 1_573_860_454,
        bitrate: 2_392_049,
        durationTicks: 52_636_380_000,
        externalUrl: "https://example.invalid/video.mkv",
        isDefault: true,
        streams: [
          {
            index: 0,
            type: "VIDEO",
            codec: "h264",
            title: "1080p H264",
            isDefault: true,
            details: {
              Width: 1920,
              Height: 1080,
              Profile: "High",
              RealFrameRate: 30,
              BitDepth: 8,
              PixelFormat: "yuv420p",
              AspectRatio: "960:377",
              Level: 41,
            },
          },
          {
            index: 1,
            type: "AUDIO",
            codec: "aac",
            title: "AAC stereo (默认)",
            language: "chi",
            isDefault: true,
            details: {
              ChannelLayout: "stereo",
              Channels: 2,
              SampleRate: 44100,
              BitRate: 192000,
            },
          },
          {
            index: 2,
            type: "SUBTITLE",
            codec: "subrip",
            language: "chi",
            isExternal: false,
            isForced: false,
            details: {},
          },
        ],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const details = container.querySelector(".lux-media-nfo");
    expect(details?.textContent).toContain("更多信息");
    expect(details?.textContent).toContain("https://example.invalid/video.mkv");
    expect(details?.textContent).toContain("1920 × 1080");
    expect(details?.textContent).toContain("2.55:1");
    expect(details?.textContent).toContain("4.1");
    expect(details?.textContent).toContain("H264");
    expect(details?.textContent).toContain("stereo");
    expect(details?.textContent).toContain("中文字幕");
    expect(details?.textContent).toContain("内嵌字幕轨");
    expect(details?.querySelector(".lux-media-nfo-media-heading")?.textContent).toContain("媒体文件");
    expect(details?.querySelector("details.lux-media-info-address")).toBeNull();
    const drawer = details?.querySelector<HTMLElement>("#media-url-drawer");
    const drawerToggle = details?.querySelector<HTMLButtonElement>('[aria-controls="media-url-drawer"]');
    const mediaFileCard = details?.querySelector(".lux-media-file-facts");
    expect(drawer).not.toBeNull();
    expect(drawer?.parentElement).toBe(mediaFileCard);
    expect(drawerToggle?.classList.contains("lux-badge-pill")).toBe(false);
    expect(drawer?.hidden).toBe(true);
    expect(drawerToggle?.getAttribute("aria-expanded")).toBe("false");
    await act(async () => drawerToggle?.click());
    expect(drawer?.hidden).toBe(false);
    expect(drawerToggle?.getAttribute("aria-expanded")).toBe("true");
    expect(drawer?.textContent).not.toContain("媒体播放地址");
    expect(drawer?.querySelector("#media-url-display")?.textContent).toBe("https://example.invalid/video.mkv");
    expect(drawer?.querySelector("#media-url-display")?.nextElementSibling?.textContent).toContain("复制地址");
    await act(async () => drawerToggle?.click());
    expect(drawer?.hidden).toBe(true);
    expect(drawerToggle?.getAttribute("aria-expanded")).toBe("false");
    expect(details?.querySelector(".lux-media-stream-disclosure")).toBeNull();
    expect(details?.querySelector(".lux-horizontal-scroll-viewport")).not.toBeNull();
    expect(container.querySelector(".lux-detail-spec-strip")?.textContent).toContain("MKV");
    expect(container.textContent).not.toContain("暂无可播放版本");
  });

  it("places an available media logo above the bilingual title", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      originalTitle: "Example Movie",
      itemType: "MOVIE",
      mediaSources: [],
    });
    vi.mocked(api.itemImages).mockResolvedValue({
      images: [{
        id: "logo-1",
        itemId: "movie-1",
        imageType: "LOGO",
        imageIndex: 0,
        url: "/api/v1/items/movie-1/images/logo",
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const posterColumn = container.querySelector(".lux-detail-poster-column");
    expect(posterColumn?.querySelector(".lux-detail-poster")).not.toBeNull();
    const titleRow = container.querySelector(".lux-detail-title-row");
    expect(titleRow?.querySelector<HTMLImageElement>(".lux-detail-logo")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-1/images/logo");
    expect(titleRow?.getAttribute("data-has-logo")).toBe("true");
    expect(titleRow?.children[0]?.className).toBe("lux-detail-logo");
    expect(titleRow?.children[1]?.className).toBe("lux-detail-title-names");
    const titleNames = titleRow?.querySelector(".lux-detail-title-names");
    expect(titleNames?.children[0]?.textContent).toBe("示例电影");
    expect(titleNames?.children[1]?.textContent).toBe("Example Movie");
    expect(posterColumn?.querySelector(".lux-detail-logo")).toBeNull();
    expect(titleRow?.querySelector("h1")?.textContent).toBe("示例电影");
  });

  it("plays the source selected in the detail URL", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-1",
      title: "第一集",
      itemType: "EPISODE",
      mediaSources: [
        { id: "source-sdr", qualityLabel: "1080p SDR", isDefault: true },
        { id: "source-hdr", qualityLabel: "2160p HDR", isDefault: false },
      ],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/episode-1?sourceId=source-hdr"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector<HTMLVideoElement>("video")?.getAttribute("src"))
      .toBe("/api/v1/playback/sessions/web-source-hdr/direct?expires=1900000000&signature=test");
  });

  it("passes a remote strm source directly to the browser", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-strm",
        sourceKind: "STRM_URL",
        externalUrl: "https://example.invalid/video.mkv",
        isDefault: true,
      }],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector<HTMLVideoElement>("video")?.getAttribute("src"))
      .toBe("https://example.invalid/video.mkv");
  });

  it("shows classified Lux guidance when the browser cannot play the source", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-local", container: "mkv", isDefault: true }],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      container.querySelector<HTMLVideoElement>("video")?.dispatchEvent(new Event("error"));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // The UNSUPPORTED plan now explains its own reason instead of the generic
    // "浏览器不支持此媒体" copy.
    expect(container.querySelector(".lux-player-notice-layer")?.textContent)
      .toContain("当前浏览器无法播放服务端 HLS");
    expect(container.querySelector(".lux-player-notice-hint")?.textContent)
      .toContain("换用支持 MSE 的现代浏览器");
  });

  it("offers the next pending metadata item when opened from the pending filter", async () => {
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      libraryId: "library-1",
      title: "待确认电影一",
      itemType: "MOVIE",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 60 });
    vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [
        { id: "movie-1", title: "待确认电影一", itemType: "MOVIE" },
        { id: "movie-2", title: "待确认电影二", itemType: "MOVIE" },
      ],
      page: 1,
      pageSize: 100,
      total: 2,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1?metadataStatus=pending"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container?.querySelector("[data-action='next-pending']")).not.toBeNull());
    });
    expect(container.querySelector<HTMLAnchorElement>("[data-action='next-pending']")?.getAttribute("href"))
      .toBe("/items/movie-2?metadataStatus=pending");
    expect(api.libraryItems).toHaveBeenCalledWith("library-1", 1, undefined, {
      metadataStatus: "PENDING",
      pageSize: 100,
    });
  });

  it("offers a single-item confirmation action for pending metadata", async () => {
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      libraryId: "library-1",
      title: "待确认电影",
      itemType: "MOVIE",
      metadataPending: true,
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 60 });
    const confirm = vi.spyOn(api, "confirmAdminMetadata").mockResolvedValue({
      confirmedCount: 1,
      failedCount: 0,
      failedItemIds: [],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container?.querySelector("button[data-action='confirm-metadata']")).not.toBeNull());
    });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("button[data-action='confirm-metadata']")?.click();
    });

    await vi.waitFor(() => expect(confirm).toHaveBeenCalledWith(["movie-1"]));
    expect(container.textContent).toContain("元数据已确认");
  });

  it("returns to the source collection and uses the selected version", async () => {
    const item: MediaItem = {
      id: "movie-1",
      libraryId: "library-1",
      title: "飞驰人生",
      itemType: "MOVIE",
      mediaSources: [
        { id: "source-picked", container: "mkv", isDefault: true },
        { id: "source-other", container: "mp4" },
      ],
    };
    const rendered = await renderDetail(
      item,
      [],
      "/items/movie-1?collectionId=collection-1&sourceId=source-picked",
    );

    expect(rendered.querySelector<HTMLAnchorElement>(".lux-detail-collection-return")?.getAttribute("href"))
      .toBe("/collections/collection-1");
    expect(rendered.querySelector<HTMLAnchorElement>("a[href^='/watch/']")?.getAttribute("href"))
      .toBe("/watch/movie-1?sourceId=source-picked");
  });

  it("renders refined movie metadata with year, rating star, and badges while omitting added time and tmdb id", async () => {
    const item: MediaItem = {
      id: "movie-pegasus",
      libraryId: "library-1",
      title: "飞驰人生",
      itemType: "MOVIE",
      premiereDate: "2019-02-05",
      addedAt: Date.parse("2026-08-09T15:35:00+08:00") / 1000,
      rating: 6.6,
      ratingSource: "NFO",
      providerIds: { tmdb: "575219" },
      runtimeTicks: 58800000000,
      mediaSources: [
        {
          id: "source-1",
          qualityLabel: "1080p",
          container: "mkv",
          isDefault: true,
          streams: [
            { index: 0, type: "VIDEO", codec: "h264", details: { VideoRangeType: "SDR", BitDepth: 8 } },
            { index: 1, type: "AUDIO", codec: "dts", title: "Chinese DTS-HD MA 5.1", details: { Channels: 6 } },
          ],
        },
      ],
    };
    const rendered = await renderDetail(item, []);
    const meta = rendered.querySelector(".lux-detail-meta");
    expect(meta?.textContent).toContain("2019");
    expect(meta?.textContent).not.toContain("首播 2019-02-05");
    expect(meta?.textContent).not.toContain("添加于");
    expect(meta?.textContent).not.toContain("TMDb");
    expect(meta?.textContent).not.toContain("NFO 评分");
    expect(meta?.textContent).toContain("6.6 评分");
    const specs = rendered.querySelector(".lux-detail-specs");
    expect(specs?.textContent).toContain("1h 38m");
    const badges = rendered.querySelector(".lux-detail-meta-badges");
    expect(badges?.textContent).toContain("1080P");
    expect(badges?.textContent).toContain("H.264");
    expect(badges?.textContent).toContain("SDR");
    expect(badges?.textContent).toContain("DTS-HD MA 5.1");
  });

  it("hides admin-only actions for viewers and hides danmaku scraping on series items", async () => {
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "viewer-1", usernameNormalized: "viewer", canManageServer: false, canDownload: false },
    });
    const rendered = await renderDetail(detailItem("movie-viewer", "MOVIE"));
    expect(rendered.querySelector("[data-action='scrape-danmaku']")).toBeNull();
    expect(rendered.querySelector(".lux-detail-inline-menu .lux-media-actions-trigger")).toBeNull();

    vi.mocked(api.me).mockResolvedValue({
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });
    const seriesRendered = await renderDetail(detailItem("series-admin", "SERIES"));
    expect(seriesRendered.querySelector("[data-action='scrape-danmaku']")).toBeNull();
    await act(async () => seriesRendered.querySelector<HTMLButtonElement>(".lux-detail-inline-menu .lux-media-actions-trigger")?.click());
    expect(document.body.querySelector("[data-action='edit-subtitles']")).toBeNull();
    expect(document.body.querySelector("[data-action='download']")).toBeNull();
    expect(document.body.querySelector("[data-action='edit-metadata']")).not.toBeNull();
  });

  it("links NFO collection banner cleanly, maps series TMDB links to /tv/, and renders unknown providers as plain badges", async () => {
    const seriesWithNfo: MediaItem = {
      id: "series-nfo",
      title: "示例剧集",
      itemType: "SERIES",
      nfo: {
        setName: "示例合集",
        setId: "77",
        providerIds: {
          tmdb: "12345",
          customdb: "abc-99",
        },
      },
    };
    const rendered = await renderDetail(seriesWithNfo, []);
    const collectionLink = rendered.querySelector<HTMLAnchorElement>("a.lux-media-nfo-collection-card");
    expect(collectionLink?.getAttribute("href")).toBe("/libraries/00000000-0000-7000-8000-000000000538");

    const providerLinks = Array.from(rendered.querySelectorAll<HTMLAnchorElement>(".lux-media-nfo-providers a"));
    expect(providerLinks.map((a) => a.getAttribute("href"))).toEqual(["https://www.themoviedb.org/tv/12345"]);
    const unknownBadge = rendered.querySelector("span.lux-media-nfo-provider-badge");
    expect(unknownBadge?.textContent).toContain("CUSTOMDB");
    expect(unknownBadge?.textContent).toContain("abc-99");

    const renderedWithCollection = await renderDetail(seriesWithNfo, [], "/items/series-nfo?collectionId=col-uuid-1");
    expect(
      renderedWithCollection.querySelector<HTMLAnchorElement>("a.lux-media-nfo-collection-card")?.getAttribute("href"),
    ).toBe("/collections/col-uuid-1");
  });

  it("hides audio track selection and omits audioStreamIndex for STRM sources", async () => {
    const strmMovie: MediaItem = {
      id: "movie-strm-multi-audio",
      title: "远程流电影",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-strm-1",
        sourceKind: "STRM_URL",
        externalUrl: "https://example.invalid/multi-audio.mkv",
        isDefault: true,
        streams: [
          { index: 0, type: "VIDEO", codec: "h264" },
          { index: 1, type: "AUDIO", codec: "aac", title: "国语", language: "zho" },
          { index: 2, type: "AUDIO", codec: "aac", title: "英语", language: "eng", isDefault: true },
          { index: 3, type: "SUBTITLE", codec: "subrip", title: "中文字幕", language: "zho", isDefault: true },
        ],
      }],
    };
    const rendered = await renderDetail(strmMovie, []);
    expect(rendered.querySelector("[data-track-selector=audio]")).toBeNull();
    expect(rendered.querySelector("[data-track-selector=subtitle]")).not.toBeNull();
    expect(rendered.querySelector<HTMLAnchorElement>("a.lux-button-primary")?.getAttribute("href"))
      .toBe("/watch/movie-strm-multi-audio?sourceId=source-strm-1&subtitleStreamIndex=3");
  });

  it("shows the targeted sourceLabel when deleting one version of a multi-version detail item", async () => {
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });
    const multiVersionMovie: MediaItem = {
      id: "movie-multi-ver",
      title: "多版本电影",
      itemType: "MOVIE",
      mediaSources: [
        { id: "src-1080", qualityLabel: "1080p", container: "mkv", isDefault: true },
        { id: "src-4k", qualityLabel: "2160p HDR10", container: "mkv", isDefault: false },
      ],
    };
    const rendered = await renderDetail(multiVersionMovie, []);

    const sourceSelect = rendered.querySelector<HTMLButtonElement>(".lux-source-selector [role=combobox]");
    await act(async () => sourceSelect?.click());
    const fourKOption = [...document.querySelectorAll<HTMLButtonElement>("[role=option]")]
      .find((button) => button.textContent?.includes("2160p"));
    await act(async () => fourKOption?.click());

    await act(async () => rendered.querySelector<HTMLButtonElement>(".lux-detail-inline-menu .lux-media-actions-trigger")?.click());
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="delete"]')?.click();
    });
    await vi.waitFor(() => {
      const dialogText = document.body.querySelector('[role="alertdialog"]')?.textContent ?? "";
      expect(dialogText).toContain("将删除版本：");
      expect(dialogText).toContain("2160p");
      expect(dialogText).toContain("共 2 个版本，仅删除此版本");
    });
  });

  it("invalidates cross-view caches when toggling played state on an episode", async () => {
    vi.spyOn(api, "playback").mockResolvedValue({ isFavorite: false, isPlayed: false });
    vi.spyOn(api, "setPlayed").mockResolvedValue({ isFavorite: false, isPlayed: true });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "ep-cache-1",
      title: "第一集",
      itemType: "EPISODE",
      libraryId: "lib-tv",
      seriesId: "series-1",
      parentId: "season-1",
      mediaSources: [{ id: "src-ep-1", isDefault: true }],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/ep-cache-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-action="toggle-played"]')?.click();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const invalidatedKeys = invalidateSpy.mock.calls.map(([arg]) => (arg as { queryKey?: readonly unknown[] })?.queryKey);
    expect(invalidatedKeys).toContainEqual(["watch-history"]);
    expect(invalidatedKeys).toContainEqual(["library", "lib-tv"]);
    expect(invalidatedKeys).toContainEqual(["collection"]);
    expect(invalidatedKeys).toContainEqual(["person"]);
    expect(invalidatedKeys).toContainEqual(["children"]);
  });

  it("fails closed for admin/download actions while session is loading or missing and blocks non-admin pending review queries", async () => {
    vi.spyOn(api, "me").mockReturnValue(new Promise(() => {}));
    const libraryItemsSpy = vi.spyOn(api, "libraryItems").mockResolvedValue({
      items: [{ id: "movie-2", title: "待确认电影二", itemType: "MOVIE" }],
      page: 1,
      pageSize: 100,
      total: 1,
    });
    const pendingRendered = await renderDetail(
      {
        ...detailItem("movie-pending-loading", "MOVIE"),
        libraryId: "lib-1",
        metadataPending: true,
      },
      [],
      "/items/movie-pending-loading?metadataStatus=pending",
    );
    expect(pendingRendered.querySelector("[data-action='confirm-metadata']")).toBeNull();
    expect(pendingRendered.querySelector("[data-action='next-pending']")).toBeNull();
    expect(pendingRendered.querySelector("[data-action='scrape-danmaku']")).toBeNull();
    expect(pendingRendered.querySelector(".lux-detail-inline-menu .lux-media-actions-trigger")).toBeNull();
    expect(libraryItemsSpy).not.toHaveBeenCalled();

    vi.mocked(api.me).mockResolvedValue({
      user: { id: "viewer-1", usernameNormalized: "viewer", canManageServer: false, canDownload: false },
    });
    const viewerRendered = await renderDetail(
      {
        ...detailItem("movie-pending-viewer", "MOVIE"),
        libraryId: "lib-1",
        metadataPending: true,
      },
      [],
      "/items/movie-pending-viewer?metadataStatus=pending",
    );
    expect(viewerRendered.querySelector("[data-action='confirm-metadata']")).toBeNull();
    expect(viewerRendered.querySelector("[data-action='next-pending']")).toBeNull();
    expect(libraryItemsSpy).not.toHaveBeenCalled();
  });

  it("toggles favorite and played using item.userData when playback query fails or is still pending", async () => {
    let serverFavorite = true;
    let serverPlayed = false;
    vi.spyOn(api, "item").mockImplementation(async () => ({
      id: "movie-fallback",
      title: "回退电影",
      itemType: "MOVIE",
      mediaSources: [{ id: "src-1", isDefault: true }],
      userData: { isFavorite: serverFavorite, isPlayed: serverPlayed },
    }));
    vi.spyOn(api, "playback").mockRejectedValue(new Error("playback unavailable"));
    const setFavorite = vi.spyOn(api, "setFavorite").mockImplementation(async (_id, favorite) => {
      serverFavorite = favorite;
    });
    const setPlayed = vi.spyOn(api, "setPlayed").mockImplementation(async (_id, played) => {
      serverPlayed = played;
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/movie-fallback"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const favoriteBtn = container.querySelector<HTMLButtonElement>("[data-action='toggle-favorite']");
    const playedBtn = container.querySelector<HTMLButtonElement>("[data-action='toggle-played']");
    expect(favoriteBtn?.getAttribute("aria-pressed")).toBe("true");
    expect(playedBtn?.getAttribute("aria-pressed")).toBe("false");

    await act(async () => favoriteBtn?.click());
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(setFavorite).toHaveBeenCalledWith("movie-fallback", false);
    expect(container.querySelector("[data-action='toggle-favorite']")?.getAttribute("aria-pressed")).toBe("false");

    await act(async () => playedBtn?.click());
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(setPlayed).toHaveBeenCalledWith("movie-fallback", true);
    expect(container.querySelector("[data-action='toggle-played']")?.getAttribute("aria-pressed")).toBe("true");

    // Also verify toggling works while playback query is still pending.
    vi.mocked(api.playback).mockReturnValue(new Promise(() => {}));
    const pendingClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    if (root) act(() => root?.unmount());
    container?.remove();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        <QueryClientProvider client={pendingClient}>
          <MemoryRouter initialEntries={["/items/movie-fallback"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => container.querySelector<HTMLButtonElement>("[data-action='toggle-favorite']")?.click());
    expect(setFavorite).toHaveBeenLastCalledWith("movie-fallback", true);
  });

  it("finds unplayed resume episodes across later seasons and later pages, and shows a movie-appropriate notice when a movie has no sources", async () => {
    const noSourceMovieRendered = await renderDetail({
      id: "movie-no-source",
      title: "无源电影",
      itemType: "MOVIE",
      mediaSources: [],
    });
    await act(async () => {
      noSourceMovieRendered.querySelector<HTMLButtonElement>(".lux-detail-copy button.lux-button-primary")?.click();
    });
    expect(noSourceMovieRendered.textContent).toContain("暂无可播放的媒体源。");
    expect(noSourceMovieRendered.textContent).not.toContain("没有可播放的单集");

    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-multi-resume",
      title: "多季剧集",
      itemType: "SERIES",
      mediaSources: [],
    });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => {
      if (options?.itemType === "SEASON") {
        return {
          items: [
            { id: "s1", title: "第一季", itemType: "SEASON", parentIndexNumber: 1 },
            { id: "s2", title: "第二季", itemType: "SEASON", parentIndexNumber: 2 },
          ],
          total: 2,
          page: 1,
          pageSize: 100,
        };
      }
      if (options?.seasonId === "s1") {
        return {
          items: [
            { id: "s1-e1", title: "S1E1", itemType: "EPISODE", mediaSources: [{ id: "src-1" }], userData: { isPlayed: true } },
          ],
          total: 1,
          page: 1,
          pageSize: 100,
        };
      }
      return {
        items: [
          {
            id: "s2-e1",
            title: "S2E1",
            itemType: "EPISODE",
            mediaSources: [{ id: "src-2" }],
            userData: { isPlayed: false, positionTicks: 500_000_000 },
          },
        ],
        total: 1,
        page: 1,
        pageSize: 100,
      };
    });

    if (root) act(() => root?.unmount());
    container?.remove();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/series-multi-resume"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => {
      const link = container?.querySelector<HTMLAnchorElement>(".lux-detail-copy a.lux-button-primary");
      expect(link?.getAttribute("href")).toBe("/watch/s2-e1");
      expect(link?.textContent).toContain("继续播放");
    });

    // Long single season: page 1 all played, page 2 has unplayed episode.
    vi.mocked(api.item).mockResolvedValue({
      id: "season-long",
      title: "长篇季",
      itemType: "SEASON",
      parentId: "series-long",
      mediaSources: [],
    });
    vi.mocked(api.children).mockImplementation(async (_itemId, options) => {
      if ((options?.page ?? 1) === 1) {
        return {
          items: [
            { id: "ep-1", title: "第1集", itemType: "EPISODE", mediaSources: [{ id: "src-ep1" }], userData: { isPlayed: true } },
          ],
          total: 2,
          page: 1,
          pageSize: 1,
        };
      }
      return {
        items: [
          { id: "ep-2", title: "第2集", itemType: "EPISODE", mediaSources: [{ id: "src-ep2" }], userData: { isPlayed: false } },
        ],
        total: 2,
        page: 2,
        pageSize: 1,
      };
    });

    if (root) act(() => root?.unmount());
    container?.remove();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const seasonClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={seasonClient}>
          <MemoryRouter initialEntries={["/items/season-long"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => {
      const link = container?.querySelector<HTMLAnchorElement>(".lux-detail-copy a.lux-button-primary");
      expect(link?.getAttribute("href")).toBe("/watch/ep-2");
    });
  });

  it("hides MediaSourcePanel for single multi-part version without tracks and matches non-first part in multi-version selector", async () => {
    const singleVersionMultiPart: MediaItem = {
      id: "movie-single-parts",
      title: "单版本多分段电影",
      itemType: "MOVIE",
      mediaSources: [
        { id: "v1-cd1", editionName: "4K cd1", versionKey: "4k", partIndex: 1, isDefault: true, streams: [] },
        { id: "v1-cd2", editionName: "4K cd2", versionKey: "4k", partIndex: 2, streams: [] },
      ],
    };
    const singleRendered = await renderDetail(singleVersionMultiPart, []);
    expect(singleRendered.querySelector(".lux-source-selector")).toBeNull();

    const multiVersionMultiPart: MediaItem = {
      id: "movie-multi-parts",
      title: "多版本分段电影",
      itemType: "MOVIE",
      mediaSources: [
        { id: "a-cd1", editionName: "4K 典藏 cd1", qualityLabel: "2160p", versionKey: "4k", partIndex: 1, isDefault: true },
        { id: "a-cd2", editionName: "4K 典藏 cd2", qualityLabel: "2160p", versionKey: "4k", partIndex: 2 },
        { id: "b-1", editionName: "1080p", qualityLabel: "1080p", versionKey: "1080p", partIndex: null },
      ],
    };
    const part2Rendered = await renderDetail(multiVersionMultiPart, [], "/items/movie-multi-parts?sourceId=a-cd2");
    expect(part2Rendered.querySelector("#media-source-heading + span")?.textContent).toBe("2 个版本");
    const trigger = part2Rendered.querySelector<HTMLButtonElement>(".lux-source-select .lux-select-trigger");
    expect(trigger?.textContent).toContain("4K 典藏 cd1");
    await act(async () => trigger?.click());
    const selectedOption = document.body.querySelector<HTMLElement>('.lux-track-select-menu [role="option"][aria-selected="true"]');
    expect(selectedOption?.dataset.value).toBe("a-cd1");
  });

  it("omits empty external provider labels when only unsafe links exist, formats NFO ratings to 1 decimal, and omits 0h for short runtimes", async () => {
    const nfoMovie: MediaItem = {
      id: "movie-nfo-format",
      title: "短片",
      itemType: "MOVIE",
      nfo: {
        rating: 8,
        runtime: 45,
        website: "javascript:alert(1)",
        trailers: ["ftp://example.invalid/trailer.mp4"],
      },
      mediaSources: [{ id: "src-short", isDefault: true, container: "mp4" }],
    };
    const rendered = await renderDetail(nfoMovie, []);
    const nfoText = rendered.querySelector(".lux-media-nfo")?.textContent ?? "";
    expect(nfoText).not.toContain("外部条目:");
    expect(rendered.querySelector(".lux-media-nfo-external-row")).toBeNull();
    expect(rendered.querySelector(".lux-media-nfo-rating-val strong")?.textContent).toBe("8.0 / 10");
    expect(nfoText).toContain("45 分钟");
    expect(nfoText).toContain("45m");
    expect(nfoText).not.toContain("0h 45m");
  });

  it("never renders empty season numbers like '第  季' on season hero or episode rail", async () => {
    const seasonWithoutNumber: MediaItem = {
      id: "season-no-num",
      title: "特别篇",
      itemType: "SEASON",
      seriesId: "series-parent",
      parentIndexNumber: null,
      mediaSources: [],
    };
    vi.spyOn(api, "item").mockImplementation(async (id) => (
      id === "series-parent"
        ? { id: "series-parent", title: "示例剧集", itemType: "SERIES", mediaSources: [] }
        : seasonWithoutNumber
    ));
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 60 });

    if (root) act(() => root?.unmount());
    container?.remove();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const seasonClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={seasonClient}>
          <MemoryRouter initialEntries={["/items/season-no-num"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(container.querySelector(".lux-detail-subtitle")?.textContent).toBe("特别篇");
    expect(container.textContent).not.toContain("第  季");

    // Episode without parentIndexNumber should fall back in EpisodeRail heading cleanly.
    const episodeWithoutSeason: MediaItem = {
      id: "ep-no-season-1",
      title: "独立集一",
      itemType: "EPISODE",
      seriesId: "series-parent",
      parentId: "season-no-num",
      parentIndexNumber: null,
      indexNumber: 1,
      mediaSources: [],
    };
    vi.mocked(api.item).mockImplementation(async (id) => (
      id === "series-parent"
        ? { id: "series-parent", title: "示例剧集", itemType: "SERIES", mediaSources: [] }
        : episodeWithoutSeason
    ));
    vi.mocked(api.children).mockResolvedValue({
      items: [
        episodeWithoutSeason,
        { id: "ep-no-season-2", title: "独立集二", itemType: "EPISODE", indexNumber: 2 },
      ],
      total: 2,
      page: 1,
      pageSize: 60,
    });
    if (root) act(() => root?.unmount());
    container?.remove();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const epClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={epClient}>
          <MemoryRouter initialEntries={["/items/ep-no-season-1"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(container.querySelector("#episode-rail-heading")?.textContent).toBe("更多同季单集");
    expect(container.textContent).not.toContain("第  季");
  });
});
