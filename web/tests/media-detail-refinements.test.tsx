// @vitest-environment jsdom

import { act } from "react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { MediaDetailPage } from "../src/features/detail/MediaDetailPage";
import { api } from "../src/lib/api/client";
import type { ItemImage, MediaItem } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaDetailPage restrained refinements", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    notifyManager.setScheduler(queueMicrotask);
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 100 });
    vi.spyOn(api, "me").mockResolvedValue({ user: { id: "u1", username: "viewer", canManageServer: false } } as never);
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
    notifyManager.setScheduler((callback) => setTimeout(callback, 0));
  });

  async function mountDetail(initialEntry = "/items/item-1") {
    if (root) act(() => root?.unmount());
    container?.remove();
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
    return rendered;
  }

  async function flush() {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }

  it("renders a detail loading skeleton while pending and a retryable error stage on failure", async () => {
    let rejectFirst: ((error: Error) => void) | undefined;
    const itemSpy = vi.spyOn(api, "item")
      .mockImplementationOnce(() => new Promise<MediaItem>((_resolve, reject) => { rejectFirst = reject; }))
      .mockResolvedValueOnce({
        id: "item-1",
        title: "恢复加载的电影",
        itemType: "MOVIE",
        mediaSources: [{ id: "src-1", isDefault: true, container: "mkv" }],
      });

    const rendered = await mountDetail("/items/item-1");
    expect(rendered.querySelector(".lux-detail-skeleton[aria-busy='true']")).not.toBeNull();

    await act(async () => {
      rejectFirst?.(new Error("网络异常"));
    });
    await flush();

    expect(rendered.querySelector(".lux-page-state h1")?.textContent).toBe("媒体详情加载失败");
    const retryBtn = rendered.querySelector<HTMLButtonElement>("[data-action='retry-detail']");
    expect(retryBtn).not.toBeNull();

    await act(async () => {
      retryBtn?.click();
    });
    await flush();

    expect(itemSpy).toHaveBeenCalledTimes(2);
    expect(rendered.querySelector(".lux-detail-title-row h1")?.textContent).toBe("恢复加载的电影");
  });

  it("renders version, audio, and subtitle as separate inline controls in one row container", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-multi",
      title: "多版本影片",
      itemType: "MOVIE",
      mediaSources: [
        {
          id: "src-4k",
          editionName: "4K Remux",
          isDefault: true,
          container: "mkv",
          streams: [
            { index: 1, type: "AUDIO", language: "eng", codec: "truehd", isDefault: true },
            { index: 2, type: "AUDIO", language: "zho", codec: "aac" },
            { index: 3, type: "SUBTITLE", language: "chi", title: "简体中文", isDefault: true },
          ],
        },
        {
          id: "src-1080",
          editionName: "1080p",
          container: "mp4",
          streams: [{ index: 1, type: "AUDIO", language: "eng", codec: "aac", isDefault: true }],
        },
      ],
    });

    const rendered = await mountDetail("/items/movie-multi");
    await flush();

    const controlsRow = rendered.querySelector(".lux-source-controls");
    expect(controlsRow).not.toBeNull();
    const cards = controlsRow?.querySelectorAll(":scope > .lux-source-control.lux-track-selector");
    expect(cards).toHaveLength(3);
    expect(rendered.querySelector("#media-source-heading + span")?.textContent).toBe("2 个版本");
    expect(rendered.querySelector("#media-audio-heading + span")?.textContent).toBe("2 条音频轨");
    expect(rendered.querySelector("#media-subtitle-heading + span")?.textContent).toBe("1 条字幕轨");
  });

  it("opens an accessible stills lightbox with next/prev and Escape keyboard navigation", async () => {
    const images: ItemImage[] = [
      { id: "st-1", itemId: "movie-stills", imageType: "FANART", imageIndex: 0, url: "/api/v1/items/movie-stills/images/st-1" },
      { id: "st-2", itemId: "movie-stills", imageType: "THUMB", imageIndex: 0, url: "/api/v1/items/movie-stills/images/st-2" },
    ];
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-stills",
      title: "剧照影片",
      itemType: "MOVIE",
      mediaSources: [{ id: "src-1", isDefault: true, container: "mkv" }],
    });
    vi.mocked(api.itemImages).mockResolvedValue({ images });

    const rendered = await mountDetail("/items/movie-stills");
    await flush();

    const triggers = rendered.querySelectorAll<HTMLButtonElement>(".lux-media-stills-trigger");
    expect(triggers).toHaveLength(2);

    await act(async () => {
      triggers[0]?.click();
    });

    const dialog = document.body.querySelector<HTMLElement>(".lux-stills-lightbox[role='dialog']");
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain("1 / 2");
    expect(dialog?.querySelector<HTMLImageElement>(".lux-stills-lightbox-image")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-stills/images/st-1");

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight" }));
    });
    expect(document.body.querySelector(".lux-stills-lightbox")?.textContent).toContain("2 / 2");
    expect(document.body.querySelector<HTMLImageElement>(".lux-stills-lightbox-image")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-stills/images/st-2");

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    });
    expect(document.body.querySelector(".lux-stills-lightbox")).toBeNull();
  });

  it("switches multi-season episodes in place and renders runtime, progress, watched badge, and view toggle", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "series-multi",
      title: "幕府将军",
      itemType: "SERIES",
      mediaSources: [],
    });
    const childrenSpy = vi.spyOn(api, "children").mockImplementation(async (_itemId, options) => {
      if (options?.itemType === "SEASON") {
        return {
          items: [
            { id: "season-1", title: "第一季", itemType: "SEASON", parentIndexNumber: 1, episodeCount: 2 },
            { id: "season-2", title: "第二季", itemType: "SEASON", parentIndexNumber: 2, episodeCount: 1 },
          ],
          total: 2,
          page: 1,
          pageSize: 60,
        };
      }
      if (options?.seasonId === "season-2") {
        return {
          items: [
            {
              id: "s2-ep1",
              title: "潮汐之誓",
              itemType: "EPISODE",
              indexNumber: 1,
              runtimeTicks: 60 * 60 * 10_000_000,
              mediaSources: [{ id: "src-s2e1" }],
            },
          ],
          total: 1,
          page: 1,
          pageSize: 60,
        };
      }
      return {
        items: [
          {
            id: "s1-ep1",
            title: "按针",
            itemType: "EPISODE",
            indexNumber: 1,
            runtimeTicks: 70 * 60 * 10_000_000,
            userData: { isPlayed: true },
            mediaSources: [{ id: "src-s1e1" }],
          },
          {
            id: "s1-ep2",
            title: "两主之仆",
            itemType: "EPISODE",
            indexNumber: 2,
            runtimeTicks: 60 * 60 * 10_000_000,
            userData: { positionTicks: 30 * 60 * 10_000_000 },
            mediaSources: [{ id: "src-s1e2" }],
          },
        ],
        total: 2,
        page: 1,
        pageSize: 60,
      };
    });

    const rendered = await mountDetail("/items/series-multi");
    await flush();

    // Season cards preserved alongside in-place season tabs and season 1 episodes
    expect(rendered.querySelectorAll(".lux-season-card")).toHaveLength(2);
    expect(rendered.querySelector(".lux-season-card-detail-link")?.getAttribute("href")).toBe("/items/season-1");
    expect(rendered.querySelectorAll(".lux-season-tab")).toHaveLength(2);
    expect(rendered.querySelectorAll(".lux-season-episode-row")).toHaveLength(2);
    expect(rendered.querySelector(".lux-season-episode-list")?.textContent).toContain("按针");

    // Defaults to horizontal rail mode wrapped in HorizontalScrollRail
    expect(rendered.querySelector(".lux-season-episode-rail")).not.toBeNull();
    expect(rendered.querySelector(".lux-season-episode-list.is-rail")).not.toBeNull();
    expect(rendered.querySelector("[data-episode-view='rail']")?.getAttribute("aria-pressed")).toBe("true");

    // Watched badge, runtime pill, resume highlight, and progress bar
    const rows = rendered.querySelectorAll(".lux-season-episode-row");
    expect(rows[0]?.querySelector(".lux-season-episode-watched")?.textContent).toContain("已看");
    expect(rows[0]?.querySelector(".lux-season-episode-runtime")?.textContent).toBe("1h 10m");
    expect(rows[0]?.classList.contains("is-next")).toBe(false);
    expect(rows[1]?.classList.contains("is-next")).toBe(true);
    expect(rows[1]?.querySelector(".lux-season-episode-next-tag")?.textContent).toBe("继续观看");
    expect(rows[1]?.querySelector(".lux-season-episode-progress")).not.toBeNull();
    expect(rows[1]?.querySelector(".lux-season-episode-runtime")?.textContent).toBe("1h 0m");

    // Toggle rail -> list -> grid view
    const listBtn = rendered.querySelector<HTMLButtonElement>("[data-episode-view='list']");
    expect(listBtn).not.toBeNull();
    await act(async () => {
      listBtn?.click();
    });
    expect(rendered.querySelector(".lux-season-episode-rail")).toBeNull();
    expect(rendered.querySelector(".lux-season-episode-list.is-rail")).toBeNull();
    expect(rendered.querySelector(".lux-season-episode-list.is-grid")).toBeNull();

    const gridBtn = rendered.querySelector<HTMLButtonElement>("[data-episode-view='grid']");
    expect(gridBtn).not.toBeNull();
    await act(async () => {
      gridBtn?.click();
    });
    expect(rendered.querySelector(".lux-season-episode-list.is-grid")).not.toBeNull();

    // Switch to Season 2 in place via season tab
    const tabs = rendered.querySelectorAll<HTMLButtonElement>(".lux-season-tab");
    await act(async () => {
      tabs[1]?.click();
    });
    await flush();

    expect(childrenSpy).toHaveBeenCalledWith("series-multi", { page: 1, itemType: "EPISODE", seasonId: "season-2" });
    expect(rendered.querySelector(".lux-season-episode-list")?.textContent).toContain("潮汐之誓");
    expect(rendered.querySelector(".lux-season-tab.is-active")?.textContent).toContain("第二季");
  });

  it("returns focus to the viewed still trigger on close, handles shrinking stills cleanly, and appends contentTag to still URLs", async () => {
    const initialImages: ItemImage[] = [
      { id: "st-1", itemId: "movie-stills-tag", imageType: "FANART", imageIndex: 0, contentTag: "v1-a", source: "TMDB", url: "/api/v1/items/movie-stills-tag/images/st-1" },
      { id: "st-2", itemId: "movie-stills-tag", imageType: "FANART", imageIndex: 1, contentTag: "v1-b", source: "TMDB", url: "/api/v1/items/movie-stills-tag/images/st-2" },
      { id: "st-3", itemId: "movie-stills-tag", imageType: "THUMB", imageIndex: 0, contentTag: "v1-c", source: "TMDB", url: "/api/v1/items/movie-stills-tag/images/st-3" },
    ];
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-stills-tag",
      title: "这是一部标题非常非常非常长的电影用于验证关闭按钮不会被挤压",
      itemType: "MOVIE",
      mediaSources: [{ id: "src-1", isDefault: true, container: "mkv" }],
    });
    vi.mocked(api.itemImages).mockResolvedValue({ images: initialImages });

    const rendered = await mountDetail("/items/movie-stills-tag");
    await flush();

    const thumbImgs = [...rendered.querySelectorAll<HTMLImageElement>(".lux-media-stills-trigger img")];
    expect(thumbImgs.map((img) => img.getAttribute("src"))).toEqual([
      "/api/v1/items/movie-stills-tag/images/st-1?tag=v1-a",
      "/api/v1/items/movie-stills-tag/images/st-2?tag=v1-b",
      "/api/v1/items/movie-stills-tag/images/st-3?tag=v1-c",
    ]);

    const triggers = rendered.querySelectorAll<HTMLButtonElement>(".lux-media-stills-trigger");
    await act(async () => triggers[0]?.click());

    // Navigate right to still #2 and close -> focus must return to trigger #2 (index 1).
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true }));
    });
    expect(document.body.querySelector<HTMLImageElement>(".lux-stills-lightbox-image")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-stills-tag/images/st-2?tag=v1-b");
    expect(document.body.querySelector(".lux-stills-lightbox-title")).not.toBeNull();
    expect(document.body.querySelector(".lux-stills-lightbox-index")?.textContent).toContain("2 / 3");

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(document.activeElement).toBe(triggers[1]);

    // Open still #3 (index 2), shrink the list to 2 stills, then press ArrowLeft -> should cleanly land on index 0 ("1 / 2").
    await act(async () => triggers[2]?.click());
    expect(document.body.querySelector(".lux-stills-lightbox")?.textContent).toContain("3 / 3");

    vi.mocked(api.itemImages).mockResolvedValue({ images: initialImages.slice(0, 2) });
    // Re-render directly with MediaStills or refetch via query invalidation:
    const { MediaStills } = await import("../src/features/detail/MediaStills");
    const shrinkHost = document.createElement("div");
    document.body.append(shrinkHost);
    const shrinkRoot = createRoot(shrinkHost);
    try {
      await act(async () => {
        shrinkRoot.render(<MediaStills images={initialImages} title="缩减剧照测试" />);
      });
      const shrinkTriggers = shrinkHost.querySelectorAll<HTMLButtonElement>(".lux-media-stills-trigger");
      await act(async () => shrinkTriggers[2]?.click());
      expect(document.body.querySelectorAll(".lux-stills-lightbox").length).toBeGreaterThanOrEqual(1);

      await act(async () => {
        shrinkRoot.render(<MediaStills images={initialImages.slice(0, 2)} title="缩减剧照测试" />);
      });
      const latestLightbox = [...document.body.querySelectorAll(".lux-stills-lightbox")].at(-1);
      expect(latestLightbox?.textContent).toContain("2 / 2");

      await act(async () => {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true }));
      });
      const afterLeft = [...document.body.querySelectorAll(".lux-stills-lightbox")].at(-1);
      expect(afterLeft?.textContent).toContain("1 / 2");
    } finally {
      act(() => shrinkRoot.unmount());
      shrinkHost.remove();
    }

    const detailCss = readFileSync(resolve(process.cwd(), "src/features/detail/detail.css"), "utf8");
    const closeRule = detailCss.match(/\.lux-stills-lightbox-close\s*\{([^}]*)\}/)?.[1] ?? "";
    const titleRule = detailCss.match(/\.lux-stills-lightbox-title\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(closeRule).toMatch(/flex-shrink:\s*0/);
    expect(titleRule).toMatch(/min-width:\s*0/);
  });

  it("auto-scrolls the episode rail horizontally to the resume episode without hijacking page scroll", async () => {
    const scrollToSpy = vi.fn();
    const originalOffsetLeft = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "offsetLeft");
    const originalScrollTo = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollTo");
    const originalScrollWidth = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "scrollWidth");
    const originalClientWidth = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "clientWidth");
    Object.defineProperty(HTMLElement.prototype, "offsetLeft", {
      configurable: true,
      get() {
        const id = (this as HTMLElement).dataset?.episodeId;
        if (id === "ep-1") return 0;
        if (id === "ep-2") return 280;
        if (id === "ep-3") return 560;
        return 0;
      },
    });
    Object.defineProperty(HTMLElement.prototype, "scrollWidth", {
      configurable: true,
      get() {
        return (this as HTMLElement).classList?.contains("lux-horizontal-scroll-viewport") ? 1200 : 0;
      },
    });
    Object.defineProperty(HTMLElement.prototype, "clientWidth", {
      configurable: true,
      get() {
        return (this as HTMLElement).classList?.contains("lux-horizontal-scroll-viewport") ? 600 : 0;
      },
    });
    Object.defineProperty(HTMLElement.prototype, "scrollTo", {
      configurable: true,
      value: scrollToSpy,
    });

    try {
      vi.spyOn(api, "item").mockResolvedValue({
        id: "series-resume",
        title: "续播测试剧集",
        itemType: "SERIES",
        mediaSources: [],
      });
      vi.spyOn(api, "children").mockImplementation(async (_id, options) => {
        if (options?.itemType === "SEASON") {
          return {
            items: [{ id: "season-1", title: "第一季", itemType: "SEASON", parentIndexNumber: 1 }],
            total: 1,
            page: 1,
            pageSize: 60,
          };
        }
        return {
          items: [
            { id: "ep-1", title: "第一集", itemType: "EPISODE", indexNumber: 1, userData: { isPlayed: true }, mediaSources: [{ id: "s1" }] },
            { id: "ep-2", title: "第二集", itemType: "EPISODE", indexNumber: 2, userData: { isPlayed: true }, mediaSources: [{ id: "s2" }] },
            {
              id: "ep-3",
              title: "第三集",
              itemType: "EPISODE",
              indexNumber: 3,
              runtimeTicks: 60 * 60 * 10_000_000,
              userData: { positionTicks: 20 * 60 * 10_000_000 },
              mediaSources: [{ id: "s3" }],
            },
          ],
          total: 3,
          page: 1,
          pageSize: 60,
        };
      });

      const rendered = await mountDetail("/items/series-resume");
      await flush();

      expect(rendered.querySelector("[data-episode-id='ep-3']")?.classList.contains("is-next")).toBe(true);
      expect(scrollToSpy).toHaveBeenCalledWith({ left: 560, behavior: "smooth" });
    } finally {
      if (originalOffsetLeft) Object.defineProperty(HTMLElement.prototype, "offsetLeft", originalOffsetLeft);
      else delete (HTMLElement.prototype as { offsetLeft?: number }).offsetLeft;
      if (originalScrollTo) Object.defineProperty(HTMLElement.prototype, "scrollTo", originalScrollTo);
      else delete (HTMLElement.prototype as { scrollTo?: unknown }).scrollTo;
      if (originalScrollWidth) Object.defineProperty(HTMLElement.prototype, "scrollWidth", originalScrollWidth);
      else delete (HTMLElement.prototype as { scrollWidth?: number }).scrollWidth;
      if (originalClientWidth) Object.defineProperty(HTMLElement.prototype, "clientWidth", originalClientWidth);
      else delete (HTMLElement.prototype as { clientWidth?: number }).clientWidth;
    }
  });
});
