// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";
import { PlayerVideoSurface } from "../src/features/player/components/player-video-surface";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LuxPlayer native caption lifecycle", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;
  let trackDescriptor: PropertyDescriptor | undefined;
  let textTracksDescriptor: PropertyDescriptor | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    if (trackDescriptor) Object.defineProperty(HTMLTrackElement.prototype, "track", trackDescriptor);
    else delete (HTMLTrackElement.prototype as HTMLTrackElement & { track?: TextTrack }).track;
    trackDescriptor = undefined;
    if (textTracksDescriptor) Object.defineProperty(HTMLVideoElement.prototype, "textTracks", textTracksDescriptor);
    else delete (HTMLVideoElement.prototype as HTMLVideoElement & { textTracks?: TextTrackList }).textTracks;
    textTracksDescriptor = undefined;
  });

  it("shifts the current track and restores its cues when the surface is destroyed", async () => {
    const first = { startTime: 1, endTime: 3 };
    const cues: Array<typeof first> = [first];
    const nativeTrack = {
      mode: "disabled" as TextTrackMode,
      cues,
      addCue(cue: typeof first) {
        if (!cues.includes(cue)) cues.push(cue);
      },
      removeCue(cue: typeof first) {
        const index = cues.indexOf(cue);
        if (index >= 0) cues.splice(index, 1);
      },
    } as unknown as TextTrack;
    trackDescriptor = Object.getOwnPropertyDescriptor(HTMLTrackElement.prototype, "track");
    Object.defineProperty(HTMLTrackElement.prototype, "track", {
      configurable: true,
      get: () => nativeTrack,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        <PlayerVideoSurface
          streamUrl="/video"
          title="字幕生命周期"
          videoRef={() => undefined}
          onClick={() => undefined}
          onDoubleClick={() => undefined}
          captionTrack={{ id: "caption-1", label: "中文", src: "/caption.vtt" }}
          captionOffset={1}
          captionDuration={10}
          fallbackLoading={false}
          fallbackSpeedX={null}
          errorMessage={null}
          showError={false}
          onRetry={() => undefined}
          onBack={() => undefined}
        />,
      );
    });
    expect(first).toMatchObject({ startTime: 2, endTime: 4 });
    expect(nativeTrack.mode).toBe("showing");

    await act(async () => {
      root?.render(
        <PlayerVideoSurface
          streamUrl="/video"
          title="字幕生命周期"
          videoRef={() => undefined}
          onClick={() => undefined}
          onDoubleClick={() => undefined}
          captionTrack={{ id: "caption-1", label: "中文", src: "/caption.vtt" }}
          captionOffset={-1}
          captionDuration={5}
          fallbackLoading={false}
          fallbackSpeedX={null}
          errorMessage={null}
          showError={false}
          onRetry={() => undefined}
          onBack={() => undefined}
        />,
      );
    });
    expect(first).toMatchObject({ startTime: 0, endTime: 2 });

    await act(async () => root?.unmount());
    root = undefined;
    expect(first).toMatchObject({ startTime: 1, endTime: 3 });
    expect(nativeTrack.mode).toBe("disabled");
  });

  it("reports and selects browser-exposed in-band text tracks without adding a track element", async () => {
    const nativeTrack = {
      id: "",
      kind: "subtitles",
      label: "中文",
      language: "zho",
      mode: "disabled" as TextTrackMode,
    } as unknown as TextTrack;
    const textTrackList = {
      0: nativeTrack,
      length: 1,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    } as unknown as TextTrackList;
    textTracksDescriptor = Object.getOwnPropertyDescriptor(HTMLVideoElement.prototype, "textTracks");
    Object.defineProperty(HTMLVideoElement.prototype, "textTracks", {
      configurable: true,
      get: () => textTrackList,
    });

    let reported: unknown;
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        <PlayerVideoSurface
          streamUrl="/video"
          title="原生内嵌字幕"
          videoRef={() => undefined}
          onClick={() => undefined}
          onDoubleClick={() => undefined}
          nativeCaptionTrackId="inband-caption-0"
          onNativeCaptionTracksChange={(tracks) => { reported = tracks; }}
          fallbackLoading={false}
          fallbackSpeedX={null}
          errorMessage={null}
          showError={false}
          onRetry={() => undefined}
          onBack={() => undefined}
        />,
      );
    });

    expect(reported).toEqual([expect.objectContaining({ id: "inband-caption-0", ordinal: 0, kind: "subtitles" })]);
    expect(nativeTrack.mode).toBe("showing");
    expect(container.querySelector("video > track")).toBeNull();

    await act(async () => root?.unmount());
    root = undefined;
    expect(nativeTrack.mode).toBe("disabled");
  });

  it("activates the external track when streamUrl arrives after the initial render", async () => {
    const first = { startTime: 2, endTime: 4 };
    const cues: Array<typeof first> = [first];
    const nativeTrack = {
      mode: "disabled" as TextTrackMode,
      cues,
      addCue(cue: typeof first) {
        if (!cues.includes(cue)) cues.push(cue);
      },
      removeCue(cue: typeof first) {
        const index = cues.indexOf(cue);
        if (index >= 0) cues.splice(index, 1);
      },
    } as unknown as TextTrack;
    trackDescriptor = Object.getOwnPropertyDescriptor(HTMLTrackElement.prototype, "track");
    Object.defineProperty(HTMLTrackElement.prototype, "track", {
      configurable: true,
      get: () => nativeTrack,
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        <PlayerVideoSurface
          streamUrl=""
          title="延迟流地址字幕"
          videoRef={() => undefined}
          onClick={() => undefined}
          onDoubleClick={() => undefined}
          captionTrack={{ id: "caption-late", label: "中文", src: "/caption.vtt" }}
          captionOffset={0.5}
          captionDuration={10}
          fallbackLoading={false}
          fallbackSpeedX={null}
          errorMessage={null}
          showError={false}
          onRetry={() => undefined}
          onBack={() => undefined}
        />,
      );
    });
    expect(nativeTrack.mode).toBe("disabled");

    await act(async () => {
      root?.render(
        <PlayerVideoSurface
          streamUrl="/video-ready"
          title="延迟流地址字幕"
          videoRef={() => undefined}
          onClick={() => undefined}
          onDoubleClick={() => undefined}
          captionTrack={{ id: "caption-late", label: "中文", src: "/caption.vtt" }}
          captionOffset={0.5}
          captionDuration={10}
          fallbackLoading={false}
          fallbackSpeedX={null}
          errorMessage={null}
          showError={false}
          onRetry={() => undefined}
          onBack={() => undefined}
        />,
      );
    });
    expect(nativeTrack.mode).toBe("showing");
    expect(first).toMatchObject({ startTime: 2.5, endTime: 4.5 });
  });

  it("applies captionOffset without double-shifting and aligns runtimeCaptionIdsRef for native-inband tracks", async () => {
    const first = { startTime: 4, endTime: 6 };
    const lateCue = { startTime: 10, endTime: 12 };
    const cues: Array<typeof first> = [first];
    const listeners = new Map<string, Set<EventListener>>();
    const nativeTrack = {
      id: "",
      kind: "subtitles",
      label: "内嵌中文",
      language: "zho",
      mode: "disabled" as TextTrackMode,
      cues,
      addCue(cue: typeof first) {
        if (!cues.includes(cue)) cues.push(cue);
      },
      removeCue(cue: typeof first) {
        const index = cues.indexOf(cue);
        if (index >= 0) cues.splice(index, 1);
      },
      addEventListener(type: string, fn: EventListener) {
        let bucket = listeners.get(type);
        if (!bucket) {
          bucket = new Set();
          listeners.set(type, bucket);
        }
        bucket.add(fn);
      },
      removeEventListener(type: string, fn: EventListener) {
        listeners.get(type)?.delete(fn);
      },
      dispatchEvent(event: Event) {
        listeners.get(event.type)?.forEach((fn) => fn(event));
        return true;
      },
    } as unknown as TextTrack;
    const textTrackList = {
      0: nativeTrack,
      length: 1,
      addEventListener: () => undefined,
      removeEventListener: () => undefined,
    } as unknown as TextTrackList;
    textTracksDescriptor = Object.getOwnPropertyDescriptor(HTMLVideoElement.prototype, "textTracks");
    Object.defineProperty(HTMLVideoElement.prototype, "textTracks", {
      configurable: true,
      get: () => textTrackList,
    });

    let reported: Array<{ id: string }> = [];
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const renderSurface = async (nativeCaptionTrackId: string | null, captionOffset: number) => {
      await act(async () => {
        root?.render(
          <PlayerVideoSurface
            streamUrl="/video-inband"
            title="内嵌偏移测试"
            videoRef={() => undefined}
            onClick={() => undefined}
            onDoubleClick={() => undefined}
            nativeCaptionTrackId={nativeCaptionTrackId}
            captionOffset={captionOffset}
            captionDuration={60}
            onNativeCaptionTracksChange={(tracks) => { reported = tracks; }}
            fallbackLoading={false}
            fallbackSpeedX={null}
            errorMessage={null}
            showError={false}
            onRetry={() => undefined}
            onBack={() => undefined}
          />,
        );
      });
    };

    await renderSurface(null, 0);
    const video = container.querySelector<HTMLVideoElement>("video")!;
    // Remap ordinal 0 via lux:caption-track custom ID (stored in runtimeCaptionIdsRef).
    await act(async () => {
      video.dispatchEvent(new CustomEvent("lux:caption-track", {
        detail: { ordinal: 0, trackId: "custom-inband-0" },
      }));
    });
    expect(reported).toEqual([expect.objectContaining({ id: "custom-inband-0" })]);

    await renderSurface("custom-inband-0", 1.5);
    expect(nativeTrack.mode).toBe("showing");
    expect(first).toMatchObject({ startTime: 5.5, endTime: 7.5 });

    // Changing offset must calculate from original cue timestamps (never double-shift).
    await renderSurface("custom-inband-0", -0.5);
    expect(first).toMatchObject({ startTime: 3.5, endTime: 5.5 });

    // Late-arriving cues shift once on cuechange without double-shifting existing cues.
    cues.push(lateCue);
    await act(async () => {
      nativeTrack.dispatchEvent(new Event("cuechange"));
    });
    expect(first).toMatchObject({ startTime: 3.5, endTime: 5.5 });
    expect(lateCue).toMatchObject({ startTime: 9.5, endTime: 11.5 });

    // Disabling restores original cue timestamps before switching mode to disabled.
    await renderSurface(null, -0.5);
    expect(first).toMatchObject({ startTime: 4, endTime: 6 });
    expect(lateCue).toMatchObject({ startTime: 10, endTime: 12 });
    expect(nativeTrack.mode).toBe("disabled");
  });
});
