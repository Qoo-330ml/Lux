// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminUserDetailPage } from "../src/features/admin/AdminUserManagementPage";
import { AdminUsersPage } from "../src/features/admin/AdminUsersPage";
import { AdminHexUserGroupsPanel } from "../src/features/hex/AdminHexUserGroupsPanel";
import { HexBridgeProvider } from "../src/features/hex/HexBridgeProvider";
import type { HexAdminUserSummary, HexUserGroup } from "../src/features/admin/users/hex-membership";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import type { AdminSettings, AdminUser } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function setInputValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  setter?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.dispatchEvent(new Event("change", { bubbles: true }));
}

function makeUser(id: string, username: string, displayName: string): AdminUser {
  return {
    id,
    usernameNormalized: username,
    displayName,
    email: `${username}@example.com`,
    emailVerifiedAt: null,
    isDisabled: false,
    isAdmin: false,
    canManageServer: false,
    canRemoteAccess: true,
    canDownload: false,
  };
}

describe("Admin users table consolidation", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  it("renames 分组与配额 tab to 用户组, renders group badges and IP threshold, and filters 已到期 / 永不过期", async () => {
    const alice = makeUser("u-1", "alice", "爱丽丝");
    const bob = makeUser("u-2", "bob", "鲍勃");
    const carol = makeUser("u-3", "carol", "卡罗尔");

    const hexUsers: HexAdminUserSummary[] = [
      {
        emby_user_id: "u-1",
        emby_user_name: "alice",
        granules: 1000,
        expires_at: "2026-01-01T00:00:00Z",
        is_expired: true,
        never_expires: false,
        ip_threshold: 4,
        effective_ip_threshold: 2,
        groups: ["VIP"],
      },
      {
        emby_user_id: "u-2",
        emby_user_name: "bob",
        granules: 200,
        never_expires: true,
        is_expired: false,
        ip_threshold: 0,
        effective_ip_threshold: 2,
        groups: [],
      },
      {
        emby_user_id: "u-3",
        emby_user_name: "carol",
        granules: 50,
        expires_at: "2028-05-01T00:00:00Z",
        is_expired: false,
        never_expires: false,
        ip_threshold: 0,
        effective_ip_threshold: 2,
        groups: [],
      },
    ];

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/hex/users/emby")) {
        return new Response(JSON.stringify({ data: hexUsers }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(JSON.stringify({}), { status: 404 });
    });

    vi.spyOn(api, "adminUsers").mockResolvedValue({
      users: [alice, bob, carol],
      page: 1,
      pageSize: 20,
      totalCount: 3,
    });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });

    renderUsersPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("VIP"));
    });

    // Top tab renamed from 分组与配额 to 用户组.
    const tabsText = container.querySelector(".lux-users-tabs")?.textContent ?? "";
    expect(tabsText).toContain("用户组");
    expect(tabsText).not.toContain("分组与配额");

    // Row displays group badge + custom and default IP thresholds.
    expect(container.textContent).toContain("4 IP");
    expect(container.textContent).toContain("默认 2 IP");

    // Filter chips include 已到期 and 永不过期 with counts.
    const expiredChip = [...container.querySelectorAll<HTMLButtonElement>(".lux-users-chips button")].find((b) =>
      b.textContent?.includes("已到期"),
    );
    const neverChip = [...container.querySelectorAll<HTMLButtonElement>(".lux-users-chips button")].find((b) =>
      b.textContent?.includes("永不过期"),
    );
    expect(expiredChip?.textContent).toContain("1");
    expect(neverChip?.textContent).toContain("1");

    await act(async () => {
      expiredChip?.click();
      await vi.waitFor(() => {
        const rows = [...container.querySelectorAll("tbody tr")];
        expect(rows).toHaveLength(1);
        expect(rows[0]?.textContent).toContain("爱丽丝");
      });
    });

    await act(async () => {
      neverChip?.click();
      await vi.waitFor(() => {
        const rows = [...container.querySelectorAll("tbody tr")];
        expect(rows).toHaveLength(1);
        expect(rows[0]?.textContent).toContain("鲍勃");
      });
    });
  });

  it("executes batch expiry and IP threshold actions from UserSelectionBar", async () => {
    const alice = makeUser("u-1", "alice", "爱丽丝");
    const bob = makeUser("u-2", "bob", "鲍勃");
    const requests: Array<{ url: string; method: string; body: unknown }> = [];

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const method = (init?.method || "GET").toUpperCase();
      if (url.endsWith("/api/hex/users/emby") && method === "GET") {
        return new Response(JSON.stringify({ data: [] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      requests.push({
        url,
        method,
        body: typeof init?.body === "string" ? JSON.parse(init.body) : null,
      });
      return new Response(JSON.stringify({ ok: true, updated: 2, success_count: 2 }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    vi.spyOn(api, "adminUsers").mockResolvedValue({
      users: [alice, bob],
      page: 1,
      pageSize: 20,
      totalCount: 2,
    });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);

    renderUsersPage();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("爱丽丝"));
    });

    // 1. Batch add days.
    await act(async () => {
      container.querySelector<HTMLInputElement>('input[aria-label="选择爱丽丝"]')?.click();
      container.querySelector<HTMLInputElement>('input[aria-label="选择鲍勃"]')?.click();
    });
    const daysInput = container.querySelector<HTMLInputElement>('input[aria-label="批量增加到期天数"]')!;
    await act(async () => {
      setInputValue(daysInput, "30");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="应用批量增加到期天数"]')?.click();
      await vi.waitFor(() => expect(requests.some((req) => req.url.includes("/api/hex/users/emby/batch-expiry"))).toBe(true));
    });
    expect(confirm).toHaveBeenLastCalledWith(expect.stringContaining("增加 30 天到期时间"));
    expect(requests.at(-1)?.body).toEqual({ user_ids: ["u-1", "u-2"], days: 30 });
    expect(container.textContent).toContain("批量增加 30 天到期时间结果");

    // 2. Batch set IP threshold.
    await act(async () => {
      container.querySelector<HTMLInputElement>('input[aria-label="选择爱丽丝"]')?.click();
    });
    const ipInput = container.querySelector<HTMLInputElement>('input[aria-label="批量设置 IP 阈值"]')!;
    await act(async () => {
      setInputValue(ipInput, "5");
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="应用批量 IP 阈值"]')?.click();
      await vi.waitFor(() =>
        expect(requests.some((req) => req.url.includes("/api/hex/users/emby/u-1/ip-threshold"))).toBe(true),
      );
    });
    expect(requests.find((req) => req.url.includes("/ip-threshold"))?.body).toEqual({ ip_threshold: 5 });

    // 3. Batch never expire.
    await act(async () => {
      container.querySelector<HTMLInputElement>('input[aria-label="选择鲍勃"]')?.click();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('button[aria-label="批量设为永不过期"]')?.click();
      await vi.waitFor(() =>
        expect(requests.some((req) => req.url.includes("/api/hex/users/emby/batch-never-expire"))).toBe(true),
      );
    });
    expect(requests.find((req) => req.url.includes("batch-never-expire"))?.body).toEqual({
      user_ids: ["u-2"],
      never_expires: true,
    });
  });

  it("edits expiry, IP threshold, and user groups inline inside detail MembershipPointsSection", async () => {
    const requests: Array<{ url: string; method: string; body: unknown }> = [];
    const groups: HexUserGroup[] = [
      { id: "grp-vip", name: "VIP", members: [] },
      { id: "grp-family", name: "家庭", members: ["user-1"] },
    ];
    const hexUsers: HexAdminUserSummary[] = [
      {
        emby_user_id: "user-1",
        emby_user_name: "viewer",
        granules: 500,
        expires_at: "2027-01-15T00:00:00Z",
        never_expires: false,
        is_expired: false,
        ip_threshold: 3,
        effective_ip_threshold: 2,
        groups: ["家庭"],
      },
    ];

    vi.spyOn(globalThis, "fetch").mockImplementation(async (input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const method = (init?.method || "GET").toUpperCase();
      if (url.endsWith("/api/hex/users/emby") && method === "GET") {
        return new Response(JSON.stringify({ data: hexUsers }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.endsWith("/api/hex/users/emby/groups") && method === "GET") {
        return new Response(JSON.stringify({ data: groups }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.includes("/api/hex/admin/points/transactions")) {
        return new Response(JSON.stringify({ data: [], total: 0, page: 1, page_size: 20 }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      requests.push({
        url,
        method,
        body: typeof init?.body === "string" ? JSON.parse(init.body) : null,
      });
      return new Response(JSON.stringify({ ok: true }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      });
    });

    vi.spyOn(api, "adminUser").mockResolvedValue({ user: makeUser("user-1", "viewer", "观众") });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    queryClient.setQueryData(queryKeys.session, { user: { id: "admin-1", isAdmin: true } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/users/user-1?section=membership"]}>
            <Routes>
              <Route path="/admin/users/:userId" element={<AdminUserDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        const dateInput = container.querySelector<HTMLInputElement>('input[aria-label="会员到期日期"]');
        expect(dateInput?.value).toBe("2027-01-15");
      });
    });

    // Old link to redundant subtab is gone; replaced with 管理用户组 -> /admin/users?view=groups.
    expect(container.querySelector('a[href*="subtab=users"]')).toBeNull();
    expect(container.querySelector('a[href="/admin/users?view=groups"]')?.textContent).toContain("管理用户组");

    // Save updated expiry date.
    const dateInput = container.querySelector<HTMLInputElement>('input[aria-label="会员到期日期"]')!;
    await act(async () => {
      setInputValue(dateInput, "2028-06-30");
    });
    const saveExpiryBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent === "保存到期")!;
    await act(async () => {
      saveExpiryBtn.click();
      await vi.waitFor(() => expect(requests.some((r) => r.url.endsWith("/api/hex/users/emby/user-1/expiry"))).toBe(true));
    });
    expect(requests.find((r) => r.url.endsWith("/expiry"))?.body).toEqual({
      expires_at: "2028-06-30",
      never_expires: false,
    });

    // Save updated IP threshold.
    const ipInput = container.querySelector<HTMLInputElement>('input[aria-label="并发 IP 阈值"]')!;
    await act(async () => {
      setInputValue(ipInput, "6");
    });
    const saveIpBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent === "保存阈值")!;
    await act(async () => {
      saveIpBtn.click();
      await vi.waitFor(() =>
        expect(requests.some((r) => r.url.endsWith("/api/hex/users/emby/user-1/ip-threshold"))).toBe(true),
      );
    });
    expect(requests.find((r) => r.url.endsWith("/ip-threshold"))?.body).toEqual({ ip_threshold: 6 });

    // Toggle groups: add VIP, remove 家庭.
    const checkboxes = [...container.querySelectorAll<HTMLInputElement>(".lux-membership-group-list input[type='checkbox']")];
    expect(checkboxes).toHaveLength(2);
    await act(async () => {
      checkboxes[0]?.click();
      checkboxes[1]?.click();
    });
    const saveGroupsBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) => b.textContent === "保存分组")!;
    await act(async () => {
      saveGroupsBtn.click();
      await vi.waitFor(() =>
        expect(requests.some((r) => r.url.endsWith("/api/hex/users/emby/groups/grp-vip/members"))).toBe(true),
      );
    });
    expect(requests.find((r) => r.url.includes("/grp-vip/members"))?.method).toBe("POST");
    expect(requests.find((r) => r.url.includes("/grp-family/members/user-1"))?.method).toBe("DELETE");
  });

  it("renders only user groups in AdminHexUserGroupsPanel without the redundant 到期与 IP 阈值 user table", async () => {
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/users/emby/groups")) {
        return new Response(JSON.stringify({ data: [{ id: "g-1", name: "VIP", members: [] }] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      if (url.includes("/users/emby")) {
        return new Response(JSON.stringify({ data: [] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }
      return new Response(JSON.stringify({}), { status: 404 });
    });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/users?view=groups&subtab=users"]}>
            <HexBridgeProvider>
              <AdminHexUserGroupsPanel />
            </HexBridgeProvider>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("VIP"));
    });

    expect(container.textContent).not.toContain("到期与 IP 阈值");
    expect(container.querySelector('input[placeholder*="搜索用户名"]')).toBeNull();
    expect(container.querySelector("table")).toBeNull();
  });

  function renderUsersPage() {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/users"]}>
            <AdminUsersPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
  }
});
