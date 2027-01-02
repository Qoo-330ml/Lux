// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AdminDashboardPage } from "../src/features/admin/AdminDashboardPage";
import { api } from "../src/lib/api/client";
import { queryKeys, queryRefreshIntervals } from "../src/lib/api/query-keys";
import type { AdminDashboard, AdminSettings } from "../src/lib/api/types";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const dashboard: AdminDashboard = {
  server: { name: "客厅 Lux", version: "0.2.7", commit: "abc1234", schemaVersion: 37 },
  stats: { movieCount: 42, seriesCount: 7, userCount: 3 },
  health: {
    status: "ok",
    schemaVersion: 37,
    runtime: { seconds: 90_061 },
    resources: {
      cpu: { available: true, source: "cgroup", usageCores: 0.75, capacityCores: 2, usagePercent: 37.5, limitCores: 2 },
      memory: { available: true, source: "cgroup", usedBytes: 1_073_741_824, limitBytes: 4_294_967_296, hostTotalBytes: 17_179_869_184, usagePercent: 25 },
      mediaStorage: { available: true, source: "container-filesystem", path: "/media", totalBytes: 107_374_182_400, usedBytes: 10_737_418_240, availableBytes: 96_636_764_160, usagePercent: 10 },
    },
    database: { status: "ok", backend: "SQLITE", journalMode: "wal", writable: true },
    config: { available: true, writable: true },
    ffprobe: { available: true },
    jobs: { scanRunning: 1, scanFailed: 0, metadataReidentifyRunning: 0 },
    libraries: [{ id: "library-1", name: "电影库", isEnabled: true, rootCount: 1, availableRootCount: 1, writableRootCount: 1 }],
  },
  nowPlaying: [{
    id: "playback-1",
    userId: "user-1",
    userName: "pdz",
    itemId: "item-1",
    title: "爱情情节顶红",
    seriesId: "series-1",
    seriesTitle: "九门",
    itemType: "EPISODE",
    productionYear: 2025,
    parentIndexNumber: 1,
    indexNumber: 9,
    posterAvailable: true,
    positionTicks: 1800000000,
    durationTicks: 54000000000,
    state: "PLAYING",
    isPaused: false,
    lastEventAt: 1_700_000_000,
    client: "VidHub",
    clientVersion: "3.0.2",
    deviceId: "iphone",
    deviceName: "iPhone",
    deviceType: "Phone",
    remoteIp: "192.0.2.10",
    playSessionId: "session-1",
    playMethod: "DirectPlay",
    source: {
      id: "source-1",
      qualityLabel: "4K HEVC",
      container: "MKV",
      bitrate: 4000000,
      video: { codec: "HEVC", title: "4K HDR" },
      audio: { codec: "AAC", language: "zh-CN", title: "立体声" },
    },
  }],
  activity: [
    { id: "activity-login", userName: "admin", eventType: "AUTH_LOGIN", createdAt: 1_700_000_500 },
    { id: "activity-1", userName: "pdz", eventType: "PLAYBACK_STARTED", targetId: "item-1", metadata: { deviceName: "iPhone" }, createdAt: 1_700_000_000 },
    { id: "activity-2", userName: "n anzi", eventType: "PLAYBACK_PAUSED", targetId: "item-2", createdAt: 1_699_999_000 },
    { id: "activity-3", userName: "n anzi", eventType: "PLAYBACK_STOPPED", targetId: "item-3", createdAt: 1_699_998_000 },
    { id: "activity-4", userName: "viewer 4", eventType: "PLAYBACK_STARTED", targetId: "item-4", createdAt: 1_699_997_000 },
    { id: "activity-5", userName: "viewer 5", eventType: "PLAYBACK_STARTED", targetId: "item-5", createdAt: 1_699_996_000 },
    { id: "activity-6", userName: "viewer 6", eventType: "PLAYBACK_STARTED", targetId: "item-6", createdAt: 1_699_995_000 },
    { id: "activity-7", userName: "viewer 7", eventType: "PLAYBACK_STARTED", targetId: "item-7", createdAt: 1_699_994_000 },
    { id: "activity-8", userName: "viewer 8", eventType: "PLAYBACK_STARTED", targetId: "item-8", createdAt: 1_699_993_000 },
    { id: "activity-9", userName: "viewer 9", eventType: "PLAYBACK_STARTED", targetId: "item-9", createdAt: 1_699_992_000 },
    { id: "activity-10", userName: "viewer 10", eventType: "PLAYBACK_STARTED", targetId: "item-10", createdAt: 1_699_991_000 },
    { id: "activity-11", userName: "viewer 11", eventType: "PLAYBACK_STARTED", targetId: "item-11", createdAt: 1_699_990_000 },
    { id: "activity-12", userName: "viewer 12", eventType: "PLAYBACK_STARTED", targetId: "item-12", createdAt: 1_699_989_000 },
  ],
};

