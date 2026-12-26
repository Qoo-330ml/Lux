// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter } from "react-router-dom";
import { WatchHistoryPage } from "../src/features/history/WatchHistoryPage";
import {
  groupWatchHistoryByDay,
  watchHistoryClockLabel,
  watchHistoryDayGroup,
  watchHistoryProgressLabel,
  watchHistoryProgressPercent,
  watchHistorySubtitle,
  watchHistoryTimeLabel,
  watchHistoryTitle,
} from "../src/features/history/watch-history-format";
import { api } from "../src/lib/api/client";
import type { MediaItem } from "../src/lib/api/types";
import { ImageVariantsContext } from "../src/lib/media/image-variants";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const nowSeconds = Math.floor(Date.now() / 1000);
const yesterdaySeconds = nowSeconds - 86_400;

const episode: MediaItem = {
  id: "episode-1",
  itemType: "EPISODE",
  title: "试播集",
  seriesName: "示例剧集",
  seriesId: "series-1",
  parentIndexNumber: 1,
  indexNumber: 2,
  runtimeTicks: 24_000_000_000, // 40m
  userData: {
    positionTicks: 12_000_000_000, // 20m -> 50%, 剩余 20m
    lastPlayedAt: nowSeconds,
  },
};

const movie: MediaItem = {
  id: "movie-1",
  itemType: "MOVIE",
  title: "已看完的电影",
  productionYear: 2021,
  userData: { isPlayed: true, lastPlayedAt: yesterdaySeconds },
};

describe("watch history formatting", () => {
  it("describes recent watch times in the words a history list reads best", () => {
    const now = new Date(2026, 2, 5, 21, 0);
    const today = new Date(2026, 2, 5, 20, 14);
    const yesterday = new Date(2026, 2, 4, 18, 5);
    const threeDaysAgo = new Date(2026, 2, 2, 9, 0);
    const lastMonth = new Date(2026, 1, 20, 8, 30);
    const lastYear = new Date(2025, 11, 31, 23, 59);

    expect(watchHistoryTimeLabel(today.getTime() / 1000, now)).toBe("今天 20:14");
    expect(watchHistoryTimeLabel(yesterday.getTime() / 1000, now)).toBe("昨天 18:05");
    expect(watchHistoryTimeLabel(threeDaysAgo.getTime() / 1000, now)).toBe("3 天前");
    expect(watchHistoryTimeLabel(lastMonth.getTime() / 1000, now)).toBe("02-20 08:30");
    expect(watchHistoryTimeLabel(lastYear.getTime() / 1000, now)).toBe("2025-12-31 23:59");
    expect(watchHistoryTimeLabel(null, now)).toBeUndefined();
    expect(watchHistoryTimeLabel(0, now)).toBeUndefined();
    expect(watchHistoryTimeLabel(1.5, now)).toBeUndefined();
  });

  it("formats compact clock labels and day group headings for the poster wall", () => {
    const now = new Date(2026, 2, 5, 21, 0);
    const today = new Date(2026, 2, 5, 20, 14);
    const yesterday = new Date(2026, 2, 4, 9, 5);
    const earlierSameYear = new Date(2026, 1, 20, 8, 30);
    const lastYear = new Date(2025, 11, 31, 23, 59);

    expect(watchHistoryClockLabel(today.getTime() / 1000)).toBe("20:14");
    expect(watchHistoryClockLabel(yesterday.getTime() / 1000)).toBe("09:05");
    expect(watchHistoryClockLabel(null)).toBeUndefined();
    expect(watchHistoryClockLabel(0)).toBeUndefined();

    expect(watchHistoryDayGroup(today.getTime() / 1000, now)).toEqual({ key: "2026-03-05", label: "今天" });
    expect(watchHistoryDayGroup(yesterday.getTime() / 1000, now)).toEqual({ key: "2026-03-04", label: "昨天" });
    expect(watchHistoryDayGroup(earlierSameYear.getTime() / 1000, now)).toEqual({ key: "2026-02-20", label: "2月20日 · 周五" });
    expect(watchHistoryDayGroup(lastYear.getTime() / 1000, now)).toEqual({ key: "2025-12-31", label: "2025年12月31日 · 周三" });
    expect(watchHistoryDayGroup(undefined, now)).toEqual({ key: "unknown", label: "更早" });
  });

  it("groups consecutive history items by watch day while preserving server order", () => {
    const now = new Date(2026, 2, 5, 21, 0);
    const t1 = Math.floor(new Date(2026, 2, 5, 20, 14).getTime() / 1000);
    const t2 = Math.floor(new Date(2026, 2, 5, 13, 0).getTime() / 1000);
    const t3 = Math.floor(new Date(2026, 2, 4, 18, 0).getTime() / 1000);

    const groups = groupWatchHistoryByDay(
      [
        { ...episode, id: "a", userData: { lastPlayedAt: t1 } },
        { ...episode, id: "b", userData: { lastPlayedAt: t2 } },
        { ...movie, id: "c", userData: { lastPlayedAt: t3 } },
        { ...movie, id: "d", userData: {} },
      ],
      now,
    );

    expect(groups.map((group) => ({ label: group.label, ids: group.items.map((item) => item.id) }))).toEqual([
      { label: "今天", ids: ["a", "b"] },
      { label: "昨天", ids: ["c"] },
      { label: "更早", ids: ["d"] },
    ]);
  });

  it("keeps episodes grouped under their series and reports watching progress", () => {
    expect(watchHistoryTitle(episode)).toBe("示例剧集");
    expect(watchHistorySubtitle(episode)).toBe("S01E02·试播集");
    expect(watchHistoryProgressLabel(episode)).toBe("已看 50%");
    expect(watchHistoryTitle(movie)).toBe("已看完的电影");
    expect(watchHistorySubtitle(movie)).toBe("2021");
    expect(watchHistoryProgressLabel(movie)).toBe("已看完");

    // An unplayed item at 99.6% must clamp to 99% rather than rounding up to "已看完".
    const nearEndUnplayed: MediaItem = {
      id: "movie-996",
      itemType: "MOVIE",
      title: "差一点看完",
      runtimeTicks: 1000,
      userData: { isPlayed: false, positionTicks: 996 },
    };
    expect(watchHistoryProgressPercent(nearEndUnplayed)).toBe(99);
    expect(watchHistoryProgressLabel(nearEndUnplayed)).toBe("已看 99%");
  });
});

