// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  HexPluginIcon,
  LuxPluginIcon,
  normalizeSafePluginIconUrl,
  resolveHexPluginIconSpec,
  resolveLuxPluginIconSpec,
} from "../src/features/admin/plugins/PluginIcon";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("PluginIcon URL validation and spec resolution", () => {
  it("accepts only safe same-origin icon paths and rewrites legacy HexGate plugin paths", () => {
    expect(normalizeSafePluginIconUrl("/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.2.0")).toBe(
      "/api/v1/admin/plugins/org.lux.tmdb/icon?v=1.2.0",
    );
    expect(normalizeSafePluginIconUrl("/source-icons/tg.svg")).toBe("/source-icons/tg.svg");
    expect(normalizeSafePluginIconUrl("/api/plugins/custom/ui/icon.svg")).toBe(
      "/api/hex/plugins/custom/ui/icon.svg",
    );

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
    ).toMatchObject({ key: "notify-telegram", imageUrl: "/source-icons/tg.svg", tone: "sky" });

    expect(
      resolveLuxPluginIconSpec({
        id: "org.thirdparty.unknown",
        name: "自定义工具",
        category: "AUTOMATION",
      }),
    ).toMatchObject({ key: "category:automation", tone: "violet" });
  });

  it("resolves HexGate package icons from manifest/API, bundled source-icons, and bespoke vectors", () => {
    expect(
      resolveHexPluginIconSpec({
        id: "custom-src",
        category: "source",
        icon_url: "/api/hex/plugins/custom-src/ui/icon.svg",
      }),
    ).toMatchObject({
      isCustomImage: true,
      imageUrl: "/api/hex/plugins/custom-src/ui/icon.svg",
    });

    expect(
      resolveHexPluginIconSpec({
        id: "custom-legacy",
        category: "source",
        manifest: { ui_entry: { icon: "/api/plugins/custom-legacy/ui/logo.png" } },
      }),
    ).toMatchObject({
      isCustomImage: true,
      imageUrl: "/api/hex/plugins/custom-legacy/ui/logo.png",
    });

    expect(resolveHexPluginIconSpec({ id: "pansou", category: "source" })).toMatchObject({
      key: "hex:pansou",
      imageUrl: "/source-icons/pansou.png",
      frame: "full",
    });
    expect(resolveHexPluginIconSpec({ id: "tg", category: "source" })).toMatchObject({
      key: "hex:tg",
      imageUrl: "/source-icons/tg.svg",
      frame: "padded",
    });
    expect(resolveHexPluginIconSpec({ id: "115", category: "storage" })).toMatchObject({
      key: "hex:115",
      tone: "blue",
      isCustomImage: false,
    });
    expect(resolveHexPluginIconSpec({ id: "qbittorrent", category: "downloader" })).toMatchObject({
      key: "hex:qbittorrent",
      tone: "blue",
    });
    expect(resolveHexPluginIconSpec({ id: "unknown-dl", category: "downloader" })).toMatchObject({
      key: "hex-category:downloader",
      tone: "amber",
    });
  });
});

describe("LuxPluginIcon and HexPluginIcon rendering", () => {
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

  it("renders bundled source icon for HexGate tg plugin and built-in SVG for 115 storage", async () => {
    await act(async () => {
      root.render(
        createElement(
          "div",
          null,
          createElement(HexPluginIcon, { pkg: { id: "tg", category: "source" } }),
          createElement(HexPluginIcon, { pkg: { id: "115", category: "storage" } }),
        ),
      );
    });

    const imgs = container.querySelectorAll("img.lux-admin-plugin-icon-img");
    expect(imgs).toHaveLength(1);
    expect(imgs[0]?.getAttribute("src")).toBe("/source-icons/tg.svg");
    expect(container.querySelector('[data-plugin-icon="hex:115"] svg')).not.toBeNull();
  });
});
