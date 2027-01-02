// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter } from "react-router-dom";
import { AdminLibrariesPage } from "../src/features/admin/AdminLibrariesPage";
import { resolveMetadataWriteTarget } from "../src/features/admin/libraries/GlobalStrategyPanel";
import { api } from "../src/lib/api/client";
import type { AdminLibraryDeletionJob, AdminPlugin, AdminSettings } from "../src/lib/api/types";
import { stylesheet as allStyles } from "./style-source.mjs";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const library = {
  id: "library-1",
  name: "01每日更新",
  kind: "MIXED",
  coverImageUrl: "/covers/daily-updates.jpg",
  itemCount: 12,
  isEnabled: true,
  realtimeWatchEnabled: true,
  realtimeMetadataAutoMatchEnabled: false,
  roots: [{
    id: "root-1",
    libraryId: "library-1",
    canonicalPath: "/media/strm/video/每日更新",
    displayPath: "/media/strm/video/每日更新",
    isAvailable: true,
    isWritable: true,
  }],
};

const acceptedDeletionJob: AdminLibraryDeletionJob = {
  id: "deletion-job-1",
  libraryId: library.id,
  libraryName: library.name,
  status: "PENDING",
  stage: "CANCELLING_SCANS",
  processedCount: 0,
  errorCode: null,
  createdAt: 1,
  updatedAt: 1,
  startedAt: null,
  finishedAt: null,
};

const configuredScraper: AdminPlugin = {
  id: "tmdb",
  name: "TMDb 元数据插件",
  description: "通过 TMDb 补全媒体元数据和图片。",
  category: "SCRAPER",
  version: "1.0.0",
  runtime: "builtin",
  capabilities: ["metadata.search", "metadata.get"],
  status: "READY",
  running: true,
  lastError: null,
  installed: true,
  enabled: true,
  configured: true,
  available: true,
  unavailableReason: null,
  configurable: true,
  configFields: [],
  configSource: "PLUGIN_DEFAULT",
};

const backupScraper: AdminPlugin = {
  ...configuredScraper,
  id: "org.lux.backup",
  name: "备用元数据插件",
};

const mediaProbePlugin: AdminPlugin = {
  id: "org.lux.strm-media-info",
  name: "strm媒体信息提取",
  description: "使用 ffprobe 提取 STRM 外部媒体的技术信息。",
  category: "MEDIA",
  version: "1.0.0",
  runtime: "process",
  capabilities: ["media.probe"],
  status: "READY",
  running: false,
  lastError: null,
  installed: true,
  enabled: true,
  configured: true,
  available: true,
  unavailableReason: null,
  configurable: false,
  configFields: [],
  configSource: "NONE",
};

const adminSettingsFixture: AdminSettings = {
  resumePlayedPercent: 90,
  resumeMinTicks: 1_200_000_000,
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
  },
};

