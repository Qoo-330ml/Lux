// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter } from "react-router-dom";
import { AdminSettingsPage } from "../src/features/admin/AdminSettingsPage";
import { api } from "../src/lib/api/client";
import { chooseLuxOptionByValue, luxOptions, luxSelectValue } from "./lux-select-helpers";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const settings = {
  resumePlayedPercent: 90,
  resumeMinTicks: 1_200_000_000,
  forceAdminLibraryOrder: false,
  loginBackgroundSource: "STATIC" as const,
  mediaStrategy: {
    metadataLanguage: "zh-CN",
    imageLanguage: "zh-CN",
    region: "CN",
    scraperId: null,
    applyScope: "NEW_CONTENT",
    images: {
      poster: true,
      artwork: false,
      banner: false,
      logo: true,
      thumbnail: true,
      thumbnailScrapingMode: "SCRAPER_FIRST",
      disc: false,
      wallpaper: false,
      writeToMetadata: false,
      maxBackdropCount: 1,
    },
    subtitles: {
      autoDownload: false,
      languages: ["zh-CN"],
      forcedOnly: false,
      hearingImpaired: false,
    },
    showMetadataPending: true,
  },
  networkProxy: {
    configured: true,
    url: "http://192.168.1.2:7890/",
    hasCredentials: false,
    source: "settings",
    restartRequired: true,
  },
};

function loginBackgroundPlugin(overrides: Record<string, unknown> = {}) {
  return {
    id: "org.lux.tmdb-trending-background",
    name: "TMDb 日榜横幅背景",
    description: "每日电影与剧集横幅",
    category: "login_background",
    capabilities: ["login_background.get"],
    status: "READY",
    running: false,
    lastError: null,
    installed: true,
    enabled: true,
    configured: true,
    available: true,
    configurable: false,
    configFields: [],
    configSource: "NONE" as const,
    ...overrides,
  };
}

