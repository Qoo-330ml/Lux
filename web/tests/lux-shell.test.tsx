// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import type { ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LuxShell } from "../src/components/layout/LuxShell";
import { accountSettingsStorageKey } from "../src/features/account/account-settings";
import { useAvatar } from "../src/lib/auth/avatar-context";
import { HomePage } from "../src/features/home/HomePage";
import { loadRecentSearches } from "../src/features/search/recent-searches";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { FakeWebSocket, installFakeWebSocket } from "./support/fake-websocket";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function AvatarUpdateFixture() {
  const { setAvatarUrl } = useAvatar();

  return <button type="button" onClick={() => setAvatarUrl("/api/v1/auth/avatar?v=updated")}>更新头像</button>;
}

function LocationFixture() {
  return <output data-testid="location">{useLocation().pathname}</output>;
}

function LocationSearchFixture() {
  const { pathname, search } = useLocation();
  return <output data-testid="location-search">{`${pathname}${search}`}</output>;
}

/** The single realtime socket the shell owns. */
function lastSocket(): FakeWebSocket {
  const socket = FakeWebSocket.last();
  if (!socket) throw new Error("no realtime socket was created");
  return socket;
}

function renderWithProviders(root: Root, children: ReactNode) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  root.render(<QueryClientProvider client={queryClient}>{children}</QueryClientProvider>);
  return queryClient;
}