const settings: AdminSettings = {
  serverName: "客厅 Lux",
  resumePlayedPercent: 90,
  resumeMinTicks: 1_200_000_000,
  mediaStrategy: {
    metadataLanguage: "zh-CN",
    imageLanguage: "zh-CN",
    region: "CN",
    scraperId: null,
    applyScope: "NEW_CONTENT",
    images: { poster: true, artwork: false, banner: false, logo: true, thumbnail: true, thumbnailScrapingMode: "SCRAPER_FIRST", disc: false, wallpaper: false, writeToMetadata: false, maxBackdropCount: 1 },
    subtitles: { autoDownload: false, languages: ["zh-CN"], forcedOnly: false, hearingImpaired: false },
  },
};

describe("AdminDashboardPage", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    document.title = "Lux";
    vi.restoreAllMocks();
  });

  it("renders server identity, rich playback cards, and account activity", async () => {
    const load = vi.spyOn(api, "adminDashboard").mockResolvedValue(dashboard);
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({ ...settings, serverName: "书房 Lux" });
    vi.spyOn(api, "adminHealth").mockResolvedValue(dashboard.health);
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-overview-server-name")?.textContent).toBe("客厅 Lux"));
    });
    expect(document.title).toBe("客厅 Lux - Lux");
    expect(queryClient.getQueryCache().find({ queryKey: queryKeys.adminDashboard })?.options.refetchInterval)
      .toBe(queryRefreshIntervals.liveDashboard);
    expect(load).toHaveBeenCalledOnce();
    expect(container.textContent).toContain("v0.2.7");
    const overview = container.querySelector(".lux-admin-overview-card");
    expect(overview).not.toBeNull();
    expect(overview?.querySelector(".lux-admin-overview-status")?.textContent).toContain("在线");
    expect(overview?.querySelector('[data-overview-value="版本"] strong')?.textContent).toBe("v0.2.7");
    expect(overview?.querySelector('[data-overview-value="运行时长"] strong')?.textContent).toBe("1天 1时 1分 1秒");
    expect(overview?.querySelector('[data-overview-value="版本"]')?.textContent).toBe("版本：v0.2.7");
    expect(overview?.querySelector('[data-overview-value="运行时长"]')?.textContent).toBe("运行时长：1天 1时 1分 1秒");
    expect(overview?.querySelector(".lux-bento-hero-runtime[data-overview-value=\"运行时长\"]")).not.toBeNull();
    expect(overview?.querySelector(".lux-bento-hero-icon")).toBeNull();
    expect(overview?.querySelector(".lux-bento-hero-footer")).toBeNull();
    expect(overview?.querySelectorAll(".lux-admin-overview-metric-value")).toHaveLength(7);
    expect(overview?.querySelectorAll(".lux-admin-overview-metric-icon")).toHaveLength(0);
    expect([...overview?.querySelectorAll(".lux-admin-overview-metric-value") ?? []].map((value) => value.textContent)).toEqual(["49", "1", "25.0%", "3", "0.8 / 2.0 核", "1.0 GiB / 4.0 GiB", "10.0 GiB / 100.0 GiB"]);
    expect(overview?.querySelector(".lux-bento-version strong")?.textContent).toBe("v0.2.7");
    expect(overview?.querySelectorAll(".lux-kpi-card")).toHaveLength(4);
    expect(overview?.querySelectorAll(".lux-bento-icon-tile")).toHaveLength(3);
    expect(overview?.querySelector(".lux-bento-icon-tile.is-storage")).not.toBeNull();
    expect(overview?.textContent).toContain("电影 42 · 剧集 7");
    expect(overview?.textContent).not.toContain("元数据已就绪");
    expect(overview?.textContent).not.toContain("进入媒体库");
    const resourceGroup = overview?.querySelector(".lux-admin-server-group");
    expect(resourceGroup).not.toBeNull();
    expect([...resourceGroup?.querySelectorAll(".lux-inset-meter-title") ?? []].map((title) => title.textContent))
      .toEqual(["CPU 占用", "内存占用", "存储空间"]);
    expect(resourceGroup?.querySelectorAll('[role="progressbar"]').length).toBeGreaterThan(0);
    expect(overview?.querySelector(".lux-bento-card-cpu, .lux-bento-card-mem, .lux-bento-card-storage")).toBeNull();
    expect(overview?.textContent).not.toContain("个配置账户");
    expect(overview?.textContent).not.toContain("总核心");
    expect(overview?.textContent).not.toContain("常驻内存");
    expect(overview?.textContent).not.toContain("剩余");
    expect(overview?.querySelector(".lux-admin-overview-device")).toBeNull();
    expect(overview?.querySelectorAll(".lux-admin-overview-info-icon")).toHaveLength(0);
    expect(overview?.textContent).toContain("存储空间");
    expect(container.querySelector(".lux-admin-dashboard-grid")).toBeNull();
    expect(container.textContent).not.toContain("运行状态");
    expect(container.textContent).not.toContain("管理入口");
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(container.querySelector(".lux-admin-stat-grid")).toBeNull();
    expect(container.querySelectorAll(".lux-admin-stat")).toHaveLength(0);
    expect(container.textContent).toContain("爱情情节顶红");
    const playbackRow = container.querySelector(".lux-now-playing-row");
    expect(playbackRow?.querySelector(".lux-now-playing-title")?.textContent).toBe("九门");
    expect(playbackRow?.querySelector(".lux-now-playing-title")?.getAttribute("href")).toBe("/items/series-1");
    expect(playbackRow?.querySelector(".lux-now-playing-sub-inline")?.textContent).toBe("S01E09 · 爱情情节顶红");
    const progressChildren = [...(playbackRow?.querySelector(".lux-now-playing-progress-row")?.children ?? [])];
    expect(progressChildren.map((el) => el.className)).toEqual([
      "lux-now-playing-time",
      "lux-now-playing-progress",
      "lux-now-playing-percent",
    ]);
    expect(container.textContent).toContain("pdz");
    expect(container.textContent).toContain("iPhone");
    expect(container.textContent).toContain("VidHub v3.0.2");
    expect(container.textContent).toContain("直连播放");
    expect(container.textContent).toContain("4K HEVC (MKV · 4.0 Mbps)");
    expect(container.textContent).toContain("视频 HEVC (4K HDR)");
    expect(container.textContent).toContain("音频 AAC · zh-CN (立体声)");
    expect(container.textContent).toContain("192.0.2.10");
    expect(container.textContent).not.toContain("NOW PLAYING");
    expect(container.textContent).not.toContain("IP 地址");
    expect(container.textContent).not.toContain("IP 归属地");
    expect(container.querySelector(".lux-now-playing-kicker")).toBeNull();
    expect(container.querySelector('[aria-label="IP 地址"]')?.textContent).toContain("192.0.2.10");
    expect(container.textContent).toContain("开始播放");
    expect(container.textContent).toContain("暂停播放");
    expect(container.textContent).toContain("停止播放");
    expect(container.textContent).toContain("最近 10 条");
    expect(container.textContent).not.toContain("登录");
    expect(container.textContent).not.toContain("viewer 11");
    expect(container.querySelectorAll(".lux-admin-activity-row")).toHaveLength(10);

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="编辑服务器名称"]')?.click();
      await vi.waitFor(() => expect(container.querySelector('[role="dialog"]')).not.toBeNull());
    });
    const input = container.querySelector<HTMLInputElement>("input[name='serverName']");
    expect(input?.value).toBe("客厅 Lux");
    await act(async () => {
      if (!input) throw new Error("server name input missing");
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "书房 Lux");
      input.dispatchEvent(new Event("input", { bubbles: true }));
      input.dispatchEvent(new Event("change", { bubbles: true }));
      container.querySelector<HTMLButtonElement>(".lux-server-name-dialog-save")?.click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith({ serverName: "书房 Lux" }));
    });
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(container.querySelector(".lux-admin-overview-server-name")?.textContent).toBe("书房 Lux");
  });

  it("shows unavailable when container resource metrics cannot be read", async () => {
    const unavailableDashboard: AdminDashboard = {
      ...dashboard,
      health: {
        ...dashboard.health,
        resources: {
          cpu: { available: false, source: "cgroup", usageCores: null, capacityCores: null, usagePercent: null, limitCores: null },
          memory: { available: false, source: "cgroup", usedBytes: null, limitBytes: null, hostTotalBytes: null, usagePercent: null },
          mediaStorage: { available: false, source: "container-filesystem", path: "/media", totalBytes: null, usedBytes: null, availableBytes: null, usagePercent: null },
        },
      },
    };
    vi.spyOn(api, "adminDashboard").mockResolvedValue(unavailableDashboard);
    vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-overview-card")).not.toBeNull());
    });
    const values = [...container.querySelectorAll(".lux-admin-overview-metric-value")].map((value) => value.textContent);
    expect(values.slice(4)).toEqual(["不可用", "不可用", "不可用"]);
  });

  it("formats CPU against available cores and keeps unlimited memory concise", async () => {
    const unlimitedDashboard: AdminDashboard = {
      ...dashboard,
      health: {
        ...dashboard.health,
        resources: {
          ...dashboard.health.resources,
          cpu: { available: true, source: "cgroup", usageCores: 1.8, capacityCores: 8, usagePercent: 22.5, limitCores: null },
          memory: { available: true, source: "cgroup", usedBytes: 1_073_741_824, limitBytes: null, hostTotalBytes: 17_179_869_184, usagePercent: null },
        },
      },
    };
    vi.spyOn(api, "adminDashboard").mockResolvedValue(unlimitedDashboard);
    vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-overview-card")).not.toBeNull());
    });
    const values = [...container.querySelectorAll(".lux-admin-overview-metric-value")].map((value) => value.textContent);
    expect(values.slice(4)).toEqual(["1.8 / 8.0 核", "1.0 GiB / 16.0 GiB", "10.0 GiB / 100.0 GiB"]);
    const memoryBar = container.querySelector('[aria-label="内存使用率"]');
    expect(memoryBar?.getAttribute("aria-valuenow")).toBe("6.25");
    expect(container.textContent).not.toContain("容器可见容量");
    expect(container.textContent).not.toContain("未设置容器上限");
  });

  it("shows used memory only when neither a limit nor the host total is known", async () => {
    const noTotalDashboard: AdminDashboard = {
      ...dashboard,
      health: {
        ...dashboard.health,
        resources: {
          ...dashboard.health.resources,
          memory: { available: true, source: "cgroup", usedBytes: 1_073_741_824, limitBytes: null, hostTotalBytes: null, usagePercent: null },
        },
      },
    };
    vi.spyOn(api, "adminDashboard").mockResolvedValue(noTotalDashboard);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-overview-card")).not.toBeNull());
    });
    const values = [...container.querySelectorAll(".lux-admin-overview-metric-value")].map((value) => value.textContent);
    expect(values[5]).toBe("1.0 GiB");
    expect(container.querySelector('[aria-label="内存使用率"]')).toBeNull();
  });

  it("does not expose database implementation details on the dashboard", async () => {
    const postgresDashboard: AdminDashboard = {
      ...dashboard,
      health: {
        ...dashboard.health,
        database: { status: "ok", backend: "POSTGRESQL", journalMode: "", writable: true },
      },
    };
    vi.spyOn(api, "adminDashboard").mockResolvedValue(postgresDashboard);
    vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-overview-card")).not.toBeNull());
    });
    expect(container.querySelector(".lux-admin-meta-row")).toBeNull();
    expect(container.textContent).not.toContain("POSTGRESQL");
    expect(container.textContent).not.toContain("SQLite");
  });

  it("shows a movie kind once instead of repeating it across card metadata", async () => {
    const movieDashboard: AdminDashboard = {
      ...dashboard,
      nowPlaying: [{
        ...dashboard.nowPlaying[0],
        id: "playback-movie",
        title: "一毛",
        originalTitle: null,
        seriesId: null,
        seriesTitle: null,
        itemType: "MOVIE",
        productionYear: 2019,
        parentIndexNumber: null,
        indexNumber: null,
      }],
    };
    vi.spyOn(api, "adminDashboard").mockResolvedValue(movieDashboard);
    vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings);
    vi.spyOn(api, "adminHealth").mockResolvedValue(movieDashboard.health);
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("一毛"));
    });

    const movieCard = container.querySelector(".lux-now-playing-row");
    expect(movieCard?.querySelector(".lux-now-playing-title")?.textContent).toBe("一毛");
    expect(movieCard?.querySelector(".lux-now-playing-sub-inline")?.textContent).toBe("2019");
  });

  it("renders server rename failure only inside the dialog and clears stale error on close/reopen", async () => {
    vi.spyOn(api, "adminDashboard").mockResolvedValue(dashboard);
    vi.spyOn(api, "updateAdminSettings").mockRejectedValueOnce(new Error("服务器名称重复"));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-overview-server-name")?.textContent).toBe("客厅 Lux"));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="编辑服务器名称"]')?.click();
    });
    const input = container.querySelector<HTMLInputElement>("input[name='serverName']")!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "冲突名称");
      input.dispatchEvent(new Event("input", { bubbles: true }));
      container.querySelector<HTMLButtonElement>(".lux-server-name-dialog-save")?.click();
      await vi.waitFor(() => expect(container.textContent).toContain("服务器名称重复"));
    });

    // Error appears exactly once inside the dialog, never duplicated outside
    expect(container.querySelector(".lux-dashboard-inline-error")).toBeNull();
    const dialogErrors = container.querySelectorAll('[role="dialog"] [role="alert"]');
    expect(dialogErrors).toHaveLength(1);
    expect(dialogErrors[0]?.textContent).toBe("服务器名称重复");

    // Closing and reopening clears the stale error
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="关闭服务器名称编辑"]')?.click();
    });
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(container.textContent).not.toContain("服务器名称重复");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="编辑服务器名称"]')?.click();
    });
    expect(container.querySelector('[role="dialog"] [role="alert"]')).toBeNull();
  });

  it("renders Hexgate cloud & pipeline summary as interactive Apple Inset Grouped rows", async () => {
    vi.spyOn(api, "adminDashboard").mockResolvedValue(dashboard);
    vi.spyOn(globalThis, "fetch").mockResolvedValue({
      ok: true,
      json: async () => ({
        accounts: { online: 2, total: 3 },
        subscriptions: { active: 5, total: 8 },
        strm: { tasks: 4, running: true },
        stats: { added_last_7_days: 19 },
      }),
    } as Response);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminDashboardPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-pipeline-group")).not.toBeNull());
    });

    const pipelineGroup = container.querySelector(".lux-admin-pipeline-group")!;
    expect(pipelineGroup.querySelectorAll(".lux-kpi-card")).toHaveLength(0);
    const rows = [...pipelineGroup.querySelectorAll<HTMLAnchorElement>("a.lux-inset-row.lux-inset-nav-row")];
    expect(rows.map((row) => row.getAttribute("href"))).toEqual([
      "/admin/cloud?tab=115",
      "/admin/discover",
      "/admin/cloud?tab=strm",
      "/admin/libraries",
    ]);
    expect(pipelineGroup.textContent).toContain("2 / 3");
    expect(pipelineGroup.textContent).toContain("5 项活跃");
    expect(pipelineGroup.textContent).toContain("同步中");
    expect(pipelineGroup.textContent).toContain("+19");
  });
});
