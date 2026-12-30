// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  LuxPluginIcon,
  normalizeSafePluginIconUrl,
  resolveLuxPluginIconSpec,
} from "../src/features/admin/plugins/PluginIcon";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("PluginIcon URL validation and spec resolution", () => {
  it("accepts only safe same-origin icon paths", () => {
    expect(normalizeSafePluginIconUrl("/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.2.0")).toBe(
      "/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.2.0",
    );
    expect(normalizeSafePluginIconUrl("/favicon.svg")).toBe("/favicon.svg");

    for (const unsafe of [
      "",
      "   ",
      "https://example.com/icon.png",
      "http://example.com/icon.png",
      "//evil.example/icon.png",
      "/source-icons/../secret.png",
      "javascript:alert(1)",
      "data:image/svg+xml,<svg/>",
      "/icon with spaces.png",
      "/icon\\bad.png",
    ]) {
      expect(normalizeSafePluginIconUrl(unsafe)).toBeNull();
    }
  });

  it("prioritizes plugin-provided iconUrl and falls back to bespoke Lux plugin specs", () => {
    const customSpec = resolveLuxPluginIconSpec({
      id: "org.lux.tmdb",
      name: "TMDb",
      category: "SCRAPER",
      capabilities: ["metadata.search"],
      iconUrl: "/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.0.0",
    });
    expect(customSpec.isCustomImage).toBe(true);
    expect(customSpec.imageUrl).toBe("/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.0.0");
    expect(customSpec.tone).toBe("teal");

    expect(
      resolveLuxPluginIconSpec({ id: "org.lux.douban", name: "豆瓣", category: "SCRAPER" }),
    ).toMatchObject({ key: "douban", tone: "emerald", isCustomImage: false });

    expect(
      resolveLuxPluginIconSpec({
        id: "org.lux.strm-media-info",
        name: "STRM 媒体信息",
        category: "MEDIA",
        capabilities: ["media.probe"],
      }),
    ).toMatchObject({ key: "strm-media-info", tone: "sky" });

    expect(
      resolveLuxPluginIconSpec({
        id: "org.lux.notify-telegram",
        name: "Telegram 通知",
        category: "NOTIFICATION",
        capabilities: ["notification.send"],
      }),
    ).toMatchObject({ key: "notify-telegram", tone: "sky", isCustomImage: false });

    expect(
      resolveLuxPluginIconSpec({
        id: "org.thirdparty.unknown",
        name: "自定义工具",
        category: "AUTOMATION",
      }),
    ).toMatchObject({ key: "category:automation", tone: "violet" });
  });
});

describe("LuxPluginIcon rendering", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
  });

  it("renders custom plugin icon image and gracefully falls back to built-in SVG on load error", async () => {
    await act(async () => {
      root.render(
        createElement(LuxPluginIcon, {
          plugin: {
            id: "org.lux.tmdb",
            name: "TMDb",
            category: "SCRAPER",
            iconUrl: "/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.0.0",
          },
        }),
      );
    });

    const img = container.querySelector("img.lux-admin-plugin-icon-img") as HTMLImageElement | null;
    expect(img).not.toBeNull();
    expect(img?.getAttribute("src")).toBe("/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.0.0");

    await act(async () => {
      img?.dispatchEvent(new Event("error"));
    });

    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("svg.lux-admin-plugin-icon-svg")).not.toBeNull();
  });
});
