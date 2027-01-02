// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { AdminPluginsPage } from "../src/features/admin/AdminPluginsPage";
import { hexPluginConfigRoute } from "../src/features/admin/plugins/HexPluginCard";
import { api } from "../src/lib/api/client";
import type { AdminHexPluginPackage, AdminPlugin } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function LocationProbe() {
  const loc = useLocation();
  return createElement("div", { "data-testid": "route-probe" }, `${loc.pathname}${loc.search}`);
}

const sampleLuxPlugin: AdminPlugin = {
  id: "org.lux.tmdb",
  name: "TMDb 元数据插件",
  description: "补全影视元数据与海报。",
  category: "SCRAPER",
  version: "0.1.14",
  runtime: "process",
  compatibleEditions: ["lux", "lux-hexgate"],
  compatible: true,
  capabilities: ["metadata.search"],
  status: "READY",
  running: true,
  lastError: null,
  installed: true,
  enabled: true,
  configured: true,
  available: true,
  configurable: true,
  configFields: [],
};

function makeHexPkg(overrides: Partial<AdminHexPluginPackage> & { id: string; category: string }): AdminHexPluginPackage {
  return {
    name: overrides.id,
    display_name: overrides.display_name ?? overrides.id,
    description: overrides.description ?? "",
    version: "1.0.0",
    source: "builtin",
    builtin: true,
    installed: true,
    enabled: false,
    configured: false,
    status: "unconfigured",
    removable: false,
    has_builtin_fallback: false,
    running: false,
    instance_count: 0,
    can_upgrade: false,
    ...overrides,
  };
}

