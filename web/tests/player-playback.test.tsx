// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { PlayerPage } from "../src/features/player/PlayerPage";
import { episodeNavigationFor } from "../src/features/player/player-page-helpers";
import { api } from "../src/lib/api/client";
import { chooseLuxOptionByValue, luxCombobox, luxSelectValue } from "./lux-select-helpers";
import { queryKeys } from "../src/lib/api/query-keys";
import { mockPlaybackBootstrap } from "./player-test-helpers";
import { trackMenuButton } from "./player-test-helpers";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function dispatchPointer(
  target: Element,
  type: "pointerdown" | "pointermove" | "pointerup" | "pointercancel",
  options: { pointerId: number; pointerType: string; clientX: number; clientY: number },
) {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperties(event, {
    pointerId: { value: options.pointerId },
    pointerType: { value: options.pointerType },
    clientX: { value: options.clientX },
    clientY: { value: options.clientY },
  });
  target.dispatchEvent(event);
}

function CurrentPath() {
  return <output data-testid="current-path">{useLocation().pathname}</output>;
}

function RouteStateProbe() {
  const location = useLocation();
  return <output data-testid="route-state">{location.state ? "present" : "cleared"}</output>;
}

describe("PlayerPage playback synchronization", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;
  let mediaSessionDescriptor: PropertyDescriptor | undefined;

  beforeEach(() => {
    window.localStorage.clear();
    mockPlaybackBootstrap();
    vi.spyOn(api, "progress").mockResolvedValue(undefined);
    vi.spyOn(api, "createWebPlaybackSession").mockImplementation(async (_itemId, sourceId) => ({
      sessionId: `web-${sourceId}`,
      playSessionId: `lux-web:web-${sourceId}`,
      sourceId,
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: `/api/v1/playback/sessions/web-${sourceId}/direct?expires=1900000000&signature=test`,
      },
    }));
    vi.spyOn(api, "webPlaybackEvent").mockResolvedValue({ accepted: true, duplicate: false, stale: false });
    vi.spyOn(api, "stopWebPlaybackSession").mockResolvedValue(undefined);
    vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => undefined);
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => undefined);
    vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
  });

  afterEach(() => {
    vi.useRealTimers();
    if (root) act(() => root?.unmount());
    container?.remove();
    if (mediaSessionDescriptor) Object.defineProperty(navigator, "mediaSession", mediaSessionDescriptor);
    else delete (navigator as Navigator & { mediaSession?: unknown }).mediaSession;
    mediaSessionDescriptor = undefined;
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("only exposes adjacent playable episodes in the same navigation list", () => {
    const episodes = [
      { id: "episode-1", itemType: "EPISODE", mediaSources: [{ id: "source-1" }], indexNumber: 1 },
      { id: "episode-unplayable", itemType: "EPISODE", mediaSources: [], indexNumber: 2 },
      { id: "episode-2", itemType: "EPISODE", mediaSources: [{ id: "source-2" }], indexNumber: 3 },
      { id: "movie-1", itemType: "MOVIE", mediaSources: [{ id: "movie-source" }] },
      { id: "episode-3", itemType: "EPISODE", mediaSources: [{ id: "source-3" }], indexNumber: 4 },
    ];

    expect(episodeNavigationFor(episodes, "episode-2")).toEqual({
      previousEpisodeId: "episode-1",
      nextEpisodeId: "episode-3",
    });
    expect(episodeNavigationFor(episodes, "episode-1").previousEpisodeId).toBeNull();
    expect(episodeNavigationFor(episodes, "episode-3").nextEpisodeId).toBeNull();
  });

  it("navigates from an episode to its adjacent episode", async () => {
    const episodes = {
      "episode-1": { id: "episode-1", title: "第一集", itemType: "EPISODE" as const, seriesId: "series-1", parentId: "season-1", indexNumber: 1, mediaSources: [{ id: "source-1", isDefault: true }] },
      "episode-2": { id: "episode-2", title: "第二集", itemType: "EPISODE" as const, seriesId: "series-1", parentId: "season-1", indexNumber: 2, mediaSources: [{ id: "source-2", isDefault: true }] },
      "episode-3": { id: "episode-3", title: "第三集", itemType: "EPISODE" as const, seriesId: "series-1", parentId: "season-1", indexNumber: 3, mediaSources: [{ id: "source-3", isDefault: true }] },
    };
    vi.spyOn(api, "item").mockImplementation(async (itemId) => episodes[itemId as keyof typeof episodes] ?? {
      id: itemId,
      title: "示例电影",
      itemType: "MOVIE",
      mediaSources: [{ id: "movie-source", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: Object.values(episodes) });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/episode-2"]}>
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><CurrentPath /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const previous = container.querySelector<HTMLButtonElement>('[aria-label="上一集"]');
    const next = container.querySelector<HTMLButtonElement>('[aria-label="下一集"]');
    expect(previous?.disabled).toBe(false);
    expect(next?.disabled).toBe(false);
    await act(async () => next?.click());
    expect(container.querySelector('[data-testid="current-path"]')?.textContent).toBe("/watch/episode-3");
    expect(api.item).toHaveBeenCalledWith("episode-3");

  });

  it("resumes the shared position and reports play, pause, and stop states", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-1",
      title: "示例电影",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-1", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 420_000_000,
      isPlayed: false,
      state: "PAUSED",
      isPaused: true,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video).not.toBeNull();
    expect(container.querySelector('[aria-label="上一集"]')).toBeNull();
    expect(container.querySelector('[aria-label="下一集"]')).toBeNull();
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 0 });

    await act(async () => video?.dispatchEvent(new Event("loadedmetadata")));
    expect(video?.currentTime).toBe(42);

    if (!video) throw new Error("video element was not rendered");
    video.currentTime = 48;
    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("pause")));
    await act(async () => video.dispatchEvent(new Event("ended")));
    await act(async () => window.dispatchEvent(new Event("pagehide")));

    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      1,
      "web-source-1",
      expect.objectContaining({
        sequence: 1,
        positionTicks: 480_000_000,
        durationTicks: 1_200_000_000,
        state: "PLAYING",
      }),
      false,
    );
    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      2,
      "web-source-1",
      expect.objectContaining({
        sequence: 2,
        positionTicks: 480_000_000,
        durationTicks: 1_200_000_000,
        state: "PAUSED",
      }),
      false,
    );
    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      3,
      "web-source-1",
      expect.objectContaining({
        sequence: 3,
        positionTicks: 480_000_000,
        durationTicks: 1_200_000_000,
        state: "STOPPED",
      }),
      false,
    );
    // `ended` already tore down and cleared the active session, so a subsequent `pagehide`
    // must not send a duplicate STOPPED event to the dead session.
    expect(api.webPlaybackEvent).toHaveBeenCalledTimes(3);
    expect(invalidateQueries).toHaveBeenCalledWith({ queryKey: queryKeys.home });
  });

  it("reports stopped when the player route is unmounted", async () => {
    let releaseStopped: (() => void) | undefined;
    const stoppedRequest = new Promise<{ accepted: boolean; duplicate: boolean; stale: boolean }>((resolve) => {
      releaseStopped = () => resolve({ accepted: true, duplicate: false, stale: false });
    });
    vi.mocked(api.webPlaybackEvent).mockImplementation(async (_sessionId, input) => {
      if (input.state === "STOPPED") return stoppedRequest;
      return { accepted: true, duplicate: false, stale: false };
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-2",
      title: "离开播放器测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-2", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    vi.spyOn(queryClient, "invalidateQueries").mockImplementation(() => new Promise(() => undefined));

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-2"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 30 });

    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => {
      root?.unmount();
      root = undefined;
    });

    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-source-2", false);

    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      1,
      "web-source-2",
      expect.objectContaining({
        sequence: 1,
        positionTicks: 300_000_000,
        state: "PLAYING",
      }),
      false,
    );
    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      2,
      "web-source-2",
      expect.objectContaining({
        sequence: 2,
        positionTicks: 300_000_000,
        state: "STOPPED",
      }),
      false,
    );
    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-source-2", false);
    releaseStopped?.();
  });

  it("uses the Emby proxy URL for path STRM and falls back to signed Lux direct play", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-proxy",
      title: "路径代理测试",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-proxy",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "/CloudNAS/115-122/media-AV/episode.mp4",
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValueOnce({
      sessionId: "web-source-proxy",
      playSessionId: "lux-web:web-source-proxy",
      sourceId: "source-proxy",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-source-proxy/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/movie-proxy/stream?MediaSourceId=source-proxy",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-proxy"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video?.getAttribute("src")).toBe("/Videos/movie-proxy/stream?MediaSourceId=source-proxy");
    expect(video?.getAttribute("crossorigin")).toBeNull();
    await act(async () => video?.dispatchEvent(new Event("error")));
    expect(video?.getAttribute("src"))
      .toBe("/api/v1/playback/sessions/web-source-proxy/direct?expires=1900000000&signature=test");
  });

  it("uses the original remote HTTP(S) STRM URL without a Lux media fallback", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-remote-strm",
      title: "远程直连测试",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-remote-strm",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/302?pickcode=fixture",
        container: "mp4",
        streams: [{ index: 0, type: "VIDEO", codec: "h264" }],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-remote-strm"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video?.getAttribute("src"))
      .toBe("https://media.example.test/302?pickcode=fixture");
    expect(video?.getAttribute("crossorigin")).toBeNull();

    await act(async () => video?.dispatchEvent(new Event("error")));
    expect(video?.getAttribute("src"))
      .toBe("https://media.example.test/302?pickcode=fixture");
    expect(api.createWebPlaybackSession).toHaveBeenCalledTimes(1);
  });

  it("toggles only the local danmu visibility control without playback requests", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-danmu-toggle",
      title: "弹幕开关测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-danmu-toggle", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-danmu-toggle"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const toggle = container.querySelector<HTMLButtonElement>('[aria-label="隐藏弹幕"]');
    if (!toggle) throw new Error("danmu visibility control was not rendered");
    const sessionCallsBeforeToggle = vi.mocked(api.createWebPlaybackSession).mock.calls.length;
    const eventCallsBeforeToggle = vi.mocked(api.webPlaybackEvent).mock.calls.length;

    await act(async () => toggle.click());

    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    expect(toggle.getAttribute("aria-label")).toBe("显示弹幕");
    expect(vi.mocked(api.createWebPlaybackSession)).toHaveBeenCalledTimes(sessionCallsBeforeToggle);
    expect(vi.mocked(api.webPlaybackEvent)).toHaveBeenCalledTimes(eventCallsBeforeToggle);
    expect(container.querySelector("input[placeholder*='弹幕']")).toBeNull();
    expect(container.textContent).not.toContain("热力图");
  });

  it("opens the keyboard shortcut help with ? (no control-bar button) and closes it with Escape", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-shortcut-help",
      title: "快捷键帮助测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-shortcut-help", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-shortcut-help"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-player-shortcut-help")).toBeNull();
    expect(container.querySelector('[aria-label="键盘快捷键"]')).toBeNull();
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "?", bubbles: true }));
    });

    const dialog = container.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog).not.toBeNull();
    expect(dialog?.getAttribute("aria-modal")).toBe("true");
    expect(container.querySelector("#lux-player-shortcut-help-title")?.textContent).toBe("键盘快捷键");
    expect(dialog?.textContent).toContain("后退 10 秒");
    expect(dialog?.textContent).toContain("Esc");
    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });

    expect(container.querySelector(".lux-player-shortcut-help")).toBeNull();
  });

  it("closes the settings panel on a pointer press outside it but not inside it", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-settings-outside",
      title: "设置外部点击测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-settings-outside", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-settings-outside"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const settings = container.querySelector<HTMLButtonElement>('button[aria-label="播放器设置"]');
    if (!settings) throw new Error("settings control was not rendered");
    await act(async () => settings.click());
    expect(container.querySelector(".lux-player-settings-drawer")).not.toBeNull();

    await act(async () => {
      container?.querySelector(".lux-player-settings-drawer")?.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));
    });
    expect(container.querySelector(".lux-player-settings-drawer")).not.toBeNull();

    await act(async () => {
      document.body.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true }));
    });
    expect(container.querySelector(".lux-player-settings-drawer")).toBeNull();
  });

  async function renderSimplePlayer(id: string) {
    vi.spyOn(api, "item").mockResolvedValue({
      id,
      title: "抽屉测试",
      itemType: "MOVIE",
      mediaSources: [{ id: `source-${id}`, isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={[`/watch/${id}`]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    return container;
  }

  it("opens playback information as the settings drawer's info tab with the I key", async () => {
    const host = await renderSimplePlayer("movie-info-key");
    expect(host.querySelector(".lux-player-settings-drawer")).toBeNull();

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "i", bubbles: true }));
    });
    const drawer = host.querySelector(".lux-player-settings-drawer");
    expect(drawer).not.toBeNull();
    const selected = host.querySelector('[role="tab"][aria-selected="true"]');
    expect(selected?.textContent?.trim()).toBe("播放信息");
    expect(host.querySelector('[aria-label="复制播放信息"]')).not.toBeNull();

    await act(async () => {
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "i", bubbles: true }));
    });
    expect(host.querySelector(".lux-player-settings-drawer")).toBeNull();
  });

  it("breathes the centre mark until the media element has data", async () => {
    const host = await renderSimplePlayer("movie-center-loading");
    const control = () => host.querySelector<HTMLButtonElement>(".lux-player-center-control");
    if (!control()) throw new Error("centre control was not rendered");
    expect(control()?.classList.contains("is-loading")).toBe(true);
    expect(control()?.getAttribute("aria-label")).toBe("加载中");

    const video = host.querySelector<HTMLVideoElement>("video");
    await act(async () => video?.dispatchEvent(new Event("loadedmetadata")));
    expect(control()?.classList.contains("is-loading")).toBe(false);
    expect(control()?.getAttribute("aria-label")).toBe("播放");

    await act(async () => video?.dispatchEvent(new Event("waiting")));
    expect(control()?.classList.contains("is-loading")).toBe(true);
    await act(async () => video?.dispatchEvent(new Event("playing")));
    expect(control()?.classList.contains("is-loading")).toBe(false);
  });

  it("keeps presentation settings local without rebuilding the playback session", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-presentation",
      title: "画面设置测试",
      itemType: "MOVIE",
      mediaSources: [
        { id: "source-presentation-1", isDefault: true, qualityLabel: "1080P" },
      ],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-presentation"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const settings = container.querySelector<HTMLButtonElement>('[aria-label="播放器设置"]');
    if (!settings) throw new Error("settings control was not rendered");
    await act(async () => settings.click());

    const tab = (name: string) => Array.from(container?.querySelectorAll<HTMLButtonElement>('[role="tab"]') ?? [])
      .find((candidate) => candidate.textContent?.trim() === name);
    const choice = (group: string, value: string) =>
      container?.querySelector<HTMLButtonElement>(`[role="radiogroup"][aria-label="${group}"] [data-value="${value}"]`);

    const loop = container.querySelector<HTMLButtonElement>('[role="switch"][aria-labelledby="lux-player-loop-label"]');
    const video = container.querySelector<HTMLVideoElement>("video");
    if (!loop || !video) throw new Error("presentation controls were not rendered");
    const sessionCallsBeforeSettings = vi.mocked(api.createWebPlaybackSession).mock.calls.length;
    const eventCallsBeforeSettings = vi.mocked(api.webPlaybackEvent).mock.calls.length;

    await act(async () => loop.click());
    expect(loop.getAttribute("aria-checked")).toBe("true");
    expect(video.loop).toBe(true);

    await act(async () => tab("长宽比")?.click());
    const aspect = choice("长宽比", "4:3");
    const flip = choice("画面翻转", "horizontal");
    if (!aspect || !flip) throw new Error("aspect and flip controls were not rendered");
    await act(async () => aspect.click());
    await act(async () => flip.click());

    expect(video.style.aspectRatio).toBe("4 / 3");
    expect(video.style.transform).toBe("translate(-50%, -50%) scaleX(-1)");
    expect(vi.mocked(api.createWebPlaybackSession)).toHaveBeenCalledTimes(sessionCallsBeforeSettings);
    expect(vi.mocked(api.webPlaybackEvent)).toHaveBeenCalledTimes(eventCallsBeforeSettings);

    const defaultAspect = choice("长宽比", "default");
    const normalFlip = choice("画面翻转", "normal");
    if (!defaultAspect || !normalFlip) throw new Error("default presentation controls were not rendered");
    await act(async () => defaultAspect.click());
    await act(async () => normalFlip.click());

    expect(video.style.aspectRatio).toBe("");
    expect(video.style.transform).toBe("");

    await act(async () => tab("长宽比")?.click());
    await act(async () => choice("长宽比", "fill")?.click());
    expect(video.style.objectFit).toBe("cover");
  });

  it("restarts locally at the end only while loop is enabled", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-loop",
      title: "循环播放测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-loop", isDefault: true, durationTicks: 120_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-loop"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const settings = container.querySelector<HTMLButtonElement>('[aria-label="播放器设置"]');
    const video = container.querySelector<HTMLVideoElement>("video");
    if (!settings || !video) throw new Error("loop test player was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 12 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 12 });
    await act(async () => settings.click());
    const loop = container.querySelector<HTMLButtonElement>('[role="switch"][aria-labelledby="lux-player-loop-label"]');
    if (!loop) throw new Error("loop control was not rendered");

    await act(async () => loop.click());
    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));

    expect(video.currentTime).toBe(0);
    expect(play).toHaveBeenCalledTimes(1);
    expect(api.stopWebPlaybackSession).not.toHaveBeenCalled();
    expect(vi.mocked(api.webPlaybackEvent).mock.calls.some(([, event]) => event.state === "STOPPED"))
      .toBe(false);

    video.currentTime = 12;
    await act(async () => loop.click());
    await act(async () => video.dispatchEvent(new Event("ended")));

    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-source-loop", false);
    expect(vi.mocked(api.webPlaybackEvent).mock.calls.some(([, event]) => event.state === "STOPPED"))
      .toBe(true);
  });

  it("renders only the current source chapters and skips an explicit intro range", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-chapters",
      title: "章节测试",
      itemType: "EPISODE",
      mediaSources: [
        {
          id: "source-chapters-1",
          isDefault: true,
          chapters: [
            { startPositionTicks: 0, name: "开场", markerType: "CHAPTER", chapterIndex: 0 },
            { startPositionTicks: 20_000_000, name: null, markerType: "INTRO_START", chapterIndex: 1 },
            { startPositionTicks: 60_000_000, name: null, markerType: "INTRO_END", chapterIndex: 2 },
            { startPositionTicks: 80_000_000, name: "片尾", markerType: "CREDITS_START", chapterIndex: 3 },
          ],
        },
        {
          id: "source-chapters-2",
          chapters: [{ startPositionTicks: 0, name: "另一版本", markerType: "CHAPTER", chapterIndex: 0 }],
        },
      ],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-chapters"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    const settings = container.querySelector<HTMLButtonElement>('[aria-label="播放器设置"]');
    if (!video || !settings) throw new Error("chapter player was not rendered");
    await act(async () => settings.click());
    Object.defineProperty(video, "duration", { configurable: true, value: 10 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 3 });
    await act(async () => video.dispatchEvent(new Event("durationchange")));
    await act(async () => video.dispatchEvent(new Event("timeupdate")));

    expect(container.querySelector("[aria-label='章节：片头开始']")).not.toBeNull();
    expect(container.querySelector("[data-marker-type='CREDITS_START']")).not.toBeNull();
    const skip = container.querySelector<HTMLButtonElement>("[aria-label='跳过片头']");
    if (!skip) throw new Error("intro skip control was not rendered");
    const sessionCallsBeforeSeek = vi.mocked(api.createWebPlaybackSession).mock.calls.length;
    await act(async () => skip.click());
    expect(video.currentTime).toBe(6);
    expect(vi.mocked(api.createWebPlaybackSession)).toHaveBeenCalledTimes(sessionCallsBeforeSeek);
    // Chapters belong to the played source only: the other version's marker never renders here.
    expect(container.querySelector("[aria-label='章节：另一版本']")).toBeNull();
  });

  it("selects and clears a current-source WebVTT track without replacing the playback session", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-captions",
      title: "字幕轨道测试",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source / 4k",
        isDefault: true,
        streams: [
          { index: 0, type: "VIDEO", codec: "h264" },
          { index: 2, type: "SUBTITLE", codec: "vtt", language: "zho", title: "简体中文", isExternal: true, isDefault: true },
          { index: 3, type: "SUBTITLE", codec: "srt", language: "eng", title: "English", isExternal: true },
        ],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-captions"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const settings = container.querySelector<HTMLButtonElement>('[aria-label="字幕"]');
    if (!settings) throw new Error("settings control was not rendered");
    await act(async () => settings.click());

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!luxCombobox(container, "选择字幕") || !video) throw new Error("caption controls were not rendered");
    const sessionCallsBeforeSelection = vi.mocked(api.createWebPlaybackSession).mock.calls.length;
    const eventCallsBeforeSelection = vi.mocked(api.webPlaybackEvent).mock.calls.length;

    expect(luxSelectValue(container, "选择字幕")).toBe("2");
    expect(video.querySelector("track")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-captions/subtitles/2?sourceId=source%20%2F%204k");

    await chooseLuxOptionByValue(container, "选择字幕", "");
    expect(video.querySelector("track")).toBeNull();

    await chooseLuxOptionByValue(container, "选择字幕", "2");
    expect(video.querySelector("track")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-captions/subtitles/2?sourceId=source%20%2F%204k");
    expect(vi.mocked(api.createWebPlaybackSession)).toHaveBeenCalledTimes(sessionCallsBeforeSelection);
    expect(vi.mocked(api.webPlaybackEvent)).toHaveBeenCalledTimes(eventCallsBeforeSelection);
  });

  it("renders selected SRT through the Lux text overlay without executing markup", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-srt-caption",
      title: "SRT 字幕测试",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-srt",
        isDefault: true,
        streams: [{ index: 4, type: "SUBTITLE", codec: "srt", language: "zho", title: "中文", isExternal: true, isDefault: true }],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      headers: new Headers({ "content-length": "52" }),
      body: null,
      text: async () => "1\n00:00:00,000 --> 00:00:04,000\n<b>纯文本</b>",
    });
    vi.stubGlobal("fetch", fetchMock);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-srt-caption"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const settings = container.querySelector<HTMLButtonElement>('[aria-label="播放器设置"]');
    if (!settings) throw new Error("settings control was not rendered");
    await act(async () => settings.click());
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const text = container.querySelector<HTMLElement>(".lux-player-caption-text");
    expect(text?.textContent).toBe("<b>纯文本</b>");
    expect(text?.firstChild?.nodeType).toBe(Node.TEXT_NODE);
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/items/movie-srt-caption/subtitles/4?sourceId=source-srt",
      expect.objectContaining({ credentials: "same-origin" }),
    );
    expect(container.querySelector("script")).toBeNull();

    await act(async () => trackMenuButton(container!, "字幕").click());
    const captionOffset = container.querySelector<HTMLInputElement>("#lux-player-caption-offset");
    const captionOffsetValue = container.querySelector<HTMLOutputElement>(".lux-player-caption-offset-value");
    if (!captionOffset || !captionOffsetValue) throw new Error("caption offset control was not rendered");
    const sessionCallsBeforeOffset = vi.mocked(api.createWebPlaybackSession).mock.calls.length;
    const eventCallsBeforeOffset = vi.mocked(api.webPlaybackEvent).mock.calls.length;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(captionOffset, "1");
      captionOffset.dispatchEvent(new Event("input", { bubbles: true }));
      captionOffset.dispatchEvent(new Event("change", { bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(captionOffset.value).toBe("1");
    expect(captionOffsetValue.textContent).toBe("+1.0s");
    expect(container.querySelector(".lux-player-caption-text")).toBeNull();
    expect(vi.mocked(api.createWebPlaybackSession)).toHaveBeenCalledTimes(sessionCallsBeforeOffset);
    expect(vi.mocked(api.webPlaybackEvent)).toHaveBeenCalledTimes(eventCallsBeforeOffset);
  });

  it("waits for the direct session to stop before creating a server fallback", async () => {
    const lifecycle: string[] = [];
    let finishStop: (() => void) | undefined;
    vi.mocked(api.createWebPlaybackSession).mockImplementation(async (_itemId, sourceId) => {
      lifecycle.push(`create:${sourceId}`);
      return {
        sessionId: `web-${sourceId}`,
        playSessionId: `lux-web:web-${sourceId}`,
        sourceId,
        tier: 0,
        expiresAt: 1_900_000_000,
        plan: {
          type: "DIRECT",
          url: `/api/v1/playback/sessions/web-${sourceId}/direct?expires=1900000000&signature=test`,
        },
      };
    });
    vi.mocked(api.stopWebPlaybackSession).mockImplementation(async (sessionId) => {
      lifecycle.push(`stop:${sessionId}`);
      await new Promise<void>((resolve) => {
        finishStop = resolve;
      });
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-fallback-order",
      title: "回退会话顺序测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-1", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-fallback-order"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    await act(async () => {
      video.dispatchEvent(new Event("error"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(lifecycle).toEqual(["create:source-1", "stop:web-source-1"]);

    await act(async () => {
      finishStop?.();
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(lifecycle).toEqual(["create:source-1", "stop:web-source-1", "create:source-1"]);
  });

  it("releases the web playback session when media reaches the end", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-3",
      title: "播放结束清理测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-3", isDefault: true, durationTicks: 120_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-3"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 12 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 12 });

    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));

    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-source-3", false);
  });

  it("routes Media Session seek actions through the Lux playback runtime", async () => {
    mediaSessionDescriptor = Object.getOwnPropertyDescriptor(navigator, "mediaSession");
    const actions = new Map<string, ((details?: { seekTime?: number }) => void) | null>();
    Object.defineProperty(navigator, "mediaSession", {
      configurable: true,
      value: {
        metadata: null,
        playbackState: "none",
        setActionHandler: (action: string, handler: ((details?: { seekTime?: number }) => void) | null) => actions.set(action, handler),
        setPositionState: () => undefined,
      },
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-media-session",
      title: "媒体会话测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-media-session", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-media-session"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 0 });
    await act(async () => video.dispatchEvent(new Event("loadedmetadata")));
    act(() => actions.get("seekto")?.({ seekTime: 45 }));

    expect(actions.get("play")).toBeTypeOf("function");
    expect(actions.get("pause")).toBeTypeOf("function");
    expect(video.currentTime).toBe(45);
  });

  it("keeps pointer controls active while seeking and uses pointer capture for the timeline", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-pointer",
      title: "手势交互测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-pointer", isDefault: true, durationTicks: 1_000_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-pointer"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    const player = container.querySelector<HTMLElement>(".lux-player-page");
    const timeline = container.querySelector<HTMLDivElement>('[aria-label="播放进度"]');
    if (!video || !player || !timeline) throw new Error("player controls were not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 100 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 0 });
    vi.spyOn(video, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      width: 400,
      height: 200,
      right: 400,
      bottom: 200,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    vi.spyOn(timeline, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      width: 100,
      height: 22,
      right: 100,
      bottom: 22,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    const capture = vi.fn();
    const release = vi.fn();
    Object.defineProperty(timeline, "setPointerCapture", { configurable: true, value: capture });
    Object.defineProperty(timeline, "hasPointerCapture", { configurable: true, value: () => true });
    Object.defineProperty(timeline, "releasePointerCapture", { configurable: true, value: release });

    await act(async () => video.dispatchEvent(new Event("loadedmetadata")));
    vi.useFakeTimers();
    await act(async () => video.dispatchEvent(new Event("play")));
    act(() => vi.advanceTimersByTime(3_000));
    expect(player.classList.contains("controls-hidden")).toBe(true);

    act(() => dispatchPointer(video, "pointerdown", { pointerId: 1, pointerType: "touch", clientX: 100, clientY: 100 }));
    act(() => dispatchPointer(video, "pointermove", { pointerId: 1, pointerType: "touch", clientX: 200, clientY: 100 }));
    expect(player.classList.contains("controls-visible")).toBe(true);
    act(() => vi.advanceTimersByTime(3_000));
    expect(player.classList.contains("controls-hidden")).toBe(false);
    act(() => dispatchPointer(video, "pointercancel", { pointerId: 1, pointerType: "touch", clientX: 200, clientY: 100 }));

    act(() => dispatchPointer(timeline, "pointerdown", { pointerId: 2, pointerType: "touch", clientX: 50, clientY: 10 }));
    act(() => dispatchPointer(timeline, "pointermove", { pointerId: 3, pointerType: "touch", clientX: 80, clientY: 10 }));
    act(() => dispatchPointer(timeline, "pointerup", { pointerId: 3, pointerType: "touch", clientX: 90, clientY: 10 }));
    act(() => dispatchPointer(timeline, "pointermove", { pointerId: 2, pointerType: "touch", clientX: 60, clientY: 10 }));
    act(() => dispatchPointer(timeline, "pointerup", { pointerId: 2, pointerType: "touch", clientX: 60, clientY: 10 }));

    expect(capture).toHaveBeenCalledWith(2);
    expect(release).toHaveBeenCalledWith(2);
    expect(video.currentTime).toBe(60);
    act(() => vi.advanceTimersByTime(3_000));
    expect(player.classList.contains("controls-hidden")).toBe(true);
  });

  it("offers the next episode after playback ends and can follow it immediately", async () => {
    const episodes = {
      "episode-1": { id: "episode-1", title: "第一集", itemType: "EPISODE" as const, seriesId: "series-1", parentId: "season-1", indexNumber: 1, mediaSources: [{ id: "source-1", isDefault: true }] },
      "episode-2": { id: "episode-2", title: "第二集", itemType: "EPISODE" as const, seriesId: "series-1", parentId: "season-1", indexNumber: 2, mediaSources: [{ id: "source-2", isDefault: true }] },
    };
    vi.spyOn(api, "item").mockImplementation(async (itemId) => (
      episodes[itemId as keyof typeof episodes] ?? {
        id: itemId,
        title: "示例电影",
        itemType: "MOVIE",
        mediaSources: [{ id: "movie-source", isDefault: true }],
      }
    ));
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: Object.values(episodes) });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/episode-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><CurrentPath /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 0 });
    await act(async () => video.dispatchEvent(new Event("loadedmetadata")));
    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));

    const card = container.querySelector("[aria-label='自动连播下一集']");
    expect(card?.textContent).toContain("下一集将在 10 秒后播放");
    const playNow = container.querySelector<HTMLButtonElement>("[aria-label='立即播放下一集']");
    if (!playNow) throw new Error("auto play next card was not rendered");
    await act(async () => playNow.click());
    expect(container.querySelector('[data-testid="current-path"]')?.textContent).toBe("/watch/episode-2");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    // The countdown jump carries the one-shot marker, so the next episode starts by itself.
    expect(HTMLMediaElement.prototype.play).toHaveBeenCalled();
  });

  it("keeps a movie without a next episode free of the countdown card", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-single",
      title: "单集电影",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-single", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-single"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 0 });
    await act(async () => video.dispatchEvent(new Event("loadedmetadata")));
    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));

    expect(container.querySelector("[aria-label='自动连播下一集']")).toBeNull();
  });

  it("skips credits into the next episode, or to the media end when there is none", async () => {
    const episodes = {
      "credits-episode-1": {
        id: "credits-episode-1",
        title: "片尾第一集",
        itemType: "EPISODE" as const,
        seriesId: "series-credits",
        parentId: "season-credits",
        indexNumber: 1,
        mediaSources: [{
          id: "credits-source-1",
          isDefault: true,
          chapters: [{ startPositionTicks: 900_000_000, name: "片尾", markerType: "CREDITS_START", chapterIndex: 1 }],
        }],
      },
      "credits-episode-2": {
        id: "credits-episode-2",
        title: "片尾第二集",
        itemType: "EPISODE" as const,
        seriesId: "series-credits",
        parentId: "season-credits",
        indexNumber: 2,
        mediaSources: [{ id: "credits-source-2", isDefault: true }],
      },
      "credits-movie": {
        id: "credits-movie",
        title: "片尾电影",
        itemType: "MOVIE" as const,
        mediaSources: [{
          id: "credits-movie-source",
          isDefault: true,
          chapters: [{ startPositionTicks: 900_000_000, name: "片尾", markerType: "CREDITS_START", chapterIndex: 1 }],
        }],
      },
    };
    vi.spyOn(api, "item").mockImplementation(async (itemId) => (
      episodes[itemId as keyof typeof episodes]
    ));
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({
      items: [episodes["credits-episode-1"], episodes["credits-episode-2"]],
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/credits-episode-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><CurrentPath /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 95 });
    await act(async () => video.dispatchEvent(new Event("durationchange")));
    await act(async () => {
      video.dispatchEvent(new Event("timeupdate"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const skipCredits = container.querySelector<HTMLButtonElement>("[aria-label='跳过片尾']");
    if (!skipCredits) throw new Error("skip credits control was not rendered");
    await act(async () => skipCredits.click());
    expect(container.querySelector('[data-testid="current-path"]')?.textContent).toBe("/watch/credits-episode-2");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(HTMLMediaElement.prototype.play).toHaveBeenCalled();

    await act(async () => root?.unmount());
    root = undefined;
    container.remove();

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const movieClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={movieClient}>
          <MemoryRouter initialEntries={["/watch/credits-movie"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const movieVideo = container.querySelector<HTMLVideoElement>("video");
    if (!movieVideo) throw new Error("movie video element was not rendered");
    Object.defineProperty(movieVideo, "duration", { configurable: true, value: 120 });
    Object.defineProperty(movieVideo, "currentTime", { configurable: true, writable: true, value: 95 });
    await act(async () => movieVideo.dispatchEvent(new Event("durationchange")));
    await act(async () => {
      movieVideo.dispatchEvent(new Event("timeupdate"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const movieSkip = container.querySelector<HTMLButtonElement>("[aria-label='跳过片尾']");
    if (!movieSkip) throw new Error("movie skip credits control was not rendered");
    await act(async () => movieSkip.click());
    expect(movieVideo.currentTime).toBe(119);
  });

  it("auto starts playback when the route carries the one-shot marker", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-auto-1",
      title: "自动起播第一集",
      itemType: "EPISODE",
      seriesId: "series-auto",
      parentId: "season-auto",
      indexNumber: 1,
      mediaSources: [{ id: "auto-source-1", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter
            initialEntries={[{
              pathname: "/watch/episode-auto-1",
              state: { luxAutoStartPlayback: true },
            }]}
          >
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><RouteStateProbe /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(HTMLMediaElement.prototype.play).toHaveBeenCalled();
    expect(container.querySelector('[data-testid="route-state"]')?.textContent).toBe("cleared");
  });

  it("does not start playback without the marker", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-manual-1",
      title: "手动起播第一集",
      itemType: "EPISODE",
      seriesId: "series-manual",
      parentId: "season-manual",
      indexNumber: 1,
      mediaSources: [{ id: "manual-source-1", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/episode-manual-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(HTMLMediaElement.prototype.play).not.toHaveBeenCalled();
    expect(container.querySelector('[aria-label="播放"]')).not.toBeNull();
  });

  it("keeps a paused, manually playable player when the browser blocks auto start", async () => {
    vi.mocked(HTMLMediaElement.prototype.play).mockRejectedValue(
      new DOMException("play() failed because the user didn't interact", "NotAllowedError"),
    );
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-blocked-1",
      title: "被拦截自动起播",
      itemType: "EPISODE",
      seriesId: "series-blocked",
      parentId: "season-blocked",
      indexNumber: 1,
      mediaSources: [{ id: "blocked-source-1", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter
            initialEntries={[{
              pathname: "/watch/episode-blocked-1",
              state: { luxAutoStartPlayback: true },
            }]}
          >
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(HTMLMediaElement.prototype.play).toHaveBeenCalled();
    expect(container.querySelector('[role="alert"]')).toBeNull();
    const manualPlay = container.querySelector<HTMLButtonElement>('[aria-label="播放"]');
    expect(manualPlay).not.toBeNull();
    vi.mocked(HTMLMediaElement.prototype.play).mockResolvedValue(undefined);
    await act(async () => manualPlay?.click());
    expect(HTMLMediaElement.prototype.play).toHaveBeenCalledTimes(2);
  });

  it("auto starts once on the server fallback session after a real playback failure", async () => {
    vi.mocked(HTMLMediaElement.prototype.play)
      .mockRejectedValueOnce(new DOMException("no supported source", "NotSupportedError"))
      .mockResolvedValue(undefined);
    vi.spyOn(api, "item").mockResolvedValue({
      id: "episode-retry-1",
      title: "回退后自动起播",
      itemType: "EPISODE",
      seriesId: "series-retry",
      parentId: "season-retry",
      indexNumber: 1,
      mediaSources: [{ id: "retry-source-1", isDefault: true }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter
            initialEntries={[{
              pathname: "/watch/episode-retry-1",
              state: { luxAutoStartPlayback: true },
            }]}
          >
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    // 直连会话的起播失败后走服务端回退重载，新会话仍应自动起播一次。
    expect(vi.mocked(api.createWebPlaybackBootstrap).mock.calls.length).toBeGreaterThanOrEqual(1);
    expect(HTMLMediaElement.prototype.play).toHaveBeenCalledTimes(2);
    expect(container.querySelector('[role="alert"]')).toBeNull();
  });

  it("drops the auto start request when the fallback session also fails", async () => {
    const notSupported = () => new DOMException("no supported source", "NotSupportedError");
    vi.mocked(HTMLMediaElement.prototype.play)
      .mockRejectedValueOnce(notSupported())
      .mockRejectedValueOnce(notSupported())
      .mockResolvedValue(undefined);
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-retry-terminal",
      title: "回退也失败",
      itemType: "MOVIE",
      mediaSources: [{
        id: "terminal-source",
        isDefault: true,
        sourceKind: "LOCAL_FILE",
        streams: [
          { index: 0, type: "VIDEO", codec: "hevc" },
          { index: 1, type: "AUDIO", codec: "aac", isDefault: true },
          { index: 2, type: "AUDIO", codec: "eac3" },
        ],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter
            initialEntries={[{
              pathname: "/watch/movie-retry-terminal",
              state: { luxAutoStartPlayback: true },
            }]}
          >
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    // 直连起播失败 → 服务端回退重载 → 回退会话起播再失败，回退已用尽，属终态失败。
    expect(HTMLMediaElement.prototype.play).toHaveBeenCalledTimes(2);
    expect(container.querySelector('[role="alert"]')).not.toBeNull();

    // 终态失败清掉一次性自动起播标记，之后手动切音轨的新会话不得自动起播。
    const settings = container.querySelector<HTMLButtonElement>('[aria-label="音轨"]');
    if (!settings) throw new Error("settings control was not rendered");
    await act(async () => settings.click());
    await chooseLuxOptionByValue(container, "选择音轨", "2");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(HTMLMediaElement.prototype.play).toHaveBeenCalledTimes(2);
  });

  it("cancels the countdown when the viewer resumes playback or seeks", async () => {
    const episodes = {
      "episode-resume-1": { id: "episode-resume-1", title: "重看第一集", itemType: "EPISODE" as const, seriesId: "series-resume", parentId: "season-resume", indexNumber: 1, mediaSources: [{ id: "resume-source-1", isDefault: true }] },
      "episode-resume-2": { id: "episode-resume-2", title: "重看第二集", itemType: "EPISODE" as const, seriesId: "series-resume", parentId: "season-resume", indexNumber: 2, mediaSources: [{ id: "resume-source-2", isDefault: true }] },
    };
    vi.spyOn(api, "item").mockImplementation(async (itemId) => episodes[itemId as keyof typeof episodes]);
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: Object.values(episodes) });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/episode-resume-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><CurrentPath /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 0 });
    await act(async () => video.dispatchEvent(new Event("loadedmetadata")));
    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));
    expect(container.querySelector("[aria-label='自动连播下一集']")).not.toBeNull();

    // Pressing play on the ended media cancels the countdown instead of switching episodes.
    await act(async () => video.dispatchEvent(new Event("play")));
    expect(container.querySelector("[aria-label='自动连播下一集']")).toBeNull();
    expect(container.querySelector('[data-testid="current-path"]')?.textContent).toBe("/watch/episode-resume-1");

    // A seek inside the same episode also retracts the card.
    await act(async () => video.dispatchEvent(new Event("ended")));
    expect(container.querySelector("[aria-label='自动连播下一集']")).not.toBeNull();
    await act(async () => {
      video.dispatchEvent(new Event("seeking"));
      video.dispatchEvent(new Event("seeked"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(container.querySelector("[aria-label='自动连播下一集']")).toBeNull();
    expect(container.querySelector('[data-testid="current-path"]')?.textContent).toBe("/watch/episode-resume-1");
  });

  it("preserves pre-destroy playback position on unmount when video.load() resets currentTime and duration", async () => {
    vi.mocked(HTMLMediaElement.prototype.load).mockImplementation(function resetMediaClock(this: HTMLMediaElement) {
      Object.defineProperty(this, "currentTime", { configurable: true, writable: true, value: 0 });
      Object.defineProperty(this, "duration", { configurable: true, value: Number.NaN });
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-reset-clock",
      title: "卸载时钟保护",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-reset-clock", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-reset-clock"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 65 });

    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => {
      root?.unmount();
      root = undefined;
    });

    expect(api.webPlaybackEvent).toHaveBeenLastCalledWith(
      "web-source-reset-clock",
      expect.objectContaining({
        state: "STOPPED",
        positionTicks: 650_000_000,
        durationTicks: 1_200_000_000,
      }),
      false,
    );
  });

  it("creates a fresh bootstrap session instead of reusing a stopped session when reopening the same item", async () => {
    let bootstrapCount = 0;
    const item = {
      id: "movie-reopen",
      title: "重进重建会话",
      itemType: "MOVIE" as const,
      mediaSources: [{ id: "source-reopen", isDefault: true, durationTicks: 1_200_000_000 }],
    };
    vi.spyOn(api, "item").mockResolvedValue(item);
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });
    vi.mocked(api.createWebPlaybackBootstrap).mockImplementation(async () => {
      bootstrapCount += 1;
      const sessionId = `web-reopen-${bootstrapCount}`;
      return {
        item,
        playback: { positionTicks: 0, isPlayed: false, state: null, isPaused: false },
        session: {
          sessionId,
          playSessionId: `lux-web:${sessionId}`,
          sourceId: "source-reopen",
          tier: 0,
          expiresAt: 1_900_000_000,
          plan: {
            type: "DIRECT",
            url: `/api/v1/playback/sessions/${sessionId}/direct?expires=1900000000&signature=test`,
          },
        },
        chapters: [],
        markers: [],
        subtitles: [],
      };
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const renderPlayer = async () => {
      container = document.createElement("div");
      document.body.append(container);
      root = createRoot(container);
      await act(async () => {
        root?.render(
          <QueryClientProvider client={queryClient}>
            <MemoryRouter initialEntries={["/watch/movie-reopen"]}>
              <Routes>
                <Route path="watch/:itemId" element={<PlayerPage />} />
              </Routes>
            </MemoryRouter>
          </QueryClientProvider>,
        );
      });
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 0));
      });
    };

    await renderPlayer();
    expect(bootstrapCount).toBe(1);
    expect(container?.querySelector<HTMLVideoElement>("video")?.getAttribute("src")).toContain("web-reopen-1");

    await act(async () => {
      root?.unmount();
      root = undefined;
    });
    container?.remove();
    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-reopen-1", false);

    await renderPlayer();
    expect(bootstrapCount).toBe(2);
    expect(container?.querySelector<HTMLVideoElement>("video")?.getAttribute("src")).toContain("web-reopen-2");
  });

  it("awaits the STOPPED event before deleting the session when playback ends", async () => {
    let resolveStopped!: () => void;
    vi.mocked(api.webPlaybackEvent).mockImplementation(async (_sessionId, input) => {
      if (input.state === "STOPPED") {
        await new Promise<void>((resolve) => { resolveStopped = resolve; });
      }
      return { accepted: true, duplicate: false, stale: false };
    });
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-ended-order",
      title: "播完顺序测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-ended-order", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-ended-order"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 120 });

    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));

    expect(api.webPlaybackEvent).toHaveBeenCalledWith(
      "web-source-ended-order",
      expect.objectContaining({ state: "STOPPED", positionTicks: 1_200_000_000 }),
      false,
    );
    expect(api.stopWebPlaybackSession).not.toHaveBeenCalled();

    await act(async () => {
      resolveStopped();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-source-ended-order", false);
  });

  it("reports STOPPED before stopping the previous episode session and keeps siblings off queryKeys.children", async () => {
    const callOrder: string[] = [];
    vi.mocked(api.webPlaybackEvent).mockImplementation(async (sessionId, input) => {
      if (input.state === "STOPPED") callOrder.push(`STOPPED:${sessionId}:${input.positionTicks}`);
      return { accepted: true, duplicate: false, stale: false };
    });
    vi.mocked(api.stopWebPlaybackSession).mockImplementation(async (sessionId) => {
      callOrder.push(`DELETE:${sessionId}`);
    });

    const episodes = {
      "ep-gate-1": {
        id: "ep-gate-1",
        title: "切集第一集",
        itemType: "EPISODE" as const,
        seriesId: "series-gate",
        parentId: "season-gate",
        indexNumber: 1,
        mediaSources: [{ id: "source-gate-1", isDefault: true, durationTicks: 1_200_000_000 }],
      },
      "ep-gate-2": {
        id: "ep-gate-2",
        title: "切集第二集",
        itemType: "EPISODE" as const,
        seriesId: "series-gate",
        parentId: "season-gate",
        indexNumber: 2,
        mediaSources: [{ id: "source-gate-2", isDefault: true, durationTicks: 1_200_000_000 }],
      },
    };
    vi.spyOn(api, "item").mockImplementation(async (itemId) => episodes[itemId as keyof typeof episodes]);
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: Object.values(episodes) });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/ep-gate-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><CurrentPath /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // Player siblings query must not overwrite detail's infinite query key.
    expect(queryClient.getQueryData(queryKeys.episodeSiblings("series-gate", "season-gate"))).toBeDefined();
    expect(queryClient.getQueryData(queryKeys.children("series-gate", "EPISODE", "season-gate"))).toBeUndefined();

    const video = container.querySelector<HTMLVideoElement>("video");
    if (!video) throw new Error("video element was not rendered");
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 55 });
    await act(async () => video.dispatchEvent(new Event("play")));

    const nextEpisodeButton = container.querySelector<HTMLButtonElement>('[aria-label="下一集"]');
    expect(nextEpisodeButton).not.toBeNull();
    await act(async () => {
      nextEpisodeButton?.click();
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    expect(container.querySelector('[data-testid="current-path"]')?.textContent).toBe("/watch/ep-gate-2");
    expect(callOrder.slice(0, 2)).toEqual([
      "STOPPED:web-source-gate-1:550000000",
      "DELETE:web-source-gate-1",
    ]);
  });

  it("closes settings on video click without toggling playback and toggles playback info cleanly on right-click while keeping info text copyable", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-popover-ux",
      title: "交互防穿透测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-ux", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-popover-ux"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video")!;
    const settingsBtn = container.querySelector<HTMLButtonElement>('button[aria-label="播放器设置"]')!;
    vi.mocked(HTMLMediaElement.prototype.play).mockClear();

    // Open settings drawer, then click on the video surface -> closes drawer WITHOUT playing video.
    await act(async () => settingsBtn.click());
    expect(container.querySelector(".lux-player-settings-drawer")).not.toBeNull();
    await act(async () => {
      video.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, button: 0 }));
      video.dispatchEvent(new MouseEvent("click", { bubbles: true, cancelable: true }));
    });
    expect(container.querySelector(".lux-player-settings-drawer")).toBeNull();
    expect(HTMLMediaElement.prototype.play).not.toHaveBeenCalled();

    // Right-click video opens info panel; right-click inside info section keeps browser menu (not prevented)
    // and keeps info panel open; right-click video again (with pointerdown button=2 first) closes info panel.
    await act(async () => {
      video.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, button: 2 }));
      video.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true }));
    });
    const infoSection = container.querySelector<HTMLElement>(".lux-player-info-section");
    expect(infoSection).not.toBeNull();

    const copyContextEvent = new MouseEvent("contextmenu", { bubbles: true, cancelable: true });
    await act(async () => {
      infoSection!.dispatchEvent(copyContextEvent);
    });
    expect(copyContextEvent.defaultPrevented).toBe(false);
    expect(container.querySelector(".lux-player-info-section")).not.toBeNull();

    await act(async () => {
      video.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, button: 2 }));
      video.dispatchEvent(new MouseEvent("contextmenu", { bubbles: true, cancelable: true }));
    });
    expect(container.querySelector(".lux-player-info-section")).toBeNull();
  });

  it("reports PAUSED instead of PLAYING on timeupdate while the video is paused", async () => {
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-paused-seek",
      title: "暂停拖进度测试",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-paused-seek", isDefault: true, durationTicks: 1_200_000_000 }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-paused-seek"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video")!;
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 35 });
    Object.defineProperty(video, "paused", { configurable: true, value: true });

    await act(async () => {
      video.dispatchEvent(new Event("timeupdate"));
    });

    expect(api.webPlaybackEvent).toHaveBeenCalledWith(
      "web-source-paused-seek",
      expect.objectContaining({ state: "PAUSED", positionTicks: 350_000_000 }),
      false,
    );
  });

  it("recreates a fresh playback session when replaying after ENDED instead of reporting to the dead session", async () => {
    let sessionSeq = 0;
    const item = {
      id: "movie-replay-ended",
      title: "播完重放测试",
      itemType: "MOVIE" as const,
      mediaSources: [{ id: "source-replay", isDefault: true, durationTicks: 1_200_000_000 }],
    };
    vi.spyOn(api, "item").mockResolvedValue(item);
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.mocked(api.createWebPlaybackBootstrap).mockImplementation(async () => {
      sessionSeq += 1;
      const sessionId = `web-replay-${sessionSeq}`;
      return {
        item,
        playback: { positionTicks: 0, isPlayed: false, state: null, isPaused: false },
        session: {
          sessionId,
          playSessionId: `lux-web:${sessionId}`,
          sourceId: "source-replay",
          tier: 0,
          expiresAt: 1_900_000_000,
          plan: { type: "DIRECT", url: `/api/v1/playback/sessions/${sessionId}/direct?expires=1900000000&signature=test` },
        },
        chapters: [],
        markers: [],
        subtitles: [],
      };
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-replay-ended"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const video = container.querySelector<HTMLVideoElement>("video")!;
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });
    Object.defineProperty(video, "currentTime", { configurable: true, writable: true, value: 120 });

    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => video.dispatchEvent(new Event("ended")));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("web-replay-1", false);
    vi.mocked(api.webPlaybackEvent).mockClear();

    // User replays after ENDED: must NOT report PLAYING to dead web-replay-1; must create web-replay-2.
    video.currentTime = 0;
    await act(async () => video.dispatchEvent(new Event("play")));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(sessionSeq).toBe(2);
    expect(
      vi.mocked(api.webPlaybackEvent).mock.calls.some(([sid]) => sid === "web-replay-1"),
    ).toBe(false);
  });

  it("shows loading instead of flashing SERVER_PLAN_FAILED during episode and source switches", async () => {
    let releaseEp2!: () => void;
    const ep2Gate = new Promise<void>((resolve) => {
      releaseEp2 = resolve;
    });
    const episodes = {
      "ep-flash-1": {
        id: "ep-flash-1",
        title: "无闪烁第一集",
        itemType: "EPISODE" as const,
        seriesId: "series-flash",
        parentId: "season-flash",
        indexNumber: 1,
        mediaSources: [{ id: "src-flash-1", isDefault: true, durationTicks: 1_200_000_000 }],
      },
      "ep-flash-2": {
        id: "ep-flash-2",
        title: "无闪烁第二集",
        itemType: "EPISODE" as const,
        seriesId: "series-flash",
        parentId: "season-flash",
        indexNumber: 2,
        mediaSources: [{ id: "src-flash-2", isDefault: true, durationTicks: 1_200_000_000 }],
      },
    };
    vi.spyOn(api, "item").mockImplementation(async (id) => episodes[id as keyof typeof episodes]);
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    vi.spyOn(api, "children").mockResolvedValue({ items: Object.values(episodes) });
    const origBootstrap = vi.mocked(api.createWebPlaybackBootstrap).getMockImplementation();
    vi.mocked(api.createWebPlaybackBootstrap).mockImplementation(async (itemId, sourceId, caps, sig, sel) => {
      if (itemId === "ep-flash-2") await ep2Gate;
      return origBootstrap!(itemId, sourceId, caps, sig, sel);
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/ep-flash-1"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const nextBtn = container.querySelector<HTMLButtonElement>('[aria-label="下一集"]')!;
    await act(async () => {
      nextBtn.click();
      await new Promise((resolve) => setTimeout(resolve, 10));
    });

    // While ep-flash-2 bootstrap is in flight, must show loading and NEVER SERVER_PLAN_FAILED.
    expect(container.querySelector('[role="alert"]')).toBeNull();
    expect(container.querySelector('[aria-busy="true"]')).not.toBeNull();

    releaseEp2();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(container.querySelector<HTMLVideoElement>("video")?.getAttribute("src")).toContain("src-flash-2");
  });

  it("does not flash SERVER_PLAN_FAILED while switching sourceId on the same item", async () => {
    let releaseSource2!: () => void;
    const source2Gate = new Promise<void>((resolve) => {
      releaseSource2 = resolve;
    });
    const multiSourceItem = {
      id: "movie-src-switch",
      title: "同片切源测试",
      itemType: "MOVIE" as const,
      mediaSources: [
        { id: "src-a", isDefault: true, durationTicks: 1_200_000_000 },
        { id: "src-b", isDefault: false, durationTicks: 1_200_000_000 },
      ],
    };
    vi.spyOn(api, "item").mockResolvedValue(multiSourceItem);
    vi.spyOn(api, "playback").mockResolvedValue({ positionTicks: 0, isPlayed: false, state: null, isPaused: false });
    const origBootstrap = vi.mocked(api.createWebPlaybackBootstrap).getMockImplementation();
    vi.mocked(api.createWebPlaybackBootstrap).mockImplementation(async (itemId, sourceId, caps, sig, sel) => {
      if (sourceId === "src-b") await source2Gate;
      return origBootstrap!(itemId, sourceId, caps, sig, sel);
    });

    const { useNavigate } = await import("react-router-dom");
    let switchSource!: () => void;
    function SwitchTrigger() {
      const navigate = useNavigate();
      switchSource = () => navigate("/watch/movie-src-switch?sourceId=src-b");
      return null;
    }

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-src-switch?sourceId=src-a"]}>
            <Routes>
              <Route path="watch/:itemId" element={<><PlayerPage /><SwitchTrigger /></>} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(container.querySelector<HTMLVideoElement>("video")?.getAttribute("src")).toContain("src-a");

    await act(async () => {
      switchSource();
      await new Promise((resolve) => setTimeout(resolve, 10));
    });
    expect(container.querySelector('[role="alert"]')).toBeNull();
    expect(container.querySelector('[aria-busy="true"]')).not.toBeNull();

    releaseSource2();
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    expect(container.querySelector<HTMLVideoElement>("video")?.getAttribute("src")).toContain("src-b");
  });
});
