// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminUserDetailPage } from "../src/features/admin/AdminUserManagementPage";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import type { AdminSettings, AdminUser } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("AdminUserDetailPage account lifecycle", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("shows the normal status and confirms before disabling the account", async () => {
    const queryClient = renderDetail(makeUser());
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    const disable = vi.spyOn(api, "disableAdminUser").mockResolvedValue({ user: makeUser({ isDisabled: true }) });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    await waitForUser();

    expect(container.textContent).toContain("正常");
    openDisclosure("账号操作");
    const button = findButton("禁用账号");
    act(() => button.click());
    expect(confirm).toHaveBeenCalledWith("禁用“观众”后会撤销登录凭证并停止播放，账号资料仍会保留。确定继续吗？");
    expect(disable).not.toHaveBeenCalled();

    confirm.mockReturnValue(true);
    await act(async () => {
      button.click();
      await vi.waitFor(() => expect(disable).toHaveBeenCalledWith("user-1"));
    });
    expect(queryClient.getQueryData(["admin", "user", "user-1"])).toEqual({ user: makeUser({ isDisabled: true }) });
    expect(invalidate).toHaveBeenCalledWith(expect.objectContaining({ queryKey: ["admin", "users"] }));
  });

  it("shows an enable action for disabled accounts", async () => {
    const user = makeUser({ isDisabled: true });
    renderDetail(user);
    const enable = vi.spyOn(api, "updateAdminUser").mockResolvedValue({ user: makeUser() });
    vi.spyOn(window, "confirm").mockReturnValue(true);
    await waitForUser();

    openDisclosure("账号操作");
    await act(async () => {
      findButton("启用账号").click();
      await vi.waitFor(() => expect(enable).toHaveBeenCalledWith("user-1", { isDisabled: false }));
    });
  });

  it("explains how users verify an email changed by an administrator", async () => {
    renderDetail(makeUser());
    await waitForUser();
    openDisclosure("编辑资料");

    const profileText = container.querySelector(".lux-admin-user-profile-form")?.textContent ?? "";
    expect(profileText).toContain("管理员修改邮箱会清除验证状态；用户可在账户设置保存当前邮箱以发送验证邮件。");
    expect(profileText).not.toContain("验证流程将在邮件功能中接入");
  });

  it("keeps the profile summary visible while the edit form stays collapsed", async () => {
    renderDetail(makeUser());
    await waitForUser();

    const panel = container.querySelector(".lux-admin-user-profile-panel");
    const summary = panel?.querySelector(".lux-admin-user-profile-summary");
    expect(summary?.textContent).toContain("观众");
    expect(summary?.textContent).toContain("viewer@example.com");
    expect(panel?.querySelector(".lux-admin-user-profile-form")?.closest("[hidden]")).toBeTruthy();

    openDisclosure("编辑资料");
    expect(panel?.querySelector(".lux-admin-user-profile-form")?.closest("[hidden]")).toBeNull();
  });

  it("collapses the password form until the admin opens it", async () => {
    renderDetail(makeUser());
    await waitForUser();

    const panel = container.querySelector(".lux-admin-user-password-panel");
    expect(panel?.querySelector('input[type="password"]')?.closest("[hidden]")).toBeTruthy();
    openDisclosure("修改密码");
    expect(panel?.querySelector('input[type="password"]')?.closest("[hidden]")).toBeNull();
  });

  it("keeps the account status visible and hides the account actions behind a toggle", async () => {
    renderDetail(makeUser());
    await waitForUser();

    const panel = container.querySelector(".lux-admin-user-lifecycle-panel");
    expect(panel?.textContent).toContain("正常");
    expect(panel?.textContent).toContain("普通用户");
    expect(findButtonOrNull("禁用账号")?.closest("[hidden]")).toBeTruthy();

    openDisclosure("账号操作");
    expect(findButtonOrNull("禁用账号")?.closest("[hidden]")).toBeNull();
    expect(findButtonOrNull("移入回收站")?.closest("[hidden]")).toBeNull();
  });

  it("uses the configured retention period when confirming account deletion", async () => {
    const queryClient = renderDetail(makeUser(), 14);
    const remove = vi.spyOn(api, "deleteAdminUser").mockResolvedValue({
      user: makeUser({ isDisabled: true, deletedAt: 1_800_000_000, deletionPurgeAt: 1_801_209_600 }),
    });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    await waitForUser();
    await act(async () => {
      await vi.waitFor(() => expect(queryClient.getQueryData<AdminSettings>(["admin", "settings"])?.userDeletionGraceDays).toBe(14));
    });

    openDisclosure("账号操作");
    act(() => findButton("移入回收站").click());
    expect(confirm).toHaveBeenCalledWith("将“观众”移入回收站会撤销凭证并停止播放，账号会保留 14 天，可在期限内恢复。确定继续吗？");
    expect(remove).not.toHaveBeenCalled();
  });

  it("shows deleted account details as read-only and restores back to the user list", async () => {
    const deletedUser = makeUser({ isDisabled: true, deletedAt: 1_800_000_000, deletionPurgeAt: 1_800_604_800 });
    const queryClient = renderDetail(deletedUser);
    const restore = vi.spyOn(api, "restoreAdminUser").mockResolvedValue({ user: makeUser() });
    await waitForUser();

    expect(container.querySelector(".lux-admin-user-lifecycle-panel")?.textContent).toContain("回收站");
    expect(container.querySelector(".lux-admin-user-profile-panel .lux-user-badge")?.textContent).toBe("回收站");
    expect(container.querySelector(".lux-admin-user-profile-summary")?.textContent).toContain("viewer@example.com");
    expect(container.querySelector(".lux-admin-user-profile-panel")?.textContent).toContain("回收站中的账号资料为只读");
    expect(container.querySelector(".lux-admin-user-profile-panel:not(.lux-admin-user-password-panel) input")).toBeNull();
    expect(container.querySelector(".lux-admin-user-password-panel")?.textContent).toContain("回收站中的账号不可修改密码");
    expect(findButtonOrNull("编辑资料")).toBeNull();

    openDisclosure("账号操作");
    expect(findButton("恢复账号")).toBeTruthy();
    expect(findButton("彻底删除")).toBeTruthy();

    await act(async () => {
      findButton("恢复账号").click();
      await vi.waitFor(() => expect(restore).toHaveBeenCalledWith("user-1"));
      await vi.waitFor(() => expect(queryClient.getQueryData<{ user: AdminUser }>(["admin", "user", "user-1"])?.user.deletedAt).toBeUndefined());
    });
    await vi.waitFor(() => expect(container.querySelector("[data-location]")?.textContent).toBe("/admin/users"));
  });

  it("confirms the permanent deletion impact before purging a deleted account", async () => {
    renderDetail(makeUser({ isDisabled: true, deletedAt: 1_800_000_000, deletionPurgeAt: 1_800_604_800 }));
    const purge = vi.spyOn(api, "purgeAdminUser").mockResolvedValue(undefined);
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    await waitForUser();

    openDisclosure("账号操作");
    act(() => findButton("彻底删除").click());
    expect(confirm).toHaveBeenCalledWith("彻底删除“观众”将永久删除账号、头像、权限设置、偏好、播放记录和设备关联，媒体文件不受影响，且无法恢复。确定继续吗？");
    expect(purge).not.toHaveBeenCalled();
  });

  it("groups the user detail into six sections without spec module labels", async () => {
    renderDetail(makeUser());
    await waitForUser();

    const sections = [...container.querySelectorAll<HTMLButtonElement>(".lux-users-segments button")];
    const sectionLabels = sections.map((section) => section.textContent ?? "").join(" ");
    expect(sections).toHaveLength(6);
    expect(sectionLabels).toContain("概览");
    expect(sectionLabels).toContain("有效期与分组");
    expect(sectionLabels).toContain("访问权限");
    expect(sectionLabels).toContain("设备与访问");
    expect(sectionLabels).toContain("活动记录");
    expect(sectionLabels).toContain("偏好");
    expect(sectionLabels).not.toContain("模块");
  });

  it("preserves the saved notice after profile updates and invalidates session caches after changing password", async () => {
    const queryClient = renderDetail(makeUser());
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");
    const updateProfile = vi.spyOn(api, "updateAdminUserProfile").mockResolvedValue({
      user: makeUser({ displayName: "新观众" }),
    });
    const updatePassword = vi.spyOn(api, "updateAdminUser").mockResolvedValue({ user: makeUser({ displayName: "新观众" }) });
    await waitForUser();

    openDisclosure("编辑资料");
    const nameInput = container.querySelector<HTMLInputElement>('.lux-admin-user-profile-form input:not([type="file"]):not([type="email"])');
    expect(nameInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "新观众");
      nameInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      findButton("保存资料").click();
      await vi.waitFor(() => expect(updateProfile).toHaveBeenCalledWith("user-1", { displayName: "新观众", email: "viewer@example.com" }));
    });
    expect(container.querySelector('.lux-admin-user-profile-form [role="status"]')?.textContent).toBe("账户资料已保存。");

    openDisclosure("修改密码");
    const passwordInput = container.querySelector<HTMLInputElement>('.lux-admin-user-password-panel input[type="password"]');
    expect(passwordInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(passwordInput, "NewPass123456!");
      passwordInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      findButton("保存新密码").click();
      await vi.waitFor(() => expect(updatePassword).toHaveBeenCalledWith("user-1", { password: "NewPass123456!" }));
    });
    for (const queryKey of [
      ["admin", "user", "user-1", "web-sessions"],
      ["admin", "user", "user-1", "emby-sessions"],
      ["admin", "user", "user-1", "playback-sessions"],
      ["admin", "user", "user-1", "devices"],
    ]) {
      expect(invalidate).toHaveBeenCalledWith({ queryKey });
    }
  });

  it("renders createdAt, lastActivityAt, and currentPlaybackCount and keeps them after profile updates", async () => {
    const nowSeconds = Math.floor(Date.now() / 1000);
    const initialUser = makeUser({
      createdAt: 1_700_000_000,
      lastLoginAt: 1_700_000_100,
      lastActivityAt: nowSeconds - 120,
      currentPlaybackCount: 2,
    });
    const queryClient = renderDetail(initialUser);
    const updateProfile = vi.spyOn(api, "updateAdminUserProfile").mockResolvedValue({
      user: makeUser({ displayName: "活跃观众" }),
    });
    await waitForUser();

    const headerFacts = container.querySelector(".lux-users-detail-facts")?.textContent ?? "";
    const headerTags = container.querySelector(".lux-users-detail-tags")?.textContent ?? "";
    expect(headerFacts).toContain("加入于");
    expect(headerFacts).not.toContain("暂无活动");
    expect(headerTags).toContain("播放中 2 路");

    openDisclosure("编辑资料");
    const nameInput = container.querySelector<HTMLInputElement>('.lux-admin-user-profile-form input:not([type="file"]):not([type="email"])');
    expect(nameInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(nameInput, "活跃观众");
      nameInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      findButton("保存资料").click();
      await vi.waitFor(() => expect(updateProfile).toHaveBeenCalledWith("user-1", { displayName: "活跃观众", email: "viewer@example.com" }));
    });

    const cached = queryClient.getQueryData<{ user: AdminUser }>(["admin", "user", "user-1"])?.user;
    expect(cached?.displayName).toBe("活跃观众");
    expect(cached?.createdAt).toBe(1_700_000_000);
    expect(cached?.lastLoginAt).toBe(1_700_000_100);
    expect(cached?.lastActivityAt).toBe(nowSeconds - 120);
    expect(cached?.currentPlaybackCount).toBe(2);
    expect(container.querySelector(".lux-users-detail-facts")?.textContent).toContain("加入于");
    expect(container.querySelector(".lux-users-detail-tags")?.textContent).toContain("播放中 2 路");
  });

  it("removes user and access caches after purging a deleted account without refetching the deleted user", async () => {
    const queryClient = renderDetail(
      makeUser({ isDisabled: true, deletedAt: 1_800_000_000, deletionPurgeAt: 1_800_604_800 }),
      7,
      (client) => {
        client.setQueryData(queryKeys.adminUserAccess("user-1"), { libraryAccessMode: "ALL", libraryIds: [] });
      },
    );
    const purge = vi.spyOn(api, "purgeAdminUser").mockResolvedValue(undefined);
    vi.spyOn(window, "confirm").mockReturnValue(true);
    await waitForUser();

    openDisclosure("账号操作");
    await act(async () => {
      findButton("彻底删除").click();
      await vi.waitFor(() => expect(purge).toHaveBeenCalledWith("user-1"));
    });

    await vi.waitFor(() => expect(container.querySelector("[data-location]")?.textContent).toBe("/admin/users?view=deleted"));
    expect(vi.mocked(api.adminUser)).toHaveBeenCalledTimes(1);
    expect(queryClient.getQueryData(queryKeys.adminUser("user-1"))).toBeUndefined();
    expect(queryClient.getQueryData(queryKeys.adminUserAccess("user-1"))).toBeUndefined();
  });

  it("prevents the signed-in admin from self-demoting/disabling/deleting and requires confirmation for self-password reset", async () => {
    const queryClient = renderDetail(
      makeUser({ isAdmin: true, canManageServer: true }),
      7,
      (client) => {
        client.setQueryData(queryKeys.me, { user: { id: "user-1", usernameNormalized: "viewer", canManageServer: true } });
      },
    );
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");
    const updatePassword = vi.spyOn(api, "updateAdminUser").mockResolvedValue({ user: makeUser({ isAdmin: true, canManageServer: true }) });
    const confirm = vi.spyOn(window, "confirm").mockReturnValueOnce(false).mockReturnValueOnce(true);
    await waitForUser();

    openDisclosure("账号操作");
    const adminSwitch = container.querySelector<HTMLInputElement>('.lux-admin-user-lifecycle-panel input[role="switch"]');
    expect(adminSwitch?.disabled).toBe(true);
    expect(findButton("禁用账号").disabled).toBe(true);
    expect(findButton("移入回收站").disabled).toBe(true);
    expect(container.textContent).toContain("当前登录的管理员账号不可在此自行降权、禁用或移入回收站");

    openDisclosure("修改密码");
    const passwordInput = container.querySelector<HTMLInputElement>('.lux-admin-user-password-panel input[type="password"]');
    expect(passwordInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(passwordInput, "AdminPass123456!");
      passwordInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      findButton("保存新密码").click();
    });
    expect(confirm).toHaveBeenCalledTimes(1);
    expect(updatePassword).not.toHaveBeenCalled();

    await act(async () => {
      findButton("保存新密码").click();
      await vi.waitFor(() => expect(updatePassword).toHaveBeenCalledWith("user-1", { password: "AdminPass123456!" }));
    });
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.me });
  });

  it("clears stale lifecycle errors when initiating restore or purge", async () => {
    renderDetail(makeUser({ isDisabled: true, deletedAt: 1_800_000_000, deletionPurgeAt: 1_800_604_800 }));
    let resolveRestore: ((value: { user: AdminUser }) => void) | undefined;
    vi.spyOn(api, "purgeAdminUser").mockRejectedValueOnce(new Error("彻底删除暂时失败"));
    const restore = vi.spyOn(api, "restoreAdminUser").mockImplementationOnce(
      () => new Promise((resolve) => { resolveRestore = resolve; }),
    );
    vi.spyOn(window, "confirm").mockReturnValue(true);
    await waitForUser();

    openDisclosure("账号操作");
    await act(async () => {
      findButton("彻底删除").click();
      await vi.waitFor(() => expect(container.querySelector('[role="alert"]')?.textContent).toContain("彻底删除暂时失败"));
    });

    // Initiating restore immediately clears the stale purge error while in-flight
    await act(async () => {
      findButton("恢复账号").click();
      await vi.waitFor(() => expect(restore).toHaveBeenCalledWith("user-1"));
    });
    expect(container.querySelector('.lux-admin-user-lifecycle-panel [role="alert"]')).toBeNull();

    await act(async () => {
      resolveRestore?.({ user: makeUser() });
      await Promise.resolve();
    });
  });

  function renderDetail(user: AdminUser, userDeletionGraceDays = 7, seed?: (queryClient: QueryClient) => void) {
    vi.spyOn(api, "adminUser").mockResolvedValue({ user });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays } as AdminSettings);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    seed?.(queryClient);
    act(() => root.render(
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={["/admin/users/user-1"]}>
          <LocationOutput />
          <Routes>
            <Route path="/admin/users" element={<div />} />
            <Route path="/admin/users/:userId" element={<AdminUserDetailPage />} />
            <Route path="*" element={<div />} />
          </Routes>
        </MemoryRouter>
      </QueryClientProvider>,
    ));
    return queryClient;
  }

  async function waitForUser() {
    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-admin-user-profile-panel")).toBeTruthy());
    });
  }

  function findButton(label: string) {
    const button = [...container.querySelectorAll<HTMLButtonElement>("button")].find((item) => item.textContent?.includes(label));
    expect(button, `button containing ${label}`).toBeTruthy();
    return button!;
  }

  function findButtonOrNull(label: string) {
    return [...container.querySelectorAll<HTMLButtonElement>("button")].find((item) => item.textContent?.includes(label)) ?? null;
  }

  function openDisclosure(label: string) {
    act(() => findButton(label).click());
  }
});

function makeUser(overrides: Partial<AdminUser> = {}): AdminUser {
  return {
    id: "user-1",
    usernameNormalized: "viewer",
    displayName: "观众",
    isDisabled: false,
    isAdmin: false,
    email: "viewer@example.com",
    ...overrides,
  };
}

function LocationOutput() {
  const location = useLocation();
  return <output data-location>{location.pathname}{location.search}</output>;
}
