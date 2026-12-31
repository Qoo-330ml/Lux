// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminUserSettingsPage } from "../src/features/admin/AdminUserManagementPage";
import { api } from "../src/lib/api/client";
import type { AdminSettings } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("AdminUserSettingsPage retention settings", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("loads the configured value and saves a valid retention period", async () => {
    const queryClient = renderPage(30);
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings(14));
    await waitForInput();

    const input = findInput();
    expect(input.value).toBe("30");
    expect(container.textContent).toContain("只影响之后移入回收站的账号");
    expect(container.querySelector('input[aria-label="活动记录保留天数"]')).toBeTruthy();
    expect(findActivityInput().value).toBe("7");

    await act(async () => {
      changeInput(input, "14");
      findButton("保存保留期限").click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith({ userDeletionGraceDays: 14 }));
    });

    expect(container.querySelector('[role="status"]')?.textContent).toBe("删除宽限期已保存。");
    expect(queryClient.getQueryData<AdminSettings>(["admin", "settings"])?.userDeletionGraceDays).toBe(14);
  });

  it("defaults to seven days and prevents values outside the supported range", async () => {
    renderPage(undefined);
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings(7));
    await waitForInput();

    const input = findInput();
    expect(input.value).toBe("7");
    await act(async () => changeInput(input, "0"));
    expect(findButton("保存保留期限").disabled).toBe(true);
    expect(update).not.toHaveBeenCalled();
  });

  it("keeps the form available and reports a save failure", async () => {
    renderPage(20);
    const update = vi.spyOn(api, "updateAdminSettings").mockRejectedValue(new Error("网络错误"));
    await waitForInput();

    await act(async () => {
      changeInput(findInput(), "21");
      findButton("保存保留期限").click();
      await vi.waitFor(() => expect(update).toHaveBeenCalled());
      await vi.waitFor(() => expect(container.querySelector('[role="alert"]')?.textContent).toContain("网络错误"));
    });
    expect(findInput().disabled).toBe(false);
  });

  it("loads and saves the configured activity retention period", async () => {
    const queryClient = renderPage(30, 120);
    const update = vi.spyOn(api, "updateAdminSettings").mockResolvedValue(settings(30, 60));
    await waitForActivityInput();

    const input = findActivityInput();
    expect(input.value).toBe("120");
    const saveButton = findButton("保存活动保留期限");
    expect(saveButton.disabled).toBe(true);
    await act(async () => {
      changeInput(input, "0");
    });
    expect(saveButton.disabled).toBe(true);
    await act(async () => {
      changeInput(input, "3651");
    });
    expect(saveButton.disabled).toBe(true);
    await act(async () => {
      changeInput(input, "60");
      saveButton.click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith({ userActivityRetentionDays: 60 }));
    });

    expect(container.querySelector('[role="status"]')?.textContent).toBe("活动记录保留期限已保存。");
    expect(queryClient.getQueryData<AdminSettings>(["admin", "settings"])?.userActivityRetentionDays).toBe(60);
  });

  it("keeps the activity retention form available and reports save failures", async () => {
    renderPage(7, 90);
    const update = vi.spyOn(api, "updateAdminSettings").mockRejectedValue(new Error("网络错误"));
    await waitForActivityInput();

    await act(async () => {
      changeInput(findActivityInput(), "91");
      findButton("保存活动保留期限").click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith({ userActivityRetentionDays: 91 }));
      await vi.waitFor(() => expect(container.querySelector('[role="alert"]')?.textContent).toContain("网络错误"));
    });
    expect(findActivityInput().disabled).toBe(false);
  });

  it("shows clear inline validation feedback and offers retry when retention settings fail to load", async () => {
    vi.spyOn(api, "adminGlobalAccessBlacklistRules").mockResolvedValue({ rules: [], page: 1, pageSize: 20, totalCount: 0 });
    const load = vi.spyOn(api, "adminSettings")
      .mockRejectedValueOnce(new Error("保留设置读取超时"))
      .mockResolvedValue(settings(14, 30));
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => root.render(
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={["/admin/users/settings?section=retention"]}>
          <AdminUserSettingsPage />
        </MemoryRouter>
      </QueryClientProvider>,
    ));

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector('[role="alert"]')?.textContent).toContain("保留设置读取超时"));
    });
    await act(async () => {
      findButton("重试").click();
      await vi.waitFor(() => expect(load).toHaveBeenCalledTimes(2));
      await vi.waitFor(() => expect(container.querySelector('input[aria-label="删除账号保留天数"]')).toBeTruthy());
    });

    await act(async () => {
      changeInput(findInput(), "0");
    });
    expect(container.querySelector('.lux-admin-user-playback-validation[role="alert"]')?.textContent)
      .toContain("请输入 1–3650 之间的整数天数");
    expect(findInput().getAttribute("aria-invalid")).toBe("true");

    await act(async () => {
      changeInput(findInput(), "14");
      changeInput(findActivityInput(), "4000");
    });
    expect(container.querySelector('.lux-admin-user-playback-validation[role="alert"]')?.textContent)
      .toContain("请输入 1–3650 之间的整数天数");
    expect(findActivityInput().getAttribute("aria-invalid")).toBe("true");
  });

  function renderPage(userDeletionGraceDays: number | undefined, userActivityRetentionDays?: number) {
    vi.spyOn(api, "adminGlobalAccessBlacklistRules").mockResolvedValue({ rules: [], page: 1, pageSize: 20, totalCount: 0 });
    vi.spyOn(api, "adminSettings").mockResolvedValue(settings(userDeletionGraceDays, userActivityRetentionDays));
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => root.render(
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={["/admin/users/settings?section=retention"]}>
          <AdminUserSettingsPage />
        </MemoryRouter>
      </QueryClientProvider>,
    ));
    return queryClient;
  }

  async function waitForInput() {
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector('input[aria-label="删除账号保留天数"]')).toBeTruthy());
    });
  }

  async function waitForActivityInput() {
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector('input[aria-label="活动记录保留天数"]')).toBeTruthy());
    });
  }

  function findInput() {
    const input = container.querySelector<HTMLInputElement>('input[aria-label="删除账号保留天数"]');
    expect(input).toBeTruthy();
    return input!;
  }

  function findActivityInput() {
    const input = container.querySelector<HTMLInputElement>('input[aria-label="活动记录保留天数"]');
    expect(input).toBeTruthy();
    return input!;
  }

  function findButton(label: string) {
    const button = [...container.querySelectorAll<HTMLButtonElement>("button")].find((item) => item.textContent?.includes(label));
    expect(button, `button containing ${label}`).toBeTruthy();
    return button!;
  }

  function changeInput(input: HTMLInputElement, value: string) {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  }
});

function settings(userDeletionGraceDays?: number, userActivityRetentionDays?: number): AdminSettings {
  return { userDeletionGraceDays, userActivityRetentionDays } as AdminSettings;
}
