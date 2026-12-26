// @vitest-environment jsdom

import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  usePlayerPlaybackControls,
  type PlayerPlaybackControls,
} from "../src/features/player/usePlayerPlaybackControls";
import {
  usePlayerKeyboardShortcuts,
} from "../src/features/player/usePlayerKeyboardShortcuts";
import {
  usePlayerTimelineScrubber,
  type PlayerTimelineScrubber,
} from "../src/features/player/usePlayerTimelineScrubber";
import { usePlayerControlsVisibility } from "../src/features/player/usePlayerControlsVisibility";
import type { LuxPlayerRuntime } from "../src/features/player/core/player-runtime";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let container: HTMLDivElement | undefined;
let root: Root | undefined;

afterEach(() => {
  vi.useRealTimers();
  if (root) act(() => root?.unmount());
  root = undefined;
  container?.remove();
  container = undefined;
  vi.restoreAllMocks();
});

function fakeVideo(options: {
  paused?: boolean;
  currentTime?: number;
  duration?: number;
} = {}) {
  const video = document.createElement("video");
  Object.defineProperties(video, {
    paused: { configurable: true, value: options.paused ?? true },
    ended: { configurable: true, value: false },
    currentTime: { configurable: true, writable: true, value: options.currentTime ?? 0 },
    duration: { configurable: true, value: options.duration ?? 100 },
    volume: { configurable: true, writable: true, value: 1 },
    muted: { configurable: true, writable: true, value: false },
    playbackRate: { configurable: true, writable: true, value: 1 },
  });
  vi.spyOn(video, "play").mockResolvedValue(undefined);
  vi.spyOn(video, "pause").mockImplementation(() => undefined);
  return video;
}

type HarnessOptions = {
  video: HTMLVideoElement;
  progressBar?: HTMLElement | null;
  runtime?: Partial<LuxPlayerRuntime> | null;
  showInfo?: boolean;
  showSettings?: boolean;
  trackMenuOpen?: boolean;
  autoPlayNextOpen?: boolean;
  navigate?: (delta: number) => void;
};

function mountHarness(options: HarnessOptions) {
  const state: {
    controls?: PlayerPlaybackControls;
    scrubber?: PlayerTimelineScrubber;
    currentTime: number;
    volume: number;
    seekTo: (seconds: number) => void;
    setShowInfo: ReturnType<typeof vi.fn>;
    setShowSettings: ReturnType<typeof vi.fn>;
    closeTrackMenu: ReturnType<typeof vi.fn>;
    cancelAutoPlayNext: ReturnType<typeof vi.fn>;
    setIsPointerInteracting: ReturnType<typeof vi.fn>;
    isDraggingScrubberRef?: { current: boolean };
  } = {
    currentTime: 0,
    volume: 1,
    seekTo: () => undefined,
    setShowInfo: vi.fn(),
    setShowSettings: vi.fn(),
    closeTrackMenu: vi.fn(),
    cancelAutoPlayNext: vi.fn(),
    setIsPointerInteracting: vi.fn(),
  };
  const videoRef = { current: options.video };
  const runtimeRef = { current: (options.runtime ?? null) as LuxPlayerRuntime | null };
  const progressBarRef = { current: (options.progressBar ?? null) as HTMLDivElement | null };

  function Harness() {
    const controls = usePlayerPlaybackControls({
      videoRef,
      runtimeRef,
      playerContainerRef: { current: container ?? null },
      duration: 100,
      setCurrentTime: (seconds) => {
        state.currentTime = seconds;
      },
    });
    state.controls = controls;
    const scrubber = usePlayerTimelineScrubber({
      progressBarRef,
      duration: 100,
      seekTo: controls.seekTo,
      seekRelative: controls.seekRelative,
      setIsPointerInteracting: state.setIsPointerInteracting as (value: boolean) => void,
      resetControlsTimeout: () => undefined,
    });
    state.scrubber = scrubber;
    state.isDraggingScrubberRef = scrubber.isDraggingScrubberRef;
    usePlayerKeyboardShortcuts({
      changeVolume: controls.changeVolume,
      itemId: "movie-1",
      navigate: (options.navigate ?? (() => undefined)) as never,
      resetControlsTimeout: () => undefined,
      seekRelative: controls.seekRelative,
      setShowInfo: state.setShowInfo as never,
      setShowSettings: state.setShowSettings as never,
      closeTrackMenu: state.closeTrackMenu as never,
      cancelAutoPlayNext: state.cancelAutoPlayNext as never,
      showInfo: options.showInfo ?? false,
      showSettings: options.showSettings ?? false,
      trackMenuOpen: options.trackMenuOpen ?? false,
      autoPlayNextOpen: options.autoPlayNextOpen ?? false,
      toggleFullscreen: controls.toggleFullscreen,
      toggleMute: controls.toggleMute,
      togglePlayPause: controls.togglePlayPause,
      volume: controls.volume,
    });
    return null;
  }

  if (root) act(() => root?.unmount());
  container?.remove();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  act(() => root?.render(<Harness />));
  return { state, videoRef, runtimeRef, progressBarRef };
}

