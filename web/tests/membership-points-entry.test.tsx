// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AccountPage } from "../src/features/account/AccountPage";
import { AdminUserDetailPage } from "../src/features/admin/AdminUserManagementPage";
import { AdminUsersPage } from "../src/features/admin/AdminUsersPage";
import { LoginPage } from "../src/features/auth/LoginPage";
import { api } from "../src/lib/api/client";
import { writeStoredCsrfToken } from "../src/lib/api/transport";
import type { AdminSettings, AdminUser } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("decoupled core entry points (no embedded payment/points, native My Requests)", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    writeStoredCsrfToken(null);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("does not render a hardcoded /pay purchase link on the login page", () => {
    vi.spyOn(api, "loginBackground").mockResolvedValue({ source: "STATIC", images: [] });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <LoginPage />
        </QueryClientProvider>,
      );
    });

    expect(container.querySelector('a[href="/pay"]')).toBeNull();
    expect(container.textContent).not.toContain("会员自助购买");
  });

  it("renders native My Media Requests on AccountPage and supports CSRF-protected withdraw", async () => {
    writeStoredCsrfToken("csrf-portal-token");
    vi.spyOn(api, "accountProfile").mockResolvedValue({
      user: { id: "user-1", usernameNormalized: "alice", displayName: "Alice", email: "alice@example.com" },
    } as never);
    vi.spyOn(api, "libraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "userSettings").mockResolvedValue({ playedPercent: 95 } as never);
    vi.spyOn(api, "accountPreferences").mockResolvedValue({
      theme: "dark",
      accentColor: "silver",
      showMediaLibraries: true,
      showContinueWatching: true,
      audioLanguage: "auto",
      subtitleLanguage: "auto",
      autoPlayNextEpisode: true,
      libraryOrder: [],
      playedPercent: 90,
      version: 1,
      updatedAt: null,
    });

    let withdrawn = false;
    const withdrawCalls: Array<{ url: string; method?: string; headers?: HeadersInit }> = [];
    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url === "/api/hex/portal/media-requests") {
        return jsonResponse({
          items: withdrawn
            ? []
            : [{
                id: 42,
                kind: "movie",
                tmdb_id: 1001,
                title: "沙丘 2",
                year: 2024,
                requested_seasons: [],
                status: "pending",
                charge_status: "none",
                can_withdraw: true,
                created_at: "2026-12-28T08:00:00Z",
              }],
        });
      }
      if (url === "/api/hex/portal/media-requests/42" && init?.method === "DELETE") {
        withdrawCalls.push({ url, method: init.method, headers: init.headers });
        withdrawn = true;
        return jsonResponse({ ok: true });
      }
      return jsonResponse({}, 404);
    });
    vi.stubGlobal("fetch", fetchMock);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/account/user-1"]}>
            <Routes>
              <Route
                path="/account/:userId"
                element={
                  <AccountPage
                    user={{ id: "user-1", usernameNormalized: "alice", displayName: "Alice" }}
                  />
                }
              />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("沙丘 2"));
    });

    expect(container.querySelector('a[href="/portal"]')).toBeNull();
    expect(container.querySelector('a[href="/pay"]')).toBeNull();
    expect(container.querySelector("#requests")).not.toBeNull();
    expect(container.textContent).toContain("待审核");

    const withdrawBtn = [...container.querySelectorAll<HTMLButtonElement>("#requests button")].find((btn) =>
      btn.textContent?.includes("撤回"),
    );
    expect(withdrawBtn).toBeDefined();

    await act(async () => {
      withdrawBtn?.click();
      await vi.waitFor(() => expect(withdrawCalls).toHaveLength(1));
    });

    expect(withdrawCalls[0]?.headers).toMatchObject({ "X-CSRF-Token": "csrf-portal-token" });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已撤回《沙丘 2》的求片申请"));
    });
  });

  it("shows user expiry and IP threshold in AdminUsersPage without points and links to validity tab", async () => {
    const mockUsers: AdminUser[] = [{
      id: "user-1",
      usernameNormalized: "viewer",
      displayName: "观众",
      isDisabled: false,
      isAdmin: false,
      canManageServer: false,
      canRemoteAccess: true,
      canDownload: false,
    }];
    vi.spyOn(api, "adminUsers").mockResolvedValue({ users: mockUsers, totalCount: 1 });
    vi.spyOn(api, "adminLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "adminUserPermissionPresets").mockResolvedValue({ presets: [] });
    vi.spyOn(api, "adminSettings").mockResolvedValue({ userDeletionGraceDays: 7 } as AdminSettings);
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.includes("/api/hex/users/emby")) {
          return jsonResponse({
            data: [{
              emby_user_id: "user-1",
              emby_user_name: "viewer",
              never_expires: true,
              is_expired: false,
              ip_threshold: 4,
              effective_ip_threshold: 2,
              groups: ["尊享组"],
            }],
          });
        }
        return jsonResponse({}, 404);
      }),
    );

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

    await act(async () => {
      await vi.waitFor(() => {
        const cell = container.querySelector<HTMLAnchorElement>(".lux-users-membership-cell");
        expect(cell?.textContent).toContain("永不过期");
      });
    });

    const tableLink = container.querySelector<HTMLAnchorElement>(".lux-users-membership-cell");
    expect(tableLink?.getAttribute("href")).toBe("/admin/users/user-1?section=validity");
    expect(tableLink?.textContent).toContain("4 IP");
    expect(tableLink?.textContent).toContain("永不过期");
    expect(tableLink?.textContent).not.toContain("积分");

    const cardLink = container.querySelector<HTMLAnchorElement>(".lux-users-card-membership");
    expect(cardLink?.getAttribute("href")).toBe("/admin/users/user-1?section=validity");
    expect(cardLink?.textContent).toContain("永不过期");
    expect(cardLink?.textContent).not.toContain("积分");
  });

  it("displays validity and group editors in AdminUserDetailPage without points or airdrop UI", async () => {
    vi.spyOn(api, "adminUser").mockResolvedValue({
      user: {
        id: "user-1",
        usernameNormalized: "viewer",
        displayName: "观众",
        isDisabled: false,
        isAdmin: false,
        email: "viewer@example.com",
      },
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.includes("/api/hex/users/emby/groups")) {
          return jsonResponse({ data: [{ id: "g1", name: "核心组", members: ["user-1"] }] });
        }
        if (url.includes("/api/hex/users/emby")) {
          return jsonResponse({
            data: [{
              emby_user_id: "user-1",
              emby_user_name: "viewer",
              never_expires: false,
              expires_at: "2027-01-31T00:00:00Z",
              is_expired: false,
              ip_threshold: 4,
              groups: ["核心组"],
            }],
          });
        }
        return jsonResponse({}, 404);
      }),
    );

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/users/user-1?section=validity"]}>
            <Routes>
              <Route path="/admin/users" element={<div />} />
              <Route path="/admin/users/:userId" element={<AdminUserDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      await vi.waitFor(() => {
        expect(container.textContent).toContain("2027-01-31 到期");
        expect(container.textContent).toContain("4 IP");
      });
    });

    expect(container.querySelector('input[aria-label="发放积分数"]')).toBeNull();
    expect(container.textContent).not.toContain("积分流水");
  });
});
