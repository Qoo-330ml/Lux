// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter } from "react-router-dom";
import { FavoritesPage } from "../src/features/favorites/FavoritesPage";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("FavoritesPage", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    vi.spyOn(api, "favorites").mockResolvedValue({
      items: [{ id: "movie-1", title: "收藏电影", itemType: "MOVIE", productionYear: 2024, rating: 8.6 }],
      page: 1,
      pageSize: 24,
      total: 1,
    });
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  function renderFavorites() {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <FavoritesPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    return { container, queryClient };
  }

  it("renders a poster grid skeleton while loading favorites", () => {
    vi.spyOn(api, "favorites").mockImplementation(() => new Promise(() => {}));
    const { container } = renderFavorites();

    const skeleton = container.querySelector<HTMLElement>(".lux-favorites-skeleton");
    expect(skeleton).not.toBeNull();
    expect(skeleton?.getAttribute("aria-busy")).toBe("true");
    expect(container.querySelectorAll(".lux-poster-skeleton-card").length).toBeGreaterThanOrEqual(6);
  });

  it("loads and renders the user's favorite media", async () => {
    const { container } = renderFavorites();
    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("收藏电影");
      });
    });

    expect(container.querySelector("h1")?.textContent).toBe("我的收藏");
    expect(container.textContent).toContain("共 1 项");
    expect(container.querySelector(".lux-admin-pagination")).toBeNull();
  });

  it("supports load-more pagination, type filtering, and rating/year sorting", async () => {
    const favoritesSpy = vi.spyOn(api, "favorites").mockImplementation(async (page = 1) => {
      if (page === 1) {
        return {
          items: [
            { id: "movie-a", title: "沙丘2", itemType: "MOVIE", productionYear: 2024, rating: 8.6 },
            { id: "series-a", title: "葬送的芙莉莲", itemType: "SERIES", productionYear: 2023, rating: 9.4 },
          ],
          page: 1,
          pageSize: 2,
          total: 3,
          hasNext: true,
        };
      }
      return {
        items: [
          { id: "movie-b", title: "星际穿越", itemType: "MOVIE", productionYear: 2014, rating: 9.3 },
        ],
        page: 2,
        pageSize: 2,
        total: 3,
        hasNext: false,
      };
    });

    const { container } = renderFavorites();
    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelectorAll(".lux-media-card").length).toBe(2);
      });
    });

    const loadMoreBtn = container.querySelector<HTMLButtonElement>("[data-favorites-load-more]");
    expect(loadMoreBtn).not.toBeNull();
    expect(loadMoreBtn?.textContent).toContain("加载更多收藏");

    await act(async () => {
      loadMoreBtn?.click();
    });
    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelectorAll(".lux-media-card").length).toBe(3);
      });
    });
    expect(favoritesSpy).toHaveBeenCalledWith(2);

    // Filter to MOVIE only
    const movieFilter = container.querySelector<HTMLButtonElement>('[data-favorites-type-filter="MOVIE"]');
    expect(movieFilter).not.toBeNull();
    await act(async () => {
      movieFilter?.click();
    });
    expect(Array.from(container.querySelectorAll(".lux-media-copy strong")).map((el) => el.textContent)).toEqual([
      "沙丘2",
      "星际穿越",
    ]);

    // Sort by rating descending -> 星际穿越 (9.3) before 沙丘2 (8.6)
    const sortSelect = container.querySelector<HTMLSelectElement>("[data-favorites-sort]");
    expect(sortSelect).not.toBeNull();
    await act(async () => {
      if (sortSelect) {
        sortSelect.value = "rating";
        sortSelect.dispatchEvent(new Event("change", { bubbles: true }));
      }
    });
    expect(Array.from(container.querySelectorAll(".lux-media-copy strong")).map((el) => el.textContent)).toEqual([
      "星际穿越",
      "沙丘2",
    ]);
  });

  it("allows quick unfavorite from the card heart button and updates the list", async () => {
    const setFavoriteSpy = vi.spyOn(api, "setFavorite").mockResolvedValue({ isFavorite: false });
    const { container } = renderFavorites();

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("收藏电影");
      });
    });

    const unfavButton = container.querySelector<HTMLButtonElement>('[data-unfavorite-item="movie-1"]');
    expect(unfavButton).not.toBeNull();
    await act(async () => {
      unfavButton?.click();
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(setFavoriteSpy).toHaveBeenCalledWith("movie-1", false);
        expect(container.querySelector(".lux-browse-empty-stage")).not.toBeNull();
      });
    });
  });

  it("renders a centered empty stage when there are no favorites", async () => {
    vi.spyOn(api, "favorites").mockResolvedValue({ items: [], page: 1, pageSize: 24, total: 0 });
    const { container } = renderFavorites();

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-browse-empty-stage")).not.toBeNull();
      });
    });

    expect(container.textContent).toContain("还没有收藏内容");
    expect(container.querySelector('.lux-browse-empty-stage a[href="/libraries"]')).not.toBeNull();
  });

  it("keeps loaded favorites visible with an inline retry alert when fetchNextPage fails", async () => {
    vi.spyOn(api, "favorites")
      .mockResolvedValueOnce({
        items: [{ id: "movie-1", title: "第一页收藏", itemType: "MOVIE" }],
        page: 1,
        pageSize: 1,
        total: 2,
        hasNext: true,
      })
      .mockRejectedValueOnce(new Error("网络中断"));

    const { container } = renderFavorites();
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("第一页收藏"));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[data-favorites-load-more]")?.click();
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector("[role='alert']")?.textContent).toContain("网络中断"));
    });
    expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("第一页收藏");
  });

  it("does not double-subtract total after unfavorite invalidation returns fresh server data", async () => {
    let calls = 0;
    vi.spyOn(api, "favorites").mockImplementation(async () => {
      calls += 1;
      if (calls === 1) {
        return {
          items: [
            { id: "movie-1", title: "收藏一", itemType: "MOVIE" },
            { id: "movie-2", title: "收藏二", itemType: "MOVIE" },
          ],
          page: 1,
          pageSize: 2,
          total: 5,
          hasNext: true,
        };
      }
      return {
        items: [
          { id: "movie-2", title: "收藏二", itemType: "MOVIE" },
        ],
        page: 1,
        pageSize: 2,
        total: 4,
        hasNext: true,
      };
    });
    vi.spyOn(api, "setFavorite").mockResolvedValue({ isFavorite: false });

    const { container } = renderFavorites();
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("共 5 项"));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-unfavorite-item="movie-1"]')?.click();
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(calls).toBeGreaterThanOrEqual(2);
        expect(container.textContent).toContain("共 4 项");
      });
    });
  });

  it("invalidates playback, home, and libraryRoot caches on unfavorite", async () => {
    vi.spyOn(api, "setFavorite").mockResolvedValue({ isFavorite: false });
    const { container, queryClient } = renderFavorites();
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("收藏电影");
      });
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-unfavorite-item="movie-1"]')?.click();
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.favorites });
        expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.item("movie-1") });
        expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.playback("movie-1") });
        expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.home });
        expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.libraryRoot });
      });
    });
  });

  it("auto-fetches the next page and does not falsely show the empty state when all items on page 1 are unfavorited while hasNextPage is true", async () => {
    let page2Calls = 0;
    const favoritesSpy = vi.spyOn(api, "favorites").mockImplementation(async (page = 1) => {
      if (page === 1) {
        return {
          items: [{ id: "movie-1", title: "第一页唯一收藏", itemType: "MOVIE" }],
          page: 1,
          pageSize: 1,
          total: 2,
          hasNext: true,
        };
      }
      page2Calls += 1;
      return {
        items: [{ id: "movie-2", title: "第二页收藏", itemType: "MOVIE" }],
        page: 2,
        pageSize: 1,
        total: 2,
        hasNext: false,
      };
    });
    vi.spyOn(api, "setFavorite").mockResolvedValue({ isFavorite: false });

    const { container } = renderFavorites();
    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("第一页唯一收藏");
      });
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[data-unfavorite-item="movie-1"]')?.click();
    });

    // Must not falsely show "还没有收藏内容" and should load page 2 automatically.
    await act(async () => {
      await vi.waitFor(() => {
        expect(page2Calls).toBe(1);
        expect(container.querySelector(".lux-media-copy strong")?.textContent).toBe("第二页收藏");
      });
    });
    expect(favoritesSpy).toHaveBeenCalledWith(2);
    expect(container.textContent).not.toContain("还没有收藏内容");
  });

  it("keeps a visible keyboard focus ring on the favorites sort dropdown", () => {
    const css = readFileSync(resolve(process.cwd(), "src/features/library/libraries-and-favorites.css"), "utf8");
    const focusRule = css.match(/\.lux-favorites-sort-select:focus-visible\s*\{([^}]*)\}/)?.[1] ?? "";
    expect(focusRule).toMatch(/outline:\s*2px solid var\(--lux-focus-ring\)/);
    expect(focusRule).toMatch(/outline-offset:\s*2px/);
  });
});
