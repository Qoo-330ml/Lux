// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { PlayerPage } from "../src/features/player/PlayerPage";
import { api } from "../src/lib/api/client";
import { chooseLuxOptionByValue, luxCombobox, luxOptions } from "./lux-select-helpers";
import { canUseRemoteMkvCaptionSidecar, shouldUseClientHevc, shouldUseClientMkv } from "../src/features/player/playback-selection";
import { mockPlaybackBootstrap } from "./player-test-helpers";

const fallbackState = vi.hoisted(() => ({
  assets: [] as Array<{ workerUrl: string; wasmUrl: string; wasmModuleUrl: string; wasmBinaryUrl: string }>,
  hevcSources: [] as string[],
  mkvSources: [] as string[],
  captionSources: [] as string[],
  captionFailure: false,
  mkvFailure: false,
  snapshotDuration: 8 as number | null,
}));

const selectionMocks = vi.hoisted(() => ({
  shouldUseClientHevc: vi.fn(async () => true),
  shouldUseClientMkv: vi.fn(async () => false),
}));

vi.mock("../src/features/player/playback-selection", () => ({
  isRemoteHttpStrmSource: (source: { sourceKind?: string; externalUrl?: string }) =>
    source.sourceKind === "STRM_URL" && /^https?:\/\//i.test(source.externalUrl ?? ""),
  canUseRemoteMkvCaptionSidecar: vi.fn().mockReturnValue(true),
  shouldUseClientHevc: selectionMocks.shouldUseClientHevc,
  shouldUseClientMkv: selectionMocks.shouldUseClientMkv,
  // The runtime asks for one decision that also explains a rejection; these tests keep driving the
  // two historical capability mocks instead of a real browser probe.
  resolveClientDecode: async (source: unknown, video: unknown, options: unknown) => {
    const container = String((source as { container?: string | null } | undefined)?.container ?? "").toLowerCase();
    const matroska = container.split(",").some((part) => ["mkv", "matroska", "webm"].includes(part.trim()));
    if (matroska && await selectionMocks.shouldUseClientMkv(source as never, video as never, options as never)) {
      return { engine: "client-mkv", rejected: null };
    }
    if (await selectionMocks.shouldUseClientHevc(source as never, video as never)) {
      return { engine: "client-hevc", rejected: null };
    }
    return { engine: null, rejected: "native-playback" };
  },
  clientDecodeRequiresServerFallback: (decision: { engine: string | null; rejected: string | null }) =>
    decision.engine === null && decision.rejected !== "native-playback" && decision.rejected !== "no-candidate",
}));

vi.mock("../src/features/player/remote-mkv-caption-reader", () => ({
  RemoteMkvCaptionReader: class MockRemoteMkvCaptionReader {
    constructor(options: { source: string; onReady?: () => void; onError?: (error: Error) => void }) {
      fallbackState.captionSources.push(options.source);
      queueMicrotask(() => options.onReady?.());
      if (fallbackState.captionFailure) {
        queueMicrotask(() => options.onError?.(new Error("upstream caption read failed")));
      }
    }

    start() { return Promise.resolve(); }
    setTime() {}
    destroy() {}
  },
}));

vi.mock("../src/features/player/hevc-playback-engine", () => ({
  ClientHevcEngine: class MockClientHevcEngine {
    readonly kind = "client-hevc";
    readonly error = new Error("MSE SourceBuffer append failed");
    readonly performance = {
      mediaDurationMs: 8_000,
      processingDurationMs: 16_000,
      speedX: 0.5,
      realtime: false,
    };

    constructor(
      readonly element: HTMLVideoElement,
      readonly assets: { workerUrl: string; wasmUrl: string; wasmModuleUrl: string; wasmBinaryUrl: string },
    ) {
      fallbackState.assets.push(assets);
    }

    setSource(source: string) {
      fallbackState.hevcSources.push(source);
      return Promise.resolve();
    }

    destroy() {}
    play() { return this.element.play(); }
    pause() { this.element.pause(); }
    seek(seconds: number) { this.element.currentTime = seconds; }
    snapshot() { return { currentTime: 0, duration: fallbackState.snapshotDuration, ended: false }; }
  },
}));

