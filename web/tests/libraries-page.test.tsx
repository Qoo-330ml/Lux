// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LibrariesPage } from "../src/features/library/LibrariesPage";
import { api } from "../src/lib/api/client";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LibrariesPage", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  function renderPage() {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <LibrariesPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    return { container, queryClient };
  }

  it("renders a 16:9 gallery skeleton while loading libraries", () => {
    vi.spyOn(api, "libraries").mockImplementation(() => new Promise(() => {}));
    const { container } = renderPage();

    const skeleton = container.querySelector<HTMLElement>(".lux-libraries-skeleton");
    expect(skeleton).not.toBeNull();
    expect(skeleton?.getAttribute("aria-busy")).toBe("true");
    expect(container.querySelectorAll(".lux-library-skeleton-card").length).toBeGreaterThanOrEqual(4);
  });

  it("renders gallery cards with kind badges, automatic poster mosaics, and kind filter pills", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [
        { id: "lib-movie", name: "电影典藏", kind: "MOVIE", coverImageUrl: "/api/v1/libraries/lib-movie/cover" },
        { id: "lib-series", name: "每日更新", kind: "SERIES", coverImageUrl: null },
        { id: GLOBAL_COLLECTION_LIBRARY_ID, name: "合集", kind: "MIXED", coverImageUrl: null },
      ],
    });
    vi.spyOn(api, "homeLibrariesLatest").mockResolvedValue({
      libraries: [
        {
          libraryId: "lib-movie",
          items: [{ id: "m-1", title: "沙丘2", itemType: "MOVIE", imageTags: { poster: "tag-m1" } }],
        },
        {
          libraryId: "lib-series",
          items: [
            { id: "s-1", title: "仙逆", itemType: "SERIES", imageTags: { poster: "tag-s1" } },
            { id: "s-2", title: "凡人修仙传", itemType: "SERIES", imageTags: { poster: "tag-s2" } },
          ],
        },
        {
          libraryId: GLOBAL_COLLECTION_LIBRARY_ID,
          items: [{ id: "c-1", title: "指环王系列", itemType: "BOX_SET", imageTags: { poster: "tag-c1" } }],
        },
      ],
    });

    const { container } = renderPage();
    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelectorAll(".lux-libraries-gallery .lux-library-card").length).toBe(3);
      });
    });

    expect(container.querySelector("h1")?.textContent).toBe("媒体库");
    expect(container.querySelector(".lux-browse-meta")?.textContent).toBe("3 个媒体库");

    const cards = Array.from(container.querySelectorAll<HTMLElement>(".lux-libraries-gallery .lux-library-card"));
    expect(cards[0]?.querySelector(".lux-library-kind-badge")?.textContent).toBe("电影");
    expect(cards[0]?.querySelector("img.lux-library-cover-full")).not.toBeNull();

    // Library without custom cover should render the automatic poster mosaic using recent items.
    expect(cards[1]?.querySelector(".lux-library-kind-badge")?.textContent).toBe("剧集");
    expect(cards[1]?.querySelector(".lux-global-collection-library-cover")).not.toBeNull();
    expect(cards[1]?.querySelectorAll(".lux-global-collection-library-poster").length).toBe(2);
    expect(cards[1]?.textContent).toContain("仙逆");

    // Global collection badge should be marked as collection.
    expect(cards[2]?.querySelector(".lux-library-kind-badge.is-collection")?.textContent).toBe("典藏合集");

    // Filter pills should filter by kind cleanly.
    const seriesFilter = container.querySelector<HTMLButtonElement>('[data-library-kind-filter="SERIES"]');
    expect(seriesFilter).not.toBeNull();
    await act(async () => {
      seriesFilter?.click();
    });
    expect(container.querySelectorAll(".lux-libraries-gallery .lux-library-card").length).toBe(1);
    expect(container.querySelector(".lux-libraries-gallery .lux-library-card strong")?.textContent).toBe("每日更新");
  });

  it("renders a centered empty stage when no libraries are accessible", async () => {
    vi.spyOn(api, "libraries").mockResolvedValue({ libraries: [] });
    const { container } = renderPage();

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-browse-empty-stage")).not.toBeNull();
      });
    });

    expect(container.textContent).toContain("还没有可访问的媒体库");
    expect(container.querySelector('.lux-browse-empty-stage a[href="/"]')).not.toBeNull();
  });

  it("keeps existing libraries visible with an inline retry notice when a background refetch fails", async () => {
    const librariesSpy = vi.spyOn(api, "libraries")
      .mockResolvedValueOnce({
        libraries: [{ id: "lib-movie", name: "电影典藏", kind: "MOVIE" }],
      })
      .mockRejectedValueOnce(new Error("后台刷新超时"))
      .mockResolvedValueOnce({
        libraries: [{ id: "lib-movie", name: "电影典藏", kind: "MOVIE" }],
      });
    vi.spyOn(api, "homeLibrariesLatest").mockResolvedValue({ libraries: [] });

    const { container, queryClient } = renderPage();
    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-libraries-gallery .lux-library-card strong")?.textContent).toBe("电影典藏");
      });
    });

    await act(async () => {
      await queryClient.refetchQueries({ queryKey: ["libraries"] });
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-browse-inline-alert[role='alert']")?.textContent).toContain("后台刷新超时");
      });
    });
    expect(container.querySelector(".lux-browse-empty-stage")).toBeNull();
    expect(container.querySelector(".lux-libraries-gallery .lux-library-card strong")?.textContent).toBe("电影典藏");
    const alert = container.querySelector<HTMLElement>(".lux-browse-inline-alert[role='alert']");

    await act(async () => {
      alert?.querySelector<HTMLButtonElement>("button")?.click();
    });
    await act(async () => {
      await vi.waitFor(() => {
        expect(librariesSpy).toHaveBeenCalledTimes(3);
        expect(container.querySelector(".lux-browse-inline-alert")).toBeNull();
      });
    });
  });
});