describe("AdminLibrariesPage library cards", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [library] });
    vi.spyOn(api, "libraryOrder").mockResolvedValue({ libraryOrder: [library.id] });
    vi.spyOn(api, "adminPlugins").mockResolvedValue({ plugins: [configuredScraper] });
    vi.spyOn(api, "adminChapterSources").mockResolvedValue({ sources: [] });
    vi.spyOn(api, "adminLibraryDeletionJobs").mockResolvedValue({ jobs: [], page: 1, pageSize: 20, total: 0 });
    vi.spyOn(api, "adminSettings").mockResolvedValue(adminSettingsFixture);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  async function renderPage() {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AdminLibrariesPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  }

  it("shows library cards before auxiliary admin data finishes loading", async () => {
    vi.mocked(api.adminPlugins).mockReturnValueOnce(new Promise(() => {}));
    vi.mocked(api.adminChapterSources).mockReturnValueOnce(new Promise(() => {}));
    vi.mocked(api.adminSettings).mockReturnValueOnce(new Promise(() => {}));

    await renderPage();

    expect(container.querySelector(".lux-admin-library-grid")).toBeTruthy();
    expect(container.querySelector(".lux-admin-page-state")).toBeNull();
    expect(container.textContent).toContain("01每日更新");
  });

  it("waits for the saved library order before rendering cards", async () => {
    const seriesLibrary = { ...library, id: "library-2", name: "剧集库", kind: "SERIES" };
    let resolveOrder: ((value: { libraryOrder: string[] }) => void) | undefined;
    const pendingOrder = new Promise<{ libraryOrder: string[] }>((resolve) => {
      resolveOrder = resolve;
    });
    vi.mocked(api.adminLibraries).mockResolvedValueOnce({ libraries: [library, seriesLibrary] });
    vi.mocked(api.libraryOrder).mockReturnValueOnce(pendingOrder);

    await renderPage();

    expect(container.querySelector(".lux-admin-library-grid")).toBeNull();
    expect(container.textContent).toContain("正在读取已保存的媒体库顺序");

    await act(async () => {
      resolveOrder?.({ libraryOrder: [seriesLibrary.id, library.id] });
      await pendingOrder;
      await vi.waitFor(() => expect(
        [...container.querySelectorAll(".lux-admin-library-copy strong")].map((name) => name.textContent),
      ).toEqual(["剧集库", "01每日更新"]));
    });
  });

  it("surfaces a saved library order loading failure instead of using the API order", async () => {
    vi.mocked(api.libraryOrder).mockRejectedValueOnce(new Error("个人媒体库顺序加载失败"));

    await renderPage();

    expect(container.querySelector('[role="alert"]')?.textContent).toContain("个人媒体库顺序加载失败");
    expect(container.querySelector(".lux-admin-library-grid")).toBeNull();
  });

  it("creates a library with multiple folders selected from the same dialog", async () => {
    const createdLibrary = { ...library, id: "library-2", name: "电影库", roots: [] };
    const createLibrary = vi.spyOn(api, "createAdminLibrary").mockResolvedValue({ library: createdLibrary });
    const addRoot = vi.spyOn(api, "addAdminLibraryRoot").mockResolvedValue({
      root: {
        ...library.roots[0],
        id: "root-2",
        libraryId: "library-2",
        canonicalPath: "/media",
        displayPath: "/media",
      },
    });
    const fetchMock = vi.fn().mockResolvedValue(new Response(JSON.stringify({
      path: "/",
      parentPath: null,
      directories: [{ name: "media", path: "/media" }],
      page: 1,
      pageSize: 50,
      hasMore: false,
    }), { status: 200, headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetchMock);
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("新增媒体库"))
        ?.click();
    });

    const dialog = container.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain("文件夹");
    expect(dialog?.textContent).not.toContain("开启后，实时索引完成会为受影响的新资源提交元数据和图片补全任务。");
    expect(
      dialog?.querySelector<HTMLInputElement>("[aria-label='新媒体库新增/变化资源自动刮削']")?.checked,
    ).toBe(true);
    const nameInput = dialog?.querySelector<HTMLInputElement>("#new-library-name");
    const rootInput = dialog?.querySelector<HTMLInputElement>("[aria-label='新媒体库根路径']");
    expect(nameInput).toBeTruthy();
    expect(rootInput).toBeTruthy();

    await act(async () => {
      if (!nameInput) throw new Error("new library name input missing");
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "电影库");
      nameInput.dispatchEvent(new Event("input", { bubbles: true }));
      nameInput.dispatchEvent(new Event("change", { bubbles: true }));
      dialog?.querySelector<HTMLButtonElement>("[aria-label='浏览服务器目录']")?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>("[aria-label='选择目录 /media']")?.click();
    });
    const usePathButton = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((button) => button.textContent?.includes("使用此路径"));
    await act(async () => usePathButton?.click());

    expect(rootInput?.value).toBe("");
    expect(dialog?.textContent).toContain("/media");
    await act(async () => {
      if (!rootInput) throw new Error("new library root input missing");
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(rootInput, "/shows");
      rootInput.dispatchEvent(new Event("input", { bubbles: true }));
      rootInput.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(rootInput?.value).toBe("/shows");
    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.includes("创建媒体库"))
        ?.click();
      await vi.waitFor(() => expect(addRoot).toHaveBeenCalledTimes(2));
    });

    expect(createLibrary).toHaveBeenCalledWith({
      name: "电影库",
      kind: "MOVIE",
      scraperId: null,
      realtimeWatchEnabled: true,
      realtimeMetadataAutoMatchEnabled: true,
    });
    expect(createLibrary.mock.invocationCallOrder[0]).toBeLessThan(addRoot.mock.invocationCallOrder[0]);
    expect(addRoot).toHaveBeenNthCalledWith(1, "library-2", "/media");
    expect(addRoot).toHaveBeenNthCalledWith(2, "library-2", "/shows");
    expect(container.querySelector("#new-library-title")).toBeNull();
  });

  it("creates a HomeVideos library without scraper controls and submits an empty scraper config", async () => {
    const createLibrary = vi.spyOn(api, "createAdminLibrary").mockResolvedValue({
      library: { ...library, id: "library-homevideos", name: "其他视频", kind: "HOMEVIDEOS", roots: [] },
    });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("新增媒体库"))
        ?.click();
    });

    const dialog = container.querySelector('[role="dialog"]');
    const kind = dialog?.querySelector<HTMLButtonElement>("[aria-label='媒体库类型']");
    await act(async () => kind?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[data-value='HOMEVIDEOS']")?.click());

    expect(dialog?.querySelector(".lux-admin-scraper-list-field")).toBeNull();
    expect(dialog?.querySelector("[aria-label='新媒体库新增/变化资源自动刮削']")).toBeNull();
    const nameInput = dialog?.querySelector<HTMLInputElement>("#new-library-name");
    await act(async () => {
      if (!nameInput) throw new Error("new library name input missing");
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "其他视频");
      nameInput.dispatchEvent(new Event("input", { bubbles: true }));
      nameInput.dispatchEvent(new Event("change", { bubbles: true }));
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.includes("创建媒体库"))
        ?.click();
      await vi.waitFor(() => expect(createLibrary).toHaveBeenCalled());
    });

    expect(createLibrary).toHaveBeenCalledWith({
      name: "其他视频",
      kind: "HOMEVIDEOS",
      scrapers: [],
      realtimeWatchEnabled: true,
      realtimeMetadataAutoMatchEnabled: false,
    });
  });

  it("keeps only the directory picker beside the new root path input", async () => {
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("新增媒体库"))
        ?.click();
    });

    const dialog = container.querySelector('[role="dialog"]');
    const rootForm = dialog?.querySelector<HTMLDivElement>(".lux-library-root-form");
    const rootInput = rootForm?.querySelector<HTMLInputElement>("[aria-label='新媒体库根路径']");
    const browseButton = rootForm?.querySelector<HTMLButtonElement>("[aria-label='浏览服务器目录']");

    expect(rootForm).toBeTruthy();
    expect(rootInput).toBeTruthy();
    expect(browseButton).toBeTruthy();
    expect(rootForm?.querySelector("[aria-label='添加新媒体库路径']")).toBeNull();
    expect(rootInput?.parentElement).toBe(rootForm);
    expect(browseButton?.parentElement).toBe(rootForm);
    const stylesheet = allStyles;
    expect(stylesheet).toContain(".lux-library-root-form { display: grid; grid-template-columns: minmax(0, 1fr) 40px; gap: 8px; margin-top: 14px; }");
  });

  it("keeps the create dialog form scrollable when the directory picker is open", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify({
      path: "/",
      parentPath: null,
      directories: [{ name: "media", path: "/media" }],
      page: 1,
      pageSize: 50,
      hasMore: false,
    }), { status: 200, headers: { "content-type": "application/json" } })));
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("新增媒体库"))
        ?.click();
    });
    const dialog = container.querySelector('[role="dialog"]');
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>("[aria-label='浏览服务器目录']")?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const form = container.querySelector<HTMLFormElement>(".lux-library-create-dialog form");
    expect(form).toBeTruthy();
    const stylesheet = allStyles;
    expect(stylesheet).toContain(".lux-library-create-dialog > .lux-library-dialog-form { min-height: 0; overflow-y: auto; }");
  });

  it("does not leave a retryable create form when folder addition is not completed", async () => {
    const createdLibrary = { ...library, id: "library-2", name: "电影库", roots: [] };
    const createLibrary = vi.spyOn(api, "createAdminLibrary").mockResolvedValue({ library: createdLibrary });
    const addRoot = vi.spyOn(api, "addAdminLibraryRoot").mockRejectedValue(new Error("路径不可用"));
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("新增媒体库"))
        ?.click();
    });
    const dialog = container.querySelector('[role="dialog"]');
    const nameInput = dialog?.querySelector<HTMLInputElement>("#new-library-name");
    const rootInput = dialog?.querySelector<HTMLInputElement>("[aria-label='新媒体库根路径']");
    await act(async () => {
      if (!nameInput || !rootInput) throw new Error("new library inputs missing");
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "电影库");
      nameInput.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(rootInput, "/media");
      rootInput.dispatchEvent(new Event("input", { bubbles: true }));
      dialog?.querySelector<HTMLButtonElement>("button[type='submit']")?.click();
      await vi.waitFor(() => expect(addRoot).toHaveBeenCalledWith("library-2", "/media"));
    });

    expect(createLibrary).toHaveBeenCalledOnce();
    expect(container.querySelector("#new-library-title")).toBeNull();
    expect(container.textContent).toContain("媒体库已创建");
    expect(container.textContent).toContain("路径不可用");
  });

  it("renders a library card with its cover, type, and root path", async () => {
    await renderPage();

    expect(container.querySelector(".lux-admin-library-grid")).toBeTruthy();
    expect(container.querySelector(".lux-admin-library-cover")?.getAttribute("src")).toBe("/covers/daily-updates.jpg");
    expect(container.textContent).toContain("01每日更新");
    expect(container.textContent).toContain("混合内容");
    expect(container.textContent).toContain("/media/strm/video/每日更新");
  });

  it("labels HomeVideos libraries as 其他视频", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({ libraries: [{ ...library, kind: "HOMEVIDEOS" }] });

    await renderPage();

    expect(container.querySelector(".lux-admin-library-copy")?.textContent).toContain("其他视频");
  });

  it("opens the edit dialog when the library cover is clicked", async () => {
    await renderPage();

    const coverButton = container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']");
    expect(coverButton).toBeTruthy();

    await act(async () => coverButton?.click());

    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(document.querySelector('[role="dialog"]')?.textContent).toContain("01每日更新");
    expect(document.querySelector<HTMLInputElement>('[aria-label="01每日更新 媒体库名称"]')?.value).toBe("01每日更新");
  });

  it("renders library cards in the current account's saved order", async () => {
    const seriesLibrary = { ...library, id: "library-2", name: "剧集库", kind: "SERIES" };
    vi.mocked(api.adminLibraries).mockResolvedValueOnce({ libraries: [library, seriesLibrary] });
    vi.mocked(api.libraryOrder).mockResolvedValueOnce({ libraryOrder: [seriesLibrary.id, library.id] });

    await renderPage();

    expect([...container.querySelectorAll(".lux-admin-library-copy strong")].map((name) => name.textContent))
      .toEqual(["剧集库", "01每日更新"]);
  });

  it("summarizes multiple library roots on the card", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValueOnce({
      libraries: [{
        ...library,
        roots: [
          ...library.roots,
          { ...library.roots[0], id: "root-2", displayPath: "/media/strm/video/电影" },
          { ...library.roots[0], id: "root-3", displayPath: "/media/strm/video/剧集" },
        ],
      }],
    });

    await renderPage();

    expect(container.textContent).toContain("3个文件夹");
    expect(container.textContent).not.toContain("/media/strm/video/每日更新");
  });

  it("opens the library actions menu in a document.body portal from the card overflow button", async () => {
    await renderPage();

    const menuButton = container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']");
    expect(menuButton).toBeTruthy();

    await act(async () => menuButton?.click());

    expect(container.querySelector('[role="menu"]')).toBeNull();
    const menu = document.body.querySelector<HTMLElement>('[role="menu"]');
    expect(menu?.classList.contains("lux-library-action-menu")).toBe(true);
    expect(menu?.classList.contains("is-context")).toBe(true);
    expect(menu?.textContent).toContain("编辑");
    expect(menu?.textContent).toContain("扫描媒体库文件");
  });

  it("clamps a left-column card menu inside the viewport, flips near the bottom, and dismisses cleanly", async () => {
    const originalInnerWidth = window.innerWidth;
    const originalInnerHeight = window.innerHeight;
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 900 });
    Object.defineProperty(window, "innerHeight", { configurable: true, value: 700 });

    let triggerRect = { left: 136, right: 168, top: 200, bottom: 232, width: 32, height: 32 };
    const origRect = HTMLElement.prototype.getBoundingClientRect;
    const rectSpy = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.classList.contains("lux-admin-library-overflow")) {
        return { ...triggerRect, x: triggerRect.left, y: triggerRect.top, toJSON: () => ({}) } as DOMRect;
      }
      if (this.classList.contains("lux-library-action-menu")) {
        return { left: 0, right: 226, top: 0, bottom: 320, width: 226, height: 320, x: 0, y: 0, toJSON: () => ({}) } as DOMRect;
      }
      return origRect.call(this);
    });

    try {
      await renderPage();

      const menuButton = container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']");
      expect(menuButton).toBeTruthy();

      await act(async () => menuButton?.click());

      // trigger.right (168) - menu.width (226) = -58 -> clamped to 12px from left viewport edge.
      const menu = document.body.querySelector<HTMLElement>('[role="menu"]');
      expect(menu?.style.getPropertyValue("--lux-menu-left")).toBe("12px");
      expect(menu?.style.getPropertyValue("--lux-menu-top")).toBe("240px");

      // Moving trigger near bottom edge flips the menu above the trigger on scroll.
      triggerRect = { left: 560, right: 592, top: 620, bottom: 652, width: 32, height: 32 };
      await act(async () => {
        window.dispatchEvent(new Event("scroll"));
      });
      expect(menu?.style.getPropertyValue("--lux-menu-left")).toBe("366px");
      expect(menu?.style.getPropertyValue("--lux-menu-top")).toBe("292px");

      // Escape closes the portaled menu and restores focus to the trigger.
      await act(async () => {
        document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
      });
      expect(document.body.querySelector('[role="menu"]')).toBeNull();
      expect(document.activeElement).toBe(menuButton);

      // Re-open and verify outside pointerdown dismisses while inside menu does not.
      await act(async () => menuButton?.click());
      const reopened = document.body.querySelector<HTMLElement>('[role="menu"]');
      expect(reopened).toBeTruthy();
      await act(async () => {
        reopened?.dispatchEvent(new Event("pointerdown", { bubbles: true }));
      });
      expect(document.body.querySelector('[role="menu"]')).toBeTruthy();
      await act(async () => {
        document.body.dispatchEvent(new Event("pointerdown", { bubbles: true }));
      });
      expect(document.body.querySelector('[role="menu"]')).toBeNull();
    } finally {
      rectSpy.mockRestore();
      Object.defineProperty(window, "innerWidth", { configurable: true, value: originalInnerWidth });
      Object.defineProperty(window, "innerHeight", { configurable: true, value: originalInnerHeight });
    }
  });

  it("opens a Lux-styled delete confirmation and lets the admin cancel", async () => {
    const deleteLibrary = vi.spyOn(api, "deleteAdminLibrary").mockResolvedValue(undefined);
    const nativeConfirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    const removeAction = [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.includes("移除"));
    await act(async () => removeAction?.click());

    expect(container.querySelector('[role="alertdialog"]')).toBeNull();
    const dialog = document.querySelector('[role="alertdialog"]');
    expect(nativeConfirm).not.toHaveBeenCalled();
    expect(dialog?.classList.contains("lux-library-delete-dialog")).toBe(true);
    expect(dialog?.textContent).toContain("确定删除媒体库“01每日更新”？");

    await act(async () => document.querySelector<HTMLButtonElement>("[data-action='delete-cancel']")?.click());

    expect(document.querySelector('[role="alertdialog"]')).toBeNull();
    expect(deleteLibrary).not.toHaveBeenCalled();
  });

  it("shows why a library could not be deleted", async () => {
    const deleteLibrary = vi.spyOn(api, "deleteAdminLibrary").mockRejectedValue(new Error("媒体库仍有扫描任务运行"));
    const nativeConfirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    const removeAction = [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.includes("移除"));
    expect(removeAction).toBeTruthy();

    await act(async () => {
      removeAction?.click();
    });
    await act(async () => {
      document.querySelector<HTMLButtonElement>("[data-action='delete-confirm']")?.click();
      await vi.waitFor(() => expect(deleteLibrary).toHaveBeenCalledWith("library-1"));
    });

    expect(document.querySelector('[role="alertdialog"] [role="alert"]')?.textContent).toContain("媒体库仍有扫描任务运行");
    expect(nativeConfirm).not.toHaveBeenCalled();
    expect(container.textContent).toContain("01每日更新");
  });

  it("removes a library card after the deletion job is accepted", async () => {
    let listedLibraries = [library];
    vi.mocked(api.adminLibraries).mockImplementation(async () => ({ libraries: listedLibraries }));
    const deleteLibrary = vi.spyOn(api, "deleteAdminLibrary").mockImplementation(async (libraryId) => {
      listedLibraries = listedLibraries.filter((item) => item.id !== libraryId);
      return {
        job: {
          id: "deletion-job-1",
          libraryId,
          libraryName: library.name,
          status: "PENDING",
          stage: "QUEUED",
          processedCount: 0,
          createdAt: 1,
          updatedAt: 1,
        },
      };
    });
    const nativeConfirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    const removeAction = [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.includes("移除"));
    await act(async () => removeAction?.click());
    await act(async () => {
      document.querySelector<HTMLButtonElement>("[data-action='delete-confirm']")?.click();
      await vi.waitFor(() => expect(deleteLibrary).toHaveBeenCalledWith("library-1"));
    });

    expect(container.querySelector(".lux-admin-library-card")).toBeNull();
    expect(nativeConfirm).not.toHaveBeenCalled();
    expect(container.textContent).toContain("还没有媒体库");
    expect(container.textContent).toContain("正在后台清理");
  });

  it("shows unfinished deletion jobs with retry on the library page", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({ libraries: [] });
    const job: AdminLibraryDeletionJob = {
      id: "deletion-failed",
      libraryId: "library-2",
      libraryName: "02纪录片",
      status: "FAILED",
      stage: "CANCELLING_SCANS",
      processedCount: 1280,
      errorCode: "SERVER_SHUTDOWN",
      createdAt: 1_700_000_000,
      updatedAt: 1_700_000_060,
      startedAt: 1_700_000_010,
      finishedAt: 1_700_000_060,
    };
    const deletionJobs = vi.mocked(api.adminLibraryDeletionJobs).mockResolvedValue({ jobs: [job], page: 1, pageSize: 20, total: 1 });
    const retry = vi.spyOn(api, "retryAdminLibraryDeletion").mockResolvedValue({ job: { ...job, status: "PENDING", errorCode: null, finishedAt: null } });
    await renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("02纪录片"));
    });
    expect(deletionJobs).toHaveBeenCalledWith("OPEN", 1);
    expect(container.textContent).toContain("正在删除的媒体库");
    expect(container.textContent).toContain("服务重启后任务已暂停，可重试继续清理。");
    expect(container.textContent).toContain("已处理 1,280 条记录");

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="重试删除媒体库“02纪录片”"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(retry).toHaveBeenCalledWith("deletion-failed"));
    });
  });

  const refreshActionLabels = ["补全缺失元数据", "全量刷新元数据"];

  function metadataRefreshMenuActions() {
    return [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .filter((button) => refreshActionLabels.includes(button.textContent?.trim() ?? ""));
  }

  async function openLibraryMenuAndStartRefresh(expectedLabel: string) {
    const refresh = vi.spyOn(api, "startLibraryMetadataRefresh").mockResolvedValue({
      totalCount: 1,
      mode: "FILL_MISSING",
      job: { id: "job-1", status: "QUEUED", mode: "FILL_MISSING", totalCount: 1, processedCount: 0, createdAt: 0 },
    });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    const actions = metadataRefreshMenuActions();
    expect(actions).toHaveLength(1);
    const refreshAction = actions[0];
    expect(refreshAction.textContent?.trim()).toBe(expectedLabel);
    expect(refreshAction.disabled).toBe(false);

    await act(async () => {
      refreshAction.click();
      await Promise.resolve();
    });
    return refresh;
  }

  async function globalMediaStrategy() {
    return (await api.adminSettings()).mediaStrategy;
  }

  it("labels the library refresh action 补全缺失元数据 and fills missing by default", async () => {
    const refresh = await openLibraryMenuAndStartRefresh("补全缺失元数据");

    expect(refresh).toHaveBeenCalledWith("library-1", "FILL_MISSING");
  });

  it("labels the library refresh action 全量刷新元数据 when the library strategy is a full refresh", async () => {
    const strategy = await globalMediaStrategy();
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{ ...library, mediaStrategy: { ...strategy, metadataRefreshMode: "FULL_REFRESH" } }],
    });

    const refresh = await openLibraryMenuAndStartRefresh("全量刷新元数据");

    expect(refresh).toHaveBeenCalledWith("library-1", "FULL_REFRESH");
  });

  it("follows the global strategy when the library has no override", async () => {
    const strategy = await globalMediaStrategy();
    vi.mocked(api.adminSettings).mockResolvedValue({
      resumePlayedPercent: 90,
      resumeMinTicks: 1_200_000_000,
      mediaStrategy: { ...strategy, metadataRefreshMode: "FULL_REFRESH" },
    });

    const refresh = await openLibraryMenuAndStartRefresh("全量刷新元数据");

    expect(refresh).toHaveBeenCalledWith("library-1", "FULL_REFRESH");
  });

  it("lets a fill-missing library override a full-refresh global strategy", async () => {
    const strategy = await globalMediaStrategy();
    vi.mocked(api.adminSettings).mockResolvedValue({
      resumePlayedPercent: 90,
      resumeMinTicks: 1_200_000_000,
      mediaStrategy: { ...strategy, metadataRefreshMode: "FULL_REFRESH" },
    });
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{ ...library, mediaStrategy: { ...strategy, metadataRefreshMode: "FILL_MISSING" } }],
    });

    const refresh = await openLibraryMenuAndStartRefresh("补全缺失元数据");

    expect(refresh).toHaveBeenCalledWith("library-1", "FILL_MISSING");
  });

  it("opens the edit dialog from the library actions menu", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    const editAction = [...document.querySelectorAll<HTMLButtonElement>('[role="menu"] button')]
      .find((button) => button.textContent?.includes("编辑"));
    expect(editAction).toBeTruthy();

    await act(async () => editAction?.click());

    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain("01每日更新");
    expect(dialog?.querySelector<HTMLInputElement>('[aria-label="01每日更新 媒体库名称"]')?.value).toBe("01每日更新");
    expect(dialog?.textContent).not.toContain("增量扫描");
    expect(dialog?.textContent).not.toContain("全量校验");
    expect(dialog?.textContent).not.toContain("元数据任务");
    expect(dialog?.textContent).not.toContain("实时索引完成后，仅为本次受影响的媒体条目提交元数据和图片补全任务。");
  });

  it("clears scraper configuration when changing a library to HomeVideos", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{
        ...library,
        realtimeMetadataAutoMatchEnabled: true,
        scrapers: [{ scraperId: configuredScraper.id, position: 0, role: "PRIMARY" }],
      }],
    });
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click());
    await act(async () => [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.includes("编辑"))?.click());

    const dialog = document.querySelector('[role="dialog"]');
    const kind = dialog?.querySelector<HTMLButtonElement>("[aria-label='01每日更新 媒体库类型']");
    await act(async () => kind?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[data-value='HOMEVIDEOS']")?.click());

    expect(dialog?.querySelector(".lux-admin-scraper-list-field")).toBeNull();
    expect(dialog?.querySelector("[aria-label='01每日更新 新增/变化资源自动刮削']")).toBeNull();
    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.includes("保存修改"))
        ?.click();
      await vi.waitFor(() => expect(updateLibrary).toHaveBeenCalled());
    });

    expect(updateLibrary).toHaveBeenCalledWith("library-1", {
      name: "01每日更新",
      kind: "HOMEVIDEOS",
      chapterSourceId: null,
      scrapers: [],
      realtimeMetadataAutoMatchEnabled: false,
    });
  });

  it("allows a mixed library to choose an intro and outro source", async () => {
    vi.mocked(api.adminChapterSources).mockResolvedValue({
      sources: [{
        id: "org.lux.intro-outro-detector",
        name: "片头片尾检测",
        description: "检测片头片尾",
        version: "1.0.0",
        capabilities: ["chapters.detect"],
        lookup: false,
        supportedMediaSourceKinds: ["LOCAL_FILE"],
      }],
    });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });

    const dialog = document.querySelector('[role="dialog"]');
    const sourceSelect = dialog?.querySelector<HTMLButtonElement>("[aria-label='片头片尾数据源']");
    expect(sourceSelect?.disabled).toBe(false);
    await act(async () => {
      sourceSelect?.click();
    });
    expect(document.body.textContent).toContain("片头片尾检测（本地文件）");
    expect(dialog?.textContent).toContain("选择后，该媒体库的检测任务和章节输出只使用此来源。");
  });

  it("keeps an unavailable configured source clearable", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{ ...library, chapterSourceId: "org.lux.missing-chapter-source" }],
    });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });

    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog?.querySelector<HTMLButtonElement>("[aria-label='片头片尾数据源']")?.textContent)
      .toContain("已配置来源（暂不可用）");
    const clearButton = dialog?.querySelector<HTMLButtonElement>("[aria-label='清除片头片尾数据源配置']");
    expect(clearButton).toBeTruthy();
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await act(async () => {
      clearButton?.click();
      await vi.waitFor(() => expect(updateLibrary).toHaveBeenCalledWith("library-1", { chapterSourceId: null }));
    });
  });

  it("updates the realtime watcher and metadata auto-match switches independently", async () => {
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });
    const dialog = document.querySelector('[role="dialog"]');
    const watchToggle = dialog?.querySelector<HTMLInputElement>("[aria-label='01每日更新 启用实时文件监控']");
    expect(watchToggle?.checked).toBe(true);
    await act(async () => {
      watchToggle?.click();
      await vi.waitFor(() => expect(updateLibrary).toHaveBeenCalledWith("library-1", { realtimeWatchEnabled: false }));
    });
    const toggle = dialog?.querySelector<HTMLInputElement>("[aria-label='01每日更新 新增/变化资源自动刮削']");
    expect(toggle?.checked).toBe(false);

    await act(async () => {
      toggle?.click();
      await vi.waitFor(() => expect(updateLibrary).toHaveBeenCalledWith("library-1", { realtimeMetadataAutoMatchEnabled: true }));
    });
  });

  it("adds a selected server directory as a library root", async () => {
    const addRoot = vi.spyOn(api, "addAdminLibraryRoot").mockResolvedValue({
      root: {
        ...library.roots[0],
        id: "root-2",
        canonicalPath: "/media",
        displayPath: "/media",
      },
    });
    const fetchMock = vi.fn().mockResolvedValue(new Response(JSON.stringify({
      path: "/",
      parentPath: null,
      directories: [{ name: "media", path: "/media" }],
      page: 1,
      pageSize: 50,
      hasMore: false,
    }), { status: 200, headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetchMock);
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });

    const dialog = document.querySelector('[role="dialog"]');
    const browseButton = dialog?.querySelector<HTMLButtonElement>('[aria-label="浏览服务器目录"]');
    expect(browseButton).toBeTruthy();
    expect(browseButton?.textContent).toBe("");
    expect(browseButton?.querySelector("svg")).toBeTruthy();
    await act(async () => {
      browseButton?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/admin/directories?path=%2F&page=1&pageSize=50",
      expect.objectContaining({ credentials: "same-origin" }),
    );
    const mediaDirectory = dialog?.querySelector<HTMLButtonElement>('[aria-label="选择目录 /media"]');
    expect(mediaDirectory).toBeTruthy();
    await act(async () => mediaDirectory?.click());
    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.includes("使用此路径"))
        ?.click();
      await vi.waitFor(() => expect(addRoot).toHaveBeenCalledWith("library-1", "/media"));
    });

    expect(dialog?.querySelector<HTMLInputElement>('[aria-label="01每日更新 新根路径"]')?.value).toBe("");
    expect(document.querySelector("#lux-directory-picker-title")).toBeNull();
    expect([...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
      .some((button) => button.textContent?.includes("添加路径"))).toBe(false);
  });

  it("adds a manually entered path from the directory picker", async () => {
    const addRoot = vi.spyOn(api, "addAdminLibraryRoot").mockResolvedValue({
      root: {
        ...library.roots[0],
        id: "root-3",
        canonicalPath: "/manual/media",
        displayPath: "/manual/media",
      },
    });
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify({
      path: "/",
      parentPath: null,
      directories: [],
      page: 1,
      pageSize: 50,
      hasMore: false,
    }), { status: 200, headers: { "content-type": "application/json" } })));
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });

    const dialog = document.querySelector('[role="dialog"]');
    const pathInput = dialog?.querySelector<HTMLInputElement>('[aria-label="01每日更新 新根路径"]');
    expect(pathInput).toBeTruthy();
    await act(async () => {
      if (!pathInput) throw new Error("library root path input missing");
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(pathInput, "/manual/media");
      pathInput.dispatchEvent(new Event("input", { bubbles: true }));
      pathInput.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="浏览服务器目录"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(dialog?.querySelector(".lux-directory-picker-selected")?.textContent).toContain("/manual/media");

    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.includes("使用此路径"))
        ?.click();
      await vi.waitFor(() => expect(addRoot).toHaveBeenCalledWith("library-1", "/manual/media"));
    });

    expect(pathInput?.value).toBe("");
    expect(document.querySelector("#lux-directory-picker-title")).toBeNull();
  });

  it("lists only configured scrapers without a local-only scraper option", async () => {
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });

    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog?.textContent).not.toContain("仅使用本地元数据");
    const scraperTrigger = dialog?.querySelector<HTMLButtonElement>("[aria-label='刮削器']");
    expect(scraperTrigger).toBeTruthy();

    await act(async () => scraperTrigger?.click());

    expect(document.body.textContent).toContain("TMDb 元数据插件");
    expect(document.body.textContent).not.toContain("仅使用本地元数据");
  });

  it("does not offer a SCRAPER plugin that declares only ratings.* capabilities", async () => {
    const ratingsOnly: AdminPlugin = {
      ...configuredScraper,
      id: "org.lux.trakt-ratings",
      name: "Trakt 多源评分",
      capabilities: ["ratings.lookup", "ratings.batch", "ratings.search"],
    };
    vi.mocked(api.adminPlugins).mockResolvedValue({ plugins: [configuredScraper, ratingsOnly] });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });
    await act(async () => document.querySelector<HTMLButtonElement>("[aria-label='刮削器']")?.click());

    expect(document.body.textContent).toContain("TMDb 元数据插件");
    expect(document.body.textContent).not.toContain("Trakt 多源评分");
  });

  it("keeps a saved scraper that cannot answer metadata.search visible but disabled", async () => {
    const ratingsOnly: AdminPlugin = {
      ...configuredScraper,
      id: "org.lux.trakt-ratings",
      name: "Trakt 多源评分",
      capabilities: ["ratings.lookup", "ratings.batch", "ratings.search"],
    };
    vi.mocked(api.adminPlugins).mockResolvedValue({ plugins: [configuredScraper, ratingsOnly] });
    vi.mocked(api.adminSettings).mockResolvedValue({
      ...adminSettingsFixture,
      mediaStrategy: { ...adminSettingsFixture.mediaStrategy, scraperId: "org.lux.trakt-ratings" },
    });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });

    // The stored value stays selected and readable instead of silently falling back to the placeholder.
    const trigger = container.querySelector<HTMLButtonElement>("#global-strategy-scraper");
    expect(trigger).toBeTruthy();
    expect(trigger?.textContent).toContain("已配置（不受支持）");

    await act(async () => trigger?.click());

    const savedOption = document.querySelector<HTMLButtonElement>("[role='option'][data-value='org.lux.trakt-ratings']");
    expect(savedOption).toBeTruthy();
    expect(savedOption?.textContent).toContain("已配置（不受支持）");
    expect(savedOption?.disabled).toBe(true);
    expect(document.querySelector("[role='option'][data-value='tmdb']")).toBeTruthy();
  });

  it("does not list media probe plugins as library scrapers", async () => {
    vi.mocked(api.adminPlugins).mockResolvedValue({ plugins: [configuredScraper, mediaProbePlugin] });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });
    const scraperTrigger = document.querySelector<HTMLButtonElement>("[aria-label='刮削器']");
    expect(scraperTrigger).toBeTruthy();

    await act(async () => scraperTrigger?.click());

    expect(document.body.textContent).not.toContain("strm媒体信息提取");
  });

  it("edits ordered scraper roles and keeps the primary role fixed", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{
        ...library,
        scrapers: [
          { scraperId: configuredScraper.id, position: 0, role: "PRIMARY" },
          { scraperId: backupScraper.id, position: 1, role: "BACKUP" },
        ],
      }],
    });
    vi.mocked(api.adminPlugins).mockResolvedValue({ plugins: [configuredScraper, backupScraper] });
    const update = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click());
    await act(async () => [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.includes("编辑"))?.click());

    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain("TMDb 元数据插件");
    expect(dialog?.textContent).toContain("备用元数据插件");
    expect(dialog?.querySelectorAll(".lux-admin-scraper-actions")).toHaveLength(2);
    const role = dialog?.querySelector<HTMLButtonElement>("[aria-label='刮削器 备用元数据插件 角色']");
    expect(role).toBeTruthy();
    await act(async () => role?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[data-value='SUPPLEMENT']")?.click());
    expect(update).toHaveBeenCalledWith("library-1", {
      scrapers: [
        { scraperId: configuredScraper.id, role: "PRIMARY" },
        { scraperId: backupScraper.id, role: "SUPPLEMENT" },
      ],
    });

    const moveDown = dialog?.querySelector<HTMLButtonElement>("[aria-label='下移刮削器 TMDb 元数据插件']");
    expect(moveDown).toBeTruthy();
    await act(async () => moveDown?.click());
    expect(update).toHaveBeenLastCalledWith("library-1", {
      scrapers: [
        { scraperId: backupScraper.id, role: "PRIMARY" },
        { scraperId: configuredScraper.id, role: "BACKUP" },
      ],
    });
  });

  it("shows a selected scraper that is no longer available", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{
        ...library,
        scrapers: [{ scraperId: "org.lux.removed", position: 0, role: "PRIMARY" }],
      }],
    });
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click());
    await act(async () => [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.includes("编辑"))?.click());

    expect(document.querySelector('[role="dialog"]')?.textContent).toContain("org.lux.removed（暂不可用）");
  });

  it("keeps scraper row actions inline and the clear action readable", () => {
    const stylesheet = allStyles;

    expect(stylesheet).toMatch(/\.lux-admin-scraper-actions\s*\{[^}]*display:\s*flex;[^}]*align-items:\s*center;/s);
    expect(stylesheet).toMatch(/\.lux-admin-scraper-field\s+\.lux-admin-scraper-clear\s*\{[^}]*width:\s*auto;[^}]*min-height:\s*32px;[^}]*white-space:\s*nowrap;/s);
  });

  it("sizes the image strategy grids for the fields that remain", () => {
    // Both grids lost the minimum-width field; a leftover empty track would show as a gap.
    expect(allStyles).toMatch(/\.lux-library-strategy-image-limits\s*\{[^}]*grid-template-columns:\s*minmax\(0, 1fr\);/s);
    expect(allStyles).toMatch(/\.lux-library-override-fields\s*\{[^}]*grid-template-columns:\s*1\.2fr \.8fr;/s);
    // The removed width column was the only reason to cap two matrix cells; the scraper-role
    // column must keep its full width.
    expect(allStyles).not.toMatch(/\.lux-level-policy-table td:nth-child\(6\)/);
    expect(allStyles).toMatch(/\.lux-level-policy-table td:nth-child\(5\)\s*\{ max-width: 112px; \}/);
  });

  it("shows global image and subtitle defaults in the strategy view", async () => {
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });

    expect(container.textContent).toContain("全局策略");
    expect(container.textContent).toContain("元数据保存位置");
    expect(container.textContent).toContain("仅元数据目录");
    expect(container.textContent).toContain("图像抓取");
    expect(container.textContent).toContain("光盘封面");
    expect(container.textContent).toContain("壁纸");
    expect(container.textContent).not.toContain("最小下载宽度");
    // Only the backdrop count is left in that grid, so it must not occupy a second empty track.
    expect(container.querySelector(".lux-library-strategy-image-limits")?.children).toHaveLength(1);
    expect(container.textContent).toContain("字幕默认值");
    expect(container.textContent).toContain("存储预估");
  });

  it("lets the global strategy choose a metadata refresh mode", async () => {
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });

    expect(container.textContent).toContain("元数据刮削模式");
    const modeTrigger = container.querySelector<HTMLButtonElement>("[aria-label='元数据刮削模式']");
    expect(modeTrigger).toBeTruthy();
    await act(async () => modeTrigger?.click());
    const fullRefresh = document.querySelector<HTMLButtonElement>("[data-value='FULL_REFRESH']");
    expect(fullRefresh).toBeTruthy();
    await act(async () => fullRefresh?.click());
    expect(modeTrigger?.textContent).toContain("完整刮削");
    expect(container.textContent).toContain("锁定的 NFO 字段不会被替换");
  });

  it("renders the thumbnail scraping segmented control and saves screenshot-first", async () => {
    const updateSettings = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      resumePlayedPercent: 90,
      resumeMinTicks: 1_200_000_000,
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
          thumbnailScrapingMode: "SCREENSHOT_FIRST",
          disc: false,
          wallpaper: false,
          writeToMetadata: false,
          maxBackdropCount: 1,
        },
        subtitles: { autoDownload: false, languages: ["zh-CN"], forcedOnly: false, hearingImpaired: false },
      },
    });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });
    const group = container.querySelector<HTMLElement>("[role='radiogroup'][aria-label='缩略图刮削方式']");
    expect(group?.textContent).toContain("不刮削");
    expect(group?.textContent).toContain("截图优先");
    expect(group?.textContent).toContain("刮削器优先");
    await act(async () => group?.querySelector<HTMLInputElement>("input[value='SCREENSHOT_FIRST']")?.click());
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存全局策略"))
        ?.click();
    });

    expect(updateSettings).toHaveBeenCalledWith(expect.objectContaining({
      mediaStrategy: expect.objectContaining({
        images: expect.objectContaining({ thumbnailScrapingMode: "SCREENSHOT_FIRST" }),
      }),
    }));
  });

  it("starts a global refresh using the selected mode", async () => {
    const refresh = vi.spyOn(api, "startLibraryMetadataRefresh").mockResolvedValue({
      totalCount: 1,
      mode: "FULL_REFRESH",
      job: { id: "job-1", status: "QUEUED", mode: "FULL_REFRESH", totalCount: 1, processedCount: 0, createdAt: 0 },
    });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });
    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='元数据刮削模式']")?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[data-value='FULL_REFRESH']")?.click());
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("开始全局刮削"))
        ?.click();
      await Promise.resolve();
    });

    expect(refresh).toHaveBeenCalledWith("library-1", "FULL_REFRESH");
  });

  it("saves an edited global strategy through the server settings API", async () => {
    const updateSettings = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      resumePlayedPercent: 90,
      resumeMinTicks: 1_200_000_000,
      mediaStrategy: {
        metadataLanguage: "zh-CN",
        imageLanguage: "zh-CN",
        region: "CN",
        scraperId: null,
        applyScope: "NEW_CONTENT",
        images: { poster: true, artwork: true, banner: false, logo: true, thumbnail: true, thumbnailScrapingMode: "SCRAPER_FIRST", disc: false, wallpaper: false, writeToMetadata: false, maxBackdropCount: 1 },
        subtitles: { autoDownload: false, languages: ["zh-CN"], forcedOnly: false, hearingImpaired: false },
      },
    });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });
    const artworkToggle = [...container.querySelectorAll<HTMLLabelElement>(".lux-library-strategy-toggle")]
      .find((label) => label.textContent?.includes("艺术图"))
      ?.querySelector<HTMLInputElement>("input");
    const metadataTargetGroup = container.querySelector<HTMLElement>("[role='radiogroup'][aria-label='元数据保存位置']");
    const mirrorRadio = metadataTargetGroup?.querySelector<HTMLInputElement>("input[value='MEDIA_DIR_AND_METADATA']");
    await act(async () => artworkToggle?.click());
    await act(async () => mirrorRadio?.click());
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存全局策略"))
        ?.click();
    });

    expect(updateSettings).toHaveBeenCalledWith(expect.objectContaining({
      mediaStrategy: expect.objectContaining({
        metadataWriteTarget: "MEDIA_DIR_AND_METADATA",
        images: expect.objectContaining({ artwork: true, writeToMetadata: true }),
      }),
    }));
  });

  it("supports switching global and per-library metadata write target to METADATA_ONLY", async () => {
    const updateSettings = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      resumePlayedPercent: 90,
      resumeMinTicks: 1_200_000_000,
      mediaStrategy: {
        metadataLanguage: "zh-CN",
        imageLanguage: "zh-CN",
        region: "CN",
        scraperId: null,
        metadataWriteTarget: "METADATA_ONLY",
        applyScope: "NEW_CONTENT",
        images: { poster: true, artwork: false, banner: false, logo: true, thumbnail: true, thumbnailScrapingMode: "SCRAPER_FIRST", disc: false, wallpaper: false, writeToMetadata: false, maxBackdropCount: 1 },
        subtitles: { autoDownload: false, languages: ["zh-CN"], forcedOnly: false, hearingImpaired: false },
      },
    });
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });
    const globalTargetGroup = container.querySelector<HTMLElement>("[role='radiogroup'][aria-label='元数据保存位置']");
    expect(globalTargetGroup?.querySelector<HTMLInputElement>("input[value='MEDIA_DIR']")?.checked).toBe(true);
    await act(async () => globalTargetGroup?.querySelector<HTMLInputElement>("input[value='METADATA_ONLY']")?.click());
    expect(container.textContent).toContain("LUX_METADATA_DIR");
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存全局策略"))
        ?.click();
    });
    expect(updateSettings).toHaveBeenCalledWith(expect.objectContaining({
      mediaStrategy: expect.objectContaining({
        metadataWriteTarget: "METADATA_ONLY",
        images: expect.objectContaining({ writeToMetadata: false }),
      }),
    }));

    // Switch back to libraries tab and verify per-library override can also pick METADATA_ONLY.
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("媒体库"))
        ?.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });
    const dialog = document.querySelector('[role="dialog"]');
    const customMode = dialog?.querySelectorAll<HTMLInputElement>(".lux-library-override-modes input")[1];
    await act(async () => customMode?.click());
    const libraryTargetGroup = dialog?.querySelector<HTMLElement>("[role='radiogroup'][aria-label='元数据保存位置']");
    await act(async () => libraryTargetGroup?.querySelector<HTMLInputElement>("input[value='METADATA_ONLY']")?.click());
    await act(async () => {
      [...dialog?.querySelectorAll<HTMLButtonElement>("button") ?? []]
        .find((button) => button.textContent?.includes("保存策略"))
        ?.click();
    });
    expect(updateLibrary).toHaveBeenCalledWith("library-1", {
      mediaStrategy: expect.objectContaining({
        metadataWriteTarget: "METADATA_ONLY",
        images: expect.objectContaining({ writeToMetadata: false }),
      }),
    });
  });

  it("maps legacy images.writeToMetadata payloads cleanly when metadataWriteTarget is omitted", () => {
    const base = {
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
        thumbnailScrapingMode: "SCRAPER_FIRST" as const,
        disc: false,
        wallpaper: false,
        writeToMetadata: false,
        maxBackdropCount: 1,
      },
      subtitles: { autoDownload: false, languages: ["zh-CN"], forcedOnly: false, hearingImpaired: false },
    };
    expect(resolveMetadataWriteTarget(base)).toBe("MEDIA_DIR");
    expect(resolveMetadataWriteTarget({ ...base, images: { ...base.images, writeToMetadata: true } })).toBe("MEDIA_DIR_AND_METADATA");
    expect(resolveMetadataWriteTarget({ ...base, metadataWriteTarget: "METADATA_ONLY", images: { ...base.images, writeToMetadata: true } })).toBe("METADATA_ONLY");
  });

  it("lets a library switch from inherited to a custom image strategy", async () => {
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    await act(async () => {
      [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
        .find((button) => button.textContent?.includes("编辑"))
        ?.click();
    });
    const dialog = document.querySelector('[role="dialog"]');
    expect(dialog?.textContent).toContain("继承全局");

    const customMode = dialog?.querySelectorAll<HTMLInputElement>(".lux-library-override-modes input")[1];
    await act(async () => customMode?.click());
    // Metadata language and backdrop count remain; the width select no longer leaves a gap.
    expect(dialog?.querySelectorAll(".lux-library-override-fields > *")).toHaveLength(2);
    const thumbnailMode = dialog?.querySelector<HTMLElement>("[role='radiogroup'][aria-label='缩略图刮削方式']");
    await act(async () => thumbnailMode?.querySelector<HTMLInputElement>("input[value='NONE']")?.click());
    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>(".lux-library-override-actions button") ?? [])]
        .find((button) => button.textContent?.includes("保存策略"))
        ?.click();
    });

    expect(updateLibrary).toHaveBeenCalledWith("library-1", expect.objectContaining({
      mediaStrategy: expect.objectContaining({
        images: expect.objectContaining({ thumbnailScrapingMode: "NONE" }),
      }),
    }));
  });

  it("saves the experimental display-sized image variant cache", async () => {
    const invalidate = vi.spyOn(QueryClient.prototype, "invalidateQueries");
    const updateSettings = vi.spyOn(api, "updateAdminSettings").mockResolvedValue({
      resumePlayedPercent: 90,
      resumeMinTicks: 1_200_000_000,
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
          variantCache: { enabled: true, maxFiles: 20000, maxBytes: 2147483648, concurrency: 2 },
        },
        subtitles: { autoDownload: false, languages: ["zh-CN"], forcedOnly: false, hearingImpaired: false },
      },
    });
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });
    const toggle = [...container.querySelectorAll<HTMLLabelElement>(".lux-library-strategy-toggle")]
      .find((label) => label.textContent?.includes("按显示尺寸提供图片"))
      ?.querySelector<HTMLInputElement>("input");
    expect(toggle).toBeTruthy();
    await act(async () => toggle?.click());
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存全局策略"))
        ?.click();
    });

    expect(updateSettings).toHaveBeenCalledWith(expect.objectContaining({
      mediaStrategy: expect.objectContaining({
        images: expect.objectContaining({
          variantCache: expect.objectContaining({
            enabled: true,
            maxFiles: 20000,
            maxBytes: 2147483648,
            concurrency: 2,
          }),
        }),
      }),
    }));
    expect(invalidate).toHaveBeenCalledWith({ queryKey: ["me"] });
  });

  it("submits a manually typed root path via Enter or the section add button in the edit dialog", async () => {
    const addRoot = vi.spyOn(api, "addAdminLibraryRoot").mockResolvedValue({
      root: {
        ...library.roots[0],
        id: "root-4",
        canonicalPath: "/data/movies",
        displayPath: "/data/movies",
      },
    });
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click());
    const pathInput = document.querySelector<HTMLInputElement>('[aria-label="01每日更新 新根路径"]');
    expect(pathInput).toBeTruthy();

    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(pathInput, "/data/movies");
      pathInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      pathInput!.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
      await vi.waitFor(() => expect(addRoot).toHaveBeenCalledWith("library-1", "/data/movies"));
    });
  });

  it("clamps variant cache maxBytes in MB to 64 GB without overflowing and keeps subtitle language drafting smooth", async () => {
    const updateSettings = vi.spyOn(api, "updateAdminSettings").mockResolvedValue(adminSettingsFixture);
    await renderPage();

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("[role='tab']")]
        .find((button) => button.textContent?.includes("高级"))
        ?.click();
    });
    const toggle = [...container.querySelectorAll<HTMLLabelElement>(".lux-library-strategy-toggle")]
      .find((label) => label.textContent?.includes("按显示尺寸提供图片"))
      ?.querySelector<HTMLInputElement>("input");
    await act(async () => toggle?.click());

    const maxBytesInput = [...container.querySelectorAll<HTMLLabelElement>(".lux-library-strategy-variant-limits label")]
      .find((label) => label.textContent?.includes("缓存容量上限"))
      ?.querySelector<HTMLInputElement>("input");
    expect(maxBytesInput).toBeTruthy();
    await act(async () => {
      maxBytesInput!.focus();
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(maxBytesInput, "999999");
      maxBytesInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      maxBytesInput!.blur();
    });
    expect(maxBytesInput?.value).toBe("65536");

    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")]
        .find((button) => button.textContent?.includes("保存全局策略"))
        ?.click();
    });
    expect(updateSettings).toHaveBeenCalledWith(expect.objectContaining({
      mediaStrategy: expect.objectContaining({
        images: expect.objectContaining({
          variantCache: expect.objectContaining({
            maxBytes: 65_536 * 1024 * 1024,
          }),
        }),
      }),
    }));
  });

  it("closes DirectoryPicker first on Escape before closing the portaled edit dialog", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response(JSON.stringify({
      path: "/",
      parentPath: null,
      directories: [{ name: "media", path: "/media" }],
      page: 1,
      pageSize: 50,
      hasMore: false,
    }), { status: 200, headers: { "content-type": "application/json" } })));
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click());
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
    expect(dialog).toBeTruthy();

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="浏览服务器目录"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(document.querySelector("#lux-directory-picker-title")).toBeTruthy();

    const picker = document.querySelector<HTMLElement>(".lux-directory-picker");
    await act(async () => {
      picker?.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector("#lux-directory-picker-title")).toBeNull();
    expect(document.querySelector('[role="dialog"]')).toBeTruthy();

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
  });

  it("invalidates libraries, home, metadata jobs, and task activity caches after library mutations", async () => {
    const invalidate = vi.spyOn(QueryClient.prototype, "invalidateQueries");
    vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    vi.spyOn(api, "startLibraryMetadataRefresh").mockResolvedValue({
      totalCount: 1,
      mode: "FILL_MISSING",
      job: { id: "job-1", status: "QUEUED", mode: "FILL_MISSING", totalCount: 1, processedCount: 0, createdAt: 0 },
    });
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='打开 01每日更新 操作菜单']")?.click();
    });
    const refreshButton = [...document.querySelectorAll<HTMLButtonElement>("[role='menu'] button")]
      .find((button) => button.textContent?.trim() === "补全缺失元数据");
    await act(async () => {
      refreshButton?.click();
      await Promise.resolve();
    });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: ["admin", "metadata-jobs"] });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: ["admin", "task-activity"] });

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click());
    const watchToggle = document.querySelector<HTMLInputElement>("[aria-label='01每日更新 启用实时文件监控']");
    await act(async () => {
      watchToggle?.click();
      await Promise.resolve();
    });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: ["libraries"] });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: ["home"] });
  });

  it("hides chapter source clear button on unsupported draft kinds, defers chapter source writes until save, and rolls back failed immediate clears", async () => {
    vi.mocked(api.adminChapterSources).mockResolvedValue({
      sources: [{
        id: "org.lux.intro-outro-detector",
        name: "片头片尾检测",
        description: "检测片头片尾",
        version: "1.0.0",
        capabilities: ["chapters.detect"],
        lookup: false,
        supportedMediaSourceKinds: ["LOCAL_FILE"],
      }],
    });
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{ ...library, kind: "MIXED", chapterSourceId: "org.lux.intro-outro-detector" }],
    });
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockRejectedValueOnce(new Error("保存失败"));
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click());
    const dialog = document.querySelector('[role="dialog"]');

    // Immediate clear when kind is unchanged must roll back on failure
    const clearButton = dialog?.querySelector<HTMLButtonElement>("[aria-label='清除片头片尾数据源配置']");
    expect(clearButton).toBeTruthy();
    await act(async () => {
      clearButton?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(updateLibrary).toHaveBeenCalledWith("library-1", { chapterSourceId: null });
    expect(dialog?.querySelector<HTMLButtonElement>("[aria-label='片头片尾数据源']")?.textContent).toContain("片头片尾检测");
    expect(dialog?.querySelector('[role="alert"]')?.textContent).toContain("保存失败");

    // Switching kind to MOVIE hides the clear button so unsupported kind cannot mutate server prematurely
    const kindSelect = dialog?.querySelector<HTMLButtonElement>("[aria-label='01每日更新 媒体库类型']");
    await act(async () => kindSelect?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[data-value='MOVIE']")?.click());
    expect(dialog?.querySelector("[aria-label='清除片头片尾数据源配置']")).toBeNull();

    // Switching kind to SERIES and clearing chapter source must defer until Save (no immediate kind mutation)
    updateLibrary.mockClear();
    await act(async () => kindSelect?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[data-value='SERIES']")?.click());
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>("[aria-label='清除片头片尾数据源配置']")?.click();
    });
    expect(updateLibrary).not.toHaveBeenCalled();

    // Cancelling leaves server untouched
    await act(async () => {
      [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
        .find((button) => button.textContent?.trim() === "取消")
        ?.click();
    });
    expect(updateLibrary).not.toHaveBeenCalled();
  });

  it("sets text/plain drag data for Firefox and resets dragging state on dragend in ScraperListEditor", async () => {
    vi.mocked(api.adminLibraries).mockResolvedValue({
      libraries: [{
        ...library,
        scrapers: [
          { scraperId: configuredScraper.id, position: 0, role: "PRIMARY" },
          { scraperId: backupScraper.id, position: 1, role: "BACKUP" },
        ],
      }],
    });
    vi.mocked(api.adminPlugins).mockResolvedValue({ plugins: [configuredScraper, backupScraper] });
    const update = vi.spyOn(api, "updateAdminLibrary").mockResolvedValue({ library });
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click());
    const rows = document.querySelectorAll<HTMLDivElement>(".lux-admin-scraper-row");
    expect(rows).toHaveLength(2);

    // Start dragging row 0 with dataTransfer mock, then cancel via dragend
    const setData = vi.fn();
    const dragStartEvent = new Event("dragstart", { bubbles: true, cancelable: true }) as DragEvent;
    Object.defineProperty(dragStartEvent, "dataTransfer", {
      value: { setData, effectAllowed: "", dropEffect: "" },
    });
    await act(async () => { rows[0].dispatchEvent(dragStartEvent); });
    expect(setData).toHaveBeenCalledWith("text/plain", configuredScraper.id);
    expect(rows[0].classList.contains("is-dragging")).toBe(true);

    // Cancel drag -> dragging state clears so subsequent unrelated drop on row 1 does NOT reorder
    await act(async () => { rows[0].dispatchEvent(new Event("dragend", { bubbles: true })); });
    expect(rows[0].classList.contains("is-dragging")).toBe(false);
    await act(async () => { rows[1].dispatchEvent(new Event("drop", { bubbles: true, cancelable: true })); });
    expect(update).not.toHaveBeenCalled();

    // Actual drag from row 0 and drop onto row 1 reorders properly
    const dragStartEvent2 = new Event("dragstart", { bubbles: true, cancelable: true }) as DragEvent;
    Object.defineProperty(dragStartEvent2, "dataTransfer", {
      value: { setData, effectAllowed: "", dropEffect: "" },
    });
    await act(async () => { rows[0].dispatchEvent(dragStartEvent2); });
    await act(async () => { rows[1].dispatchEvent(new Event("drop", { bubbles: true, cancelable: true })); });
    expect(update).toHaveBeenCalledWith("library-1", {
      scrapers: [
        { scraperId: backupScraper.id, role: "PRIMARY" },
        { scraperId: configuredScraper.id, role: "BACKUP" },
      ],
    });
  });

  it("disables DirectoryPicker load-more and retry buttons while loading and deduplicates double-clicks", async () => {
    let resolvePage2: ((res: Response) => void) | undefined;
    let resolveRetry: ((res: Response) => void) | undefined;
    const fetchMock = vi.fn()
      .mockResolvedValueOnce(new Response(JSON.stringify({
        path: "/",
        parentPath: null,
        directories: [{ name: "media", path: "/media" }],
        page: 1,
        pageSize: 50,
        hasMore: true,
      }), { status: 200, headers: { "content-type": "application/json" } }))
      .mockImplementationOnce(() => new Promise<Response>((resolve) => { resolvePage2 = resolve; }))
      .mockImplementationOnce(() => new Promise<Response>((resolve) => { resolveRetry = resolve; }));
    vi.stubGlobal("fetch", fetchMock);
    await renderPage();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click());
    const dialog = document.querySelector('[role="dialog"]');
    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('[aria-label="浏览服务器目录"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const loadMoreBtn = dialog?.querySelector<HTMLButtonElement>('button[aria-label="加载更多目录"]');
    expect(loadMoreBtn).toBeTruthy();
    expect(loadMoreBtn?.disabled).toBe(false);

    // Double-click load-more before page 2 resolves: only one request should fire and button becomes disabled
    await act(async () => {
      loadMoreBtn!.click();
      loadMoreBtn!.click();
    });
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(dialog?.querySelector<HTMLButtonElement>('button[aria-label="加载更多目录"]')?.disabled).toBe(true);

    // Reject page 2 so retry button appears, then double-click retry
    await act(async () => {
      resolvePage2?.(new Response(JSON.stringify({ error: { message: "读取失败" } }), { status: 500, headers: { "content-type": "application/json" } }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const retryBtn = [...(dialog?.querySelectorAll<HTMLButtonElement>(".lux-directory-tree-state.is-error button") ?? [])][0];
    expect(retryBtn?.textContent).toBe("重试");
    await act(async () => {
      retryBtn!.click();
      retryBtn!.click();
    });
    expect(fetchMock).toHaveBeenCalledTimes(3);

    await act(async () => {
      resolveRetry?.(new Response(JSON.stringify({
        path: "/",
        parentPath: null,
        directories: [{ name: "shows", path: "/shows" }],
        page: 2,
        pageSize: 50,
        hasMore: false,
      }), { status: 200, headers: { "content-type": "application/json" } }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(dialog?.textContent).toContain("shows");
  });

  it("uses theme-aware surfaces, selection highlights, and focus rings for DirectoryPicker, EmbyMigration, and ScraperListEditor in light mode", () => {
    expect(allStyles).toMatch(/\.lux-directory-picker\s*\{[^}]*background:\s*var\(--lux-surface-tint\)/s);
    expect(allStyles).toMatch(/\.lux-directory-tree-row\.is-selected\s*\{[^}]*background:\s*color-mix\(/s);
    expect(allStyles).toMatch(/\.lux-admin-scraper-field select:focus\s*\{[^}]*border-color:\s*var\(--lux-accent\)/s);
    expect(allStyles).toMatch(/\.lux-admin-scraper-row\s*\{[^}]*background:\s*var\(--lux-surface-tint\)/s);
    expect(allStyles).toMatch(/html\[data-lux-theme="light"\] \.lux-directory-tree-row\.is-selected\s*\{/s);
    expect(allStyles).toMatch(/html\[data-lux-theme="light"\] \.lux-emby-user-option[\s\S]*?background:\s*var\(--lux-surface-tint\)/s);
    expect(allStyles).toMatch(/html\[data-lux-theme="light"\] \.lux-admin-scraper-row\s*\{[^}]*background:\s*var\(--lux-surface-tint\)/s);
  });

  it("guards per-library strategy override against double submission and isolates its error banner from the main settings form", async () => {
    let rejectStrategy: ((error: Error) => void) | undefined;
    const updateLibrary = vi.spyOn(api, "updateAdminLibrary").mockImplementation(
      () => new Promise((_, reject) => { rejectStrategy = reject; }),
    );
    await renderPage();

    await act(async () => {
      container.querySelector<HTMLButtonElement>("[aria-label='编辑 01每日更新 媒体库']")?.click();
    });
    const dialog = document.querySelector<HTMLElement>('[role="dialog"]')!;
    const customMode = dialog.querySelectorAll<HTMLInputElement>(".lux-library-override-modes input")[1];
    await act(async () => customMode?.click());

    const saveStrategyBtn = [...dialog.querySelectorAll<HTMLButtonElement>(".lux-library-override-actions button")]
      .find((button) => button.textContent?.includes("保存策略"))!;

    // Rapid double click triggers only one API call and disables button while pending
    await act(async () => {
      saveStrategyBtn.click();
      saveStrategyBtn.click();
    });
    expect(updateLibrary).toHaveBeenCalledTimes(1);
    expect(saveStrategyBtn.disabled).toBe(true);
    expect(saveStrategyBtn.textContent).toContain("保存中…");

    // Rejecting strategy save shows the error ONLY inside the strategy override section, never colliding with main settings form
    await act(async () => {
      rejectStrategy?.(new Error("策略保存失败"));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(dialog.querySelector(".lux-library-override-section [role='alert']")?.textContent).toContain("策略保存失败");
    expect(dialog.querySelector(".lux-library-settings-form [role='alert']")).toBeNull();
  });
});
