// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LibraryCard, positionLibraryActionMenu, positionLibraryActionMenuForTrigger } from "../src/features/home/media";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { GLOBAL_COLLECTION_LIBRARY_ID } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LibraryCard", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("uses the configured cover image when available", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard
            library={{
              id: "library-1",
              name: "电影",
              kind: "MOVIE",
              coverImageUrl: "/api/v1/libraries/library-1/cover",
            }}
          />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector<HTMLImageElement>(".lux-library-cover")?.src).toContain(
      "/api/v1/libraries/library-1/cover",
    );
    expect(container.querySelector(".lux-library-card-cover")).not.toBeNull();
    expect(container.querySelector(".lux-library-cover-full")).not.toBeNull();
    expect(container.querySelector(".lux-library-icon")).toBeNull();
  });

  it("prefetches the library page on pointer hover and keyboard focus", async () => {
    const onPrefetch = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} onPrefetch={onPrefetch} />
        </MemoryRouter>,
      );
    });

    const link = container.querySelector<HTMLAnchorElement>(".lux-library-card-copy-link");
    await act(async () => {
      link?.dispatchEvent(new MouseEvent("mouseover", { bubbles: true }));
      link?.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    });

    expect(onPrefetch).toHaveBeenCalledTimes(2);
  });

  it("shows the virtual collection entry without physical-library operations", async () => {
    const onPrefetch = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard
            library={{ id: GLOBAL_COLLECTION_LIBRARY_ID, name: "合集", kind: "MIXED" }}
            onPrefetch={onPrefetch}
          />
        </MemoryRouter>,
      );
    });

    const link = container.querySelector<HTMLAnchorElement>(".lux-library-card-copy-link");
    expect(link?.getAttribute("href")).toBe(`/libraries/${GLOBAL_COLLECTION_LIBRARY_ID}`);
    expect(container.querySelector(".lux-library-card-menu-trigger")).toBeNull();
    const contextMenuEvent = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-library-card")?.dispatchEvent(contextMenuEvent);
      link?.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    });
    expect(contextMenuEvent.defaultPrevented).toBe(false);
    expect(document.body.querySelector("[role=menu]")).toBeNull();
    expect(onPrefetch).not.toHaveBeenCalled();
  });

  it("opens a custom context menu for whole-library operations", async () => {
    const reidentify = vi.spyOn(api, "startLibraryMetadataReidentify").mockResolvedValue({
      totalCount: 125,
      job: { id: "job-1", status: "QUEUED", mode: "FILL_MISSING", totalCount: 125, processedCount: 0, createdAt: 0 },
    });
    const scan = vi.spyOn(api, "startAdminScan").mockResolvedValue({
      job: { id: "scan-job", libraryId: "library-1", jobType: "SCAN", status: "QUEUED" },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} />
        </MemoryRouter>,
      );
    });

    const contextMenuEvent = new MouseEvent("contextmenu", {
      bubbles: true,
      cancelable: true,
      clientX: 100,
      clientY: 120,
    });
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-library-card")?.dispatchEvent(contextMenuEvent);
    });

    expect(contextMenuEvent.defaultPrevented).toBe(true);
    expect(document.body.querySelector("[role=menu]")?.textContent).toContain("元数据匹配");
    expect(document.body.querySelector("[role=menu]")?.textContent).toContain("扫描媒体库文件");

    await act(async () => {
      document.body.querySelector<HTMLButtonElement>("[data-library-action=reidentify]")?.click();
    });
    expect(reidentify).toHaveBeenCalledWith("library-1");
    expect(container.querySelector("[role=status]")?.textContent).toContain("元数据匹配");

    await act(async () => {
      container.querySelector<HTMLElement>(".lux-library-card")?.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 100, clientY: 120 }));
    });
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>("[data-library-action=scan]")?.click();
    });
    expect(scan).toHaveBeenCalledWith("library-1");
    expect(container.querySelector("[role=status]")?.textContent).toContain("扫描");
  });

  it("queues a whole-library danmaku match from the context menu", async () => {
    const danmaku = vi.spyOn(api, "startLibraryDanmakuMatch").mockResolvedValue({
      job: { id: "danmaku-job", libraryId: "library-1", status: "PENDING", totalCount: 42, processedCount: 0 },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} />
        </MemoryRouter>,
      );
    });

    await act(async () => {
      container.querySelector<HTMLElement>(".lux-library-card")?.dispatchEvent(new MouseEvent("contextmenu", {
        bubbles: true,
        cancelable: true,
        clientX: 100,
        clientY: 120,
      }));
    });

    expect(document.body.querySelector("[role=menu]")?.textContent).toContain("刮削弹幕");

    await act(async () => {
      document.body.querySelector<HTMLButtonElement>("[data-library-action=danmaku]")?.click();
    });
    expect(danmaku).toHaveBeenCalledWith("library-1", { overwrite: false });
    expect(container.querySelector("[role=status]")?.textContent).toContain("整库弹幕匹配任务已提交");
    expect(container.querySelector("[role=status]")?.textContent).toContain("42");
  });

  it("keeps its portaled menu open for inside pointer events and closes outside", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} />
        </MemoryRouter>,
      );
    });
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-library-card")?.dispatchEvent(new MouseEvent("contextmenu", {
        bubbles: true,
        cancelable: true,
        clientX: 100,
        clientY: 120,
      }));
    });

    const menu = document.body.querySelector<HTMLElement>("[role=menu]");
    const outside = document.createElement("button");
    document.body.append(outside);
    await act(async () => menu?.querySelector<HTMLElement>("[data-library-action=scan]")
      ?.dispatchEvent(new Event("pointerdown", { bubbles: true })));
    expect(document.body.querySelector("[role=menu]")).not.toBeNull();

    await act(async () => outside.dispatchEvent(new Event("pointerdown", { bubbles: true })));

    expect(document.body.querySelector("[role=menu]")).toBeNull();
    outside.remove();
  });

  it("hides admin library operations for non-admin users and invalidates task activity for admins", async () => {
    const scan = vi.spyOn(api, "startAdminScan").mockResolvedValue({
      job: { id: "scan-job", libraryId: "library-1", jobType: "SCAN", status: "QUEUED" },
    });
    const viewerClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    viewerClient.setQueryData(queryKeys.me, {
      user: { id: "viewer-1", usernameNormalized: "viewer", canManageServer: false },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <QueryClientProvider client={viewerClient}>
          <MemoryRouter>
            <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    expect(container.querySelector(".lux-library-card-menu-trigger")).toBeNull();
    const viewerCtx = new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: 80, clientY: 90 });
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-library-card")?.dispatchEvent(viewerCtx);
    });
    expect(viewerCtx.defaultPrevented).toBe(false);
    expect(document.body.querySelector("[role=menu]")).toBeNull();

    const adminClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    adminClient.setQueryData(queryKeys.me, {
      user: { id: "admin-1", usernameNormalized: "admin", canManageServer: true },
    });
    const invalidateSpy = vi.spyOn(adminClient, "invalidateQueries");

    act(() => {
      root.render(
        <QueryClientProvider client={adminClient}>
          <MemoryRouter>
            <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-library-card-menu-trigger")?.click();
    });
    const menu = document.body.querySelector<HTMLElement>("[role=menu]");
    expect(menu).not.toBeNull();
    expect(menu?.style.top).toBe("");
    expect(menu?.style.getPropertyValue("--lux-menu-top")).toMatch(/px$/);

    await act(async () => {
      menu?.querySelector<HTMLButtonElement>("[data-library-action=scan]")?.click();
    });
    expect(scan).toHaveBeenCalledWith("library-1");
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.adminTaskActivity });
  });

  it("right-aligns trigger menus beneath the button, tracks scroll dynamically, and clamps inside viewport", async () => {
    expect(positionLibraryActionMenuForTrigger(
      { top: 100, bottom: 144, left: 260, right: 304 },
      { width: 240, height: 160 },
      { width: 1200, height: 800 },
    )).toEqual({ left: 64, top: 152 });

    // Clamps to viewport top when trigger scrolls above the top edge instead of producing negative top.
    expect(positionLibraryActionMenuForTrigger(
      { top: -120, bottom: -76, left: 260, right: 304 },
      { width: 240, height: 160 },
      { width: 1200, height: 800 },
    )).toEqual({ left: 64, top: 12 });

    expect(positionLibraryActionMenu(
      { left: 200, top: -90 },
      { width: 240, height: 160 },
      { width: 1200, height: 800 },
    )).toEqual({ left: 200, top: 12 });

    Object.defineProperty(window, "innerWidth", { configurable: true, value: 1200 });
    Object.defineProperty(window, "innerHeight", { configurable: true, value: 800 });

    let triggerTop = 180;
    const origRect = HTMLElement.prototype.getBoundingClientRect;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.classList.contains("lux-library-card-menu-trigger")) {
        return {
          left: 260,
          right: 304,
          top: triggerTop,
          bottom: triggerTop + 44,
          width: 44,
          height: 44,
          x: 260,
          y: triggerTop,
          toJSON: () => ({}),
        } as DOMRect;
      }
      if (this.classList.contains("lux-library-action-menu")) {
        return {
          left: 0,
          right: 240,
          top: 0,
          bottom: 160,
          width: 240,
          height: 160,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        } as DOMRect;
      }
      return origRect.call(this);
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MemoryRouter>
          <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE" }} />
        </MemoryRouter>,
      );
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-library-card-menu-trigger")?.click();
    });
    const menu = document.body.querySelector<HTMLElement>("[role=menu]");
    expect(menu?.style.getPropertyValue("--lux-menu-left")).toBe("64px");
    expect(menu?.style.getPropertyValue("--lux-menu-top")).toBe("232px");

    // Scrolling updates the menu position live from the trigger instead of remaining detached.
    triggerTop = 300;
    await act(async () => {
      window.dispatchEvent(new Event("scroll"));
    });
    expect(menu?.style.getPropertyValue("--lux-menu-top")).toBe("352px");
  });

  it("falls back cleanly when a library cover image fails to load and recovers on URL change", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    const renderCard = (coverImageUrl: string) => {
      act(() => {
        root.render(
          <MemoryRouter>
            <LibraryCard library={{ id: "library-1", name: "电影", kind: "MOVIE", coverImageUrl }} />
          </MemoryRouter>,
        );
      });
    };

    renderCard("/covers/broken.jpg");
    const coverImg = container.querySelector<HTMLImageElement>(".lux-library-cover")!;
    expect(coverImg).not.toBeNull();

    act(() => {
      coverImg.dispatchEvent(new Event("error"));
    });
    expect(container.querySelector(".lux-library-cover")).toBeNull();
    expect(container.querySelector(".lux-library-tile-glow")).not.toBeNull();

    renderCard("/covers/fresh.jpg");
    expect(container.querySelector<HTMLImageElement>(".lux-library-cover")?.getAttribute("src")).toBe("/covers/fresh.jpg");
  });
});
