// @vitest-environment jsdom

import { QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, useNavigate } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { App, RouteErrorBoundary } from "../src/app/App";
import { createAppQueryClient, shouldRetryQuery } from "../src/app/query-client";
import { AccountPage } from "../src/features/account/AccountPage";
import { AvatarContext } from "../src/lib/auth/avatar-context";
import { api, ApiError } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";
import { SESSION_LOGOUT_STORAGE_KEY } from "../src/lib/api/session";
import { writeStoredCsrfToken } from "../src/lib/api/transport";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("App shell resilience (Domain 1 P1s)", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    localStorage.clear();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    localStorage.clear();
    vi.restoreAllMocks();
  });

  it("skips retries for 4xx ApiError responses and retries transient 5xx/network errors once", () => {
    expect(shouldRetryQuery(0, new ApiError("bad request", { status: 400 }))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError("unauthorized", { status: 401 }))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError("forbidden", { status: 403 }))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError("not found", { status: 404 }))).toBe(false);
    expect(shouldRetryQuery(0, new ApiError("conflict", { status: 409 }))).toBe(false);

    expect(shouldRetryQuery(0, new ApiError("server error", { status: 500 }))).toBe(true);
    expect(shouldRetryQuery(1, new ApiError("server error", { status: 500 }))).toBe(false);
    expect(shouldRetryQuery(0, new Error("network down"))).toBe(true);
    expect(shouldRetryQuery(1, new Error("network down"))).toBe(false);
  });

  it("converges global 401 query and mutation errors into a single me invalidation when signed in", async () => {
    const queryClient = createAppQueryClient();
    queryClient.setQueryData(queryKeys.me, {
      user: { id: "u-1", usernameNormalized: "alice", canManageServer: false },
    });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries").mockResolvedValue();

    await expect(
      queryClient.fetchQuery({
        queryKey: ["favorites"],
        queryFn: () => Promise.reject(new ApiError("expired", { status: 401 })),
      }),
    ).rejects.toThrow("expired");

    expect(invalidateSpy).toHaveBeenCalledTimes(1);
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.me });

    invalidateSpy.mockClear();
    const mutation = queryClient.getMutationCache().build(queryClient, {
      mutationFn: () => Promise.reject(new ApiError("expired", { status: 401 })),
    });
    await expect(mutation.execute(undefined)).rejects.toThrow("expired");

    expect(invalidateSpy).toHaveBeenCalledTimes(1);
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.me });
  });

  it("clears local CSRF token cleanly when logout returns 401", async () => {
    writeStoredCsrfToken("stale-csrf");
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ error: { code: "UNAUTHORIZED", message: "会话已过期" } }), {
        status: 401,
        headers: { "Content-Type": "application/json" },
      }),
    );

    await expect(api.logout()).resolves.toBeUndefined();
    expect(localStorage.getItem("lux_csrf_token")).toBeNull();
  });

  it("reacts to cross-tab logout storage events by clearing caches and revalidating session", async () => {
    const queryClient = createAppQueryClient();
    writeStoredCsrfToken("tab-token");
    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    const meSpy = vi.spyOn(api, "me")
      .mockResolvedValueOnce({
        user: { id: "u-1", usernameNormalized: "alice", canManageServer: false },
        serverName: "Lux",
      })
      .mockRejectedValue(new ApiError("会话已退出", { status: 401 }));
    vi.spyOn(api, "homeCarousel").mockResolvedValue({ items: [] });
    vi.spyOn(api, "homeLibraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "homeContinueWatching").mockResolvedValue({ items: [], total: 0 });
    vi.spyOn(api, "loginBackground").mockResolvedValue({ source: "STATIC", images: [] });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/"]}>
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await vi.waitFor(() => {
      expect(meSpy).toHaveBeenCalledTimes(1);
      expect(container.querySelector(".lux-app")).not.toBeNull();
    });
    queryClient.setQueryData(queryKeys.favorites, { items: [{ id: "fav-1" }] });

    await act(async () => {
      window.dispatchEvent(new StorageEvent("storage", {
        key: SESSION_LOGOUT_STORAGE_KEY,
        newValue: String(Date.now()),
      }));
    });

    await vi.waitFor(() => expect(meSpy).toHaveBeenCalledTimes(2));
    expect(queryClient.getQueryData(queryKeys.favorites)).toBeUndefined();
    expect(localStorage.getItem("lux_csrf_token")).toBeNull();
  });

  it("scrolls to top on forward navigation and preserves scroll position on POP navigation", async () => {
    const scrollTo = vi.spyOn(window, "scrollTo").mockImplementation(() => {});
    const queryClient = createAppQueryClient();
    vi.spyOn(api, "setupStatus").mockResolvedValue({ initialized: true });
    vi.spyOn(api, "me").mockRejectedValue(new ApiError("未登录", { status: 401 }));
    vi.spyOn(api, "loginBackground").mockResolvedValue({ source: "STATIC", images: [] });

    let nav: ReturnType<typeof useNavigate> | undefined;
    function NavigatorBridge() {
      nav = useNavigate();
      return null;
    }

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/login"]}>
            <NavigatorBridge />
            <App />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    expect(scrollTo).not.toHaveBeenCalled();

    await act(async () => {
      nav?.("/register");
    });
    expect(scrollTo).toHaveBeenCalledTimes(1);
    expect(scrollTo).toHaveBeenCalledWith(0, 0);

    scrollTo.mockClear();
    await act(async () => {
      nav?.(-1);
    });
    expect(scrollTo).not.toHaveBeenCalled();
  });

  it("resets RouteErrorBoundary when resetKey changes across navigations", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    function MaybeThrow({ shouldThrow }: { shouldThrow: boolean }) {
      if (shouldThrow) throw new Error("chunk failed");
      return <div data-testid="recovered">恢复正常</div>;
    }

    await act(async () => {
      root.render(
        <RouteErrorBoundary resetKey="k1:/broken:">
          <MaybeThrow shouldThrow />
        </RouteErrorBoundary>,
      );
    });
    expect(container.textContent).toContain("页面加载失败");

    await act(async () => {
      root.render(
        <RouteErrorBoundary resetKey="k2:/recovered:">
          <MaybeThrow shouldThrow={false} />
        </RouteErrorBoundary>,
      );
    });
    expect(container.querySelector('[data-testid="recovered"]')?.textContent).toBe("恢复正常");
    expect(consoleError).toHaveBeenCalled();
  });

  it("displays logout errors inline with role=alert inside the account profile card", async () => {
    const queryClient = createAppQueryClient();
    vi.spyOn(api, "accountProfile").mockResolvedValue({
      user: {
        id: "u-1",
        usernameNormalized: "alice",
        displayName: "Alice",
        canManageServer: false,
        email: null,
        pendingEmail: null,
        emailVerifiedAt: null,
      },
    });
    vi.spyOn(api, "libraries").mockResolvedValue({ libraries: [] });
    vi.spyOn(api, "userSettings").mockResolvedValue({
      playedPercent: 95,
      useAdminLibraryOrder: true,
      libraryOrderForced: false,
      preferencesVersion: 1,
    });
    vi.spyOn(api, "accountPreferences").mockResolvedValue({
      version: 1,
      theme: "dark",
      accentColor: "podcast",
      showMediaLibraries: true,
      showContinueWatching: true,
      audioLanguage: "原始音轨",
      subtitleLanguage: "关闭字幕",
      autoPlayNextEpisode: true,
      libraryOrder: [],
      playedPercent: 95,
    });
    vi.spyOn(api, "logout").mockRejectedValue(new Error("网络断开，退出失败"));

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/account/u-1"]}>
            <AvatarContext.Provider value={{ avatarUrl: null, setAvatarUrl: () => {} }}>
              <AccountPage user={{ id: "u-1", usernameNormalized: "alice", displayName: "Alice", canManageServer: false }} />
            </AvatarContext.Provider>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    const logoutButton = container.querySelector<HTMLButtonElement>(".lux-account-logout-button");
    expect(logoutButton).not.toBeNull();
    await act(async () => {
      logoutButton?.click();
    });

    await vi.waitFor(() => {
      const alert = container.querySelector(".lux-account-profile-card [role=\"alert\"]");
      expect(alert?.textContent).toContain("网络断开，退出失败");
    });
  });
});
