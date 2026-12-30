// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AdminUserDetailPage } from "../src/features/admin/AdminUserManagementPage";
import { AdminUsersPage } from "../src/features/admin/AdminUsersPage";
import { formatHexBanReason, hexAdminUsersQueryKey, type HexAdminUserSummary } from "../src/features/admin/users/hex-membership";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import type { AdminSettings, AdminUser } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("formatHexBanReason", () => {
  it("translates known HexGate restriction reasons and appends meaningful detail", () => {
    expect(formatHexBanReason("risk:multi_ip", "同时在 3 个 IP 播放")).toBe("多 IP 并发风控：同时在 3 个 IP 播放");
    expect(formatHexBanReason("expired_grace_exhausted", "")).toBe("到期宽限耗尽");
    expect(formatHexBanReason("refund_revoked", "")).toBe("退款吊销");
    expect(formatHexBanReason("admin_manual", "disabled by admin")).toBe("管理员禁用");
    expect(formatHexBanReason("risk:custom_rule")).toBe("风控限制（custom_rule）");
    expect(formatHexBanReason(undefined, undefined)).toBe("账号已禁用");
  });
});

describe("Unified disabled status with reason and inline re-enable actions", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  it("unifies restricted accounts under 已禁用 with reason and inline 启用 in /admin/users even when desynced", async () => {
    const restrictedHexUser: HexAdminUserSummary = {
      emby_user_id: "user-1",
      emby_user_name: "viewer",
      granules: 120,
      never_expires: true,
      banned: true,
      ban_reason: "risk:multi_ip",
      ban_message: "同时在 3 个 IP 播放",
    };
    mockHexFetch([restrictedHexUser]);
    vi.spyOn(api, "adminUsers").mockResolvedValue({
      users: [{
        id: "user-1",
        usernameNormalized: "viewer",
        displayName: "观众",
        isDisabled: false,
        isAdmin: false,
        canManageServer: false,
        canRemoteAccess: false,
        canDownload: false,
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const update = vi.spyOn(api, "updateAdminUser").mockResolvedValue({
      user: {
        id: "user-1",
        usernameNormalized: "viewer",
        displayName: "观众",
        isDisabled: false,
        isAdmin: false,
      },
    });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);

    const queryClient = renderUsersList();
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("多 IP 并发风控：同时在 3 个 IP 播放"));
    });

    expect(container.textContent).toContain("已禁用");
    expect(container.textContent).not.toContain("已封禁");
    expect(container.querySelector(".lux-users-chip-count")?.textContent).toBe("1");
    expect(container.querySelector(".lux-users-membership-cell")?.textContent).toContain("永不过期");
    expect(container.querySelector(".lux-users-membership-cell")?.textContent).not.toContain("封禁");

    const inlineEnable = container.querySelector<HTMLButtonElement>('button[aria-label="快捷启用观众"]');
    expect(inlineEnable).toBeTruthy();
    expect(inlineEnable?.textContent).toContain("启用");

    await act(async () => {
      inlineEnable?.click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith("user-1", { isDisabled: false }));
    });
    expect(confirm).toHaveBeenCalledWith(expect.stringContaining("多 IP 并发风控：同时在 3 个 IP 播放"));
    expect(invalidate).toHaveBeenCalledWith(expect.objectContaining({ queryKey: hexAdminUsersQueryKey }));
  });

  it("shows a unified top disabled banner across detail tabs while keeping membership focused on expiry", async () => {
    const restrictedHexUser: HexAdminUserSummary = {
      emby_user_id: "user-1",
      emby_user_name: "viewer",
      granules: 250,
      expires_at: "2026-01-01T00:00:00Z",
      is_expired: true,
      banned: true,
      ban_reason: "expired_grace_exhausted",
      ban_message: "宽限期到期",
    };
    mockHexFetch([restrictedHexUser]);
    const update = vi.spyOn(api, "updateAdminUser").mockResolvedValue({
      user: makeDetailUser({ isDisabled: false }),
    });
    vi.spyOn(window, "confirm").mockReturnValue(true);

    const queryClient = renderUserDetail(makeDetailUser({ isDisabled: true }));
    const invalidate = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      await vi.waitFor(() => expect(container.querySelector(".lux-users-ban-banner")).toBeTruthy());
    });

    const banner = container.querySelector(".lux-users-ban-banner");
    expect(banner?.textContent).toContain("该账号当前已禁用");
    expect(banner?.textContent).toContain("禁用原因：到期宽限耗尽：宽限期到期");
    expect(container.textContent).not.toContain("已封禁");
    expect(container.querySelector(".lux-admin-user-lifecycle-panel")?.textContent).toContain("禁用原因");
    expect(container.querySelector(".lux-admin-user-lifecycle-panel")?.textContent).toContain("到期宽限耗尽：宽限期到期");

    const topEnableButton = [...container.querySelectorAll<HTMLButtonElement>(".lux-users-ban-banner button")].find((btn) =>
      btn.textContent?.includes("立即启用"),
    );
    expect(topEnableButton).toBeTruthy();

    await act(async () => {
      topEnableButton?.click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith("user-1", { isDisabled: false }));
    });
    expect(invalidate).toHaveBeenCalledWith(expect.objectContaining({ queryKey: hexAdminUsersQueryKey }));

    // Switch to 会员与积分 tab: top banner stays visible, membership metric shows expiry cleanly without duplicate ban copy.
    const membershipTab = [...container.querySelectorAll<HTMLButtonElement>(".lux-users-segments button")].find((btn) =>
      btn.textContent?.includes("会员与积分"),
    );
    expect(membershipTab).toBeTruthy();
    act(() => {
      membershipTab?.click();
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已到期（2026-01-01）"));
    });
    expect(container.querySelector(".lux-users-ban-banner")?.textContent).toContain("立即启用");
    expect(container.querySelector(".lux-membership-grid")?.textContent).not.toContain("封禁中");
  });

  it("displays Lux single-source disabledReason and disabledMessage even when HexGate membership list is empty", async () => {
    mockHexFetch([]);
    vi.spyOn(api, "adminUsers").mockResolvedValue({
      users: [{
        id: "user-lux-only",
        usernameNormalized: "luxviewer",
        displayName: "Lux 观众",
        isDisabled: true,
        disabledReason: "risk:multi_ip",
        disabledMessage: "同时在 4 个 IP 播放",
        disabledAt: 1767225600,
        isAdmin: false,
        canManageServer: false,
        canRemoteAccess: true,
        canDownload: false,
      }],
    });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    const update = vi.spyOn(api, "updateAdminUser").mockResolvedValue({
      user: {
        id: "user-lux-only",
        usernameNormalized: "luxviewer",
        displayName: "Lux 观众",
        isDisabled: false,
        disabledReason: "",
        disabledMessage: "",
        disabledAt: null,
        isAdmin: false,
      },
    });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);

    renderUsersList();

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("多 IP 并发风控：同时在 4 个 IP 播放"));
    });
    expect(container.textContent).toContain("已禁用");
    expect(container.querySelector(".lux-users-chip-count")?.textContent).toBe("1");

    const inlineEnable = container.querySelector<HTMLButtonElement>('button[aria-label="快捷启用Lux 观众"]');
    expect(inlineEnable).toBeTruthy();
    await act(async () => {
      inlineEnable?.click();
      await vi.waitFor(() => expect(update).toHaveBeenCalledWith("user-lux-only", { isDisabled: false }));
    });
    expect(confirm).toHaveBeenCalledWith(expect.stringContaining("多 IP 并发风控：同时在 4 个 IP 播放"));
  });

  function mockHexFetch(hexUsers: HexAdminUserSummary[]) {
    vi.spyOn(globalThis, "fetch").mockImplementation(async (input) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/hex/users/emby")) {
        return new Response(JSON.stringify({ data: hexUsers }), {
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
      return new Response(JSON.stringify({}), { status: 404 });
    });
  }

  function renderUsersList() {
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    vi.spyOn(api, "adminSettings").mockResolvedValue({
      serverName: "Lux",
      setupCompleted: true,
      userDeletionGraceDays: 7,
      allowPublicRegistration: false,
    } as AdminSettings);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/users"]}>
            <AdminUsersPage />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    return queryClient;
  }

  function renderUserDetail(user: AdminUser) {
    vi.spyOn(api, "adminUser").mockResolvedValue({ user });
    vi.spyOn(api, "adminSettings").mockResolvedValue({
      serverName: "Lux",
      setupCompleted: true,
      userDeletionGraceDays: 7,
      allowPublicRegistration: false,
    } as AdminSettings);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    });
    queryClient.setQueryData(queryKeys.session, { user: { id: "admin-1", isAdmin: true } });
    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/users/user-1"]}>
            <Routes>
              <Route path="/admin/users/:userId" element={<AdminUserDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    return queryClient;
  }
});

function makeDetailUser(overrides: Partial<AdminUser> = {}): AdminUser {
  return {
    id: "user-1",
    usernameNormalized: "viewer",
    displayName: "观众",
    email: "viewer@example.com",
    emailVerifiedAt: null,
    isDisabled: false,
    isAdmin: false,
    canManageServer: false,
    canRemoteAccess: true,
    canDownload: false,
    ...overrides,
  };
}
