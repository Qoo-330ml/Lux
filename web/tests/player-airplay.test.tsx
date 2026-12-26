// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PlayerPage } from "../src/features/player/PlayerPage";
import { usePlayerAirPlay } from "../src/features/player/components/player-airplay";
import { api } from "../src/lib/api/client";
import { mockPlaybackBootstrap } from "./player-test-helpers";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function AirPlayHarness({ video, lifecycleKey }: { video: HTMLVideoElement | null; lifecycleKey: string }) {
  const { available, showPicker } = usePlayerAirPlay(video, lifecycleKey);
  return available ? <button type="button" aria-label="AirPlay" onClick={showPicker}>AirPlay</button> : null;
}

describe("LuxPlayer AirPlay capability gate", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;
  let availabilityDescriptor: PropertyDescriptor | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    if (availabilityDescriptor) {
      Object.defineProperty(window, "WebKitPlaybackTargetAvailabilityEvent", availabilityDescriptor);
    } else {
      delete (window as Window & { WebKitPlaybackTargetAvailabilityEvent?: unknown }).WebKitPlaybackTargetAvailabilityEvent;
    }
  });

  it("waits for an available target, calls the current video picker, and hides when unavailable", async () => {
    availabilityDescriptor = Object.getOwnPropertyDescriptor(window, "WebKitPlaybackTargetAvailabilityEvent");
    Object.defineProperty(window, "WebKitPlaybackTargetAvailabilityEvent", {
      configurable: true,
      value: function WebKitPlaybackTargetAvailabilityEvent() { return undefined; },
    });
    const video = document.createElement("video");
    const showPicker = vi.fn();
    Object.defineProperty(video, "webkitShowPlaybackTargetPicker", { configurable: true, value: showPicker });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(<AirPlayHarness video={video} lifecycleKey="source-1" />);
    });
    expect(container.querySelector("[aria-label='AirPlay']")).toBeNull();

    await act(async () => {
      video.dispatchEvent(Object.assign(new Event("webkitplaybacktargetavailabilitychanged"), { availability: "available" }));
    });
    const button = container.querySelector<HTMLButtonElement>("[aria-label='AirPlay']");
    expect(button).not.toBeNull();
    await act(async () => button?.click());
    expect(showPicker).toHaveBeenCalledTimes(1);

    await act(async () => {
      video.dispatchEvent(Object.assign(new Event("webkitplaybacktargetavailabilitychanged"), { availability: "not-available" }));
    });
    expect(container.querySelector("[aria-label='AirPlay']")).toBeNull();
  });

  it("removes the old availability listener when the playback lifecycle changes", async () => {
    availabilityDescriptor = Object.getOwnPropertyDescriptor(window, "WebKitPlaybackTargetAvailabilityEvent");
    Object.defineProperty(window, "WebKitPlaybackTargetAvailabilityEvent", {
      configurable: true,
      value: function WebKitPlaybackTargetAvailabilityEvent() { return undefined; },
    });
    const firstVideo = document.createElement("video");
    const secondVideo = document.createElement("video");
    for (const video of [firstVideo, secondVideo]) {
      Object.defineProperty(video, "webkitShowPlaybackTargetPicker", { configurable: true, value: vi.fn() });
    }
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root?.render(<AirPlayHarness video={firstVideo} lifecycleKey="source-1" />));
    await act(async () => root?.render(<AirPlayHarness video={secondVideo} lifecycleKey="source-2" />));
    await act(async () => {
      firstVideo.dispatchEvent(Object.assign(new Event("webkitplaybacktargetavailabilitychanged"), { availability: "available" }));
    });
    expect(container.querySelector("[aria-label='AirPlay']")).toBeNull();
    await act(async () => {
      secondVideo.dispatchEvent(Object.assign(new Event("webkitplaybacktargetavailabilitychanged"), { availability: "available" }));
    });
    expect(container.querySelector("[aria-label='AirPlay']")).not.toBeNull();
  });

  it("renders only one AirPlay button in PlayerPage (in the top bar) without duplicating it in controls", async () => {
    availabilityDescriptor = Object.getOwnPropertyDescriptor(window, "WebKitPlaybackTargetAvailabilityEvent");
    Object.defineProperty(window, "WebKitPlaybackTargetAvailabilityEvent", {
      configurable: true,
      value: function WebKitPlaybackTargetAvailabilityEvent() { return undefined; },
    });
    mockPlaybackBootstrap();
    vi.spyOn(api, "item").mockResolvedValue({
      id: "airplay-movie",
      title: "AirPlay Test",
      itemType: "MOVIE",
      mediaSources: [{
        id: "airplay-source",
        isDefault: true,
        sourceKind: "LOCAL_FILE",
        container: "mp4",
        streams: [{ index: 0, type: "VIDEO", codec: "H264" }],
      }],
    });
    vi.spyOn(api, "playback").mockResolvedValue({
      positionTicks: 0,
      isPlayed: false,
      state: null,
      isPaused: false,
    });
    vi.spyOn(api, "createWebPlaybackSession").mockResolvedValue({
      sessionId: "web-airplay",
      playSessionId: "lux-web:web-airplay",
      sourceId: "airplay-source",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: {
        type: "DIRECT",
        url: "/api/v1/playback/sessions/web-airplay/direct?expires=1900000000&signature=test",
      },
    });
    vi.spyOn(api, "webPlaybackEvent").mockResolvedValue({ accepted: true, duplicate: false, stale: false });
    vi.spyOn(api, "stopWebPlaybackSession").mockResolvedValue(undefined);
    vi.spyOn(api, "progress").mockResolvedValue(undefined);
    vi.spyOn(HTMLMediaElement.prototype, "load").mockImplementation(() => undefined);
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockImplementation(() => undefined);

    const origPicker = Object.getOwnPropertyDescriptor(
      HTMLVideoElement.prototype,
      "webkitShowPlaybackTargetPicker",
    );
    Object.defineProperty(HTMLVideoElement.prototype, "webkitShowPlaybackTargetPicker", {
      configurable: true,
      value: vi.fn(),
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    try {
      await act(async () => {
        root?.render(
          <QueryClientProvider client={queryClient}>
            <MemoryRouter initialEntries={["/watch/airplay-movie"]}>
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
      await act(async () => {
        video?.dispatchEvent(
          Object.assign(new Event("webkitplaybacktargetavailabilitychanged"), { availability: "available" }),
        );
      });

      const buttons = container.querySelectorAll("[aria-label='AirPlay']");
      expect(buttons).toHaveLength(1);
      expect(buttons[0]?.closest(".lux-player-topbar")).not.toBeNull();
      expect(buttons[0]?.closest(".lux-player-controls")).toBeNull();
    } finally {
      if (origPicker) {
        Object.defineProperty(HTMLVideoElement.prototype, "webkitShowPlaybackTargetPicker", origPicker);
      } else {
        delete (HTMLVideoElement.prototype as HTMLVideoElement & { webkitShowPlaybackTargetPicker?: unknown }).webkitShowPlaybackTargetPicker;
      }
      vi.restoreAllMocks();
    }
  });
});
