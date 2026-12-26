export const MSE_MAX_BUFFER_AHEAD_SECONDS = 60;
export const MSE_LOW_WATER_AHEAD_SECONDS = 30;
export const MSE_BACK_BUFFER_RETENTION_SECONDS = 60;
export const MSE_EVICTION_MIN_CURRENT_TIME = 90;
export const MSE_MIN_EVICTION_SPAN_SECONDS = 15;

export function bufferedAheadSeconds(
  element: Pick<HTMLMediaElement, "buffered" | "currentTime">,
): number {
  let buffered: TimeRanges | null | undefined;
  try {
    buffered = element.buffered;
    if (!buffered || buffered.length === 0) return 0;
    const currentTime = Number.isFinite(element.currentTime)
      ? Math.max(0, element.currentTime)
      : 0;
    for (let index = 0; index < buffered.length; index += 1) {
      const start = buffered.start(index);
      const end = buffered.end(index);
      if (start <= currentTime + 1 && end > currentTime) {
        return Math.max(0, end - currentTime);
      }
    }
  } catch {
    return 0;
  }
  return 0;
}

export function evictableBufferEnd(
  buffered: TimeRanges | null | undefined,
  currentTime: number,
): number | null {
  if (
    !Number.isFinite(currentTime)
    || currentTime < MSE_EVICTION_MIN_CURRENT_TIME
    || !buffered
    || buffered.length === 0
  ) {
    return null;
  }
  const safeEnd = currentTime - MSE_BACK_BUFFER_RETENTION_SECONDS;
  const start = buffered.start(0);
  if (safeEnd - start < MSE_MIN_EVICTION_SPAN_SECONDS) {
    return null;
  }
  return safeEnd;
}

