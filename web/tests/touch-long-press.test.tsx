// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ContinueWatchingRail, LibraryCard, MediaCard } from "../src/features/home/media";
import { queryKeys } from "../src/lib/api/query-keys";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function touchPointerEvent(
  type: "pointerdown" | "pointermove" | "pointerup" | "pointercancel",
  {
    pointerType = "touch",
    isPrimary = true,
    pointerId = 1,
    x = 120,
    y = 180,
  }: {
    pointerType?: string;
    isPrimary?: boolean;
    pointerId?: number;
    x?: number;
    y?: number;
  } = {},
) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperties(event, {
    pointerType: { value: pointerType },
    isPrimary: { value: isPrimary },
    pointerId: { value: pointerId },
    clientX: { value: x },
    clientY: { value: y },
  });
  return event;
}

describe("card touch long-press context menus", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.useFakeTimers();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("opens the continue-watching menu on touch long-press, suppresses link navigation, and invokes onRemove", () => {
    const onRemove = vi.fn();
    const item = {
      id: "episode-99",
      title: "血染妃子坟",
      itemType: "EPISODE" as const,
      seriesName: "雪中悍刀行",
      parentIndexNumber: 1,
      indexNumber: 2,
      runtimeTicks: 27_000_000_000,
      userData: { positionTicks: 9_000_000_000 },
    };

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail items={[item]} onRemove={onRemove} />
        </MemoryRouter>,
      );
    });

    const shell = container.querySelector<HTMLElement>(".lux-continue-card-shell")!;
    const link = container.querySelector<HTMLAnchorElement>(".lux-continue-card")!;

    act(() => {
      link.dispatchEvent(touchPointerEvent("pointerdown", { x: 100, y: 150 }));
    });
    expect(shell.classList.contains("is-long-pressing")).toBe(false);

    act(() => {
      vi.advanceTimersByTime(100);
    });
    expect(shell.classList.contains("is-long-pressing")).toBe(true);

    act(() => {
      vi.advanceTimersByTime(360);
    });
    expect(shell.classList.contains("is-long-pressing")).toBe(false);
    expect(document.body.querySelector(".lux-continue-action-menu[role=menu]")).not.toBeNull();

    // Release and synthetic click after long-press must not navigate.
    const postLongPressClick = new MouseEvent("click", { bubbles: true, cancelable: true });
    act(() => {
      link.dispatchEvent(touchPointerEvent("pointerup", { x: 100, y: 150 }));
      link.dispatchEvent(postLongPressClick);
    });
    expect(postLongPressClick.defaultPrevented).toBe(true);

    act(() => {
      document.body.querySelector<HTMLButtonElement>("[data-continue-action=remove]")?.click();
    });
    expect(onRemove).toHaveBeenCalledWith(item);
    expect(document.body.querySelector(".lux-continue-action-menu")).toBeNull();
  });

  it("cancels long-press when the finger moves beyond tolerance or the page scrolls", () => {
    const onRemove = vi.fn();
    const item = {
      id: "movie-scroll",
      title: "武林外传",
      itemType: "MOVIE" as const,
      runtimeTicks: 27_000_000_000,
      userData: { positionTicks: 9_000_000_000 },
    };

    act(() => {
      root.render(
        <MemoryRouter>
          <ContinueWatchingRail items={[item]} onRemove={onRemove} />
        </MemoryRouter>,
      );
    });

    const shell = container.querySelector<HTMLElement>(".lux-continue-card-shell")!;

    // Drag beyond 10px cancels long-press.
    act(() => {
      shell.dispatchEvent(touchPointerEvent("pointerdown", { x: 50, y: 50 }));
      vi.advanceTimersByTime(120);
      shell.dispatchEvent(touchPointerEvent("pointermove", { x: 75, y: 50 }));
      vi.advanceTimersByTime(500);
    });
    expect(shell.classList.contains("is-long-pressing")).toBe(false);
    expect(document.body.querySelector("[role=menu]")).toBeNull();

    // Scroll cancels long-press.
    act(() => {
      shell.dispatchEvent(touchPointerEvent("pointerdown", { x: 50, y: 50 }));
      vi.advanceTimersByTime(120);
      window.dispatchEvent(new Event("scroll"));
      vi.advanceTimersByTime(500);
    });
    expect(shell.classList.contains("is-long-pressing")).toBe(false);
    expect(document.body.querySelector("[role=menu]")).toBeNull();

    // Mouse pointerdown does not trigger touch long-press.
    act(() => {
      shell.dispatchEvent(touchPointerEvent("pointerdown", { pointerType: "mouse", x: 50, y: 50 }));
      vi.advanceTimersByTime(600);
    });
    expect(document.body.querySelector("[role=menu]")).toBeNull();
  });

  it("opens the media action menu on touch long-press for MediaCard", () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(queryKeys.me, {
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });

    act(() => {
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <MediaCard item={{ id: "movie-1", title: "复仇者联盟5", itemType: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    const card = container.querySelector<HTMLElement>(".lux-media-card")!;
    act(() => {
      card.dispatchEvent(touchPointerEvent("pointerdown", { x: 140, y: 240 }));
      vi.advanceTimersByTime(100);
    });
    expect(card.classList.contains("is-long-pressing")).toBe(true);

    act(() => {
      vi.advanceTimersByTime(360);
    });
    expect(card.classList.contains("is-long-pressing")).toBe(false);
    expect(document.body.querySelector(".lux-media-action-menu[role=menu]")).not.toBeNull();
  });

  it("opens the library action menu on touch long-press and wraps the trigger icon above its backdrop", () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(queryKeys.me, {
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true },
    });

    act(() => {
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <LibraryCard library={{ id: "lib-1", name: "华语电影", kind: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    expect(container.querySelector(".lux-library-card-menu-trigger-icon")).not.toBeNull();

    const card = container.querySelector<HTMLElement>(".lux-library-card")!;
    act(() => {
      card.dispatchEvent(touchPointerEvent("pointerdown", { x: 160, y: 220 }));
      vi.advanceTimersByTime(460);
    });

    const menu = document.body.querySelector(".lux-library-action-menu[role=menu]");
    expect(menu).not.toBeNull();
    expect(menu?.textContent).toContain("扫描媒体库文件");
  });

  it("disables native link and image dragging on long-pressable cards to prevent iOS image lift", () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData(queryKeys.me, {
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true, canDownload: true },
    });

    act(() => {
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <ContinueWatchingRail
              items={[{
                id: "ep-1",
                title: "第 1 集",
                itemType: "EPISODE",
                seriesName: "雪中悍刀行",
                imageTags: { thumb: "tag-cw" },
              }]}
              onRemove={vi.fn()}
            />
            <MediaCard
              item={{
                id: "movie-1",
                title: "凡人修仙传",
                itemType: "MOVIE",
                imageTags: { poster: "tag-poster" },
              }}
            />
            <LibraryCard
              library={{
                id: "lib-1",
                name: "华语电影",
                kind: "MOVIE",
                coverImageUrl: "/covers/movies.jpg",
              }}
            />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    for (const selector of [
      ".lux-continue-card",
      ".lux-continue-card img",
      ".lux-media-card-link",
      ".lux-media-art img",
      ".lux-library-card-cover-link",
      ".lux-library-cover",
    ]) {
      const element = container.querySelector<HTMLElement>(selector);
      expect(element, selector).not.toBeNull();
      expect(element?.getAttribute("draggable"), selector).toBe("false");
    }

    const mediaCard = container.querySelector<HTMLElement>(".lux-media-card")!;
    const dragStart = new Event("dragstart", { bubbles: true, cancelable: true });
    act(() => {
      mediaCard.dispatchEvent(dragStart);
    });
    expect(dragStart.defaultPrevented).toBe(true);
  });
});
