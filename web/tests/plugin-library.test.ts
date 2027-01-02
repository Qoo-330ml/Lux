// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter } from "react-router-dom";
import { AdminPluginsPage, pluginCategoryLabel } from "../src/features/admin/AdminPluginsPage";
import { looksLikeUrlField } from "../src/features/admin/plugins/configHelpers";
import { api } from "../src/lib/api/client";
import type { AdminPlugin } from "../src/lib/api/types";
import { stylesheet as allStyles } from "./style-source.mjs";

const pluginLibraryCss = readFileSync(resolve(process.cwd(), "src/features/admin/plugin-library.css"), "utf8");
const reactCss = allStyles;

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const configuredPlugin: AdminPlugin = {
  id: "org.lux.tmdb",
  name: "TMDb 元数据插件",
  description: "使用 TMDb 补全电影和剧集元数据、海报与背景图。",
  category: "SCRAPER",
  version: "1.0.0",
  runtime: "process",
  capabilities: ["metadata.search"],
  status: "READY",
  running: true,
  lastError: null,
  installed: true,
  enabled: true,
  configured: true,
  available: true,
  configurable: true,
  configFields: [{
    key: "apiKey",
    label: "TMDb API Key",
    type: "password",
    required: false,
    sensitive: true,
    description: "可选。留空时使用 TMDb 插件自己的默认凭据。",
  }],
  configSource: "PLUGIN_DEFAULT",
};

const tmdbManifestConfigFields: AdminPlugin["configFields"] = [
  ...configuredPlugin.configFields,
  {
    key: "readAccessToken",
    label: "TMDb Read Access Token",
    type: "password",
    required: false,
    sensitive: true,
  },
  {
    key: "preferredLanguage",
    label: "首选语言",
    type: "select",
    required: false,
    sensitive: false,
    defaultValue: "zh-CN",
    options: [
      { value: "zh-CN", label: "简体中文" },
      { value: "zh-TW", label: "繁體中文" },
      { value: "en-US", label: "英语 (English)" },
    ],
  },
  {
    key: "languageFallbackEnabled",
    label: "语言回退",
    type: "toggle",
    required: false,
    sensitive: false,
    defaultValue: false,
  },
  {
    key: "fallbackLanguages",
    label: "备选语言顺序",
    type: "select",
    required: false,
    sensitive: false,
    multiple: true,
    options: [
      { value: "zh-CN", label: "简体中文" },
      { value: "zh-TW", label: "繁體中文" },
      { value: "en-US", label: "英语 (English)" },
    ],
  },
  {
    key: "alternateApiEnabled",
    label: "替代 API 地址",
    type: "toggle",
    required: false,
    sensitive: false,
    defaultValue: false,
  },
  {
    key: "apiBaseUrlPreset",
    label: "TMDb API 地址",
    type: "select",
    required: false,
    sensitive: false,
    options: [
      { value: "official", label: "https://api.themoviedb.org" },
      { value: "alternate", label: "https://api.tmdb.org" },
      { value: "custom", label: "自定义" },
    ],
  },
  {
    key: "apiBaseUrl",
    label: "自定义 TMDb API 地址",
    type: "text",
    required: false,
    sensitive: false,
    defaultValue: "https://api.themoviedb.org",
  },
  {
    key: "titleAliasReplacementEnabled",
    label: "标题别名替换",
    type: "toggle",
    required: false,
    sensitive: false,
    description: "当tmdb语言检索不到中文名称时，尝试使用中文别名替换",
  },
];

let currentPlugin = configuredPlugin;

describe("pluginCategoryLabel", () => {
  it("labels scraper plugins for administrators", () => {
    expect(pluginCategoryLabel("SCRAPER")).toBe("刮削器");
  });

  it("keeps unknown third-party categories visible", () => {
    expect(pluginCategoryLabel("TRANSCODER")).toBe("TRANSCODER");
  });
});

