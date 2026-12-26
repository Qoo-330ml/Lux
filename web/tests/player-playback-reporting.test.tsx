// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import {
  PLAYBACK_HEARTBEAT_INTERVAL_MS,
  PROGRESS_REPORT_INTERVAL_MS,
  usePlaybackReporting,
  type PlaybackClockSnapshot,
  type PlaybackReporting,
} from "../src/features/player/usePlaybackReporting";
import { usePlaybackSessionGate } from "../src/features/player/usePlaybackSessionGate";
import type { WebPlaybackSession } from "../src/lib/api/types";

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

beforeEach(() => {
  vi.spyOn(api, "webPlaybackEvent").mockResolvedValue({ accepted: true, duplicate: false, stale: false });
  vi.spyOn(api, "webPlaybackHeartbeat").mockResolvedValue({ sessionId: "session-1", expiresAt: 1_900_000_000 });
  vi.spyOn(api, "stopWebPlaybackSession").mockResolvedValue(undefined);
});

function fakeVideo(currentTime: number, duration: number | null) {
  return {
    currentTime,
    duration: duration ?? Number.NaN,
  } as unknown as HTMLVideoElement;
}

type HarnessRefs = {
  reporting: PlaybackReporting;
  video: { current: HTMLVideoElement | null };
  lastVideo: { current: HTMLVideoElement | null };
  lastSnapshot: { current: PlaybackClockSnapshot | null };
  sessionId: { current: string | null };
};

function mountHarness(
  initialSessionId: string | null,
  video: HTMLVideoElement,
  lastVideo: HTMLVideoElement,
  initialSnapshot: PlaybackClockSnapshot | null = null,
) {
  const refs: HarnessRefs = {
    reporting: null as unknown as PlaybackReporting,
    video: { current: video },
    lastVideo: { current: lastVideo },
    lastSnapshot: { current: initialSnapshot },
    sessionId: { current: initialSessionId },
  };
  function Harness() {
    refs.reporting = usePlaybackReporting({
      sessionIdRef: refs.sessionId,
      videoRef: refs.video,
      lastVideoRef: refs.lastVideo,
      lastPlaybackSnapshotRef: refs.lastSnapshot,
      sessionId: initialSessionId,
    });
    return null;
  }
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  const queryClient = new QueryClient();
  act(() => {
    root?.render(
      <QueryClientProvider client={queryClient}>
        <Harness />
      </QueryClientProvider>,
    );
  });
  return { refs, queryClient };
}

