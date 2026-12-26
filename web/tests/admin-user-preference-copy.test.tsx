// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminUsersPage } from "../src/features/admin/AdminUsersPage";
import { api } from "../src/lib/api/client";
import type { AdminLibrary, AdminSettings, AdminUser } from "../src/lib/api/types";
import { chooseLuxOptionByValue, luxCombobox } from "./lux-select-helpers";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function user(id: string, usernameNormalized: string, displayName: string): AdminUser {
  return {
    id,
    usernameNormalized,
    displayName,
    isDisabled: false,
    isAdmin: false,
    canManageServer: false,
    canRemoteAccess: false,
    canDownload: false,
  };
}

describe("AdminUsersPage account preference copy", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("previews selected groups and applies only selected targets with preview versions", async () => {
    const source = user("source", "source-user", "来源账号");
    const alice = user("alice", "alice", "爱丽丝");
    const bob = user("bob", "bob", "鲍勃");
    const unselected = user("unselected", "other", "未选择用户");
    const usersPage = { users: [source, alice, bob, unselected], page: 1, pageSize: 20, totalCount: 4 };
    const listUsers = vi.spyOn(api, "adminUsers").mockResolvedValue(usersPage);
    vi.spyOn(api, "adminLibraries").mockResolvedValue({
      libraries: [
        { id: "movies", name: "电影", kind: "MOVIE" } as AdminLibrary,
        { id: "series", name: "剧集", kind: "SERIES" } as AdminLibrary,
      ],
    });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    const preview = vi.spyOn(api, "previewAdminAccountPreferencesCopy").mockResolvedValue({
      sourceUserId: source.id,
      sourceVersion: 4,
      sourceSnapshot: {
        appearance: { theme: "dark", accentColor: "berry" },
        playback: { audioLanguage: "日语", subtitleLanguage: "简体中文", autoPlayNextEpisode: true, playedPercent: 67 },
        libraryOrder: ["movies", "series"],
      },
      targets: [
        { userId: alice.id, expectedVersion: 7, libraryOrder: ["movies"] },
        { userId: bob.id, expectedVersion: 0, libraryOrder: ["movies", "series"] },
      ],
      groups: { appearance: true, home: false, playback: true, libraryOrder: true },
    });
    const apply = vi.spyOn(api, "copyAdminAccountPreferences").mockResolvedValue({
      sourceUserId: source.id,
      sourceVersion: 4,
      results: [
        { userId: alice.id, success: true, errorCode: null },
        { userId: bob.id, success: false, errorCode: "VERSION_CONFLICT" },
      ],
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("未选择用户"));
      container.querySelector<HTMLInputElement>('input[aria-label="选择爱丽丝"]')?.click();
      container.querySelector<HTMLInputElement>('input[aria-label="选择鲍勃"]')?.click();
    });
    expect(container.textContent).toContain("当前页已选 2 人");
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="复制偏好"]')?.click();
      await vi.waitFor(() => expect(container.querySelector('[role="dialog"]')).toBeTruthy());
    });
    expect(container.textContent).toContain("爱丽丝");
    expect(container.textContent).toContain("鲍勃");
    expect(container.querySelector(".lux-admin-user-preference-copy-targets")?.textContent).not.toContain("未选择用户");

    await act(async () => {
      await vi.waitFor(() => expect(luxCombobox(container, "偏好复制来源")).toBeTruthy());
    });
    await chooseLuxOptionByValue(container, "偏好复制来源", source.id);
    await act(async () => {
      const home = container.querySelector<HTMLInputElement>('input[aria-label="复制首页偏好"]');
      home?.click();
      container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.click();
      await vi.waitFor(() => expect(preview).toHaveBeenCalledOnce());
    });
    expect(preview).toHaveBeenCalledWith({
      sourceUserId: source.id,
      targetUserIds: [alice.id, bob.id],
      groups: { appearance: true, home: false, playback: true, libraryOrder: true },
    });
    expect(container.textContent).toContain("深色");
    expect(container.textContent).toContain("莓果");
    expect(container.textContent).toContain("已看阈值 67%");
    expect(container.textContent).toContain("电影 → 剧集");
    expect(container.textContent).toContain("媒体库排序：电影");
    expect(container.textContent).toContain("版本 7");
    expect(container.textContent).toContain("版本 0");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="应用偏好复制"]')?.click();
      await vi.waitFor(() => expect(apply).toHaveBeenCalledOnce());
    });
    expect(apply).toHaveBeenCalledWith({
      sourceUserId: source.id,
      sourceExpectedVersion: 4,
      targets: [
        { userId: alice.id, expectedVersion: 7 },
        { userId: bob.id, expectedVersion: 0 },
      ],
      groups: { appearance: true, home: false, playback: true, libraryOrder: true },
    });
    expect(container.textContent).toContain("爱丽丝：成功");
    expect(container.textContent).toContain("鲍勃：偏好已被其他操作修改");
    expect(container.querySelector(".lux-users-selection")).toBeNull();
    expect(listUsers.mock.calls.filter(([query]) => query?.pageSize === 20)).toHaveLength(2);
  });

  it("invalidates a preview when its groups change and requires a new preview after an apply error", async () => {
    const source = user("source", "source-user", "来源账号");
    const target = user("target", "target-user", "目标账号");
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [source, target], page: 1, pageSize: 20, totalCount: 2 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    const preview = vi.spyOn(api, "previewAdminAccountPreferencesCopy").mockResolvedValue({
      sourceUserId: source.id,
      sourceVersion: 1,
      sourceSnapshot: {
        appearance: { theme: "light", accentColor: "silver" },
        playback: { audioLanguage: "原始音轨", subtitleLanguage: "简体中文", autoPlayNextEpisode: true, playedPercent: 95 },
        libraryOrder: [],
      },
      targets: [{ userId: target.id, expectedVersion: 0 }],
      groups: { appearance: true, home: true, playback: true, libraryOrder: true },
    });
    const apply = vi.spyOn(api, "copyAdminAccountPreferences").mockRejectedValue(new Error("来源偏好已变更"));
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("目标账号"));
      container.querySelector<HTMLInputElement>('input[aria-label="选择目标账号"]')?.click();
      container.querySelector<HTMLButtonElement>('button[aria-label="复制偏好"]')?.click();
      await vi.waitFor(() => expect(luxCombobox(container, "偏好复制来源")).toBeTruthy());
    });
    await chooseLuxOptionByValue(container, "偏好复制来源", source.id);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.click();
      await vi.waitFor(() => expect(preview).toHaveBeenCalledOnce());
    });

    await act(async () => {
      container.querySelector<HTMLInputElement>('input[aria-label="复制首页偏好"]')?.click();
    });
    expect(container.querySelector('button[aria-label="应用偏好复制"]')).toBeNull();
    expect(container.textContent).not.toContain("复制预览");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.click();
      await vi.waitFor(() => expect(preview).toHaveBeenCalledTimes(2));
      container.querySelector<HTMLButtonElement>('button[aria-label="应用偏好复制"]')?.click();
      await vi.waitFor(() => expect(apply).toHaveBeenCalledOnce());
    });
    expect(container.textContent).toContain("复制失败：来源偏好已变更");
    expect(container.querySelector('button[aria-label="应用偏好复制"]')).toBeNull();
    expect(container.querySelector('button[aria-label="预览偏好复制"]')).toBeTruthy();
  });

  it("clears stale source selection and preview when source search hides the selected source", async () => {
    const sourceA = user("source-a", "alpha", "来源甲");
    const sourceB = user("source-b", "beta", "来源乙");
    const target = user("target", "target-user", "目标账号");
    vi.spyOn(api, "adminUsers").mockImplementation(async (params) => {
      if (params?.search === "beta") {
        return { users: [sourceB], page: 1, pageSize: 100, totalCount: 1 };
      }
      return { users: [sourceA, sourceB, target], page: 1, pageSize: params?.pageSize ?? 20, totalCount: 3 };
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    const preview = vi.spyOn(api, "previewAdminAccountPreferencesCopy").mockResolvedValue({
      sourceUserId: sourceA.id,
      sourceVersion: 2,
      sourceSnapshot: {
        appearance: { theme: "dark", accentColor: "ocean" },
        playback: { audioLanguage: "原始音轨", subtitleLanguage: "简体中文", autoPlayNextEpisode: true, playedPercent: 90 },
        libraryOrder: [],
      },
      targets: [{ userId: target.id, expectedVersion: 0 }],
      groups: { appearance: true, home: true, playback: true, libraryOrder: true },
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("目标账号"));
      container.querySelector<HTMLInputElement>('input[aria-label="选择目标账号"]')?.click();
      container.querySelector<HTMLButtonElement>('button[aria-label="复制偏好"]')?.click();
      await vi.waitFor(() => expect(luxCombobox(container, "偏好复制来源")).toBeTruthy());
    });
    await chooseLuxOptionByValue(container, "偏好复制来源", sourceA.id);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.click();
      await vi.waitFor(() => expect(preview).toHaveBeenCalledOnce());
    });
    expect(container.querySelector('[aria-label="偏好复制预览"]')).toBeTruthy();

    const searchInput = container.querySelector<HTMLInputElement>('.lux-admin-user-preference-copy input[type="search"]');
    expect(searchInput).toBeTruthy();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(searchInput, "beta");
      searchInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await vi.waitFor(() => {
      expect(container.querySelector('[aria-label="偏好复制预览"]')).toBeNull();
      expect(luxCombobox(container, "偏好复制来源")).toBeTruthy();
      expect(container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.disabled).toBe(true);
    });

    // Clearing the search back does not resurrect the invalidated stale selection or preview.
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(searchInput, "");
      searchInput!.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await vi.waitFor(() => {
      expect(luxCombobox(container, "偏好复制来源")).toBeTruthy();
      expect(container.textContent).toContain("选择来源账号");
    });
    expect(container.querySelector('[aria-label="偏好复制预览"]')).toBeNull();
    expect(container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.disabled).toBe(true);
  });

  it("preserves table multi-select when copying preferences from a row menu and restores focus on close", async () => {
    const source = user("source", "source-user", "来源账号");
    const alice = user("alice", "alice", "爱丽丝");
    const bob = user("bob", "bob", "鲍勃");
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: [source, alice, bob], page: 1, pageSize: 20, totalCount: 3 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    vi.spyOn(api, "previewAdminAccountPreferencesCopy").mockResolvedValue({
      sourceUserId: source.id,
      sourceVersion: 1,
      sourceSnapshot: {
        appearance: { theme: "light", accentColor: "silver" },
      },
      targets: [{ userId: bob.id, expectedVersion: 0 }],
      groups: { appearance: true, home: true, playback: true, libraryOrder: true },
    });
    const apply = vi.spyOn(api, "copyAdminAccountPreferences").mockResolvedValue({
      sourceUserId: source.id,
      sourceVersion: 1,
      results: [{ userId: bob.id, success: true, errorCode: null }],
    });
    renderPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("鲍勃"));
      container.querySelector<HTMLInputElement>('input[aria-label="选择爱丽丝"]')?.click();
    });
    expect(container.textContent).toContain("当前页已选 1 人");

    const bobMenuTrigger = container.querySelector<HTMLButtonElement>('button[aria-label="更多操作：鲍勃"]');
    expect(bobMenuTrigger).toBeTruthy();
    await act(async () => {
      bobMenuTrigger!.click();
    });
    const rowCopyBtn = [...container.querySelectorAll<HTMLButtonElement>('.lux-users-menu button[role="menuitem"]')]
      .find((item) => item.textContent?.includes("复制偏好"));
    expect(rowCopyBtn).toBeTruthy();
    await act(async () => {
      rowCopyBtn!.click();
      await vi.waitFor(() => expect(luxCombobox(container, "偏好复制来源")).toBeTruthy());
    });
    await chooseLuxOptionByValue(container, "偏好复制来源", source.id);
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="预览偏好复制"]')?.click();
      await vi.waitFor(() => expect(container.querySelector('button[aria-label="应用偏好复制"]')).toBeTruthy());
      container.querySelector<HTMLButtonElement>('button[aria-label="应用偏好复制"]')?.click();
      await vi.waitFor(() => expect(apply).toHaveBeenCalledOnce());
    });

    // Multi-select state for Alice remains intact after single-row copy!
    expect(container.textContent).toContain("当前页已选 1 人");
    expect(container.querySelector<HTMLInputElement>('input[aria-label="选择爱丽丝"]')?.checked).toBe(true);

    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="关闭偏好复制"]')?.click();
      await vi.waitFor(() => expect(container.querySelector('[role="dialog"]')).toBeNull());
    });
    await vi.waitFor(() => expect(document.activeElement).toBe(bobMenuTrigger));
  });

  function renderPage() {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => root.render(<QueryClientProvider client={queryClient}><MemoryRouter initialEntries={["/admin/users"]}><AdminUsersPage /></MemoryRouter></QueryClientProvider>));
  }
});