describe("Unified AdminPluginsPage (Lux + Hexgate)", () => {
  let container: HTMLDivElement;
  let root: Root;
  let hexPackages: AdminHexPluginPackage[];

  beforeEach(() => {
    hexPackages = [
      makeHexPkg({
        id: "115",
        display_name: "115 网盘",
        category: "storage",
        builtin: true,
        installed: true,
        enabled: false,
        configured: false,
        status: "unconfigured",
        removable: false,
        instance_count: 0,
      }),
      makeHexPkg({
        id: "tg",
        display_name: "Telegram 频道",
        category: "source",
        builtin: true,
        installed: true,
        enabled: true,
        configured: true,
        running: true,
        status: "running",
        removable: false,
        instance_count: 2,
      }),
      makeHexPkg({
        id: "qbittorrent",
        display_name: "qBittorrent",
        category: "downloader",
        builtin: true,
        installed: true,
        enabled: false,
        configured: false,
        status: "unconfigured",
        removable: false,
        instance_count: 0,
      }),
      makeHexPkg({
        id: "webdav",
        display_name: "WebDAV 网盘",
        category: "storage",
        source: "catalog",
        builtin: false,
        installed: false,
        enabled: false,
        configured: false,
        status: "not_installed",
        removable: true,
        instance_count: 0,
      }),
    ];

    vi.spyOn(api, "adminPlugins").mockResolvedValue({ plugins: [sampleLuxPlugin], total: 1 });
    vi.spyOn(api, "adminInstalledPlugins").mockResolvedValue({ plugins: [sampleLuxPlugin], total: 1 });
    vi.spyOn(api, "adminPluginStore").mockResolvedValue({
      urls: ["https://github.com/Qoo-330ml/Lux-plugins"],
      url: "https://github.com/Qoo-330ml/Lux-plugins",
      defaultUrl: "https://github.com/Qoo-330ml/Lux-plugins",
    });
    vi.spyOn(api, "adminHexPluginPackages").mockImplementation(async () => ({
      packages: hexPackages,
      supports_external_install: true,
      platform: "linux/amd64",
    }));
    vi.spyOn(api, "installAdminHexPlugin").mockResolvedValue({
      ok: true,
      id: "webdav",
      installed: true,
      enabled: false,
    });
    vi.spyOn(api, "updateAdminHexPluginEnabled").mockImplementation(async (id, enabled) => ({
      ok: true,
      id,
      enabled,
      running: enabled,
    }));
    vi.spyOn(api, "uninstallAdminHexPlugin").mockResolvedValue({
      ok: true,
      id: "webdav",
      uninstalled: true,
      deleted_instances: 0,
    });
  });

  afterEach(async () => {
    await act(async () => {
      root?.unmount();
    });
    container?.remove();
    vi.restoreAllMocks();
  });

  async function renderPage() {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
    });

    await act(async () => {
      root.render(
        createElement(
          QueryClientProvider,
          { client: queryClient },
          createElement(
            MemoryRouter,
            { initialEntries: ["/admin/plugins"] },
            createElement(
              Routes,
              null,
              createElement(Route, { path: "/admin/plugins", element: createElement(AdminPluginsPage) }),
              createElement(Route, { path: "*", element: createElement(LocationProbe) }),
            ),
          ),
        ),
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }

  it("renders a single merged plugin library without split Media/Cloud top-level tabs and supports category filtering", async () => {
    await renderPage();

    expect(container.textContent).not.toContain("媒体插件");
    expect(container.textContent).not.toContain("云盘与源扩展");

    // Store tab shows 1 Lux + 4 Hex = 5 total; Installed tab shows 1 Lux + 3 core Hex = 4 total
    const viewTabs = Array.from(container.querySelectorAll<HTMLButtonElement>(".lux-admin-plugin-tabs button"));
    expect(viewTabs[0]?.textContent).toContain("插件商店");
    expect(viewTabs[0]?.textContent).toContain("5");
    expect(viewTabs[1]?.textContent).toContain("已安装管理");
    expect(viewTabs[1]?.textContent).toContain("4");

    // Filter to 网盘存储 -> only 115 + webdav
    const storageTab = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]'))
      .find((btn) => btn.textContent?.includes("网盘存储"));
    expect(storageTab).toBeTruthy();

    await act(async () => {
      storageTab?.click();
    });

    const cards = Array.from(container.querySelectorAll<HTMLElement>(".lux-admin-plugin-card"));
    expect(cards.map((card) => card.querySelector("h2")?.textContent)).toEqual([
      "115 网盘",
      "WebDAV 网盘",
    ]);

    // Install optional catalog plugin (webdav) directly from unified store
    const installBtn = container.querySelector<HTMLButtonElement>('button[aria-label="安装 WebDAV 网盘"]');
    expect(installBtn).not.toBeNull();
    await act(async () => {
      installBtn?.click();
      await Promise.resolve();
    });
    expect(api.installAdminHexPlugin).toHaveBeenCalledWith("webdav");
  });

  it("keeps unconfigured built-ins disabled as 待配置 and allows toggling configured plugins in 已安装管理", async () => {
    await renderPage();

    const installedTab = container.querySelector<HTMLButtonElement>('[aria-pressed="false"]');
    await act(async () => {
      installedTab?.click();
    });

    // Uninstalled webdav should NOT appear in 已安装管理
    expect(container.querySelector('[data-plugin-id="webdav"]')).toBeNull();

    // Unconfigured 115 core built-in: disabled switch labeled 待配置, no uninstall button
    const card115 = container.querySelector<HTMLElement>('[data-plugin-id="115"]');
    expect(card115).not.toBeNull();
    expect(card115?.textContent).toContain("内置");
    expect(card115?.textContent).toContain("待配置");
    const switch115 = card115?.querySelector<HTMLButtonElement>('button[role="switch"]');
    expect(switch115?.disabled).toBe(true);
    expect(switch115?.getAttribute("aria-checked")).toBe("false");
    expect(card115?.querySelector('button[aria-label="卸载 115 网盘"]')).toBeNull();

    // Configured TG core built-in: enabled switch can be toggled off
    const cardTg = container.querySelector<HTMLElement>('[data-plugin-id="tg"]');
    expect(cardTg?.textContent).toContain("已配置 2 项");
    const switchTg = cardTg?.querySelector<HTMLButtonElement>('button[role="switch"]');
    expect(switchTg?.disabled).toBe(false);
    expect(switchTg?.getAttribute("aria-checked")).toBe("true");

    await act(async () => {
      switchTg?.click();
      await Promise.resolve();
    });
    expect(api.updateAdminHexPluginEnabled).toHaveBeenCalledWith("tg", false);
  });

  it("allows uninstalling an optional installed Hexgate plugin via confirmation dialog", async () => {
    hexPackages = hexPackages.map((pkg) =>
      pkg.id === "webdav"
        ? { ...pkg, installed: true, status: "unconfigured" }
        : pkg,
    );
    await renderPage();

    const installedTab = container.querySelector<HTMLButtonElement>('[aria-pressed="false"]');
    await act(async () => {
      installedTab?.click();
    });

    const uninstallTrigger = container.querySelector<HTMLButtonElement>('button[aria-label="卸载 WebDAV 网盘"]');
    expect(uninstallTrigger).not.toBeNull();
    await act(async () => {
      uninstallTrigger?.click();
    });

    const confirmBtn = document.querySelector<HTMLButtonElement>(".lux-admin-plugin-uninstall-confirm");
    expect(confirmBtn).not.toBeNull();
    await act(async () => {
      confirmBtn?.click();
      await Promise.resolve();
    });

    expect(api.uninstallAdminHexPlugin).toHaveBeenCalledWith("webdav", {
      deleteInstances: false,
      deleteState: false,
    });
  });

  it("routes Hexgate configure actions to their dedicated Lux configuration tabs", async () => {
    expect(hexPluginConfigRoute({ id: "115", category: "storage" })).toBe("/admin/cloud?tab=115");
    expect(hexPluginConfigRoute({ id: "webdav", category: "storage" })).toBe("/admin/cloud?tab=storages");
    expect(hexPluginConfigRoute({ id: "tg", category: "source" })).toBe("/admin/sources?tab=sources");
    expect(hexPluginConfigRoute({ id: "qbittorrent", category: "downloader" })).toBe("/admin/cloud?tab=downloaders&dlTab=config");

    await renderPage();
    const config115 = container.querySelector<HTMLButtonElement>('button[aria-label="配置 115 网盘"]');
    expect(config115).not.toBeNull();
    await act(async () => {
      config115?.click();
    });
    expect(container.querySelector('[data-testid="route-probe"]')?.textContent).toBe("/admin/cloud?tab=115");
  });

  it("displays edition compatibility badges and disables install for standard-only plugins on Hexgate edition", async () => {
    const standardOnlyPlugin: AdminPlugin = {
      id: "org.lux.intro-outro-detector",
      name: "片头片尾检测",
      description: "依赖 FFmpeg 与 Chromaprint 指纹。",
      category: "MEDIA",
      version: "0.2.0",
      runtime: "process",
      compatibleEditions: ["lux"],
      compatible: false,
      capabilities: ["chapters.detect"],
      status: "INCOMPATIBLE",
      running: false,
      lastError: null,
      installed: false,
      enabled: false,
      configured: true,
      available: false,
      unavailableReason: "INCOMPATIBLE_EDITION",
      configurable: false,
      configFields: [],
      configSource: "NONE",
    };
    vi.spyOn(api, "adminPlugins").mockResolvedValue({
      edition: "lux-hexgate",
      plugins: [sampleLuxPlugin, standardOnlyPlugin],
      total: 2,
    });

    await renderPage();

    const cards = Array.from(container.querySelectorAll<HTMLElement>(".lux-admin-plugin-card"));
    const tmdbCard = cards.find((card) => card.querySelector("h2")?.textContent === "TMDb 元数据插件");
    const introCard = cards.find((card) => card.querySelector("h2")?.textContent === "片头片尾检测");
    const webdavCard = container.querySelector<HTMLElement>('[data-plugin-id="webdav"]');

    expect(tmdbCard?.textContent).toContain("通用");
    expect(introCard?.textContent).toContain("仅普通版");
    expect(webdavCard?.textContent).toContain("仅融合版");

    const incompatibleBtn = introCard?.querySelector<HTMLButtonElement>(
      'button[aria-label="片头片尾检测 与当前版本不兼容"]',
    );
    expect(incompatibleBtn).not.toBeNull();
    expect(incompatibleBtn?.disabled).toBe(true);
    expect(incompatibleBtn?.textContent).toContain("当前版本不适用");
  });

  it("checks Hexgate package updates and shows clear upgrade feedback after upgrading", async () => {
    hexPackages = [
      ...hexPackages,
      makeHexPkg({
        id: "dian115",
        display_name: "颠影 115",
        category: "source",
        source: "external",
        builtin: false,
        installed: true,
        enabled: true,
        configured: true,
        running: true,
        status: "ready",
        removable: true,
        can_upgrade: true,
        version: "0.2.1",
        instance_count: 1,
      }),
    ];

    vi.spyOn(api, "checkAdminHexPluginUpdate").mockResolvedValue({
      plugin_id: "dian115",
      current_version: "0.2.1",
      latest_version: "0.2.2",
      has_update: true,
    });
    vi.spyOn(api, "upgradeAdminHexPlugin").mockImplementation(async () => {
      hexPackages = hexPackages.map((pkg) =>
        pkg.id === "dian115" ? { ...pkg, version: "0.2.2" } : pkg,
      );
      return {
        ok: true,
        replaced: true,
        previous_version: "0.2.1",
        package: {
          id: "dian115",
          manifest: {
            display_name: "颠影 115",
            version: "0.2.2",
          },
          install_meta: {
            version: "0.2.2",
          },
        },
      };
    });

    await renderPage();

    const installedTab = container.querySelector<HTMLButtonElement>('[aria-pressed="false"]');
    await act(async () => {
      installedTab?.click();
    });

    const checkBtn = container.querySelector<HTMLButtonElement>('button[aria-label="检查插件更新"]');
    expect(checkBtn).not.toBeNull();
    await act(async () => {
      checkBtn?.click();
      await Promise.resolve();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.checkAdminHexPluginUpdate).toHaveBeenCalledWith("dian115");
    expect(container.querySelector(".lux-admin-plugin-feedback")?.textContent).toContain(
      "检查完成，发现 1 个可更新插件。",
    );

    const dianCard = container.querySelector<HTMLElement>('[data-plugin-id="dian115"]');
    expect(dianCard?.textContent).toContain("v0.2.1 · 最新 v0.2.2");

    const upgradeBtn = dianCard?.querySelector<HTMLButtonElement>('button[aria-label="更新插件 颠影 115"]');
    expect(upgradeBtn?.textContent).toContain("更新至 v0.2.2");
    await act(async () => {
      upgradeBtn?.click();
      await Promise.resolve();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.upgradeAdminHexPlugin).toHaveBeenCalledWith("dian115");
    expect(container.querySelector(".lux-admin-plugin-feedback")?.textContent).toContain(
      "已将「颠影 115」从 v0.2.1 更新至 v0.2.2。",
    );
    const updatedCard = container.querySelector<HTMLElement>('[data-plugin-id="dian115"]');
    expect(updatedCard?.textContent).toContain("v0.2.2");
    expect(updatedCard?.textContent).not.toContain("最新 v0.2.2");
    expect(updatedCard?.querySelector('button[aria-label="更新插件 颠影 115"]')).toBeNull();
  });

  it("hides the Hexgate upgrade button when already on latest version and reveals it automatically when an update exists", async () => {
    hexPackages = [
      ...hexPackages,
      makeHexPkg({
        id: "hdhaven",
        display_name: "栖影 HDHaven",
        category: "source",
        source: "external",
        builtin: false,
        installed: true,
        enabled: true,
        configured: true,
        running: true,
        status: "ready",
        removable: true,
        can_upgrade: true,
        version: "0.3.0",
        instance_count: 1,
      }),
      makeHexPkg({
        id: "dian115",
        display_name: "颠影 115",
        category: "source",
        source: "external",
        builtin: false,
        installed: true,
        enabled: true,
        configured: true,
        running: true,
        status: "ready",
        removable: true,
        can_upgrade: true,
        version: "0.2.2",
        instance_count: 1,
      }),
    ];

    vi.spyOn(api, "checkAdminHexPluginUpdate").mockImplementation(async (pluginId) => {
      if (pluginId === "hdhaven") {
        return {
          plugin_id: "hdhaven",
          current_version: "0.3.0",
          latest_version: "0.3.0",
          has_update: false,
        };
      }
      return {
        plugin_id: "dian115",
        current_version: "0.2.2",
        latest_version: "0.3.0",
        has_update: true,
      };
    });

    await renderPage();

    const installedTab = container.querySelector<HTMLButtonElement>('[aria-pressed="false"]');
    await act(async () => {
      installedTab?.click();
      await Promise.resolve();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const hdhavenCard = container.querySelector<HTMLElement>('[data-plugin-id="hdhaven"]');
    expect(hdhavenCard?.textContent).toContain("v0.3.0");
    expect(hdhavenCard?.querySelector('button[aria-label="更新插件 栖影 HDHaven"]')).toBeNull();

    const dianCard = container.querySelector<HTMLElement>('[data-plugin-id="dian115"]');
    const dianUpgradeBtn = dianCard?.querySelector<HTMLButtonElement>('button[aria-label="更新插件 颠影 115"]');
    expect(dianUpgradeBtn).not.toBeNull();
    expect(dianUpgradeBtn?.textContent).toContain("更新至 v0.3.0");
  });

  it("refreshes Hexgate VFS store packages when saving plugin store sources and disables incompatible Hexgate cards", async () => {
    let storeUrls = ["https://github.com/Qoo-330ml/Lux-plugins"];
    vi.spyOn(api, "adminPluginStore").mockImplementation(async () => ({
      urls: storeUrls,
      url: storeUrls[0] ?? null,
      defaultUrl: "https://github.com/Qoo-330ml/Lux-plugins",
    }));
    vi.spyOn(api, "updateAdminPluginStore").mockImplementation(async (urls) => {
      storeUrls = urls;
      hexPackages = [
        ...hexPackages,
        makeHexPkg({
          id: "hdhaven",
          display_name: "栖影 HDHaven",
          category: "source",
          source: "catalog",
          builtin: false,
          installed: false,
          enabled: false,
          configured: false,
          status: "not_installed",
          removable: false,
          version: "0.3.4",
          compatible_editions: ["lux-hexgate"],
          compatible: true,
        }),
        makeHexPkg({
          id: "legacy_vfs",
          display_name: "仅普通版测试源",
          category: "source",
          source: "catalog",
          builtin: false,
          installed: false,
          enabled: false,
          configured: false,
          status: "not_installed",
          removable: false,
          version: "1.0.0",
          compatible_editions: ["lux"],
          compatible: false,
        }),
      ];
      return {
        urls,
        url: urls[0] ?? null,
        defaultUrl: "https://github.com/Qoo-330ml/Lux-plugins",
      };
    });

    await renderPage();
    expect(container.querySelector('[data-plugin-id="hdhaven"]')).toBeNull();

    const storeBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((btn) =>
      btn.textContent?.includes("商店来源"),
    );
    expect(storeBtn).toBeTruthy();
    await act(async () => {
      storeBtn?.click();
    });

    const urlInput = document.querySelector<HTMLInputElement>('input[type="url"]');
    expect(urlInput).not.toBeNull();
    const nativeInputValueSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    await act(async () => {
      nativeInputValueSetter?.call(urlInput, "https://github.com/dysobo/lux-plugins");
      urlInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const saveBtn = Array.from(document.querySelectorAll<HTMLButtonElement>("button")).find(
      (btn) => btn.textContent?.trim() === "保存来源",
    );
    expect(saveBtn).toBeTruthy();
    await act(async () => {
      saveBtn?.click();
      await Promise.resolve();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.updateAdminPluginStore).toHaveBeenCalledWith([
      "https://github.com/Qoo-330ml/Lux-plugins",
      "https://github.com/dysobo/lux-plugins",
    ]);

    const hdhavenCard = container.querySelector<HTMLElement>('[data-plugin-id="hdhaven"]');
    expect(hdhavenCard).not.toBeNull();
    expect(hdhavenCard?.textContent).toContain("栖影 HDHaven");
    expect(hdhavenCard?.textContent).toContain("v0.3.4");
    const installHdhavenBtn = hdhavenCard?.querySelector<HTMLButtonElement>('button[aria-label="安装 栖影 HDHaven"]');
    expect(installHdhavenBtn).not.toBeNull();
    await act(async () => {
      installHdhavenBtn?.click();
      await Promise.resolve();
    });
    expect(api.installAdminHexPlugin).toHaveBeenCalledWith("hdhaven");

    const incompatCard = container.querySelector<HTMLElement>('[data-plugin-id="legacy_vfs"]');
    const incompatBtn = incompatCard?.querySelector<HTMLButtonElement>(
      'button[aria-label="仅普通版测试源 与当前版本不兼容"]',
    );
    expect(incompatBtn).not.toBeNull();
    expect(incompatBtn?.disabled).toBe(true);
    expect(incompatBtn?.textContent).toContain("当前版本不适用");
  });
});
