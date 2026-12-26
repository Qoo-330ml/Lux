// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { NativeVideoEngine, summarizePlaybackPerformance } from "../src/features/player/playback-engine";
import { SourceBufferQueue } from "../src/features/player/mse-buffer-control";

describe("NativeVideoEngine", () => {
  it("summarizes client fallback throughput against media time", () => {
    expect(summarizePlaybackPerformance(8_000, 16_000)).toEqual({
      mediaDurationMs: 8_000,
      processingDurationMs: 16_000,
      speedX: 0.5,
      realtime: false,
    });
    expect(summarizePlaybackPerformance(8_000, 4_000)?.realtime).toBe(true);
    expect(summarizePlaybackPerformance(0, 4_000)).toBeNull();
  });

  it("loads a source and exposes the native video snapshot", () => {
    const video = document.createElement("video");
    const load = vi.spyOn(video, "load").mockImplementation(() => undefined);
    vi.spyOn(video, "pause").mockImplementation(() => undefined);
    Object.defineProperty(video, "currentTime", { configurable: true, value: 12 });
    Object.defineProperty(video, "duration", { configurable: true, value: 120 });

    const engine = new NativeVideoEngine(video);
    engine.setSource("/api/v1/items/movie-1/stream?sourceId=source-1", "/poster.jpg");

    expect(engine.kind).toBe("native");
    expect(video.src).toContain("/api/v1/items/movie-1/stream?sourceId=source-1");
    expect(video.poster).toContain("/poster.jpg");
    expect(engine.snapshot()).toEqual({ currentTime: 12, duration: 120, ended: false });
    expect(load).toHaveBeenCalledOnce();
  });

  it("clears the native element when destroyed", () => {
    const video = document.createElement("video");
    const load = vi.spyOn(video, "load").mockImplementation(() => undefined);
    vi.spyOn(video, "pause").mockImplementation(() => undefined);
    const engine = new NativeVideoEngine(video);
    engine.setSource("/stream.mp4");

    engine.destroy();

    expect(video.getAttribute("src")).toBeNull();
    expect(video.getAttribute("poster")).toBeNull();
    expect(load).toHaveBeenCalledTimes(2);
  });
});

describe("SourceBufferQueue", () => {
  it("catches QuotaExceededError, evicts old buffered range, and retries the append once", async () => {
    const removedRanges: Array<[number, number]> = [];
    let appendAttempts = 0;
    let bufferedRanges: Array<[number, number]> = [[0, 120]];

    class QuotaSourceBuffer extends EventTarget {
      updating = false;
      get buffered() {
        return {
          length: bufferedRanges.length,
          start: (i: number) => bufferedRanges[i][0],
          end: (i: number) => bufferedRanges[i][1],
        } as unknown as TimeRanges;
      }
      appendBuffer(_data: BufferSource) {
        appendAttempts += 1;
        if (appendAttempts === 1) {
          throw new DOMException("The quota has been exceeded.", "QuotaExceededError");
        }
        this.updating = true;
        queueMicrotask(() => {
          this.updating = false;
          this.dispatchEvent(new Event("updateend"));
        });
      }
      remove(start: number, end: number) {
        removedRanges.push([start, end]);
        bufferedRanges = [[end, 120]];
        this.updating = true;
        queueMicrotask(() => {
          this.updating = false;
          this.dispatchEvent(new Event("updateend"));
        });
      }
    }

    const sb = new QuotaSourceBuffer();
    const queue = new SourceBufferQueue(sb as unknown as SourceBuffer, "Test SB", () => 60);
    await queue.append(new Uint8Array([1, 2, 3]));

    expect(appendAttempts).toBe(2);
    expect(removedRanges).toEqual([[0, 55]]);

    // If retry also throws QuotaExceededError, it fails without an infinite loop.
    appendAttempts = 0;
    sb.appendBuffer = () => {
      appendAttempts += 1;
      throw new DOMException("Still full", "QuotaExceededError");
    };
    await expect(queue.append(new Uint8Array([4, 5]))).rejects.toThrow("Still full");
    expect(appendAttempts).toBe(2);
  });

  it("waits for updateend when error fires before updateend so the next append never hits updating conflict", async () => {
    let callCount = 0;
    let sawUpdatingConflict = false;

    class AsyncErrorSourceBuffer extends EventTarget {
      updating = false;
      buffered = { length: 0, start: () => 0, end: () => 0 } as unknown as TimeRanges;
      appendBuffer() {
        if (this.updating) sawUpdatingConflict = true;
        callCount += 1;
        this.updating = true;
        if (callCount === 1) {
          queueMicrotask(() => {
            // Spec order: `error` fires while `updating` is STILL true, followed by `updateend`.
            this.dispatchEvent(new Event("error"));
            setTimeout(() => {
              this.updating = false;
              this.dispatchEvent(new Event("updateend"));
            }, 5);
          });
        } else {
          queueMicrotask(() => {
            this.updating = false;
            this.dispatchEvent(new Event("updateend"));
          });
        }
      }
    }

    const sb = new AsyncErrorSourceBuffer();
    const queue = new SourceBufferQueue(sb as unknown as SourceBuffer, "Test SB");
    const first = queue.append(new Uint8Array([1]));
    const second = queue.append(new Uint8Array([2]));

    await expect(first).rejects.toThrow("Test SB append failed");
    await expect(second).resolves.toBeUndefined();
    expect(sawUpdatingConflict).toBe(false);
    expect(callCount).toBe(2);
  });

  it("handles InvalidStateError when reading .buffered on a removed SourceBuffer during trimBefore", async () => {
    const remove = vi.fn();
    const removedSb = new EventTarget();
    Object.defineProperties(removedSb, {
      updating: { value: false },
      buffered: {
        get() {
          throw new DOMException("This SourceBuffer has been removed from the parent media source.", "InvalidStateError");
        },
      },
      remove: { value: remove },
    });
    const queue = new SourceBufferQueue(removedSb as unknown as SourceBuffer);
    await expect(queue.trimBefore(120)).resolves.toBeUndefined();
    expect(remove).not.toHaveBeenCalled();
  });
});