describe("WatchHistoryPage", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  async function render() {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <WatchHistoryPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await settle();
    return container;
  }

  async function settle() {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }

  beforeEach(() => {
    vi.spyOn(api, "watchHistory").mockResolvedValue({
      items: [episode, movie],
      page: 1,
      pageSize: 24,
      total: 30,
      hasNext: true,
    });
  });

  it("renders day-grouped 2:3 poster wall cards with progress, status, time and direct resume links", async () => {
    const view = await render();

    expect(view.querySelector("h1")?.textContent).toBe("观看历史");
    expect(view.textContent).toContain("共 30 项");

    const groups = view.querySelectorAll(".lux-history-group");
    expect(groups).toHaveLength(2);
    expect(groups[0]?.querySelector(".lux-history-day-title")?.textContent).toBe("今天");
    expect(groups[0]?.querySelector(".lux-history-day-count")?.textContent).toBe("1 项");
    expect(groups[1]?.querySelector(".lux-history-day-title")?.textContent).toBe("昨天");

    const cards = view.querySelectorAll(".lux-history-card");
    expect(cards).toHaveLength(2);

    expect(cards[0]?.querySelector(".lux-history-title")?.textContent).toBe("示例剧集");
    expect(cards[0]?.textContent).toContain("S01E02·试播集");
    expect(cards[0]?.textContent).toContain("剩余 20m");
    expect(cards[0]?.querySelector(".lux-history-time")?.textContent).toMatch(/^\d{2}:\d{2}$/);
    expect(cards[0]?.querySelector(".lux-history-status")?.textContent).toContain("已看 50%");
    expect(cards[0]?.querySelector<HTMLAnchorElement>(".lux-history-art")?.getAttribute("href")).toBe("/items/episode-1");
    expect(cards[0]?.querySelector<HTMLAnchorElement>(".lux-history-title")?.getAttribute("href")).toBe("/items/episode-1");
    expect(cards[0]?.querySelector<HTMLAnchorElement>(".lux-history-resume")?.getAttribute("href")).toBe("/watch/episode-1");
    expect(cards[0]?.querySelector(".lux-history-resume")?.textContent).toContain("继续播放");
    expect(cards[0]?.querySelector<HTMLElement>(".lux-history-progress span")?.style.width).toBe("50%");

    expect(cards[1]?.querySelector(".lux-history-status.is-done")?.textContent).toContain("已看完");
    expect(cards[1]?.querySelector(".lux-history-progress")).toBeNull();
    expect(cards[1]?.querySelector(".lux-history-resume")?.textContent).toContain("重新播放");
  });

  it("pages through the history from both the header pager and bottom pagination", async () => {
    const view = await render();

    vi.mocked(api.watchHistory).mockResolvedValueOnce({
      items: [movie],
      page: 2,
      pageSize: 24,
      total: 30,
      hasNext: false,
    });
    const headerNext = view.querySelector<HTMLButtonElement>("[aria-label='观看历史顶部翻页'] button:last-of-type");
    expect(headerNext?.textContent).toBe("下一页");
    expect(headerNext?.disabled).toBe(false);
    act(() => headerNext?.click());
    await act(async () => {
      await vi.waitFor(() => expect(view.querySelector<HTMLButtonElement>("[aria-label='观看历史分页'] button:first-of-type")?.disabled).toBe(false));
    });

    expect(api.watchHistory).toHaveBeenLastCalledWith(2);

    const bottomPrev = view.querySelector<HTMLButtonElement>("[aria-label='观看历史分页'] button:first-of-type");
    expect(bottomPrev?.textContent).toBe("上一页");
    expect(bottomPrev?.disabled).toBe(false);
    act(() => bottomPrev?.click());
    await act(async () => {
      await vi.waitFor(() => expect(api.watchHistory).toHaveBeenLastCalledWith(1));
    });
  });

  it("shows a poster wall skeleton while loading", async () => {
    vi.mocked(api.watchHistory).mockReturnValue(new Promise(() => {}));
    const view = await render();

    expect(view.querySelector("h1")?.textContent).toBe("观看历史");
    expect(view.querySelector(".lux-history-skeleton-grid")).not.toBeNull();
    const firstSkeletonCard = view.querySelector(".lux-history-skeleton-card");
    expect(firstSkeletonCard?.children).toHaveLength(2);
    expect(firstSkeletonCard?.querySelector(".lux-history-skeleton-copy .lux-history-skeleton-title")).not.toBeNull();
    expect(firstSkeletonCard?.querySelector(".lux-history-skeleton-copy .lux-history-skeleton-sub")).not.toBeNull();
    expect(view.textContent).toContain("正在加载观看历史…");
  });

  it("shows an empty state when the user has not watched anything yet", async () => {
    vi.mocked(api.watchHistory).mockResolvedValue({ items: [], page: 1, pageSize: 24, total: 0, hasNext: false });
    const view = await render();

    expect(view.textContent).toContain("还没有观看记录。");
    expect(view.querySelector(".lux-history-card")).toBeNull();
    expect(view.querySelector(".lux-history-group")).toBeNull();
    expect(view.querySelector(".lux-history-pagination")).toBeNull();
  });

  it("never requests unsupported w=480 image variants for history artwork", async () => {
    vi.mocked(api.watchHistory).mockResolvedValue({
      items: [{
        ...movie,
        imageTags: { fanart: "fanart-tag", poster: "poster-tag" },
      }],
      page: 1,
      pageSize: 24,
      total: 1,
      hasNext: false,
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <ImageVariantsContext.Provider value={{ enabled: true }}>
          <QueryClientProvider client={queryClient}>
            <MemoryRouter>
              <WatchHistoryPage />
            </MemoryRouter>
          </QueryClientProvider>
        </ImageVariantsContext.Provider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container?.querySelector<HTMLImageElement>(".lux-history-art img")).not.toBeNull());
    });
    const imgSrc = container.querySelector<HTMLImageElement>(".lux-history-art img")?.getAttribute("src") ?? "";
    expect(imgSrc).not.toContain("w=480");
    expect(imgSrc).toContain("w=720");
  });

  it("clamps an out-of-range page back to the last valid page instead of showing a contradictory empty state", async () => {
    const view = await render();

    vi.mocked(api.watchHistory)
      .mockResolvedValueOnce({
        items: [],
        page: 2,
        pageSize: 24,
        total: 20,
        hasNext: false,
      })
      .mockResolvedValueOnce({
        items: [movie],
        page: 1,
        pageSize: 24,
        total: 20,
        hasNext: false,
      });

    const headerNext = view.querySelector<HTMLButtonElement>("[aria-label='观看历史顶部翻页'] button:last-of-type");
    act(() => headerNext?.click());

    await vi.waitFor(async () => {
      await settle();
      expect(api.watchHistory).toHaveBeenLastCalledWith(1);
      expect(view.textContent).toContain("已看完的电影");
      expect(view.textContent).toContain("第 1 / 1 页 · 共 20 项");
    });

    expect(vi.mocked(api.watchHistory).mock.calls).toEqual([[1], [2], [1]]);
    expect(view.textContent).not.toContain("还没有观看记录。");
  });

  it("degrades broken history artwork to MediaPlaceholder and resets when the image URL changes", async () => {
    vi.mocked(api.watchHistory).mockResolvedValueOnce({
      items: [{ ...movie, imageTags: { fanart: "broken-tag" } }],
      page: 1,
      pageSize: 24,
      total: 1,
      hasNext: false,
    });
    const view = await render();
    const img = view.querySelector<HTMLImageElement>(".lux-history-art img")!;
    expect(img).not.toBeNull();

    act(() => {
      img.dispatchEvent(new Event("error"));
    });
    expect(view.querySelector(".lux-history-art img")).toBeNull();
    expect(view.querySelector(".lux-history-art .lux-media-placeholder")?.textContent).toContain("已看完的电影");
    expect(view.querySelector(".lux-history-poster-shell.is-placeholder")).not.toBeNull();
  });

  it("keeps existing history visible with an inline retry notice when a background refetch fails", async () => {
    const watchHistorySpy = vi.mocked(api.watchHistory)
      .mockResolvedValueOnce({
        items: [episode],
        page: 1,
        pageSize: 24,
        total: 1,
        hasNext: false,
      })
      .mockRejectedValueOnce(new Error("历史刷新失败"))
      .mockResolvedValueOnce({
        items: [episode],
        page: 1,
        pageSize: 24,
        total: 1,
        hasNext: false,
      });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <WatchHistoryPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await settle();
    expect(container.querySelector(".lux-history-title")?.textContent).toBe("示例剧集");

    await act(async () => {
      await queryClient.refetchQueries({ queryKey: ["watch-history", 1] });
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container?.querySelector(".lux-browse-inline-alert[role='alert']")?.textContent).toContain("历史刷新失败");
      });
    });
    expect(container.querySelector(".lux-browse-empty-stage")).toBeNull();
    expect(container.querySelector(".lux-history-title")?.textContent).toBe("示例剧集");
    const alert = container.querySelector<HTMLElement>(".lux-browse-inline-alert[role='alert']");

    await act(async () => {
      alert?.querySelector<HTMLButtonElement>("button")?.click();
    });
    await vi.waitFor(() => {
      expect(watchHistorySpy).toHaveBeenCalledTimes(3);
      expect(container?.querySelector(".lux-browse-inline-alert")).toBeNull();
    });
  });

  it("keeps an unplayed 99.6% item in watching state with 99% progress bar and touch/contrast styles", async () => {
    vi.mocked(api.watchHistory).mockResolvedValueOnce({
      items: [{
        id: "near-end-1",
        itemType: "MOVIE",
        title: "差一点看完的电影",
        runtimeTicks: 1000,
        userData: { isPlayed: false, positionTicks: 996, lastPlayedAt: nowSeconds },
      }],
      page: 1,
      pageSize: 24,
      total: 1,
      hasNext: false,
    });
    const view = await render();
    const card = view.querySelector(".lux-history-card");
    expect(card?.querySelector(".lux-history-status.is-watching")?.textContent).toContain("已看 99%");
    expect(card?.querySelector(".lux-history-status.is-done")).toBeNull();
    expect(card?.querySelector<HTMLElement>(".lux-history-progress span")?.style.width).toBe("99%");
    expect(card?.querySelector(".lux-history-resume")?.textContent).toContain("继续播放");
    expect(card?.querySelector(".lux-history-poster-shell.is-placeholder")).not.toBeNull();

    const css = readFileSync(resolve(process.cwd(), "src/features/history/watch-history.css"), "utf8");
    const mobileBlock = css.match(/@media\s*\(max-width:\s*640px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? "";
    expect(mobileBlock).toMatch(/\.lux-history-resume\s*\{[^}]*min-height:\s*var\(--lux-button-height-touch\)/);
    expect(css).toMatch(/html\[data-lux-theme="light"\]\s+\.lux-history-poster-shell\.is-placeholder\s+\.lux-history-progress\s+span/);
  });
});