function keydown(key: string, init: KeyboardEventInit = {}) {
  act(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { key, cancelable: true, bubbles: true, ...init }));
  });
}

describe("usePlayerPlaybackControls", () => {
  it("plays a paused video and pauses a playing one", async () => {
    const video = fakeVideo({ paused: true });
    const { state } = mountHarness({ video });

    await act(async () => state.controls?.togglePlayPause());
    expect(video.play).toHaveBeenCalledTimes(1);

    const playing = fakeVideo({ paused: false });
    const second = mountHarness({ video: playing });
    act(() => second.state.controls?.togglePlayPause());
    expect(playing.pause).toHaveBeenCalledTimes(1);
  });

  it("swallows a rejected video.play() promise cleanly without unhandled rejections", async () => {
    const video = fakeVideo({ paused: true });
    vi.mocked(video.play).mockRejectedValueOnce(new DOMException("NotAllowed", "NotAllowedError"));
    const unhandled = vi.fn();
    process.on("unhandledRejection", unhandled);
    try {
      const { state } = mountHarness({ video });
      await act(async () => {
        state.controls?.togglePlayPause();
        await Promise.resolve();
      });
      expect(video.play).toHaveBeenCalledTimes(1);
      expect(unhandled).not.toHaveBeenCalled();
    } finally {
      process.off("unhandledRejection", unhandled);
    }
  });

  it("seeks through the runtime when one is attached and clamps the target", () => {
    const video = fakeVideo({ currentTime: 0, duration: 100 });
    const seek = vi.fn();
    const { state } = mountHarness({ video, runtime: { seek } });

    act(() => state.controls?.seekTo(50));
    expect(seek).toHaveBeenLastCalledWith(50);
    expect(video.currentTime).toBe(0);

    act(() => state.controls?.seekTo(-10));
    expect(seek).toHaveBeenLastCalledWith(0);
    act(() => state.controls?.seekTo(500));
    expect(seek).toHaveBeenLastCalledWith(100);

    act(() => state.controls?.seekRelative(15));
    expect(seek).toHaveBeenLastCalledWith(15);
  });

  it("falls back to the video element without a runtime", () => {
    const video = fakeVideo({ currentTime: 12, duration: 100 });
    const { state } = mountHarness({ video, runtime: null });

    act(() => state.controls?.seekTo(30));
    expect(video.currentTime).toBe(30);
    act(() => state.controls?.seekRelative(-5));
    expect(video.currentTime).toBe(25);
  });

  it("clamps volume, mutes at zero and toggles mute", () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video });

    act(() => state.controls?.changeVolume(0));
    expect(state.controls?.volume).toBe(0);
    expect(state.controls?.isMuted).toBe(true);
    expect(video.muted).toBe(true);

    act(() => state.controls?.changeVolume(1.5));
    expect(state.controls?.volume).toBe(1);
    expect(state.controls?.isMuted).toBe(false);
    expect(video.volume).toBe(1);

    act(() => state.controls?.toggleMute());
    expect(state.controls?.isMuted).toBe(true);
    expect(video.muted).toBe(true);
  });

  it("restores the last non-zero volume when unmuting from volume 0 and avoids float drift", () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video });

    act(() => state.controls?.changeVolume(0.6));
    expect(state.controls?.volume).toBe(0.6);
    act(() => state.controls?.changeVolume(0));
    expect(state.controls?.volume).toBe(0);
    expect(state.controls?.isMuted).toBe(true);

    // Unmuting from 0 restores the previous audible volume instead of staying silent at 0.
    act(() => state.controls?.toggleMute());
    expect(state.controls?.isMuted).toBe(false);
    expect(state.controls?.volume).toBe(0.6);
    expect(video.volume).toBe(0.6);
    expect(video.muted).toBe(false);

    // Repeated 0.05 steps must land cleanly on exact decimals and reach exact 0 to mute.
    act(() => state.controls?.changeVolume(0.3));
    for (let step = 0; step < 6; step += 1) {
      act(() => state.controls?.changeVolume((state.controls?.volume ?? 0) - 0.05));
    }
    expect(state.controls?.volume).toBe(0);
    expect(state.controls?.isMuted).toBe(true);
  });

  it("ignores seekTo when duration is non-finite or zero instead of jumping to 0", () => {
    const video = fakeVideo({ currentTime: 24, duration: Number.POSITIVE_INFINITY });
    const seek = vi.fn();
    let controls: PlayerPlaybackControls | undefined;
    const videoRef = { current: video };
    const runtimeRef = { current: { seek } as unknown as LuxPlayerRuntime };

    function UnknownDurationHarness() {
      controls = usePlayerPlaybackControls({
        videoRef,
        runtimeRef,
        playerContainerRef: { current: container ?? null },
        duration: Number.NaN,
        setCurrentTime: () => undefined,
      });
      return null;
    }

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    act(() => root?.render(<UnknownDurationHarness />));

    act(() => controls?.seekTo(34));
    act(() => controls?.seekRelative(10));
    expect(seek).not.toHaveBeenCalled();
    expect(video.currentTime).toBe(24);
  });

  it("applies the playback rate to the element and reapplies speed/volume/mute on media reload", () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video });

    act(() => {
      state.controls?.changePlaybackRate(1.5);
      state.controls?.changeVolume(0.4);
      state.controls?.toggleMute();
    });
    expect(video.playbackRate).toBe(1.5);
    expect(video.volume).toBe(0.4);
    expect(video.muted).toBe(true);

    // Simulate the browser resetting element playbackRate on a new media source load.
    video.playbackRate = 1;
    video.volume = 1;
    video.muted = false;
    act(() => {
      video.dispatchEvent(new Event("loadedmetadata"));
    });
    expect(video.playbackRate).toBe(1.5);
    expect(video.volume).toBe(0.4);
    expect(video.muted).toBe(true);
  });

  it("toggles fullscreen and picture-in-picture", async () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video });
    let fullscreenElement: Element | null = null;
    Object.defineProperty(document, "fullscreenElement", {
      configurable: true,
      get: () => fullscreenElement,
    });
    const exitFullscreen = vi.fn(async () => {
      fullscreenElement = null;
    });
    const requestFullscreen = vi.fn(async () => {
      fullscreenElement = document.body;
    });
    Object.defineProperty(document, "exitFullscreen", { configurable: true, value: exitFullscreen });
    Object.defineProperty(HTMLElement.prototype, "requestFullscreen", {
      configurable: true,
      value: requestFullscreen,
    });
    const requestContainerFullscreen = vi.spyOn(container as HTMLDivElement, "requestFullscreen");

    await act(async () => state.controls?.toggleFullscreen());
    expect(requestContainerFullscreen).toHaveBeenCalledTimes(1);
    await act(async () => state.controls?.toggleFullscreen());
    expect(exitFullscreen).toHaveBeenCalledTimes(1);

    Object.defineProperty(document, "pictureInPictureEnabled", { configurable: true, value: true });
    let pictureInPictureElement: Element | null = null;
    Object.defineProperty(document, "pictureInPictureElement", {
      configurable: true,
      get: () => pictureInPictureElement,
    });
    const exitPictureInPicture = vi.fn(async () => {
      pictureInPictureElement = null;
    });
    Object.defineProperty(document, "exitPictureInPicture", { configurable: true, value: exitPictureInPicture });
    Object.defineProperty(video, "requestPictureInPicture", {
      configurable: true,
      value: async () => {
        pictureInPictureElement = video;
      },
    });
    const requestPictureInPicture = vi.spyOn(video, "requestPictureInPicture");
    await act(async () => state.controls?.togglePictureInPicture());
    expect(requestPictureInPicture).toHaveBeenCalledTimes(1);
    await act(async () => state.controls?.togglePictureInPicture());
    expect(exitPictureInPicture).toHaveBeenCalledTimes(1);
  });

  it("supports WebKit container and iOS video fullscreen fallbacks without throwing", async () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video });
    const containerEl = container as HTMLDivElement & {
      requestFullscreen?: () => Promise<void>;
      webkitRequestFullscreen?: () => void;
    };
    const webkitDoc = document as Document & {
      webkitFullscreenElement?: Element | null;
      webkitExitFullscreen?: () => void;
    };
    const origRequest = Object.getOwnPropertyDescriptor(HTMLElement.prototype, "requestFullscreen");
    const origExit = Object.getOwnPropertyDescriptor(document, "exitFullscreen");

    try {
      Object.defineProperty(HTMLElement.prototype, "requestFullscreen", { configurable: true, value: undefined });
      Object.defineProperty(document, "exitFullscreen", { configurable: true, value: undefined });
      let webkitEl: Element | null = null;
      Object.defineProperty(webkitDoc, "webkitFullscreenElement", {
        configurable: true,
        get: () => webkitEl,
      });
      const webkitEnter = vi.fn(() => {
        webkitEl = containerEl;
        document.dispatchEvent(new Event("webkitfullscreenchange"));
      });
      const webkitExit = vi.fn(() => {
        webkitEl = null;
        document.dispatchEvent(new Event("webkitfullscreenchange"));
      });
      containerEl.webkitRequestFullscreen = webkitEnter;
      webkitDoc.webkitExitFullscreen = webkitExit;

      await act(async () => state.controls?.toggleFullscreen());
      expect(webkitEnter).toHaveBeenCalledTimes(1);
      expect(state.controls?.isFullscreen).toBe(true);

      await act(async () => state.controls?.toggleFullscreen());
      expect(webkitExit).toHaveBeenCalledTimes(1);
      expect(state.controls?.isFullscreen).toBe(false);

      // iOS Safari fallback when container lacks both standard and webkit requestFullscreen.
      containerEl.webkitRequestFullscreen = undefined;
      const webkitVideo = video as HTMLVideoElement & {
        webkitDisplayingFullscreen?: boolean;
        webkitEnterFullscreen?: () => void;
        webkitExitFullscreen?: () => void;
      };
      let iosFullscreen = false;
      Object.defineProperty(webkitVideo, "webkitDisplayingFullscreen", {
        configurable: true,
        get: () => iosFullscreen,
      });
      const iosEnter = vi.fn(() => {
        iosFullscreen = true;
        video.dispatchEvent(new Event("webkitbeginfullscreen"));
      });
      const iosExit = vi.fn(() => {
        iosFullscreen = false;
        video.dispatchEvent(new Event("webkitendfullscreen"));
      });
      webkitVideo.webkitEnterFullscreen = iosEnter;
      webkitVideo.webkitExitFullscreen = iosExit;

      await act(async () => state.controls?.toggleFullscreen());
      expect(iosEnter).toHaveBeenCalledTimes(1);
      expect(state.controls?.isFullscreen).toBe(true);

      await act(async () => state.controls?.toggleFullscreen());
      expect(iosExit).toHaveBeenCalledTimes(1);
      expect(state.controls?.isFullscreen).toBe(false);

      // Unsupported browser with no fullscreen API at all must be a safe no-op.
      webkitVideo.webkitEnterFullscreen = undefined;
      expect(() => act(() => state.controls?.toggleFullscreen())).not.toThrow();
    } finally {
      if (origRequest) Object.defineProperty(HTMLElement.prototype, "requestFullscreen", origRequest);
      if (origExit) Object.defineProperty(document, "exitFullscreen", origExit);
      delete webkitDoc.webkitFullscreenElement;
      delete webkitDoc.webkitExitFullscreen;
    }
  });
});

