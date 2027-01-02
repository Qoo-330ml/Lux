// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EmbyMigrationPluginConfig } from "../src/features/admin/EmbyMigrationPluginConfig";
import { api } from "../src/lib/api/client";
import type { AdminLibrary, AdminPlugin } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("EmbyMigrationPluginConfig", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("guides an admin through the migration in three explicit steps", async () => {
    const testSource = vi.spyOn(api, "testAdminEmbyMigration").mockResolvedValue({
      serverName: "家庭 Emby",
      productName: "Emby Server",
      version: "4.8.10",
      serverId: "server-1",
      historyCapability: "ITEM_STATE",
    });
    const sourceUsers = vi.spyOn(api, "adminEmbyMigrationSourceUsers").mockResolvedValue({
      users: [
        { id: "user-1", name: "Alice", isDisabled: false, isAdministrator: false },
        { id: "user-2", name: "Bob", isDisabled: true, isAdministrator: false },
      ],
      total: 2,
      page: 1,
      pageSize: 100,
    });
    const migrationJob = {
        id: "job-1",
        sourceLabel: "emby.local",
        sourceBaseUrl: "http://emby.local:8096/",
        status: "PENDING",
        phase: "TESTING",
        dryRun: false,
        mergePolicy: "MERGE",
        scope: { userProfile: false, libraryAccess: false, itemState: true, itemStateFilters: ["FAVORITE"], personFavorites: false, targetLibraryIds: ["library-a"] },
        historyCapability: "ITEM_STATE",
        processedCount: 0,
        totalCount: 0,
        matchedCount: 0,
        skippedCount: 0,
        failedCount: 0,
        cancelRequested: false,
        error: null,
    } as const;
    const createJob = vi.spyOn(api, "createAdminEmbyMigration").mockResolvedValue({ job: migrationJob });
    const targetLibraries: AdminLibrary[] = [{
      id: "library-a",
      name: "电影库",
      kind: "MOVIE",
      isEnabled: true,
      realtimeWatchEnabled: false,
      realtimeMetadataAutoMatchEnabled: false,
      roots: [],
    }];
    const adminLibraries = vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: targetLibraries });
    vi.spyOn(api, "adminEmbyMigration").mockResolvedValue({ job: migrationJob });
    vi.spyOn(api, "adminEmbyMigrationUsers").mockResolvedValue({ users: [], page: 1, pageSize: 50 });
    vi.spyOn(api, "adminEmbyMigrationMatches").mockResolvedValue({
      matches: [
        {
          jobId: "job-1",
          embyItemId: "emby-episode-1",
          embyItemType: "Episode",
          luxItemId: "lux-episode-1",
          matchMethod: "EPISODE_KEY",
          confidence: 95,
          status: "MATCHED",
          detail: {
            title: "第十集",
            luxTitle: "第十集",
            luxSeriesTitle: "西游记",
            luxSeasonNumber: 2,
            luxEpisodeNumber: 10,
          },
        },
        {
          jobId: "job-1",
          embyItemId: "emby-movie-1",
          embyItemType: "Movie",
          luxItemId: "lux-movie-1",
          matchMethod: "TMDB_ID",
          confidence: 100,
          status: "MATCHED",
          detail: { title: "星际穿越", luxTitle: "星际穿越" },
        },
      ],
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminEmbyMigrationImports").mockResolvedValue({ imports: [], page: 1, pageSize: 50 });
    vi.spyOn(api, "adminEmbyMigrationPersonFavorites").mockResolvedValue({ personFavorites: [], page: 1, pageSize: 50 });
    vi.spyOn(api, "updateAdminPluginConfig").mockResolvedValue({ plugin: {} as AdminPlugin });
    vi.spyOn(api, "adminEmbyMigrations").mockResolvedValue({ jobs: [], total: 0, page: 1, pageSize: 20 });
    const plugin: AdminPlugin = {
      id: "org.lux.emby-migration",
      name: "Emby 迁移助手",
      description: "仅支持 Emby 到 Lux。",
      category: "MIGRATION",
      version: "1.0.0",
      runtime: "process",
      capabilities: ["migration.emby"],
      status: "READY",
      running: true,
      lastError: null,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      configFields: [
        { key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false },
        { key: "apiKey", label: "Emby API Key", type: "password", required: true, sensitive: true },
        { key: "allowPrivateNetwork", label: "允许连接局域网地址", type: "toggle", required: false, sensitive: false },
      ],
      configValues: { baseUrl: "http://emby.local:8096", allowPrivateNetwork: false },
      configSource: "PLUGIN_CONFIG",
    };

    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root.render(
        <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter><EmbyMigrationPluginConfig plugin={plugin} /></MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("连接 Emby"));
    });
    const initialPanel = container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]');
    expect(initialPanel?.dataset.step).toBe("1");
    expect(initialPanel?.textContent).toContain("连接 Emby");
    expect(initialPanel?.querySelector("#emby-migration-users-heading")).toBeNull();
    expect(container.textContent).toContain("第 1 步");
    expect(container.textContent).toContain("第 2 步");
    expect(container.textContent).toContain("第 3 步");
    expect(container.querySelector("details.lux-emby-advanced-options")).toBeNull();
    expect(container.querySelector("#emby-plugin-base-url")).not.toBeNull();
    expect(container.querySelector("#emby-plugin-api-key")).not.toBeNull();
    expect(container.querySelector("#emby-migration-base-url")).toBeNull();
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="保存并测试 Emby 连接"]')?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(api.updateAdminPluginConfig).toHaveBeenCalledWith("org.lux.emby-migration", {
        baseUrl: "http://emby.local:8096",
        allowPrivateNetwork: false,
      }));
      await vi.waitFor(() => expect(testSource).toHaveBeenCalledWith());
    });
    expect(container.textContent).toContain("家庭 Emby");
    expect(container.textContent).toContain("仅迁移条目状态，历史时间线不可用");
    expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("2");
    await act(async () => {
      await vi.waitFor(() => expect(sourceUsers).toHaveBeenCalledWith(1));
    });
    expect(adminLibraries).not.toHaveBeenCalled();
    expect(api.adminEmbyMigrations).not.toHaveBeenCalled();
    expect(container.textContent).toContain("Alice");
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="下一步：确认迁移"]')?.disabled).toBe(true);
    act(() => {
      container.querySelector<HTMLInputElement>('input[aria-label="选择 Emby 用户 Alice"]')?.click();
    });
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="下一步：确认迁移"]')?.disabled).toBe(true);
    act(() => {
      container.querySelector<HTMLInputElement>('input[aria-label="选择迁移媒体状态收藏"]')?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(adminLibraries).toHaveBeenCalledWith());
      await vi.waitFor(() => expect(container.querySelector('input[aria-label="选择目标 Lux 媒体库 电影库"]')).not.toBeNull());
    });
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="下一步：确认迁移"]')?.disabled).toBe(true);
    act(() => {
      container.querySelector<HTMLInputElement>('input[aria-label="选择目标 Lux 媒体库 电影库"]')?.click();
    });
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="下一步：确认迁移"]')?.disabled).toBe(false);

    act(() => {
      Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((button) => button.textContent?.trim() === "上一步")?.click();
    });
    expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("1");
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="保存并测试 Emby 连接"]')?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(testSource).toHaveBeenCalledTimes(2));
      await vi.waitFor(() => expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("2"));
    });
    expect(container.querySelector<HTMLInputElement>('input[aria-label="选择 Emby 用户 Alice"]')?.checked).toBe(true);

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="下一步：确认迁移"]')?.click());
    expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("3");
    expect(container.textContent).toContain("确认并开始");
    expect(container.textContent).toContain("合并");
    expect(container.textContent).toContain("覆盖");
    expect(container.textContent).toContain("跳过");
    expect(container.textContent).toContain("媒体状态");
    expect(container.textContent).toContain("电影库");
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="开始 Emby 迁移"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(createJob).toHaveBeenCalledWith({
        dryRun: false,
        mergePolicy: "MERGE",
        embyUserIds: ["user-1"],
        scope: { userProfile: false, libraryAccess: false, itemState: true, itemStateFilters: ["FAVORITE"], personFavorites: false, targetLibraryIds: ["library-a"] },
      }));
    });
    expect(container.textContent).toContain("迁移任务已创建");
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("当前任务"));
    });
    expect(api.adminEmbyMigrationUsers).not.toHaveBeenCalled();
    act(() => {
      const details = container.querySelector<HTMLDetailsElement>("details.lux-emby-reports");
      if (details) {
        details.open = true;
        details.dispatchEvent(new Event("toggle", { bubbles: true }));
      }
    });
    act(() => {
      const button = Array.from(container.querySelectorAll("button")).find((candidate) => candidate.textContent?.includes("媒体匹配"));
      button?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("Lux 媒体：西游记 · 第 2 季 · 第 10 集 · 第十集"));
    });
    expect(container.textContent).toContain("Lux 媒体：西游记 · 第 2 季 · 第 10 集 · 第十集");
    expect(container.textContent).toContain("Lux 媒体：星际穿越");
    expect(container.textContent).not.toContain("Lux 媒体：lux-episode-1");
    act(() => {
      const button = Array.from(container.querySelectorAll("button")).find((candidate) => candidate.textContent?.includes("人物收藏"));
      button?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(api.adminEmbyMigrationPersonFavorites).toHaveBeenCalledWith("job-1", 1));
    });

    // Changing the source connection must invalidate the old migration scope;
    // otherwise a later submit could silently migrate stale users or libraries.
    act(() => {
      Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
        .find((button) => button.textContent?.trim() === "上一步")
        ?.click();
    });
    expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("2");
    act(() => {
      Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
        .find((button) => button.textContent?.trim() === "上一步")
        ?.click();
    });
    const changedBaseUrl = container.querySelector<HTMLInputElement>("#emby-plugin-base-url");
    expect(changedBaseUrl).not.toBeNull();
    act(() => {
      if (changedBaseUrl) {
        const valueSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        valueSetter?.call(changedBaseUrl, "http://new-emby.local:8096");
        changedBaseUrl.dispatchEvent(new Event("input", { bubbles: true }));
        changedBaseUrl.dispatchEvent(new Event("change", { bubbles: true }));
      }
    });
    expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("1");
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="保存并测试 Emby 连接"]')?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("2"));
    });
    expect(container.querySelector<HTMLInputElement>('input[aria-label="选择 Emby 用户 Alice"]')?.checked).toBe(false);
    expect(container.querySelector<HTMLInputElement>('input[aria-label="选择迁移媒体状态收藏"]')?.checked).toBe(false);
  });

  it("localizes report statuses, distinguishes SKIPPED and DRY_RUN imports, and invalidates reports on job progress", async () => {
    let currentJob = {
      id: "job-2",
      sourceLabel: "emby.local",
      sourceBaseUrl: "http://emby.local:8096/",
      status: "RUNNING",
      phase: "IMPORTING",
      dryRun: true,
      mergePolicy: "SKIP",
      scope: { userProfile: false, libraryAccess: false, itemState: true, itemStateFilters: ["FAVORITE"], personFavorites: false, targetLibraryIds: ["library-a"] },
      historyCapability: "ITEM_STATE",
      processedCount: 1,
      totalCount: 2,
      matchedCount: 1,
      skippedCount: 1,
      failedCount: 0,
      cancelRequested: false,
      error: null,
    };
    vi.spyOn(api, "updateAdminPluginConfig").mockResolvedValue({ plugin: {} as AdminPlugin });
    vi.spyOn(api, "testAdminEmbyMigration").mockResolvedValue({
      serverName: "家庭 Emby",
      productName: "Emby Server",
      version: "4.8.10",
      serverId: "server-1",
      historyCapability: "ITEM_STATE",
    });
    vi.spyOn(api, "adminEmbyMigrationSourceUsers").mockResolvedValue({
      users: [{ id: "u1", name: "Alice", isDisabled: false, isAdministrator: false }],
      total: 1,
      page: 1,
      pageSize: 100,
    });
    vi.spyOn(api, "adminEmbyMigrations").mockResolvedValue({ jobs: [currentJob], total: 1, page: 1, pageSize: 20 });
    vi.spyOn(api, "adminEmbyMigration").mockImplementation(async () => ({ job: currentJob }));
    vi.spyOn(api, "adminEmbyMigrationUsers").mockResolvedValue({
      users: [{ jobId: "job-2", embyUserId: "u1", embyUsername: "Alice", luxUserId: "lux-u1", status: "LINKED", error: null }],
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminEmbyMigrationMatches").mockResolvedValue({ matches: [], page: 1, pageSize: 50 });
    vi.spyOn(api, "adminEmbyMigrationImports").mockResolvedValue({
      imports: [
        { jobId: "job-2", embyUserId: "u1", embyItemId: "item-dry", status: "DRY_RUN", error: null },
        { jobId: "job-2", embyUserId: "u1", embyItemId: "item-skip", status: "SKIPPED", error: null },
      ],
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminEmbyMigrationPersonFavorites").mockResolvedValue({ personFavorites: [], page: 1, pageSize: 50 });

    const plugin: AdminPlugin = {
      id: "org.lux.emby-migration",
      name: "Emby 迁移助手",
      description: "仅支持 Emby 到 Lux。",
      category: "MIGRATION",
      version: "1.0.0",
      runtime: "process",
      capabilities: ["migration.emby"],
      status: "READY",
      running: true,
      lastError: null,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      configFields: [
        { key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false },
        { key: "apiKey", label: "Emby API Key", type: "password", required: true, sensitive: true },
        { key: "allowPrivateNetwork", label: "允许连接局域网地址", type: "toggle", required: false, sensitive: false },
      ],
      configValues: { baseUrl: "http://emby.local:8096", allowPrivateNetwork: false },
      configSource: "PLUGIN_CONFIG",
    };

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter><EmbyMigrationPluginConfig plugin={plugin} /></MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="保存并测试 Emby 连接"]')?.click();
    });
    await vi.waitFor(() => expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("2"));

    await act(async () => {
      const historySummary = Array.from(container.querySelectorAll("summary")).find((item) => item.textContent?.includes("历史任务"));
      const historyDetails = historySummary?.closest("details");
      if (historyDetails) {
        historyDetails.open = true;
        historyDetails.dispatchEvent(new Event("toggle", { bubbles: true }));
      }
    });
    await vi.waitFor(() => expect(container.textContent).toContain("emby.local"));

    act(() => {
      const selectBtn = Array.from(container.querySelectorAll<HTMLButtonElement>("button")).find((btn) => btn.textContent?.includes("emby.local"));
      selectBtn?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("当前任务"));
    });

    act(() => {
      const details = container.querySelector<HTMLDetailsElement>("details.lux-emby-reports");
      if (details) {
        details.open = true;
        details.dispatchEvent(new Event("toggle", { bubbles: true }));
      }
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已关联"));
    });
    expect(container.textContent).not.toContain("LINKED");

    act(() => {
      const importsTab = Array.from(container.querySelectorAll<HTMLButtonElement>('[role="tab"]')).find((btn) => btn.textContent?.includes("导入结果"));
      importsTab?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("仅预览，未写入 Lux"));
    });
    expect(container.textContent).toContain("已跳过，未修改 Lux");
    expect(container.textContent).not.toContain("状态已写入 Lux");

    currentJob = { ...currentJob, status: "COMPLETED", processedCount: 2 };
    queryClient.setQueryData(["admin", "emby-migration", "job-2"], { job: currentJob });
    await vi.waitFor(() => {
      expect(invalidate).toHaveBeenCalledWith({ queryKey: ["admin", "emby-migration", "job-2", "imports"] });
    });
  });

  it("omits apiKey when a configured Emby API key input is edited and cleared back to empty", async () => {
    const updateConfig = vi.spyOn(api, "updateAdminPluginConfig").mockResolvedValue({ plugin: {} as AdminPlugin });
    vi.spyOn(api, "testAdminEmbyMigration").mockResolvedValue({
      serverName: "家庭 Emby",
      productName: "Emby Server",
      version: "4.8.10",
      serverId: "server-1",
      historyCapability: "ITEM_STATE",
    });
    vi.spyOn(api, "adminEmbyMigrationSourceUsers").mockResolvedValue({ users: [], total: 0, page: 1, pageSize: 100 });
    const plugin: AdminPlugin = {
      id: "org.lux.emby-migration",
      name: "Emby 迁移助手",
      description: "仅支持 Emby 到 Lux。",
      category: "MIGRATION",
      version: "1.0.0",
      runtime: "process",
      capabilities: ["migration.emby"],
      status: "READY",
      running: true,
      lastError: null,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      configFields: [
        { key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false },
        { key: "apiKey", label: "Emby API Key", type: "password", required: true, sensitive: true },
        { key: "allowPrivateNetwork", label: "允许连接局域网地址", type: "toggle", required: false, sensitive: false },
      ],
      configValues: { baseUrl: "http://emby.local:8096", allowPrivateNetwork: false },
      configSource: "PLUGIN_CONFIG",
    };

    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root.render(
        <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter><EmbyMigrationPluginConfig plugin={plugin} /></MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => expect(container.querySelector("#emby-plugin-api-key")).not.toBeNull());

    const keyInput = container.querySelector<HTMLInputElement>("#emby-plugin-api-key")!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    act(() => {
      setter?.call(keyInput, "temp-key");
      keyInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    act(() => {
      setter?.call(keyInput, "   ");
      keyInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="保存并测试 Emby 连接"]')?.click();
    });

    await vi.waitFor(() => expect(updateConfig).toHaveBeenCalledTimes(1));
    expect(updateConfig).toHaveBeenCalledWith("org.lux.emby-migration", {
      baseUrl: "http://emby.local:8096",
      allowPrivateNetwork: false,
    });
  });

  it("allows browsing historical jobs and reports on step 1, surfaces job detail errors, and clears stale action errors when switching jobs", async () => {
    const jobA = {
      id: "job-a",
      sourceLabel: "emby-a.local",
      sourceBaseUrl: "http://emby-a.local:8096/",
      status: "FAILED",
      phase: "IMPORTING",
      dryRun: false,
      mergePolicy: "MERGE",
      scope: { userProfile: true, libraryAccess: false, itemState: false, personFavorites: false, targetLibraryIds: [] },
      historyCapability: "ITEM_STATE",
      processedCount: 1,
      totalCount: 2,
      matchedCount: 1,
      skippedCount: 0,
      failedCount: 1,
      cancelRequested: false,
      error: null,
    };
    const jobB = {
      ...jobA,
      id: "job-b",
      sourceLabel: "emby-b.local",
      status: "COMPLETED",
      processedCount: 2,
      failedCount: 0,
    };
    const testSource = vi.spyOn(api, "testAdminEmbyMigration");
    vi.spyOn(api, "adminEmbyMigrations").mockResolvedValue({ jobs: [jobA, jobB], total: 2, page: 1, pageSize: 20 });
    vi.spyOn(api, "adminEmbyMigration").mockImplementation(async (jobId) => {
      if (jobId === "job-a") throw new Error("任务详情拉取失败");
      return { job: jobB };
    });
    vi.spyOn(api, "retryAdminEmbyMigration").mockRejectedValueOnce(new Error("重试任务 A 失败"));
    vi.spyOn(api, "adminEmbyMigrationUsers").mockResolvedValue({
      users: [{ jobId: "job-b", embyUserId: "u1", embyUsername: "Bob", luxUserId: "lux-u2", status: "LINKED", error: null }],
      page: 1,
      pageSize: 50,
    });
    const plugin: AdminPlugin = {
      id: "org.lux.emby-migration",
      name: "Emby 迁移助手",
      description: "仅支持 Emby 到 Lux。",
      category: "MIGRATION",
      version: "1.0.0",
      runtime: "process",
      capabilities: ["migration.emby"],
      status: "READY",
      running: true,
      lastError: null,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      configFields: [
        { key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false },
        { key: "apiKey", label: "Emby API Key", type: "password", required: true, sensitive: true },
      ],
      configValues: { baseUrl: "http://emby.local:8096" },
      configSource: "PLUGIN_CONFIG",
    };

    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root.render(
        <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter><EmbyMigrationPluginConfig plugin={plugin} /></MemoryRouter>
        </QueryClientProvider>,
      );
    });

    // Still on step 1: open history without testing connection
    expect(container.querySelector<HTMLElement>('[data-testid="emby-migration-step-panel"]')?.dataset.step).toBe("1");
    await act(async () => {
      const historyDetails = container.querySelector<HTMLDetailsElement>("details.lux-emby-history");
      expect(historyDetails).not.toBeNull();
      historyDetails!.open = true;
      historyDetails!.dispatchEvent(new Event("toggle", { bubbles: true }));
    });
    await vi.waitFor(() => expect(container.textContent).toContain("emby-a.local"));
    expect(testSource).not.toHaveBeenCalled();

    // Select job A: detail query error must be surfaced
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="查看迁移任务 emby-a.local"]')?.click();
    });
    await vi.waitFor(() => expect(container.textContent).toContain("任务详情拉取失败"));

    // Trigger retry failure on job A
    act(() => {
      const retryBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((btn) => btn.textContent?.includes("重试"));
      retryBtn?.click();
    });
    await vi.waitFor(() => expect(container.textContent).toContain("重试任务 A 失败"));

    // Switch to job B: stale detail error and retry error from job A must be cleared, and reports load without connection test
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="查看迁移任务 emby-b.local"]')?.click();
    });
    await vi.waitFor(() => expect(container.querySelector("#emby-migration-detail-heading")?.textContent).toBe("emby-b.local"));
    expect(container.textContent).not.toContain("重试任务 A 失败");
    expect(container.textContent).not.toContain("任务详情拉取失败");

    act(() => {
      const reports = container.querySelector<HTMLDetailsElement>("details.lux-emby-reports");
      reports!.open = true;
      reports!.dispatchEvent(new Event("toggle", { bubbles: true }));
    });
    await vi.waitFor(() => expect(container.textContent).toContain("Bob"));
    expect(testSource).not.toHaveBeenCalled();
  });

  it("renders sourceTitle, AUTO_CREATED/CONFLICT labels, user warnings with luxUserId, and hides retry for manually cancelled jobs", async () => {
    const manualCancelledJob = {
      id: "job-manual-cancel",
      sourceLabel: "emby-manual.local",
      sourceBaseUrl: "http://emby-manual.local:8096/",
      status: "CANCELLED",
      phase: "ITEMS",
      dryRun: false,
      mergePolicy: "MERGE",
      scope: { userProfile: true, libraryAccess: true, itemState: true, personFavorites: false, targetLibraryIds: [] },
      historyCapability: "ITEM_STATE",
      processedCount: 2,
      totalCount: 10,
      matchedCount: 1,
      skippedCount: 1,
      failedCount: 0,
      cancelRequested: true,
      error: null,
    };
    const shutdownCancelledJob = {
      ...manualCancelledJob,
      id: "job-shutdown-cancel",
      sourceLabel: "emby-shutdown.local",
      error: "SERVER_SHUTDOWN",
    };
    vi.spyOn(api, "adminEmbyMigrations").mockResolvedValue({
      jobs: [manualCancelledJob, shutdownCancelledJob],
      total: 2,
      page: 1,
      pageSize: 20,
    });
    vi.spyOn(api, "adminEmbyMigration").mockImplementation(async (jobId) => ({
      job: jobId === "job-shutdown-cancel" ? shutdownCancelledJob : manualCancelledJob,
    }));
    vi.spyOn(api, "adminEmbyMigrationUsers").mockResolvedValue({
      users: [
        {
          jobId: "job-shutdown-cancel",
          embyUserId: "u-empty-pw",
          embyUsername: "Guest",
          luxUserId: "lux-guest",
          status: "AUTO_CREATED",
          error: "Emby user has no password; admin password reset required",
        },
      ],
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminEmbyMigrationMatches").mockResolvedValue({
      matches: [
        {
          jobId: "job-shutdown-cancel",
          embyItemId: "emby-ep-99",
          embyItemType: "Episode",
          luxItemId: null,
          matchMethod: "CONFLICT",
          confidence: null,
          status: "CONFLICT",
          detail: { sourceSeriesTitle: "绝命毒师", sourceTitle: "第 1 集" },
        },
      ],
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminEmbyMigrationImports").mockResolvedValue({ imports: [], page: 1, pageSize: 50 });
    vi.spyOn(api, "adminEmbyMigrationPersonFavorites").mockResolvedValue({ personFavorites: [], page: 1, pageSize: 50 });

    const plugin: AdminPlugin = {
      id: "org.lux.emby-migration",
      name: "Emby 迁移助手",
      description: "仅支持 Emby 到 Lux。",
      category: "MIGRATION",
      version: "1.0.0",
      runtime: "process",
      capabilities: ["migration.emby"],
      status: "READY",
      running: true,
      lastError: null,
      installed: true,
      enabled: true,
      configured: true,
      available: true,
      configurable: true,
      configFields: [
        { key: "baseUrl", label: "Emby 地址", type: "text", required: true, sensitive: false },
        { key: "apiKey", label: "Emby API Key", type: "password", required: true, sensitive: true },
      ],
      configValues: { baseUrl: "http://emby.local:8096" },
      configSource: "PLUGIN_CONFIG",
    };

    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
    act(() => {
      root.render(
        <QueryClientProvider client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}>
          <MemoryRouter><EmbyMigrationPluginConfig plugin={plugin} /></MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      const historyDetails = container.querySelector<HTMLDetailsElement>("details.lux-emby-history");
      historyDetails!.open = true;
      historyDetails!.dispatchEvent(new Event("toggle", { bubbles: true }));
    });
    await vi.waitFor(() => expect(container.textContent).toContain("emby-manual.local"));

    // Manually cancelled job must NOT expose a Retry button.
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="查看迁移任务 emby-manual.local"]')?.click();
    });
    await vi.waitFor(() => expect(container.querySelector("#emby-migration-detail-heading")?.textContent).toBe("emby-manual.local"));
    expect([...container.querySelectorAll<HTMLButtonElement>("button")].some((btn) => btn.textContent?.includes("重试"))).toBe(false);

    // SERVER_SHUTDOWN cancelled job MUST expose a Retry button and render rich report details.
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="查看迁移任务 emby-shutdown.local"]')?.click();
    });
    await vi.waitFor(() => expect(container.querySelector("#emby-migration-detail-heading")?.textContent).toBe("emby-shutdown.local"));
    expect([...container.querySelectorAll<HTMLButtonElement>("button")].some((btn) => btn.textContent?.includes("重试"))).toBe(true);

    act(() => {
      const reports = container.querySelector<HTMLDetailsElement>("details.lux-emby-reports");
      reports!.open = true;
      reports!.dispatchEvent(new Event("toggle", { bubbles: true }));
    });
    await vi.waitFor(() => expect(container.textContent).toContain("已自动创建"));
    expect(container.textContent).toContain("Lux 用户：lux-guest · Emby user has no password; admin password reset required");

    act(() => {
      const matchesTab = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')].find((btn) => btn.textContent?.includes("媒体匹配"));
      matchesTab?.click();
    });
    await vi.waitFor(() => expect(container.textContent).toContain("绝命毒师 · 第 1 集"));
    expect(container.textContent).toContain("匹配冲突");
    expect(container.textContent).not.toContain("emby-ep-99");
  });
});
