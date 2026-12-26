// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { MediaDetailPage } from "../src/features/detail/MediaDetailPage";
import { MediaCast } from "../src/features/detail/MediaCast";
import { MediaStills } from "../src/features/detail/MediaStills";
import { MediaNfoPanel } from "../src/features/detail/MediaNfoPanel";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import type { MediaItem } from "../src/lib/api/types";
import * as mediaVisuals from "../src/lib/media/display";

vi.mock("../src/features/detail/MediaCast", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/features/detail/MediaCast")>();
  return { MediaCast: vi.fn((props) => createElement(actual.MediaCast, props)) };
});
vi.mock("../src/features/detail/MediaStills", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/features/detail/MediaStills")>();
  return { MediaStills: vi.fn((props) => createElement(actual.MediaStills, props)) };
});
vi.mock("../src/features/detail/MediaNfoPanel", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../src/features/detail/MediaNfoPanel")>();
  return { MediaNfoPanel: vi.fn((props) => createElement(actual.MediaNfoPanel, props)) };
});

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
let root: Root | undefined;
let container: HTMLDivElement;
let client: QueryClient;

beforeEach(() => { notifyManager.setScheduler(queueMicrotask); });

afterEach(() => {
  act(() => root?.unmount());
  container?.remove();
  client?.clear();
  vi.restoreAllMocks();
  vi.clearAllMocks();
  notifyManager.setScheduler((callback) => setTimeout(callback, 0));
});

async function renderDetail(overrides: Partial<MediaItem> = {}) {
  const item: MediaItem = {
    id: "movie-1", itemType: "MOVIE", title: "性能回归电影",
    actors: Array.from({ length: 100 }, (_, index) => ({ id: `actor-${index}`, name: `演员 ${index}` })),
    nfo: { studios: ["测试公司"], genres: ["剧情"] },
    mediaSources: [{ id: "source-1", container: "mkv", isDefault: true }],
    ...overrides,
  };
  vi.spyOn(api, "item").mockImplementation(async (id) => id === item.id ? item : { id, itemType: "SERIES", title: "父剧集" });
  vi.spyOn(api, "playback").mockResolvedValue({ isFavorite: false });
  vi.spyOn(api, "children").mockImplementation(async (_id, options) => ({
    items: options?.itemType === "SEASON"
      ? [{ id: "season-1", itemType: "SEASON", title: "第一季", parentIndexNumber: 1 }]
      : [{ id: "episode-1", itemType: "EPISODE", title: "旧集名", mediaSources: [{ id: "episode-source" }] }],
    total: 1, page: 1, pageSize: 100,
  }));
  vi.spyOn(api, "itemImages").mockResolvedValue({ images: [{
    id: "still-1", itemId: item.id, imageType: "FANART", imageIndex: 0, url: "/still.png",
  }] });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  client = new QueryClient({ defaultOptions: { queries: { retry: false, staleTime: Infinity } } });
  await act(async () => {
    root?.render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={["/items/movie-1"]}>
          <Routes><Route path="items/:itemId" element={<MediaDetailPage />} /></Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    );
  });
  await flushQueries();
}

async function flushQueries() {
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)); });
}

function renderCounts() {
  return [MediaCast, MediaStills, MediaNfoPanel].map((component) => vi.mocked(component).mock.calls.length);
}

it("shares one observer for parent series data between detail sections", async () => {
  await renderDetail({ itemType: "SEASON", seriesId: "series-1", parentId: "series-1", mediaSources: [] });
  expect(client.getQueryCache().find({ queryKey: queryKeys.item("series-1") })?.getObserversCount()).toBe(1);
});

it("shares one observer for episode data between the list and playback controls", async () => {
  await renderDetail({ itemType: "SEASON", seriesId: "series-1", parentId: "series-1", mediaSources: [] });
  expect(client.getQueryCache().find({ queryKey: queryKeys.children("series-1", "EPISODE", "movie-1") })?.getObserversCount()).toBe(1);
});

it("updates playback controls without rendering cast, stills, or NFO again", async () => {
  await renderDetail();
  expect(container.querySelectorAll(".lux-media-cast-card")).toHaveLength(100);
  const before = renderCounts();
  for (let index = 0; index < 5; index++) {
    client.setQueryData(queryKeys.playback("movie-1"), { isFavorite: index % 2 === 0 });
    await flushQueries();
  }
  expect(container.querySelector("[data-action='toggle-favorite']")?.getAttribute("aria-pressed")).toBe("true");
  const extraRenders = renderCounts().map((count, index) => count - before[index]);
  console.info("Five playback updates: extra cast/stills/NFO renders", extraRenders);
  expect(extraRenders).toEqual([0, 0, 0]);
});

