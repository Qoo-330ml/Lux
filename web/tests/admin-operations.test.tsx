// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminOperationsPage } from "../src/features/admin/AdminOperationsPage";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("AdminOperationsPage", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("shows registered tasks before runtime records, logs, and library names finish loading", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLibraries").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminJobs").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminStrmProbeJobs").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminChapterDetectionJobs").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminDanmakuMatchJobs").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminLibraryCoverJobs").mockReturnValue(new Promise(() => {}));
    vi.spyOn(api, "adminLogs").mockReturnValue(new Promise(() => {}));
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });

    expect(container.querySelector(".lux-admin-page-state")).toBeNull();
    expect(container.textContent).toContain("还没有注册任务");
  });

  it("groups scheduled plans by task type and runs a plan by library", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-night",
          taskType: "RECONCILIATION_SCAN",
          name: "夜间校验",
          description: "按计划校验媒体库索引与文件系统的一致性。",
          schedule: "0 2 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          libraries: [{ id: "library-1", name: "电影库" }, { id: "library-2", name: "剧集库" }],
          libraryCount: 2,
        },
        {
          id: "plan-weekend",
          taskType: "RECONCILIATION_SCAN",
          name: "周末校验",
          description: "按计划校验媒体库索引与文件系统的一致性。",
          schedule: "0 4 * * 6",
          isEnabled: false,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          libraries: [{ id: "library-3", name: "纪录片库" }],
          libraryCount: 1,
        },
      ],
      total: 2,
      page: 1,
      pageSize: 50,
    });
    const runPlan = vi.spyOn(api, "runAdminScheduledTaskPlan").mockResolvedValue({
      status: "ACCEPTED",
      planId: "plan-night",
      taskType: "RECONCILIATION_SCAN",
      runs: [{ libraryId: "library-1" }, { libraryId: "library-2" }],
    });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("夜间校验"));
    });
    expect(container.textContent).toContain("全量校验媒体库");
    expect(container.textContent).toContain("2 个媒体库");
    expect(container.textContent).toContain("周末校验");
    expect(container.textContent).not.toContain("还没有注册任务");

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="立即执行夜间校验"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(runPlan).toHaveBeenCalledWith("plan-night"));
    });
    expect(container.textContent).toContain("已将「夜间校验」加入执行队列");
    const goRunsBtn = container.querySelector<HTMLButtonElement>('button[aria-label="前往运行记录"]');
    expect(goRunsBtn).not.toBeNull();
    act(() => goRunsBtn?.click());
    expect(container.querySelector('#runs-title')).not.toBeNull();
  });

  it("does not show an empty default library plan as a duplicate executable task", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-default",
          taskType: "RECONCILIATION_SCAN",
          name: "全量校验媒体库",
          schedule: "0 3 * * 0",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [],
          libraryCount: 0,
        },
        {
          id: "plan-weekly",
          taskType: "RECONCILIATION_SCAN",
          name: "周日校验",
          schedule: "0 3 * * 0",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "library-1", name: "电影库" }],
          libraryCount: 1,
        },
      ],
      total: 2,
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("周日校验"));
    });

    expect(container.querySelectorAll(".lux-registered-plan-row")).toHaveLength(1);
    expect(container.textContent).not.toContain("0 个媒体库");
    expect(container.textContent).toContain("1 个执行计划");
    expect(container.querySelector(".lux-operations-summary .lux-operations-stat strong")?.textContent).toBe("1");
  });

  it("edits a plan name, cron, and multi-select libraries in the workbench dialog", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-night",
          taskType: "RECONCILIATION_SCAN",
          name: "夜间校验",
          schedule: "0 2 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          libraries: [{ id: "library-1", name: "电影库" }],
          libraryCount: 1,
        },
        {
          id: "plan-default",
          taskType: "RECONCILIATION_SCAN",
          name: "默认校验",
          schedule: null,
          isEnabled: false,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "library-2", name: "剧集库" }],
          libraryCount: 1,
        },
      ],
      total: 2,
      page: 1,
      pageSize: 50,
    });
    const updatePlan = vi.spyOn(api, "updateAdminScheduledTaskPlan").mockResolvedValue({
      plan: { id: "plan-night" },
    });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [
      { id: "library-1", name: "电影库" },
      { id: "library-2", name: "剧集库" },
    ] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("夜间校验"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑夜间校验"]')?.click());

    const dialog = document.querySelector<HTMLElement>('.lux-dialog[role="dialog"]');
    expect(dialog).not.toBeNull();
    const nameInput = dialog?.querySelector<HTMLInputElement>('input[aria-label="计划名称"]');
    expect(nameInput).not.toBeNull();
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "剧集深夜校验");
      nameInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });

    const movieCheckbox = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"][data-library-id="library-1"]');
    const seriesCheckbox = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"][data-library-id="library-2"]');
    expect(movieCheckbox?.checked).toBe(true);
    expect(seriesCheckbox?.checked).toBe(false);
    act(() => {
      movieCheckbox?.click();
      seriesCheckbox?.click();
    });

    await act(async () => {
      dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click();
      await vi.waitFor(() => expect(updatePlan).toHaveBeenCalledWith("plan-night", {
        name: "剧集深夜校验",
        schedule: "0 2 * * *",
        isEnabled: true,
        libraryIds: ["library-2"],
      }));
    });
  });

  it("switches tasks in the master-detail workbench, isolates unsupported libraries, and quick-assigns a library", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-rec-night",
          taskType: "RECONCILIATION_SCAN",
          name: "剧集每日校验",
          schedule: "0 18 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "lib-series", name: "剧集库" }],
          libraryCount: 1,
        },
        {
          id: "plan-rec-def",
          taskType: "RECONCILIATION_SCAN",
          name: "默认校验",
          schedule: null,
          isEnabled: false,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "lib-movie", name: "电影库" }, { id: "lib-doc", name: "纪录片" }],
          libraryCount: 2,
        },
        {
          id: "plan-chapter-def",
          taskType: "CHAPTER_DETECTION",
          name: "片头片尾默认计划",
          schedule: "0 19 * * *",
          isEnabled: true,
          sourceType: "PLUGIN",
          pluginId: "org.lux.chapter",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "lib-series", name: "剧集库" }],
          libraryCount: 1,
        },
      ],
      total: 3,
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [
        { id: "lib-movie", name: "电影库" },
        { id: "lib-series", name: "剧集库" },
        { id: "lib-doc", name: "纪录片" },
      ],
    });
    const updatePlan = vi.spyOn(api, "updateAdminScheduledTaskPlan").mockResolvedValue({
      plan: { id: "plan-rec-night" },
    });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("剧集每日校验"));
    });

    const nav = container.querySelector<HTMLElement>(".lux-workbench-nav");
    expect(nav).not.toBeNull();
    expect(nav?.textContent).toContain("3/3 库");
    expect(nav?.textContent).toContain("1/3 库");

    // Quick-assign 电影库 from default plan into 剧集每日校验
    const movieAssign = container.querySelector<HTMLButtonElement>('button[role="combobox"][aria-label="电影库 所属计划"]');
    expect(movieAssign).not.toBeNull();
    await act(async () => movieAssign?.click());
    const nightOption = document.querySelector<HTMLButtonElement>('[role="option"][data-value="plan-rec-night"]');
    expect(nightOption).not.toBeNull();
    await act(async () => nightOption?.click());
    await act(async () => {
      await vi.waitFor(() => expect(updatePlan).toHaveBeenCalledWith("plan-rec-night", {
        libraryIds: ["lib-series", "lib-movie"],
      }));
    });

    // Switch to 片头片尾检测 in left nav and verify unsupported libraries are isolated
    const chapterNavBtn = container.querySelector<HTMLButtonElement>('button[data-workbench-task="CHAPTER_DETECTION"]');
    expect(chapterNavBtn).not.toBeNull();
    act(() => chapterNavBtn?.click());
    expect(container.querySelector(".lux-workbench-detail")?.textContent).toContain("片头片尾默认计划");
    expect(container.querySelector(".lux-workbench-unsupported")?.textContent).toContain("另有 2 个媒体库未接入");
    expect(container.querySelector(".lux-workbench-unsupported")?.textContent).toContain("电影库");
  });

  it("toggles plan enabled state directly on the row and allows clearing a library plan schedule", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-night",
          taskType: "RECONCILIATION_SCAN",
          name: "夜间校验",
          schedule: "0 18 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "library-1", name: "电影库" }],
          libraryCount: 1,
        },
      ],
      total: 1,
      page: 1,
      pageSize: 50,
    });
    const updatePlan = vi.spyOn(api, "updateAdminScheduledTaskPlan").mockResolvedValue({
      plan: { id: "plan-night" },
    });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [{ id: "library-1", name: "电影库" }] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("夜间校验"));
    });

    const quickSwitch = container.querySelector<HTMLInputElement>('input[role="switch"][aria-label="启停夜间校验"]');
    expect(quickSwitch?.checked).toBe(true);
    await act(async () => quickSwitch?.click());
    await act(async () => {
      await vi.waitFor(() => expect(updatePlan).toHaveBeenCalledWith("plan-night", { isEnabled: false }));
    });

    // Open edit dialog and clear Cron schedule (must not be blocked by required={!globalPlan})
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑夜间校验"]')?.click());
    const cronInput = document.querySelector<HTMLInputElement>('.lux-dialog input[aria-label="Cron 执行计划"]');
    expect(cronInput?.required).toBe(false);
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(cronInput, "");
      cronInput?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      document.querySelector<HTMLButtonElement>('.lux-dialog button[type="submit"]')?.click();
      await vi.waitFor(() => expect(updatePlan).toHaveBeenCalledWith("plan-night", {
        name: "夜间校验",
        schedule: null,
        isEnabled: false,
        libraryIds: ["library-1"],
      }));
    });
  });

  it("only offers registered library task types when creating a plan and disables create when none exist", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    const plansSpy = vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-rec-def",
          taskType: "RECONCILIATION_SCAN",
          name: "全量校验媒体库",
          schedule: "0 3 * * 0",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "library-1", name: "电影库" }],
          libraryCount: 1,
        },
        {
          id: "plan-strm",
          taskType: "STRM_MEDIA_INFO",
          name: "STRM 扫描",
          schedule: "0 4 * * *",
          isEnabled: true,
          sourceType: "PLUGIN",
          scopeType: "GLOBAL",
          isDefault: true,
          libraries: [],
          libraryCount: 0,
        },
      ],
      total: 2,
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("全量校验媒体库"));
    });

    const topCreate = container.querySelector<HTMLButtonElement>('button[aria-label="新建执行计划"]');
    expect(topCreate?.disabled).toBe(false);
    act(() => topCreate?.click());

    const taskSelect = document.querySelector<HTMLButtonElement>('.lux-dialog button[role="combobox"][aria-label="执行计划任务类型"]');
    expect(taskSelect).not.toBeNull();
    await act(async () => taskSelect?.click());
    expect(document.querySelector('[role="option"][data-value="RECONCILIATION_SCAN"]')).not.toBeNull();
    expect(document.querySelector('[role="option"][data-value="CHAPTER_DETECTION"]')).toBeNull();
    act(() => document.querySelector<HTMLButtonElement>('.lux-dialog button[aria-label="关闭"]')?.click());

    // When only global tasks exist, top-level create button is disabled
    act(() => { root.unmount(); container.remove(); });
    plansSpy.mockResolvedValue({
      plans: [{
        id: "plan-strm",
        taskType: "STRM_MEDIA_INFO",
        name: "STRM 扫描",
        schedule: "0 4 * * *",
        isEnabled: true,
        sourceType: "PLUGIN",
        scopeType: "GLOBAL",
        isDefault: true,
        libraries: [],
        libraryCount: 0,
      }],
      total: 1,
      page: 1,
      pageSize: 50,
    });
    renderPage();
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("STRM 扫描"));
    });
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="新建执行计划"]')?.disabled).toBe(true);
  });

  it("handles emptied custom plans safely and warns after moving out the last library", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-custom-solo",
          taskType: "RECONCILIATION_SCAN",
          name: "独享校验",
          schedule: "0 18 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "lib-movie", name: "电影库" }],
          libraryCount: 1,
        },
        {
          id: "plan-empty-custom",
          taskType: "RECONCILIATION_SCAN",
          name: "已置空计划",
          schedule: "0 19 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [],
          libraryCount: 0,
        },
        {
          id: "plan-def",
          taskType: "RECONCILIATION_SCAN",
          name: "默认校验",
          schedule: null,
          isEnabled: false,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "lib-series", name: "剧集库" }],
          libraryCount: 1,
        },
      ],
      total: 3,
      page: 1,
      pageSize: 50,
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "lib-movie", name: "电影库" }, { id: "lib-series", name: "剧集库" }],
    });
    vi.spyOn(api, "updateAdminScheduledTaskPlan").mockResolvedValue({ plan: { id: "plan-def" } });
    const deletePlan = vi.spyOn(api, "deleteAdminScheduledTaskPlan").mockResolvedValue(undefined);
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已置空计划"));
    });

    // Empty custom plan cannot be run or toggled on, and displays clear status
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="立即执行已置空计划"]')?.disabled).toBe(true);
    expect(container.querySelector<HTMLInputElement>('input[role="switch"][aria-label="启停已置空计划"]')?.disabled).toBe(true);
    expect(container.textContent).toContain("未分配媒体库");

    // Moving the last library out of 独享校验 offers 1-click cleanup of the emptied custom plan
    const movieAssign = container.querySelector<HTMLButtonElement>('button[role="combobox"][aria-label="电影库 所属计划"]');
    await act(async () => movieAssign?.click());
    await act(async () => document.querySelector<HTMLButtonElement>('[role="option"][data-value="plan-def"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("「独享校验」已没有关联媒体库"));
    });
    const cleanupBtn = container.querySelector<HTMLButtonElement>('button[aria-label="删除空计划独享校验"]');
    expect(cleanupBtn).not.toBeNull();
    await act(async () => cleanupBtn?.click());
    await act(async () => {
      await vi.waitFor(() => expect(deletePlan).toHaveBeenCalledWith("plan-custom-solo"));
    });
  });

  it("preserves true task library coverage counts while search filters plans and rejects out-of-range cron fields", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockImplementation(async (_page = 1, _taskType?: string, search?: string) => {
      const all = [
        {
          id: "plan-night",
          taskType: "RECONCILIATION_SCAN",
          name: "夜间校验",
          schedule: "0 18 * * *",
          isEnabled: true,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "lib-1", name: "电影库" }],
          libraryCount: 1,
        },
        {
          id: "plan-def",
          taskType: "RECONCILIATION_SCAN",
          name: "默认校验",
          schedule: null,
          isEnabled: false,
          sourceType: "SYSTEM",
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "lib-2", name: "剧集库" }],
          libraryCount: 1,
        },
      ];
      const filtered = search ? all.filter((p) => p.name.includes(search)) : all;
      return { plans: filtered, total: filtered.length, page: 1, pageSize: 50 };
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [{ id: "lib-1", name: "电影库" }, { id: "lib-2", name: "剧集库" }],
    });
    const updatePlan = vi.spyOn(api, "updateAdminScheduledTaskPlan").mockResolvedValue({ plan: { id: "plan-night" } });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("默认校验"));
    });

    const searchInput = container.querySelector<HTMLInputElement>('input[aria-label="搜索执行计划或媒体库"]');
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(searchInput, "夜间");
      searchInput?.dispatchEvent(new Event("input", { bubbles: true }));
      await vi.waitFor(() => expect(container.querySelectorAll(".lux-registered-plan-row")).toHaveLength(1));
    });
    expect(container.querySelector(".lux-registered-task-list")?.textContent).not.toContain("默认校验");
    // Coverage in left nav stays 2/2 库 even while search narrowed plans to 1
    expect(container.querySelector(".lux-workbench-nav")?.textContent).toContain("2/2 库");

    // Out-of-range cron validation blocks submit before API call
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑夜间校验"]')?.click());
    const cronInput = document.querySelector<HTMLInputElement>('.lux-dialog input[aria-label="Cron 执行计划"]');
    for (const badCron of ["60 3 * * *", "0 25 * * *", "0 3 * * 8", "*/0 * * * *"]) {
      act(() => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(cronInput, badCron);
        cronInput?.dispatchEvent(new Event("input", { bubbles: true }));
      });
      expect(document.querySelector(".lux-plan-cron-preview.is-invalid")).not.toBeNull();
    }
    act(() => document.querySelector<HTMLButtonElement>('.lux-dialog button[type="submit"]')?.click());
    expect(updatePlan).not.toHaveBeenCalled();
  });

  it("allows deleting custom plans after confirmation while protecting default and global plans", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminScheduledTaskPlans").mockResolvedValue({
      plans: [
        {
          id: "plan-custom",
          taskType: "RECONCILIATION_SCAN",
          name: "夜间校验",
          schedule: "0 2 * * *",
          isEnabled: true,
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "library-1", name: "电影库" }],
          libraryCount: 1,
        },
        {
          id: "plan-default",
          taskType: "RECONCILIATION_SCAN",
          name: "默认校验",
          schedule: "0 3 * * 0",
          isEnabled: true,
          scopeType: "LIBRARY",
          isDefault: true,
          libraries: [{ id: "library-2", name: "剧集库" }],
          libraryCount: 1,
        },
        {
          id: "plan-global",
          taskType: "STRM_MEDIA_INFO",
          name: "STRM 信息",
          schedule: "0 4 * * *",
          isEnabled: true,
          scopeType: "GLOBAL",
          isDefault: true,
          libraries: [],
          libraryCount: 0,
        },
      ],
      total: 3,
      page: 1,
      pageSize: 50,
    });
    const deletePlan = vi.spyOn(api, "deleteAdminScheduledTaskPlan").mockResolvedValue(undefined);
    const confirmDelete = vi.spyOn(window, "confirm").mockReturnValue(true);
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("夜间校验"));
    });
    expect(container.querySelector('button[aria-label="删除夜间校验"]')).not.toBeNull();
    expect(container.querySelector('button[aria-label="删除默认校验"]')).toBeNull();
    expect(container.querySelector('button[aria-label="删除STRM 信息"]')).toBeNull();

    act(() => container.querySelector<HTMLButtonElement>('button[data-workbench-task="STRM_MEDIA_INFO"]')?.click());
    expect(container.textContent).toContain("STRM 信息");
    expect(container.querySelector('button[aria-label="删除STRM 信息"]')).toBeNull();

    act(() => container.querySelector<HTMLButtonElement>('button[data-workbench-task="RECONCILIATION_SCAN"]')?.click());
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="删除夜间校验"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(deletePlan).toHaveBeenCalledWith("plan-custom"));
    });
    expect(confirmDelete).toHaveBeenCalledWith(expect.stringContaining("媒体库将回到默认计划"));
  });

  it("returns to the previous available plan page after deleting its last item", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    let deleted = false;
    vi.spyOn(api, "adminScheduledTaskPlans").mockImplementation(async (page = 1) => {
      if (page === 2) {
        return deleted ? {
          plans: [],
          total: 50,
          page: 2,
          pageSize: 50,
        } : {
          plans: [{
            id: "plan-last",
            taskType: "RECONCILIATION_SCAN",
            name: "最后一个计划",
            schedule: "0 4 * * *",
            isEnabled: true,
            scopeType: "LIBRARY",
            isDefault: false,
            libraries: [{ id: "library-1", name: "电影库" }],
            libraryCount: 1,
          }],
          total: 51,
          page: 2,
          pageSize: 50,
        };
      }
      return {
        plans: [{
          id: "plan-first",
          taskType: "RECONCILIATION_SCAN",
          name: "第一页计划",
          schedule: "0 3 * * *",
          isEnabled: true,
          scopeType: "LIBRARY",
          isDefault: false,
          libraries: [{ id: "library-1", name: "电影库" }],
          libraryCount: 1,
        }],
        total: deleted ? 50 : 51,
        page: 1,
        pageSize: 50,
      };
    });
    vi.spyOn(api, "deleteAdminScheduledTaskPlan").mockImplementation(async () => {
      deleted = true;
    });
    vi.spyOn(window, "confirm").mockReturnValue(true);
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("第一页计划"));
    });
    const nextPage = container.querySelectorAll<HTMLButtonElement>(".lux-admin-pagination button")[1];
    act(() => nextPage?.click());
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("最后一个计划"));
    });

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="删除最后一个计划"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("第一页计划"));
    });
    expect(container.textContent).not.toContain("最后一个计划");
    expect(container.textContent).not.toContain("还没有执行计划");
  });

  it("separates registered tasks, runtime records, and redacted audit logs", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [{
      id: "scan-job-1",
      libraryId: "library-1",
      jobType: "INCREMENTAL_SCAN",
      status: "COMPLETED",
      processedCount: 1,
        totalCount: 1,
        createdAt: 1_700_000_001,
        startedAt: 1_700_000_001,
        finishedAt: 1_700_000_061,
    }] });
    const cancelMetadata = vi.spyOn(api, "cancelMetadataReidentify").mockResolvedValue(undefined);
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({
      jobs: [{
        id: "metadata-job-1",
        status: "RUNNING",
        mode: "REIDENTIFY",
        processedCount: 3,
        totalCount: 10,
        pendingCount: 2,
        error: null,
        createdAt: 1_700_000_000,
        libraryId: "library-1",
      }],
    });
    vi.spyOn(api, "adminLogs").mockResolvedValue({
      events: [{
        id: "audit-1",
        eventType: "METADATA_REIDENTIFY_STARTED",
        actorUsername: "admin",
        targetType: "library",
        targetId: "library-1",
        createdAt: 1_700_000_000,
      }],
    });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    expect(container.textContent).toContain("还没有注册任务");

    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.textContent).toContain("整库元数据匹配");
    expect(container.textContent).toContain("运行中");
    expect(container.textContent).toContain("低匹配 2 项");
    expect(container.textContent).toContain("总耗时：1 分钟");
    const metadataRow = [...container.querySelectorAll<HTMLElement>(".lux-admin-job-row")]
      .find((row) => row.textContent?.includes("整库元数据匹配"));
    expect(metadataRow?.textContent).not.toContain("总耗时");
    expect(container.querySelector<HTMLAnchorElement>('a[href="/libraries/library-1?metadataStatus=pending"]')).not.toBeNull();
    expect(container.textContent).toContain("完成时间");
    // 媒体库删除是一次性动作，进度与重试在媒体库页，不进入运行记录。
    expect(container.textContent).not.toContain("媒体库删除");
    expect(container.textContent).not.toContain("正在删除的媒体库");
    const runList = container.querySelector<HTMLElement>(".lux-admin-job-list");
    expect(runList?.textContent).toContain("媒体库：电影库");
    expect(runList?.textContent).not.toContain("library-1");
    const cancelButton = container.querySelector<HTMLButtonElement>('button[aria-label="取消任务"]');
    expect(cancelButton).not.toBeNull();
    act(() => cancelButton?.click());
    await act(async () => {
      await vi.waitFor(() => expect(cancelMetadata).toHaveBeenCalledWith("metadata-job-1"));
    });

    await openLogsTab("管理审计");
    expect(container.textContent).toContain("开始整库元数据匹配");
    expect(container.textContent).not.toContain("METADATA_REIDENTIFY_STARTED");
  });

  it("requests pending metadata counts only while the runtime records tab is open", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    const metadataJobs = vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(metadataJobs).toHaveBeenCalled());
      await vi.waitFor(() => expect(container.textContent).toContain("运行记录"));
    });
    expect(metadataJobs.mock.calls.map(([, options]) => options?.includePending ?? false)).toEqual([false]);

    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    await act(async () => {
      await vi.waitFor(() =>
        expect(metadataJobs.mock.calls.map(([, options]) => options?.includePending ?? false)).toContain(true),
      );
    });
  });

  it("shows per-item metadata failure details on demand", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({
      jobs: [{
        id: "metadata-job-failed",
        status: "COMPLETED_WITH_ISSUES",
        mode: "FILL_MISSING",
        processedCount: 2,
        totalCount: 2,
        error: "ITEM_ISSUES",
        createdAt: 1_700_000_000,
        libraryId: "library-1",
      }],
    });
    const getJob = vi.spyOn(api, "adminMetadataReidentifyJob").mockResolvedValue({
      job: {
        id: "metadata-job-failed",
        status: "COMPLETED_WITH_ISSUES",
        mode: "FILL_MISSING",
        processedCount: 2,
        totalCount: 2,
        error: "ITEM_ISSUES",
        createdAt: 1_700_000_000,
        libraryId: "library-1",
        items: [
          { jobId: "metadata-job-failed", itemId: "movie-1", status: "FAILED", candidateCount: 1, error: "METADATA_IMAGE_WRITE_FAILED", updatedAt: 1_700_000_001 },
          { jobId: "metadata-job-failed", itemId: "movie-2", status: "FAILED", candidateCount: 0, error: "TMDB_UNAVAILABLE", updatedAt: 1_700_000_002 },
          { jobId: "metadata-job-failed", itemId: "movie-no-candidates", status: "COMPLETED", candidateCount: 0, error: "NO_CANDIDATE", updatedAt: 1_700_000_002 },
          { jobId: "metadata-job-failed", itemId: "movie-ok", status: "COMPLETED", candidateCount: 1, error: null, updatedAt: 1_700_000_003 },
          { jobId: "metadata-job-failed", itemId: "movie-unsafe", status: "FAILED", candidateCount: 0, error: "/media/secret?token=abc", updatedAt: 1_700_000_004 },
        ],
      },
    });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    expect(container.textContent).not.toContain("部分条目处理失败");
    expect(container.textContent).not.toContain("失败原因");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="查看元数据仅补全问题详情"]')?.click();
      await vi.waitFor(() => expect(getJob).toHaveBeenCalledWith("metadata-job-failed"));
    });
    expect(container.textContent).toContain("失败原因");
    expect(container.textContent).toContain("部分条目处理失败");
    expect(container.textContent).toContain("问题条目 4 个");
    expect(container.textContent).toContain("图片下载或写回失败");
    expect(container.textContent).toContain("TMDb 服务暂时不可用");
    expect(container.textContent).toContain("没有找到匹配候选");
    expect(container.textContent).toContain("movie-1");
    expect(container.textContent).toContain("movie-no-candidates");
    expect(container.textContent).not.toContain("movie-ok");
    expect(container.textContent).not.toContain("/media/secret?token=abc");
    expect(container.textContent).toContain("未提供可识别的错误码");
  });

  it("exposes low-confidence item details on a completed metadata job", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({
      jobs: [{
        id: "metadata-job-low-confidence",
        status: "COMPLETED",
        mode: "FILL_MISSING",
        processedCount: 1,
        totalCount: 1,
        error: null,
        createdAt: 1_700_000_000,
        libraryId: "library-1",
      }],
    });
    const getJob = vi.spyOn(api, "adminMetadataReidentifyJob").mockResolvedValue({
      job: {
        id: "metadata-job-low-confidence",
        status: "COMPLETED",
        mode: "FILL_MISSING",
        processedCount: 1,
        totalCount: 1,
        error: null,
        createdAt: 1_700_000_000,
        libraryId: "library-1",
        items: [
          { jobId: "metadata-job-low-confidence", itemId: "episode-1", status: "COMPLETED", candidateCount: 2, error: "LOW_CONFIDENCE", updatedAt: 1_700_000_001 },
        ],
      },
    });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="查看元数据仅补全问题详情"]')?.click();
      await vi.waitFor(() => expect(getJob).toHaveBeenCalledWith("metadata-job-low-confidence"));
    });
    expect(container.textContent).toContain("问题条目 1 个");
    expect(container.textContent).toContain("找到 2 个候选，分数未达到自动匹配标准，已留待人工复核");
    expect(container.textContent).toContain("episode-1");
  });

  it("filters completed-with-issues runs without querying unsupported job endpoints", async () => {
    const unsupportedStatusError = (status?: string) => status === "COMPLETED_WITH_ISSUES"
      ? Promise.reject(new Error("任务状态无效"))
      : Promise.resolve({ jobs: [] });
    const scanJobs = vi.spyOn(api, "adminJobs").mockImplementation((status, filter) => filter?.hasPostprocessingIssues
      ? Promise.resolve({ jobs: [{ id: "scan-issues", libraryId: "library-1", jobType: "RECONCILE_LIBRARY", status: "COMPLETED", scanPhase: "IDLE", hasPostprocessingIssues: true, canRetry: true }] })
      : unsupportedStatusError(status));
    vi.spyOn(api, "adminStrmProbeJobs").mockImplementation(unsupportedStatusError);
    vi.spyOn(api, "adminChapterDetectionJobs").mockImplementation(unsupportedStatusError);
    vi.spyOn(api, "adminDanmakuMatchJobs").mockImplementation(unsupportedStatusError);
    vi.spyOn(api, "adminLibraryCoverJobs").mockImplementation(unsupportedStatusError);
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({
      jobs: [{
        id: "metadata-job-issues",
        status: "COMPLETED_WITH_ISSUES",
        mode: "FILL_MISSING",
        processedCount: 2,
        totalCount: 2,
        error: "ITEM_ISSUES",
        createdAt: 1_700_000_000,
        libraryId: "library-1",
      }],
    });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="运行记录状态"]')?.click());
    act(() => document.querySelector<HTMLButtonElement>('button[data-value="COMPLETED_WITH_ISSUES"]')?.click());

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已完成，有问题"));
    });
    expect(container.querySelector("h1")?.textContent).not.toBe("任务数据加载失败");
    expect(container.textContent).toContain("元数据仅补全");
    expect(container.textContent).toContain("索引已完成，后处理未完成");
    expect(container.textContent).not.toContain("部分条目处理失败");
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="查看元数据仅补全问题详情"]')?.click());
    expect(container.textContent).toContain("部分条目处理失败");
    expect(scanJobs).toHaveBeenCalledWith(undefined, { hasPostprocessingIssues: true });
  });

  it("shows historical scan issues, loads WARN reasons lazily, and refreshes after retry", async () => {
    const issue = { id: "scan-history", libraryId: "library-1", jobType: "RECONCILE_LIBRARY", status: "COMPLETED", scanPhase: "IDLE", hasPostprocessingIssues: true, canRetry: true, error: null };
    const processing = { ...issue, hasPostprocessingIssues: false, canRetry: false, scanPhase: "POSTPROCESSING" };
    const jobs = vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [issue] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    const events = vi.spyOn(api, "adminJobEvents").mockImplementation(async (_id, level) => ({
      total: 1, page: 1, pageSize: 20, events: [{ id: "reason", jobId: issue.id, level: level ?? "ERROR",
        eventCode: level === "WARN" ? "POSTPROCESSING_TARGET_ROOT_UNAVAILABLE" : "POSTPROCESSING_FAILED",
        message: "private path https://example.invalid/?token=secret", details: { token: "secret" }, createdAt: 1 }],
    }));
    const retry = vi.spyOn(api, "retryAdminJob").mockImplementation(async () => {
      jobs.mockResolvedValue({ jobs: [processing] });
      return { job: processing };
    });
    const queryClient = renderPage();
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    const oldEventsKey = ["admin", "job-events", issue.id, "previous-attempt"];
    queryClient.setQueryData(oldEventsKey, { events: ["old reason"] });
    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("已注册任务")); });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.textContent).toContain("索引已完成，后处理未完成");
    expect(container.querySelector(".lux-job-icon svg.lucide-triangle-alert")).not.toBeNull();
    expect(events).not.toHaveBeenCalled();
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="查看扫描后处理原因"]')?.click());
    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("媒体库路径不可用")); });
    expect(events).toHaveBeenCalledWith(issue.id, "WARN", { pageSize: 20 });
    expect(events).toHaveBeenCalledWith(issue.id, "ERROR", { pageSize: 20 });
    expect(container.textContent).not.toContain("token=secret");
    expect(container.textContent).not.toContain("private path");
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="重试任务"]')?.click());
    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("索引已完成，后处理进行中")); });
    expect(retry).toHaveBeenCalledWith(issue.id);
    expect(invalidate).toHaveBeenCalledWith({ queryKey: ["admin", "job-events", issue.id] });
    expect(queryClient.getQueryData(oldEventsKey)).toBeUndefined();
    expect(container.querySelector('button[aria-label="重试任务"]')).toBeNull();
    expect(container.textContent).not.toContain("媒体库路径不可用");
  });

  it.each(["missing", "unavailable"])("keeps scan retry available when reason logs are %s", async (mode) => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [{ id: "scan-issue", libraryId: "library-1", jobType: "RECONCILE_LIBRARY", status: "COMPLETED", scanPhase: "IDLE", hasPostprocessingIssues: true, canRetry: true, error: "POSTPROCESSING_FAILED" }] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    const events = vi.spyOn(api, "adminJobEvents");
    if (mode === "missing") events.mockResolvedValue({ events: [], total: 0, page: 1, pageSize: 20 });
    else events.mockRejectedValue(new Error("unavailable"));
    renderPage();
    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("已注册任务")); });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="查看扫描后处理原因"]')?.click());
    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain(mode === "missing" ? "未找到详细原因记录" : "原因记录读取失败")); });
    expect(container.textContent).toContain("未完成目标已保留");
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="重试任务"]')?.disabled).toBe(false);
  });

  it("honors server retry denial for completed, active, and conflicting scans", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [
      { id: "normal", libraryId: "library-1", jobType: "RECONCILE_LIBRARY", status: "COMPLETED", scanPhase: "IDLE", hasPostprocessingIssues: false, canRetry: false },
      { id: "active", libraryId: "library-1", jobType: "RECONCILE_LIBRARY", status: "COMPLETED", scanPhase: "POSTPROCESSING", hasPostprocessingIssues: false, canRetry: false },
      { id: "conflict", libraryId: "library-1", jobType: "RECONCILE_LIBRARY", status: "COMPLETED", scanPhase: "IDLE", hasPostprocessingIssues: true, canRetry: false },
      { id: "failed-conflict", libraryId: "library-1", jobType: "INCREMENTAL_SCAN", status: "FAILED", error: "WORKER_FAILED", canRetry: false },
    ] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();
    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("已注册任务")); });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.querySelectorAll(".lux-admin-job-row")).toHaveLength(4);
    expect(container.querySelector('button[aria-label="重试任务"]')).toBeNull();
    expect(container.querySelectorAll(".lux-job-status.status-completed-with-issues")).toHaveLength(1);
  });

  it("puts the newest runtime record first when timestamps are ISO strings", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [{
      id: "scan-job-1",
      libraryId: "library-1",
      jobType: "INCREMENTAL_SCAN",
      status: "COMPLETED",
      createdAt: "2026-08-15T09:00:00.000Z",
    }] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [{
      id: "metadata-job-1",
      libraryId: "library-1",
      status: "COMPLETED",
      mode: "REIDENTIFY",
      processedCount: 1,
      totalCount: 1,
      createdAt: "2026-08-15T10:00:00.000Z",
    }] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    const rows = [...container.querySelectorAll<HTMLElement>(".lux-admin-job-row")];
    expect(rows).toHaveLength(2);
    expect(rows[0]?.textContent).toContain("整库元数据匹配");
    expect(rows[1]?.textContent).toContain("实时增量扫描");
  });

  it("shows discovery progress and cancellation state immediately", async () => {
    const adminJobs = vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [{
      id: "scan-job-1",
      libraryId: "library-1",
      jobType: "RECONCILE_LIBRARY",
      status: "RUNNING",
      processedCount: 0,
      totalCount: 0,
      discoveryCompleted: false,
      cancelRequested: false,
      createdAt: 1_700_000_001,
    }] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [{ id: "library-1", name: "电影库" }] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.textContent).toContain("正在发现目录");
    expect(container.querySelector<HTMLElement>(".lux-job-progress.is-indeterminate")).not.toBeNull();
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="取消任务"]')).not.toBeNull();

    act(() => {
      root.unmount();
      container.remove();
    });
    adminJobs.mockResolvedValue({ jobs: [{
      id: "scan-job-1",
      libraryId: "library-1",
      jobType: "RECONCILE_LIBRARY",
      status: "RUNNING",
      processedCount: 0,
      totalCount: 10,
      discoveryCompleted: true,
      cancelRequested: true,
      createdAt: 1_700_000_001,
    }] });
    renderPage();
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.textContent).toContain("正在停止…");
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="正在取消任务"]')?.disabled).toBe(true);
  });

  it("does not show a completed percentage while discovery is still running", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [{
      id: "scan-job-discovery-complete-looking",
      libraryId: "library-1",
      jobType: "RECONCILE_LIBRARY",
      status: "RUNNING",
      processedCount: 10,
      totalCount: 10,
      discoveryCompleted: false,
      cancelRequested: false,
      createdAt: 1_700_000_001,
    }] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [{ id: "library-1", name: "电影库" }] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    expect(container.textContent).toContain("正在发现目录");
    expect(container.textContent).not.toContain("10 / 10");
    expect(container.querySelector<HTMLElement>(".lux-job-progress.is-indeterminate")).not.toBeNull();
  });

  it("uses processed media counts for full scans and preserves file progress for incremental scans", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [
      {
        id: "movie-scan",
        libraryId: "movie-library",
        jobType: "RECONCILE_LIBRARY",
        status: "RUNNING",
        processedMediaCount: 6,
        processedCount: 140,
        totalCount: 140,
        discoveryCompleted: true,
        createdAt: 1_700_000_004,
      },
      {
        id: "series-scan",
        libraryId: "series-library",
        jobType: "RECONCILE_LIBRARY",
        status: "RUNNING",
        processedMediaCount: 3,
        processedCount: 140,
        totalCount: 140,
        discoveryCompleted: true,
        createdAt: 1_700_000_003,
      },
      {
        id: "legacy-scan",
        libraryId: "legacy-library",
        jobType: "RECONCILE_LIBRARY",
        status: "RUNNING",
        processedCount: 140,
        totalCount: 140,
        discoveryCompleted: true,
        createdAt: 1_700_000_002,
      },
      {
        id: "incremental-scan",
        libraryId: "movie-library",
        jobType: "INCREMENTAL_SCAN",
        status: "RUNNING",
        processedCount: 2,
        totalCount: 10,
        discoveryCompleted: true,
        createdAt: 1_700_000_001,
      },
    ] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [
      { id: "movie-library", name: "电影库", kind: "MOVIE" },
      { id: "series-library", name: "剧集库", kind: "SERIES" },
      { id: "legacy-library", name: "旧版电影库", kind: "MOVIE" },
    ] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    const rows = [...container.querySelectorAll<HTMLElement>(".lux-admin-job-row")];
    const movieRow = rows.find((row) => row.textContent?.includes("电影库"));
    const seriesRow = rows.find((row) => row.textContent?.includes("剧集库"));
    const legacyRow = rows.find((row) => row.textContent?.includes("旧版电影库"));
    const incrementalRow = rows.find((row) => row.textContent?.includes("实时增量扫描"));
    expect(movieRow?.textContent).toContain("已处理 6 部电影");
    expect(movieRow?.textContent).not.toContain("140");
    expect(movieRow?.querySelector(".lux-job-progress.is-indeterminate")).not.toBeNull();
    expect(seriesRow?.textContent).toContain("已处理 3 部剧");
    expect(seriesRow?.textContent).not.toContain("140");
    expect(seriesRow?.querySelector(".lux-job-progress.is-indeterminate")).not.toBeNull();
    expect(legacyRow?.textContent).toContain("媒体进度不可用");
    expect(legacyRow?.textContent).not.toContain("140");
    expect(incrementalRow?.textContent).toContain("2 / 10");
    expect(incrementalRow?.querySelector(".lux-job-progress.is-indeterminate")).toBeNull();
  });

  it("does not present scan postprocessing as finally completed", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [{
      id: "scan-job-postprocessing",
      libraryId: "library-1",
      jobType: "RECONCILE_LIBRARY",
      status: "COMPLETED",
      processedCount: 1_000_000,
      totalCount: 1_000_000,
      discoveryCompleted: true,
      currentItem: "媒体探测",
      scanPhase: "POSTPROCESSING",
      createdAt: 1_700_000_001,
      startedAt: 1_700_000_001,
      finishedAt: 1_700_000_061,
    }] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [{ id: "library-1", name: "电影库" }] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    expect(container.textContent).toContain("索引已完成，后处理进行中");
    expect(container.textContent).toContain("当前：媒体探测");
    expect(container.textContent).toContain("未完成");
    expect(container.querySelector<HTMLElement>(".lux-job-status")?.textContent).toBe("后处理进行中");
    expect(container.querySelector<HTMLElement>(".lux-job-progress.is-indeterminate")).not.toBeNull();
  });

  it("shows STRM probe progress and can cancel the active job", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminStrmProbeJobs").mockResolvedValue({ jobs: [{
      id: "strm-job-1",
      operationId: "operation-1",
      libraryId: "library-1",
      status: "RUNNING",
      processedCount: 2,
      totalCount: 10,
      cancelRequested: false,
    }] });
    const cancelStrm = vi.spyOn(api, "cancelStrmProbeJob").mockResolvedValue(undefined);
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.textContent).toContain("STRM 媒体信息扫描");
    expect(container.textContent).toContain("STRM 媒体信息任务 · 媒体库：电影库");
    expect(container.textContent).toContain("2 / 10");
    expect(container.querySelector<HTMLElement>(".lux-job-progress span")?.getAttribute("style")).toContain("20%");

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="取消任务"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(cancelStrm).toHaveBeenCalledWith("strm-job-1"));
    });
  });

  it("shows STRM probe retry actions and its audit event label", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminStrmProbeJobs").mockResolvedValue({ jobs: [{
      id: "strm-job-failed",
      operationId: "operation-1",
      libraryId: "library-1",
      status: "FAILED",
      processedCount: 10,
      totalCount: 10,
      error: "STRM_MEDIA_INFO_FAILED",
    }] });
    const retryStrm = vi.spyOn(api, "retryStrmProbeJob").mockResolvedValue({ job: {
      id: "strm-job-retry",
      operationId: "operation-2",
      libraryId: "library-1",
      status: "PENDING",
      processedCount: 0,
      totalCount: 10,
    } });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [{
      id: "strm-audit-1",
      eventType: "STRM_PROBE_STARTED",
      targetType: "strm_probe_operation",
      createdAt: 1_700_000_000,
    }] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="重试任务"]')).not.toBeNull();
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="重试任务"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(retryStrm).toHaveBeenCalledWith("strm-job-failed"));
    });
    await openLogsTab("管理审计");
    expect(container.textContent).toContain("开始 STRM 媒体信息扫描");
  });

  it("includes chapter detection and danmaku jobs in the common run list", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminStrmProbeJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminChapterDetectionJobs").mockResolvedValue({ jobs: [{
      id: "chapter-job-1",
      libraryId: "library-1",
      pluginId: "org.lux.chapter",
      status: "RUNNING",
      processedCount: 1,
      totalCount: 4,
    }] });
    vi.spyOn(api, "adminDanmakuMatchJobs").mockResolvedValue({ jobs: [{
      id: "danmaku-job-1",
      libraryId: "library-1",
      status: "FAILED",
      processedCount: 4,
      totalCount: 4,
    }] });
    const cancelChapter = vi.spyOn(api, "cancelChapterDetection").mockResolvedValue(undefined);
    const retryDanmaku = vi.spyOn(api, "retryDanmakuMatch").mockResolvedValue({ job: {
      id: "danmaku-job-2",
      libraryId: "library-1",
      status: "PENDING",
      processedCount: 0,
      totalCount: 4,
    } });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    expect(container.textContent).toContain("片头片尾检测");
    expect(container.textContent).toContain("弹幕匹配");
    expect(container.textContent).toContain("1 / 4");
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="取消任务"]')?.click());
    await act(async () => await vi.waitFor(() => expect(cancelChapter).toHaveBeenCalledWith("chapter-job-1")));
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="重试任务"]')?.click());
    await act(async () => await vi.waitFor(() => expect(retryDanmaku).toHaveBeenCalledWith("danmaku-job-1")));
  });

  it("shows library names and readable metadata for system log events", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [{
      id: "event-1",
      actorUsername: "admin",
      eventType: "LIBRARY_UPDATED",
      targetType: "library",
      targetId: "library-1",
      metadata: { libraryId: "library-1", itemCount: 12, mode: "FULL", newJobId: "job-9", transcodingEnabled: true, scope: ["movies", "shows"] },
      createdAt: "2026-10-30T01:00:00.000Z",
    }] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    expect(container.querySelectorAll('button[role="tab"]')).toHaveLength(3);
    expect(container.querySelector(".lux-operations-summary")).not.toBeNull();

    await openLogsTab("管理审计");
    expect(container.querySelector(".lux-operations-summary")).toBeNull();
    expect(container.querySelector(".lux-operations-log-copy p")?.textContent).toContain("媒体库 · 电影库");
    expect(container.querySelector(".lux-operations-log-copy p")?.textContent).not.toContain("library-1");

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="展开日志详情"]')?.click());
    const details = container.querySelector<HTMLElement>(".lux-operations-log-details");
    expect(details).not.toBeNull();
    expect(details?.querySelector("pre")).toBeNull();
    const rows = [...(details?.querySelectorAll("li") ?? [])].map((item) => item.textContent);
    expect(rows).toEqual([
      "媒体库电影库",
      "条目数12",
      "模式FULL",
      "新任务job-9",
      "转码已启用是",
      "范围movies、shows",
    ]);
  });

  it("reads playback activity events as plain language with device details", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [
      {
        id: "event-start",
        actorUsername: "nanzi",
        eventType: "PLAYBACK_STARTED",
        targetType: "media_item",
        targetId: "01a0ef34-1572-7130-93b2-aaa0ebbf6098",
        metadata: { client: "Lux", deviceName: "Web", deviceType: "Web", state: "PLAYING", remoteIp: "10.0.0.2", itemTitle: "流浪地球" },
        createdAt: "2026-10-31T05:13:00.000Z",
      },
      {
        id: "event-stop",
        actorUsername: "nanzi",
        eventType: "PLAYBACK_STOPPED",
        targetType: "media_item",
        targetId: "01a0ef34-14dc-7352-90ad-d74dd4a71e40",
        metadata: { state: "STOPPED" },
        createdAt: "2026-10-31T05:13:00.000Z",
      },
    ] });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    await openLogsTab("管理审计");
    const rows = [...container.querySelectorAll<HTMLElement>(".lux-operations-log-row")];
    expect(rows[0].querySelector("strong")?.textContent).toBe("开始播放");
    expect(rows[0].querySelector(".lux-operations-log-copy p")?.textContent).toContain("媒体条目");
    expect(rows[0].querySelector(".lux-operations-log-copy p")?.textContent).toContain("流浪地球");
    expect(rows[0].querySelector(".lux-operations-log-copy p")?.textContent).toContain("设备 Web");
    expect(rows[0].querySelector(".lux-operations-log-copy p")?.textContent).not.toContain("01a0ef34-1572-7130-93b2-aaa0ebbf6098");
    expect(rows[1].querySelector("strong")?.textContent).toBe("停止播放");
    expect(rows[1].querySelector(".lux-operations-log-level")?.textContent).toBe("INFO");

    act(() => rows[0].querySelector<HTMLButtonElement>('button[aria-label="展开日志详情"]')?.click());
    const details = [...rows[0].querySelectorAll("li")].map((item) => item.textContent);
    expect(details).toEqual(["客户端Lux", "设备名Web", "设备类型Web", "状态播放中", "IP地址10.0.0.2", "条目名称流浪地球"]);
  });

  it("exports a selected UTC log date range from the system log tab", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    const exportLogs = vi.spyOn(api, "exportAdminLogs").mockResolvedValue(
      new Blob(["zip"], { type: "application/zip" }),
    );
    Object.defineProperty(URL, "createObjectURL", {
      configurable: true,
      value: vi.fn(() => "blob:lux-logs"),
    });
    Object.defineProperty(URL, "revokeObjectURL", {
      configurable: true,
      value: vi.fn(),
    });
    vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    renderPage(["/admin/jobs?tab=hex-logs"]);

    await vi.waitFor(
      async () => {
        await act(async () => {
          await Promise.resolve();
        });
        expect(container.querySelector<HTMLButtonElement>('button[aria-label="工具与导出"]')).not.toBeNull();
      },
      { timeout: 3000 },
    );
    expect(container.querySelector(".lux-operations-summary")).toBeNull();
    expect(container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(3)')?.getAttribute("aria-selected")).toBe("true");

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="工具与导出"]')?.click());
    await act(async () => {
      await vi.waitFor(() =>
        expect(document.body.querySelector<HTMLInputElement>('input[aria-label="日志起始日期"]')).not.toBeNull(),
      );
    });
    const from = document.body.querySelector<HTMLInputElement>('input[aria-label="日志起始日期"]');
    const to = document.body.querySelector<HTMLInputElement>('input[aria-label="日志结束日期"]');
    const exportButton = document.body.querySelector<HTMLButtonElement>('button[aria-label="导出日志 ZIP"]');
    expect(from).not.toBeNull();
    expect(to).not.toBeNull();
    expect(exportButton).not.toBeNull();

    await act(async () => {
      exportButton?.click();
      await vi.waitFor(() => expect(exportLogs).toHaveBeenCalledWith(from?.value, to?.value));
    });
    expect(document.body.textContent).toContain("日志已导出");

    act(() => {
      const valueSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      valueSetter?.call(from, to?.value);
      from?.dispatchEvent(new Event("input", { bubbles: true }));
      from?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(document.body.querySelector<HTMLButtonElement>('button[aria-label="导出日志文件"]')).not.toBeNull();
  });

  it("edits an existing registered task without exposing a task creation form", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    const updateSchedule = vi.spyOn(api, "updateAdminScheduledTask").mockResolvedValue({
      scheduledTask: {
        ownerType: "LIBRARY",
        ownerId: "library-1",
        ownerName: "电影库",
        taskType: "RECONCILIATION_SCAN",
        name: "全量校验媒体库",
        schedule: "0 * * * *",
        isEnabled: true,
      },
    });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({
      scheduledTasks: [{
        id: "LIBRARY:library-1:RECONCILIATION_SCAN",
        ownerType: "LIBRARY",
        ownerId: "library-1",
        ownerName: "电影库",
        taskType: "RECONCILIATION_SCAN",
        name: "全量校验媒体库",
        description: "按计划校验媒体库索引与文件系统的一致性。",
        sourceType: "SYSTEM",
        schedule: null,
        isEnabled: false,
      }],
      total: 1,
      page: 1,
      pageSize: 100,
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("全量校验媒体库"));
    });
    expect(container.textContent).toContain("系统注册");
    expect(container.textContent).toContain("未配置计划");
    expect(container.textContent).not.toContain("新增任务");

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑全量校验媒体库"]')?.click());
    const input = container.querySelector<HTMLInputElement>("input[id^='schedule-LIBRARY']");
    const enabled = container.querySelector<HTMLInputElement>("input[id^='enabled-LIBRARY']");
    expect(input).not.toBeNull();
    expect(enabled).not.toBeNull();
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "0 * * * *");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
      enabled?.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-registered-task-editor button[type='submit']")?.click();
      await vi.waitFor(() => expect(updateSchedule).toHaveBeenCalledWith({
        ownerType: "LIBRARY",
        ownerId: "library-1",
        taskType: "RECONCILIATION_SCAN",
        schedule: "0 * * * *",
        isEnabled: true,
      }));
    });
  });

  it("edits the global STRM task schedule without exposing a task toggle", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    const updateSchedule = vi.spyOn(api, "updateAdminScheduledTask").mockResolvedValue({
      scheduledTask: {
        ownerType: "GLOBAL",
        ownerId: "global",
        ownerName: "全局",
        taskType: "STRM_MEDIA_INFO",
        name: "STRM 媒体信息扫描",
        schedule: "0 4 * * *",
        isEnabled: true,
      },
    });
    const runScheduledTask = vi.spyOn(api, "runAdminScheduledTask").mockResolvedValue({ status: "ACCEPTED", taskType: "STRM_MEDIA_INFO" });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({
      scheduledTasks: [{
        id: "GLOBAL:global:STRM_MEDIA_INFO",
        ownerType: "GLOBAL",
        ownerId: "global",
        ownerName: "全局",
        taskType: "STRM_MEDIA_INFO",
        name: "STRM 媒体信息扫描",
        description: "按插件配置扫描选定媒体库的 STRM 外部媒体信息。",
        sourceType: "PLUGIN",
        pluginId: "org.lux.strm-media-info",
        schedule: "0 3 * * *",
        isEnabled: true,
      }],
      total: 1,
      page: 1,
      pageSize: 100,
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("STRM 媒体信息扫描"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑STRM 媒体信息扫描"]')?.click());
    const input = container.querySelector<HTMLInputElement>("input[id^='schedule-GLOBAL']");
    expect(input).not.toBeNull();
    expect(container.querySelector<HTMLInputElement>("input[id^='enabled-GLOBAL']")).toBeNull();
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "0 4 * * *");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-registered-task-editor button[type='submit']")?.click();
      await vi.waitFor(() => expect(updateSchedule).toHaveBeenCalledWith({
        ownerType: "GLOBAL",
        ownerId: "global",
        taskType: "STRM_MEDIA_INFO",
        schedule: "0 4 * * *",
        isEnabled: undefined,
      }));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="立即执行STRM 媒体信息扫描"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(runScheduledTask).toHaveBeenCalledWith({
        ownerType: "GLOBAL",
        ownerId: "global",
        taskType: "STRM_MEDIA_INFO",
      }));
    });
  });

  it("edits and runs the global danmaku task without exposing a task toggle", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    const updateSchedule = vi.spyOn(api, "updateAdminScheduledTask").mockResolvedValue({
      scheduledTask: {
        ownerType: "GLOBAL",
        ownerId: "global",
        ownerName: "全局",
        taskType: "DANMAKU_MATCH",
        name: "弹幕匹配",
        schedule: "0 2 * * *",
        isEnabled: true,
      },
    });
    const runScheduledTask = vi.spyOn(api, "runAdminScheduledTask").mockResolvedValue({ status: "ACCEPTED", taskType: "DANMAKU_MATCH" });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({
      scheduledTasks: [{
        id: "GLOBAL:global:DANMAKU_MATCH",
        ownerType: "GLOBAL",
        ownerId: "global",
        ownerName: "全局",
        taskType: "DANMAKU_MATCH",
        name: "弹幕匹配",
        description: "按插件配置匹配选定媒体库的弹幕。",
        sourceType: "PLUGIN",
        pluginId: "org.lux.danmaku",
        schedule: "0 6 * * *",
        isEnabled: true,
      }],
      total: 1,
      page: 1,
      pageSize: 100,
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("弹幕匹配"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑弹幕匹配"]')?.click());
    const input = container.querySelector<HTMLInputElement>("input[id^='schedule-GLOBAL']");
    expect(input).not.toBeNull();
    expect(container.querySelector<HTMLInputElement>("input[id^='enabled-GLOBAL']")).toBeNull();
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "0 2 * * *");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-registered-task-editor button[type='submit']")?.click();
      await vi.waitFor(() => expect(updateSchedule).toHaveBeenCalledWith({
        ownerType: "GLOBAL",
        ownerId: "global",
        taskType: "DANMAKU_MATCH",
        schedule: "0 2 * * *",
        isEnabled: undefined,
      }));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="立即执行弹幕匹配"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(runScheduledTask).toHaveBeenCalledWith({
        ownerType: "GLOBAL",
        ownerId: "global",
        taskType: "DANMAKU_MATCH",
      }));
    });
  });

  it("runs every registered task immediately through the common task worker", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    const runScheduledTask = vi.spyOn(api, "runAdminScheduledTask").mockImplementation(async (input) => ({ status: "ACCEPTED", taskType: input.taskType }));
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({
      scheduledTasks: [
        {
          id: "LIBRARY:library-1:RECONCILIATION_SCAN",
          ownerType: "LIBRARY",
          ownerId: "library-1",
          ownerName: "电影库",
          taskType: "RECONCILIATION_SCAN",
          name: "全量校验媒体库",
          description: "按计划校验媒体库索引与文件系统的一致性。",
          sourceType: "SYSTEM",
          schedule: null,
          isEnabled: false,
        },
        {
          id: "LIBRARY:library-1:METADATA_PARSE",
          ownerType: "LIBRARY",
          ownerId: "library-1",
          ownerName: "电影库",
          taskType: "METADATA_PARSE",
          name: "元数据刮削",
          description: "解析本地元数据，并在已配置时调用刮削插件补全内容。",
          sourceType: "SYSTEM",
          schedule: null,
          isEnabled: false,
        },
        {
          id: "LIBRARY:library-1:AUTO_LIBRARY_COVER",
          ownerType: "LIBRARY",
          ownerId: "library-1",
          ownerName: "电影库",
          taskType: "AUTO_LIBRARY_COVER",
          name: "自动生成媒体库封面",
          description: "首次达到至少 9 张海报后生成媒体库封面。",
          sourceType: "SYSTEM",
          schedule: null,
          isEnabled: false,
        },
      ],
      total: 3,
      page: 1,
      pageSize: 100,
    });
    const queryClient = renderPage();
    queryClient.setQueryData(queryKeys.home, { libraries: [] });
    queryClient.setQueryData(queryKeys.libraries, { libraries: [] });
    const adminLibraryCallsBeforeRun = vi.mocked(api.adminLibraries).mock.calls.length;

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("元数据刮削"));
    });

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="立即执行全量校验媒体库"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(runScheduledTask).toHaveBeenCalledWith({ ownerType: "LIBRARY", ownerId: "library-1", taskType: "RECONCILIATION_SCAN" }));
    });

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="立即执行元数据刮削"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(runScheduledTask).toHaveBeenCalledWith({ ownerType: "LIBRARY", ownerId: "library-1", taskType: "METADATA_PARSE" }));
    });

    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="立即执行自动生成媒体库封面"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(runScheduledTask).toHaveBeenCalledWith({ ownerType: "LIBRARY", ownerId: "library-1", taskType: "AUTO_LIBRARY_COVER" }));
    });
    await vi.waitFor(() => {
      expect(queryClient.getQueryState(queryKeys.home)?.isInvalidated).toBe(true);
      expect(queryClient.getQueryState(queryKeys.libraries)?.isInvalidated).toBe(true);
      expect(vi.mocked(api.adminLibraries).mock.calls.length).toBeGreaterThan(adminLibraryCallsBeforeRun);
    });
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="编辑自动生成媒体库封面"]')).not.toBeNull();
  });

  it("renders scheme A compact runs table with on-demand error details behind the details button", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({
      jobs: [
        {
          id: "run-active",
          libraryId: "library-1",
          jobType: "INCREMENTAL_SCAN",
          status: "RUNNING",
          processedCount: 2,
          totalCount: 10,
          discoveryCompleted: true,
          currentItem: "Movies/Dune.mkv",
          createdAt: 1_700_000_300,
        },
        {
          id: "run-completed",
          libraryId: "library-1",
          jobType: "RECONCILE_LIBRARY",
          status: "COMPLETED",
          processedMediaCount: 12,
          startedAt: 1_700_000_000,
          finishedAt: 1_700_000_045,
          createdAt: 1_700_000_200,
        },
        {
          id: "run-failed",
          libraryId: "library-1",
          jobType: "INCREMENTAL_SCAN",
          status: "FAILED",
          error: "WORKER_FAILED",
          createdAt: 1_700_000_100,
        },
      ],
    });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());

    expect(container.querySelector(".lux-operations-runs-note")).not.toBeNull();
    expect(container.querySelector("table.lux-runs-table")).not.toBeNull();
    const rows = [...container.querySelectorAll<HTMLElement>(".lux-admin-job-row")];
    expect(rows).toHaveLength(3);

    expect(rows[0].querySelector(".lux-job-icon.is-active")).not.toBeNull();
    expect(rows[0].querySelector(".lux-admin-job-library")?.textContent).toContain("电影库");
    expect(rows[0].querySelector(".lux-admin-job-progress-pct")?.textContent).toBe("20%");

    expect(rows[1].querySelector(".lux-job-icon.is-completed")).not.toBeNull();
    expect(rows[1].textContent).toContain("总耗时：45 秒");

    expect(rows[2].querySelector(".lux-job-icon.is-failed")).not.toBeNull();
    expect(container.textContent).not.toContain("失败原因");

    const detailsToggle = rows[2].querySelector<HTMLButtonElement>('button[aria-label="查看实时增量扫描问题详情"]');
    expect(detailsToggle).not.toBeNull();
    await act(async () => { detailsToggle!.click(); });
    expect(container.querySelector(".lux-admin-job-detail-row")?.textContent).toContain("失败原因");
  });

  it("filters system logs by localized event labels, target types, library names, and item/device metadata", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({
      events: [
        {
          id: "audit-meta",
          eventType: "METADATA_EDITED",
          actorUsername: "admin",
          targetType: "media_item",
          targetId: "item-99",
          metadata: { libraryId: "library-1", itemTitle: "沙丘 2" },
          createdAt: 1_700_000_200,
        },
        {
          id: "audit-device",
          eventType: "USER_DEVICE_DELETED",
          actorUsername: "admin",
          targetType: "device",
          targetId: "dev-1",
          metadata: { deviceName: "客厅 Apple TV" },
          createdAt: 1_700_000_100,
        },
      ],
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已注册任务"));
    });
    await openLogsTab("管理审计");
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("编辑元数据"));
    });

    const searchInput = container.querySelector<HTMLInputElement>('input[aria-label="搜索系统日志"]');
    expect(searchInput).not.toBeNull();
    for (const [query, expected, hidden] of [
      ["编辑元数据", "沙丘 2", "客厅 Apple TV"],
      ["电影库", "编辑元数据", "客厅 Apple TV"],
      ["沙丘 2", "编辑元数据", "客厅 Apple TV"],
      ["Apple TV", "客厅 Apple TV", "沙丘 2"],
    ] as const) {
      act(() => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(searchInput, query);
        searchInput!.dispatchEvent(new Event("input", { bubbles: true }));
      });
      expect(container.textContent).toContain(expected);
      expect(container.textContent).not.toContain(hidden);
    }
  });

  it("quick-assigns plans spanning >50 pages, invalidates all plan pages, clears empty-plan notice on row delete/edit, and blocks closing PlanEditorDialog while pending", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    const page1Plans = Array.from({ length: 50 }, (_, index) => ({
      id: `plan-p1-${index + 1}`,
      taskType: "RECONCILIATION_SCAN",
      name: `第一页计划 ${index + 1}`,
      schedule: "0 2 * * *",
      isEnabled: true,
      sourceType: "SYSTEM",
      scopeType: "LIBRARY" as const,
      isDefault: index === 0,
      libraries: index === 0 ? [{ id: "lib-1", name: "电影库" }] : [],
      libraryCount: index === 0 ? 1 : 0,
    }));
    const page2Solo = {
      id: "plan-p2-solo",
      taskType: "RECONCILIATION_SCAN",
      name: "第二页独享计划",
      schedule: "0 3 * * *",
      isEnabled: true,
      sourceType: "SYSTEM",
      scopeType: "LIBRARY" as const,
      isDefault: false,
      libraries: [{ id: "lib-2", name: "剧集库" }],
      libraryCount: 1,
    };
    const page2Target = {
      id: "plan-p2-target",
      taskType: "RECONCILIATION_SCAN",
      name: "第二页目标计划",
      schedule: "0 4 * * *",
      isEnabled: true,
      sourceType: "SYSTEM",
      scopeType: "LIBRARY" as const,
      isDefault: false,
      libraries: [{ id: "lib-3", name: "纪录片库" }],
      libraryCount: 1,
    };
    vi.spyOn(api, "adminScheduledTaskPlans").mockImplementation(async (page = 1) => (
      page === 2
        ? { plans: [page2Solo, page2Target], total: 52, page: 2, pageSize: 50 }
        : { plans: page1Plans, total: 52, page: 1, pageSize: 50 }
    ));
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [
        { id: "lib-1", name: "电影库" },
        { id: "lib-2", name: "剧集库" },
        { id: "lib-3", name: "纪录片库" },
      ],
    });
    let resolveEditSave: (() => void) | undefined;
    const updatePlan = vi.spyOn(api, "updateAdminScheduledTaskPlan")
      .mockResolvedValueOnce({ plan: { id: "plan-p2-target" } })
      .mockImplementationOnce(() => new Promise((resolve) => {
        resolveEditSave = () => resolve({ plan: { id: "plan-p2-target" } });
      }));
    vi.spyOn(api, "deleteAdminScheduledTaskPlan").mockResolvedValue(undefined);
    vi.spyOn(window, "confirm").mockReturnValue(true);
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });

    const queryClient = renderPage();
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("第一页计划 1"));
    });

    // Navigate to page 2 (52 plans total > 50)
    const nextPage = container.querySelectorAll<HTMLButtonElement>(".lux-admin-pagination button")[1];
    act(() => nextPage?.click());
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("第二页独享计划"));
    });

    // Quick-assign lib-2 from plan-p2-solo to plan-p2-target (both live on page 2 while page 1 has 50 items)
    const seriesAssign = container.querySelector<HTMLButtonElement>('button[role="combobox"][aria-label="剧集库 所属计划"]');
    expect(seriesAssign).not.toBeNull();
    await act(async () => seriesAssign?.click());
    await act(async () => document.querySelector<HTMLButtonElement>('[role="option"][data-value="plan-p2-target"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(updatePlan).toHaveBeenCalledWith("plan-p2-target", {
        libraryIds: ["lib-3", "lib-2"],
      }));
    });
    expect(container.textContent).not.toContain("目标执行计划不存在");
    expect(container.textContent).toContain("「第二页独享计划」已没有关联媒体库");

    // Deleting the emptied row clears the empty-plan warning and invalidates all plan pages
    invalidate.mockClear();
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="删除第二页独享计划"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).not.toContain("「第二页独享计划」已没有关联媒体库"));
    });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: queryKeys.adminScheduledTaskPlansRoot });

    // Editing plan-p2-target: dialog cannot be closed while submission is pending, and invalidates all pages on success
    invalidate.mockClear();
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="编辑第二页目标计划"]')?.click());
    const dialog = document.querySelector<HTMLElement>('.lux-dialog[role="dialog"]');
    expect(dialog).not.toBeNull();
    act(() => dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.click());
    await vi.waitFor(() => expect(dialog?.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(true));

    const cancelBtn = [...(dialog?.querySelectorAll<HTMLButtonElement>("button") ?? [])].find((btn) => btn.textContent?.trim() === "取消");
    expect(cancelBtn?.disabled).toBe(true);
    act(() => {
      cancelBtn?.click();
      dialog?.querySelector<HTMLButtonElement>('button[aria-label="关闭"]')?.click();
      dialog?.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
      document.querySelector<HTMLElement>(".lux-dialog-backdrop")?.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
    });
    expect(document.querySelector('.lux-dialog[role="dialog"]')).not.toBeNull();

    await act(async () => {
      resolveEditSave?.();
      await vi.waitFor(() => expect(document.querySelector('.lux-dialog[role="dialog"]')).toBeNull());
    });
    expect(invalidate).toHaveBeenCalledWith({ queryKey: queryKeys.adminScheduledTaskPlansRoot });
  });

  it("keeps global KPI summary cards unpolluted when filtering runtime records by status and switching tabs", async () => {
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({ scheduledTasks: [], total: 0 });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminJobs").mockImplementation(async (status) => {
      const jobs = [
        { id: "scan-run", libraryId: "library-1", jobType: "INCREMENTAL_SCAN", status: "RUNNING", createdAt: 1_700_000_300 },
        { id: "scan-fail", libraryId: "library-1", jobType: "INCREMENTAL_SCAN", status: "FAILED", error: "WORKER_FAILED", createdAt: 1_700_000_200 },
        { id: "scan-done", libraryId: "library-1", jobType: "INCREMENTAL_SCAN", status: "COMPLETED", createdAt: 1_700_000_100 },
      ];
      return { jobs: status ? jobs.filter((job) => job.status === status) : jobs };
    });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    renderPage();

    const kpiValue = (label: string) => {
      const stat = [...container.querySelectorAll<HTMLElement>(".lux-operations-stat")]
        .find((node) => node.querySelector("small")?.textContent === label);
      return stat?.querySelector("strong")?.textContent;
    };

    await act(async () => {
      await vi.waitFor(() => expect(kpiValue("正在运行")).toBe("1"));
    });
    expect(kpiValue("失败记录")).toBe("1");

    // Switch to Runs tab and filter to COMPLETED only
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(2)')?.click());
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="运行记录状态"]')?.click());
    act(() => document.querySelector<HTMLButtonElement>('button[data-value="COMPLETED"]')?.click());

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelectorAll(".lux-admin-job-row")).toHaveLength(1));
    });
    expect(kpiValue("正在运行")).toBe("1");
    expect(kpiValue("失败记录")).toBe("1");

    // Switch to Logs tab: KPI summary cards hide to give logs full height, and returning to task tabs keeps KPIs 1 and 1
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(3)')?.click());
    expect(container.querySelector(".lux-operations-summary")).toBeNull();
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(1)')?.click());
    expect(kpiValue("正在运行")).toBe("1");
    expect(kpiValue("失败记录")).toBe("1");
  });

  it("generates unique input IDs across registered task rows without IDs and resets row errors on edit or cancel", async () => {
    vi.spyOn(api, "adminJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminMetadataReidentifyJobs").mockResolvedValue({ jobs: [] });
    vi.spyOn(api, "adminLogs").mockResolvedValue({ events: [] });
    vi.spyOn(api, "adminScheduledTasks").mockResolvedValue({
      scheduledTasks: [
        {
          ownerType: "LIBRARY",
          ownerId: "lib-a",
          ownerName: "电影库 A",
          taskType: "RECONCILIATION_SCAN",
          name: "全量校验 A",
          sourceType: "SYSTEM",
          schedule: "0 2 * * *",
          isEnabled: true,
        },
        {
          ownerType: "LIBRARY",
          ownerId: "lib-b",
          ownerName: "电影库 B",
          taskType: "RECONCILIATION_SCAN",
          name: "全量校验 B",
          sourceType: "SYSTEM",
          schedule: "0 3 * * *",
          isEnabled: true,
        },
      ],
      total: 2,
      page: 1,
      pageSize: 100,
    });
    vi.spyOn(api, "updateAdminScheduledTask").mockRejectedValueOnce(new Error("Cron 保存失败"));
    vi.spyOn(api, "runAdminScheduledTask").mockRejectedValueOnce(new Error("立即执行失败"));
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("全量校验 A"));
    });

    // Trigger run-now error on row A, then opening edit clears the stale run-now error
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="立即执行全量校验 A"]')?.click();
      await vi.waitFor(() => expect(container.textContent).toContain("立即执行失败"));
    });
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="编辑全量校验 A"]')?.click();
      container.querySelector<HTMLButtonElement>('button[aria-label="编辑全量校验 B"]')?.click();
    });
    expect(container.textContent).not.toContain("立即执行失败");

    // Both open rows have distinct schedule/enabled DOM IDs even though task.id is absent and taskType matches
    const scheduleInputs = [...container.querySelectorAll<HTMLInputElement>('.lux-registered-task-editor input[id^="schedule-"]')];
    const enabledInputs = [...container.querySelectorAll<HTMLInputElement>('.lux-registered-task-editor input[id^="enabled-"]')];
    expect(scheduleInputs).toHaveLength(2);
    expect(new Set(scheduleInputs.map((node) => node.id)).size).toBe(2);
    expect(enabledInputs).toHaveLength(2);
    expect(new Set(enabledInputs.map((node) => node.id)).size).toBe(2);

    // Save failure on row A clears when editing input or cancelling & reopening
    await act(async () => {
      container.querySelector<HTMLButtonElement>('.lux-registered-task-editor button[type="submit"]')?.click();
      await vi.waitFor(() => expect(container.textContent).toContain("Cron 保存失败"));
    });
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="取消编辑任务"]')?.click();
    });
    act(() => {
      container.querySelector<HTMLButtonElement>('button[aria-label="编辑全量校验 A"]')?.click();
    });
    expect(container.textContent).not.toContain("Cron 保存失败");
  });

  async function openLogsTab(channelLabel?: string) {
    act(() => container.querySelector<HTMLButtonElement>('button[role="tab"]:nth-child(3)')?.click());
    await vi.waitFor(
      async () => {
        await act(async () => {
          await Promise.resolve();
        });
        expect(container.querySelector<HTMLButtonElement>('button[aria-label="工具与导出"]')).not.toBeNull();
      },
      { timeout: 3000 },
    );
    if (channelLabel) {
      const channelButton = [...container.querySelectorAll<HTMLButtonElement>("button")].find((button) =>
        button.textContent?.includes(channelLabel),
      );
      expect(channelButton).toBeDefined();
      act(() => channelButton?.click());
    }
  }

  function renderPage(initialEntries?: string[]) {
    container = document.createElement("div");
    document.body.append(container);
    if (!vi.isMockFunction(api.adminLibraries)) {
      vi.spyOn(api, "adminLibraries").mockResolvedValue({
        libraries: [{
          id: "library-1",
          name: "电影库",
          kind: "MOVIE",
          isEnabled: true,
          realtimeWatchEnabled: true,
          realtimeMetadataAutoMatchEnabled: false,
          roots: [],
        }],
      });
    }
    if (!vi.isMockFunction(api.adminStrmProbeJobs)) {
      vi.spyOn(api, "adminStrmProbeJobs").mockResolvedValue({ jobs: [] });
    }
    if (!vi.isMockFunction(api.adminChapterDetectionJobs)) {
      vi.spyOn(api, "adminChapterDetectionJobs").mockResolvedValue({ jobs: [] });
    }
    if (!vi.isMockFunction(api.adminDanmakuMatchJobs)) {
      vi.spyOn(api, "adminDanmakuMatchJobs").mockResolvedValue({ jobs: [] });
    }
    if (!vi.isMockFunction(api.adminLibraryCoverJobs)) {
      vi.spyOn(api, "adminLibraryCoverJobs").mockResolvedValue({ jobs: [] });
    }
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={initialEntries}>
            <AdminOperationsPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    return queryClient;
  }
});
