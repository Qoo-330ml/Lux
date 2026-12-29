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

describe("membership and points entry points & admin visibility", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    writeStoredCsrfToken(null);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("renders a self-service purchase link on the login page", () => {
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

    const payLink = container.querySelector<HTMLAnchorElement>('.lux-auth-pay-link[href="/pay"]');
    expect(payLink).not.toBeNull();
    expect(payLink?.textContent).toContain("会员自助购买");
  });

  it("loads /api/hex/my/me on AccountPage and exposes /portal and /pay links", async () => {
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

    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/hex/my/me")) {
        return jsonResponse({
          data: {
            granules: 360,
            expires_at: "2027-06-01T00:00:00Z",
            never_expires: false,
            is_expired: false,
            days_left: 150,
            checkin_streak: 5,
            groups: [{ id: "g1", name: "VIP" }],
            pay_enabled: true,
          },
        });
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
      await vi.waitFor(() => expect(container.textContent).toContain("当前积分：360"));
    });

    expect(container.textContent).toContain("已连续签到 5 天");
    expect(container.textContent).toContain("2027-06-01");
    expect(container.textContent).toContain("VIP");
    expect(container.querySelector('#membership a[href="/portal"]')).not.toBeNull();
    expect(container.querySelector('#membership a[href="/pay"]')).not.toBeNull();
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/hex/my/me",
      expect.objectContaining({ credentials: "same-origin" }),
    );
  });

  it("shows user points and expiry in AdminUsersPage and links to the membership detail tab", async () => {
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
              granules: 420,
              checkin_streak: 4,
              never_expires: true,
              is_expired: false,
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
      await vi.waitFor(() => expect(container.textContent).toContain("420 积分"));
    });

    const tableLink = container.querySelector<HTMLAnchorElement>(".lux-users-col-membership a");
    expect(tableLink?.getAttribute("href")).toBe("/admin/users/user-1?section=membership");
    expect(tableLink?.textContent).toContain("420 积分");
    expect(tableLink?.textContent).toContain("永不过期");
    expect(tableLink?.textContent).toContain("连签 4 天");

    const cardLink = container.querySelector<HTMLAnchorElement>(".lux-users-card-membership");
    expect(cardLink?.getAttribute("href")).toBe("/admin/users/user-1?section=membership");
    expect(cardLink?.textContent).toContain("420 积分");
  });

  it("displays points & transactions in AdminUserDetailPage membership section and sends CSRF-protected airdrop", async () => {
    writeStoredCsrfToken("csrf-test-token");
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

    let currentGranules = 150;
    const airdropCalls: Array<{ url: string; headers: HeadersInit | undefined; body: string | undefined }> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.includes("/api/hex/users/emby")) {
          return jsonResponse({
            data: [{
              emby_user_id: "user-1",
              emby_user_name: "viewer",
              granules: currentGranules,
              checkin_streak: 3,
              last_checkin_date: "2026-12-28",
              never_expires: false,
              expires_at: "2027-01-31T00:00:00Z",
              is_expired: false,
              ip_threshold: 4,
              groups: ["核心会员"],
            }],
          });
        }
        if (url.includes("/api/hex/admin/points/transactions")) {
          return jsonResponse({
            data: [{
              id: "tx-1",
              emby_user_id: "user-1",
              emby_user_name: "viewer",
              amount_granules: 25,
              balance_after: currentGranules,
              type: "checkin",
              note: "每日签到奖励",
              operator: "system",
              created_at: "2026-12-28T08:00:00Z",
            }],
            total: 1,
            page: 1,
            page_size: 20,
          });
        }
        if (url.includes("/api/hex/admin/points/airdrop") && init?.method === "POST") {
          airdropCalls.push({ url, headers: init.headers, body: typeof init.body === "string" ? init.body : undefined });
          currentGranules += 80;
          return jsonResponse({
            data: { batch_id: "batch-1", target_count: 1, credited_count: 1, total_granules: 80 },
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
          <MemoryRouter initialEntries={["/admin/users/user-1?section=membership"]}>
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
        expect(container.textContent).toContain("150");
        expect(container.textContent).toContain("每日签到奖励");
      });
    });

    const amountInput = container.querySelector<HTMLInputElement>('input[aria-label="发放积分数"]')!;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    await act(async () => {
      setter?.call(amountInput, "80");
      amountInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-membership-airdrop-form")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await vi.waitFor(() => expect(airdropCalls).toHaveLength(1));
    });

    expect(airdropCalls[0]?.headers).toMatchObject({ "X-CSRF-Token": "csrf-test-token" });
    expect(JSON.parse(airdropCalls[0]?.body ?? "{}")).toMatchObject({
      scope: "single",
      emby_user_id: "user-1",
      emby_user_name: "viewer",
      amount: 80,
    });
    await act(async () => {
      await vi.waitFor(() => expect(container.textContent).toContain("已向 观众 发放 80 积分"));
    });
  });
});
