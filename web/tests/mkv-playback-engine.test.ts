// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ClientMkvEngine } from "../src/features/player/mkv-playback-engine";

function buildMatroskaSeekHeadPrefix(length = 64): Uint8Array {
  // Segment (0x18538067) with unknown size (0xff) -> SeekHead (0x114d9b74, size 14 = 0x8e)
  // -> Seek (0x4dbb, size 11 = 0x8b) -> SeekID (0x53ab, size 4 = 0x84, Cues = 0x1c53bb6b)
  // + SeekPosition (0x53ac, size 1 = 0x81, offset 32 = 0x20).
  const header = [
    0x18, 0x53, 0x80, 0x67, 0xff,
    0x11, 0x4d, 0x9b, 0x74, 0x8e,
    0x4d, 0xbb, 0x8b,
    0x53, 0xab, 0x84, 0x1c, 0x53, 0xbb, 0x6b,
    0x53, 0xac, 0x81, 0x20,
  ];
  const bytes = new Uint8Array(length);
  bytes.set(header, 0);
  return bytes;
}

function makeRangeResponse(bytes: Uint8Array, start: number, total: number): Response {
  const end = start + bytes.byteLength - 1;
  const stream = new ReadableStream<Uint8Array>({
    start(controller) {
      controller.enqueue(bytes);
      controller.close();
    },
  });
  return new Response(stream, {
    status: 206,
    headers: {
      "content-range": `bytes ${start}-${end}/${total}`,
      etag: '"mkv-fixture"',
    },
  });
}

class FakeSourceBuffer extends EventTarget {
  readonly appended: ArrayBuffer[] = [];
  updating = false;
  readonly buffered = { length: 0, start: () => 0, end: () => 0 };

  appendBuffer(data: BufferSource) {
    const buffer = data instanceof ArrayBuffer
      ? data.slice(0)
      : data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
    this.appended.push(buffer);
    this.updating = true;
    queueMicrotask(() => {
      this.updating = false;
      this.dispatchEvent(new Event("updateend"));
    });
  }

  remove() {
    queueMicrotask(() => this.dispatchEvent(new Event("updateend")));
  }
}

class FakeMediaSource extends EventTarget {
  static instances: FakeMediaSource[] = [];
  static isTypeSupported = vi.fn(() => true);

  readyState: ReadyState = "closed";
  readonly sourceBuffers: FakeSourceBuffer[] = [];
  ended = false;

  constructor() {
    super();
    FakeMediaSource.instances.push(this);
  }

  open() {
    this.readyState = "open";
    this.dispatchEvent(new Event("sourceopen"));
  }

  addSourceBuffer(_mime: string) {
    const buffer = new FakeSourceBuffer();
    this.sourceBuffers.push(buffer);
    return buffer as unknown as SourceBuffer;
  }

  endOfStream() {
    this.readyState = "ended";
    this.ended = true;
  }
}

class FakeWorker {
  static instances: FakeWorker[] = [];

  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: ((event: ErrorEvent) => void) | null = null;
  readonly posted: unknown[] = [];
  terminated = false;

  constructor(_url: URL | string, _options?: WorkerOptions) {
    FakeWorker.instances.push(this);
  }

  postMessage(message: unknown) {
    this.posted.push(message);
  }

  terminate() {
    this.terminated = true;
  }

  emit(data: unknown) {
    this.onmessage?.({ data } as MessageEvent);
  }
}

const RUNTIME_ASSETS = {
  wasmModuleUrl: "/assets/ffmpeg.js",
  wasmBinaryUrl: "/assets/ffmpeg.wasm",
};

