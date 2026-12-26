// @vitest-environment jsdom

import { act, useState, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ContinueWatchingRail, LibraryCard, MediaCard, MediaRail, posterUrlWithFallback, recentPlaybackLabel } from "../src/features/home/media";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function TestQueryProvider({ children }: { children: ReactNode }) {
  const [client] = useState(() => new QueryClient({ defaultOptions: { queries: { retry: false } } }));
  return <QueryClientProvider client={client}>{children}</QueryClientProvider>;
}

describe("posterUrlWithFallback", () => {
  it("uses the series poster when a season has no poster", () => {
    expect(posterUrlWithFallback(
      { id: "season-1", itemType: "SEASON" },
      { id: "series-1", itemType: "SERIES", imageTags: { poster: "series-poster" } },
    )).toBe("/api/v1/items/series-1/images/poster?tag=series-poster");
  });

  it("keeps a season poster ahead of the series fallback", () => {
    expect(posterUrlWithFallback(
      { id: "season-1", itemType: "SEASON", imageTags: { poster: "season-poster" } },
      { id: "series-1", itemType: "SERIES", imageTags: { poster: "series-poster" } },
    )).toBe("/api/v1/items/season-1/images/poster?tag=season-poster");
  });

  it("does not use a fallback without a series parent", () => {
    expect(posterUrlWithFallback({ id: "season-1", itemType: "SEASON" })).toBeUndefined();
    expect(posterUrlWithFallback(
      { id: "movie-1", itemType: "MOVIE" },
      { id: "series-1", itemType: "SERIES", imageTags: { poster: "series-poster" } },
    )).toBeUndefined();
  });
});

