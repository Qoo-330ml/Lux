import { describe, expect, it, vi } from "vitest";
import {
  createPlaybackTimelineScheduler,
  type PlaybackTimelineSnapshot,
} from "../src/features/player/player-timeline-scheduler";

describe("createPlaybackTimelineScheduler", () => {
  it("coalesces multiple snapshots queued before the next animation frame", () => {
    const callbacks: Array<() => void> = [];
    const updates: PlaybackTimelineSnapshot[] = [];
    const scheduler = createPlaybackTimelineScheduler(
      (snapshot) => updates.push(snapshot),
      (callback) => {
        callbacks.push(callback);
        return { kind: "animation", id: callbacks.length };
      },
      () => undefined,
    );

    scheduler.schedule({ currentTime: 1, duration: 100, bufferedEnd: 4 });
    scheduler.schedule({ currentTime: 2, duration: 100, bufferedEnd: 5 });

    expect(callbacks).toHaveLength(1);
    callbacks[0]();
    expect(updates).toEqual([{ currentTime: 2, duration: 100, bufferedEnd: 5 }]);

    scheduler.dispose();
  });

  it("flushes immediately when a timeline event needs synchronous UI state", () => {
    const callbacks: Array<() => void> = [];
    const updates: PlaybackTimelineSnapshot[] = [];
    const scheduler = createPlaybackTimelineScheduler(
      (snapshot) => updates.push(snapshot),
      (callback) => {
        callbacks.push(callback);
        return { kind: "animation", id: callbacks.length };
      },
      () => undefined,
    );

    scheduler.schedule({ currentTime: 8, duration: 100, bufferedEnd: 10 });
    scheduler.schedule({ currentTime: 9, duration: 100, bufferedEnd: 11 }, true);

    expect(updates).toEqual([{ currentTime: 9, duration: 100, bufferedEnd: 11 }]);
    expect(callbacks).toHaveLength(1);
    scheduler.dispose();
  });

  it("throttles non-critical timeline updates while keeping the latest snapshot", () => {
    const callbacks: Array<() => void> = [];
    const updates: PlaybackTimelineSnapshot[] = [];
    let now = 0;
    const scheduler = createPlaybackTimelineScheduler(
      (snapshot) => updates.push(snapshot),
      (callback) => {
        callbacks.push(callback);
        return { kind: "animation", id: callbacks.length };
      },
      () => undefined,
      { minIntervalMs: 100, now: () => now },
    );

    scheduler.schedule({ currentTime: 1, duration: 100, bufferedEnd: 4 });
    callbacks[0]();
    now = 50;
    scheduler.schedule({ currentTime: 2, duration: 100, bufferedEnd: 5 });
    expect(callbacks).toHaveLength(1);

    now = 100;
    scheduler.schedule({ currentTime: 3, duration: 100, bufferedEnd: 6 });
    expect(callbacks).toHaveLength(2);
    callbacks[1]();

    expect(updates).toEqual([
      { currentTime: 1, duration: 100, bufferedEnd: 4 },
      { currentTime: 3, duration: 100, bufferedEnd: 6 },
    ]);
    scheduler.dispose();
  });

  it("clears a timeout fallback with clearTimeout when animation cancellation also exists", () => {
    const timeoutHandle = { timer: true };
    const cancelAnimationFrame = vi.fn();
    const clearTimeout = vi.fn();
    vi.stubGlobal("requestAnimationFrame", undefined);
    vi.stubGlobal("cancelAnimationFrame", cancelAnimationFrame);
    vi.stubGlobal("setTimeout", vi.fn(() => timeoutHandle));
    vi.stubGlobal("clearTimeout", clearTimeout);

    try {
      const scheduler = createPlaybackTimelineScheduler(() => undefined);
      scheduler.schedule({ currentTime: 1, duration: 10, bufferedEnd: 2 });
      scheduler.dispose();

      expect(clearTimeout).toHaveBeenCalledWith(timeoutHandle);
      expect(cancelAnimationFrame).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("cancels an animation-frame handle with cancelAnimationFrame", () => {
    const cancelAnimationFrame = vi.fn();
    const clearTimeout = vi.fn();
    vi.stubGlobal("requestAnimationFrame", vi.fn(() => 17));
    vi.stubGlobal("cancelAnimationFrame", cancelAnimationFrame);
    vi.stubGlobal("clearTimeout", clearTimeout);

    try {
      const scheduler = createPlaybackTimelineScheduler(() => undefined);
      scheduler.schedule({ currentTime: 1, duration: 10, bufferedEnd: 2 });
      scheduler.dispose();

      expect(cancelAnimationFrame).toHaveBeenCalledWith(17);
      expect(clearTimeout).not.toHaveBeenCalled();
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("does not treat requestAnimationFrame DOMHighResTimeStamp as immediate and flushes trailing snapshots", () => {
    vi.useFakeTimers();
    const rafCallbacks: Array<(timestamp: number) => void> = [];
    const updates: PlaybackTimelineSnapshot[] = [];
    vi.stubGlobal("requestAnimationFrame", vi.fn((cb: FrameRequestCallback) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    }));
    vi.stubGlobal("cancelAnimationFrame", vi.fn());

    try {
      let now = 0;
      const scheduler = createPlaybackTimelineScheduler(
        (snapshot) => updates.push(snapshot),
        undefined,
        undefined,
        { minIntervalMs: 100, now: () => now },
      );

      // First snapshot schedules rAF and flushes with a realistic truthy timestamp.
      scheduler.schedule({ currentTime: 1, duration: 100, bufferedEnd: 4 });
      expect(rafCallbacks).toHaveLength(1);
      rafCallbacks.shift()?.(16.7);
      expect(updates).toEqual([{ currentTime: 1, duration: 100, bufferedEnd: 4 }]);

      // Second snapshot within minIntervalMs must stay throttled even if a rAF runs early,
      // and must flush automatically as a trailing update once minIntervalMs elapses.
      now = 40;
      scheduler.schedule({ currentTime: 2, duration: 100, bufferedEnd: 5 });
      expect(rafCallbacks).toHaveLength(0);
      expect(updates).toHaveLength(1);

      now = 100;
      vi.advanceTimersByTime(60);
      expect(rafCallbacks).toHaveLength(1);
      // Even passing a truthy timestamp when elapsed < minIntervalMs must not bypass throttling.
      now = 80;
      rafCallbacks.shift()?.(1042.5);
      expect(updates).toHaveLength(1);

      now = 120;
      vi.advanceTimersByTime(20);
      expect(rafCallbacks).toHaveLength(1);
      rafCallbacks.shift()?.(1062.5);
      expect(updates).toEqual([
        { currentTime: 1, duration: 100, bufferedEnd: 4 },
        { currentTime: 2, duration: 100, bufferedEnd: 5 },
      ]);

      scheduler.dispose();
    } finally {
      vi.unstubAllGlobals();
      vi.useRealTimers();
    }
  });
});
