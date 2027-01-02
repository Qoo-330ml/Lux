// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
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
  { withRouter = false }: { withRouter?: boolean } = {},
) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
  const card = (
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
  );
  act(() => {
    root?.render(
      <QueryClientProvider client={queryClient}>
        {withRouter ? <MemoryRouter>{card}</MemoryRouter> : card}
      </QueryClientProvider>,
    );
  });
  return { container };
}

describe("PluginCard Phase 3 permission approval & diagnostics UI", () => {
  it("opens Host API permission review modal before enabling and submits approveHostApi after acknowledgement", async () => {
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
    let dialog: Element | null = null;
    await vi.waitFor(() => {
      dialog = document.querySelector('[role="alertdialog"]');
      expect(dialog).not.toBeNull();
    });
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
    let dialog: Element | null = null;
    await vi.waitFor(() => {
      dialog = document.querySelector('[role="dialog"]');
      expect(dialog?.textContent).toContain("synced 12 items");
    });

    expect(container.querySelector('[role="dialog"]')).toBeNull();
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

  it("renders 内置 badge and hides uninstall and update actions for built-in non-uninstallable plugins", () => {
    const builtinPlugin = makeV2Plugin({
      id: "org.lux.strm-media-info",
      name: "strm媒体信息提取",
      installed: true,
      enabled: true,
      builtin: true,
      uninstallable: false,
      configurable: true,
      configFields: [
        {
          key: "concurrency",
          label: "提取并发数",
          type: "number",
          required: false,
          sensitive: false,
        },
      ],
      updateAvailable: true,
      latestVersion: "9.9.9",
      requiresPermissionApproval: false,
      grantedHostApi: [],
    });

    const { container } = mountCard(builtinPlugin);

    const badge = container.querySelector(".lux-admin-plugin-builtin-badge");
    expect(badge).not.toBeNull();
    expect(badge?.textContent).toBe("内置");

    const buttons = Array.from(container.querySelectorAll("button"));
    const buttonLabels = buttons.map((btn) =>
      `${btn.getAttribute("aria-label") ?? ""} ${btn.textContent ?? ""}`.trim(),
    );
    expect(buttonLabels.some((label) => label.includes("卸载"))).toBe(false);
    expect(buttonLabels.some((label) => label.includes("更新"))).toBe(false);
    expect(buttonLabels.some((label) => label.includes("日志"))).toBe(true);
    expect(buttonLabels.some((label) => label.includes("配置"))).toBe(true);
    expect(container.querySelector('button[role="switch"]')).not.toBeNull();
  });

  it("describes strm.write and metadata.read Host API permissions with accurate tiers", () => {
    const strmWrite = hostApiPermissionInfo("strm.write");
    expect(strmWrite.tier).toBe("write");
    expect(strmWrite.label).toContain(".strm");

    const metadataRead = hostApiPermissionInfo("metadata.read");
    expect(metadataRead.tier).toBe("read");
    expect(metadataRead.label).toContain("元数据");
  });

  it("shows generic workbench button only for installed and enabled ui.panel plugins and opens iframe modal", async () => {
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

    let dialog: HTMLElement | null = null;
    await vi.waitFor(() => {
      dialog = document.querySelector<HTMLElement>('[role="dialog"]');
      expect(dialog).not.toBeNull();
    });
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

  it("links ui.panel plugins with an admin_nav mount to the Lux console page instead of the modal workbench", () => {
    const consolePlugin = makeV2Plugin({
      id: "org.lux.payment-economy",
      name: "支付与积分体系",
      apiVersion: 3,
      installed: true,
      enabled: true,
      capabilities: ["ui.panel"],
      hasUiPanel: true,
      uiPanel: { title: "支付与积分", entryPath: "/admin" },
      uiMounts: [
        { id: "user-detail", placement: "admin_user_detail_section", label: "会员与积分", entryPath: "/admin/user" },
        { id: "console", placement: "admin_nav", label: "支付与积分", entryPath: "/admin" },
      ],
      requiresPermissionApproval: false,
    });

    const { container } = mountCard(consolePlugin, vi.fn(), { withRouter: true });
    const consoleLink = container.querySelector<HTMLAnchorElement>(
      '[aria-label="在控制台打开 支付与积分体系"]',
    );
    expect(consoleLink?.getAttribute("href")).toBe("/admin/p/org.lux.payment-economy/console");
    expect(container.querySelector('[aria-label="打开 支付与积分体系 工作台"]')).toBeNull();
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