describe("AdminPluginsPage plugin cards", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    currentPlugin = configuredPlugin;
    vi.spyOn(api, "adminPlugins").mockImplementation(async () => ({ plugins: [currentPlugin], total: 1 }));
    vi.spyOn(api, "adminInstalledPlugins").mockImplementation(async () => ({ plugins: currentPlugin.installed ? [currentPlugin] : [], total: currentPlugin.installed ? 1 : 0 }));
    vi.spyOn(api, "adminPluginStore").mockResolvedValue({ urls: ["https://github.com/Qoo-330ml/Lux-plugins"], url: "https://github.com/Qoo-330ml/Lux-plugins", defaultUrl: "https://github.com/Qoo-330ml/Lux-plugins" });
    vi.spyOn(api, "updateAdminPluginStore").mockResolvedValue({ urls: ["https://github.com/Qoo-330ml/Lux-plugins"], url: "https://github.com/Qoo-330ml/Lux-plugins", defaultUrl: "https://github.com/Qoo-330ml/Lux-plugins" });
    vi.spyOn(api, "updateAdminPluginConfig").mockResolvedValue({ plugin: configuredPlugin });
    vi.spyOn(api, "uploadAdminPluginConfigImage").mockResolvedValue({
      assetId: `sha256:${"a".repeat(64)}`,
      contentType: "image/png",
      configured: true,
    });
    vi.spyOn(api, "updateAdminPluginEnabled").mockImplementation(async (_pluginId, enabled) => ({ plugin: { ...currentPlugin, enabled, available: enabled } }));
    vi.spyOn(api, "runAdminPlugin").mockResolvedValue({ operationId: "operation-1", jobs: [] });
    vi.spyOn(api, "installAdminPlugin").mockResolvedValue({ plugin: configuredPlugin });
    vi.spyOn(api, "updateAdminPlugin").mockResolvedValue({ plugin: configuredPlugin });
    vi.spyOn(api, "uninstallAdminPlugin").mockResolvedValue(undefined);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  async function waitForConfigDialog() {
    let dialog: HTMLElement | null = null;
    await vi.waitFor(() => {
      dialog = document.querySelector<HTMLElement>('[role="dialog"]');
      expect(dialog).not.toBeNull();
      expect(dialog?.textContent).not.toContain("正在加载配置");
    });
    return dialog;
  }

  async function renderPage() {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(
        createElement(
          QueryClientProvider,
          { client: queryClient },
          createElement(MemoryRouter, null, createElement(AdminPluginsPage)),
        ),
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }

  it("shows plugin cards before the store source and installed list finish loading", async () => {
    vi.mocked(api.adminInstalledPlugins).mockReturnValueOnce(new Promise(() => {}));
    vi.mocked(api.adminPluginStore).mockReturnValueOnce(new Promise(() => {}));

    await renderPage();

    expect(container.querySelector(".lux-admin-plugin-card")).toBeTruthy();
    expect(container.querySelector(".lux-admin-page-state")).toBeNull();
    expect(container.textContent).toContain("TMDb 元数据插件");
  });

  it("keeps plugin cards compact and exposes version, category, and install state", async () => {
    await renderPage();

    const card = container.querySelector<HTMLElement>(".lux-admin-plugin-card");
    expect(card).toBeTruthy();
    expect(card?.textContent).toContain("TMDb 元数据插件");
    expect(card?.textContent).toContain("使用 TMDb 补全电影和剧集元数据、海报与背景图。");
    expect(card?.textContent).toContain("v1.0.0");
    expect(card?.textContent).toContain("刮削器");
    expect(card?.textContent).toContain("已安装");
    expect(card?.textContent).not.toContain("metadata.search");
    expect(card?.textContent).not.toContain("BUILT_IN_COMPATIBILITY");
    expect(card?.querySelector('[aria-label="配置 TMDb 元数据插件"]')).toBeTruthy();
  });

  it("keeps the plugin store source behind a compact entry and opens its settings dialog", async () => {
    await renderPage();

    expect(container.querySelector(".lux-admin-plugin-store")).toBeNull();
    const trigger = container.querySelector<HTMLButtonElement>('[aria-label="设置插件商店来源"]');
    expect(trigger).toBeTruthy();
    expect(trigger?.textContent).toContain("插件商店来源");

    await act(async () => trigger?.click());

    const dialog = container.querySelector<HTMLElement>('[role="dialog"]');
    const input = dialog?.querySelector<HTMLInputElement>("#lux-plugin-store-url");
    expect(dialog).toBeTruthy();
    expect(dialog?.textContent).toContain("插件商店来源");
    expect(input?.value).toBe("");
    expect(dialog?.querySelectorAll(".lux-admin-plugin-store-source-tag")).toHaveLength(1);
    expect(dialog?.textContent).toContain("https://github.com/Qoo-330ml/Lux-plugins");
    expect(dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false);

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="关闭插件商店来源设置"]')?.click();
    });
    expect(container.querySelector('[role="dialog"]')).toBeNull();
  });

  it("adds removals and saves plugin store sources as tags", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="设置插件商店来源"]')?.click();
    });
    const dialog = container.querySelector<HTMLElement>('[role="dialog"]');
    const input = dialog?.querySelector<HTMLInputElement>("#lux-plugin-store-url");
    expect(input).toBeTruthy();

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "https://plugins.example.com/index.json");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="添加插件商店来源"]')?.click();
    });

    expect(dialog?.querySelectorAll(".lux-admin-plugin-store-source-tag")).toHaveLength(2);
    expect(dialog?.textContent).toContain("https://plugins.example.com/index.json");

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="移除插件商店来源 https://github.com/Qoo-330ml/Lux-plugins"]')?.click();
    });
    expect(dialog?.querySelectorAll(".lux-admin-plugin-store-source-tag")).toHaveLength(1);

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.updateAdminPluginStore).toHaveBeenCalledWith(["https://plugins.example.com/index.json"]);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
  });

  it("discards unsaved plugin store tags when the dialog is cancelled", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="设置插件商店来源"]')?.click();
    });
    let dialog = container.querySelector<HTMLElement>('[role="dialog"]');
    const input = dialog?.querySelector<HTMLInputElement>("#lux-plugin-store-url");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "https://plugins.example.com/index.json");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="添加插件商店来源"]')?.click();
    });
    expect(dialog?.querySelectorAll(".lux-admin-plugin-store-source-tag")).toHaveLength(2);

    await act(async () => {
      Array.from(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])
        .find((button) => button.textContent === "取消")?.click();
    });
    expect(container.querySelector('[role="dialog"]')).toBeNull();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="设置插件商店来源"]')?.click();
    });
    dialog = container.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog?.querySelectorAll(".lux-admin-plugin-store-source-tag")).toHaveLength(1);
    expect(dialog?.textContent).not.toContain("https://plugins.example.com/index.json");
  });

  it("keeps the plugin heading actions visible instead of clipping them", async () => {
    await renderPage();

    const style = document.createElement("style");
    style.textContent = reactCss;
    document.head.append(style);

    try {
      const actions = container.querySelector<HTMLElement>(".lux-admin-plugin-heading-actions");
      expect(actions).toBeTruthy();
      expect(getComputedStyle(actions!).position).not.toBe("absolute");
      expect(getComputedStyle(actions!).width).not.toBe("1px");
    } finally {
      style.remove();
    }
  });

  it("lays out plugin cards two per row on desktop with a 3-zone header/body/footer structure", async () => {
    vi.mocked(api.adminPlugins).mockResolvedValue({
      plugins: [configuredPlugin, { ...configuredPlugin, id: "org.lux.utility", name: "工具插件" }],
      total: 2,
    });
    await renderPage();

    const grid = container.querySelector<HTMLElement>(".lux-admin-plugin-grid");
    expect(grid).toBeTruthy();
    expect(grid?.querySelectorAll(":scope > .lux-admin-plugin-card")).toHaveLength(2);
    expect(pluginLibraryCss).toMatch(/\.lux-admin-plugin-grid\s*\{[^}]*grid-template-columns:\s*repeat\(2,\s*minmax\(0,\s*1fr\)\);/s);
    expect(pluginLibraryCss).toMatch(/\.lux-admin-plugin-card\s*\{[^}]*flex-direction:\s*column;/s);
    expect(pluginLibraryCss).toMatch(/\.lux-admin-plugin-header\s*\{[^}]*justify-content:\s*space-between;/s);
    expect(pluginLibraryCss).toMatch(/\.lux-admin-plugin-actions\s*\{[^}]*justify-content:\s*space-between;/s);
    expect(pluginLibraryCss).not.toMatch(/align-self:\s*flex-end;/);
  });

  it("keeps plugin rows aligned when the responsive layout becomes one column", () => {
    const tabletRules = pluginLibraryCss.match(/@media \(max-width: 1440px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? "";
    const mobileRules = pluginLibraryCss.match(/@media \(max-width: 640px\)\s*\{([\s\S]*?)\n\}/)?.[1] ?? "";

    expect(tabletRules).toMatch(/\.lux-admin-plugin-grid\s*\{[^}]*grid-template-columns:\s*1fr;/s);
    expect(mobileRules).toMatch(/\.lux-admin-plugin-card\s*\{[^}]*padding:\s*16px;/s);
    expect(pluginLibraryCss).not.toMatch(/\.lux-admin-plugin-card:nth-child\(even\)/);
  });

  it("opens configuration in a separate dialog card", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 TMDb 元数据插件"]')?.click();
    });

    expect(container.querySelector('[role="dialog"]')).toBeNull();
    const dialog = await waitForConfigDialog();
    expect(dialog).toBeTruthy();
    expect(dialog?.getAttribute("aria-modal")).toBe("true");
    expect(dialog?.textContent).toContain("TMDb API Key");
    expect(dialog?.querySelector('input[type="password"]')).toBeTruthy();

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="关闭 TMDb 元数据插件配置"]')?.click();
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it("renders and saves danmaku provider, library scope, and title matching settings", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.danmaku",
      name: "弹幕匹配",
      category: "MEDIA",
      configured: true,
      configValues: {
        libraryIds: ["library-1"],
        matchOriginalFilename: true,
        matchSimplifiedTraditionalTitles: true,
        matchEnglishTitle: false,
        concurrency: 3,
        overwrite: false,
      },
      configFields: [
        {
          key: "providerBaseUrl",
          label: "弹幕 API 地址",
          type: "text",
          required: true,
          sensitive: true,
          description: "Dandanplay 兼容 API 基地址。",
        },
        {
          key: "libraryIds",
          label: "媒体库",
          type: "select",
          required: false,
          sensitive: false,
          multiple: true,
          options: [{ value: "library-1", label: "番剧" }],
          description: "只对选中的媒体库执行弹幕匹配。",
        },
        { key: "matchOriginalFilename", label: "使用原始文件名", type: "toggle", required: false, sensitive: false, defaultValue: true },
        { key: "matchSimplifiedTraditionalTitles", label: "尝试简繁标题", type: "toggle", required: false, sensitive: false, defaultValue: true },
        { key: "matchEnglishTitle", label: "尝试英文标题", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "concurrency", label: "并发数", type: "number", required: false, sensitive: false, defaultValue: 2, minimum: 0, maximum: 64, description: "0 表示不设插件级并发限制。" },
        { key: "overwrite", label: "覆盖已有弹幕文件", type: "toggle", required: false, sensitive: false, defaultValue: false, description: "每次运行都覆盖已有的弹幕 XML。" },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 弹幕匹配"]')?.click();
    });

    const dialog = await waitForConfigDialog();
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-provider-base-url"]')).toBeTruthy();
    expect(dialog?.textContent).toContain("只对选中的媒体库执行弹幕匹配");
    expect(dialog?.textContent).toContain("尝试简繁标题");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="number"]')?.value).toBe("3");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="number"]')?.min).toBe("0");
    expect(dialog?.querySelectorAll('input[type="checkbox"]')).toHaveLength(4);
    expect(dialog?.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[3]?.checked).toBe(false);

    const providerInput = dialog?.querySelector<HTMLInputElement>('[id$="-provider-base-url"]');
    await act(async () => {
      if (providerInput) {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(providerInput, "https://danmu.example/api");
        providerInput.dispatchEvent(new Event("input", { bubbles: true }));
        providerInput.dispatchEvent(new Event("change", { bubbles: true }));
      }
      dialog?.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[2]?.click();
      dialog?.querySelectorAll<HTMLInputElement>('input[type="checkbox"]')[3]?.click();
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });

    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.lux.danmaku", expect.objectContaining({
      providerBaseUrl: "https://danmu.example/api",
      libraryIds: ["library-1"],
      matchOriginalFilename: true,
      matchSimplifiedTraditionalTitles: true,
      matchEnglishTitle: true,
      concurrency: 3,
      overwrite: true,
    }));
  });

  it("renders Emby connection details for any plugin declaring the migration capability", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.migration-editor",
      name: "Emby 迁移助手",
      category: "MIGRATION",
      capabilities: ["migration.emby"],
      configValues: { baseUrl: "http://emby.local:8096", allowPrivateNetwork: false },
      configFields: [
        { key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false },
        { key: "apiKey", label: "Emby API Key", type: "password", required: true, sensitive: true },
        { key: "allowPrivateNetwork", label: "允许连接局域网地址", type: "toggle", required: false, sensitive: false, defaultValue: false },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 Emby 迁移助手"]')?.click();
    });

    const dialog = await waitForConfigDialog();
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-base-url"]')?.value).toBe("http://emby.local:8096");
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-api-key"]')?.type).toBe("password");
    expect(dialog?.textContent).toContain("允许连接局域网地址");
  });

  it("renders arbitrary manifest fields and saves values by their declared keys", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.generic-config",
      name: "通用配置插件",
      capabilities: ["utility.example"],
      configValues: {
        endpoint: "https://api.example.test/v1",
        workerCount: 4,
        mode: "fast",
        tags: ["news"],
        verbose: true,
        note: "保留顺序",
      },
      configFields: [
        { key: "endpoint", label: "服务地址", type: "text", required: true, sensitive: false, defaultValue: "https://api.example.test" },
        { key: "accessToken", label: "访问令牌", type: "password", required: false, sensitive: true },
        { key: "workerCount", label: "并发数", type: "number", required: false, sensitive: false, defaultValue: 2, minimum: 1, maximum: 8 },
        { key: "mode", label: "运行模式", type: "select", required: false, sensitive: false, options: [{ value: "fast", label: "快速" }, { value: "safe", label: "安全" }] },
        { key: "tags", label: "标签", type: "select", multiple: true, required: false, sensitive: false, options: [{ value: "news", label: "新闻" }, { value: "sports", label: "体育" }] },
        { key: "verbose", label: "详细日志", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "note", label: "备注", type: "textarea", required: false, sensitive: false },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 通用配置插件"]')?.click();
    });

    const dialog = await waitForConfigDialog();
    expect(dialog?.textContent).toContain("服务地址");
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-endpoint"]')?.value).toBe("https://api.example.test/v1");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="password"]')?.value).toBe("");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="number"]')?.value).toBe("4");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="number"]')?.min).toBe("1");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="number"]')?.max).toBe("8");
    const selects = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("[role='combobox']") ?? []);
    expect(selects).toHaveLength(2);
    expect(selects[0]?.textContent).toContain("快速");
    expect(selects[1]?.textContent).toContain("新闻");
    expect(dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]')?.checked).toBe(true);
    expect(dialog?.querySelector<HTMLTextAreaElement>("textarea")?.value).toBe("保留顺序");

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.example.generic-config", {
      endpoint: "https://api.example.test/v1",
      workerCount: 4,
      mode: "fast",
      tags: ["news"],
      verbose: true,
      note: "保留顺序",
    });
  });

  it("sends a sensitive manifest field only after it is edited", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.secret-config",
      name: "密钥配置插件",
      capabilities: ["utility.example"],
      configValues: { endpoint: "https://api.example.test" },
      configFields: [
        { key: "endpoint", label: "服务地址", type: "text", required: true, sensitive: false },
        { key: "accessToken", label: "访问令牌", type: "password", required: false, sensitive: true },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 密钥配置插件"]')?.click();
    });
    let dialog = await waitForConfigDialog();
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(vi.mocked(api.updateAdminPluginConfig).mock.calls.at(-1)?.[1]).not.toHaveProperty("accessToken");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 密钥配置插件"]')?.click();
    });
    dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    const token = dialog?.querySelector<HTMLInputElement>('input[type="password"]');
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(token, "secret-token");
      token?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.example.secret-config", {
      endpoint: "https://api.example.test",
      accessToken: "secret-token",
    });
  });

  it("pairs a custom select option with its detail field without hard-coding field names", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.gateway-config",
      name: "网关配置插件",
      capabilities: ["utility.example"],
      configValues: {
        enableCustomGateway: true,
        gatewayPreset: "official",
        gatewayBaseUrl: "https://official.example",
      },
      configFields: [
        { key: "enableCustomGateway", label: "启用自定义网关", type: "toggle", required: false, sensitive: false, defaultValue: false },
        {
          key: "gatewayPreset",
          label: "网关地址",
          type: "select",
          required: false,
          sensitive: false,
          options: [
            { value: "official", label: "https://official.example" },
            { value: "custom", label: "自定义" },
          ],
        },
        { key: "gatewayBaseUrl", label: "自定义网关地址", type: "text", required: false, sensitive: false, defaultValue: "https://official.example" },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 网关配置插件"]')?.click();
    });
    const dialog = await waitForConfigDialog();
    const gate = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]');
    const select = dialog?.querySelector<HTMLButtonElement>("[role='combobox']");
    expect(gate?.checked).toBe(true);
    expect(select?.disabled).toBe(false);
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-custom-gateway-base-url"]')).toBeNull();

    await act(async () => gate?.click());
    expect(dialog?.querySelector<HTMLButtonElement>("[role='combobox']")?.disabled).toBe(true);
    await act(async () => gate?.click());
    expect(dialog?.querySelector<HTMLButtonElement>("[role='combobox']")?.disabled).toBe(false);

    await act(async () => dialog?.querySelector<HTMLButtonElement>("[role='combobox']")?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[role=option][data-value='custom']")?.click());
    const customField = dialog?.querySelector<HTMLInputElement>('[id$="-custom-gateway-base-url"]');
    expect(customField).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(customField, "https://internal.example");
      customField?.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.example.gateway-config", {
      enableCustomGateway: true,
      gatewayPreset: "custom",
      gatewayBaseUrl: "https://internal.example",
    });
  });

  it("renders TMDb language preference, fallback switch, and ordered multi-select", async () => {
    currentPlugin = {
      ...configuredPlugin,
      configValues: {
        preferredLanguage: "zh-CN",
        languageFallbackEnabled: false,
        titleAliasReplacementEnabled: false,
        originalLanguageEnabled: false,
        fallbackLanguages: ["zh-TW"],
        alternateApiEnabled: true,
        apiBaseUrlPreset: "official",
        apiBaseUrl: "https://api.themoviedb.org",
      },
      configFields: [
        ...configuredPlugin.configFields,
        {
          key: "preferredLanguage",
          label: "首选语言",
          type: "select",
          required: true,
          sensitive: false,
          options: [
            { value: "zh-CN", label: "简体中文" },
            { value: "zh-TW", label: "繁體中文" },
            { value: "en-US", label: "英语 (English)" },
          ],
        },
        {
          key: "languageFallbackEnabled",
          label: "TMDb 语言回退",
          type: "toggle",
          required: false,
          sensitive: false,
          description: "按顺序补全缺失元数据。",
        },
        {
          key: "titleAliasReplacementEnabled",
          label: "标题别名替换",
          type: "toggle",
          required: false,
          sensitive: false,
          description: "当tmdb语言检索不到中文名称时，尝试使用中文别名替换",
        },
        {
          key: "originalLanguageEnabled",
          label: "原语言",
          type: "toggle",
          required: false,
          sensitive: false,
          description: "按 TMDb 资源原语言优先刮削文字、海报和背景图。",
        },
        {
          key: "fallbackLanguages",
          label: "备选语言顺序",
          type: "select",
          required: false,
          sensitive: false,
          multiple: true,
          options: [
            { value: "zh-CN", label: "简体中文" },
            { value: "zh-TW", label: "繁體中文" },
            { value: "en-US", label: "英语 (English)" },
          ],
        },
        {
          key: "alternateApiEnabled",
          label: "替代 API 地址",
          type: "toggle",
          required: false,
          sensitive: false,
          description: "开启后使用下方地址访问 TMDb。",
        },
        {
          key: "apiBaseUrlPreset",
          label: "TMDb API 地址",
          type: "select",
          required: false,
          sensitive: false,
          options: [
            { value: "official", label: "https://api.themoviedb.org" },
            { value: "alternate", label: "https://api.tmdb.org" },
            { value: "custom", label: "自定义" },
          ],
        },
        {
          key: "apiBaseUrl",
          label: "自定义 TMDb API 地址",
          type: "text",
          required: false,
          sensitive: false,
          defaultValue: "https://api.themoviedb.org",
          description: "选择自定义时填写基础地址；不要附带查询参数或片段。",
        },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 TMDb 元数据插件"]')?.click();
    });

    const dialog = await waitForConfigDialog();
    const selects = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("[role='combobox']") ?? []);
    expect(selects[0]?.textContent).toContain("简体中文");
    expect(selects[1]?.textContent).toContain("繁體中文");
    expect(selects[2]?.textContent).toContain("https://api.themoviedb.org");
    await act(async () => selects[1]?.click());
    const fallbackListbox = document.querySelector<HTMLElement>("[role='listbox']");
    expect(fallbackListbox?.getAttribute("aria-multiselectable")).toBe("true");
    expect([...fallbackListbox?.querySelectorAll<HTMLElement>("[role='option'][aria-selected='true']") ?? []].map((option) => option.textContent?.trim())).toEqual(["繁體中文"]);
    await act(async () => selects[1]?.click());
    expect(dialog?.textContent).toContain("标题别名替换");
    expect(dialog?.textContent).toContain("当tmdb语言检索不到中文名称时，尝试使用中文别名替换");
    expect(dialog?.textContent).toContain("原语言");
    expect(dialog?.querySelectorAll('input[type="checkbox"]')).toHaveLength(4);

    await act(async () => selects[2]?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[role=option][data-value='custom']")?.click());
    const customApiBaseUrl = dialog?.querySelector<HTMLInputElement>("#plugin-config-org\\.lux\\.tmdb-custom-api-base-url");
    expect(customApiBaseUrl).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(customApiBaseUrl, "https://tmdb.internal.example");
      customApiBaseUrl?.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.lux.tmdb", expect.objectContaining({
      preferredLanguage: "zh-CN",
      languageFallbackEnabled: false,
      titleAliasReplacementEnabled: false,
      originalLanguageEnabled: false,
      fallbackLanguages: ["zh-TW"],
      alternateApiEnabled: true,
      apiBaseUrlPreset: "custom",
      apiBaseUrl: "https://tmdb.internal.example",
    }));
  });

  it("does not submit UI-only TMDb settings absent from the plugin manifest", async () => {
    currentPlugin = {
      ...configuredPlugin,
      configValues: {
        preferredLanguage: "zh-CN",
        languageFallbackEnabled: true,
        titleAliasReplacementEnabled: true,
        fallbackLanguages: ["zh-TW"],
        alternateApiEnabled: false,
        apiBaseUrlPreset: "official",
        apiBaseUrl: "https://api.themoviedb.org",
      },
      configFields: tmdbManifestConfigFields,
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 TMDb 元数据插件"]')?.click();
    });
    const dialog = await waitForConfigDialog();
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });

    const payload = vi.mocked(api.updateAdminPluginConfig).mock.calls.at(-1)?.[1];
    expect(payload).toMatchObject({
      preferredLanguage: "zh-CN",
      languageFallbackEnabled: true,
      fallbackLanguages: ["zh-TW"],
      alternateApiEnabled: false,
    });
    expect(payload).not.toHaveProperty("originalLanguageEnabled");
  });

  it("renders and saves required select fields declared by a login background manifest", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.tmdb-trending-background",
      name: "TMDb 日榜横幅背景",
      capabilities: ["login_background.get"],
      configured: false,
      available: false,
      configValues: {},
      configFields: [{
        key: "licenseReviewed",
        label: "我已核对 TMDb 非商业使用许可",
        type: "select",
        required: true,
        sensitive: false,
        description: "请确认当前部署符合许可。",
        options: [{ value: "reviewed", label: "我已核对并确认符合许可" }],
      }],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 TMDb 日榜横幅背景"]')?.click();
    });

    const dialog = await waitForConfigDialog();
    expect(dialog?.textContent).toContain("我已核对 TMDb 非商业使用许可");
    expect(dialog?.textContent).toContain("请确认当前部署符合许可。");
    expect(dialog?.querySelector<HTMLButtonElement>("[role='combobox']")?.textContent).toContain("请选择");
    expect(dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(true);

    await act(async () => dialog?.querySelector<HTMLButtonElement>("[role='combobox']")?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[role='option'][data-value='reviewed']")?.click());
    expect(dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false);

    await act(async () => dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click());
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.lux.tmdb-trending-background", {
      licenseReviewed: "reviewed",
    });
  });

  it("renders independent login-background consents and the hosted single-image upload field", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.login-background",
      name: "统一登录背景",
      capabilities: ["login_background.get"],
      configValues: { source: "BING_DAILY" },
      configFields: [
        {
          key: "source",
          label: "展示来源",
          type: "select",
          required: true,
          sensitive: false,
          defaultValue: "BING_DAILY",
          options: [
            { value: "BING_DAILY", label: "必应每日图片" },
            { value: "TMDB_TRENDING", label: "TMDb 日榜" },
            { value: "CUSTOM_IMAGE", label: "自定义图片" },
          ],
        },
        ...[
          ["bingPersonalUseConfirmed", "必应个人用途确认"],
          ["tmdbLicenseConfirmed", "TMDb 非商业许可确认"],
          ["customImageRightsConfirmed", "自定义图片公开展示权确认"],
        ].map(([key, label]) => ({
          key,
          label,
          type: "toggle" as const,
          required: false,
          sensitive: false,
          defaultValue: false,
          description: `${label}说明`,
        })),
        {
          key: "customImage",
          label: "自定义背景图片",
          type: "image",
          required: false,
          sensitive: false,
          description: "单张图片；上传新图会替换旧图。",
        },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 统一登录背景"]')?.click();
    });

    const dialog = await waitForConfigDialog();
    expect(dialog?.textContent).toContain("必应个人用途确认");
    expect(dialog?.textContent).toContain("TMDb 非商业许可确认");
    expect(dialog?.textContent).toContain("自定义图片公开展示权确认");
    expect(dialog?.querySelectorAll('input[type="checkbox"]')).toHaveLength(3);
    expect(dialog?.querySelector('input[type="file"][accept*="image/webp"]')).toBeTruthy();
    expect(dialog?.textContent).toContain("单张图片；上传新图会替换旧图。");
    expect(dialog?.textContent).toContain("尚未上传自定义图片。");
  });

  it("saves separate login-background consents without sending the host-managed image ID", async () => {
    const assetId = `sha256:${"b".repeat(64)}`;
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.login-background",
      name: "统一登录背景",
      capabilities: ["login_background.get"],
      configValues: { source: "BING_DAILY", customImage: assetId },
      configFields: [
        {
          key: "source",
          label: "展示来源",
          type: "select",
          required: true,
          sensitive: false,
          defaultValue: "BING_DAILY",
          options: [{ value: "BING_DAILY", label: "必应每日图片" }],
        },
        { key: "bingPersonalUseConfirmed", label: "必应个人用途确认", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "tmdbLicenseConfirmed", label: "TMDb 非商业许可确认", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "customImageRightsConfirmed", label: "自定义图片公开展示权确认", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "customImage", label: "自定义背景图片", type: "image", required: false, sensitive: false },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 统一登录背景"]')?.click();
    });
    const dialog = await waitForConfigDialog();
    const consents = dialog?.querySelectorAll<HTMLInputElement>('input[type="checkbox"]');
    expect(consents?.[0]?.checked).toBe(false);
    expect(consents?.[1]?.checked).toBe(false);
    expect(consents?.[2]?.checked).toBe(false);

    await act(async () => {
      consents?.[0]?.click();
      consents?.[2]?.click();
    });
    await act(async () => dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click());

    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.lux.login-background", {
      source: "BING_DAILY",
      bingPersonalUseConfirmed: true,
      tmdbLicenseConfirmed: false,
      customImageRightsConfirmed: true,
    });
    expect(vi.mocked(api.updateAdminPluginConfig).mock.calls.at(-1)?.[1]).not.toHaveProperty("customImage");
  });

  it("uploads a replacement login background image immediately and shows its saved status", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.login-background",
      name: "统一登录背景",
      capabilities: ["login_background.get"],
      configValues: { source: "CUSTOM_IMAGE" },
      configFields: [
        { key: "source", label: "展示来源", type: "select", required: true, sensitive: false, defaultValue: "CUSTOM_IMAGE", options: [{ value: "CUSTOM_IMAGE", label: "自定义图片" }] },
        { key: "customImageRightsConfirmed", label: "自定义图片公开展示权确认", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "customImage", label: "自定义背景图片", type: "image", required: false, sensitive: false },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 统一登录背景"]')?.click();
    });
    const dialog = await waitForConfigDialog();
    const input = dialog?.querySelector<HTMLInputElement>('input[type="file"]');
    const file = new File(["png-bytes"], "background.png", { type: "image/png" });
    if (!input) throw new Error("image field should render a file picker");
    Object.defineProperty(input, "files", { configurable: true, value: [file] });
    await act(async () => {
      input.dispatchEvent(new Event("change", { bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.uploadAdminPluginConfigImage).toHaveBeenCalledWith("org.lux.login-background", "customImage", file);
    expect(dialog?.textContent).toContain("已上传 1 张；选择新图可替换旧图。");
  });

  it("keeps the previously uploaded image visible and announces replacement upload errors", async () => {
    const oldAssetId = `sha256:${"c".repeat(64)}`;
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.login-background",
      name: "统一登录背景",
      capabilities: ["login_background.get"],
      configValues: { source: "CUSTOM_IMAGE", customImage: oldAssetId },
      configFields: [
        { key: "source", label: "展示来源", type: "select", required: true, sensitive: false, defaultValue: "CUSTOM_IMAGE", options: [{ value: "CUSTOM_IMAGE", label: "自定义图片" }] },
        { key: "customImageRightsConfirmed", label: "自定义图片公开展示权确认", type: "toggle", required: false, sensitive: false, defaultValue: false },
        { key: "customImage", label: "自定义背景图片", type: "image", required: false, sensitive: false },
      ],
    };
    vi.mocked(api.uploadAdminPluginConfigImage).mockRejectedValueOnce(new Error("上传失败，原有图片未更改"));
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 统一登录背景"]')?.click();
    });
    const dialog = await waitForConfigDialog();
    const input = dialog?.querySelector<HTMLInputElement>('input[type="file"]');
    const file = new File(["new-image"], "replacement.webp", { type: "image/webp" });
    if (!input) throw new Error("image field should render a file picker");
    Object.defineProperty(input, "files", { configurable: true, value: [file] });
    await act(async () => {
      input.dispatchEvent(new Event("change", { bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(dialog?.textContent).toContain("已上传 1 张；选择新图可替换旧图。");
    expect(dialog?.textContent).toContain("上传失败，原有图片未更改");
  });

  it("rejects a clearly oversized image in the UI before submitting an upload", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.login-background",
      name: "统一登录背景",
      capabilities: ["login_background.get"],
      configValues: { source: "CUSTOM_IMAGE" },
      configFields: [
        { key: "source", label: "展示来源", type: "select", required: true, sensitive: false, defaultValue: "CUSTOM_IMAGE", options: [{ value: "CUSTOM_IMAGE", label: "自定义图片" }] },
        { key: "customImage", label: "自定义背景图片", type: "image", required: false, sensitive: false },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 统一登录背景"]')?.click();
    });
    const dialog = await waitForConfigDialog();
    const input = dialog?.querySelector<HTMLInputElement>('input[type="file"]');
    const oversized = new File([new Uint8Array(5 * 1024 * 1024 + 1)], "too-large.png", { type: "image/png" });
    if (!input) throw new Error("image field should render a file picker");
    Object.defineProperty(input, "files", { configurable: true, value: [oversized] });
    await act(async () => input.dispatchEvent(new Event("change", { bubbles: true })));

    expect(api.uploadAdminPluginConfigImage).not.toHaveBeenCalled();
    expect(dialog?.textContent).toContain("图片不能超过 5 MiB；原有图片保持不变。");
  });

  it("keeps the install action in the top-right corner for store items", async () => {
    currentPlugin = {
      ...configuredPlugin,
      installed: false,
      enabled: false,
      available: false,
    };
    await renderPage();

    expect(container.querySelector('[aria-label="安装 TMDb 元数据插件"]')).toBeTruthy();
    expect(container.querySelector('[aria-label="插件状态：已安装"]')).toBeNull();
  });

  it("replaces the installed badge with an accessible enable switch in installed management", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-pressed="false"]')?.click();
    });

    const card = container.querySelector<HTMLElement>(".lux-admin-plugin-card");
    const toggle = card?.querySelector<HTMLButtonElement>('[role="switch"]');
    expect(toggle).toBeTruthy();
    expect(toggle?.getAttribute("aria-checked")).toBe("true");
    expect(toggle?.getAttribute("aria-label")).toBe("禁用 TMDb 元数据插件");
    expect(toggle?.textContent).toContain("已启用");
    expect(card?.textContent).not.toContain("已安装");
    expect(card?.querySelector('[aria-label="插件状态：已安装"]')).toBeNull();
    expect(pluginLibraryCss).toMatch(/\.lux-admin-plugin-enable-switch\s*\{/);

    await act(async () => {
      toggle?.click();
    });
    expect(api.updateAdminPluginEnabled).toHaveBeenCalledWith("org.lux.tmdb", false);
  });

  it("shows a disabled installed plugin as off and offers to enable it", async () => {
    currentPlugin = {
      ...configuredPlugin,
      enabled: false,
      available: false,
      status: "DISABLED",
      unavailableReason: "DISABLED",
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-pressed="false"]')?.click();
    });

    const toggle = container.querySelector<HTMLButtonElement>('[role="switch"]');
    expect(toggle?.getAttribute("aria-checked")).toBe("false");
    expect(toggle?.getAttribute("aria-label")).toBe("启用 TMDb 元数据插件");
    expect(toggle?.textContent).toContain("已禁用");
  });

  it("shows the available version and updates an installed plugin", async () => {
    currentPlugin = {
      ...configuredPlugin,
      version: "0.1.0",
      latestVersion: "0.2.0",
      updateAvailable: true,
    };
    await renderPage();

    const card = container.querySelector<HTMLElement>(".lux-admin-plugin-card");
    expect(card?.textContent).toContain("最新 v0.2.0");
    expect(card?.querySelector('[aria-label="更新插件 TMDb 元数据插件"]')).toBeTruthy();

    await act(async () => {
      card?.querySelector<HTMLButtonElement>('[aria-label="更新插件 TMDb 元数据插件"]')?.click();
    });
    expect(api.updateAdminPlugin).toHaveBeenCalledWith("org.lux.tmdb");
  });

  it("confirms before uninstalling a plugin from installed management", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-pressed="false"]')?.click();
    });

    const uninstall = container.querySelector<HTMLButtonElement>('[aria-label="卸载 TMDb 元数据插件"]');
    expect(uninstall).toBeTruthy();
    await act(async () => uninstall?.click());

    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    const dialog = document.querySelector<HTMLElement>('[role="alertdialog"]');
    expect(dialog?.textContent).toContain("确定要卸载 TMDb 元数据插件吗？");
    expect(api.uninstallAdminPlugin).not.toHaveBeenCalled();

    const confirmButton = dialog?.querySelector<HTMLButtonElement>('[aria-label="确认卸载 TMDb 元数据插件"]');
    expect(confirmButton?.classList.contains("lux-button-danger")).toBe(true);

    await act(async () => {
      confirmButton?.click();
    });
    expect(api.uninstallAdminPlugin).toHaveBeenCalledWith("org.lux.tmdb");
  });

  it("renders media-info settings without exposing a run action in the plugin card", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.strm-media-info",
      name: "strm媒体信息提取",
      category: "MEDIA",
      configSource: "PLUGIN_CONFIG",
      configValues: {
        libraryIds: ["library-1"],
        concurrency: 2,
        existingInfoPolicy: "SKIP",
        mediaInfoEnabled: true,
        thumbnailEnabled: true,
        thumbnailPositionPercent: 30,
        writeSidecars: true,
        schedule: "0 3 * * *",
      },
      configFields: [
        { key: "libraryIds", label: "媒体库", type: "select", required: true, sensitive: false, multiple: true, optionsSource: "media-libraries", options: [{ value: "library-1", label: "电影库" }, { value: "library-2", label: "剧集库" }] },
        { key: "concurrency", label: "并发数", type: "number", required: true, sensitive: false, defaultValue: 2, minimum: 1, maximum: 64 },
        { key: "existingInfoPolicy", label: "已有媒体信息处理方式", type: "select", required: false, sensitive: false, defaultValue: "SKIP", options: [{ value: "SKIP", label: "跳过已有媒体信息" }, { value: "OVERWRITE", label: "覆盖已有媒体信息" }] },
        { key: "mediaInfoEnabled", label: "提取媒体信息", type: "toggle", required: false, sensitive: false, defaultValue: true, description: "使用 ffprobe 提取媒体轨道信息。" },
        { key: "thumbnailEnabled", label: "补全 STRM 缩略图", type: "toggle", required: false, sensitive: false, defaultValue: false, description: "为缺少有效主图的 STRM 使用 ffmpeg 截图，并同时作为海报和缩略图。" },
        { key: "thumbnailPositionPercent", label: "缩略图位置", type: "number", required: false, sensitive: false, defaultValue: 30, minimum: 1, maximum: 99, description: "按视频时长百分比截图。" },
        { key: "writeSidecars", label: "写入 mediainfo.json", type: "toggle", required: false, sensitive: false },
        { key: "schedule", label: "执行计划", type: "text", required: true, sensitive: false, defaultValue: "0 3 * * *" },
      ],
    };
    await renderPage();

    expect(container.querySelector('[aria-label="开始提取"]')).toBeNull();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 strm媒体信息提取"]')?.click();
    });
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    const selects = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("[role='combobox']") ?? []);
    expect(selects[0]?.textContent).toContain("电影库");
    await act(async () => selects[0]?.click());
    const libraryListbox = document.querySelector<HTMLElement>("[role='listbox']");
    expect(libraryListbox?.getAttribute("aria-multiselectable")).toBe("true");
    expect(libraryListbox?.querySelector("[role='option']")?.textContent).toContain("电影库");
    await act(async () => selects[0]?.click());
    expect(dialog?.querySelector('input[type="number"]')).toBeTruthy();
    expect(dialog?.querySelectorAll('[role="combobox"]')).toHaveLength(2);
    expect(dialog?.querySelectorAll('input[type="checkbox"]')).toHaveLength(3);
    expect(dialog?.textContent).toContain("提取媒体信息");
    expect(dialog?.textContent).toContain("补全 STRM 缩略图");
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-thumbnail-position-percent"]')?.value).toBe("30");
    expect(pluginLibraryCss).toMatch(/\.lux-admin-plugin-dialog\s*\{[^}]*max-height:\s*calc\(100vh - 48px\);/s);

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.lux.strm-media-info", expect.objectContaining({
      libraryIds: ["library-1"],
      concurrency: 2,
      existingInfoPolicy: "SKIP",
      mediaInfoEnabled: true,
      thumbnailEnabled: true,
      thumbnailPositionPercent: 30,
      writeSidecars: true,
      schedule: "0 3 * * *",
    }));
    expect(api.runAdminPlugin).not.toHaveBeenCalled();
  });

  it("renders chapter detector numbers and schedule through the generic manifest fields", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.chapter-detector",
      name: "章节检测插件",
      capabilities: ["chapters.detect"],
      configValues: {
        concurrency: 3,
        introWindowSeconds: 120,
        creditsWindowSeconds: 240,
        matchThreshold: 75,
        schedule: "0 4 * * 0",
      },
      configFields: [
        { key: "concurrency", label: "并发数", type: "number", required: true, sensitive: false, defaultValue: 2, minimum: 1, maximum: 16 },
        { key: "introWindowSeconds", label: "片头窗口秒数", type: "number", required: true, sensitive: false, defaultValue: 180, minimum: 15, maximum: 300 },
        { key: "creditsWindowSeconds", label: "片尾窗口秒数", type: "number", required: true, sensitive: false, defaultValue: 180, minimum: 15, maximum: 600 },
        { key: "matchThreshold", label: "匹配阈值", type: "number", required: true, sensitive: false, defaultValue: 80, minimum: 1, maximum: 100 },
        { key: "schedule", label: "执行计划", type: "text", required: true, sensitive: false, defaultValue: "0 4 * * 0" },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 章节检测插件"]')?.click();
    });
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    const numbers = Array.from(dialog?.querySelectorAll<HTMLInputElement>('input[type="number"]') ?? []);
    expect(numbers.map((input) => input.value)).toEqual(["3", "120", "240", "75"]);
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-schedule"]')?.value).toBe("0 4 * * 0");

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.example.chapter-detector", {
      concurrency: 3,
      introWindowSeconds: 120,
      creditsWindowSeconds: 240,
      matchThreshold: 75,
      schedule: "0 4 * * 0",
    });
  });

  it("does not show configuration action for plugins without configuration", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.utility",
      name: "工具插件",
      configurable: false,
      configFields: [],
    };
    await renderPage();

    expect(container.querySelector('[aria-label="配置 工具插件"]')).toBeNull();
  });

  it("hides the dead configure action on notification plugins whose settings live in Notifications", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.lux.webhook",
      name: "Webhook 通知器",
      category: "NOTIFICATION",
      capabilities: ["notification.send"],
      configurable: true,
      configFields: [
        { key: "payloadFormat", label: "Payload 格式", type: "select", required: true, sensitive: false, defaultValue: "LUX" },
      ],
    };
    await renderPage();

    expect(container.querySelector('[aria-label="配置 Webhook 通知器"]')).toBeNull();
  });

  it("omits cleared optional numbers and cleared touched sensitive fields on submit", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.optional-fields",
      name: "可选字段插件",
      capabilities: ["utility.example"],
      configured: true,
      configValues: { endpoint: "https://api.example.test", retries: 3 },
      configFields: [
        { key: "endpoint", label: "服务地址", type: "text", required: true, sensitive: false },
        { key: "retries", label: "重试次数", type: "number", required: false, sensitive: false, minimum: 1, maximum: 10 },
        { key: "accessToken", label: "访问令牌", type: "password", required: true, sensitive: true },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 可选字段插件"]')?.click();
    });
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    const numberInput = dialog?.querySelector<HTMLInputElement>('input[type="number"]');
    const secretInput = dialog?.querySelector<HTMLInputElement>('input[type="password"]');
    expect(secretInput?.placeholder).toBe("已配置，留空保留当前凭据");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(numberInput, "");
      numberInput?.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(secretInput, "temp-secret");
      secretInput?.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(secretInput, "");
      secretInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(numberInput?.value).toBe("");

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.example.optional-fields", {
      endpoint: "https://api.example.test",
    });
  });

  it("disables saving plugin store sources while the store query is still loading", async () => {
    vi.mocked(api.adminPluginStore).mockReturnValueOnce(new Promise(() => {}));
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="设置插件商店来源"]')?.click();
    });
    const dialog = container.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(true);
  });

  it("invalidates dependent admin caches after toggling or uninstalling a plugin", async () => {
    const invalidate = vi.spyOn(QueryClient.prototype, "invalidateQueries");
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-pressed="false"]')?.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[role="switch"]')?.click();
      await Promise.resolve();
    });

    for (const queryKey of [
      ["admin", "libraries"],
      ["admin", "notification-providers"],
      ["admin", "chapter-sources"],
      ["admin", "scheduled-task-plans"],
      ["admin", "scheduled-tasks"],
    ]) {
      expect(invalidate).toHaveBeenCalledWith({ queryKey });
    }
  });

  it("preserves sensitive paired custom endpoint values on blank submit and ignores disabled gate pairs in required checks", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.paired-endpoint",
      name: "自定义接口插件",
      capabilities: ["utility.example"],
      configured: true,
      configValues: {
        customEndpointEnabled: false,
        endpointPreset: "custom",
      },
      configFields: [
        { key: "customEndpointEnabled", label: "启用自定义接口", type: "toggle", required: false, sensitive: false, defaultValue: false },
        {
          key: "endpointPreset",
          label: "接口预设",
          type: "select",
          required: true,
          sensitive: false,
          options: [
            { value: "official", label: "https://official.example.test" },
            { value: "custom", label: "自定义" },
          ],
        },
        {
          key: "endpointUrl",
          label: "自定义接口地址",
          type: "text",
          required: true,
          sensitive: true,
        },
      ],
    };
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 自定义接口插件"]')?.click();
    });
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    const submitButton = dialog?.querySelector<HTMLButtonElement>('button[type="submit"]');
    const detailInput = dialog?.querySelector<HTMLInputElement>('[id$="-endpoint-url"]');
    expect(submitButton?.disabled).toBe(false);
    expect(detailInput?.disabled).toBe(true);
    expect(detailInput?.placeholder).toBe("留空保留已保存的地址");

    // Enabling the gate still allows submitting without re-typing the configured sensitive endpoint
    const gateToggle = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]');
    await act(async () => {
      gateToggle?.click();
    });
    expect(detailInput?.disabled).toBe(false);
    expect(submitButton?.disabled).toBe(false);

    await act(async () => {
      submitButton?.click();
    });
    expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.example.paired-endpoint", {
      customEndpointEnabled: true,
      endpointPreset: "custom",
    });
  });

  it("scopes permission approval errors inside the approval dialog so they do not linger on the main plugin page after dismissal", async () => {
    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.watch-sync",
      name: "Watch Sync",
      enabled: false,
      available: false,
      apiVersion: 2,
      permissions: { hostApi: ["kv.self", "playback.write"] },
      grantedHostApi: [],
      requiresPermissionApproval: true,
    };
    vi.mocked(api.updateAdminPluginEnabled).mockRejectedValueOnce(new Error("权限授权校验失败"));
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-pressed="false"]')?.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[role="switch"]')?.click();
    });

    let dialog: HTMLElement | null = null;
    await vi.waitFor(() => {
      dialog = document.querySelector<HTMLElement>('[role="alertdialog"]');
      expect(dialog).not.toBeNull();
    });
    await act(async () => {
      dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]')?.click();
    });
    const confirmBtn = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])
      .find((btn) => btn.textContent?.includes("确认授权并启用"));
    await act(async () => {
      confirmBtn?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // Error shows inside the approval dialog, NOT on the main plugin page container
    expect(dialog?.querySelector('[role="alert"]')?.textContent).toContain("权限授权校验失败");
    expect(container.querySelector('[role="alert"]')).toBeNull();

    // Dismissing the dialog leaves no lingering error anywhere
    const cancelBtn = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])
      .find((btn) => btn.textContent?.trim() === "取消");
    await act(async () => {
      cancelBtn?.click();
    });
    expect(document.querySelector('[role="alertdialog"]')).toBeNull();
    expect(container.querySelector('[role="alert"]')).toBeNull();
    expect(container.textContent).not.toContain("权限授权校验失败");
  });

  it("does not force proxy host, IP address, or email fields to type=url while keeping genuine URL fields as type=url", async () => {
    expect(looksLikeUrlField({ key: "proxyHost", label: "代理地址", type: "text", required: false, sensitive: false })).toBe(false);
    expect(looksLikeUrlField({ key: "socksProxy", label: "SOCKS5 代理地址", type: "text", required: false, sensitive: false })).toBe(false);
    expect(looksLikeUrlField({ key: "serverIp", label: "IP 地址", type: "text", required: false, sensitive: false })).toBe(false);
    expect(looksLikeUrlField({ key: "bindAddress", label: "监听地址", type: "text", required: false, sensitive: false })).toBe(false);
    expect(looksLikeUrlField({ key: "contactEmail", label: "邮箱地址", type: "text", required: false, sensitive: false })).toBe(false);
    expect(looksLikeUrlField({ key: "senderMail", label: "发件人邮件地址", type: "text", required: false, sensitive: false })).toBe(false);
    expect(looksLikeUrlField({ key: "providerBaseUrl", label: "弹幕 API 地址", type: "text", required: true, sensitive: false })).toBe(true);
    expect(looksLikeUrlField({ key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false })).toBe(true);
    expect(looksLikeUrlField({ key: "endpoint", label: "服务地址", type: "text", required: true, sensitive: false, defaultValue: "https://api.example.test" })).toBe(true);

    currentPlugin = {
      ...configuredPlugin,
      id: "org.example.network-fields",
      name: "网络配置插件",
      capabilities: ["utility.example"],
      configValues: {},
      configFields: [
        { key: "proxyHost", label: "代理地址", type: "text", required: false, sensitive: false },
        { key: "serverIp", label: "服务器 IP 地址", type: "text", required: false, sensitive: false },
        { key: "notifyEmail", label: "邮箱地址", type: "text", required: false, sensitive: false },
        { key: "apiEndpoint", label: "API 地址", type: "text", required: false, sensitive: false },
      ],
    };
    await renderPage();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="配置 网络配置插件"]')?.click();
    });
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-proxy-host"]')?.type).toBe("text");
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-server-ip"]')?.type).toBe("text");
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-notify-email"]')?.type).toBe("text");
    expect(dialog?.querySelector<HTMLInputElement>('[id$="-api-endpoint"]')?.type).toBe("url");
  });
});