describe("usePlayerKeyboardShortcuts", () => {
  it("maps the player shortcuts to playback actions", () => {
    const video = fakeVideo({ paused: true, currentTime: 20 });
    const seek = vi.fn();
    const { state } = mountHarness({ video, runtime: { seek } });

    act(() => state.controls?.togglePlayPause());
    expect(video.play).toHaveBeenCalled();

    keydown(" ");
    expect(video.play).toHaveBeenCalledTimes(2);
    keydown("ArrowLeft");
    expect(seek).toHaveBeenLastCalledWith(10);
    keydown("ArrowRight");
    expect(seek).toHaveBeenLastCalledWith(30);
    keydown("ArrowUp");
    expect(state.controls?.volume).toBe(1);
    keydown("m");
    expect(state.controls?.isMuted).toBe(true);
  });

  it("ignores typing targets", () => {
    const video = fakeVideo({ paused: true });
    mountHarness({ video });
    const input = document.createElement("input");
    document.body.append(input);
    act(() => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
    });
    expect(video.play).not.toHaveBeenCalled();
    input.remove();
  });

  it("closes the info panel first on Escape", () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video, showInfo: true, showSettings: true });
    keydown("Escape");
    expect(state.setShowInfo).toHaveBeenCalledWith(false);
    expect(state.setShowSettings).not.toHaveBeenCalled();
  });

  it("closes the settings panel on Escape when info is closed", () => {
    const video = fakeVideo();
    const { state } = mountHarness({ video, showInfo: false, showSettings: true });
    keydown("Escape");
    expect(state.setShowSettings).toHaveBeenCalledWith(false);
  });

  it("cancels an open auto-play-next countdown card on Escape before closing other UI or leaving", () => {
    const video = fakeVideo();
    const navigate = vi.fn();
    const { state } = mountHarness({
      video,
      autoPlayNextOpen: true,
      trackMenuOpen: true,
      showInfo: true,
      showSettings: true,
      navigate,
    });
    keydown("Escape");
    expect(state.cancelAutoPlayNext).toHaveBeenCalledTimes(1);
    expect(state.closeTrackMenu).not.toHaveBeenCalled();
    expect(state.setShowInfo).not.toHaveBeenCalled();
    expect(state.setShowSettings).not.toHaveBeenCalled();
    expect(navigate).not.toHaveBeenCalled();

    const input = document.createElement("input");
    document.body.append(input);
    act(() => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(state.cancelAutoPlayNext).toHaveBeenCalledTimes(2);
    expect(state.setShowSettings).not.toHaveBeenCalled();
    input.remove();
  });

  it("ignores modifier-key shortcuts, respects Space on focused buttons, and lets Escape close overlays from inputs", () => {
    const video = fakeVideo({ paused: true });
    const { state } = mountHarness({ video, showSettings: true });

    keydown("f", { metaKey: true });
    keydown("k", { ctrlKey: true });
    keydown("m", { altKey: true });
    expect(video.play).not.toHaveBeenCalled();
    expect(state.controls?.isMuted).toBe(false);

    const btn = document.createElement("button");
    document.body.append(btn);
    act(() => {
      btn.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
    });
    expect(video.play).not.toHaveBeenCalled();
    btn.remove();

    const input = document.createElement("input");
    document.body.append(input);
    act(() => {
      input.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(state.setShowSettings).toHaveBeenCalledWith(false);
    input.remove();
  });

  it("ignores Escape and shortcuts during IME composition", () => {
    const video = fakeVideo({ paused: true });
    const { state } = mountHarness({ video, showSettings: true });
    const input = document.createElement("input");
    document.body.append(input);

    const composingEscape = new KeyboardEvent("keydown", {
      key: "Escape",
      bubbles: true,
      cancelable: true,
      isComposing: true,
    });
    act(() => {
      input.dispatchEvent(composingEscape);
    });
    expect(state.setShowSettings).not.toHaveBeenCalled();

    const keyCode229Escape = new KeyboardEvent("keydown", {
      key: "Escape",
      bubbles: true,
      cancelable: true,
    });
    Object.defineProperty(keyCode229Escape, "keyCode", { value: 229 });
    act(() => {
      input.dispatchEvent(keyCode229Escape);
    });
    expect(state.setShowSettings).not.toHaveBeenCalled();

    const composingSpace = new KeyboardEvent("keydown", {
      key: " ",
      bubbles: true,
      cancelable: true,
      isComposing: true,
    });
    act(() => {
      window.dispatchEvent(composingSpace);
    });
    expect(video.play).not.toHaveBeenCalled();
    input.remove();
  });

  it("pauses controls auto-hide while buffering and resumes auto-hide after buffering clears", () => {
    vi.useFakeTimers();
    const host = document.createElement("div");
    document.body.append(host);
    const localRoot = createRoot(host);
    let setBufferingState: (next: boolean) => void = () => undefined;

    function BufferingVisibilityProbe() {
      const [buffering, setBuffering] = useState(true);
      setBufferingState = setBuffering;
      const { controlsVisible } = usePlayerControlsVisibility({
        playing: true,
        buffering,
        showSettings: false,
        isPointerInteracting: false,
      });
      return <output data-visible={controlsVisible ? "true" : "false"} />;
    }

    try {
      act(() => localRoot.render(<BufferingVisibilityProbe />));
      act(() => vi.advanceTimersByTime(10_000));
      expect(host.querySelector("output")?.getAttribute("data-visible")).toBe("true");

      act(() => setBufferingState(false));
      act(() => vi.advanceTimersByTime(2_999));
      expect(host.querySelector("output")?.getAttribute("data-visible")).toBe("true");

      act(() => vi.advanceTimersByTime(1));
      expect(host.querySelector("output")?.getAttribute("data-visible")).toBe("false");
    } finally {
      act(() => localRoot.unmount());
      host.remove();
    }
  });

  it("allows Space on timeline sliders and range inputs while letting range inputs keep Arrow keys", () => {
    const video = fakeVideo({ paused: true, currentTime: 20 });
    const seek = vi.fn();
    const { state } = mountHarness({ video, runtime: { seek } });

    const slider = document.createElement("div");
    slider.setAttribute("role", "slider");
    document.body.append(slider);
    act(() => {
      slider.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
    });
    expect(video.play).toHaveBeenCalledTimes(1);
    slider.remove();

    const range = document.createElement("input");
    range.type = "range";
    document.body.append(range);
    act(() => {
      range.dispatchEvent(new KeyboardEvent("keydown", { key: " ", bubbles: true, cancelable: true }));
      range.dispatchEvent(new KeyboardEvent("keydown", { key: "m", bubbles: true, cancelable: true }));
      range.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true, cancelable: true }));
      range.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowUp", bubbles: true, cancelable: true }));
    });
    expect(video.play).toHaveBeenCalledTimes(2);
    expect(state.controls?.isMuted).toBe(true);
    expect(seek).not.toHaveBeenCalled();
    range.remove();
  });

  it("blurs focused controls inside the player container when controls auto-hide", () => {
    vi.useFakeTimers();
    const host = document.createElement("div");
    document.body.append(host);
    const localRoot = createRoot(host);
    let innerBtn: HTMLButtonElement | null = null;

    function VisibilityProbe() {
      const boxRef = { current: null as HTMLDivElement | null };
      const { controlsVisible } = usePlayerControlsVisibility({
        playing: true,
        showSettings: false,
        isPointerInteracting: false,
        containerRef: boxRef,
      });
      return (
        <div ref={(node) => { boxRef.current = node; }} data-visible={controlsVisible ? "true" : "false"}>
          <button ref={(node) => { innerBtn = node; }} type="button">静音</button>
        </div>
      );
    }

    try {
      act(() => localRoot.render(<VisibilityProbe />));
      innerBtn?.focus();
      expect(document.activeElement).toBe(innerBtn);

      act(() => vi.advanceTimersByTime(3_000));
      expect(document.activeElement).not.toBe(innerBtn);
    } finally {
      act(() => localRoot.unmount());
      host.remove();
    }
  });
});