export function waitForBufferDrain(
  element: HTMLMediaElement,
  signal: AbortSignal,
  lowWaterSeconds = MSE_LOW_WATER_AHEAD_SECONDS,
): Promise<void> {
  if (signal.aborted) {
    return Promise.reject(new DOMException("播放已取消", "AbortError"));
  }
  if (bufferedAheadSeconds(element) <= MSE_MAX_BUFFER_AHEAD_SECONDS) {
    return Promise.resolve();
  }
  return new Promise<void>((resolve, reject) => {
    const cleanup = () => {
      clearInterval(timer);
      element.removeEventListener("timeupdate", check);
      element.removeEventListener("seeking", check);
      element.removeEventListener("emptied", onEmptied);
      signal.removeEventListener("abort", onAbort);
    };
    const check = () => {
      if (signal.aborted) {
        cleanup();
        reject(new DOMException("播放已取消", "AbortError"));
        return;
      }
      if (bufferedAheadSeconds(element) <= lowWaterSeconds) {
        cleanup();
        resolve();
      }
    };
    const onEmptied = () => {
      cleanup();
      resolve();
    };
    const onAbort = () => {
      cleanup();
      reject(new DOMException("播放已取消", "AbortError"));
    };
    const timer = setInterval(check, 500);
    element.addEventListener("timeupdate", check);
    element.addEventListener("seeking", check);
    element.addEventListener("emptied", onEmptied, { once: true });
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

function isQuotaExceededError(error: unknown): boolean {
  if (!error || typeof error !== "object") return false;
  const candidate = error as { name?: unknown; code?: unknown };
  return candidate.name === "QuotaExceededError" || candidate.code === 22;
}

export class SourceBufferQueue {
  private chain = Promise.resolve();

  constructor(
    private readonly sourceBuffer: SourceBuffer,
    private readonly errorPrefix = "MSE SourceBuffer",
    private readonly getCurrentTime?: () => number,
  ) {}

  append(data: ArrayBuffer | Uint8Array) {
    const next = this.chain.then(() => this.appendWithQuotaRetry(data));
    this.chain = next.catch(() => undefined);
    return next;
  }

  trimBefore(currentTime: number) {
    const next = this.chain.then(() => this.trimBeforeNow(currentTime));
    this.chain = next.catch(() => undefined);
    return next;
  }

  private async appendWithQuotaRetry(data: ArrayBuffer | Uint8Array) {
    try {
      await this.appendNow(data);
    } catch (error) {
      if (!isQuotaExceededError(error)) throw error;
      const evicted = await this.evictForQuota();
      if (!evicted) throw error;
      await this.appendNow(data);
    }
  }

  private waitForNotUpdating(): Promise<void> {
    try {
      if (this.sourceBuffer.updating !== true) return Promise.resolve();
    } catch {
      return Promise.resolve();
    }
    return new Promise<void>((resolve) => {
      this.sourceBuffer.addEventListener("updateend", () => resolve(), { once: true });
    });
  }

  private async appendNow(data: ArrayBuffer | Uint8Array) {
    await this.waitForNotUpdating();
    return new Promise<void>((resolve, reject) => {
      let failed = false;
      const cleanup = () => {
        this.sourceBuffer.removeEventListener("updateend", onUpdateEnd);
        this.sourceBuffer.removeEventListener("error", onError);
      };
      const onUpdateEnd = () => {
        cleanup();
        if (failed) reject(new Error(`${this.errorPrefix} append failed`));
        else resolve();
      };
      const onError = () => {
        failed = true;
        // Per MSE spec, `error` fires before `updateend` while `updating` is still true.
        // Wait for `updateend` so the next queued operation never collides with `updating`.
        if (this.sourceBuffer.updating !== true) {
          cleanup();
          reject(new Error(`${this.errorPrefix} append failed`));
        }
      };
      this.sourceBuffer.addEventListener("updateend", onUpdateEnd, { once: true });
      this.sourceBuffer.addEventListener("error", onError, { once: true });
      try {
        if (data instanceof Uint8Array) {
          const copy = new Uint8Array(data.byteLength);
          copy.set(data);
          this.sourceBuffer.appendBuffer(copy.buffer);
        } else {
          this.sourceBuffer.appendBuffer(data);
        }
      } catch (error) {
        cleanup();
        if (
          error instanceof Error
          || (typeof DOMException !== "undefined" && error instanceof DOMException)
          || isQuotaExceededError(error)
        ) {
          reject(error);
        } else {
          reject(new Error(String(error)));
        }
      }
    });
  }

  private computeQuotaEvictionRange(): [number, number] | null {
    let buffered: TimeRanges | null | undefined;
    try {
      buffered = this.sourceBuffer.buffered;
      if (!buffered || buffered.length === 0) return null;
      const firstStart = buffered.start(0);
      const firstEnd = buffered.end(0);
      const currentTime = this.getCurrentTime?.();
      if (typeof currentTime === "number" && Number.isFinite(currentTime)) {
        const behindEnd = currentTime - 5;
        if (behindEnd > firstStart) return [firstStart, behindEnd];
        if (currentTime > firstStart) return [firstStart, currentTime];
      }
      if (buffered.length > 1 && firstEnd > firstStart) {
        return [firstStart, firstEnd];
      }
      if (firstEnd > firstStart) {
        return [firstStart, firstStart + (firstEnd - firstStart) / 2];
      }
    } catch {
      return null;
    }
    return null;
  }

  private async evictForQuota(): Promise<boolean> {
    if (typeof this.sourceBuffer.remove !== "function") return false;
    const range = this.computeQuotaEvictionRange();
    if (!range) return false;
    return this.removeRange(range[0], range[1]);
  }

  private async removeRange(start: number, end: number): Promise<boolean> {
    if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start) return false;
    await this.waitForNotUpdating();
    return new Promise<boolean>((resolve) => {
      let failed = false;
      const cleanup = () => {
        this.sourceBuffer.removeEventListener("updateend", onUpdateEnd);
        this.sourceBuffer.removeEventListener("error", onError);
      };
      const onUpdateEnd = () => {
        cleanup();
        resolve(!failed);
      };
      const onError = () => {
        failed = true;
        if (this.sourceBuffer.updating !== true) {
          cleanup();
          resolve(false);
        }
      };
      this.sourceBuffer.addEventListener("updateend", onUpdateEnd, { once: true });
      this.sourceBuffer.addEventListener("error", onError, { once: true });
      try {
        this.sourceBuffer.remove(start, end);
      } catch {
        cleanup();
        resolve(false);
      }
    });
  }

  private async trimBeforeNow(currentTime: number) {
    if (typeof this.sourceBuffer.remove !== "function") {
      return;
    }
    let removeEnd: number | null;
    try {
      removeEnd = evictableBufferEnd(this.sourceBuffer.buffered, currentTime);
    } catch {
      return;
    }
    if (removeEnd === null) {
      return;
    }
    await this.removeRange(0, removeEnd);
  }
}
