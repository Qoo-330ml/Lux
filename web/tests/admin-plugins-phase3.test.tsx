// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { PluginCard } from "../src/features/admin/plugins/PluginCard";
import { hostApiPermissionInfo } from "../src/features/admin/plugins/configHelpers";
import { api } from "../src/lib/api/client";
import type { AdminPlugin } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let container: HTMLDivElement | undefined;
let root: Root | undefined;

afterEach(() => {
  if (root) act(() => root?.unmount());
  root = undefined;
  container?.remove();
  container = undefined;
  vi.restoreAllMocks();
});

function makeV2Plugin(overrides: Partial<AdminPlugin> = {}): AdminPlugin {
  return {
    id: "org.example.watch-sync",
    name: "Watch Sync",
    description: "Sync watch history",
    category: "AUTOMATION",
    apiVersion: 2,
    version: "1.0.0",
    installed: true,
    enabled: false,
    configured: true,
    available: true,
    configurable: false,
    configFields: [],
    configSource: "PLUGIN_CONFIG",
    permissions: {
      network: ["api.trakt.tv"],
      hostApi: ["kv.self", "catalog.read", "playback.write"],
    },
    subscribedEvents: ["PLAYBACK_STOPPED"],
    grantedHostApi: [],
    requiresPermissionApproval: true,
    ...overrides,
  };
}

function mountCard(
  plugin: AdminPlugin,
  onToggleEnabled: (enabled: boolean, approveHostApi?: string[]) => void = vi.fn(),
) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  act(() => {
    root?.render(
      <QueryClientProvider client={queryClient}>
        <PluginCard
          plugin={plugin}
          installing={false}
          installedManagement={true}
          toggling={false}
          uninstalling={false}
          updating={false}
          onInstall={vi.fn()}
          onToggleEnabled={onToggleEnabled}
          onUninstall={vi.fn()}
          onUpdate={vi.fn()}
        />
      </QueryClientProvider>,
    );
  });
  return { container };
}

