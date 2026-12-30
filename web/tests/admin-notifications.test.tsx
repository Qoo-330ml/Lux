// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter } from "react-router-dom";
import { AdminNotificationsPage } from "../src/features/admin/AdminNotificationsPage";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { subscribeRealtime } from "../src/lib/realtime/client";
import { chooseLuxOptionByValue } from "./lux-select-helpers";
import { FakeWebSocket, installFakeWebSocket } from "./support/fake-websocket";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("AdminNotificationsPage", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.spyOn(api, "adminWebhookDestinations").mockResolvedValue({
      destinations: [{
        id: "destination-1",
        name: "本地接收器",
        url: "http://127.0.0.1:8787/hooks",
        payloadFormat: "LUX",
        providerPluginId: "org.lux.webhook",
        providerConfig: {
          url: "http://127.0.0.1:8787/hooks?title={title}&content={content}",
          bodyTemplate: '{"title":"{{title}}","content":"{{content}}"}',
          payloadFormat: "LUX",
        },
        enabled: true,
        allowPrivateNetwork: true,
        eventTypes: ["MEDIA_ADDED"],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }],
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminNotificationProviders").mockResolvedValue({
      plugins: [{
        id: "org.lux.webhook",
        name: "Webhook 通知器",
        description: "发送 Lux 事件",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        configFields: [{
          key: "url",
          label: "Webhook URL 模板",
          type: "text",
          required: true,
          sensitive: false,
        }, {
          key: "bodyTemplate",
          label: "Body 模板",
          type: "textarea",
          required: false,
          sensitive: false,
          defaultValue: '{"title":"{{title}}","content":"{{content}}"}',
        }, {
          key: "payloadFormat",
          label: "Payload 格式",
          type: "select",
          required: true,
          sensitive: false,
          defaultValue: "LUX",
          options: [{ value: "LUX", label: "Lux 原生" }, { value: "EMBY", label: "Emby 风格" }],
        }],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminWebhookDeliveries").mockResolvedValue({
      deliveries: [{
        id: "delivery-1",
        eventId: "event-1",
        destinationId: "destination-1",
        destinationName: "本地接收器",
        eventType: "MEDIA_ADDED",
        status: "FAILED",
        attemptCount: 8,
        nextAttemptAt: 1_700_000_200,
        lastHttpStatus: 500,
        lastError: "upstream failed",
        title: "扫描完成",
        content: "扫描已完成\n媒体库：library-1",
        deliveredAt: null,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_200,
      }],
      page: 1,
      pageSize: 20,
      total: 45,
    });
    vi.spyOn(api, "createAdminWebhookDestination").mockResolvedValue({
      destination: {
        id: "destination-2",
        name: "新目标",
        url: "https://example.com/hooks",
        payloadFormat: "EMBY",
        providerPluginId: "org.lux.webhook",
        providerConfig: { payloadFormat: "EMBY" },
        enabled: true,
        allowPrivateNetwork: false,
        eventTypes: [],
        secretConfigured: true,
        createdAt: 1,
        updatedAt: 1,
      },
      secret: "one-time-secret",
    });
    vi.spyOn(api, "retryAdminWebhookDelivery").mockResolvedValue(undefined);
    vi.spyOn(api, "testAdminWebhookDestination").mockResolvedValue({ status: 204 });
    vi.spyOn(api, "rotateAdminWebhookSecret").mockResolvedValue({ secret: "rotated-secret" });
    vi.spyOn(api, "adminWecomCallback").mockResolvedValue({
      wecomCallback: {
        supported: true,
        enabled: false,
        tokenConfigured: false,
        encodingAesKeyConfigured: false,
        adminUsers: "",
        callbackPath: "/api/hex/wechatwork/callback/destination-wecom",
        callbackUrl: "https://lux.example.com/api/hex/wechatwork/callback/destination-wecom",
        webhookKeyConfigured: true,
      },
    });
    vi.spyOn(api, "updateAdminWecomCallback").mockResolvedValue({
      wecomCallback: {
        supported: true,
        enabled: true,
        tokenConfigured: true,
        encodingAesKeyConfigured: true,
        adminUsers: "AdminA",
        callbackPath: "/api/hex/wechatwork/callback/destination-wecom",
        callbackUrl: "https://lux.example.com/api/hex/wechatwork/callback/destination-wecom",
        webhookKeyConfigured: true,
      },
      menuSynced: true,
      menuSyncError: null,
    });
    vi.spyOn(api, "syncAdminWecomMenu").mockResolvedValue({
      synced: true,
      message: "企业微信自定义菜单已同步",
    });
    vi.spyOn(api, "updateAdminWebhookDestination").mockResolvedValue({
      destination: {
        id: "destination-1",
        name: "本地接收器",
        url: "http://127.0.0.1:8787/hooks",
        payloadFormat: "LUX",
        providerPluginId: "org.lux.webhook",
        providerConfig: { payloadFormat: "LUX" },
        enabled: false,
        allowPrivateNetwork: true,
        eventTypes: ["MEDIA_ADDED"],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      },
    });
    vi.spyOn(api, "deleteAdminWebhookDestination").mockResolvedValue(undefined);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  async function openDeliveriesTab() {
    await act(async () => { (container.querySelector('[role="tab"][data-tab="deliveries"]') as HTMLButtonElement).click(); });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
  }

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("shows configured destinations before provider and delivery data finish loading", async () => {
    vi.mocked(api.adminNotificationProviders).mockReturnValueOnce(new Promise(() => {}));
    vi.mocked(api.adminWebhookDeliveries).mockReturnValueOnce(new Promise(() => {}));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("本地接收器"));
    });

    expect(container.querySelector(".lux-admin-page-state")).toBeNull();
    expect(container.querySelector(".lux-notification-destination")).toBeTruthy();
  });

  it("removes the standalone create card and places the new notification action in the destinations panel heading", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(container.querySelector(".lux-notifications-create")).toBeNull();
    const destinationsPanel = container.querySelector('[aria-labelledby="notification-destinations-title"]');
    expect(destinationsPanel?.querySelector('button[aria-label="新建通知"]')).toBeTruthy();
  });

  it("keeps the create form collapsed until the new notification action is opened", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(container.querySelector('button[aria-label="新建通知"]')).toBeTruthy();
    expect(container.querySelector(".lux-notification-form")).toBeNull();
    expect(container.querySelector('[role="dialog"]')).toBeNull();

    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });

    expect(container.querySelector(".lux-notification-form")).toBeTruthy();
    expect(container.querySelector('[role="dialog"][aria-labelledby="notification-create-title"]')).toBeTruthy();

    await act(async () => {
      (container.querySelector('button[aria-label="关闭新建通知"]') as HTMLButtonElement).click();
    });
    expect(container.querySelector(".lux-notification-form")).toBeNull();
  });

  it("shows destinations, notification content, delivery failures, and retry action", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });

    expect(container.textContent).toContain("通知");
    expect(container.textContent).toContain("本地接收器");
    expect(container.querySelector('[role="tab"][aria-selected="true"]')?.textContent).toContain("通知目标");
    expect(container.textContent).not.toContain("upstream failed");
    expect(container.querySelector('input[name="event-MEDIA_ADDED"]')).toBeTruthy();
    expect(container.querySelector('[data-name="notification-provider"]')).toBeTruthy();
    expect(container.querySelector('input[name="notification-config-url"]')).toBeTruthy();
    expect(container.querySelector('textarea[name="notification-config-bodyTemplate"]')).toBeTruthy();
    expect(container.querySelector('[data-name="notification-config-payloadFormat"]')).toBeTruthy();
    expect(container.querySelector('input[name="notification-url"]')).toBeNull();
    expect(container.textContent).toContain("通知内容");
    expect(container.textContent).toContain("通知器配置");
    await openDeliveriesTab();
    expect(container.textContent).toContain("发送失败");
    expect(container.textContent).toContain("扫描完成");
    expect(container.querySelector("table")).toBeTruthy();
    expect(container.querySelector('button[aria-label="重试投递 delivery-1"]')).toBeTruthy();
    expect(container.textContent).toContain("共 45 条");
  });

  it("filters deliveries by status and pages through them on the server", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await openDeliveriesTab();
    expect(api.adminWebhookDeliveries).toHaveBeenLastCalledWith({ page: 1, pageSize: 20 });

    await act(async () => { (container.querySelector('button[aria-label="下一页"]') as HTMLButtonElement).click(); });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(api.adminWebhookDeliveries).toHaveBeenLastCalledWith({ page: 2, pageSize: 20 });
    expect(container.textContent).toContain("第 2 / 3 页");

    await act(async () => { (container.querySelector('button[data-status="FAILED"]') as HTMLButtonElement).click(); });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(api.adminWebhookDeliveries).toHaveBeenLastCalledWith({ page: 1, pageSize: 20, status: "FAILED" });
  });

  it("requires the credential again when the edit form switches notification providers", async () => {
    vi.mocked(api.adminWebhookDestinations).mockResolvedValueOnce({
      destinations: [{
        id: "destination-1",
        name: "本地接收器",
        url: "http://127.0.0.1:8787/hooks",
        payloadFormat: "LUX",
        providerPluginId: "builtin.webhook",
        providerConfig: {},
        enabled: true,
        allowPrivateNetwork: true,
        eventTypes: [],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }],
      page: 1,
      pageSize: 50,
    });
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "builtin.webhook",
        name: "内置 Webhook",
        description: "Lux 内置签名投递",
        category: "NOTIFICATION",
        version: "1.0.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: false,
        configFields: [],
        configSource: "NONE",
      }, {
        id: "org.lux.bark",
        name: "Bark 通知器",
        description: "推送到 Bark",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        secretField: { key: "secret", label: "设备密钥", type: "password", required: true, sensitive: true },
        configFields: [{
          key: "serverUrl",
          label: "服务地址",
          type: "text",
          required: true,
          sensitive: false,
          defaultValue: "https://api.day.app",
        }],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 2,
      page: 1,
      pageSize: 50,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(container.querySelector('input[type="password"]')).toBeNull();
    const editButton = [...container.querySelectorAll("button")].find((button) => button.textContent?.includes("编辑"));
    expect(editButton).toBeTruthy();
    await act(async () => {
      editButton!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(container.querySelector('input[type="password"]')).toBeNull();

    await chooseLuxOptionByValue(container, "编辑通知器", "org.lux.bark");

    const secretInput = container.querySelector<HTMLInputElement>('input[type="password"]');
    expect(secretInput).toBeTruthy();
    expect(secretInput?.hasAttribute("required")).toBe(true);
    expect(secretInput?.getAttribute("placeholder")).toBe("更换通知器后必须重新填写");
    expect(container.textContent).not.toContain("留空表示不修改");
    expect(container.textContent).toContain("更换通知器后旧凭据不会被沿用");
    expect(container.querySelector<HTMLButtonElement>(".lux-notification-edit-form button[type=\"submit\"]")?.disabled).toBe(true);

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(secretInput, "bark-device-key");
      secretInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(container.querySelector<HTMLButtonElement>(".lux-notification-edit-form button[type=\"submit\"]")?.disabled).toBe(false);

    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-notification-edit-form")!.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    });

    expect(api.updateAdminWebhookDestination).toHaveBeenCalledWith(
      "destination-1",
      expect.objectContaining({
        providerPluginId: "org.lux.bark",
        secret: "bark-device-key",
      }),
    );
  });

  it("asks for the credential a notification provider declares", async () => {
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "org.lux.bark",
        name: "Bark 通知器",
        description: "推送到 Bark",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        secretField: {
          key: "secret",
          label: "设备密钥",
          type: "password",
          required: true,
          sensitive: true,
          description: "在 Bark App 首页查看",
        },
        configFields: [{
          key: "serverUrl",
          label: "服务地址",
          type: "text",
          required: true,
          sensitive: false,
          defaultValue: "https://api.day.app",
        }],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });

    const secretInput = container.querySelector<HTMLInputElement>('input[name="notification-secret"]');
    expect(secretInput).toBeTruthy();
    expect(secretInput?.getAttribute("type")).toBe("password");
    expect(container.textContent).toContain("设备密钥");
    expect(container.textContent).toContain("在 Bark App 首页查看");
    expect(container.querySelector('[name="notification-config-secret"]')).toBeNull();
    expect(container.querySelector('input[name="notification-config-serverUrl"]')).toBeTruthy();

    const submit = container.querySelector<HTMLButtonElement>('button[type="submit"]');
    expect(submit?.disabled).toBe(true);

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(secretInput, "bark-device-key");
      secretInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(container.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false);

    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-notification-form")!.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    });

    expect(api.createAdminWebhookDestination).toHaveBeenCalledWith(
      expect.objectContaining({
        providerPluginId: "org.lux.bark",
        secret: "bark-device-key",
        providerConfig: { serverUrl: "https://api.day.app" },
      }),
    );
  });

  it("renders scheme A summary stats, filters destinations by status and search, and toggles enabled state via switch", async () => {
    vi.mocked(api.adminWebhookDestinations).mockResolvedValueOnce({
      destinations: [{
        id: "destination-1",
        name: "本地接收器",
        url: "http://127.0.0.1:8787/hooks",
        payloadFormat: "LUX",
        providerPluginId: "org.lux.webhook",
        providerConfig: { url: "http://127.0.0.1:8787/hooks" },
        enabled: true,
        allowPrivateNetwork: true,
        eventTypes: ["MEDIA_ADDED", "SCAN_COMPLETED", "SCAN_FAILED", "JOB_FAILED"],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }, {
        id: "destination-2",
        name: "备用审计钩子",
        url: "https://audit.example.com/hooks",
        payloadFormat: "LUX",
        providerPluginId: "org.lux.webhook",
        providerConfig: { url: "https://audit.example.com/hooks" },
        enabled: false,
        allowPrivateNetwork: false,
        eventTypes: [],
        secretConfigured: false,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }],
      page: 1,
      pageSize: 50,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(container.querySelector(".lux-notification-stats")?.textContent).toContain("1 / 2");
    expect(container.querySelectorAll(".lux-notification-destination")).toHaveLength(2);
    expect(container.textContent).toContain("全部事件");
    expect(container.textContent).toContain("+1");

    const disabledFilter = [...container.querySelectorAll<HTMLButtonElement>(".lux-notification-filter-pills button")]
      .find((button) => button.dataset.filter === "disabled");
    expect(disabledFilter).toBeTruthy();
    await act(async () => { disabledFilter!.click(); });
    expect(container.querySelectorAll(".lux-notification-destination")).toHaveLength(1);
    expect(container.textContent).toContain("备用审计钩子");

    const allFilter = [...container.querySelectorAll<HTMLButtonElement>(".lux-notification-filter-pills button")]
      .find((button) => button.dataset.filter === "all");
    await act(async () => { allFilter!.click(); });

    const searchInput = container.querySelector<HTMLInputElement>('input[aria-label="筛选通知目标"]');
    expect(searchInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(searchInput, "audit.example.com");
      searchInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(container.querySelectorAll(".lux-notification-destination")).toHaveLength(1);
    expect(container.textContent).toContain("备用审计钩子");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(searchInput, "");
      searchInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const toggleSwitch = container.querySelector<HTMLInputElement>('input[aria-label="停用 本地接收器"]');
    expect(toggleSwitch).toBeTruthy();
    await act(async () => { toggleSwitch!.click(); });
    expect(api.updateAdminWebhookDestination).toHaveBeenCalledWith("destination-1", { enabled: false });
  });

  it("opens edit modal outside the row and exposes rotate/delete inside overflow menu", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const editButton = [...container.querySelectorAll("button")].find((button) => button.textContent?.includes("编辑"));
    await act(async () => { editButton!.click(); });

    const editDialog = container.querySelector('[role="dialog"][aria-labelledby="notification-edit-title"]');
    expect(editDialog).toBeTruthy();
    expect(editDialog?.querySelector(".lux-notification-edit-form")).toBeTruthy();
    expect(container.querySelector(".lux-notification-destination .lux-notification-edit-form")).toBeNull();

    await act(async () => {
      (container.querySelector('button[aria-label="关闭编辑通知"]') as HTMLButtonElement).click();
    });
    expect(container.querySelector('[role="dialog"][aria-labelledby="notification-edit-title"]')).toBeNull();

    const moreButton = container.querySelector<HTMLButtonElement>('button[aria-label="更多操作：本地接收器"]');
    expect(moreButton).toBeTruthy();
    await act(async () => { moreButton!.click(); });

    const menu = container.querySelector('[role="menu"]');
    expect(menu).toBeTruthy();
    const rotateItem = [...menu!.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')]
      .find((item) => item.textContent?.includes("轮换 Secret"));
    expect(rotateItem).toBeTruthy();
    await act(async () => { rotateItem!.click(); });
    expect(api.rotateAdminWebhookSecret).toHaveBeenCalledWith("destination-1", undefined);
  });

  it("shows and submits the target URL input for real org.lux.webhook manifests without a config url field", async () => {
    vi.mocked(api.adminWebhookDestinations).mockResolvedValueOnce({
      destinations: [{
        id: "destination-1",
        name: "主 Webhook",
        url: "https://hooks.example.com/lux",
        payloadFormat: "EMBY",
        providerPluginId: "org.lux.webhook",
        providerConfig: { payloadFormat: "EMBY" },
        enabled: true,
        allowPrivateNetwork: false,
        eventTypes: ["MEDIA_ADDED"],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }],
      page: 1,
      pageSize: 50,
    });
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "org.lux.webhook",
        name: "Webhook 通知器",
        description: "发送标准 Webhook",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        permissions: { network: ["notification-target"] },
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        configFields: [{
          key: "payloadFormat",
          label: "Payload 格式",
          type: "select",
          required: true,
          sensitive: false,
          defaultValue: "LUX",
          options: [{ value: "LUX", label: "Lux 原生" }, { value: "EMBY", label: "Emby 风格" }],
        }],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    // Create dialog should show notification-url
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });
    const createUrlInput = container.querySelector<HTMLInputElement>('input[name="notification-url"]');
    expect(createUrlInput).toBeTruthy();
    await act(async () => {
      (container.querySelector('button[aria-label="关闭新建通知"]') as HTMLButtonElement).click();
    });

    // Edit dialog should show notification-edit-url prefilled with destination.url and submit edits
    const editButton = [...container.querySelectorAll("button")].find((button) => button.textContent?.includes("编辑"));
    await act(async () => { editButton!.click(); });

    const editUrlInput = container.querySelector<HTMLInputElement>('input[name="notification-edit-url"]');
    expect(editUrlInput).toBeTruthy();
    expect(editUrlInput?.value).toBe("https://hooks.example.com/lux");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(editUrlInput, "https://hooks.example.com/v2");
      editUrlInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-notification-edit-form")!.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    });

    expect(api.updateAdminWebhookDestination).toHaveBeenCalledWith(
      "destination-1",
      expect.objectContaining({
        providerPluginId: "org.lux.webhook",
        url: "https://hooks.example.com/v2",
      }),
    );
  });

  it("omits cleared optional numeric provider fields and suppresses HMAC secret notice for credential providers", async () => {
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "org.lux.email",
        name: "邮件通知器",
        description: "SMTP 推送",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        secretField: { key: "secret", label: "SMTP 密码", type: "password", required: true, sensitive: true },
        configFields: [
          { key: "smtpHost", label: "SMTP 主机", type: "text", required: true, sensitive: false, defaultValue: "smtp.example.com" },
          { key: "smtpPort", label: "SMTP 端口", type: "number", required: false, sensitive: false, defaultValue: 465, minimum: 1, maximum: 65535 },
        ],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });

    const portInput = container.querySelector<HTMLInputElement>('input[name="notification-config-smtpPort"]');
    const secretInput = container.querySelector<HTMLInputElement>('input[name="notification-secret"]');
    expect(portInput?.value).toBe("465");

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(portInput, "");
      portInput!.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(secretInput, "mail-pass");
      secretInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(portInput?.value).toBe("");

    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-notification-form")!.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const payload = vi.mocked(api.createAdminWebhookDestination).mock.calls.at(-1)?.[0];
    expect(payload?.providerConfig).toEqual({ smtpHost: "smtp.example.com" });
    expect(container.querySelector(".lux-notification-secret")).toBeNull();
  });

  it("elevates the open menu card, refreshes destinations after rotating secret, and clears stale delivery destination filters", async () => {
    let destinations = [{
      id: "destination-1",
      name: "本地接收器",
      url: "http://127.0.0.1:8787/hooks",
      payloadFormat: "LUX" as const,
      providerPluginId: "org.lux.webhook",
      providerConfig: { payloadFormat: "LUX" },
      enabled: true,
      allowPrivateNetwork: true,
      eventTypes: ["MEDIA_ADDED"],
      secretConfigured: true,
      createdAt: 1_700_000_000,
      updatedAt: 1_700_000_100,
    }];
    vi.mocked(api.adminWebhookDestinations).mockImplementation(async () => ({ destinations, page: 1, pageSize: 50 }));
    vi.mocked(api.deleteAdminWebhookDestination).mockImplementation(async (id) => {
      destinations = destinations.filter((item) => item.id !== id);
    });
    vi.spyOn(window, "confirm").mockReturnValue(true);

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const callsBeforeRotate = vi.mocked(api.adminWebhookDestinations).mock.calls.length;
    const moreButton = container.querySelector<HTMLButtonElement>('button[aria-label="更多操作：本地接收器"]');
    await act(async () => { moreButton!.click(); });
    expect(container.querySelector(".lux-notification-destination")?.classList.contains("is-menu-open")).toBe(true);

    const rotateItem = [...container.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')]
      .find((item) => item.textContent?.includes("轮换 Secret"));
    await act(async () => {
      rotateItem!.click();
    });
    await vi.waitFor(() => expect(vi.mocked(api.adminWebhookDestinations).mock.calls.length).toBeGreaterThan(callsBeforeRotate));

    await openDeliveriesTab();
    await chooseLuxOptionByValue(container, "按通知目标筛选", "destination-1");
    expect(api.adminWebhookDeliveries).toHaveBeenLastCalledWith({ page: 1, pageSize: 20, destinationId: "destination-1" });

    await act(async () => {
      (container.querySelector('[role="tab"][data-tab="destinations"]') as HTMLButtonElement).click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="更多操作：本地接收器"]')?.click();
    });
    const deleteItem = [...container.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')]
      .find((item) => item.textContent?.includes("删除通知"));
    await act(async () => {
      deleteItem!.click();
    });
    await vi.waitFor(() => expect(api.deleteAdminWebhookDestination).toHaveBeenCalledWith("destination-1"));

    await openDeliveriesTab();
    await vi.waitFor(() => expect(api.adminWebhookDeliveries).toHaveBeenLastCalledWith({ page: 1, pageSize: 20 }));
  });

  it("initializes required single-select provider fields without defaultValue and omits blank optional fields", async () => {
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "org.lux.custom-push",
        name: "自定义推送",
        description: "测试通知器",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        configFields: [
          {
            key: "region",
            label: "节点区域",
            type: "select",
            required: true,
            sensitive: false,
            options: [{ value: "cn", label: "中国" }, { value: "us", label: "美国" }],
          },
          {
            key: "sound",
            label: "提示音",
            type: "select",
            required: false,
            sensitive: false,
            options: [{ value: "bell", label: "铃声" }, { value: "chime", label: "风铃" }],
          },
          {
            key: "group",
            label: "分组",
            type: "text",
            required: false,
            sensitive: false,
          },
        ],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });

    const regionCombobox = container.querySelector<HTMLButtonElement>('[data-name="notification-config-region"]');
    expect(regionCombobox?.dataset.value).toBe("cn");
    const soundCombobox = container.querySelector<HTMLButtonElement>('[data-name="notification-config-sound"]');
    expect(soundCombobox?.dataset.value).toBe("");

    const groupInput = container.querySelector<HTMLInputElement>('input[name="notification-config-group"]');
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(groupInput, "   ");
      groupInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-notification-form")!.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.createAdminWebhookDestination).toHaveBeenCalledWith(
      expect.objectContaining({
        providerPluginId: "org.lux.custom-push",
        providerConfig: { region: "cn" },
      }),
    );
  });

  it("falls back to execCommand when copying a one-time secret without Clipboard API and alerts on failure", async () => {
    const originalClipboard = navigator.clipboard;
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
    const execCommand = vi.fn().mockReturnValueOnce(true).mockReturnValueOnce(false);
    Object.defineProperty(document, "execCommand", { configurable: true, value: execCommand });

    try {
      const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
      await act(async () => {
        root.render(createElement(
          QueryClientProvider,
          { client: queryClient },
          createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
        ));
      });
      await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

      await act(async () => {
        container.querySelector<HTMLButtonElement>('button[aria-label="更多操作：本地接收器"]')?.click();
      });
      const rotateItem = [...container.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')]
        .find((item) => item.textContent?.includes("轮换 Secret"));
      await act(async () => {
        rotateItem!.click();
        await new Promise((resolve) => setTimeout(resolve, 0));
      });

      const copyButton = [...container.querySelectorAll<HTMLButtonElement>(".lux-notification-secret button")]
        .find((button) => button.textContent?.includes("复制 Secret"));
      expect(copyButton).toBeTruthy();

      await act(async () => {
        copyButton!.click();
        await Promise.resolve();
      });
      expect(execCommand).toHaveBeenCalledWith("copy");
      expect(container.querySelector(".lux-notification-secret")?.textContent).toContain("已复制");

      await act(async () => {
        copyButton!.click();
        await Promise.resolve();
      });
      expect(container.querySelector('.lux-notification-secret [role="alert"]')?.textContent).toContain("自动复制失败");
    } finally {
      Object.defineProperty(navigator, "clipboard", { configurable: true, value: originalClipboard });
    }
  });

  it("clears form drafts and plaintext secret when closing the create dialog and when providers auto-switch", async () => {
    const barkProvider = {
      id: "org.lux.bark",
      name: "Bark 通知器",
      description: "推送到 Bark",
      category: "NOTIFICATION",
      version: "0.1.0",
      runtime: "process",
      capabilities: ["notification.send"],
      permissions: { network: ["notification-target"] },
      status: "READY",
      running: true,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      secretField: { key: "secret", label: "设备密钥", type: "password" as const, required: true, sensitive: true },
      configFields: [],
      configSource: "PLUGIN_DEFAULT",
    };
    const webhookProvider = {
      id: "org.lux.webhook",
      name: "Webhook 通知器",
      description: "标准 Webhook",
      category: "NOTIFICATION",
      version: "0.1.0",
      runtime: "process",
      capabilities: ["notification.send"],
      permissions: { network: ["notification-target"] },
      status: "READY",
      running: true,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      secretField: { key: "secret", label: "签名密钥", type: "password" as const, required: true, sensitive: true },
      configFields: [],
      configSource: "PLUGIN_DEFAULT",
    };
    vi.mocked(api.adminNotificationProviders).mockResolvedValue({
      plugins: [barkProvider, webhookProvider],
      total: 2,
      page: 1,
      pageSize: 50,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    // Open create dialog, fill drafts including plaintext secret and target URL
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });
    const setInput = (selector: string, value: string) => {
      const input = container.querySelector<HTMLInputElement>(selector);
      expect(input).toBeTruthy();
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
      input!.dispatchEvent(new Event("input", { bubbles: true }));
    };
    await act(async () => {
      setInput("#notification-name", "草稿名称");
      setInput('input[name="notification-url"]', "https://bark.example.test/push");
      setInput('input[name="notification-secret"]', "plaintext-bark-secret");
    });

    // Auto-switch provider when Bark becomes unavailable -> stale secret & url must be cleared
    await act(async () => {
      queryClient.setQueryData(queryKeys.adminNotificationProviders, {
        plugins: [webhookProvider],
        total: 1,
        page: 1,
        pageSize: 50,
      });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(container.querySelector<HTMLInputElement>('input[name="notification-secret"]')?.value).toBe("");
    expect(container.querySelector<HTMLInputElement>('input[name="notification-url"]')?.value).toBe("");

    // Fill again, close dialog, reopen -> drafts & secret must be reset
    await act(async () => {
      setInput("#notification-name", "临时草稿");
      setInput('input[name="notification-url"]', "https://hook.example.test/v1");
      setInput('input[name="notification-secret"]', "temp-webhook-secret");
    });
    await act(async () => {
      (container.querySelector('button[aria-label="关闭新建通知"]') as HTMLButtonElement).click();
    });
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });
    expect(container.querySelector<HTMLInputElement>("#notification-name")?.value).toBe("");
    expect(container.querySelector<HTMLInputElement>('input[name="notification-url"]')?.value).toBe("");
    expect(container.querySelector<HTMLInputElement>('input[name="notification-secret"]')?.value).toBe("");
  });

  it("exposes a manual refresh button in DeliveryList (disabled while fetching) and refreshes on admin realtime events", async () => {
    installFakeWebSocket();
    vi.useFakeTimers();
    try {
      let resolveRefresh: ((value: Awaited<ReturnType<typeof api.adminWebhookDeliveries>>) => void) | undefined;
      const baseDeliveries = {
        deliveries: [{
          id: "delivery-1",
          eventId: "event-1",
          destinationId: "destination-1",
          destinationName: "本地接收器",
          eventType: "MEDIA_ADDED",
          status: "PENDING",
          attemptCount: 1,
          nextAttemptAt: 1_700_000_200,
          lastHttpStatus: null,
          lastError: null,
          title: "扫描完成",
          content: "媒体库更新",
          deliveredAt: null,
          createdAt: 1_700_000_000,
          updatedAt: 1_700_000_200,
        }],
        page: 1,
        pageSize: 20,
        total: 1,
      };
      vi.mocked(api.adminWebhookDeliveries)
        .mockResolvedValueOnce(baseDeliveries)
        .mockImplementationOnce(() => new Promise((resolve) => { resolveRefresh = resolve; }))
        .mockResolvedValue({
          ...baseDeliveries,
          deliveries: [{ ...baseDeliveries.deliveries[0], status: "DELIVERED" }],
        });

      const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
      const unsubscribe = subscribeRealtime(queryClient, { onReady() {}, onInvalidate() {} });
      try {
        await act(async () => {
          root.render(createElement(
            QueryClientProvider,
            { client: queryClient },
            createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
          ));
        });
        await act(async () => { await vi.advanceTimersByTimeAsync(0); });

        await act(async () => {
          (container.querySelector('[role="tab"][data-tab="deliveries"]') as HTMLButtonElement).click();
        });
        await act(async () => { await vi.advanceTimersByTimeAsync(0); });

        const refreshBtn = container.querySelector<HTMLButtonElement>('button[aria-label="刷新投递记录"]');
        expect(refreshBtn).toBeTruthy();
        expect(refreshBtn?.disabled).toBe(false);

        // Manual refresh disables button while in-flight
        await act(async () => {
          refreshBtn!.click();
          await vi.advanceTimersByTimeAsync(0);
        });
        expect(container.querySelector<HTMLButtonElement>('button[aria-label="刷新投递记录"]')?.disabled).toBe(true);
        expect(api.adminWebhookDeliveries).toHaveBeenCalledTimes(2);

        await act(async () => {
          resolveRefresh?.(baseDeliveries);
          await vi.advanceTimersByTimeAsync(0);
        });
        expect(container.querySelector<HTMLButtonElement>('button[aria-label="刷新投递记录"]')?.disabled).toBe(false);

        // Realtime admin event invalidates and refreshes deliveries
        const ws = FakeWebSocket.last()!;
        act(() => ws.ready());
        await act(async () => { await vi.advanceTimersByTimeAsync(250); });
        const callsAfterReady = vi.mocked(api.adminWebhookDeliveries).mock.calls.length;

        act(() => ws.message({ type: "invalidate", channel: "admin", scope: "jobs" }));
        await act(async () => { await vi.advanceTimersByTimeAsync(250); });
        expect(vi.mocked(api.adminWebhookDeliveries).mock.calls.length).toBeGreaterThan(callsAfterReady);
        expect(container.textContent).toContain("已送达");
      } finally {
        unsubscribe();
      }
    } finally {
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });

  it("searches disabled notifier names, uses SPA Router Link for plugins navigation, and avoids nested main landmarks", async () => {
    const disabledProvider = {
      id: "org.lux.bark",
      name: "Bark 推送插件",
      description: "Bark 通知",
      category: "NOTIFICATION",
      version: "0.1.0",
      runtime: "process",
      capabilities: ["notification.send"],
      permissions: { network: ["notification-target"] },
      status: "DISABLED",
      running: false,
      installed: true,
      enabled: false,
      configured: true,
      available: false,
      configurable: true,
      configFields: [],
      configSource: "PLUGIN_DEFAULT" as const,
    };
    vi.mocked(api.adminNotificationProviders).mockResolvedValue({
      plugins: [disabledProvider],
      total: 1,
      page: 1,
      pageSize: 50,
    });
    vi.mocked(api.adminWebhookDestinations).mockResolvedValue({
      destinations: [{
        id: "dest-bark",
        name: "手机提醒",
        url: "https://api.day.app/demo",
        enabled: true,
        allowPrivateNetwork: false,
        eventTypes: [],
        payloadFormat: "LUX",
        providerPluginId: "org.lux.bark",
        providerConfig: {},
        hasSecret: false,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_000,
      }],
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, { initialEntries: ["/admin/notifications"] }, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    // Must not render nested <main>
    expect(container.querySelector("main")).toBeNull();
    expect(container.querySelector(".lux-admin-page.lux-notifications-page")).not.toBeNull();

    // Searching by disabled notifier display name matches the destination
    const search = container.querySelector<HTMLInputElement>('input[aria-label="筛选通知目标"]')!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(search, "Bark 推送");
      search.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(container.textContent).toContain("手机提醒");

    // Empty available providers link in create dialog uses React Router <Link to="/admin/plugins">
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });
    const pluginLink = container.querySelector<HTMLAnchorElement>('.lux-notification-provider-empty a[href="/admin/plugins"]');
    expect(pluginLink).toBeTruthy();
    const clickEvent = new MouseEvent("click", { bubbles: true, cancelable: true, button: 0 });
    act(() => {
      pluginLink!.dispatchEvent(clickEvent);
    });
    expect(clickEvent.defaultPrevented).toBe(true);
  });

  it("renders a unified notifications center with grouped media + cloud events and mobile delivery cell hooks", async () => {
    vi.mocked(api.adminWebhookDeliveries).mockResolvedValueOnce({
      deliveries: [{
        id: "delivery-cloud-1",
        eventId: "event-cloud-1",
        destinationId: "destination-1",
        destinationName: "本地接收器",
        eventType: "CLOUD_SUBSCRIPTION",
        status: "DELIVERED",
        attemptCount: 1,
        nextAttemptAt: 1_700_000_200,
        lastHttpStatus: 200,
        lastError: null,
        title: "订阅追更命中",
        content: "已转存第 8 集并触发 STRM 更新",
        deliveredAt: 1_700_000_120,
        createdAt: 1_700_000_100,
        updatedAt: 1_700_000_120,
      }],
      page: 1,
      pageSize: 20,
      total: 1,
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, { initialEntries: ["/admin/notifications?tab=cloud"] }, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    // No fragmented Media vs Cloud top-level switch anymore
    expect(container.querySelector(".lux-admin-hex-switch")).toBeNull();
    expect(container.textContent).not.toContain("云盘与订阅推送");

    // Create dialog exposes both media and cloud event groups
    await act(async () => {
      (container.querySelector('button[aria-label="新建通知"]') as HTMLButtonElement).click();
    });
    expect(container.textContent).toContain("媒体与播放事件");
    expect(container.textContent).toContain("云盘、订阅与风控事件");
    expect(container.querySelector('input[id="event-CLOUD_SUBSCRIPTION"]')).toBeTruthy();
    expect(container.querySelector('input[id="event-CLOUD_STRM"]')).toBeTruthy();

    await act(async () => {
      (container.querySelector('button[aria-label="关闭新建通知"]') as HTMLButtonElement).click();
    });

    // Delivery log displays cloud event label and mobile semantic table cell classes
    await openDeliveriesTab();
    expect(container.textContent).toContain("订阅与追更");
    expect(container.querySelector("td.lux-notification-delivery-status")).toBeTruthy();
    expect(container.querySelector("td.lux-notification-delivery-time")).toBeTruthy();
    expect(container.querySelector("td.lux-notification-delivery-event")).toBeTruthy();
    expect(container.querySelector("td.lux-notification-delivery-cell")).toBeTruthy();
    expect(container.querySelector("td.lux-notification-delivery-dest")).toBeTruthy();
    expect(container.querySelector("td.lux-notification-delivery-action")).toBeTruthy();
  });

  it("configures WeCom self-built app bidirectional callback and custom menu inside the edit dialog", async () => {
    vi.mocked(api.adminWebhookDestinations).mockResolvedValueOnce({
      destinations: [{
        id: "destination-wecom",
        name: "企微自建应用",
        url: "",
        payloadFormat: "LUX",
        providerPluginId: "org.lux.notifier.wecom-app",
        providerConfig: {
          corpId: "ww123456",
          agentId: 1000002,
          toUser: "@all",
        },
        enabled: true,
        allowPrivateNetwork: false,
        eventTypes: ["MEDIA_ADDED", "CLOUD_SUBSCRIPTION"],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }],
      page: 1,
      pageSize: 50,
    });
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "org.lux.notifier.wecom-app",
        name: "企业微信自建应用",
        description: "通过企业微信自建应用发送通知并支持双向回调菜单",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        secretField: { key: "secret", label: "应用 Secret", type: "password", required: true, sensitive: true },
        configFields: [
          { key: "corpId", label: "企业 ID", type: "text", required: true, sensitive: false },
          { key: "agentId", label: "应用 AgentId", type: "number", required: true, sensitive: false },
          { key: "toUser", label: "成员 ID", type: "text", required: false, sensitive: false, defaultValue: "@all" },
        ],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const editButton = [...container.querySelectorAll("button")].find((button) => button.textContent?.includes("编辑"));
    expect(editButton).toBeTruthy();
    await act(async () => {
      editButton!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(api.adminWecomCallback).toHaveBeenCalledWith("destination-wecom");
    expect(container.textContent).toContain("企业微信双向回调与自定义菜单");
    expect(container.textContent).toContain("https://lux.example.com/api/hex/wechatwork/callback/destination-wecom");

    // Toggle bidirectional callback on and fill Token / EncodingAESKey / Admin UserIDs
    const callbackToggle = [...container.querySelectorAll<HTMLInputElement>('.lux-notification-wecom-callback input[type="checkbox"]')][0];
    expect(callbackToggle).toBeTruthy();
    await act(async () => {
      callbackToggle!.click();
    });

    const tokenInput = container.querySelector<HTMLInputElement>("#wecom-callback-token")!;
    const aesInput = container.querySelector<HTMLInputElement>("#wecom-callback-aes-key")!;
    const adminsInput = container.querySelector<HTMLInputElement>("#wecom-callback-admins")!;
    const validAesKey = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(tokenInput, "wecom-cb-token");
      tokenInput.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(aesInput, validAesKey);
      aesInput.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(adminsInput, "AdminA,AdminB");
      adminsInput.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-notification-edit-form")!.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(api.updateAdminWebhookDestination).toHaveBeenCalledWith(
      "destination-wecom",
      expect.objectContaining({ providerPluginId: "org.lux.notifier.wecom-app" }),
    );
    expect(api.updateAdminWecomCallback).toHaveBeenCalledWith("destination-wecom", {
      enabled: true,
      token: "wecom-cb-token",
      encodingAesKey: validAesKey,
      adminUsers: "AdminA,AdminB",
    });
    expect(container.textContent).toContain("通知已保存，企业微信自定义菜单已同步。");
  });

  it("triggers manual WeCom custom menu sync when callback is already enabled", async () => {
    vi.mocked(api.adminWebhookDestinations).mockResolvedValueOnce({
      destinations: [{
        id: "destination-wecom",
        name: "企微自建应用",
        url: "",
        payloadFormat: "LUX",
        providerPluginId: "org.lux.notifier.wecom-app",
        providerConfig: { corpId: "ww123456", agentId: 1000002, toUser: "@all" },
        enabled: true,
        allowPrivateNetwork: false,
        eventTypes: [],
        secretConfigured: true,
        createdAt: 1_700_000_000,
        updatedAt: 1_700_000_100,
      }],
      page: 1,
      pageSize: 50,
    });
    vi.mocked(api.adminNotificationProviders).mockResolvedValueOnce({
      plugins: [{
        id: "org.lux.notifier.wecom-app",
        name: "企业微信自建应用",
        description: "通过企业微信自建应用发送通知并支持双向回调菜单",
        category: "NOTIFICATION",
        version: "0.1.0",
        runtime: "process",
        capabilities: ["notification.send"],
        status: "READY",
        running: true,
        installed: true,
        enabled: true,
        configured: true,
        available: true,
        configurable: true,
        secretField: { key: "secret", label: "应用 Secret", type: "password", required: true, sensitive: true },
        configFields: [
          { key: "corpId", label: "企业 ID", type: "text", required: true, sensitive: false },
          { key: "agentId", label: "应用 AgentId", type: "number", required: true, sensitive: false },
        ],
        configSource: "PLUGIN_DEFAULT",
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });
    vi.mocked(api.adminWecomCallback).mockResolvedValueOnce({
      wecomCallback: {
        supported: true,
        enabled: true,
        tokenConfigured: true,
        encodingAesKeyConfigured: true,
        adminUsers: "AdminA",
        callbackPath: "/api/hex/wechatwork/callback/destination-wecom",
        callbackUrl: "https://lux.example.com/api/hex/wechatwork/callback/destination-wecom",
        webhookKeyConfigured: true,
      },
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(MemoryRouter, null, createElement(AdminNotificationsPage)),
      ));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const editButton = [...container.querySelectorAll("button")].find((button) => button.textContent?.includes("编辑"));
    await act(async () => {
      editButton!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const syncButton = [...container.querySelectorAll<HTMLButtonElement>("button")].find((button) =>
      button.textContent?.includes("同步自定义菜单"),
    );
    expect(syncButton).toBeTruthy();
    expect(syncButton?.disabled).toBe(false);
    await act(async () => {
      syncButton!.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(api.syncAdminWecomMenu).toHaveBeenCalledWith("destination-wecom");
    expect(container.textContent).toContain("企业微信自定义菜单已同步");
  });
});
