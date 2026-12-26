// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ScanActivityPopover } from "../src/features/activity/ScanActivityPopover";
import { api } from "../src/lib/api/client";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function mountPopover(container: HTMLDivElement): Root {
  const root = createRoot(container);
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  act(() => {
    root.render(
      <QueryClientProvider client={queryClient}>
        <MemoryRouter>
          <ScanActivityPopover />
        </MemoryRouter>
      </QueryClientProvider>,
    );
  });
  return root;
}

async function openPopover(container: HTMLDivElement) {
  await act(async () => {
    await vi.waitFor(() => expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull());
  });
  act(() => container.querySelector<HTMLButtonElement>("button[aria-label*='后台任务活动']")?.click());
}

function getDialog(): HTMLElement | null {
  return document.body.querySelector<HTMLElement>('.lux-scan-activity-popover[role="dialog"]');
}

describe("ScanActivityPopover", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    document.body.innerHTML = "";
    vi.restoreAllMocks();
  });

  it("shows metadata and other background work, not only library scans", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "metadata-job-1",
        kind: "metadata",
        taskType: "FILL_MISSING",
        libraryId: "library-1",
        status: "RUNNING",
        processedCount: 3,
        totalCount: 10,
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电视剧库" }],
    });
    const cancel = vi.spyOn(api, "cancelMetadataReidentify").mockResolvedValue(undefined);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <ScanActivityPopover />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull());
    });
    act(() => container.querySelector<HTMLButtonElement>("button[aria-label*='后台任务活动']")?.click());
    const dialog = getDialog();
    expect(dialog?.textContent).toContain("元数据刮削");
    expect(dialog?.textContent).toContain("电视剧库");
    expect(dialog?.textContent).toContain("3/10");

    act(() => dialog?.querySelector<HTMLButtonElement>("button[aria-label='取消：电视剧库，元数据刮削']")?.click());
    await act(async () => {
      await vi.waitFor(() => expect(cancel).toHaveBeenCalledWith("metadata-job-1"));
    });
  });

  it("shows the current media title and an accurate status for running non-scan work", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "chapter-job-1",
        kind: "chapter",
        taskType: "CHAPTER_DETECTION",
        libraryId: "library-1",
        status: "RUNNING",
        processedCount: 7448,
        totalCount: 25661,
        currentItem: "动漫 · S01E08 · 第八集",
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "动漫" }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <ScanActivityPopover />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull());
    });
    act(() => container.querySelector<HTMLButtonElement>("button[aria-label*='后台任务活动']")?.click());

    const dialog = getDialog();
    expect(dialog?.textContent).toContain("处理中 · 动漫 · S01E08 · 第八集");
    expect(dialog?.textContent).not.toContain("等待调度");
  });

  it("keeps a queued scan waiting and shows processed media without a provisional total", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "scan-job-discovery",
        kind: "scan",
        taskType: "RECONCILE_LIBRARY",
        libraryId: "library-1",
        status: "PENDING",
        processedMediaCount: 0,
        processedCount: 10,
        totalCount: 10,
        discoveryCompleted: false,
        scanPhase: "INDEXING",
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库", kind: "MOVIE" }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <ScanActivityPopover />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull());
    });
    act(() => container.querySelector<HTMLButtonElement>("button[aria-label*='后台任务活动']")?.click());

    const dialog = getDialog();
    expect(dialog?.textContent).toContain("等待调度");
    expect(dialog?.textContent).toContain("已处理 0 部电影");
    expect(dialog?.textContent).not.toContain("10/10");
    expect(dialog?.querySelector('[role="progressbar"]')?.getAttribute("aria-valuenow")).toBeNull();
  });

  it("counts full scans by series while incremental scans keep file totals", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [
        {
          id: "series-scan",
          kind: "scan",
          taskType: "RECONCILE_LIBRARY",
          libraryId: "series-library",
          status: "RUNNING",
          processedMediaCount: 4,
          processedCount: 140,
          totalCount: 140,
          discoveryCompleted: true,
        },
        {
          id: "incremental-scan",
          kind: "scan",
          taskType: "INCREMENTAL_SCAN",
          libraryId: "series-library",
          status: "RUNNING",
          processedCount: 2,
          totalCount: 5,
          discoveryCompleted: true,
        },
      ],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "series-library", name: "剧集库", kind: "SERIES" }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = mountPopover(container);

    await openPopover(container);

    const rows = [...(getDialog()?.querySelectorAll<HTMLElement>(".lux-scan-activity-row") ?? [])];
    const fullScanRow = rows.find((row) => row.textContent?.includes("已处理 4 部剧"));
    const incrementalRow = rows.find((row) => row.textContent?.includes("2/5"));
    expect(fullScanRow?.textContent).toContain("已处理 4 部剧");
    expect(fullScanRow?.textContent).not.toContain("140");
    expect(fullScanRow?.querySelector('[role="progressbar"]')?.getAttribute("aria-valuenow")).toBeNull();
    expect(incrementalRow?.textContent).toContain("2/5");
    expect(incrementalRow?.querySelector('[role="progressbar"]')?.getAttribute("aria-valuenow")).toBe("40");
  });

  it("portals the popover to document.body to escape header stacking context and closes on outside click", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "scan-job-1",
        kind: "scan",
        taskType: "RECONCILE_LIBRARY",
        libraryId: "library-1",
        status: "RUNNING",
        processedCount: 3,
        totalCount: 10,
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "超长媒体库名称_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789" }],
    });
    Object.defineProperty(window, "innerWidth", { configurable: true, value: 1280 });
    Object.defineProperty(window, "innerHeight", { configurable: true, value: 800 });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <ScanActivityPopover />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull());
    });
    const trigger = container.querySelector<HTMLButtonElement>("button[aria-label*='后台任务活动']")!;
    vi.spyOn(trigger, "getBoundingClientRect").mockReturnValue({
      top: 10, bottom: 44, left: 1180, right: 1214, width: 34, height: 34, x: 1180, y: 10, toJSON: () => ({}),
    } as DOMRect);

    act(() => trigger.click());
    // Must be portaled directly under document.body, NOT inside the header container.
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    const dialog = getDialog();
    expect(dialog).not.toBeNull();
    expect(dialog?.parentElement).toBe(document.body);
    expect(dialog?.style.top).toBe("54px");
    expect(dialog?.style.right).toBe("66px");
    expect(dialog?.querySelector(".lux-scan-activity-row-heading strong")?.getAttribute("title")).toContain("超长媒体库名称");

    // Clicking inside the portaled popover must keep it open.
    act(() => dialog?.dispatchEvent(new Event("pointerdown", { bubbles: true })));
    expect(getDialog()).not.toBeNull();

    // Clicking outside closes it.
    act(() => document.body.dispatchEvent(new Event("pointerdown", { bubbles: true })));
    expect(getDialog()).toBeNull();

    // Verify scan-activity CSS protects stacking, desktop scrolling, and long library-name truncation.
    const css = readFileSync("src/features/activity/scan-activity.css", "utf8");
    expect(css).toMatch(/\.lux-scan-activity-popover\s*\{[^}]*position:\s*fixed;[^}]*z-index:\s*1100;[^}]*max-height:[^}]*overflow-y:\s*auto/s);
    expect(css).toMatch(/\.lux-scan-activity-row\s*\{[^}]*grid-template-columns:\s*minmax\(0,\s*1fr\);[^}]*min-width:\s*0/s);
    expect(css).toMatch(/\.lux-scan-activity-row-heading strong\s*\{[^}]*min-width:\s*0;[^}]*overflow:\s*hidden;[^}]*text-overflow:\s*ellipsis/s);
  });

  it("keeps completed-index postprocessing visible as active work", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "scan-job-postprocessing",
        kind: "scan",
        taskType: "RECONCILE_LIBRARY",
        libraryId: "library-1",
        status: "COMPLETED",
        processedCount: 1_000_000,
        totalCount: 1_000_000,
        currentItem: "媒体探测",
        scanPhase: "POSTPROCESSING",
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库" }],
    });
    const cancel = vi.spyOn(api, "cancelAdminJob").mockResolvedValue(undefined);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <ScanActivityPopover />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull());
    });
    act(() => container.querySelector<HTMLButtonElement>("button[aria-label*='后台任务活动']")?.click());
    const dialog = getDialog();
    expect(dialog?.textContent).toContain("索引已完成，后处理进行中");
    expect(dialog?.textContent).toContain("媒体探测");
    expect(dialog?.textContent).not.toContain("100%");
    expect(dialog?.querySelector<HTMLButtonElement>("button[aria-label='取消：电影库，全量校验']")).toBeNull();
    expect(cancel).not.toHaveBeenCalled();
  });

  it("closes on Escape and shows an alert when cancelling a task fails", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "metadata-job-err",
        kind: "metadata",
        taskType: "FILL_MISSING",
        libraryId: "library-1",
        status: "RUNNING",
        processedCount: 1,
        totalCount: 5,
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "library-1", name: "电影库" }],
    });
    vi.spyOn(api, "cancelMetadataReidentify").mockRejectedValue(new Error("取消请求被拒绝"));
    container = document.createElement("div");
    document.body.append(container);
    root = mountPopover(container);

    await openPopover(container);
    act(() => getDialog()?.querySelector<HTMLButtonElement>("button[aria-label='取消：电影库，元数据刮削']")?.click());
    await vi.waitFor(() => expect(getDialog()?.querySelector('[role="alert"]')?.textContent).toContain("取消请求被拒绝"));

    act(() => document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true })));
    expect(getDialog()).toBeNull();
  });

  it("polls adaptively while collapsed so active jobs clear and new background jobs appear", async () => {
    vi.useFakeTimers();
    try {
      const activity = vi.spyOn(api, "adminTaskActivity")
        .mockResolvedValueOnce({
          activities: [{
            id: "scan-job-bg",
            kind: "scan",
            taskType: "INCREMENTAL_SCAN",
            libraryId: "library-1",
            status: "RUNNING",
            processedCount: 1,
            totalCount: 2,
          }],
        })
        .mockResolvedValueOnce({ activities: [] })
        .mockResolvedValueOnce({
          activities: [{
            id: "scan-job-new",
            kind: "scan",
            taskType: "INCREMENTAL_SCAN",
            libraryId: "library-1",
            status: "RUNNING",
            processedCount: 0,
            totalCount: 3,
          }],
        });
      vi.spyOn(api, "adminLibraries").mockResolvedValue({
        libraries: [{ id: "library-1", name: "电影库" }],
      });
      container = document.createElement("div");
      document.body.append(container);
      root = mountPopover(container);

      await act(async () => { await vi.advanceTimersByTimeAsync(10); });
      expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull();

      // Active job polls at 15s while collapsed and clears once finished.
      await act(async () => { await vi.advanceTimersByTimeAsync(15_000); });
      expect(activity).toHaveBeenCalledTimes(2);
      expect(container.querySelector("button[aria-label*='后台任务活动']")).toBeNull();

      // Idle state polls at 30s while collapsed and surfaces newly started background jobs.
      await act(async () => { await vi.advanceTimersByTimeAsync(30_000); });
      expect(activity).toHaveBeenCalledTimes(3);
      expect(container.querySelector("button[aria-label*='后台任务活动']")).not.toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("handles null libraryId as global task, renders all >3 active jobs in deterministic order, and keeps document listeners stable", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [
        {
          id: "job-queued-old",
          kind: "scan",
          taskType: "INCREMENTAL_SCAN",
          libraryId: "lib-b",
          status: "PENDING",
          processedCount: 0,
          totalCount: 10,
          createdAt: 9,
        },
        {
          id: "job-running-old",
          kind: "scan",
          taskType: "INCREMENTAL_SCAN",
          libraryId: "lib-a",
          status: "RUNNING",
          processedCount: 1,
          totalCount: 10,
          createdAt: 9,
        },
        {
          id: "job-running-new",
          kind: "scan",
          taskType: "INCREMENTAL_SCAN",
          libraryId: "lib-b",
          status: "RUNNING",
          processedCount: 2,
          totalCount: 10,
          createdAt: 10,
        },
        {
          id: "job-global",
          kind: "metadata",
          taskType: "REIDENTIFY",
          libraryId: null,
          status: "RUNNING",
          processedCount: 3,
          totalCount: 10,
          createdAt: 10,
          cancelRequested: true,
        },
        {
          id: "job-post",
          kind: "scan",
          taskType: "RECONCILE_LIBRARY",
          libraryId: "lib-a",
          status: "COMPLETED",
          scanPhase: "POSTPROCESSING",
          createdAt: 20,
        },
      ],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [
        { id: "lib-a", name: "电影库" },
        { id: "lib-b", name: "剧集库" },
      ],
    });
    const addListenerSpy = vi.spyOn(document, "addEventListener");
    const removeListenerSpy = vi.spyOn(document, "removeEventListener");

    container = document.createElement("div");
    document.body.append(container);
    root = mountPopover(container);
    await openPopover(container);

    const dialog = getDialog()!;
    expect(dialog.querySelector(".lux-scan-activity-heading strong")?.textContent).toBe("5");

    const rows = [...dialog.querySelectorAll<HTMLElement>(".lux-scan-activity-row")];
    // All 5 active tasks must be visible (no silent >3 truncation).
    expect(rows).toHaveLength(5);

    // Deterministic order: RUNNING (createdAt 10: id 'job-global' < 'job-running-new', then createdAt 9 'job-running-old'),
    // then POSTPROCESSING ('job-post'), then PENDING ('job-queued-old').
    expect(rows.map((row) => row.querySelector(".lux-scan-activity-row-heading strong")?.textContent)).toEqual([
      "全局任务",
      "剧集库",
      "电影库",
      "电影库",
      "剧集库",
    ]);
    expect(dialog.textContent).not.toContain("未知媒体库");

    // Cancel buttons carry disambiguated library + task names matching visible button text.
    expect(dialog.querySelector("button[aria-label='停止中：全局任务，元数据匹配']")).not.toBeNull();
    expect(dialog.querySelector("button[aria-label='取消：剧集库，实时扫描']")).not.toBeNull();
    expect(dialog.querySelector("button[aria-label='取消：电影库，实时扫描']")).not.toBeNull();
    expect(rows[0]?.querySelector('[role="progressbar"]')?.getAttribute("aria-label")).toBe("全局任务 · 元数据匹配进度");

    // Triggering a cancel error re-renders while open; document pointerdown/keydown listeners must stay attached without churn.
    const pointerAddsBefore = addListenerSpy.mock.calls.filter(([type]) => type === "pointerdown").length;
    const pointerRemovesBefore = removeListenerSpy.mock.calls.filter(([type]) => type === "pointerdown").length;
    vi.spyOn(api, "cancelAdminJob").mockRejectedValueOnce(new Error("取消失败"));
    act(() => dialog.querySelector<HTMLButtonElement>("button[aria-label='取消：电影库，实时扫描']")?.click());
    await vi.waitFor(() => expect(dialog.querySelector('[role="alert"]')?.textContent).toContain("取消失败"));
    expect(addListenerSpy.mock.calls.filter(([type]) => type === "pointerdown").length).toBe(pointerAddsBefore);
    expect(removeListenerSpy.mock.calls.filter(([type]) => type === "pointerdown").length).toBe(pointerRemovesBefore);
  });

  it("skips adminLibraries fetch when only global null-libraryId tasks are active", async () => {
    vi.spyOn(api, "adminTaskActivity").mockResolvedValue({
      activities: [{
        id: "global-only",
        kind: "metadata",
        taskType: "FILL_MISSING",
        libraryId: null,
        status: "RUNNING",
        processedCount: 1,
        totalCount: 4,
      }],
    });
    const libsSpy = vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = mountPopover(container);
    await openPopover(container);

    expect(getDialog()?.textContent).toContain("全局任务");
    expect(getDialog()?.textContent).not.toContain("未知媒体库");
    expect(libsSpy).not.toHaveBeenCalled();
  });

});