describe("PluginCard Phase 3 permission approval & diagnostics UI", () => {
  it("opens Host API permission review modal before enabling and submits approveHostApi after acknowledgement", () => {
    const onToggleEnabled = vi.fn();
    const { container } = mountCard(makeV2Plugin(), onToggleEnabled);

    const switchButton = container.querySelector<HTMLButtonElement>('button[role="switch"]');
    expect(switchButton).not.toBeNull();
    act(() => {
      switchButton?.click();
    });

    // Must not enable immediately without explicit approval
    expect(onToggleEnabled).not.toHaveBeenCalled();

    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    const dialog = document.querySelector('[role="alertdialog"]');
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain("playback.write");
    expect(dialog?.textContent).toContain("api.trakt.tv");
    expect(dialog?.textContent).toContain("PLAYBACK_STOPPED");

    const confirmButton = Array.from(dialog?.querySelectorAll("button") ?? []).find((btn) =>
      btn.textContent?.includes("确认授权并启用"),
    );
    expect(confirmButton?.disabled).toBe(true);

    const checkbox = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]');
    expect(checkbox).not.toBeNull();
    act(() => {
      checkbox?.click();
    });
    expect(confirmButton?.disabled).toBe(false);

    act(() => {
      confirmButton?.click();
    });
    expect(onToggleEnabled).toHaveBeenCalledTimes(1);
    expect(onToggleEnabled).toHaveBeenCalledWith(true, [
      "kv.self",
      "catalog.read",
      "playback.write",
    ]);
  });

  it("opens diagnostics modal and renders live stderr logs and health status", async () => {
    vi.spyOn(api, "adminPluginLogs").mockResolvedValue({
      pluginId: "org.example.watch-sync",
      logs: [
        { timestamp: 1700000100, stream: "stderr", message: "synced 12 items" },
      ],
    });
    vi.spyOn(api, "adminPluginHealth").mockResolvedValue({
      pluginId: "org.example.watch-sync",
      running: true,
      lastError: null,
      helloSupported: true,
      hello: {
        apiVersion: 2,
        supportsBidirectionalRpc: true,
        supportsConfigReload: true,
      },
      healthSupported: true,
      health: {
        status: "ok",
        message: "all workers healthy",
      },
    });

    const { container } = mountCard(
      makeV2Plugin({
        enabled: true,
        requiresPermissionApproval: false,
        grantedHostApi: ["kv.self", "catalog.read", "playback.write"],
      }),
    );

    const logsButton = Array.from(container.querySelectorAll("button")).find((btn) =>
      btn.getAttribute("aria-label")?.includes("日志"),
    );
    expect(logsButton).not.toBeNull();

    await act(async () => {
      logsButton?.click();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });

    expect(container.querySelector('[role="dialog"]')).toBeNull();
    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain("synced 12 items");
    expect(dialog?.textContent).toContain("进程运行中");
    expect(dialog?.textContent).toContain("双向 Host RPC");
    expect(dialog?.textContent).toContain("all workers healthy");
  });

  it("blocks closing PluginPermissionApprovalDialog while approval mutation is in flight", async () => {
    let resolveApproval: (() => void) | undefined;
    const onToggleEnabled = vi.fn(
      () => new Promise<void>((resolve) => { resolveApproval = resolve; }),
    );
    const { container } = mountCard(makeV2Plugin(), onToggleEnabled);

    act(() => { container.querySelector<HTMLButtonElement>('button[role="switch"]')?.click(); });
    const dialog = document.querySelector<HTMLElement>('[role="alertdialog"]');
    expect(dialog).not.toBeNull();

    act(() => { dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]')?.click(); });
    const confirmButton = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? []).find((btn) =>
      btn.textContent?.includes("确认授权并启用"),
    );
    await act(async () => { confirmButton?.click(); });

    // While pending: Escape, backdrop click, close button, and Cancel button must all be blocked
    const cancelBtn = Array.from(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? []).find((btn) => btn.textContent?.trim() === "取消");
    const closeBtn = dialog?.querySelector<HTMLButtonElement>(".lux-admin-plugin-dialog-close");
    expect(cancelBtn?.disabled).toBe(true);
    expect(closeBtn?.disabled).toBe(true);

    act(() => {
      cancelBtn?.click();
      closeBtn?.click();
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
      document.querySelector<HTMLElement>(".lux-admin-plugin-dialog-backdrop")?.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
    });
    expect(document.querySelector('[role="alertdialog"]')).not.toBeNull();

    await act(async () => {
      resolveApproval?.();
      await Promise.resolve();
    });
    expect(document.querySelector('[role="alertdialog"]')).toBeNull();
  });

  it("cleanly closes config modal and unlocks body scroll when uninstalling while config modal is open", () => {
    const configurablePlugin = makeV2Plugin({
      configurable: true,
      configFields: [{ key: "apiKey", label: "API Key", type: "password", required: false, sensitive: true }],
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);

    const renderWith = (plugin: AdminPlugin, uninstalling = false) => {
      act(() => {
        root?.render(
          <QueryClientProvider client={queryClient}>
            <PluginCard
              plugin={plugin}
              installing={false}
              installedManagement={true}
              toggling={false}
              uninstalling={uninstalling}
              updating={false}
              onInstall={vi.fn()}
              onToggleEnabled={vi.fn()}
              onUninstall={vi.fn()}
              onUpdate={vi.fn()}
            />
          </QueryClientProvider>,
        );
      });
    };

    document.body.style.overflow = "";
    renderWith(configurablePlugin, false);
    act(() => {
      container?.querySelector<HTMLButtonElement>('[aria-label="配置 Watch Sync"]')?.click();
    });
    expect(document.querySelector('[role="dialog"]')).not.toBeNull();
    expect(document.body.style.overflow).toBe("hidden");

    // Uninstalling transitions plugin to uninstalled -> modal closes and body scroll is restored
    renderWith({ ...configurablePlugin, installed: false }, false);
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(document.body.style.overflow).toBe("");
  });

  it("disables retries on polling diagnostics queries and handles null/undefined health status safely", async () => {
    const logsSpy = vi.spyOn(api, "adminPluginLogs").mockRejectedValueOnce(new Error("日志读取失败"));
    const healthSpy = vi.spyOn(api, "adminPluginHealth").mockResolvedValueOnce({
      pluginId: "org.example.watch-sync",
      running: true,
      lastError: null,
      helloSupported: true,
      hello: null,
      healthSupported: true,
      health: {
        status: undefined as unknown as string,
        message: "status omitted",
      },
    });

    // Use a QueryClient whose default retry is enabled to prove the diagnostics queries explicitly set retry: false.
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: 2, retryDelay: 1 } },
    });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <PluginCard
            plugin={makeV2Plugin({ enabled: true, requiresPermissionApproval: false })}
            installing={false}
            installedManagement={true}
            toggling={false}
            uninstalling={false}
            updating={false}
            onInstall={vi.fn()}
            onToggleEnabled={vi.fn()}
            onUninstall={vi.fn()}
            onUpdate={vi.fn()}
          />
        </QueryClientProvider>,
      );
    });

    const logsButton = Array.from(container.querySelectorAll("button")).find((btn) =>
      btn.getAttribute("aria-label")?.includes("日志"),
    );
    await act(async () => {
      logsButton?.click();
      await new Promise((resolve) => setTimeout(resolve, 30));
    });

    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog).not.toBeNull();
    expect(logsSpy).toHaveBeenCalledTimes(1);
    expect(healthSpy).toHaveBeenCalledTimes(1);
    expect(dialog?.textContent).toContain("日志加载失败：日志读取失败");
    expect(dialog?.textContent).toContain("健康：未知");
    expect(dialog?.querySelector(".lux-admin-plugin-health-pill.is-idle")).not.toBeNull();
  });

  it("renders edition compatibility badges and disables install for incompatible plugins", () => {
    const onInstall = vi.fn();
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <PluginCard
            plugin={makeV2Plugin({
              id: "org.lux.hexgate-only",
              name: "融合版专用插件",
              installed: false,
              enabled: false,
              compatibleEditions: ["lux-hexgate"],
              compatible: false,
              status: "INCOMPATIBLE",
              unavailableReason: "INCOMPATIBLE_EDITION",
              requiresPermissionApproval: false,
            })}
            installing={false}
            installedManagement={false}
            toggling={false}
            uninstalling={false}
            updating={false}
            onInstall={onInstall}
            onToggleEnabled={vi.fn()}
            onUninstall={vi.fn()}
            onUpdate={vi.fn()}
          />
        </QueryClientProvider>,
      );
    });

    const badge = container.querySelector<HTMLElement>(".lux-admin-plugin-edition-badge");
    expect(badge?.textContent).toBe("仅融合版");
    expect(badge?.classList.contains("is-hexgate")).toBe(true);

    const incompatibleButton = container.querySelector<HTMLButtonElement>(
      ".lux-admin-plugin-install-status.is-incompatible",
    );
    expect(incompatibleButton).not.toBeNull();
    expect(incompatibleButton?.disabled).toBe(true);
    expect(incompatibleButton?.textContent?.trim()).toBe("当前版本不适用");
    act(() => {
      incompatibleButton?.click();
    });
    expect(onInstall).not.toHaveBeenCalled();
  });

  it("describes strm.write and metadata.read Host API permissions with accurate tiers", () => {
    const strmWrite = hostApiPermissionInfo("strm.write");
    expect(strmWrite.tier).toBe("write");
    expect(strmWrite.label).toContain(".strm");

    const metadataRead = hostApiPermissionInfo("metadata.read");
    expect(metadataRead.tier).toBe("read");
    expect(metadataRead.label).toContain("元数据");
  });

  it("shows generic workbench button only for installed and enabled ui.panel plugins and opens iframe modal", () => {
    const uiPlugin = makeV2Plugin({
      id: "org.example.workbench",
      name: "Media Organizer",
      apiVersion: 3,
      installed: true,
      enabled: true,
      capabilities: ["strm.resolve", "ui.panel"],
      hasUiPanel: true,
      uiPanel: {
        title: "整理工作台",
        entryPath: "/app",
      },
      requiresPermissionApproval: false,
      grantedHostApi: ["strm.write", "metadata.read"],
    });

    const { container } = mountCard(uiPlugin);
    const workbenchButton = container.querySelector<HTMLButtonElement>(
      '[aria-label="打开 Media Organizer 工作台"]',
    );
    expect(workbenchButton).not.toBeNull();

    document.body.style.overflow = "";
    act(() => {
      workbenchButton?.click();
    });
    expect(document.body.style.overflow).toBe("hidden");

    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog).not.toBeNull();
    expect(dialog?.textContent).toContain("整理工作台");
    const iframe = dialog?.querySelector<HTMLIFrameElement>("iframe");
    expect(iframe).not.toBeNull();
    expect(iframe?.getAttribute("src")).toBe(
      "/api/v1/admin/plugins/org.example.workbench/ui/app",
    );

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
      );
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(document.body.style.overflow).toBe("");
  });

  it("hides workbench button when a ui.panel plugin is disabled", () => {
    const disabledUiPlugin = makeV2Plugin({
      id: "org.example.workbench",
      name: "Media Organizer",
      apiVersion: 3,
      installed: true,
      enabled: false,
      capabilities: ["ui.panel"],
      hasUiPanel: true,
      uiPanel: { title: "整理工作台", entryPath: "/" },
    });

    const { container } = mountCard(disabledUiPlugin);
    expect(
      container.querySelector('[aria-label="打开 Media Organizer 工作台"]'),
    ).toBeNull();
  });
});