describe("ClientMkvEngine", () => {
  let createObjectURLDescriptor: PropertyDescriptor | undefined;
  let revokeObjectURLDescriptor: PropertyDescriptor | undefined;

  beforeEach(() => {
    FakeMediaSource.instances = [];
    FakeMediaSource.isTypeSupported.mockReturnValue(true);
    FakeWorker.instances = [];
    vi.stubGlobal("MediaSource", FakeMediaSource);
    vi.stubGlobal("Worker", FakeWorker);
    createObjectURLDescriptor = Object.getOwnPropertyDescriptor(URL, "createObjectURL");
    revokeObjectURLDescriptor = Object.getOwnPropertyDescriptor(URL, "revokeObjectURL");
    Object.defineProperty(URL, "createObjectURL", {
      configurable: true,
      writable: true,
      value: vi.fn(() => "blob:mkv-engine-test"),
    });
    Object.defineProperty(URL, "revokeObjectURL", {
      configurable: true,
      writable: true,
      value: vi.fn(() => undefined),
    });
  });

  afterEach(() => {
    if (createObjectURLDescriptor) Object.defineProperty(URL, "createObjectURL", createObjectURLDescriptor);
    else delete (URL as unknown as { createObjectURL?: unknown }).createObjectURL;
    if (revokeObjectURLDescriptor) Object.defineProperty(URL, "revokeObjectURL", revokeObjectURLDescriptor);
    else delete (URL as unknown as { revokeObjectURL?: unknown }).revokeObjectURL;
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  function createVideo() {
    const video = document.createElement("video");
    vi.spyOn(video, "load").mockImplementation(() => undefined);
    vi.spyOn(video, "pause").mockImplementation(() => undefined);
    return video;
  }

  it("resolves setSource on the first segment without waiting for remaining ranges to reach EOF", async () => {
    const firstChunk = buildMatroskaSeekHeadPrefix(64);
    let secondRangeAborted = false;
    let rangeRequestCount = 0;

    vi.stubGlobal("fetch", vi.fn((_input: RequestInfo | URL, init?: RequestInit) => {
      rangeRequestCount += 1;
      if (rangeRequestCount === 1) {
        return Promise.resolve(makeRangeResponse(firstChunk, 0, 128));
      }
      return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          secondRangeAborted = true;
          reject(new DOMException("Aborted", "AbortError"));
        }, { once: true });
      });
    }));

    const video = createVideo();
    const engine = new ClientMkvEngine(video, RUNTIME_ASSETS, "h264");
    const setSourcePromise = engine.setSource("/api/v1/items/movie-1/stream?sourceId=src-1");

    const worker = FakeWorker.instances[0];
    const mediaSource = FakeMediaSource.instances[0];
    expect(worker).toBeDefined();
    expect(mediaSource).toBeDefined();

    worker.emit({ type: "ready" });
    await vi.waitFor(() => {
      expect(worker.posted.some((msg) => (msg as { type?: string }).type === "data")).toBe(true);
    });

    // Emit init and segment back-to-back BEFORE MediaSource opens to verify strict serialization.
    const initBytes = new Uint8Array([1, 2, 3, 4]).buffer;
    const segmentBytes = new Uint8Array([5, 6, 7, 8, 9]).buffer;
    worker.emit({ type: "init", initSegment: initBytes, codec: "avc1.640028" });
    worker.emit({
      type: "segment",
      mediaSegment: segmentBytes,
      mediaDurationMs: 4_000,
      processingDurationMs: 1_000,
    });

    mediaSource.open();
    await setSourcePromise;

    expect(rangeRequestCount).toBe(2);
    expect(mediaSource.sourceBuffers).toHaveLength(1);
    expect(mediaSource.sourceBuffers[0].appended.map((buf) => buf.byteLength)).toEqual([4, 5]);
    expect(engine.performance?.speedX).toBe(4);

    engine.destroy();
    expect(secondRangeAborted).toBe(true);
    expect(worker.terminated).toBe(true);
  });

  it("rejects setSource when the worker finishes without producing a playable segment", async () => {
    const onlyChunk = buildMatroskaSeekHeadPrefix(64);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve(makeRangeResponse(onlyChunk, 0, 64))));

    const video = createVideo();
    const engine = new ClientMkvEngine(video, RUNTIME_ASSETS, "h264");
    const setSourcePromise = engine.setSource("/api/v1/items/movie-empty/stream");

    const worker = FakeWorker.instances[0];
    const mediaSource = FakeMediaSource.instances[0];
    mediaSource.open();
    worker.emit({ type: "ready" });
    await vi.waitFor(() => {
      expect(worker.posted.some((msg) => (msg as { type?: string }).type === "flush")).toBe(true);
    });

    worker.emit({ type: "done" });

    await expect(setSourcePromise).rejects.toThrow("MKV 流已结束，但未产生可播放媒体片段");
    expect(engine.error?.message).toContain("未产生可播放媒体片段");
    expect(worker.terminated).toBe(true);
  });

  it("dispatches a video error event when a worker or range error occurs after startup", async () => {
    const firstChunk = buildMatroskaSeekHeadPrefix(64);
    let rejectSecondRange!: (error: unknown) => void;
    let calls = 0;
    vi.stubGlobal("fetch", vi.fn(() => {
      calls += 1;
      if (calls === 1) return Promise.resolve(makeRangeResponse(firstChunk, 0, 128));
      return new Promise<Response>((_resolve, reject) => { rejectSecondRange = reject; });
    }));

    const video = createVideo();
    const errorListener = vi.fn();
    video.addEventListener("error", errorListener);

    const engine = new ClientMkvEngine(video, RUNTIME_ASSETS, "h264");
    const setSourcePromise = engine.setSource("/api/v1/items/movie-post-err/stream");

    const worker = FakeWorker.instances[0];
    const mediaSource = FakeMediaSource.instances[0];
    mediaSource.open();
    worker.emit({ type: "ready" });
    await vi.waitFor(() => {
      expect(worker.posted.some((msg) => (msg as { type?: string }).type === "data")).toBe(true);
    });

    worker.emit({ type: "init", initSegment: new Uint8Array([1, 2]).buffer, codec: "avc1.640028" });
    worker.emit({
      type: "segment",
      mediaSegment: new Uint8Array([3, 4]).buffer,
      mediaDurationMs: 2_000,
      processingDurationMs: 1_000,
    });
    await setSourcePromise;

    rejectSecondRange(new Error("range read failed"));
    await vi.waitFor(() => {
      expect(errorListener).toHaveBeenCalledTimes(1);
    });
    expect(engine.error?.message).toBe("range read failed");

    worker.emit({ type: "error", message: "worker crashed after start" });
    expect(errorListener).toHaveBeenCalledTimes(2);
    expect(engine.error?.message).toBe("worker crashed after start");

    engine.destroy();
  });

  it("probes 10-bit HEVC accurately in sourceRequiresRemux instead of falling for 8-bit HEVC MSE", async () => {
    const onlyChunk = buildMatroskaSeekHeadPrefix(64);
    vi.stubGlobal("fetch", vi.fn(() => Promise.resolve(makeRangeResponse(onlyChunk, 0, 64))));
    // Browser supports 8-bit HEVC Main (`hvc1.1.6.*`) ONLY, NOT 10-bit Main 10 (`hvc1.2.4.*`).
    FakeMediaSource.isTypeSupported.mockImplementation((mime: string) => mime.includes("hvc1.1.6."));

    const video = createVideo();
    const tenBitFacts = {
      codec: "hevc",
      family: "hevc" as const,
      width: 1920,
      height: 1080,
      bitDepth: 10,
      profile: "Main 10",
      level: 120,
    };
    const engine = new ClientMkvEngine(video, RUNTIME_ASSETS, "hevc", tenBitFacts);
    const setSourcePromise = engine.setSource("/api/v1/items/movie-hevc10/stream");

    const worker = FakeWorker.instances[0];
    expect(worker.posted[0]).toMatchObject({ type: "init", mode: "sdr" });
    engine.destroy();
    await setSourcePromise.catch(() => undefined);

    // When the browser DOES support 10-bit HEVC Main 10 MSE, it selects `hevc-remux`.
    FakeMediaSource.isTypeSupported.mockImplementation((mime: string) => mime.includes("hvc1.2.4."));
    const engineRemux = new ClientMkvEngine(video, RUNTIME_ASSETS, "hevc", tenBitFacts);
    const remuxPromise = engineRemux.setSource("/api/v1/items/movie-hevc10-remux/stream");
    const remuxWorker = FakeWorker.instances[1];
    expect(remuxWorker.posted[0]).toMatchObject({ type: "init", mode: "hevc-remux" });
    engineRemux.destroy();
    await remuxPromise.catch(() => undefined);
  });
});
