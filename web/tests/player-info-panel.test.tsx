// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PlayerInfoSection } from "../src/features/player/components/player-info-section";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const GROUPS = [
  {
    title: "播放",
    rows: [
      { label: "播放方式", value: "服务端 HLS" },
      { label: "服务端档位", value: "档位 4 · 软件转码" },
    ],
  },
  {
    title: "输出",
    rows: [
      { label: "视频", value: "H.264 · 源 HEVC" },
      { label: "编码帧率", value: "24.0 fps" },
      { label: "编码速度", value: "1.53×" },
    ],
  },
];

describe("PlayerInfoSection", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  function render() {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    act(() => {
      root?.render(
        <PlayerInfoSection
          groups={GROUPS}
          copyText={"【播放】\n播放方式：服务端 HLS"}
        />,
      );
    });
    return { element: container };
  }

  it("renders grouped key/value rows under group headings", () => {
    const { element } = render();
    expect(element.querySelector('[data-settings-section="info"]')).not.toBeNull();
    const headings = [...element.querySelectorAll("h5")].map((heading) => heading.textContent);
    expect(headings).toEqual(["播放", "输出"]);
    const rows = [...element.querySelectorAll(".lux-player-info-row")].map((row) => [
      row.querySelector("dt")?.textContent,
      row.querySelector("dd")?.textContent,
    ]);
    expect(rows).toEqual([
      ["播放方式", "服务端 HLS"],
      ["服务端档位", "档位 4 · 软件转码"],
      ["视频", "H.264 · 源 HEVC"],
      ["编码帧率", "24.0 fps"],
      ["编码速度", "1.53×"],
    ]);
  });

  it("copies the session dump", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    const { element } = render();

    const copyButton = element.querySelector('[aria-label="复制播放信息"]');
    expect(copyButton).not.toBeNull();
    await act(async () => {
      copyButton?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    });
    expect(writeText).toHaveBeenCalledWith("【播放】\n播放方式：服务端 HLS");
  });

  it("resets copied feedback after timeout, on lifecycleKey switch, and clears timer on unmount", async () => {
    vi.useFakeTimers();
    const clearTimeoutSpy = vi.spyOn(window, "clearTimeout");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    try {
      act(() => {
        root?.render(
          <PlayerInfoSection
            groups={GROUPS}
            copyText={"item-1"}
            lifecycleKey="item-1:src-1"
          />,
        );
      });

      const button = () => container?.querySelector<HTMLButtonElement>('[aria-label="复制播放信息"]');
      expect(button()?.getAttribute("data-copied")).toBe("false");
      expect(button()?.getAttribute("title")).toBe("复制播放信息");

      await act(async () => {
        button()?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
        await Promise.resolve();
      });
      expect(button()?.getAttribute("data-copied")).toBe("true");
      expect(button()?.getAttribute("title")).toBe("已复制");

      // Auto-resets after 2 seconds.
      act(() => {
        vi.advanceTimersByTime(2_000);
      });
      expect(button()?.getAttribute("data-copied")).toBe("false");
      expect(button()?.getAttribute("title")).toBe("复制播放信息");

      // Resets immediately when switching items / playback sessions.
      await act(async () => {
        button()?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
        await Promise.resolve();
      });
      expect(button()?.getAttribute("data-copied")).toBe("true");

      act(() => {
        root?.render(
          <PlayerInfoSection
            groups={GROUPS}
            copyText={"item-2"}
            lifecycleKey="item-2:src-1"
          />,
        );
      });
      expect(button()?.getAttribute("data-copied")).toBe("false");

      // Clears pending timer cleanly when the info panel closes/unmounts.
      await act(async () => {
        button()?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
        await Promise.resolve();
      });
      expect(button()?.getAttribute("data-copied")).toBe("true");
      clearTimeoutSpy.mockClear();

      act(() => root?.unmount());
      root = undefined;
      expect(clearTimeoutSpy).toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });
});