vi.mock("../src/features/player/mkv-playback-engine", () => ({
  ClientMkvEngine: class MockClientMkvEngine {
    readonly kind = "client-mkv";
    readonly error = null;
    readonly performance = null;

    constructor(readonly element: HTMLVideoElement) {}

    setSource(source: string) {
      fallbackState.mkvSources.push(source);
      if (fallbackState.mkvFailure) return Promise.reject(new Error("Range 读取失败"));
      return Promise.resolve();
    }

    destroy() {}
    play() { return this.element.play(); }
    pause() { this.element.pause(); }
    seek(seconds: number) { this.element.currentTime = seconds; }
    snapshot() { return { currentTime: 0, duration: 8, ended: false }; }
  },
}));

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("PlayerPage client fallback status", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    window.localStorage.clear();
    mockPlaybackBootstrap();
    fallbackState.assets.length = 0;
    fallbackState.hevcSources.length = 0;
    fallbackState.mkvSources.length = 0;
    fallbackState.captionSources.length = 0;
    fallbackState.captionFailure = false;
    fallbackState.mkvFailure = false;
    fallbackState.snapshotDuration = 8;
    vi.mocked(shouldUseClientHevc).mockResolvedValue(true);
    vi.mocked(canUseRemoteMkvCaptionSidecar).mockReturnValue(true);
    vi.mocked(shouldUseClientMkv).mockResolvedValue(false);
    vi.spyOn(api, "item").mockResolvedValue({
      id: "movie-fallback",
      title: "4K fallback",
      itemType: "MOVIE",
      mediaSources: [{
        id: "source-fallback",
        isDefault: true,
        sourceKind: "LOCAL_FILE",
        container: "mp4",
        streams: [{ index: 0, type: "VIDEO", codec: "HEVC" }],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });
    vi.spyOn(api, "createWebPlaybackSession").mockResolvedValue({
      sessionId: "web-fallback",
      playSessionId: "lux-web:web-fallback",
      sourceId: "source-fallback",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-fallback/direct?expires=1900000000&signature=test",
      },
    });
    vi.spyOn(api, "webPlaybackEvent").mockResolvedValue({ accepted: true, duplicate: false, stale: false });
    vi.spyOn(api, "stopWebPlaybackSession").mockResolvedValue(undefined);
    vi.spyOn(api, "progress").mockResolvedValue(undefined);
    vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => undefined);
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => undefined);
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  it("shows a clear degraded status when fallback throughput is below realtime", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-fallback"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    expect(container?.textContent).toContain("客户端解码速度低于实时");
    expect(container?.textContent).toContain("使用原生客户端或降低清晰度");
    expect(fallbackState.assets[0]).toMatchObject({
      wasmUrl: "/hevc/hevc-decode.js",
    });
  });

  it("uses the original remote HTTP STRM URL for the client HEVC fallback", async () => {
    vi.mocked(api.item).mockResolvedValue({
      id: "remote-hevc-strm",
      title: "远程 HEVC",
      itemType: "MOVIE",
      mediaSources: [{
        id: "remote-hevc-source",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mp4",
        container: "mp4",
        streams: [{ index: 0, type: "VIDEO", codec: "HEVC" }],
      }],
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValue({
      sessionId: "web-remote-hevc",
      playSessionId: "lux-web:web-remote-hevc",
      sourceId: "remote-hevc-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-remote-hevc/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/remote-hevc-strm/stream.mp4?MediaSourceId=remote-hevc-source",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/remote-hevc-strm"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    expect(fallbackState.assets).toHaveLength(1);
    expect(fallbackState.hevcSources).toEqual(["https://media.example.test/video.mp4"]);
    expect(shouldUseClientHevc).toHaveBeenCalled();
    expect(shouldUseClientMkv).not.toHaveBeenCalled();
    expect(api.createWebPlaybackSession).toHaveBeenCalledWith(
      "remote-hevc-strm",
      "remote-hevc-source",
      expect.objectContaining({ directPlay: true }),
    );
  });

  it("plays remote Matroska STRM through the proxy entry while reading selected captions from the original URL", async () => {
    vi.mocked(shouldUseClientHevc).mockResolvedValue(false);
    vi.mocked(api.item).mockResolvedValue({
      id: "remote-mkv-strm",
      title: "远程 MKV",
      itemType: "MOVIE",
      mediaSources: [{
        id: "remote-mkv-source",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mkv",
        container: "matroska,webm",
        streams: [
          { index: 0, type: "VIDEO", codec: "H264" },
          { index: 1, type: "AUDIO", codec: "AAC" },
          { index: 2, type: "SUBTITLE", codec: "SRT", isDefault: true },
        ],
      }],
    });
    vi.spyOn(api, "createWebPlaybackSession").mockResolvedValue({
      sessionId: "web-remote-mkv",
      playSessionId: "lux-web:web-remote-mkv",
      sourceId: "remote-mkv-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-remote-mkv/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/remote-mkv-strm/stream.mkv?MediaSourceId=remote-mkv-source",
        rangeUrl: "/api/v1/playback/sessions/web-remote-mkv/range?expires=1900000000&signature=test",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/remote-mkv-strm"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video?.getAttribute("src")).toContain("/Videos/remote-mkv-strm/stream.mkv");
    expect(shouldUseClientMkv).toHaveBeenCalled();
    expect(container?.textContent).not.toContain("播放器引擎失败");

    const settings = container?.querySelector<HTMLButtonElement>('[aria-label="字幕"]');
    expect(settings).not.toBeNull();
    await act(async () => settings?.click());
    const captionOptions = await luxOptions(container!, "选择字幕");
    expect(captionOptions[1]?.disabled).toBe(false);
    expect(container?.textContent).not.toContain("浏览器未暴露远程内嵌字幕");
    expect(shouldUseClientMkv).toHaveBeenCalled();
    expect(container?.querySelector("video")?.getAttribute("src")).toContain("/Videos/remote-mkv-strm/stream.mkv");

    const captionChoices = await luxOptions(container, "选择字幕");
    await chooseLuxOptionByValue(container, "选择字幕", captionChoices[1]?.value ?? "");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 100));
    });
    expect(shouldUseClientMkv).toHaveBeenCalled();
    expect(fallbackState.captionSources).toEqual(["https://media.example.test/video.mkv"]);
    expect(container?.textContent).not.toContain("当前浏览器不支持远程字幕管线");
  });

  it("reads selected remote embedded captions through the original remote URL", async () => {
    vi.mocked(shouldUseClientMkv).mockResolvedValue(true);
    vi.mocked(api.item).mockResolvedValue({
      id: "remote-mkv-strm",
      title: "远程 MKV",
      itemType: "MOVIE",
      mediaSources: [{
        id: "remote-mkv-source",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mkv",
        container: "matroska",
        streams: [
          { index: 0, type: "VIDEO", codec: "H264" },
          { index: 1, type: "AUDIO", codec: "AAC" },
          { index: 2, type: "SUBTITLE", codec: "SRT", isDefault: true },
        ],
      }],
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValue({
      sessionId: "web-remote-mkv",
      playSessionId: "lux-web:web-remote-mkv",
      sourceId: "remote-mkv-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-remote-mkv/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/remote-mkv-strm/stream.mkv?MediaSourceId=remote-mkv-source",
        rangeUrl: "/api/v1/playback/sessions/web-remote-mkv/range?expires=1900000000&signature=test",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/remote-mkv-strm"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    const settings = container.querySelector<HTMLButtonElement>('[aria-label="字幕"]');
    await act(async () => settings?.click());
    const captionChoices = await luxOptions(container, "选择字幕");
    await chooseLuxOptionByValue(container, "选择字幕", captionChoices[1]?.value ?? "");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 100));
    });

    expect(fallbackState.captionSources).toHaveLength(0);
    expect(fallbackState.mkvSources).toEqual(["https://media.example.test/video.mkv"]);
  });

  it("preserves remote playback position and playing state when the client engine is selected", async () => {
    vi.mocked(shouldUseClientMkv).mockResolvedValue(true);
    vi.mocked(api.item).mockResolvedValue({
      id: "remote-mkv-handoff",
      title: "远程 MKV 交接",
      itemType: "MOVIE",
      mediaSources: [{
        id: "remote-mkv-source",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mkv",
        container: "matroska",
        streams: [
          { index: 0, type: "VIDEO", codec: "H264" },
          { index: 1, type: "AUDIO", codec: "AAC" },
          { index: 2, type: "SUBTITLE", codec: "SRT", isDefault: true },
        ],
      }],
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValue({
      sessionId: "web-remote-mkv-handoff",
      playSessionId: "lux-web:web-remote-mkv-handoff",
      sourceId: "remote-mkv-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-remote-mkv-handoff/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/remote-mkv-handoff/stream.mkv?MediaSourceId=remote-mkv-source",
        rangeUrl: "/api/v1/playback/sessions/web-remote-mkv-handoff/range?expires=1900000000&signature=test",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/remote-mkv-handoff"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video).not.toBeNull();
    let currentTime = 42;
    let playing = true;
    Object.defineProperty(video, "currentTime", {
      configurable: true,
      get: () => currentTime,
      set: (value: number) => { currentTime = value; },
    });
    Object.defineProperty(video, "paused", {
      configurable: true,
      get: () => !playing,
    });
    vi.mocked(HTMLMediaElement.prototype.load).mockImplementation(() => {
      currentTime = 0;
    });
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockImplementation(() => {
      playing = true;
      return Promise.resolve();
    });
    play.mockClear();

    const settings = container.querySelector<HTMLButtonElement>('[aria-label="字幕"]');
    await act(async () => settings?.click());
    const captionChoices = await luxOptions(container, "选择字幕");
    await chooseLuxOptionByValue(container, "选择字幕", captionChoices[1]?.value ?? "");
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    expect(currentTime).toBe(42);
    expect(playing).toBe(true);
    expect(play).not.toHaveBeenCalled();
  });

  it("does not turn a remote caption sidecar failure into a playback-engine failure", async () => {
    vi.mocked(shouldUseClientHevc).mockResolvedValue(false);
    fallbackState.captionFailure = true;
    vi.mocked(api.item).mockResolvedValue({
      id: "remote-mkv-strm",
      title: "远程 MKV",
      itemType: "MOVIE",
      mediaSources: [{
        id: "remote-mkv-source",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mkv",
        container: "matroska",
        streams: [
          { index: 0, type: "VIDEO", codec: "H264" },
          { index: 1, type: "AUDIO", codec: "AAC" },
          { index: 2, type: "SUBTITLE", codec: "SRT", isDefault: true },
        ],
      }],
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValue({
      sessionId: "web-remote-mkv",
      playSessionId: "lux-web:web-remote-mkv",
      sourceId: "remote-mkv-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-remote-mkv/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/remote-mkv-strm/stream.mkv?MediaSourceId=remote-mkv-source",
        rangeUrl: "/api/v1/playback/sessions/web-remote-mkv/range?expires=1900000000&signature=test",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/remote-mkv-strm"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    const settings = container.querySelector<HTMLButtonElement>('[aria-label="字幕"]');
    await act(async () => settings?.click());
    if (luxCombobox(container, "选择字幕")) {
      const captionChoices = await luxOptions(container, "选择字幕");
      await chooseLuxOptionByValue(container, "选择字幕", captionChoices[1]?.value ?? "");
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 25));
      });
    }

    expect(container.textContent).not.toContain("播放器引擎失败");
    expect(container.textContent).not.toContain("https://media.example.test/video.mkv");
    expect(fallbackState.mkvSources).toHaveLength(0);
    expect(container.textContent).not.toContain("播放器引擎失败");
    expect(api.stopWebPlaybackSession).not.toHaveBeenCalled();
  });

  async function renderRemoteNativeStrm(itemId: string, plan: Record<string, unknown>) {
    vi.mocked(shouldUseClientHevc).mockResolvedValue(false);
    vi.mocked(shouldUseClientMkv).mockResolvedValue(false);
    vi.mocked(api.item).mockResolvedValue({
      id: itemId,
      title: "远程 STRM",
      itemType: "MOVIE",
      mediaSources: [{
        id: `${itemId}-source`,
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mp4",
        container: "mp4",
        streams: [{ index: 0, type: "VIDEO", codec: "H264" }],
      }],
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValue({
      sessionId: `web-${itemId}`,
      playSessionId: `lux-web:web-${itemId}`,
      sourceId: `${itemId}-source`,
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: { type: "DIRECT", ...plan } as never,
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={[`/watch/${itemId}`]}>
            <Routes><Route path="watch/:itemId" element={<PlayerPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    return container.querySelector("video") as HTMLVideoElement;
  }

  it("plays a remote HTTP STRM through the 302 proxy entry first and falls back to Lux then the origin", async () => {
    const video = await renderRemoteNativeStrm("remote-proxy-first", {
      url: "/api/v1/playback/sessions/web-remote-proxy-first/direct?expires=1900000000&signature=test",
      proxyUrl: "/Videos/remote-proxy-first/stream.mp4?MediaSourceId=remote-proxy-first-source",
    });
    expect(video.getAttribute("src")).toContain("/Videos/remote-proxy-first/stream.mp4");

    await act(async () => {
      video.dispatchEvent(new Event("error"));
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    expect(video.getAttribute("src")).toContain("/api/v1/playback/sessions/web-remote-proxy-first/direct");

    await act(async () => {
      video.dispatchEvent(new Event("error"));
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    expect(video.getAttribute("src")).toBe("https://media.example.test/video.mp4");
  });

  it("never re-visits a failed remembered candidate when walking remote STRM candidates", async () => {
    window.localStorage.setItem("lux.player.directCandidate", "lux");
    const video = await renderRemoteNativeStrm("remote-no-revisit", {
      url: "/api/v1/playback/sessions/web-remote-no-revisit/direct?expires=1900000000&signature=test",
      proxyUrl: "/Videos/remote-no-revisit/stream.mp4?MediaSourceId=remote-no-revisit-source",
    });
    const visited: Array<string | null> = [video.getAttribute("src")];
    expect(visited[0]).toContain("/api/v1/playback/sessions/web-remote-no-revisit/direct");

    await act(async () => {
      video.dispatchEvent(new Event("error"));
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    visited.push(video.getAttribute("src"));
    expect(visited[1]).toContain("/Videos/remote-no-revisit/stream.mp4");
    expect(window.localStorage.getItem("lux.player.directCandidate")).toBeNull();

    await act(async () => {
      video.dispatchEvent(new Event("error"));
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    visited.push(video.getAttribute("src"));
    expect(visited[2]).toBe("https://media.example.test/video.mp4");

    // All three candidates visited at most once each; `lux` was never re-visited.
    expect(new Set(visited).size).toBe(3);
  });

  const proxyPlan = (id: string) => ({
    url: `/api/v1/playback/sessions/web-${id}/direct?expires=1900000000&signature=test`,
    proxyUrl: `/Videos/${id}/stream.mp4?MediaSourceId=${id}-source`,
  });

  it("remembers the candidate kind that delivered metadata and starts from it next time", async () => {
    const video = await renderRemoteNativeStrm("remote-remember", proxyPlan("remote-remember"));
    await act(async () => video.dispatchEvent(new Event("loadedmetadata")));
    expect(window.localStorage.getItem("lux.player.directCandidate")).toBe("proxy");
    expect(Object.values(window.localStorage).join("")).not.toContain("/Videos/");

    act(() => root?.unmount());
    root = undefined;
    container?.remove();
    window.localStorage.setItem("lux.player.directCandidate", "lux");
    const next = await renderRemoteNativeStrm("remote-remember", proxyPlan("remote-remember"));
    expect(next.getAttribute("src")).toContain("/api/v1/playback/sessions/web-remote-remember/direct");
  });

  it("moves to the next candidate when metadata does not arrive in time", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const video = await renderRemoteNativeStrm("remote-timeout", proxyPlan("remote-timeout"));
      expect(video.getAttribute("src")).toContain("/Videos/remote-timeout/stream.mp4");
      await act(async () => {
        await vi.advanceTimersByTimeAsync(8_100);
      });
      expect(video.getAttribute("src")).toContain("/api/v1/playback/sessions/web-remote-timeout/direct");
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the origin URL for a remote HTTP STRM when the plan has no proxy entry", async () => {
    const video = await renderRemoteNativeStrm("remote-no-proxy", {
      url: "/api/v1/playback/sessions/web-remote-no-proxy/direct?expires=1900000000&signature=test",
    });
    expect(video.getAttribute("src")).toBe("https://media.example.test/video.mp4");
  });

  it("keeps native playback and the selected option when the remote codec pair cannot enter MSE", async () => {
    vi.mocked(shouldUseClientHevc).mockResolvedValue(false);
    vi.mocked(shouldUseClientMkv).mockResolvedValue(false);
    vi.mocked(api.item).mockResolvedValue({
      id: "remote-mkv-eac3",
      title: "远程 HEVC E-AC-3",
      itemType: "MOVIE",
      mediaSources: [{
        id: "remote-mkv-eac3-source",
        isDefault: true,
        sourceKind: "STRM_URL",
        externalUrl: "https://media.example.test/video.mkv",
        container: "mkv",
        streams: [
          { index: 0, type: "VIDEO", codec: "HEVC" },
          { index: 1, type: "AUDIO", codec: "EAC3" },
          { index: 2, type: "SUBTITLE", codec: "ASS" },
        ],
      }],
    });
    vi.mocked(api.createWebPlaybackSession).mockResolvedValue({
      sessionId: "web-remote-mkv-eac3",
      playSessionId: "lux-web:web-remote-mkv-eac3",
      sourceId: "remote-mkv-eac3-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-remote-mkv-eac3/direct?expires=1900000000&signature=test",
        proxyUrl: "/Videos/remote-mkv-eac3/stream.mkv?MediaSourceId=remote-mkv-eac3-source",
        rangeUrl: "/api/v1/playback/sessions/web-remote-mkv-eac3/range?expires=1900000000&signature=test",
      },
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/remote-mkv-eac3"]}>
            <Routes><Route path="watch/:itemId" element={<PlayerPage />} /></Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
      await new Promise((resolve) => setTimeout(resolve, 25));
    });
    const settings = container.querySelector<HTMLButtonElement>('[aria-label="字幕"]');
    await act(async () => settings?.click());
    if (luxCombobox(container, "选择字幕")) {
      const captionChoices = await luxOptions(container, "选择字幕");
      await chooseLuxOptionByValue(container, "选择字幕", captionChoices[1]?.value ?? "");
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 25));
      });
    }

    expect(container.textContent).not.toContain("播放器引擎失败");
  });

  it("retries a Direct Play engine failure once server-side before the safe guidance", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-fallback"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video).not.toBeNull();
    await act(async () => video?.dispatchEvent(new Event("error")));
    // A Direct Play engine failure now retries once server-side, so the failure screen must not
    // appear after the first error.
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 40));
    });
    expect(container?.textContent).not.toContain("播放器引擎失败");
    // The mocked server keeps planning Direct Play, so the second error has no fallback left.
    const retriedVideo = container.querySelector<HTMLVideoElement>("video");
    await act(async () => retriedVideo?.dispatchEvent(new Event("error")));
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 40));
    });

    expect(container?.textContent).toContain("播放器引擎失败");
    expect(container?.textContent).not.toContain("MSE SourceBuffer append failed");
  });

  it("updates the degraded status when fallback throughput arrives after first playback is ready", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-fallback"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    expect(video).not.toBeNull();
    await act(async () => video?.dispatchEvent(new CustomEvent("lux:playback-performance", {
      detail: { mediaDurationMs: 2_000, processingDurationMs: 8_000, speedX: 0.25, realtime: false },
    })));

    expect(container?.textContent).toContain("客户端解码速度低于实时");
    expect(container?.textContent).toContain("0.25×");
  });

  it("updates the seekable duration when fallback metadata finishes after canplay", async () => {
    fallbackState.snapshotDuration = null;
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/watch/movie-fallback"]}>
            <Routes>
              <Route path="watch/:itemId" element={<PlayerPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 25));
    });

    const video = container.querySelector<HTMLVideoElement>("video");
    const timeline = container.querySelector<HTMLElement>("[role='slider'][aria-label='播放进度']");
    expect(video).not.toBeNull();
    expect(timeline?.getAttribute("aria-valuemax")).toBe("0");

    await act(async () => video?.dispatchEvent(new Event("canplay")));
    expect(timeline?.getAttribute("aria-valuemax")).toBe("0");

    fallbackState.snapshotDuration = 8;
    await act(async () => video?.dispatchEvent(new Event("durationchange")));

    expect(timeline?.getAttribute("aria-valuemax")).toBe("8");
  });
});