describe("usePlayerKeyboardShortcuts listener lifecycle", () => {
  it("binds the window keydown listener once across re-renders", () => {
    const addEventListener = vi.spyOn(window, "addEventListener");
    const removeEventListener = vi.spyOn(window, "removeEventListener");
    const toggleMute = vi.fn();
    const navigate = vi.fn();
    let rerender: () => void = () => undefined;

    function Harness() {
      const [tick, setTick] = useState(0);
      rerender = () => setTick((value) => value + 1);
      // PlayerPage passes a fresh inline arrow for `navigate` on every render;
      // that must not re-bind the global listener.
      usePlayerKeyboardShortcuts({
        itemId: "movie-1",
        volume: 1,
        changeVolume: () => undefined,
        seekRelative: () => undefined,
        togglePlayPause: () => undefined,
        toggleMute,
        toggleFullscreen: () => undefined,
        resetControlsTimeout: () => undefined,
        showInfo: false,
        showSettings: false,
        setShowInfo: () => undefined,
        setShowSettings: () => undefined,
        navigate: (to) => navigate(to),
      });
      return <output data-testid="tick">{tick}</output>;
    }

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    act(() => root?.render(<Harness />));

    for (let index = 0; index < 5; index += 1) {
      act(() => rerender());
    }

    const keydownAdds = addEventListener.mock.calls.filter(([type]) => type === "keydown");
    const keydownRemoves = removeEventListener.mock.calls.filter(([type]) => type === "keydown");
    expect(keydownAdds).toHaveLength(1);
    expect(keydownRemoves).toHaveLength(0);

    keydown("m");
    expect(toggleMute).toHaveBeenCalledTimes(1);
  });
});