describe("AdminSettingsPage network proxy", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.spyOn(api, "adminSettings").mockResolvedValue(settings);
    vi.spyOn(api, "adminPlugins").mockResolvedValue({ plugins: [] });
    vi.spyOn(api, "adminApiTokens").mockResolvedValue({ tokens: [] });
    vi.spyOn(api, "adminHexConfig").mockResolvedValue({
      data: {
        system: { webhook_api_key: "", proxy: "http://192.168.1.2:7890/" },
        organizer: { tmdb_api_key: "", language: "zh-CN" },
        strm: { tasks: [] },
      },
      revision: "rev-1",
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("shows the network proxy setting and saves its URL", async () => {
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      ...settings,
      networkProxy: {
        ...settings.networkProxy,
        configured: true,
        url: "http://192.168.1.2:7890/",
        source: "settings",
      },
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.textContent).toContain("网络代理设置");
    const input = container.querySelector<HTMLInputElement>("input[aria-label='网络代理地址']");
    expect(input).toBeTruthy();
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存网络代理"))
        ?.click();
    });

    expect(update).toHaveBeenCalledWith({ networkProxyUrl: "http://192.168.1.2:7890/" });
  });

  it("keeps the temporary database diagnostics out of server settings", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.textContent).not.toContain("临时数据库体检");
    expect(container.textContent).not.toContain("立即开始体检");
  });

  it("shows the pending metadata badge setting and preserves the media strategy when saving", async () => {
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const toggle = container.querySelector<HTMLInputElement>("input[aria-label='显示媒体库待确认标记']");
    expect(toggle).toBeTruthy();
    expect(toggle?.checked).toBe(true);
    await act(async () => {
      toggle?.click();
      container.querySelector<HTMLButtonElement>("button.lux-settings-save")?.click();
    });

    expect(update).toHaveBeenCalledWith({
      resumeMinTicks: 1_200_000_000,
      forceAdminLibraryOrder: false,
      mediaStrategy: { ...settings.mediaStrategy, showMetadataPending: false },
    });
  });

  it("saves the forced administrator library order setting", async () => {
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      ...settings,
      forceAdminLibraryOrder: true,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const toggle = container.querySelector<HTMLInputElement>("input[aria-label='媒体库顺序强制按照管理员排序']");
    expect(toggle?.checked).toBe(false);
    await act(async () => {
      toggle?.click();
      container.querySelector<HTMLButtonElement>("button.lux-settings-save")?.click();
    });

    expect(update).toHaveBeenCalledWith({
      resumeMinTicks: 1_200_000_000,
      forceAdminLibraryOrder: true,
      mediaStrategy: { ...settings.mediaStrategy, showMetadataPending: true },
    });
  });

  it("saves the login background source and explains its public visibility", async () => {
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      ...settings,
      loginBackgroundSource: "RECENTLY_ADDED",
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(luxSelectValue(container, "登录页背景来源")).toBe("STATIC");
    expect(container.textContent).not.toContain("未登录页面公开展示");
    await chooseLuxOptionByValue(container, "登录页背景来源", "RECENTLY_ADDED");
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存登录页背景"))
        ?.click();
    });

    expect(update).toHaveBeenCalledWith({ loginBackgroundSource: "RECENTLY_ADDED" });
    expect(container.textContent).toContain("未登录页面公开展示");
  });

  it("offers only installed, enabled and available login background plugins", async () => {
    vi.mocked(api.adminPlugins).mockResolvedValue({
      plugins: [
        loginBackgroundPlugin(),
        loginBackgroundPlugin({ id: "not-installed", name: "未安装", installed: false }),
        loginBackgroundPlugin({ id: "disabled", name: "已停用", enabled: false }),
        loginBackgroundPlugin({ id: "unavailable", name: "不可用", available: false }),
        loginBackgroundPlugin({ id: "wrong-capability", name: "非背景插件", capabilities: ["metadata.scrape"] }),
      ],
    });
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      ...settings,
      loginBackgroundSource: "PLUGIN:org.lux.tmdb-trending-background",
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const optionLabels = (await luxOptions(container, "登录页背景来源")).map((option) => option.label);
    expect(optionLabels).toContain("TMDb 日榜横幅背景");
    expect(optionLabels).not.toContain("未安装");
    expect(optionLabels).not.toContain("已停用");
    expect(optionLabels).not.toContain("不可用");
    expect(optionLabels).not.toContain("非背景插件");

    await chooseLuxOptionByValue(container, "登录页背景来源", "PLUGIN:org.lux.tmdb-trending-background");
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存登录页背景"))
        ?.click();
    });
    expect(update).toHaveBeenCalledWith({
      loginBackgroundSource: "PLUGIN:org.lux.tmdb-trending-background",
    });
  });

  it("keeps an unavailable saved plugin visible without blocking other settings", async () => {
    const savedPluginSource = "PLUGIN:org.lux.bing-daily-background" as const;
    vi.mocked(api.adminSettings).mockResolvedValue({
      ...settings,
      loginBackgroundSource: savedPluginSource,
      loginBackgroundSourceStatus: "PLUGIN_UNAVAILABLE",
    });
    vi.mocked(api.adminPlugins).mockResolvedValue({
      plugins: [loginBackgroundPlugin({ id: "available", name: "可用背景" })],
    });
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const options = await luxOptions(container, "登录页背景来源");
    const unavailableOption = options.find((option) => option.value === savedPluginSource);
    expect(luxSelectValue(container, "登录页背景来源")).toBe(savedPluginSource);
    expect(unavailableOption?.disabled).toBe(true);
    expect(container.textContent).toContain("所选背景插件当前不可用");
    expect(options.some((option) => option.label === "可用背景")).toBe(true);

    await act(async () => {
      container.querySelector<HTMLInputElement>("input[aria-label='显示媒体库待确认标记']")?.click();
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存设置"))
        ?.click();
    });
    expect(update).toHaveBeenCalledWith(expect.objectContaining({
      mediaStrategy: expect.objectContaining({ showMetadataPending: false }),
    }));
  });

  it("creates, displays, and copies unified scoped API tokens in server settings", async () => {
    const createdToken = {
      id: "tok-share-1",
      name: "iOS 分享转存",
      token: "lux_test_shared_key",
      scopes: ["share_transfer" as const],
      createdAt: "2026-04-20T08:00:00Z",
    };
    let storedTokens: typeof createdToken[] = [];
    vi.mocked(api.adminApiTokens).mockImplementation(async () => ({ tokens: storedTokens }));
    const create = vi.spyOn(api, "createAdminApiToken").mockImplementation(async (input) => {
      storedTokens = [{ ...createdToken, name: input.name, scopes: [...input.scopes] as typeof createdToken["scopes"] }];
      return { token: storedTokens[0]! };
    });
    Object.assign(navigator, { clipboard: { writeText: vi.fn().mockResolvedValue(undefined) } });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.textContent).toContain("API 令牌");
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("新建令牌"))
        ?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const dialog = document.body.querySelector('[role="dialog"]');
    expect(dialog).toBeTruthy();
    const nameInput = dialog?.querySelector<HTMLInputElement>("input[type='text']");
    expect(nameInput).toBeTruthy();
    const checkboxes = [...(dialog?.querySelectorAll<HTMLInputElement>("input[type='checkbox']") ?? [])];
    expect(checkboxes.length).toBe(3);

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "iOS 分享转存");
      nameInput!.dispatchEvent(new Event("input", { bubbles: true }));
      // Uncheck default "admin" (index 0) and check "share_transfer" (index 1)
      checkboxes[0]?.click();
      checkboxes[1]?.click();
    });

    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.includes("创建令牌"))
        ?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(create).toHaveBeenCalledWith({
      name: "iOS 分享转存",
      scopes: ["share_transfer"],
    });
    expect(container.textContent).toContain("iOS 分享转存");
    expect(container.textContent).toContain("lux_test_shared_key");

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.trim() === "复制")
        ?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith("lux_test_shared_key");
    expect(container.textContent).toContain("已复制令牌「iOS 分享转存」");
  });

  it("tests the four network targets and shows egress details", async () => {
    const diagnostics = vi.spyOn(api, "testAdminNetworkProxy").mockResolvedValue({
      proxySource: "input",
      egressIp: "203.0.113.10",
      egressCountry: "CN",
      probes: [
        { id: "tmdb", label: "TMDb", latencyMs: 123, status: 401, reachable: true, error: null },
        { id: "baidu", label: "百度", latencyMs: 88, status: 200, reachable: true, error: null },
        { id: "google", label: "Google", latencyMs: 156, status: 204, reachable: true, error: null },
        { id: "cloudflare", label: "Cloudflare", latencyMs: 77, status: 200, reachable: true, error: null },
      ],
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("检测延迟与出口"))
        ?.click();
    });

    expect(diagnostics).toHaveBeenCalledWith("http://192.168.1.2:7890/");
    expect(container.textContent).toContain("203.0.113.10");
    expect(container.textContent).toContain("CN");
    expect(container.textContent).toContain("TMDb");
    expect(container.textContent).toContain("123 ms");
  });

  it("preserves unsaved proxy edits when saving playback settings and validates blank minimum minutes", async () => {
    vi.spyOn(api, "adminApiKey").mockResolvedValue({ configured: false, apiKey: null });
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      ...settings,
      resumeMinTicks: 1_800_000_000,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const proxyInput = container.querySelector<HTMLInputElement>("input[aria-label='网络代理地址']");
    const minutesInput = container.querySelector<HTMLInputElement>("input[type='number']");
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(proxyInput, "http://10.0.0.5:7890");
      proxyInput!.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(minutesInput, "");
      minutesInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button.lux-settings-save")?.click();
    });
    expect(update).not.toHaveBeenCalled();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("整数分钟数");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(minutesInput, "3");
      minutesInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("button.lux-settings-save")?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(update).toHaveBeenCalledWith(expect.objectContaining({ resumeMinTicks: 1_800_000_000 }));
    expect(proxyInput?.value).toBe("http://10.0.0.5:7890");
  });

  it("falls back to execCommand when copying an API token on non-HTTPS origins", async () => {
    vi.mocked(api.adminApiTokens).mockResolvedValue({
      tokens: [
        {
          id: "tok-lan",
          name: "默认管理员令牌",
          token: "lux_lan_key",
          scopes: ["admin"],
          createdAt: "2026-04-20T08:00:00Z",
        },
      ],
    });
    const originalClipboard = navigator.clipboard;
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
    const execCommand = vi.fn().mockReturnValue(true);
    Object.defineProperty(document, "execCommand", { configurable: true, value: execCommand });

    try {
      const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
      await act(async () => {
        root.render(
          <QueryClientProvider client={queryClient}>
            <MemoryRouter>
              <AdminSettingsPage />
            </MemoryRouter>
          </QueryClientProvider>,
        );
      });
      await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

      await act(async () => {
        [...container.querySelectorAll<HTMLButtonElement>("button")]
          .find((button) => button.textContent?.trim() === "复制")
          ?.click();
        await Promise.resolve();
      });
      expect(execCommand).toHaveBeenCalledWith("copy");
      expect(container.textContent).toContain("已复制令牌「默认管理员令牌」");
    } finally {
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: originalClipboard });
    }
  });

  it("hides the previous saved plugin warning when switching to another plugin before saving and clears stale save errors on input edit", async () => {
    const disabledPluginSource = "PLUGIN:org.lux.disabled-bg" as const;
    vi.mocked(api.adminSettings).mockResolvedValue({
      ...settings,
      loginBackgroundSource: disabledPluginSource,
      loginBackgroundSourceStatus: "PLUGIN_DISABLED",
    });
    vi.mocked(api.adminPlugins).mockResolvedValue({
      plugins: [loginBackgroundPlugin({ id: "org.lux.fresh-bg", name: "新背景插件" })],
    });
    vi.spyOn(api, "updateAdminSettings").mockRejectedValue(new Error("保存设置失败"));
    vi.spyOn(api, "testAdminNetworkProxy").mockRejectedValue(new Error("代理检测失败"));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    // Saved plugin is disabled -> shows warning initially
    expect(container.textContent).toContain("所选背景插件已停用");

    // Trigger save failure on login background, playback, and proxy
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存登录页背景"))
        ?.click();
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存设置"))
        ?.click();
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存网络代理"))
        ?.click();
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("检测延迟与出口"))
        ?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(container.textContent).toContain("保存设置失败");
    expect(container.textContent).toContain("代理检测失败");

    // Switching selected background plugin before saving hides the old plugin's disabled warning and clears stale error
    await chooseLuxOptionByValue(container, "登录页背景来源", "PLUGIN:org.lux.fresh-bg");
    expect(container.textContent).not.toContain("所选背景插件已停用");

    // Editing playback and proxy inputs clears stale save and test errors
    const minutesInput = container.querySelector<HTMLInputElement>("input[type='number']")!;
    const proxyInput = container.querySelector<HTMLInputElement>("input[aria-label='网络代理地址']")!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(minutesInput, "5");
      minutesInput.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(proxyInput, "http://10.0.0.8:7890");
      proxyInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(container.textContent).not.toContain("保存设置失败");
    expect(container.textContent).not.toContain("代理检测失败");
  });

  it("loads and saves the site public base URL for Lux and embedded Hexgate", async () => {
    vi.mocked(api.adminSettings).mockResolvedValue({
      ...settings,
      publicBaseUrl: "https://old.example.com",
    });
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      ...settings,
      publicBaseUrl: "https://lux.example.com",
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const input = container.querySelector<HTMLInputElement>("input[aria-label='站点公网访问地址']");
    expect(input?.value).toBe("https://old.example.com");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(
        input,
        "https://lux.example.com/",
      );
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存站点公网地址"))
        ?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(update).toHaveBeenCalledWith({ publicBaseUrl: "https://lux.example.com/" });
    expect(container.textContent).toContain("站点公网访问地址已保存并全局生效");
  });

  it("merges server settings into a single view without tabs or static service note, and saves advanced Hexgate overrides", async () => {
    vi.mocked(api.adminHexConfig).mockResolvedValue({
      data: {
        system: { webhook_api_key: "hexgate-oldkey", proxy: "http://192.168.1.2:7890/" },
        organizer: { tmdb_api_key: "tmdb-old", language: "zh-CN" },
        strm: { tasks: [{ id: "t1" }] },
      },
      revision: "rev-42",
    });
    const updateHex = vi.spyOn(api, "updateAdminHexConfig").mockResolvedValue({});
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/settings"]}>
            <AdminSettingsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector('[role="tablist"]')).toBeNull();
    expect(container.textContent).not.toContain("302 与刮削网络");
    expect(container.textContent).not.toContain("服务信息");
    expect(container.textContent).toContain("高级扩展设置");
    expect(container.textContent).toContain("TMDB 独立覆盖");
    expect(container.textContent).not.toContain("回调密钥已配置");

    expect(container.querySelector<HTMLInputElement>("input[aria-label='外部回调与分享转存密钥']")).toBeNull();
    const tmdbInput = container.querySelector<HTMLInputElement>("input[aria-label='TMDB API Key 可选覆盖']");
    expect(tmdbInput?.value).toBe("tmdb-old");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(tmdbInput, "");
      tmdbInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存高级设置"))
        ?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(updateHex).toHaveBeenCalledWith({
      revision: "rev-42",
      data: {
        system: { webhook_api_key: "hexgate-oldkey", proxy: "http://192.168.1.2:7890/" },
        organizer: { tmdb_api_key: "", language: "zh-CN" },
        strm: { tasks: [{ id: "t1" }] },
      },
    });
    expect(container.textContent).toContain("高级扩展配置已保存并生效");
  });
});
