// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PlayerCaptionOverlay } from "../src/features/player/components/player-caption-overlay";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("LuxPlayer caption overlay timing", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.unstubAllGlobals();
  });

  it("shows a loading status and reapplies offset from original cue times", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({
      ok: true,
      headers: new Headers({ "content-length": "50" }),
      body: null,
      text: async () => "1\n00:00:01,000 --> 00:00:02,000\n字幕内容",
    }));
    const statuses: Array<string | null> = [];
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-1", label: "中文", format: "srt", src: "/caption.srt" }}
          currentTime={1.6}
          captionOffset={0.5}
          captionDuration={10}
          onStatusChange={(status) => statuses.push(status)}
        />,
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(statuses).toContain("字幕加载中…");
    expect(statuses.at(-1)).toBeNull();
    expect(container.querySelector(".lux-player-caption-text")?.textContent).toBe("字幕内容");

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-1", label: "中文", format: "srt", src: "/caption.srt" }}
          currentTime={1.6}
          captionOffset={1}
          captionDuration={10}
        />,
      );
    });
    expect(container.querySelector(".lux-player-caption-text")).toBeNull();

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-1", label: "中文", format: "srt", src: "/caption.srt" }}
          currentTime={1.6}
          captionOffset={0.5}
          captionDuration={1.75}
        />,
      );
    });
    expect(container.querySelector(".lux-player-caption-text")?.textContent).toBe("字幕内容");
  });

  it("renders overlapping runtime cues as safe styled React nodes", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={null}
          currentTime={1}
          runtimeCues={[
            { id: "mkv:1:0", start: 0, end: 2, text: "上层", layer: 1, runs: [{ text: "上层", color: "rgba(255, 0, 0, 1.000)", bold: true }] },
            { id: "mkv:1:1", start: 0, end: 2, text: "下层", layer: 0 },
          ]}
        />,
      );
    });
    expect(container.querySelectorAll(".lux-player-caption-text")).toHaveLength(2);
    expect(container.textContent).toContain("上层");
    expect(container.querySelector("strong")).toBeNull();
  });

  it("terminates the one-shot subtitle parser worker immediately after parsing completes", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({
      ok: true,
      headers: new Headers({ "content-length": "42" }),
      body: null,
      text: async () => "1\n00:00:01,000 --> 00:00:03,000\n即时销毁测试",
    }));
    const terminateSpy = vi.fn();
    class MockWorker {
      onmessage: ((event: MessageEvent) => void) | null = null;
      onerror: ((event: ErrorEvent) => void) | null = null;
      postMessage(request: { requestId: number }) {
        queueMicrotask(() => {
          this.onmessage?.({
            data: {
              type: "PARSED",
              requestId: request.requestId,
              cues: [{ id: "1", start: 1, end: 3, text: "即时销毁测试" }],
            },
          } as MessageEvent);
        });
      }
      terminate = terminateSpy;
    }
    vi.stubGlobal("Worker", MockWorker);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-w", label: "中文", format: "srt", src: "/caption.srt" }}
          currentTime={2}
        />,
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector(".lux-player-caption-text")?.textContent).toBe("即时销毁测试");
    expect(terminateSpy).toHaveBeenCalledTimes(1);
  });

  it("positions ASS top/middle/bottom alignments independently across the full overlay frame", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={null}
          currentTime={1}
          runtimeCues={[
            { id: "top", start: 0, end: 2, text: "顶部字幕", alignment: 8 },
            { id: "mid", start: 0, end: 2, text: "中部字幕", alignment: 5 },
            { id: "bot-left", start: 0, end: 2, text: "左下字幕", alignment: 1 },
          ]}
        />,
      );
    });

    const items = Array.from(container.querySelectorAll<HTMLElement>(".lux-player-caption-text"));
    expect(items).toHaveLength(3);
    const byText = new Map(items.map((el) => [el.textContent, el]));
    expect(byText.get("顶部字幕")?.style.position).toBe("absolute");
    expect(byText.get("顶部字幕")?.style.top).toContain("6%");
    expect(byText.get("中部字幕")?.style.position).toBe("absolute");
    expect(byText.get("中部字幕")?.style.top).toBe("50%");
    expect(byText.get("左下字幕")?.style.alignSelf).toBe("flex-start");
    expect(byText.get("左下字幕")?.style.textAlign).toBe("left");
  });

  it("does not construct or leak a parser worker when unmounted while caption fetch is pending", async () => {
    let resolveFetch!: (response: unknown) => void;
    vi.stubGlobal("fetch", vi.fn(() => new Promise((resolve) => {
      resolveFetch = resolve;
    })));
    const workerConstructed = vi.fn();
    const workerTerminated = vi.fn();
    class SpyWorker {
      onmessage: ((event: MessageEvent) => void) | null = null;
      onerror: ((event: ErrorEvent) => void) | null = null;
      constructor() {
        workerConstructed();
      }
      postMessage() {}
      terminate = workerTerminated;
    }
    vi.stubGlobal("Worker", SpyWorker);

    const onStatusChange = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-unmount", label: "中文", format: "srt", src: "/caption-slow.srt" }}
          currentTime={1}
          onStatusChange={onStatusChange}
        />,
      );
    });

    // Unmount before fetch resolves.
    await act(async () => root?.unmount());
    root = undefined;

    await act(async () => {
      resolveFetch({
        ok: true,
        headers: new Headers({ "content-length": "42" }),
        body: null,
        text: async () => "1\n00:00:01,000 --> 00:00:03,000\n延迟返回",
      });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(workerConstructed).not.toHaveBeenCalled();
    expect(workerTerminated).not.toHaveBeenCalled();
  });

  it("surfaces invalid non-UTF-8 caption encoding errors instead of swallowing them as generic load failures", async () => {
    const invalidUtf8 = new Uint8Array([0xff, 0xfe, 0x80, 0x81]);
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(invalidUtf8);
        controller.close();
      },
    });
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({
      ok: true,
      headers: new Headers({ "content-length": String(invalidUtf8.byteLength) }),
      body: stream,
    }));

    const statuses: Array<string | null> = [];
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-gbk", label: "GBK", format: "srt", src: "/caption-gbk.srt" }}
          currentTime={1}
          onStatusChange={(status) => statuses.push(status)}
        />,
      );
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    expect(statuses.at(-1)).toBe("字幕内容编码无效");

    // Non-streaming response path with arrayBuffer() also surfaces decoding errors.
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({
      ok: true,
      headers: new Headers({ "content-length": String(invalidUtf8.byteLength) }),
      body: null,
      arrayBuffer: async () => invalidUtf8.buffer.slice(0),
    }));
    statuses.length = 0;

    await act(async () => {
      root?.render(
        <PlayerCaptionOverlay
          source={{ id: "caption-gbk-2", label: "GBK2", format: "srt", src: "/caption-gbk-2.srt" }}
          currentTime={1}
          onStatusChange={(status) => statuses.push(status)}
        />,
      );
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    expect(statuses.at(-1)).toBe("字幕内容编码无效");
  });
});
