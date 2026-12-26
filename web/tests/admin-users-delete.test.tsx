// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminUsersPage } from "../src/features/admin/AdminUsersPage";
import { api } from "../src/lib/api/client";
import type { AdminSettings } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("AdminUsersPage user actions", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("shows the user list before library access options finish loading", async () => {
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }] });
    vi.spyOn(api, "adminLibraries").mockReturnValue(new Promise(() => {}));
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("观众"));
    });

    expect(container.querySelector(".lux-admin-page-state")).toBeNull();
    expect(container.querySelector(".lux-users-row")).toBeTruthy();
  });

  it("confirms before disabling and refreshes the list", async () => {
    const list = vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const disable = vi.spyOn(api, "disableAdminUser").mockResolvedValue({ user: {
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: true, isAdmin: false,
    } });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    renderPage();

    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("观众")); });
    openRowMenu();
    const button = container.querySelector<HTMLButtonElement>('button[aria-label="禁用观众账户"]');
    act(() => button?.click());
    expect(container.querySelector(".lux-users-menu")).toBeNull();
    expect(confirm).toHaveBeenCalledWith("确定要禁用账户“观众”吗？账户数据会保留，但用户将无法登录。");
    expect(disable).not.toHaveBeenCalled();

    confirm.mockReturnValue(true);
    openRowMenu();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="禁用观众账户"]')?.click();
      await vi.waitFor(() => expect(disable).toHaveBeenCalledWith("user-1"));
      await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    });
  });

  it("shows an enable button for disabled users and restores login", async () => {
    const list = vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: true,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const update = vi.spyOn(api, "updateAdminUser").mockResolvedValue({ user: {
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false,
    } });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    renderPage();

    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("观众")); });
    openRowMenu();
    const button = container.querySelector<HTMLButtonElement>('button[aria-label="启用观众账户"]');
    expect(button).toBeTruthy();
    expect(button?.textContent).toContain("启用");
    expect(container.querySelector('button[aria-label="禁用观众账户"]')).toBeNull();
    act(() => button?.click());
    expect(container.querySelector(".lux-users-menu")).toBeNull();
    expect(confirm).toHaveBeenCalledWith("确定要启用账户“观众”吗？账户将恢复登录。");
    expect(update).not.toHaveBeenCalled();

    confirm.mockReturnValue(true);
    openRowMenu();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="启用观众账户"]')?.click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith("user-1", { isDisabled: false }));
      await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    });
  });

  it("shows a text disable button for enabled users", async () => {
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "disableAdminUser").mockResolvedValue({ user: {
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: true,
      isAdmin: false,
    } });
    renderPage();

    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("观众")); });
    openRowMenu();
    const button = container.querySelector<HTMLButtonElement>('button[aria-label="禁用观众账户"]');
    expect(button?.textContent).toContain("禁用");
  });

  it("confirms before moving a user into the recycle bin and refreshes the list", async () => {
    const list = vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const remove = vi.spyOn(api, "deleteAdminUser").mockResolvedValue({ user: {
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: true,
      isAdmin: false, deletedAt: 1_800_000_000, deletionPurgeAt: 1_800_604_800,
    } });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    renderPage(14);

    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("观众")); });
    openRowMenu();
    const button = container.querySelector<HTMLButtonElement>('button[aria-label="删除观众账户"]');
    await act(async () => { await vi.waitFor(() => expect(button?.title).toBe("移入回收站，保留 14 天")); });
    act(() => button?.click());
    expect(container.querySelector(".lux-users-menu")).toBeNull();
    expect(confirm).toHaveBeenCalledWith("确定将账户“观众”移入回收站吗？账号会保留 14 天，你可以在期限内恢复。");
    expect(remove).not.toHaveBeenCalled();

    confirm.mockReturnValue(true);
    openRowMenu();
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="删除观众账户"]')?.click();
      await vi.waitFor(() => expect(remove).toHaveBeenCalledWith("user-1"));
      await vi.waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    });
  });

  it("shows a delete failure", async () => {
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }] });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "deleteAdminUser").mockRejectedValue(new Error("最后一个管理员不能删除"));
    vi.spyOn(window, "confirm").mockReturnValue(true);
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("观众"));
    });
    openRowMenu();
    act(() => container.querySelector<HTMLButtonElement>('button[aria-label="删除观众账户"]')?.click());
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector('[role="alert"]')?.textContent).toContain("删除失败：最后一个管理员不能删除"));
    });
  });

  it("shows recycle-bin entries in the mobile card list", async () => {
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: true,
      isAdmin: false, deletedAt: 1_800_000_000, deletionPurgeAt: 1_800_604_800,
    }], totalCount: 1 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    renderPage(7, "/admin/users?view=deleted");

    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("观众")); });

    const cards = container.querySelector(".lux-users-cards");
    const card = cards?.querySelector(".lux-users-card-item");
    expect(card?.textContent).toContain("观众");
    expect(card?.textContent).toContain("回收站");
    expect(cards?.querySelector<HTMLButtonElement>('button[aria-label="恢复观众账户"]')).toBeTruthy();
    expect(cards?.querySelector<HTMLButtonElement>('button[aria-label="彻底删除观众账户"]')).toBeTruthy();
  });

  it("shows the active user list as cards for narrow screens", async () => {
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [{
      id: "user-1", usernameNormalized: "viewer", displayName: "观众", isDisabled: false,
      isAdmin: false, canManageServer: false, canRemoteAccess: false, canDownload: false,
    }], totalCount: 1 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    renderPage();

    await act(async () => { await vi.waitFor(() => expect(container.textContent).toContain("观众")); });

    const cards = container.querySelector(".lux-users-cards");
    expect(cards?.querySelector(".lux-users-card-item")?.textContent).toContain("观众");
  });

  function openRowMenu(name = "观众") {
    act(() => container.querySelector<HTMLButtonElement>(`button[aria-label="更多操作：${name}"]`)?.click());
  }

  function renderPage(userDeletionGraceDays = 7, path = "/admin/users") {
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays } as AdminSettings);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => root.render(<QueryClientProvider client={queryClient}><MemoryRouter initialEntries={[path]}><AdminUsersPage /></MemoryRouter></QueryClientProvider>));
  }
});