describe("usePlaybackReporting", () => {
  it("throttles non-forced reports to one per ten seconds", () => {
    vi.useFakeTimers();
    const video = fakeVideo(12.5, 120);
    const { refs } = mountHarness("session-1", video, video);

    act(() => {
      void refs.reporting.reportPlayback("PLAYING");
    });
    act(() => {
      void refs.reporting.reportPlayback("PLAYING");
    });
    expect(api.webPlaybackEvent).toHaveBeenCalledTimes(1);

    act(() => {
      vi.advanceTimersByTime(PROGRESS_REPORT_INTERVAL_MS - 1);
    });
    act(() => {
      void refs.reporting.reportPlayback("PLAYING");
    });
    expect(api.webPlaybackEvent).toHaveBeenCalledTimes(1);

    act(() => {
      vi.advanceTimersByTime(1);
    });
    act(() => {
      void refs.reporting.reportPlayback("PLAYING");
    });
    expect(api.webPlaybackEvent).toHaveBeenCalledTimes(2);

    act(() => {
      void refs.reporting.reportPlayback("PLAYING", true);
    });
    expect(api.webPlaybackEvent).toHaveBeenCalledTimes(3);
  });

  it("converts the video clock into ticks and drops an unknown duration", () => {
    vi.useFakeTimers();
    const video = fakeVideo(12.345, null);
    const { refs } = mountHarness("session-1", video, video);

    act(() => {
      void refs.reporting.reportPlayback("PLAYING", true);
    });

    expect(api.webPlaybackEvent).toHaveBeenCalledWith(
      "session-1",
      expect.objectContaining({
        state: "PLAYING",
        positionTicks: 123_450_000,
        durationTicks: null,
      }),
      false,
    );
  });

  it("ignores STOPPED before the first PLAYING and while no session exists", () => {
    vi.useFakeTimers();
    const video = fakeVideo(1, 120);
    const { refs } = mountHarness("session-1", video, video);

    act(() => {
      void refs.reporting.reportPlayback("STOPPED", true);
    });
    expect(api.webPlaybackEvent).not.toHaveBeenCalled();

    act(() => {
      refs.reporting.markStarted();
      refs.sessionId.current = null;
      void refs.reporting.reportPlayback("STOPPED", true);
    });
    expect(api.webPlaybackEvent).not.toHaveBeenCalled();
  });

  it("numbers accepted reports sequentially and keeps the event id format", () => {
    vi.useFakeTimers();
    const video = fakeVideo(3, 120);
    const { refs } = mountHarness("session-1", video, video);

    act(() => {
      refs.reporting.markStarted();
      void refs.reporting.reportPlayback("PLAYING", true);
      void refs.reporting.reportPlayback("PAUSED", true);
    });

    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      1,
      "session-1",
      expect.objectContaining({ sequence: 1, eventId: expect.stringMatching(/^web-session-1-1-\d+$/) }),
      false,
    );
    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      2,
      "session-1",
      expect.objectContaining({ sequence: 2 }),
      false,
    );

    act(() => {
      refs.reporting.resetSequence();
      void refs.reporting.reportPlayback("PAUSED", true);
    });
    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      3,
      "session-1",
      expect.objectContaining({ sequence: 1 }),
      false,
    );
  });

  it("removes the stopped session query and refreshes the home surface", async () => {
    vi.useFakeTimers();
    const video = fakeVideo(5, 120);
    const { refs, queryClient } = mountHarness("session-1", video, video);
    const removeQueries = vi.spyOn(queryClient, "removeQueries");
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");

    act(() => {
      refs.reporting.markStarted();
    });
    await act(async () => {
      await refs.reporting.reportPlayback("STOPPED", true);
    });

    expect(invalidateQueries).toHaveBeenCalledWith({ queryKey: queryKeys.home });
    expect(invalidateQueries).toHaveBeenCalledWith({ queryKey: queryKeys.watchHistory });
    expect(removeQueries).toHaveBeenCalledTimes(1);
    const filters = removeQueries.mock.calls[0][0] as unknown as {
      predicate: (query: { queryKey: readonly unknown[]; state: { data?: unknown } }) => boolean;
    };
    expect(filters.predicate({ queryKey: ["web-playback-session", "movie"], state: { data: { sessionId: "session-1" } } })).toBe(true);
    expect(filters.predicate({ queryKey: ["web-playback-session", "movie"], state: { data: { sessionId: "other" } } })).toBe(false);
    expect(filters.predicate({ queryKey: ["item", "movie"], state: { data: { sessionId: "session-1" } } })).toBe(false);
  });

  it("forwards keepalive to the stop request without refreshing the home surface", async () => {
    vi.useFakeTimers();
    const video = fakeVideo(5, 120);
    const { refs, queryClient } = mountHarness("session-1", video, video);
    const invalidateQueries = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      await refs.reporting.stopActiveSession("session-1", true);
    });

    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("session-1", true);
    expect(invalidateQueries).not.toHaveBeenCalled();
    expect(queryClient.getQueryCache().getAll().length).toBe(0);
  });

  it("sends a heartbeat every minute while a session is open", () => {
    vi.useFakeTimers();
    const video = fakeVideo(0, 120);
    mountHarness("session-1", video, video);

    act(() => {
      vi.advanceTimersByTime(PLAYBACK_HEARTBEAT_INTERVAL_MS);
    });
    expect(api.webPlaybackHeartbeat).toHaveBeenCalledTimes(1);
    expect(api.webPlaybackHeartbeat).toHaveBeenCalledWith("session-1");

    act(() => {
      vi.advanceTimersByTime(PLAYBACK_HEARTBEAT_INTERVAL_MS);
    });
    expect(api.webPlaybackHeartbeat).toHaveBeenCalledTimes(2);
  });

  it("does not heartbeat without a session", () => {
    vi.useFakeTimers();
    const video = fakeVideo(0, 120);
    mountHarness(null, video, video);

    act(() => {
      vi.advanceTimersByTime(PLAYBACK_HEARTBEAT_INTERVAL_MS * 2);
    });
    expect(api.webPlaybackHeartbeat).not.toHaveBeenCalled();
  });

  it("reports with keepalive on pagehide and stops the session with keepalive", () => {
    const video = fakeVideo(30, 120);
    const { refs } = mountHarness("session-1", video, video);
    act(() => {
      refs.reporting.markStarted();
    });

    act(() => {
      window.dispatchEvent(new Event("pagehide"));
    });

    expect(api.webPlaybackEvent).toHaveBeenCalledWith(
      "session-1",
      expect.objectContaining({ state: "STOPPED" }),
      true,
    );
    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("session-1", true);
  });

  it("reports a final stop from the last video element on unmount", () => {
    const video = fakeVideo(10, 120);
    const lastVideo = fakeVideo(30, 120);
    const { refs } = mountHarness("session-1", video, lastVideo);
    act(() => {
      refs.reporting.markStarted();
    });

    act(() => {
      root?.unmount();
      root = undefined;
    });

    expect(api.webPlaybackEvent).toHaveBeenCalledWith(
      "session-1",
      expect.objectContaining({ state: "STOPPED", positionTicks: 300_000_000 }),
      false,
    );
    expect(api.stopWebPlaybackSession).toHaveBeenCalledWith("session-1", false);
  });

  it("falls back to lastPlaybackSnapshotRef for STOPPED when video.load() reset the element clock", async () => {
    const resetVideo = fakeVideo(0, null);
    const { refs } = mountHarness("session-1", resetVideo, resetVideo, { currentTime: 42.5, duration: 120 });
    act(() => {
      refs.reporting.markStarted();
    });

    await act(async () => {
      await refs.reporting.reportPlayback("PLAYING", true);
      await refs.reporting.reportPlayback("STOPPED", true);
    });

    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      1,
      "session-1",
      expect.objectContaining({ state: "PLAYING", positionTicks: 0, durationTicks: null }),
      false,
    );
    expect(api.webPlaybackEvent).toHaveBeenNthCalledWith(
      2,
      "session-1",
      expect.objectContaining({ state: "STOPPED", positionTicks: 425_000_000, durationTicks: 1_200_000_000 }),
      false,
    );
  });

  it("resets inactive playback-bootstrap data when requested while keeping mounted switch placeholderData alive", async () => {
    const video = fakeVideo(5, 120);
    const { refs, queryClient } = mountHarness("session-1", video, video);
    const bootstrapKey = queryKeys.playbackBootstrap("movie-1", "src-1", null, null);
    queryClient.setQueryData(bootstrapKey, {
      session: { sessionId: "session-1", sourceId: "src-1", tier: 0 },
    });

    // During a mounted switch, resetBootstrap is false: data stays available for placeholderData,
    // while the query is marked invalidated without triggering an inactive refetch.
    await act(async () => {
      await refs.reporting.stopActiveSession("session-1", false);
    });
    const afterMountedStop = queryClient.getQueryCache().find({ queryKey: bootstrapKey });
    expect(afterMountedStop?.state.data).toBeDefined();
    expect(afterMountedStop?.state.isInvalidated).toBe(true);

    // Once the replacement session resolves or the player unmounts, resetStoppedBootstrapCache clears data
    // while keeping the cache entry intact.
    act(() => {
      refs.reporting.resetStoppedBootstrapCache("session-1");
    });
    const afterReset = queryClient.getQueryCache().find({ queryKey: bootstrapKey });
    expect(afterReset).toBeDefined();
    expect(afterReset?.state.data).toBeUndefined();
  });

  it("clears sessionIdRef and stops the heartbeat timer immediately when stopActiveSession tears down the session", async () => {
    vi.useFakeTimers();
    const video = fakeVideo(120, 120);
    const { refs } = mountHarness("session-1", video, video);

    await act(async () => {
      await refs.reporting.stopActiveSession("session-1", false);
    });
    expect(refs.sessionId.current).toBeNull();

    act(() => {
      vi.advanceTimersByTime(PLAYBACK_HEARTBEAT_INTERVAL_MS * 2);
    });
    expect(api.webPlaybackHeartbeat).not.toHaveBeenCalled();
  });

  it("never re-activates a session currently being DELETEd during a fast A -> B -> A gate switch", async () => {
    let releaseDeleteA!: () => void;
    const stopActiveSession = vi.fn((sessionId: string | null) => {
      if (sessionId === "sess-A") {
        return new Promise<void>((resolve) => {
          releaseDeleteA = resolve;
        });
      }
      return Promise.resolve();
    });
    const reportPlayback = vi.fn(() => Promise.resolve());
    const resetStoppedBootstrapCache = vi.fn();
    const recoverRetiredSessionCache = vi.fn();
    const resetSequence = vi.fn();
    const playbackSessionIdRef = { current: "sess-A" as string | null };
    const sessionStartedRef = { current: true };
    const lastVideoRef = { current: fakeVideo(10, 100) };

    type GateProps = {
      playbackKey: string;
      sessionGateKey: string;
      session: WebPlaybackSession | undefined;
      updatedAt: number;
    };
    let setGateKeyFn!: (key: string) => void;
    let renderGate!: (props: GateProps) => void;

    function GateHarness({ initial }: { initial: GateProps }) {
      const [props, setProps] = [initial, (next: GateProps) => { renderGate(next); }];
      void setProps;
      setGateKeyFn = vi.fn();
      usePlaybackSessionGate({
        playbackKey: props.playbackKey,
        sessionGateKey: props.sessionGateKey,
        setSessionGateKey: setGateKeyFn,
        playbackSession: props.session,
        sessionUpdatedAt: props.updatedAt,
        playbackSessionIdRef,
        sessionStartedRef,
        lastVideoRef,
        reportPlayback,
        stopActiveSession,
        resetStoppedBootstrapCache,
        recoverRetiredSessionCache,
        resetSequence,
      });
      return null;
    }

    const sessionA: WebPlaybackSession = {
      sessionId: "sess-A",
      playSessionId: "lux-web:sess-A",
      sourceId: "src-A",
      tier: 0,
      expiresAt: 1_900_000_000,
      plan: { type: "DIRECT", url: "/a" },
    };

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    renderGate = (props: GateProps) => {
      act(() => {
        root?.render(<GateHarness initial={props} />);
      });
    };

    // 1. Start on A with active session sess-A.
    renderGate({ playbackKey: "A", sessionGateKey: "A", session: sessionA, updatedAt: 100 });
    expect(playbackSessionIdRef.current).toBe("sess-A");

    // 2. Switch A -> B: kicks off STOPPED + DELETE(sess-A) while sessionGateKey stays "A".
    renderGate({ playbackKey: "B", sessionGateKey: "A", session: undefined, updatedAt: 100 });
    expect(playbackSessionIdRef.current).toBeNull();
    await act(async () => {
      await Promise.resolve();
    });
    expect(stopActiveSession).toHaveBeenCalledWith("sess-A");

    // 3. Before DELETE(sess-A) finishes, switch back B -> A with stale cached sess-A.
    renderGate({ playbackKey: "A", sessionGateKey: "A", session: sessionA, updatedAt: 100 });
    // Must NEVER re-activate the dying sess-A!
    expect(playbackSessionIdRef.current).toBeNull();

    // 4. Once DELETE(sess-A) settles, gate triggers cache recovery so A creates a fresh session.
    await act(async () => {
      releaseDeleteA();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(recoverRetiredSessionCache).toHaveBeenCalledWith("sess-A");
    expect(playbackSessionIdRef.current).toBeNull();

    // 5. Fresh session sess-A2 arrives and activates cleanly.
    const sessionA2: WebPlaybackSession = { ...sessionA, sessionId: "sess-A2", playSessionId: "lux-web:sess-A2" };
    renderGate({ playbackKey: "A", sessionGateKey: "A", session: sessionA2, updatedAt: 200 });
    expect(playbackSessionIdRef.current).toBe("sess-A2");
  });
});