describe("usePlayerTimelineScrubber", () => {
  function progressBar() {
    const bar = document.createElement("div");
    vi.spyOn(bar, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      width: 100,
      height: 20,
      right: 100,
      bottom: 20,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    const capture = vi.fn();
    const release = vi.fn();
    Object.defineProperty(bar, "setPointerCapture", { configurable: true, value: capture });
    Object.defineProperty(bar, "hasPointerCapture", { configurable: true, value: () => true });
    Object.defineProperty(bar, "releasePointerCapture", { configurable: true, value: release });
    return { bar, capture, release };
  }

  function pointerEvent(
    type: "pointerdown" | "pointermove" | "pointerup" | "pointercancel",
    pointerId: number,
    clientX: number,
  ) {
    const event = new Event(type, { bubbles: true, cancelable: true });
    Object.defineProperties(event, {
      pointerId: { value: pointerId },
      pointerType: { value: "touch" },
      clientX: { value: clientX },
      clientY: { value: 0 },
    });
    return event;
  }

  it("captures the pointer, seeks while dragging and commits on pointerup", () => {
    const video = fakeVideo();
    const { bar, capture, release } = progressBar();
    const seek = vi.fn();
    const { state } = mountHarness({ video, progressBar: bar, runtime: { seek } });
    const scrubber = state.scrubber;
    if (!scrubber) throw new Error("scrubber was not mounted");

    act(() => {
      scrubber.handleScrubberPointerDown({
        pointerId: 1,
        pointerType: "touch",
        button: 0,
        clientX: 50,
      } as never);
    });
    expect(capture).toHaveBeenCalledWith(1);
    expect(seek).toHaveBeenLastCalledWith(50);
    expect(state.setIsPointerInteracting).toHaveBeenLastCalledWith(true);
    expect(state.isDraggingScrubberRef?.current).toBe(true);

    act(() => {
      scrubber.handleScrubberPointerMove({ pointerId: 2, clientX: 90 } as never);
    });
    expect(seek).toHaveBeenLastCalledWith(50);

    act(() => {
      scrubber.handleScrubberPointerMove({ pointerId: 1, clientX: 80 } as never);
    });
    expect(seek).toHaveBeenLastCalledWith(80);

    act(() => {
      scrubber.finishScrubberPointer({
        pointerId: 1,
        currentTarget: bar,
        clientX: 70,
      } as never, false);
    });
    expect(release).toHaveBeenCalledWith(1);
    expect(seek).toHaveBeenLastCalledWith(80);
    expect(state.setIsPointerInteracting).toHaveBeenLastCalledWith(false);
    expect(state.isDraggingScrubberRef?.current).toBe(false);

    act(() => {
      scrubber.handleScrubberPointerDown({
        pointerId: 3,
        pointerType: "mouse",
        button: 2,
        clientX: 10,
      } as never);
    });
    expect(capture).toHaveBeenCalledTimes(1);
  });

  it("exposes hover time and percent", () => {
    const video = fakeVideo();
    const { bar } = progressBar();
    const { state } = mountHarness({ video, progressBar: bar });
    const scrubber = state.scrubber;
    if (!scrubber) throw new Error("scrubber was not mounted");

    act(() => scrubber.handleScrubberMouseMove({ clientX: 25 } as never));
    expect(state.scrubber?.hoverPercent).toBe(25);
    expect(state.scrubber?.hoverTime).toBe(25);

    act(() => scrubber.handleScrubberMouseLeave());
    expect(state.scrubber?.hoverPercent).toBeNull();
    expect(state.scrubber?.hoverTime).toBeNull();
  });

  it("handles timeline keyboard seeks and stops propagation so window shortcuts do not double-seek", () => {
    const video = fakeVideo({ currentTime: 20 });
    const seek = vi.fn();
    const { state } = mountHarness({ video, runtime: { seek } });
    const scrubber = state.scrubber;
    if (!scrubber) throw new Error("scrubber was not mounted");

    const stopPropagation = vi.fn();
    act(() => scrubber.handleTimelineKeyDown({ key: "ArrowRight", preventDefault: vi.fn(), stopPropagation } as never));
    expect(seek).toHaveBeenLastCalledWith(25);
    expect(stopPropagation).toHaveBeenCalledTimes(1);
    act(() => scrubber.handleTimelineKeyDown({ key: "Home", preventDefault: vi.fn() } as never));
    expect(seek).toHaveBeenLastCalledWith(0);
    act(() => scrubber.handleTimelineKeyDown({ key: "End", preventDefault: vi.fn() } as never));
    expect(seek).toHaveBeenLastCalledWith(100);
  });

  it("resets drag interaction state on unmount when a scrub is still active", () => {
    const video = fakeVideo();
    const { bar } = progressBar();
    const { state } = mountHarness({ video, progressBar: bar });
    const scrubber = state.scrubber;
    if (!scrubber) throw new Error("scrubber was not mounted");

    act(() => {
      scrubber.handleScrubberPointerDown({
        pointerId: 9,
        pointerType: "mouse",
        button: 0,
        clientX: 40,
      } as never);
    });
    expect(state.isDraggingScrubberRef?.current).toBe(true);
    expect(state.setIsPointerInteracting).toHaveBeenLastCalledWith(true);

    act(() => root?.unmount());
    root = undefined;
    expect(state.isDraggingScrubberRef?.current).toBe(false);
    expect(state.setIsPointerInteracting).toHaveBeenLastCalledWith(false);
  });

  it("guards zero-width scrubber geometry against NaN or zero seeks", () => {
    const video = fakeVideo({ currentTime: 25, duration: 100 });
    const seek = vi.fn();
    const zeroBar = document.createElement("div");
    vi.spyOn(zeroBar, "getBoundingClientRect").mockReturnValue({
      left: 0,
      top: 0,
      width: 0,
      height: 20,
      right: 0,
      bottom: 20,
      x: 0,
      y: 0,
      toJSON: () => ({}),
    });
    const { state } = mountHarness({ video, progressBar: zeroBar, runtime: { seek } });
    const scrubber = state.scrubber;
    if (!scrubber) throw new Error("scrubber was not mounted");

    act(() => scrubber.handleScrubberMouseMove({ clientX: 50 } as never));
    expect(state.scrubber?.hoverPercent).toBeNull();
    expect(state.scrubber?.hoverTime).toBeNull();

    act(() => {
      scrubber.handleScrubberPointerDown({
        pointerId: 1,
        pointerType: "mouse",
        button: 0,
        clientX: 50,
      } as never);
    });
    expect(seek).not.toHaveBeenCalled();
    expect(state.isDraggingScrubberRef?.current).toBe(false);
  });
});