describe("LuxShell user control", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    document.title = "Lux";
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("uses the server name as the default browser tab title", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{ id: "user-1", usernameNormalized: "test" }}
            serverName="客厅 Lux"
          />
        </MemoryRouter>,
      );
    });

    expect(document.title).toBe("客厅 Lux - Lux");
  });

  it("uses the built-in server title while the server name is unavailable", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />
        </MemoryRouter>,
      );
    });

    expect(document.title).toBe("Lux Server - Lux");
  });

  it("puts the current user id in the account route", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />}>
              <Route index element={<LocationFixture />} />
              <Route path="account/:userId" element={<LocationFixture />} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    act(() => container.querySelector<HTMLButtonElement>(".lux-user-button")?.click());

    expect(container.querySelector("[data-testid=location]")?.textContent).toBe("/account/user-1");
  });

  it("renders the server avatar and falls back to initials when it is unavailable", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
              displayName: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    const userButton = container.querySelector<HTMLButtonElement>(".lux-user-button");

    expect(userButton?.querySelector<HTMLImageElement>(".lux-avatar img")?.getAttribute("src")).toBe(
      "/api/v1/auth/avatar",
    );
    act(() => {
      userButton?.querySelector<HTMLImageElement>(".lux-avatar img")?.dispatchEvent(new Event("error"));
    });
    expect(userButton?.querySelector(".lux-avatar")?.textContent).toBe("T");
    expect(userButton?.querySelector(".lux-user-label")).toBeNull();
    expect(userButton?.textContent).toBe("T");
  });

  it("updates the header avatar when the account avatar changes", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/"]}>
          <Routes>
            <Route
              element={
                <LuxShell
                  user={{
                    id: "user-1",
                    usernameNormalized: "test",
                    displayName: "test",
                  }}
                />
              }
            >
              <Route index element={<AvatarUpdateFixture />} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    act(() => {
      Array.from(container.querySelectorAll<HTMLButtonElement>('button[type="button"]'))
        .find((button) => button.textContent === "更新头像")
        ?.click();
    });

    expect(container.querySelector<HTMLImageElement>(".lux-avatar img")?.getAttribute("src")).toBe(
      "/api/v1/auth/avatar?v=updated",
    );
  });

  it("renders black and white project logo variants in the brand link", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
              displayName: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    const logo = container.querySelector<HTMLImageElement>(".lux-brand-logo");

    expect(logo?.querySelector<HTMLImageElement>(".lux-theme-logo-light")?.getAttribute("src")).toBe("/logo-black.svg");
    expect(logo?.querySelector<HTMLImageElement>(".lux-theme-logo-dark")?.getAttribute("src")).toBe("/logo-white.svg");
    expect(logo?.querySelector<HTMLImageElement>(".lux-theme-logo-light")?.getAttribute("alt")).toBe("");
  });

  it("keeps the light theme mapped to the black logo variant", () => {
    document.documentElement.dataset.luxTheme = "light";
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
              displayName: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    const logo = container.querySelector<HTMLImageElement>(".lux-brand-logo");
    expect(logo?.querySelector(".lux-theme-logo-light")).toBeTruthy();
    expect(logo?.querySelector(".lux-theme-logo-dark")).toBeTruthy();
  });

  it("does not render duplicate search or library actions in the header", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
              displayName: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector('[aria-label="搜索"]')).toBeNull();
    expect(container.querySelector(".lux-grid-button")).toBeNull();
  });

  it("exposes the user's favorites in desktop and mobile navigation without a duplicate desktop search link", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector('.lux-desktop-nav a[href="/favorites"]')?.textContent).toBe("收藏");
    expect(container.querySelector('.lux-desktop-nav a[href="/portal"]')?.textContent).toBe("会员与积分");
    expect(container.querySelector('.lux-desktop-nav a[href="/pay"]')?.textContent).toBe("会员购买");
    expect(container.querySelector('.lux-desktop-nav a[href="/search"]')).toBeNull();
    const groupLabels = [...container.querySelectorAll(".lux-desktop-nav .lux-sidebar-group-label")].map((el) => el.textContent);
    expect(groupLabels).toEqual(["浏览", "媒体库", "会员服务"]);
    const navChildren = [...container.querySelectorAll(".lux-desktop-nav > *")];
    const membershipHeaderIndex = navChildren.findIndex((el) => el.textContent === "会员服务");
    const librariesGroupIndex = navChildren.findIndex((el) => el.tagName === "DETAILS");
    const portalIndex = navChildren.findIndex((el) => el.getAttribute("href") === "/portal");
    const payIndex = navChildren.findIndex((el) => el.getAttribute("href") === "/pay");
    expect(librariesGroupIndex).toBeGreaterThan(0);
    expect(membershipHeaderIndex).toBeGreaterThan(librariesGroupIndex);
    expect(portalIndex).toBe(membershipHeaderIndex + 1);
    expect(payIndex).toBe(membershipHeaderIndex + 2);
    const mobileTabs = [...container.querySelectorAll(".lux-mobile-tabbar-pill a")].map((el) => ({
      href: el.getAttribute("href"),
      label: el.textContent,
    }));
    expect(mobileTabs).toEqual([
      { href: "/", label: "首页" },
      { href: "/libraries", label: "媒体库" },
      { href: "/portal", label: "会员" },
      { href: "/account/user-1", label: "设置" },
    ]);
    expect(container.querySelector('.lux-mobile-search-orb[href="/search"]')).not.toBeNull();
  });

  it("renders a 4+1 mobile tabbar (home, discover, subscriptions, settings + search) for admins across foreground and /admin/discover, and hands off to the admin bar on /admin", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/admin/discover"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }} />}>
              <Route path="admin/*" element={<div>discover-outlet</div>} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    const mobileTabs = [...container.querySelectorAll(".lux-mobile-tabbar-pill a")].map((el) => ({
      href: el.getAttribute("href"),
      label: el.textContent,
      active: el.classList.contains("is-active"),
    }));
    expect(mobileTabs).toEqual([
      { href: "/", label: "首页", active: false },
      { href: "/discover", label: "发现", active: false },
      { href: "/admin/discover", label: "订阅", active: true },
      { href: "/admin", label: "设置", active: false },
    ]);
    expect(container.querySelector(".lux-mobile-tabbar-pill.is-four-tabs")).not.toBeNull();
    expect(container.querySelector('.lux-desktop-nav a[href="/discover"]')).not.toBeNull();
    expect(container.querySelector('.lux-desktop-nav a[href="/portal"]')).toBeNull();
    expect(container.querySelector('.lux-desktop-nav a[href="/pay"]')).toBeNull();
    expect([...container.querySelectorAll(".lux-desktop-nav .lux-sidebar-group-label")].map((el) => el.textContent)).toEqual([
      "浏览",
      "媒体库",
      "服务端",
    ]);
    expect(container.querySelector('.lux-mobile-search-orb[href="/search"]')).not.toBeNull();
    expect(container.querySelector(".lux-mobile-back-link")).toBeNull();
    expect(container.querySelector(".lux-app.is-mobile-discover-route")).not.toBeNull();
  });

  it("focuses the sidebar search on Cmd/Ctrl+K and navigates to /search?q= on submit", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />}>
              <Route index element={<LocationFixture />} />
              <Route path="search" element={<LocationSearchFixture />} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    const input = container.querySelector<HTMLInputElement>(".lux-sidebar-search input");
    expect(input).not.toBeNull();

    act(() => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", metaKey: true, bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(input);

    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    act(() => {
      setter?.call(input, "沙丘");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    act(() => {
      container.querySelector<HTMLFormElement>(".lux-sidebar-search")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    });

    expect(container.querySelector("[data-testid=location-search]")?.textContent).toBe("/search?q=%E6%B2%99%E4%B8%98");
    expect(loadRecentSearches("user-1")).toEqual(["沙丘"]);
    expect(loadRecentSearches("user-2")).toEqual([]);
  });

  it("switches the unified sidebar to admin navigation on /admin without double sidebars or mobile tabbar collision", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/admin"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }} />}>
              <Route path="admin/*" element={<div>admin-outlet</div>} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    expect(container.querySelector(".lux-app.is-admin-route")).not.toBeNull();
    expect(container.querySelector('.lux-sidebar a[href="/admin"]')?.getAttribute("aria-current")).toBe("page");
    expect(container.querySelector(".lux-sidebar-search")).not.toBeNull();
    expect(container.querySelector(".lux-mobile-tabbar-wrap")).toBeNull();
  });

  it("marks the account route with the grouped canvas class", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/account"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "alice", canManageServer: false }} />}>
              <Route path="account" element={<div>account-outlet</div>} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    expect(container.querySelector(".lux-app.is-account-route")).not.toBeNull();
    expect(container.querySelector(".lux-app.is-admin-route")).toBeNull();
  });

  it("hides the back button on the home page", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/"]}>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
              displayName: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector(".lux-back-button")).toBeNull();
    expect(container.querySelector(".lux-app.is-home-route")).toBeTruthy();
  });

  it("shows the circular back button in the floating topbar on nested detail pages", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/items/item-1"]}>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
              displayName: "test",
            }}
          />
        </MemoryRouter>,
      );
    });

    const backButton = container.querySelector<HTMLButtonElement>(".lux-back-button");
    expect(backButton).not.toBeNull();
    expect(backButton?.getAttribute("aria-label")).toBe("返回上一页");
  });

  it("invalidates home and library queries when user events announce new content", () => {
    installFakeWebSocket();
    sessionStorage.setItem("lux.home-carousel.v2:user-1", JSON.stringify({ version: 2, data: { recommended: [] } }));
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    let queryClient: QueryClient;
    act(() => {
      queryClient = renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "user-1",
              usernameNormalized: "test",
            }}
          />
        </MemoryRouter>,
      );
    });
    const invalidate = vi.spyOn(queryClient!, "invalidateQueries").mockResolvedValue();

    expect(lastSocket().url).toBe("ws://localhost:3000/api/v1/ws");
    act(() => lastSocket().message({ type: "invalidate", channel: "user", scope: "home" }));

    expect(sessionStorage.getItem("lux.home-carousel.v2:user-1")).toBeNull();
    expect(invalidate.mock.calls.map(([options]) => options)).toEqual(expect.arrayContaining([
      { queryKey: ["home"], refetchType: "none" },
      { queryKey: ["libraries"], refetchType: "none" },
      { queryKey: ["library"], refetchType: "active" },
    ]));
  });

  it("renders the first catalog batch and poster URL after invalidating an empty home page", async () => {
    FakeWebSocket.reset();
    sessionStorage.clear();
    installFakeWebSocket();
    vi.spyOn(api, "homeCarousel").mockResolvedValue({ recommended: [] });
    vi.spyOn(api, "homeLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE" }],
    });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({ items: [], total: 0 });
    const firstBatch = [{
      id: "movie-1", title: "首批本地电影", itemType: "MOVIE",
      imageTags: { poster: "local-poster-v1" }, localMetadataPending: true,
    }];
    const fixture = { indexed: false };
    const latest = vi.spyOn(api, "homeLibrariesLatest").mockImplementation(async () => ({
      libraries: [{ libraryId: "library-1", items: fixture.indexed ? firstBatch : [] }],
    }));
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const user = { id: "user-1", usernameNormalized: "test" };
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route index element={<HomePage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => expect(latest).toHaveBeenCalledTimes(1));
    expect(container.querySelector(".lux-media-card")).toBeNull();

    // Supply the first mock batch through the home invalidation used by scans.
    fixture.indexed = true;
    act(() => lastSocket().message({ type: "invalidate", channel: "user", scope: "home" }));
    await vi.waitFor(() => expect(latest).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(container.querySelector<HTMLImageElement>(
      '[aria-label="最新电影库"] .lux-media-card img',
    )?.src).toContain("tag=local-poster-v1"));
    expect(container.textContent).toContain("首批本地电影");
  });

  it("refreshes the library poster tags after a scraper home event", async () => {
    FakeWebSocket.reset();
    sessionStorage.clear();
    installFakeWebSocket();
    vi.spyOn(api, "homeCarousel").mockResolvedValue({ recommended: [] });
    vi.spyOn(api, "homeLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE" }],
    });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({ items: [], total: 0 });
    const latest = vi.spyOn(api, "homeLibrariesLatest")
      .mockResolvedValueOnce({
        libraries: [{
          libraryId: "library-1",
          items: [{ id: "movie-1", title: "刮削电影", itemType: "MOVIE", imageTags: { poster: "poster-v1" } }],
        }],
      })
      .mockResolvedValueOnce({
        libraries: [{
          libraryId: "library-1",
          items: [{ id: "movie-1", title: "刮削电影", itemType: "MOVIE", imageTags: { poster: "poster-v2" } }],
        }],
      });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const user = { id: "user-1", usernameNormalized: "test" };
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route index element={<HomePage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await vi.waitFor(() => expect(container.querySelector<HTMLImageElement>(
      '[aria-label="最新电影库"] .lux-media-card img',
    )?.src).toContain("tag=poster-v1"));
    act(() => lastSocket().message({ type: "invalidate", channel: "user", scope: "home" }));
    await vi.waitFor(() => expect(latest).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(container.querySelector<HTMLImageElement>(
      '[aria-label="最新电影库"] .lux-media-card img',
    )?.src).toContain("tag=poster-v2"));
  });

  it("does not cancel a cached-home refresh when scan events arrive", async () => {
    FakeWebSocket.reset();
    sessionStorage.clear();
    installFakeWebSocket();
    const response = { recommended: [] };
    let resolveFirstRequest: ((value: typeof response) => void) | undefined;
    let firstSignal: AbortSignal | undefined;
    let callCount = 0;
    const homeRequest = vi.spyOn(api, "homeCarousel").mockImplementation((signal) => {
      callCount += 1;
      if (callCount > 1) return Promise.resolve(response);
      firstSignal = signal;
      return new Promise((resolve) => { resolveFirstRequest = resolve; });
    });
    vi.spyOn(api, "homeLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({ items: [], total: 0 });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const user = { id: "user-1", usernameNormalized: "test" };
    queryClient.setQueryData(queryKeys.homeCarousel, response, { updatedAt: Date.now() - 60_000 });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route index element={<HomePage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
      await Promise.resolve();
    });

    expect(homeRequest).toHaveBeenCalledTimes(1);
    await act(async () => {
      lastSocket().message({ type: "invalidate", channel: "user", scope: "home" });
      await Promise.resolve();
    });

    expect(homeRequest).toHaveBeenCalledTimes(1);
    expect(firstSignal?.aborted).toBe(false);
    expect(queryClient.getQueryCache().find({ queryKey: queryKeys.homeCarousel })?.state.fetchStatus).toBe("fetching");

    await act(async () => {
      resolveFirstRequest?.(response);
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(homeRequest).toHaveBeenCalledTimes(2);
    expect(firstSignal?.aborted).toBe(false);
  });

  it("does not restart a failed first home load for each scan event", async () => {
    FakeWebSocket.reset();
    sessionStorage.clear();
    installFakeWebSocket();
    const homeRequest = vi.spyOn(api, "homeCarousel").mockRejectedValue(new Error("首页请求超时，请重试"));
    vi.spyOn(api, "homeLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({ items: [], total: 0 });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const user = { id: "user-1", usernameNormalized: "test" };

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route index element={<HomePage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10));
    });

    expect(homeRequest).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".lux-skeleton-page")).toBeNull();
    expect(container.querySelector('[role="status"]')?.textContent).toContain("精选轮播加载失败");

    await act(async () => {
      lastSocket().message({ type: "invalidate", channel: "user", scope: "home" });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(homeRequest).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".lux-skeleton-page")).toBeNull();
    expect(container.querySelector('[role="status"]')?.textContent).toContain("精选轮播加载失败");
  });

  it("shows active scan progress for admins without leaking paths or query strings", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "scan-1",
        kind: "scan",
        libraryId: "library-1",
        taskType: "RECONCILE_LIBRARY",
        status: "RUNNING",
        processedMediaCount: 3,
        processedCount: 12,
        totalCount: 40,
        currentItem: "Safe.Movie.mkv",
        scanPhase: "INDEXING",
        createdAt: 1,
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{
        id: "library-1",
        name: "电影库",
        kind: "MOVIE",
        isEnabled: true,
        realtimeWatchEnabled: true,
        realtimeMetadataAutoMatchEnabled: false,
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell
            user={{
              id: "admin-1",
              usernameNormalized: "admin",
              canManageServer: true,
            }}
          />
        </MemoryRouter>,
      );
    });
    await vi.waitFor(() => expect(container.querySelector(".lux-scan-activity-trigger")).not.toBeNull());

    act(() => container.querySelector<HTMLButtonElement>(".lux-scan-activity-trigger")?.click());

    const popover = document.body.querySelector<HTMLElement>(".lux-scan-activity-popover");
    expect(popover).not.toBeNull();
    expect(popover?.textContent).toContain("电影库");
    expect(popover?.textContent).toContain("全量校验");
    expect(popover?.textContent).toContain("已处理 3 部电影");
    expect(popover?.textContent).not.toContain("12/40");
    expect(popover?.textContent).toContain("处理文件 · Safe.Movie.mkv");
    expect(popover?.querySelector('[role="progressbar"]')?.getAttribute("aria-valuenow")).toBeNull();
    expect(popover?.textContent).not.toContain("/media/");
    expect(popover?.textContent).not.toContain("token=");
  });

  it("persists topbar theme toggle to account preferences without sending stale libraryOrder and marks collapsed sidebar inert", async () => {
    const serverPrefs = {
      theme: "dark" as const,
      accentColor: "silver" as const,
      showMediaLibraries: true,
      showContinueWatching: true,
      audioLanguage: "原始音轨",
      subtitleLanguage: "简体中文",
      autoPlayNextEpisode: true,
      libraryOrder: ["deleted-library"],
      playedPercent: 95,
      version: 2,
      updatedAt: 1_792_382_400,
    };
    const fetchPrefs = vi.spyOn(api, "accountPreferences").mockResolvedValue(serverPrefs);
    const updatePrefs = vi.spyOn(api, "updateAccountPreferences").mockResolvedValue({
      ...serverPrefs,
      theme: "light",
      version: 3,
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    let queryClient: QueryClient;
    act(() => {
      queryClient = renderWithProviders(root,
        <MemoryRouter>
          <LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />
        </MemoryRouter>,
      );
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="切换到浅色外观"]')?.click();
    });
    await vi.waitFor(() => expect(updatePrefs).toHaveBeenCalledWith(expect.objectContaining({
      expectedVersion: 2,
      theme: "light",
    })));
    expect(updatePrefs.mock.calls[0]?.[0]).not.toHaveProperty("libraryOrder");
    expect(fetchPrefs).toHaveBeenCalledOnce();
    expect(queryClient!.getQueryData(queryKeys.accountPreferences("user-1"))).toMatchObject({
      theme: "light",
      version: 3,
    });

    act(() => {
      container.querySelector<HTMLButtonElement>('[aria-label="收起侧边栏"]')?.click();
    });
    const sidebar = container.querySelector<HTMLElement>(".lux-sidebar");
    expect(sidebar?.getAttribute("aria-hidden")).toBe("true");
    expect(sidebar?.hasAttribute("inert")).toBe(true);
  });

  it("handles malformed percent-encoded library routes without crashing the shell", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/libraries/%"]}>
          <LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />
        </MemoryRouter>,
      );
    });

    expect(container.querySelector(".lux-topbar-collapsed-title")?.textContent).toBe("媒体库");
  });

  it("ignores Cmd/Ctrl+K search shortcut while a modal dialog is open", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />}>
              <Route
                index
                element={
                  <div role="dialog" aria-modal="true">
                    <button type="button" data-testid="modal-btn">弹窗按钮</button>
                  </div>
                }
              />
              <Route path="search" element={<LocationFixture />} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    const modalBtn = container.querySelector<HTMLButtonElement>('[data-testid="modal-btn"]')!;
    const searchInput = container.querySelector<HTMLInputElement>(".lux-sidebar-search input")!;
    modalBtn.focus();
    expect(document.activeElement).toBe(modalBtn);

    act(() => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", metaKey: true, bubbles: true, cancelable: true }));
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", ctrlKey: true, bubbles: true, cancelable: true }));
    });

    expect(document.activeElement).toBe(modalBtn);
    expect(document.activeElement).not.toBe(searchInput);
  });

  it("falls back to home when clicking back on a direct detail landing and uses history when navigated in-app", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    // Direct landing with no in-app history: back button must fall back to "/".
    window.history.replaceState({ idx: 0 }, "", "/items/item-1");
    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/items/item-1"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />}>
              <Route index element={<LocationFixture />} />
              <Route path="items/:itemId" element={<LocationFixture />} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });
    expect(container.querySelector("[data-testid=location]")?.textContent).toBe("/items/item-1");
    act(() => container.querySelector<HTMLButtonElement>(".lux-back-button")?.click());
    expect(container.querySelector("[data-testid=location]")?.textContent).toBe("/");

    // In-app navigation: back button must return to the previous in-app route.
    window.history.replaceState(null, "", "/");
    act(() => root.unmount());
    root = createRoot(container);
    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/libraries/movies", "/items/item-1"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />}>
              <Route index element={<LocationFixture />} />
              <Route path="libraries/:libraryId" element={<LocationFixture />} />
              <Route path="items/:itemId" element={<LocationFixture />} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });
    expect(container.querySelector("[data-testid=location]")?.textContent).toBe("/items/item-1");
    act(() => container.querySelector<HTMLButtonElement>(".lux-back-button")?.click());
    expect(container.querySelector("[data-testid=location]")?.textContent).toBe("/libraries/movies");
  });

  it("sets aria-current='page' on the sidebar console link for active admin sub-routes", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/admin/users"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }} />}>
              <Route path="admin/*" element={<div>admin-users</div>} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    const consoleLink = container.querySelector<HTMLAnchorElement>('.lux-sidebar a[href="/admin"]');
    expect(consoleLink?.className).toContain("is-active");
    expect(consoleLink?.getAttribute("aria-current")).toBe("page");
    expect(container.querySelector('.lux-sidebar a[href="/admin/libraries"]')?.getAttribute("aria-current")).toBeNull();

    // Dedicated admin sidebar shortcuts take over aria-current on their own routes.
    act(() => root.unmount());
    root = createRoot(container);
    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/admin/libraries"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }} />}>
              <Route path="admin/*" element={<div>admin-libraries</div>} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    expect(container.querySelector('.lux-sidebar a[href="/admin"]')?.getAttribute("aria-current")).toBeNull();
    expect(container.querySelector('.lux-sidebar a[href="/admin/libraries"]')?.getAttribute("aria-current")).toBe("page");

    // Server settings live under the console subnav instead of the left sidebar.
    act(() => root.unmount());
    root = createRoot(container);
    act(() => {
      renderWithProviders(root,
        <MemoryRouter initialEntries={["/admin/settings"]}>
          <Routes>
            <Route element={<LuxShell user={{ id: "admin-1", usernameNormalized: "admin", canManageServer: true }} />}>
              <Route path="admin/*" element={<div>admin-settings</div>} />
            </Route>
          </Routes>
        </MemoryRouter>,
      );
    });

    expect(container.querySelector('.lux-sidebar a[href="/admin/settings"]')).toBeNull();
    expect(container.querySelector('.lux-sidebar a[href="/admin"]')?.getAttribute("aria-current")).toBe("page");
  });

  it("allows collapsing and expanding the sidebar media libraries group with per-user persistence", async () => {
    vi.spyOn(api, "homeLibraries").mockResolvedValue({
      libraries: [
        { id: "lib-1", name: "电影库", kind: "MOVIE", itemCount: 12 },
        { id: "lib-2", name: "剧集库", kind: "SERIES", itemCount: 8 },
      ],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell user={{ id: "user-1", usernameNormalized: "alice" }} />
        </MemoryRouter>,
      );
    });
    await vi.waitFor(() => expect(container.querySelector('.lux-sidebar a[href="/libraries/lib-1"]')).not.toBeNull());

    const details = container.querySelector<HTMLDetailsElement>(".lux-sidebar-collapsible");
    const summary = container.querySelector<HTMLElement>(".lux-sidebar-group-toggle");
    expect(details).not.toBeNull();
    expect(summary).not.toBeNull();
    expect(details?.open).toBe(true);
    expect(summary?.querySelector(".lux-sidebar-group-count")).toBeNull();

    // Collapse the media libraries section and verify collapsed badge + persistence.
    await act(async () => {
      details!.open = false;
      details!.dispatchEvent(new Event("toggle"));
    });
    expect(details?.open).toBe(false);
    expect(summary?.querySelector(".lux-sidebar-group-count")?.textContent).toBe("2");
    expect(localStorage.getItem("lux.sidebar.libraries-expanded.v1:user-1")).toBe("0");

    // Remounting for the same user restores the collapsed state.
    act(() => root.unmount());
    root = createRoot(container);
    await act(async () => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell user={{ id: "user-1", usernameNormalized: "alice" }} />
        </MemoryRouter>,
      );
    });
    expect(container.querySelector<HTMLDetailsElement>(".lux-sidebar-collapsible")?.open).toBe(false);

    // Another user defaults to expanded independently.
    act(() => root.unmount());
    root = createRoot(container);
    await act(async () => {
      renderWithProviders(root,
        <MemoryRouter>
          <LuxShell user={{ id: "user-2", usernameNormalized: "bob" }} />
        </MemoryRouter>,
      );
    });
    expect(container.querySelector<HTMLDetailsElement>(".lux-sidebar-collapsible")?.open).toBe(true);
  });

  it("removes theme-color at the top of immersive routes and restores it on scroll or non-immersive routes", () => {
    localStorage.setItem(accountSettingsStorageKey("user-1"), JSON.stringify({ theme: "light" }));
    const themeColor = document.createElement("meta");
    themeColor.name = "theme-color";
    themeColor.content = "#000000";
    const statusBar = document.createElement("meta");
    statusBar.name = "apple-mobile-web-app-status-bar-style";
    statusBar.content = "black-translucent";
    document.head.append(themeColor, statusBar);

    const originalScrollY = Object.getOwnPropertyDescriptor(window, "scrollY");
    let mockScrollY = 0;
    Object.defineProperty(window, "scrollY", {
      configurable: true,
      get: () => mockScrollY,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    try {
      act(() => {
        renderWithProviders(root,
          <MemoryRouter initialEntries={["/"]}>
            <Routes>
              <Route element={<LuxShell user={{ id: "user-1", usernameNormalized: "test" }} />}>
                <Route index element={<LocationFixture />} />
                <Route path="libraries" element={<LocationFixture />} />
                <Route path="account/:userId" element={<LocationFixture />} />
              </Route>
            </Routes>
          </MemoryRouter>,
        );
      });

      // Top of immersive home route in light mode: no solid theme-color bar, translucent iOS status bar.
      expect(document.querySelector('meta[name="theme-color"]')).toBeNull();
      expect(statusBar.content).toBe("black-translucent");

      // Scrolling past the immersive threshold restores the scrolled light header color.
      act(() => {
        mockScrollY = 200;
        window.dispatchEvent(new Event("scroll"));
      });
      expect(document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.content).toBe("#ffffff");

      // Scrolling back to top returns to full-bleed immersive mode.
      act(() => {
        mockScrollY = 0;
        window.dispatchEvent(new Event("scroll"));
      });
      expect(document.querySelector('meta[name="theme-color"]')).toBeNull();

      // Navigating to a standard light page sets pure white theme-color.
      act(() => container.querySelector<HTMLAnchorElement>('.lux-sidebar a[href="/libraries"]')?.click());
      expect(document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.content).toBe("#ffffff");

      // Navigating to the grouped-canvas account page matches --lux-canvas-grouped.
      act(() => container.querySelector<HTMLButtonElement>(".lux-user-button")?.click());
      expect(document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.content).toBe("#f2f2f7");
      expect(statusBar.content).toBe("black-translucent");
    } finally {
      if (originalScrollY) {
        Object.defineProperty(window, "scrollY", originalScrollY);
      } else {
        delete (window as { scrollY?: number }).scrollY;
      }
      document.querySelector('meta[name="theme-color"]')?.remove();
      statusBar.remove();
    }
  });
});