it("renders changed item metadata and actor data after a refresh", async () => {
  await renderDetail();
  client.setQueryData<MediaItem>(queryKeys.item("movie-1"), (item) => item ? {
    ...item, title: "更新后的标题", actors: [{ id: "new-actor", name: "新演员" }], nfo: { studios: ["新工作室"] },
  } : item);
  await flushQueries();
  expect(container.querySelector("h1")?.textContent).toBe("更新后的标题");
  expect(container.querySelector(".lux-detail-cast")?.textContent).toContain("新演员");
  expect(container.querySelector(".lux-detail-nfo")?.textContent).toContain("新工作室");
});

it("updates episode data without recalculating the hero or rendering unrelated sections", async () => {
  const poster = vi.spyOn(mediaVisuals, "posterUrlWithFallback");
  await renderDetail({ itemType: "SERIES", mediaSources: [] });
  await flushQueries();
  expect(container.querySelector(".lux-season-episode-copy")?.textContent).toContain("旧集名");
  const heroRenders = () => poster.mock.calls.filter(([item]) => item.id === "movie-1").length;
  const beforeHero = heroRenders();
  expect(beforeHero).toBeGreaterThan(0);
  const before = renderCounts();
  client.setQueryData(queryKeys.children("movie-1", "EPISODE", "season-1"), {
    pages: [{ items: [{ id: "episode-1", itemType: "EPISODE", title: "新集名", mediaSources: [{ id: "episode-source" }] }], total: 1, page: 1, pageSize: 100 }],
    pageParams: [1],
  });
  await flushQueries();
  expect(container.querySelector(".lux-season-episode-copy")?.textContent).toContain("新集名");
  expect(heroRenders() - beforeHero).toBe(0);
  expect(renderCounts()).toEqual(before);
});

it.each(["playback", "stills"])("keeps hero artwork stable during %s query updates", async (query) => {
  const poster = vi.spyOn(mediaVisuals, "posterUrlWithFallback");
  await renderDetail();
  const before = poster.mock.calls.length;
  expect(before).toBeGreaterThan(0);
  if (query === "playback") client.setQueryData(queryKeys.playback("movie-1"), { isFavorite: true });
  else client.setQueryData(queryKeys.itemImages("movie-1"), { images: [{
    id: "still-2", itemId: "movie-1", imageType: "FANART", imageIndex: 0, url: "/new-still.png",
  }] });
  await flushQueries();
  if (query === "stills") expect(container.querySelector(".lux-detail-stills img")?.getAttribute("src")).toBe("/new-still.png");
  else expect(container.querySelector("[data-action='toggle-favorite']")?.getAttribute("aria-pressed")).toBe("true");
  expect(poster.mock.calls.length - before).toBe(0);
});

it("keeps detail infinite episode cache isolated from player episode siblings query", async () => {
  await renderDetail({ itemType: "SEASON", seriesId: "series-1", parentId: "series-1", mediaSources: [] });
  client.setQueryData(queryKeys.episodeSiblings("series-1", "movie-1"), {
    items: [{ id: "ep-sibling", itemType: "EPISODE", title: "来自播放器缓存" }],
    total: 1,
    page: 1,
    pageSize: 100,
  });
  await flushQueries();

  const detailEpisodesData = client.getQueryData<{ pages?: unknown[] }>(
    queryKeys.children("series-1", "EPISODE", "movie-1"),
  );
  const playerSiblingsData = client.getQueryData<{ items?: unknown[] }>(
    queryKeys.episodeSiblings("series-1", "movie-1"),
  );
  expect(queryKeys.episodeSiblings("series-1", "movie-1")).not.toEqual(
    queryKeys.children("series-1", "EPISODE", "movie-1"),
  );
  expect(Array.isArray(detailEpisodesData?.pages)).toBe(true);
  expect(Array.isArray(playerSiblingsData?.items)).toBe(true);
  expect(container.querySelector(".lux-season-episode-copy")?.textContent).toContain("旧集名");
});
