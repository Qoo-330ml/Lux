// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";
import { MediaInfoPanel } from "../src/features/detail/MediaInfoPanel";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaInfoPanel stream details", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it("renders ratio frame rates, source bitrate, channel layouts, and PGS subtitles", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MediaInfoPanel
          source={{
            id: "source-1",
            sourceKind: "STRM_URL",
            bitrate: 36_920_359,
            streams: [
              {
                index: 0,
                type: "VIDEO",
                codec: "h264",
                details: {
                  Width: 1920,
                  Height: 1080,
                  AverageFrameRate: "24/1",
                },
              },
              {
                index: 1,
                type: "AUDIO",
                codec: "truehd",
                details: { Channels: 8, SampleRate: "48000" },
              },
              {
                index: 2,
                type: "SUBTITLE",
                codec: "hdmv_pgs_subtitle",
                language: "chi",
                title: "简体字幕",
                isDefault: true,
              },
            ],
          }}
        />,
      );
    });

    const text = container.textContent ?? "";
    expect(text).toContain("帧率24 fps");
    expect(text).toContain("码率36.92 Mbps");
    expect(text).toContain("布局7.1");
    expect(text).toContain("音质无损高清");
    expect(text).toContain("PGSSUB");
    expect(text).toContain("中文 (简体)");
  });

  it("accurately labels lossy audio, plain DTS, Traditional/generic Chinese subtitles, and handles clipboard failures safely", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MediaInfoPanel
          source={{
            id: "source-2",
            sourceKind: "STRM_URL",
            externalUrl: "https://media.example.invalid/video.mkv",
            streams: [
              {
                index: 0,
                type: "AUDIO",
                codec: "aac",
                language: "eng",
                details: { Channels: 2, SampleRate: "48000", BitRate: 192_000 },
              },
              {
                index: 1,
                type: "AUDIO",
                codec: "dts",
                language: "eng",
                title: "DTS 5.1",
                details: { Channels: 6, SampleRate: "48000", BitRate: 1_536_000 },
              },
              {
                index: 2,
                type: "SUBTITLE",
                codec: "subrip",
                language: "zh-TW",
                title: "繁體字幕",
              },
              {
                index: 3,
                type: "SUBTITLE",
                codec: "subrip",
                language: "chi",
              },
            ],
          }}
        />,
      );
    });

    const cards = Array.from(container.querySelectorAll(".lux-media-stream-card"));
    expect(cards[0]?.textContent).not.toContain("无损高清");
    expect(cards[1]?.textContent).toContain("DTS");
    expect(cards[1]?.textContent).not.toContain("DTS-HD MA");
    expect(cards[1]?.textContent).not.toContain("无损高清");
    expect(cards[2]?.textContent).toContain("中文 (繁体)");
    expect(cards[3]?.textContent).toContain("语言中文");
    expect(cards[3]?.textContent).not.toContain("中文 (简体)");

    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText: () => Promise.reject(new Error("insecure origin")) },
    });
    const originalExecCommand = document.execCommand;
    document.execCommand = () => false;

    try {
      await act(async () => {
        container.querySelector<HTMLButtonElement>(".lux-media-details-toggle")?.click();
      });
      await act(async () => {
        container.querySelector<HTMLButtonElement>(".lux-media-address-copy")?.click();
        await Promise.resolve();
      });
      expect(container.querySelector(".lux-media-address-copy")?.textContent).toBe("复制失败");
    } finally {
      if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard);
      else Reflect.deleteProperty(navigator, "clipboard");
      document.execCommand = originalExecCommand;
    }
  });

  it("renders compact summary and metadata rows with valid HTML without nesting divs inside spans", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MediaInfoPanel
          itemType="SERIES"
          lastAirDate="2025-05-25"
          status="Ended"
          originalLanguage="en"
          addedAtLabel="2026/01/01"
          source={{
            id: "source-valid-html",
            sourceKind: "LOCAL_FILE",
            qualityLabel: "1080p",
          }}
        />,
      );
    });

    const summary = container.querySelector<HTMLElement>("#media-source-pill");
    expect(summary?.tagName).toBe("DIV");
    expect(container.querySelector("span div")).toBeNull();
    const directChildren = Array.from(summary?.children ?? []);
    expect(directChildren.length).toBeGreaterThanOrEqual(4);
    expect(directChildren.every((child) => child.tagName === "SPAN")).toBe(true);
    expect(summary?.textContent).toContain("最后播出2025-05-25");
    expect(summary?.textContent).toContain("状态Ended");
    expect(summary?.textContent).toContain("原始语言英语");
  });
});
