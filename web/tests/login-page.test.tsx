// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App } from "../src/app/App";
import { LoginPage } from "../src/features/auth/LoginPage";
import { ApiError, api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { FakeWebSocket, installFakeWebSocket } from "./support/fake-websocket";

const libraryRouteChunk = vi.hoisted(() => {
  let resolve!: () => void;
  const loaded = new Promise<void>((done) => { resolve = done; });
  return { loaded, resolve, started: false, complete: false };
});

vi.mock("../src/features/library/LibrariesPage", async () => {
  libraryRouteChunk.started = true;
  await libraryRouteChunk.loaded;
  libraryRouteChunk.complete = true;
  return { LibrariesPage: () => <div data-testid="loaded-library-route">媒体库页面</div> };
});

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LoginPage session state", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.spyOn(api, "loginBackground").mockResolvedValue({ source: "STATIC", images: [] });
    // Mounting the shell opens the realtime channel; keep it in-process and deterministic.
    installFakeWebSocket();
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("does not flash the fixed poster wall while the selected background is loading", async () => {
    let resolveBackground!: (value: Awaited<ReturnType<typeof api.loginBackground>>) => void;
    vi.mocked(api.loginBackground).mockImplementation(
      () => new Promise((resolve) => { resolveBackground = resolve; }),
    );
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    expect(container.querySelector(".lux-auth-card-animated")).not.toBeNull();
    expect(container.querySelector(".lux-auth-poster-wall")).toBeNull();
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();

    await act(async () => {
      resolveBackground({
        source: "PLUGIN:org.lux.wikimedia-potd-background",
        contentKind: "SINGLE_IMAGE",
        sourceName: "Wikimedia Commons · Picture of the Day",
        items: [{ imageUrl: "https://thumb.wikimedia.org/potd.jpg", title: "今日图片" }],
      });
      await vi.waitFor(() => {
        expect(container.querySelector(".lux-auth-single-image")).not.toBeNull();
      });
    });
    expect(container.querySelector(".lux-auth-poster-wall")).toBeNull();
  });

  it("renders real recently added posters when the server provides them", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "RECENTLY_ADDED",
      images: [
        "/emby/Items/123/Images/Primary?tag=poster-one",
        "/emby/Items/456/Images/Primary?tag=poster-two",
      ],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelectorAll(".lux-auth-poster-waterfall img")).toHaveLength(2);
        expect(container.querySelectorAll(".lux-auth-poster-waterfall-column")).toHaveLength(5);
      });
    });
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-waterfall img")?.src)
      .toContain("/emby/Items/123/Images/Primary?tag=poster-one");
    expect(container.querySelector(".lux-auth-poster-wall")).toBeNull();
  });

  it("keeps all five poster columns rendered regardless of available width", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "RECENTLY_ADDED",
      images: Array.from({ length: 8 }, (_, index) => `/poster-${index + 1}.jpg`),
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelectorAll(".lux-auth-poster-waterfall-column")).toHaveLength(5);
      });
    });
    expect(container.querySelectorAll(".lux-auth-poster-waterfall-column")).toHaveLength(5);
    expect(container.querySelector<HTMLDivElement>(".lux-auth-poster-waterfall")?.style.getPropertyValue(
      "--lux-auth-poster-column-width",
    )).toBe("26%");
  });

  it("renders plugin poster feeds inside the existing waterfall and exposes TMDb credits", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "PLUGIN:org.lux.tmdb-trending-background",
      contentKind: "POSTER_FEED",
      sourceName: "TMDb 日榜横幅",
      copyrightNotice: "TMDb 图片来源",
      items: [
        { imageUrl: "https://image.tmdb.org/t/p/w500/one.jpg", title: "电影一" },
        { imageUrl: "https://image.tmdb.org/t/p/w500/two.jpg", title: "剧集二" },
      ],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelectorAll(".lux-auth-poster-waterfall img")).toHaveLength(2);
      });
    });
    expect(container.querySelectorAll(".lux-auth-poster-waterfall-column")).toHaveLength(5);
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-waterfall img")?.src)
      .toContain("https://image.tmdb.org/t/p/w500/one.jpg");
    expect(container.querySelector<HTMLDetailsElement>(".lux-auth-credits")?.textContent)
      .toContain("TMDB");
    expect(container.querySelector<HTMLImageElement>(".lux-auth-tmdb-mark")?.src)
      .toBe("https://www.themoviedb.org/assets/2/v4/logos/v2/blue_long_2-9665a76b1ae401a510ec1e0ca40ddcb3b0cfe45f1d51b77a308fea0845885648.svg");
    expect(container.textContent).not.toContain("TMDb 图片来源");
  });

  it("renders a single plugin poster over a blurred backdrop without using the feed or hero layout", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "PLUGIN:org.lux.tmdb-trending-background",
      contentKind: "SINGLE_POSTER",
      sourceName: "TMDb 日榜横幅",
      items: [{ imageUrl: "https://image.tmdb.org/t/p/w500/trending.jpg", title: "日榜电影" }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector<HTMLImageElement>(".lux-auth-single-poster")?.src)
          .toContain("https://image.tmdb.org/t/p/w500/trending.jpg");
      });
    });
    expect(container.querySelector<HTMLImageElement>(".lux-auth-single-poster-backdrop")?.src)
      .toContain("https://image.tmdb.org/t/p/w500/trending.jpg");
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();
    expect(container.querySelector(".lux-auth-hero-image")).toBeNull();
    expect(container.querySelector(".lux-auth-visual-fade")).toBeNull();
    expect(container.querySelector<HTMLDetailsElement>(".lux-auth-credits")?.textContent)
      .toContain("TMDB");

    await act(async () => {
      container.querySelector<HTMLImageElement>(".lux-auth-single-poster")
        ?.dispatchEvent(new Event("error"));
    });
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.src)
      .toContain("/lux-poster-wall.jpg");
    expect(container.querySelector(".lux-auth-single-poster")).toBeNull();
    expect(container.querySelector(".lux-auth-single-poster-backdrop")).toBeNull();
  });

  it("renders a single image filling the visual column with clickable work and license attribution", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "PLUGIN:org.lux.wikimedia-potd-background",
      contentKind: "SINGLE_IMAGE",
      sourceName: "Wikimedia Commons · Picture of the Day",
      items: [{
        imageUrl: "https://thumb.wikimedia.org/potd.jpg",
        title: "Violet-backed starling",
        copyrightNotice: "By Charles J. Sharp · CC BY-SA 4.0",
        attributionUrl: "https://commons.wikimedia.org/wiki/File:Potd.jpg",
        licenseUrl: "https://creativecommons.org/licenses/by-sa/4.0/",
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector<HTMLImageElement>(".lux-auth-single-image")?.src)
          .toContain("https://thumb.wikimedia.org/potd.jpg");
      });
    });
    const visual = container.querySelector(".lux-auth-visual");
    expect(visual?.contains(container.querySelector(".lux-auth-single-image"))).toBe(true);
    expect(visual?.contains(container.querySelector(".lux-auth-background-credit"))).toBe(true);
    const links = container.querySelectorAll<HTMLAnchorElement>(".lux-auth-background-credit a");
    expect([...links].map((link) => link.href)).toEqual([
      "https://commons.wikimedia.org/wiki/File:Potd.jpg",
      "https://creativecommons.org/licenses/by-sa/4.0/",
    ]);
    expect([...links].every((link) => link.target === "_blank" && link.rel.includes("noreferrer")))
      .toBe(true);
    expect(container.querySelector(".lux-auth-visual-fade")).toBeNull();
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();
    expect(container.querySelector(".lux-auth-hero-image")).toBeNull();

    await act(async () => {
      container.querySelector<HTMLImageElement>(".lux-auth-single-image")
        ?.dispatchEvent(new Event("error"));
    });
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.src)
      .toContain("/lux-poster-wall.jpg");
    expect(container.querySelector(".lux-auth-single-image")).toBeNull();
  });

  it("renders plugin hero images with source attribution and falls back after an image error", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "PLUGIN:org.lux.bing-daily-background",
      contentKind: "HERO_IMAGE",
      sourceName: "Bing 每日图片",
      copyrightNotice: "摄影者与版权信息",
      items: [{
        imageUrl: "https://www.bing.com/th?id=OHR.FlamingosNamibia_ZH-CN3639748956_1920x1080.jpg",
        title: "今日主题",
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector<HTMLImageElement>(".lux-auth-hero-image")?.src)
          .toContain("https://www.bing.com/th?id=OHR.FlamingosNamibia_ZH-CN3639748956_1920x1080.jpg");
      });
    });
    expect(container.textContent).toContain("摄影者与版权信息");
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();

    await act(async () => {
      container.querySelector<HTMLImageElement>(".lux-auth-hero-image")
        ?.dispatchEvent(new Event("error"));
    });
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.getAttribute("src"))
      .toBe("/lux-poster-wall.jpg");
    expect(container.querySelector(".lux-auth-hero-image")).toBeNull();
  });

  it("falls back to the fixed wall when a plugin poster fails to load", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "PLUGIN:org.lux.tmdb-trending-background",
      contentKind: "POSTER_FEED",
      sourceName: "TMDb 日榜横幅",
      items: [{ imageUrl: "https://image.tmdb.org/t/p/w500/broken.jpg", title: "失效海报" }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });
    let poster: HTMLImageElement | null = null;
    await act(async () => {
      await vi.waitFor(() => {
        poster = container.querySelector<HTMLImageElement>(".lux-auth-poster-waterfall img");
        expect(poster?.src).toContain("https://image.tmdb.org/t/p/w500/broken.jpg");
      });
    });

    await act(async () => {
      poster?.dispatchEvent(new Event("error"));
    });
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.getAttribute("src"))
      .toBe("/lux-poster-wall.jpg");
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();
  });

  it("falls back to the fixed wall when a plugin feed is empty", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "PLUGIN:org.lux.tmdb-trending-background",
      contentKind: "POSTER_FEED",
      sourceName: "TMDb 日榜横幅",
      items: [],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.getAttribute("src"))
          .toBe("/lux-poster-wall.jpg");
      });
    });
  });

  it("keeps the fixed poster wall when the background request fails", async () => {
    vi.mocked(api.loginBackground).mockRejectedValue(new Error("background unavailable"));
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.getAttribute("src"))
          .toBe("/lux-poster-wall.jpg");
      });
    });
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();
  });

  it("renders standard credential autofill metadata", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    const form = container.querySelector<HTMLFormElement>("form.lux-auth-form");
    const username = container.querySelector<HTMLInputElement>("#username");
    const password = container.querySelector<HTMLInputElement>("#password");

    expect(form?.getAttribute("autocomplete")).toBe("on");
    expect(username?.getAttribute("name")).toBe("username");
    expect(username?.getAttribute("autocomplete")).toBe("username");
    expect(password?.getAttribute("name")).toBe("password");
    expect(password?.getAttribute("autocomplete")).toBe("current-password");
  });

  it("stores the authenticated user under the session shape used by routes", async () => {
    const user = {
      id: "user-1",
      usernameNormalized: "admin",
      canManageServer: true,
    };
    vi.spyOn(api, "login").mockResolvedValue(user);
    vi.spyOn(api, "me").mockResolvedValue({ user, serverName: "客厅 Lux" });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    const username = container.querySelector<HTMLInputElement>("input[autocomplete='username']");
    const password = container.querySelector<HTMLInputElement>("input[autocomplete='current-password']");
    const setInputValue = (input: HTMLInputElement, value: string) => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      setter?.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    };

    act(() => {
      setInputValue(username!, "admin");
      setInputValue(password!, "password");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button[type='submit']")?.click();
      await vi.waitFor(() => expect(api.login).toHaveBeenCalledWith("admin", "password"));
      await vi.waitFor(() => expect(api.me).toHaveBeenCalledTimes(1));
    });

    expect(queryClient.getQueryData(queryKeys.me)).toEqual({ user, serverName: "客厅 Lux" });
  });

  it("renders the authenticated home page immediately after login", async () => {
    const user = {
      id: "user-1",
      usernameNormalized: "admin",
      canManageServer: true,
    };
    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    let meCalls = 0;
    vi.spyOn(api, "me").mockImplementation(async () => {
      meCalls += 1;
      if (meCalls === 1) throw new ApiError("需要登录", { status: 401 });
      return { user, serverName: "客厅 Lux" };
    });
    vi.spyOn(api, "login").mockResolvedValue(user);
    vi.spyOn(api, "home").mockResolvedValue({ libraries: [], recommended: [], continueWatching: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/login"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await vi.waitFor(() => expect(container.querySelector("input[autocomplete='username']")).not.toBeNull());
    const username = container.querySelector<HTMLInputElement>("input[autocomplete='username']");
    const password = container.querySelector<HTMLInputElement>("input[autocomplete='current-password']");
    const setInputValue = (input: HTMLInputElement, value: string) => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      setter?.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    };

    act(() => {
      setInputValue(username!, "admin");
      setInputValue(password!, "password");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button[type='submit']")?.click();
      await vi.waitFor(() => expect(api.login).toHaveBeenCalledWith("admin", "password"));
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-home")).not.toBeNull());
    });
    expect(api.me).toHaveBeenCalledTimes(2);
    expect(queryClient.getQueryData(queryKeys.me)).toEqual({ user, serverName: "客厅 Lux" });
  });

  it("keeps the authenticated shell visible while a lazy route chunk is loading", async () => {
    const user = { id: "user-1", usernameNormalized: "admin", canManageServer: true };
    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    vi.spyOn(api, "me").mockResolvedValue({ user, serverName: "客厅 Lux" });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/libraries"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-route-skeleton"), container.innerHTML).not.toBeNull());
    });

    expect(container.querySelector(".lux-header")).not.toBeNull();
    expect(container.querySelector(".lux-desktop-nav")).not.toBeNull();
    expect(container.querySelector(".lux-state-screen")).toBeNull();
    expect(libraryRouteChunk.started).toBe(true);

    await act(async () => libraryRouteChunk.resolve());
    await act(async () => {
      await vi.waitFor(() => expect(libraryRouteChunk.complete).toBe(true));
      await vi.waitFor(() => expect(container.querySelector("[data-testid=loaded-library-route]")).not.toBeNull());
    });
  });

  it("returns to the login page when a 401 arrives while the shell is already mounted", async () => {
    const user = { id: "user-1", usernameNormalized: "admin", canManageServer: false };
    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    let meCalls = 0;
    vi.spyOn(api, "me").mockImplementation(async () => {
      meCalls += 1;
      if (meCalls === 1) return { user, serverName: "客厅 Lux" };
      throw new ApiError("需要登录", { status: 401 });
    });
    vi.spyOn(api, "homeCarousel").mockResolvedValue({ recommended: [] });
    vi.spyOn(api, "homeLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({ items: [], total: 0 });
    vi.spyOn(api, "homeLibrariesLatest").mockResolvedValue({ libraries: [] });
    // The realtime channel is not what this test exercises; keep it on the polling fallback.
    vi.stubGlobal("WebSocket", undefined);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => expect(container.querySelector(".lux-home"), container.innerHTML).not.toBeNull());

    // This is exactly what the realtime client does on a 1008 close (ADR-054 D11).
    await act(async () => { await queryClient.invalidateQueries({ queryKey: queryKeys.me }); });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector("input[autocomplete='username']"), container.innerHTML).not.toBeNull();
      });
    });
    expect(container.querySelector(".lux-home")).toBeNull();
  });

  it("drops the previous account's pages when /auth/me answers 401 without a realtime close", async () => {
    const userA = { id: "user-a", usernameNormalized: "a", canManageServer: false };
    const userB = { id: "user-b", usernameNormalized: "b", canManageServer: false };
    let signedInAs: "a" | "b" = "a";
    let revoked = false;
    const unauthorized = () => new ApiError("需要登录", { status: 401 });

    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    vi.spyOn(api, "me").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { user: signedInAs === "a" ? userA : userB, serverName: "客厅 Lux" };
    });
    vi.spyOn(api, "login").mockImplementation(async () => {
      revoked = false;
      signedInAs = "b";
      return userB;
    });
    vi.spyOn(api, "homeCarousel").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { recommended: [] };
    });
    vi.spyOn(api, "homeLibraries").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { libraries: [] };
    });
    vi.spyOn(api, "homeLibrariesLatest").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { libraries: [] };
    });
    vi.spyOn(api, "homeContinueWatching").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return {
        items: [{
          id: signedInAs === "a" ? "resume-a" : "resume-b",
          title: signedInAs === "a" ? "A 的继续观看" : "B 的继续观看",
          itemType: "MOVIE",
          runtimeTicks: 3_600_000_000,
          userData: { positionTicks: 1_800_000_000 },
        }],
        total: 1,
      };
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 60_000, refetchOnWindowFocus: false } },
    });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent, container.innerHTML).toContain("A 的继续观看"));
    });

    // Pages the previous account visited, cached under keys without a user dimension.
    queryClient.setQueryData(queryKeys.favorites, { items: ["A 的收藏"] });
    queryClient.setQueryData(queryKeys.watchHistory, { items: ["A 的历史"] });

    // No realtime close: this is refetchOnReconnect, or the explicit `me` invalidation the admin
    // pages perform, finding out that the session was revoked while the tab was away.
    revoked = true;
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: queryKeys.me });
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector("input[autocomplete='username']"), container.innerHTML).not.toBeNull();
      });
    });
    expect(queryClient.getQueryData(queryKeys.favorites)).toBeUndefined();
    expect(queryClient.getQueryData(queryKeys.watchHistory)).toBeUndefined();
    // Server state that predates the session must survive, or the app would flash "正在启动 Lux".
    expect(queryClient.getQueryData(queryKeys.setup)).toBeDefined();

    const setInputValue = (input: HTMLInputElement, value: string) => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      setter?.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    };
    act(() => {
      setInputValue(container.querySelector<HTMLInputElement>("input[autocomplete='username']")!, "b");
      setInputValue(container.querySelector<HTMLInputElement>("input[autocomplete='current-password']")!, "password");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button[type='submit']")?.click();
      await vi.waitFor(() => expect(api.login).toHaveBeenCalledWith("b", "password"));
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent, container.innerHTML).toContain("B 的继续观看"));
    });
    expect(container.textContent).not.toContain("A 的继续观看");
  });

  it("drops the previous account's data when the realtime session is revoked", async () => {
    const userA = { id: "user-a", usernameNormalized: "a", canManageServer: false };
    const userB = { id: "user-b", usernameNormalized: "b", canManageServer: false };
    let signedInAs: "a" | "b" = "a";
    // Mirrors the server: after the 1008 close every request fails until a new login.
    let revoked = false;
    const unauthorized = () => new ApiError("需要登录", { status: 401 });

    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    vi.spyOn(api, "me").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { user: signedInAs === "a" ? userA : userB, serverName: "客厅 Lux" };
    });
    vi.spyOn(api, "login").mockImplementation(async () => {
      revoked = false;
      signedInAs = "b";
      return userB;
    });
    vi.spyOn(api, "homeCarousel").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { recommended: [] };
    });
    vi.spyOn(api, "homeLibraries").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { libraries: [] };
    });
    vi.spyOn(api, "homeLibrariesLatest").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return { libraries: [] };
    });
    vi.spyOn(api, "homeContinueWatching").mockImplementation(async () => {
      if (revoked) throw unauthorized();
      return {
        items: [{
          id: signedInAs === "a" ? "resume-a" : "resume-b",
          title: signedInAs === "a" ? "A 的继续观看" : "B 的继续观看",
          itemType: "MOVIE",
          runtimeTicks: 3_600_000_000,
          userData: { positionTicks: 1_800_000_000 },
        }],
        total: 1,
      };
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    // Same cache policy as main.tsx: entries stay fresh for 60s and a focus does not refetch,
    // so nothing below can rely on staleness to hide the previous account's data.
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 60_000, refetchOnWindowFocus: false } },
    });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent, container.innerHTML).toContain("A 的继续观看"));
    });
    act(() => FakeWebSocket.last()?.ready());

    // The server revokes the session and closes the realtime connection with 1008.
    revoked = true;
    act(() => FakeWebSocket.last()?.serverClose(1008));

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.querySelector("input[autocomplete='username']"), container.innerHTML).not.toBeNull();
      });
    });
    expect(queryClient.getQueryData(queryKeys.homeContinueWatching)).toBeUndefined();
    expect(queryClient.getQueryData(queryKeys.favorites)).toBeUndefined();
    // The session query survives on purpose so its observer can report the 401.
    expect(queryClient.getQueryState(queryKeys.me)?.error).toBeInstanceOf(ApiError);

    const setInputValue = (input: HTMLInputElement, value: string) => {
      const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      setter?.call(input, value);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    };
    act(() => {
      setInputValue(container.querySelector<HTMLInputElement>("input[autocomplete='username']")!, "b");
      setInputValue(container.querySelector<HTMLInputElement>("input[autocomplete='current-password']")!, "password");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button[type='submit']")?.click();
      await vi.waitFor(() => expect(api.login).toHaveBeenCalledWith("b", "password"));
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent, container.innerHTML).toContain("B 的继续观看"));
    });
    expect(container.textContent).not.toContain("A 的继续观看");
  });

  it("keeps the authenticated shell mounted when a background setup or me refetch hits a transient 502", async () => {
    const userA = { id: "user-a", usernameNormalized: "a", canManageServer: false };
    let failTransient = false;

    vi.spyOn(api, "setupStatus").mockImplementation(async () => {
      if (failTransient) throw new ApiError("网关错误", { status: 502 });
      return { initialized: true };
    });
    vi.spyOn(api, "me").mockImplementation(async () => {
      if (failTransient) throw new ApiError("网关错误", { status: 502 });
      return { user: userA, serverName: "客厅 Lux" };
    });
    vi.spyOn(api, "homeCarousel").mockResolvedValue({ recommended: [] });
    vi.spyOn(api, "homeLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "homeLibrariesLatest").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({
      items: [{
        id: "resume-a",
        title: "A 的继续观看",
        itemType: "MOVIE",
        runtimeTicks: 3_600_000_000,
        userData: { positionTicks: 1_800_000_000 },
      }],
      total: 1,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false, staleTime: 60_000, refetchOnWindowFocus: false } },
    });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("A 的继续观看"));
    });

    failTransient = true;
    await act(async () => {
      await queryClient.invalidateQueries({ queryKey: queryKeys.setup });
      await queryClient.invalidateQueries({ queryKey: queryKeys.me });
    });

    expect(container.textContent).toContain("A 的继续观看");
    expect(container.textContent).not.toContain("暂时无法连接服务器");
  });

  it("scopes ErrorScreen retry invalidation to setup and me queries only", async () => {
    vi.spyOn(api, "setupStatus").mockRejectedValueOnce(new ApiError("服务启动中", { status: 503 }));
    vi.spyOn(api, "me").mockRejectedValue(new ApiError("需要登录", { status: 401 }));

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    queryClient.setQueryData(["unrelated-cache-entry"], { keep: true });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("暂时无法连接服务器"));
    });

    vi.mocked(api.setupStatus).mockImplementation(() => new Promise(() => undefined));
    const retryButton = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((button) => button.textContent?.trim() === "重试");
    expect(retryButton).toBeTruthy();

    await act(async () => retryButton?.click());

    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.setup });
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.me });
    expect(invalidateSpy).not.toHaveBeenCalledWith();
    expect(queryClient.getQueryState(["unrelated-cache-entry"])?.isInvalidated).toBe(false);
  });

  it("hides only the failed poster tile in a multi-poster waterfall and falls back only when all posters fail", async () => {
    vi.mocked(api.loginBackground).mockResolvedValue({
      source: "RECENTLY_ADDED",
      images: [
        "/emby/Items/1/Images/Primary?tag=ok-1",
        "/emby/Items/2/Images/Primary?tag=broken",
        "/emby/Items/3/Images/Primary?tag=ok-3",
      ],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => {
      expect(container.querySelectorAll(".lux-auth-poster-waterfall img")).toHaveLength(3);
    });

    // Break only the second image; the remaining two posters must stay in the waterfall.
    const brokenImg = [...container.querySelectorAll<HTMLImageElement>(".lux-auth-poster-waterfall img")]
      .find((img) => img.src.includes("tag=broken"));
    expect(brokenImg).toBeTruthy();
    await act(async () => {
      brokenImg?.dispatchEvent(new Event("error"));
    });

    const surviving = [...container.querySelectorAll<HTMLImageElement>(".lux-auth-poster-waterfall img")];
    expect(surviving).toHaveLength(2);
    expect(surviving.map((img) => img.getAttribute("src"))).toEqual([
      "/emby/Items/1/Images/Primary?tag=ok-1",
      "/emby/Items/3/Images/Primary?tag=ok-3",
    ]);
    expect(container.querySelector(".lux-auth-poster-wall")).toBeNull();

    // If all remaining posters also fail, fall back cleanly to the static poster wall.
    for (const img of surviving) {
      await act(async () => {
        img.dispatchEvent(new Event("error"));
      });
    }
    expect(container.querySelector(".lux-auth-poster-waterfall")).toBeNull();
    expect(container.querySelector<HTMLImageElement>(".lux-auth-poster-wall")?.getAttribute("src"))
      .toBe("/lux-poster-wall.jpg");
  });

  it("ignores duplicate form submit events while login is already pending and allows retry after error", async () => {
    let rejectFirstLogin!: (reason: Error) => void;
    const loginSpy = vi.spyOn(api, "login")
      .mockImplementationOnce(
        () => new Promise((_, reject) => { rejectFirstLogin = reject; }),
      )
      .mockResolvedValueOnce({ id: "user-1", usernameNormalized: "admin" });
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "user-1", usernameNormalized: "admin" },
      serverName: "Lux",
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    const username = container.querySelector<HTMLInputElement>("input[autocomplete='username']")!;
    const password = container.querySelector<HTMLInputElement>("input[autocomplete='current-password']")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    act(() => {
      setter?.call(username, "admin");
      username.dispatchEvent(new Event("input", { bubbles: true }));
      setter?.call(password, "secret");
      password.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const form = container.querySelector<HTMLFormElement>("form.lux-auth-form")!;
    // Rapid same-tick double submit AND post-render pending submit must only fire once.
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await Promise.resolve();
    });
    expect(loginSpy).toHaveBeenCalledTimes(1);

    await vi.waitFor(() => {
      expect(container.querySelector<HTMLButtonElement>("button[type='submit']")?.disabled).toBe(true);
    });
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await Promise.resolve();
    });
    expect(loginSpy).toHaveBeenCalledTimes(1);

    // After failure settles, retrying submit succeeds.
    await act(async () => {
      rejectFirstLogin(new Error("用户名或密码错误"));
      await Promise.resolve();
    });
    await vi.waitFor(() => {
      expect(container.querySelector('[role="alert"]')?.textContent).toContain("用户名或密码错误");
    });

    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
      await vi.waitFor(() => expect(loginSpy).toHaveBeenCalledTimes(2));
    });
  });
});