describe("ContinueWatchingRail", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it("renders resume items as direct-play landscape cards with progress and remaining time", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail
            items={[
              {
                id: "episode-1",
                title: "第一集",
                itemType: "EPISODE",
                rating: 8.4,
                ratingSource: "TMDb",
                runtimeTicks: 3_600_000_000,
                imageTags: { thumb: "episode-thumb-tag" },
                userData: { positionTicks: 1_200_000_000 },
              },
            ]}
          />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector("h2")?.textContent).toBe("继续观看");
    expect(container.querySelector(".lux-horizontal-scroll-viewport")).not.toBeNull();
    expect(container.querySelector<HTMLAnchorElement>(".lux-continue-card")?.getAttribute("href")).toBe(
      "/watch/episode-1",
    );
    expect(container.querySelector(".lux-continue-card .lux-rating")?.textContent).toBe("8.4");
    expect(container.querySelector(".lux-continue-card img")?.getAttribute("src"))
      .toBe("/api/v1/items/episode-1/images/thumb?tag=episode-thumb-tag");
    expect(container.querySelector(".lux-progress span")?.getAttribute("style")).toContain("width: 33%");
    expect(container.querySelector(".lux-continue-copy small")?.textContent).toContain("还剩 4m");
  });

  it("shows the series title, formatted episode, and recent viewing for an episode", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const episode = {
      id: "episode-2",
      title: "用魔法打败魔法",
      itemType: "EPISODE" as const,
      seriesName: "我不是大师",
      parentIndexNumber: 1,
      indexNumber: 5,
      runtimeTicks: 36_000_000_000,
      userData: {
        positionTicks: 10_000_000_000,
        lastPlayedAt: Math.floor((Date.now() - 30 * 60 * 1000) / 1000),
      },
    };

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail items={[episode]} />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector(".lux-continue-copy strong")?.textContent).toBe("我不是大师");
    expect(container.querySelector(".lux-continue-copy small")?.textContent).toContain("S01E05·用魔法打败魔法");
    expect(container.querySelector(".lux-continue-copy small")?.textContent).toContain("还剩 43m");
  });

  it("shows a movie title, remaining time, year, and recent viewing on separate lines", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail items={[{
            id: "movie-continue",
            title: "蜘蛛侠：崭新之日",
            itemType: "MOVIE",
            productionYear: 2026,
            runtimeTicks: 72_000_000_000,
            userData: {
              positionTicks: 18_000_000_000,
              lastPlayedAt: Math.floor((Date.now() - 25 * 60 * 1000) / 1000),
            },
          }]} />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector(".lux-continue-copy strong")?.textContent).toBe("蜘蛛侠：崭新之日");
    expect(container.querySelector(".lux-continue-copy small")?.textContent).toContain("2026");
    expect(container.querySelector(".lux-continue-copy small")?.textContent).toContain("还剩 1h 30m");
  });

  it("varies playback copy by progress state, item type, and timezone-local time", () => {
    const now = new Date(2026, 9, 17, 15, 0, 0).getTime();
    const at = (day: number, hour: number, minute = 0) =>
      Math.floor(new Date(2026, 9, day, hour, minute).getTime() / 1000);
    const runtimeTicks = 36_000_000_000;
    const movie = (lastPlayedAt?: number | null, positionTicks = 10_000_000_000) =>
      ({ id: "m", itemType: "MOVIE", runtimeTicks, userData: { positionTicks, lastPlayedAt } });
    const episode = (lastPlayedAt?: number | null, positionTicks = 10_000_000_000) =>
      ({ id: "e", itemType: "EPISODE", runtimeTicks, userData: { positionTicks, lastPlayedAt } });

    expect(recentPlaybackLabel(movie(at(17, 14, 58)), now)).toBe("刚刚还在看");
    expect(recentPlaybackLabel(movie(at(17, 14, 30)), now)).toBe("半小时前停下的");
    expect(recentPlaybackLabel(movie(at(17, 14, 10)), now)).toBe("50 分钟前停下的");
    expect(recentPlaybackLabel(movie(at(17, 12, 30)), now)).toBe("2 小时前停下的");
    expect(recentPlaybackLabel(movie(at(17, 9)), now)).toBe("今天上午停在这里");
    expect(recentPlaybackLabel(movie(at(17, 0, 30)), now)).toBe("今天上午停在这里");
    expect(recentPlaybackLabel(movie(at(16, 20)), now)).toBe("昨晚看到这儿");
    expect(recentPlaybackLabel(episode(at(16, 20)), now)).toBe("昨晚追到这里");
    expect(recentPlaybackLabel(episode(at(16, 10)), now)).toBe("昨天上午追到这里");
    expect(recentPlaybackLabel(movie(at(15, 10)), now)).toBe("前天看到这儿");
    expect(recentPlaybackLabel(episode(at(15, 10)), now)).toBe("前天追到这里");
    expect(recentPlaybackLabel(movie(at(13, 10)), now)).toBe("4 天前停下的");
    expect(recentPlaybackLabel(movie(at(7, 10)), now)).toBe("搁置 1 周了");
    expect(recentPlaybackLabel(movie(new Date(2026, 9, 1, 10).getTime() / 1000), now)).toBe("搁置 2 周了");
    expect(recentPlaybackLabel(movie(new Date(2026, 7, 1, 10).getTime() / 1000), now)).toBe("好久没看了");
    expect(recentPlaybackLabel(movie(null), now)).toBeUndefined();
    expect(recentPlaybackLabel(movie(at(17, 16)), now)).toBeUndefined();
  });

  it("lets progress state take priority over the time phrase", () => {
    const now = new Date(2026, 9, 17, 15, 0, 0).getTime();
    const played = Math.floor(new Date(2026, 9, 16, 20).getTime() / 1000);
    const item = (itemType: string, positionTicks: number, lastPlayedAt: number | null = played) =>
      ({ id: "x", itemType, runtimeTicks: 36_000_000_000, userData: { positionTicks, lastPlayedAt } });

    expect(recentPlaybackLabel(item("MOVIE", 33_000_000_000), now)).toBe("就差一点点了");
    expect(recentPlaybackLabel(item("EPISODE", 33_000_000_000), now)).toBe("就差一点点了");
    expect(recentPlaybackLabel(item("MOVIE", 1_000_000_000), now)).toBe("刚开了个头");
    expect(recentPlaybackLabel(item("EPISODE", 0, null), now)).toBe("下一集在等你");
    expect(recentPlaybackLabel(item("MOVIE", 0, null), now)).toBeUndefined();
    expect(recentPlaybackLabel({ id: "x", itemType: "MOVIE", userData: { positionTicks: 100, lastPlayedAt: played } }, now))
      .toBe("昨晚看到这儿");
  });

  it("shows HomeVideos progress and opens the video player from continue watching", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail items={[{
            id: "video-continue",
            title: "家庭录像",
            itemType: "VIDEO",
            runtimeTicks: 6_000_000_000,
            userData: { positionTicks: 2_400_000_000 },
          }]} />
        </MemoryRouter>,
      );
    });

    const card = container.querySelector<HTMLAnchorElement>(".lux-continue-card");
    expect(card?.getAttribute("href")).toBe("/watch/video-continue");
    expect(card?.querySelector(".lux-continue-copy small")?.textContent).toContain("其他视频");
    expect(card?.querySelector(".lux-progress span")?.getAttribute("style")).toContain("width: 40%");
  });

  it("renders a sibling remove button outside the card link and invokes onRemove", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const onRemove = vi.fn();
    const item = {
      id: "movie-remove-1",
      title: "星际穿越",
      itemType: "MOVIE" as const,
      runtimeTicks: 72_000_000_000,
      userData: { positionTicks: 18_000_000_000 },
    };

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail
            items={[item]}
            onRemove={onRemove}
            removeError="移除失败，请重试"
          />
        </MemoryRouter>,
      );
    });

    const link = container.querySelector<HTMLAnchorElement>(".lux-continue-card");
    const button = container.querySelector<HTMLButtonElement>(".lux-continue-remove");
    expect(link).not.toBeNull();
    expect(button).not.toBeNull();
    expect(link?.contains(button)).toBe(false);
    expect(button?.getAttribute("aria-label")).toBe("从继续观看移除 星际穿越");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("移除失败，请重试");

    act(() => {
      button?.click();
    });
    expect(onRemove).toHaveBeenCalledWith(item);
  });

  it("shows latest media ratings as numeric TMDb-blue pills", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <MediaRail
              title="最新电影"
              items={[{ id: "movie-1", title: "示例电影", itemType: "MOVIE", rating: 7.6, ratingSource: "TMDb" }]}
            />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    const badge = container.querySelector(".lux-media-card .lux-rating");
    expect(container.querySelector(".lux-horizontal-scroll-viewport")).not.toBeNull();
    expect(badge?.textContent).toBe("7.6");
    expect(badge?.classList.contains("lux-rating")).toBe(true);
    expect(badge?.querySelector("svg")).toBeNull();
  });

  it("shows a series episode count on the opposite side of the poster rating", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <MediaCard
              item={{ id: "series-1", title: "示例剧集", itemType: "SERIES", rating: 8.1, episodeCount: 12 }}
            />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    expect(container.querySelector(".lux-card-rating")?.classList.contains("lux-rating")).toBe(true);
    expect(container.querySelector(".lux-media-episode-count")?.textContent).toBe("12 集");
    expect(container.querySelector(".lux-media-art")?.textContent).toContain("12 集");
  });

  it("links global collection cards to the collection detail page", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <MediaRail
              title="最新合集"
              items={[{ id: "box-1", title: "示例合集", itemType: "BOX_SET", libraryId: GLOBAL_COLLECTION_LIBRARY_ID }]}
            />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    const hrefs = Array.from(container.querySelectorAll<HTMLAnchorElement>(".lux-media-card a[href]"), (link) => link.getAttribute("href"));
    expect(hrefs.length).toBeGreaterThan(0);
    expect(new Set(hrefs)).toEqual(new Set(["/collections/box-1"]));
  });

  it("keeps library-scoped box sets on the item detail page", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <MediaCard item={{ id: "box-local", title: "库内合集", itemType: "BOX_SET", libraryId: "library-1" }} />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    const hrefs = Array.from(container.querySelectorAll<HTMLAnchorElement>(".lux-media-card a[href]"), (link) => link.getAttribute("href"));
    expect(hrefs.length).toBeGreaterThan(0);
    expect(new Set(hrefs)).toEqual(new Set(["/items/box-local"]));
  });

  it("shows a season episode count on the poster", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <MediaCard
              item={{ id: "season-1", title: "第一季", itemType: "SEASON", episodeCount: 8 }}
            />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    expect(container.querySelector(".lux-media-episode-count")?.textContent).toBe("8 集");
  });

  it("shows a waiting placeholder while local sidecars are being indexed", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <MediaCard
              item={{
                id: "pending-local-metadata",
                title: "正在读取本地资源",
                itemType: "MOVIE",
                localMetadataPending: true,
              }}
            />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    expect(container.querySelector(".lux-media-placeholder")?.textContent)
      .toContain("正在读取本地资源");
    expect(container.querySelector(".lux-media-placeholder-spinner")).not.toBeNull();
    expect(container.querySelector('[role="status"]')?.getAttribute("aria-label"))
      .toBe("正在读取本地海报和元数据");
  });

  it("hides the section when there are no resume items", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail items={[]} />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector("section")).toBeNull();
    expect(container.textContent).toBe("");
  });

  it("renders a single tile title on the homepage global collection card without duplicating the mosaic title", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const collectionLibrary = {
      id: GLOBAL_COLLECTION_LIBRARY_ID,
      name: "合集",
      kind: "MIXED" as const,
      itemCount: 12,
    };

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <LibraryCard library={collectionLibrary} />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    expect(container.querySelector(".lux-library-tile-overlay strong")?.textContent).toBe("合集");
    expect(container.querySelector(".lux-global-collection-library-cover")).not.toBeNull();
    expect(container.querySelector(".lux-global-collection-library-cover-title")).toBeNull();

    act(() => {
      root.render(
        <TestQueryProvider>
          <MemoryRouter>
            <LibraryCard library={collectionLibrary} variant="gallery" />
          </MemoryRouter>
        </TestQueryProvider>,
      );
    });

    expect(container.querySelector(".lux-library-tile-overlay")).toBeNull();
    expect(container.querySelector(".lux-global-collection-library-cover-title strong")?.textContent).toBe("合集");
  });

  it("degrades broken card posters and continue-watching thumbs to MediaPlaceholder and resets on URL change", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    const renderCards = (tag: string) => {
      act(() => {
        root.render(
          <TestQueryProvider>
            <MemoryRouter>
              <MediaCard item={{ id: "movie-err", title: "破损海报电影", itemType: "MOVIE", imageTags: { poster: tag } }} />
              <ContinueWatchingRail
                items={[{ id: "cw-err", title: "破损缩略图剧集", itemType: "MOVIE", imageTags: { fanart: tag } }]}
              />
            </MemoryRouter>
          </TestQueryProvider>,
        );
      });
    };

    renderCards("broken-v1");
    const posterImg = container.querySelector<HTMLImageElement>(".lux-media-card .lux-media-art img")!;
    const continueImg = container.querySelector<HTMLImageElement>(".lux-continue-card .lux-media-art img")!;
    expect(posterImg).not.toBeNull();
    expect(continueImg).not.toBeNull();

    act(() => {
      posterImg.dispatchEvent(new Event("error"));
      continueImg.dispatchEvent(new Event("error"));
    });
    expect(container.querySelector(".lux-media-card .lux-media-art img")).toBeNull();
    expect(container.querySelector(".lux-media-card .lux-media-placeholder")?.textContent).toContain("破损海报电影");
    expect(container.querySelector(".lux-continue-card .lux-media-art img")).toBeNull();
    expect(container.querySelector(".lux-continue-card .lux-media-placeholder")?.textContent).toContain("破损缩略图剧集");

    // Updating the image URL resets error state and retries the new image.
    renderCards("fresh-v2");
    expect(container.querySelector<HTMLImageElement>(".lux-media-card .lux-media-art img")?.getAttribute("src"))
      .toContain("tag=fresh-v2");
    expect(container.querySelector<HTMLImageElement>(".lux-continue-card .lux-media-art img")?.getAttribute("src"))
      .toContain("tag=fresh-v2");
  });
});
