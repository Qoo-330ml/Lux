// @vitest-environment jsdom

import { act } from "react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AccountPage } from "../src/features/account/AccountPage";
import { LuxShell } from "../src/components/layout/LuxShell";
import { ApiError, api } from "../src/lib/api/client";
import { accountSettingsStorageKey, applyAccountTheme, DEFAULT_ACCOUNT_SETTINGS, moveLibrary, readAccountSettings, readStoredAccountSettings, syncDocumentThemeChrome } from "../src/features/account/account-settings";
import { calculateAvatarCrop } from "../src/features/account/avatar-image";
import { ImageVariantsContext } from "../src/lib/media/image-variants";
import type { AccountPreferences, AccountPreferencesUpdate } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const user = {
  id: "user-1",
  usernameNormalized: "owner",
  displayName: "影院主人",
};

const defaultServerPreferences: AccountPreferences = {
  theme: "dark",
  accentColor: "silver",
  showMediaLibraries: true,
  showContinueWatching: true,
  audioLanguage: "原始音轨",
  subtitleLanguage: "简体中文",
  autoPlayNextEpisode: true,
  libraryOrder: [],
  playedPercent: 95,
  version: 0,
  updatedAt: null,
};

function mockAvatarImageProcessing(width = 600, height = 900) {
  const bitmap = { width, height, close: vi.fn() };
  const drawImage = vi.fn();
  const arc = vi.fn();
  const fill = vi.fn();
  const beginPath = vi.fn();
  const context = { drawImage, arc, fill, beginPath, globalCompositeOperation: "source-over" };
  vi.stubGlobal("createImageBitmap", vi.fn().mockResolvedValue(bitmap));
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(context as unknown as CanvasRenderingContext2D);
  vi.spyOn(HTMLCanvasElement.prototype, "toBlob").mockImplementation((callback) => {
    callback(new Blob(["cropped avatar"], { type: "image/png" }));
  });
  return { drawImage, arc, context, bitmap };
}

describe("avatar crop geometry", () => {
  it("centers a square crop and moves it within the source image bounds", () => {
    expect(calculateAvatarCrop(400, 800, { zoom: 1, horizontal: 0, vertical: 0 })).toEqual({
      x: 0,
      y: 200,
      size: 400,
    });
    expect(calculateAvatarCrop(400, 800, { zoom: 2, horizontal: 1, vertical: -1 })).toEqual({
      x: 200,
      y: 0,
      size: 200,
    });
  });
});

describe("account settings", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    localStorage.clear();
    document.documentElement.removeAttribute("data-lux-theme");
    document.documentElement.removeAttribute("data-lux-accent");
    vi.spyOn(api, "libraries").mockResolvedValue({
      libraries: [
        { id: "movies", name: "电影", kind: "MOVIE" },
        { id: "series", name: "剧集", kind: "SERIES" },
      ],
    });
    vi.spyOn(api, "userSettings").mockResolvedValue({ playedPercent: 95 });
    vi.spyOn(api, "accountPreferences").mockResolvedValue({ ...defaultServerPreferences });
    vi.spyOn(api, "updateAccountPreferences").mockImplementation(async (input) => ({
      theme: input.theme,
      accentColor: input.accentColor,
      showMediaLibraries: input.showMediaLibraries,
      showContinueWatching: input.showContinueWatching,
      audioLanguage: input.audioLanguage,
      subtitleLanguage: input.subtitleLanguage,
      autoPlayNextEpisode: input.autoPlayNextEpisode,
      libraryOrder: input.libraryOrder ?? [],
      playedPercent: input.playedPercent,
      version: input.expectedVersion + 1,
      updatedAt: 1_792_382_400,
    }));
    vi.spyOn(api, "libraryOrder").mockResolvedValue({ libraryOrder: [] });
    vi.spyOn(api, "updateLibraryOrder").mockImplementation(async (input) => input);
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  async function waitForPreferencesLoaded() {
    for (let attempt = 0; attempt < 25; attempt += 1) {
      const button = container.querySelector<HTMLButtonElement>('[aria-label="切换到深色模式"]');
      if (button && !button.disabled) return;
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    }
    throw new Error("账户偏好未能在预期时间内加载");
  }

  async function waitForText(text: string) {
    for (let attempt = 0; attempt < 25; attempt += 1) {
      if (container.textContent?.includes(text)) return;
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    }
    throw new Error(`页面未显示预期内容：${text}`);
  }

  async function waitForPreferenceUpdateCalls(count: number) {
    for (let attempt = 0; attempt < 25; attempt += 1) {
      if (vi.mocked(api.updateAccountPreferences).mock.calls.length >= count) return;
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    }
    throw new Error(`账户偏好更新请求未达到 ${count} 次`);
  }

  async function waitForLocalAccent(accentColor: string) {
    for (let attempt = 0; attempt < 25; attempt += 1) {
      const cached = localStorage.getItem(accountSettingsStorageKey(user.id));
      if (cached && JSON.parse(cached).accentColor === accentColor) return;
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
    }
    throw new Error(`本地账户偏好缓存未更新为 ${accentColor}`);
  }

  it("provides safe defaults and keeps the library order within its list", () => {
    expect(readAccountSettings()).toEqual(DEFAULT_ACCOUNT_SETTINGS);
    expect(moveLibrary(["movies", "series"], 1, "up")).toEqual(["series", "movies"]);
    expect(moveLibrary(["movies", "series"], 0, "up")).toEqual(["movies", "series"]);
  });

  it("keeps local preferences isolated between accounts", () => {
    localStorage.setItem(accountSettingsStorageKey("user-a"), JSON.stringify({ theme: "light" }));

    expect(readAccountSettings("user-a").theme).toBe("light");
    expect(readAccountSettings("user-b").theme).toBe("dark");
  });

  it("distinguishes stored legacy preferences from defaults and malformed data", () => {
    expect(readStoredAccountSettings(user.id)).toBeNull();
    expect(readAccountSettings(user.id)).toEqual(DEFAULT_ACCOUNT_SETTINGS);

    localStorage.setItem(accountSettingsStorageKey(user.id), "{");
    expect(readStoredAccountSettings(user.id)).toBeNull();

    localStorage.setItem(accountSettingsStorageKey(user.id), JSON.stringify({
      theme: "light",
      accentColor: "ocean",
      showContinueWatching: false,
      libraryOrder: ["movies", 17],
      unexpected: "ignored",
    }));
    expect(readStoredAccountSettings(user.id)).toEqual({
      ...DEFAULT_ACCOUNT_SETTINGS,
      theme: "light",
      accentColor: "ocean",
      showContinueWatching: false,
      libraryOrder: ["movies"],
      playedPercent: 95,
    });
  });

  it("returns no legacy snapshot when browser storage access fails", () => {
    vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new Error("localStorage unavailable");
    });

    expect(readStoredAccountSettings(user.id)).toBeNull();
  });

  it("defaults to podcast when no valid accent preference is saved", () => {
    expect(readAccountSettings(user.id).accentColor).toBe("silver");
    localStorage.setItem(accountSettingsStorageKey(user.id), JSON.stringify({ accentColor: "unknown" }));
    expect(readAccountSettings(user.id).accentColor).toBe("silver");
  });

  it.each(["silver", "podcast", "berry", "ocean", "amber", "mint"])("keeps the saved %s accent preference", (accentColor) => {
    localStorage.setItem(accountSettingsStorageKey(user.id), JSON.stringify({ accentColor }));
    expect(readAccountSettings(user.id).accentColor).toBe(accentColor);
  });

  it("switches the favicon to match the selected theme", () => {
    const favicon = document.createElement("link");
    favicon.rel = "icon";
    document.head.append(favicon);

    applyAccountTheme("light");
    expect(favicon.href).toBe("http://localhost:3000/favicon.svg");

    applyAccountTheme("dark");
    expect(favicon.href).toBe("http://localhost:3000/favicon-white.svg");
  });

  it("keeps iOS status bar translucent and syncs theme-color across default, grouped, and immersive modes", () => {
    const themeColor = document.createElement("meta");
    themeColor.name = "theme-color";
    const statusBar = document.createElement("meta");
    statusBar.name = "apple-mobile-web-app-status-bar-style";
    document.head.append(themeColor, statusBar);

    try {
      applyAccountTheme("light", { chromeMode: "default" });
      expect(document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.content).toBe("#ffffff");
      expect(statusBar.content).toBe("black-translucent");

      syncDocumentThemeChrome("grouped", "light");
      expect(document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.content).toBe("#f2f2f7");
      expect(statusBar.content).toBe("black-translucent");

      syncDocumentThemeChrome("immersive", "light");
      expect(document.querySelector('meta[name="theme-color"]')).toBeNull();
      expect(statusBar.content).toBe("black-translucent");

      // Theme updates while on an immersive top surface must not re-inject a solid bar.
      applyAccountTheme("dark");
      expect(document.querySelector('meta[name="theme-color"]')).toBeNull();
      expect(statusBar.content).toBe("black-translucent");

      syncDocumentThemeChrome("default", "dark");
      expect(document.querySelector<HTMLMetaElement>('meta[name="theme-color"]')?.content).toBe("#000000");
      expect(statusBar.content).toBe("black-translucent");
    } finally {
      syncDocumentThemeChrome("default", "dark");
      document.querySelector('meta[name="theme-color"]')?.remove();
      statusBar.remove();
    }
  });

  it("uses saved server preferences instead of older local cache values", async () => {
    localStorage.setItem(accountSettingsStorageKey(user.id), JSON.stringify({
      theme: "light",
      accentColor: "berry",
      showMediaLibraries: false,
    }));
    vi.mocked(api.accountPreferences).mockResolvedValueOnce({
      ...defaultServerPreferences,
      theme: "dark",
      accentColor: "ocean",
      showMediaLibraries: true,
      version: 2,
      updatedAt: 1_792_382_400,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    expect(container.querySelector<HTMLButtonElement>('[aria-label="切换到深色模式"]')?.getAttribute("aria-pressed")).toBe("true");
    expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.getAttribute("aria-pressed")).toBe("true");
    expect(api.updateAccountPreferences).not.toHaveBeenCalled();
    expect(JSON.parse(localStorage.getItem(accountSettingsStorageKey(user.id)) ?? "{}")).toMatchObject({
      theme: "dark",
      accentColor: "ocean",
    });
  });

  it("imports an existing local preference snapshot only when the server has no version", async () => {
    localStorage.setItem(accountSettingsStorageKey(user.id), JSON.stringify({
      theme: "light",
      accentColor: "ocean",
      showMediaLibraries: false,
      showContinueWatching: false,
      audioLanguage: "日本語",
      subtitleLanguage: "关闭字幕",
      autoPlayNextEpisode: false,
      libraryOrder: ["series", "movies"],
      playedPercent: 95,
    }));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    expect(api.updateAccountPreferences).toHaveBeenCalledTimes(1);
    expect(api.updateAccountPreferences).toHaveBeenCalledWith({
      expectedVersion: 0,
      theme: "light",
      accentColor: "ocean",
      showMediaLibraries: false,
      showContinueWatching: false,
      audioLanguage: "日本語",
      subtitleLanguage: "关闭字幕",
      autoPlayNextEpisode: false,
      libraryOrder: ["series", "movies"],
      playedPercent: 95,
    });
    expect(container.querySelector<HTMLButtonElement>('[aria-label="切换到浅色模式"]')?.getAttribute("aria-pressed")).toBe("true");
  });

  it("shows a conflict and stops sending preference updates after a stale version", async () => {
    vi.mocked(api.updateAccountPreferences).mockRejectedValueOnce(
      new ApiError("账户偏好已在其他页面更新", { code: "VERSION_CONFLICT", status: 409 }),
    );
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.click();
    });
    await waitForText("偏好已在其他设备更新，请刷新账户设置后再保存");

    expect(container.textContent).toContain("偏好已在其他设备更新，请刷新账户设置后再保存");
    expect(api.updateAccountPreferences).toHaveBeenCalledTimes(1);
    expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 琥珀"]')?.disabled).toBe(true);
  });

  it("keeps the selected value after a network error and allows a later retry", async () => {
    vi.mocked(api.updateAccountPreferences).mockRejectedValueOnce(new Error("网络暂不可用"));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.click();
    });
    await waitForText("账户偏好保存失败：网络暂不可用");
    expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.getAttribute("aria-pressed")).toBe("true");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 琥珀"]')?.click();
    });
    await waitForPreferenceUpdateCalls(2);
    await waitForLocalAccent("amber");
    expect(vi.mocked(api.updateAccountPreferences).mock.calls[1]?.[0].expectedVersion).toBe(0);
  });

  it("serializes quick preference changes and uses the returned version for the next save", async () => {
    let resolveFirst!: (preferences: AccountPreferences) => void;
    vi.mocked(api.updateAccountPreferences).mockImplementationOnce((input: AccountPreferencesUpdate) => new Promise((resolve) => {
      resolveFirst = (preferences) => resolve(preferences);
      void input;
    }));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.click();
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 莓果"]')?.click();
    });
    expect(api.updateAccountPreferences).toHaveBeenCalledTimes(1);
    expect(vi.mocked(api.updateAccountPreferences).mock.calls[0]?.[0].expectedVersion).toBe(0);

    await act(async () => {
      resolveFirst({
        ...defaultServerPreferences,
        accentColor: "ocean",
        version: 1,
        updatedAt: 1_792_382_400,
      });
    });
    await waitForPreferenceUpdateCalls(2);
    await waitForLocalAccent("berry");

    expect(vi.mocked(api.updateAccountPreferences).mock.calls[1]?.[0]).toMatchObject({
      expectedVersion: 1,
      accentColor: "berry",
    });
  });

  it("keeps account preference controls disabled after a load error until retry succeeds", async () => {
    vi.mocked(api.accountPreferences).mockRejectedValueOnce(new Error("服务暂不可用"));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForText("账户偏好读取失败：服务暂不可用");
    expect(container.querySelector<HTMLButtonElement>('[aria-label="切换到深色模式"]')?.disabled).toBe(true);
    expect(api.updateAccountPreferences).not.toHaveBeenCalled();

    await act(async () => {
      Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
        .find((button) => button.textContent?.includes("重试"))
        ?.click();
    });
    await waitForPreferencesLoaded();
  });

  it("persists the selected accent color for the current account", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.click();
    });

    expect(document.documentElement.dataset.luxAccent).toBe("ocean");
    expect(JSON.parse(localStorage.getItem(accountSettingsStorageKey(user.id)) ?? "{}")).toMatchObject({ accentColor: "ocean" });

    const silverOption = container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 银灰"]');
    expect(silverOption).not.toBeNull();
    await act(async () => { silverOption?.click(); });
    expect(silverOption?.getAttribute("aria-pressed")).toBe("true");
    expect(document.documentElement.dataset.luxAccent).toBe("silver");
    expect(JSON.parse(localStorage.getItem(accountSettingsStorageKey(user.id)) ?? "{}")).toMatchObject({ accentColor: "silver" });

    await act(async () => {
      const lightOption = Array.from(container.querySelectorAll<HTMLButtonElement>(".lux-theme-options button"))
        .find((button) => button.textContent === "浅色");
      lightOption?.click();
    });
    expect(document.documentElement.dataset.luxTheme).toBe("light");
    expect(readAccountSettings(user.id)).toMatchObject({ theme: "light", accentColor: "silver" });
  });

  it("renders the current account settings sections", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.querySelector("h1")?.textContent).toBe("账户设置");
    expect(container.textContent).not.toContain("YOUR LUX PROFILE");
    expect(container.textContent).toContain("主题");
    expect(container.textContent).toContain("首页排版");
    expect(container.textContent).toContain("播放");
    expect(container.textContent).toContain("账户");
    expect(container.querySelector("#appearance .lux-setting-divider")).toBeNull();
    expect(container.querySelector('[aria-label="上移媒体库 剧集"]')).toBeTruthy();
  });

  it("submits the self-service password change and clears the form after success", async () => {
    const updatePassword = vi.spyOn(api, "updatePassword").mockResolvedValue();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const currentPassword = container.querySelector<HTMLInputElement>('input[autocomplete="current-password"]');
    const newPassword = container.querySelectorAll<HTMLInputElement>('input[autocomplete="new-password"]');
    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    await act(async () => {
      setValue?.call(currentPassword, "old password");
      currentPassword?.dispatchEvent(new Event("input", { bubbles: true }));
      currentPassword?.dispatchEvent(new Event("change", { bubbles: true }));
      setValue?.call(newPassword[0], "new password");
      newPassword[0]?.dispatchEvent(new Event("input", { bubbles: true }));
      newPassword[0]?.dispatchEvent(new Event("change", { bubbles: true }));
      setValue?.call(newPassword[1], "new password");
      newPassword[1]?.dispatchEvent(new Event("input", { bubbles: true }));
      newPassword[1]?.dispatchEvent(new Event("change", { bubbles: true }));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-password-panel button[type='submit']")?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(updatePassword).toHaveBeenCalledWith({
      currentPassword: "old password",
      newPassword: "new password",
    });
    expect(currentPassword?.value).toBe("");
    expect(newPassword[0]?.value).toBe("");
    expect(newPassword[1]?.value).toBe("");
    expect(container.textContent).toContain("密码已修改");
  });

  it("defaults to the administrator library order and lets a user turn it off", async () => {
    const update = vi.spyOn(api, "updateUserSettings").mockResolvedValue({
      playedPercent: 95,
      useAdminLibraryOrder: false,
      libraryOrderForced: false,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const toggle = container.querySelector<HTMLInputElement>("input[aria-label='按照管理员顺序排序']");
    expect(toggle?.checked).toBe(true);
    await act(async () => {
      toggle?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(update).toHaveBeenCalledWith({ useAdminLibraryOrder: false });
  });

  it("locks the administrator order toggle when the server forces it", async () => {
    vi.mocked(api.userSettings).mockResolvedValueOnce({
      playedPercent: 95,
      useAdminLibraryOrder: true,
      libraryOrderForced: true,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const toggle = container.querySelector<HTMLInputElement>("input[aria-label='按照管理员顺序排序']");
    expect(toggle?.checked).toBe(true);
    expect(toggle?.disabled).toBe(true);
  });

  it("keeps logout beside the sidebar account identity without the device and permission card", async () => {
    const logout = vi.spyOn(api, "logout").mockResolvedValue();
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={{ ...user, canManageServer: true }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const profileCard = container.querySelector(".lux-account-profile-card");
    expect(profileCard?.querySelector(".lux-account-logout-button")?.textContent).toContain("退出登录");
    expect(profileCard?.textContent).toContain(user.usernameNormalized);
    expect(container.querySelector(".lux-account-footer-card")).toBeNull();
    expect(container.textContent).not.toContain("当前设备");
    expect(container.textContent).not.toContain("账户权限");

    await act(async () => {
      profileCard?.querySelector<HTMLButtonElement>(".lux-account-logout-button")?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(logout).toHaveBeenCalledOnce();
  });

  it("saves the personal automatic watched threshold", async () => {
    const update = vi.spyOn(api, "updateUserSettings").mockResolvedValue({ playedPercent: 82, preferencesVersion: 1 });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const input = container.querySelector<HTMLInputElement>('[aria-label="自动标记已看百分比"]');
    expect(input?.value).toBe("95");
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, "82");
      input?.dispatchEvent(new Event("input", { bubbles: true }));
      input?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")].find((button) => button.textContent === "保存")?.click();
    });

    expect(update).toHaveBeenCalledWith({ playedPercent: 82, expectedVersion: 0 });
    expect(container.textContent).toContain("播放阈值已保存");
  });

  it("blocks further account preference writes after a stale threshold version", async () => {
    const update = vi.spyOn(api, "updateUserSettings").mockRejectedValue(
      new ApiError("账户偏好已在其他页面更新", { code: "VERSION_CONFLICT", status: 409 }),
    );
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();
    await act(async () => {
      [...container.querySelectorAll<HTMLButtonElement>("button")].find((button) => button.textContent === "保存")?.click();
    });

    expect(update).toHaveBeenCalledWith({ playedPercent: 95, expectedVersion: 0 });
    expect(container.textContent).toContain("偏好已在其他设备更新，请刷新账户设置后再保存");
    expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.disabled).toBe(true);
  });

  it("uploads an avatar to the server only after the user explicitly saves it", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const { drawImage, arc, context } = mockAvatarImageProcessing();
    vi.spyOn(api, "accountProfile").mockResolvedValue({ user: { ...user, email: null, emailVerifiedAt: null } });
    const fetchMock = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ avatarUrl: "/api/v1/auth/avatar" }), { status: 200 }),
    );

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/account"]}>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route path="/account" element={<AccountPage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const file = new File(["avatar"], "avatar.png", { type: "image/png" });
    const input = container.querySelector<HTMLInputElement>('input[type="file"]');
    expect(Array.from(container.querySelectorAll("button")).some((button) => button.textContent?.includes("保存头像"))).toBe(true);
    Object.defineProperty(input, "files", { configurable: true, value: [file] });

    await act(async () => {
      input?.dispatchEvent(new Event("change", { bubbles: true }));
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await vi.waitFor(() => {
      const button = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
        .find((candidate) => candidate.textContent?.includes("保存头像"));
      expect(button).toBeTruthy();
      expect(button?.disabled).toBe(false);
    });
    const zoom = container.querySelector<HTMLInputElement>('[aria-label="头像缩放"]');
    const verticalPosition = container.querySelector<HTMLInputElement>('[aria-label="头像垂直位置"]');
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(zoom, "2");
      zoom?.dispatchEvent(new Event("input", { bubbles: true }));
      zoom?.dispatchEvent(new Event("change", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(verticalPosition, "0.25");
      verticalPosition?.dispatchEvent(new Event("input", { bubbles: true }));
      verticalPosition?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const saveButton = Array.from(container.querySelectorAll<HTMLButtonElement>("button"))
      .find((button) => button.textContent?.includes("保存头像"));

    await act(async () => {
      saveButton?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(fetchMock).toHaveBeenCalledWith(
      "/api/v1/auth/avatar",
      expect.objectContaining({ method: "PUT", credentials: "same-origin" }),
    );
    expect(drawImage).toHaveBeenCalledWith(expect.anything(), 150, 375, 300, 300, 0, 0, 512, 512);
    expect(context.globalCompositeOperation).toBe("destination-in");
    expect(arc).toHaveBeenCalledWith(256, 256, 256, 0, Math.PI * 2);
    expect(context.fill).toHaveBeenCalledOnce();
    const uploadBody = fetchMock.mock.calls.find(([url]) => url === "/api/v1/auth/avatar")?.[1]?.body;
    expect(uploadBody).toBeInstanceOf(File);
    expect((uploadBody as File).type).toBe("image/png");
    expect((uploadBody as File).name).toBe("avatar.png");
    expect(container.querySelector<HTMLImageElement>(".lux-avatar img")?.getAttribute("src")).toMatch(
      /^\/api\/v1\/auth\/avatar\?v=\d+$/,
    );
    expect(localStorage.getItem("lux.account.avatar:user-1")).toBeNull();
    expect(container.textContent).toContain("头像已保存");
  });

  it("lets the user adjust the avatar crop before saving a non-square image", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/account"]}>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route path="/account" element={<AccountPage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const file = new File(["portrait"], "portrait.png", { type: "image/png" });
    const input = container.querySelector<HTMLInputElement>('input[type="file"]');
    Object.defineProperty(input, "files", { configurable: true, value: [file] });

    await act(async () => {
      input?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await vi.waitFor(async () => {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
      expect(container.querySelector('[aria-label="头像裁切预览"]')).not.toBeNull();
    });

    expect(container.querySelector<HTMLInputElement>('[aria-label="头像缩放"]')?.type).toBe("range");
    expect(container.querySelector<HTMLInputElement>('[aria-label="头像水平位置"]')?.type).toBe("range");
    expect(container.querySelector<HTMLInputElement>('[aria-label="头像垂直位置"]')?.type).toBe("range");
    expect(container.querySelector<HTMLButtonElement>('[aria-label="重置头像裁切"]')).not.toBeNull();
    expect(container.textContent).toContain("保存后会生成透明边缘的圆形头像。");
  });

  it("persists a changed theme and reorders libraries from an accessible control", async () => {
    vi.mocked(api.userSettings).mockResolvedValueOnce({ playedPercent: 95, useAdminLibraryOrder: false, libraryOrderForced: false });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="切换到浅色模式"]')?.click();
      container.querySelector<HTMLButtonElement>('[aria-label="上移媒体库 剧集"]')?.click();
    });

    expect(document.documentElement.dataset.luxTheme).toBe("light");
    expect(JSON.parse(localStorage.getItem(accountSettingsStorageKey(user.id)) ?? "{}")).toMatchObject({
      theme: "light",
      libraryOrder: ["series", "movies"],
    });
    expect(container.querySelector(".lux-account-library-row")?.textContent).toContain("剧集");
  });

  it("includes the virtual collections library in the saved order", async () => {
    const collectionsLibraryId = "00000000-0000-7000-8000-000000000538";
    vi.mocked(api.libraries).mockResolvedValueOnce({
      libraries: [
        { id: "movies", name: "电影", kind: "MOVIE" },
        { id: "series", name: "剧集", kind: "SERIES" },
        { id: collectionsLibraryId, name: "合集", kind: "MIXED" },
      ],
    });
    vi.mocked(api.userSettings).mockResolvedValueOnce({ playedPercent: 95, useAdminLibraryOrder: false, libraryOrderForced: false });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container.textContent).toContain("合集");
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="上移媒体库 合集"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(api.updateLibraryOrder).toHaveBeenCalledWith({
      libraryOrder: ["movies", collectionsLibraryId, "series"],
      expectedVersion: 0,
    });
    expect(container.textContent).toContain("媒体库顺序已保存");
  });

  it("supports dragging one library row before another", async () => {
    vi.mocked(api.userSettings).mockResolvedValueOnce({ playedPercent: 95, useAdminLibraryOrder: false, libraryOrderForced: false });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const rows = container.querySelectorAll<HTMLElement>(".lux-account-library-row");
    await act(async () => {
      rows[1]?.dispatchEvent(new Event("dragstart", { bubbles: true }));
    });
    await act(async () => {
      rows[0]?.dispatchEvent(new Event("dragover", { bubbles: true, cancelable: true }));
      rows[0]?.dispatchEvent(new Event("drop", { bubbles: true }));
    });

    expect(container.querySelector(".lux-account-library-row")?.textContent).toContain("剧集");
  });

  it("drops the old image preference from browser settings", () => {
    localStorage.setItem(accountSettingsStorageKey(user.id), JSON.stringify({
      ...DEFAULT_ACCOUNT_SETTINGS, optimizedImages: true,
    }));
    expect(readAccountSettings(user.id)).not.toHaveProperty("optimizedImages");
  });

  it.each([false, true])("never shows a personal optimized image switch (global=%s)", async (enabled) => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <ImageVariantsContext.Provider value={{ enabled }}>
              <AccountPage user={user} />
            </ImageVariantsContext.Provider>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();
    expect(container.querySelector('[aria-label="使用优化图片"]')).toBeNull();
  });

  it("validates playedPercent integer range and omits unchanged email when saving display name", async () => {
    vi.spyOn(api, "accountProfile").mockResolvedValue({
      user: { ...user, email: null, emailVerifiedAt: null, pendingEmail: "pending@example.test" },
    });
    const updateProfile = vi.spyOn(api, "updateAccountProfile").mockResolvedValue({
      user: { ...user, displayName: "新昵称", email: null, emailVerifiedAt: null, pendingEmail: "pending@example.test" },
    });
    const updateSettings = vi.spyOn(api, "updateUserSettings").mockResolvedValue({ playedPercent: 95 });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();
    await waitForText("待验证邮箱：pending@example.test");

    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    const thresholdInput = container.querySelector<HTMLInputElement>('[aria-label="自动标记已看百分比"]');
    await act(async () => {
      setValue?.call(thresholdInput, "");
      thresholdInput?.dispatchEvent(new Event("input", { bubbles: true }));
      thresholdInput?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-account-playback-threshold")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    });
    expect(updateSettings).not.toHaveBeenCalled();
    expect(container.textContent).toContain("请输入 1 到 100 之间的整数");

    const nameInput = container.querySelector<HTMLInputElement>(".lux-account-profile-form input:not([readonly]):not([type='email'])");
    await act(async () => {
      setValue?.call(nameInput, "新昵称");
      nameInput?.dispatchEvent(new Event("input", { bubbles: true }));
      nameInput?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-account-profile-form")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(updateProfile).toHaveBeenCalledWith({ displayName: "新昵称" });
    expect(container.textContent).toContain("账户资料已保存");
    expect(container.textContent).not.toContain("验证邮件已发送");
  });

  it("rejects unsupported avatar file types and oversized files with an error alert before reading", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    const input = container.querySelector<HTMLInputElement>('input[type="file"]');
    expect(input).not.toBeNull();

    const gif = new File(["gif"], "avatar.gif", { type: "image/gif" });
    Object.defineProperty(input, "files", { configurable: true, value: [gif] });
    await act(async () => {
      input?.dispatchEvent(new Event("change", { bubbles: true }));
    });

    expect(container.querySelector('[role="alert"]')?.textContent).toContain("JPEG、PNG 或 WebP");
    expect(container.querySelector('[aria-label="头像裁切预览"]')).toBeNull();

    const oversized = new File(["png"], "huge.png", { type: "image/png" });
    Object.defineProperty(oversized, "size", { configurable: true, value: 21 * 1024 * 1024 });
    Object.defineProperty(input, "files", { configurable: true, value: [oversized] });
    await act(async () => {
      input?.dispatchEvent(new Event("change", { bubbles: true }));
    });

    expect(container.querySelector('[role="alert"]')?.textContent).toContain("20 MiB");
    expect(container.querySelector('[aria-label="头像裁切预览"]')).toBeNull();
  });

  it("recovers cleanly from zero-dimension or broken avatar previews without hiding the saved avatar", async () => {
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/account"]}>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route path="/account" element={<AccountPage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    const savedSrc = container.querySelector<HTMLImageElement>(".lux-settings-avatar img")?.getAttribute("src");
    expect(savedSrc).toBe("/api/v1/auth/avatar");

    const input = container.querySelector<HTMLInputElement>('input[type="file"]');
    const selectValidPng = async (name: string) => {
      const file = new File(["png"], name, { type: "image/png" });
      Object.defineProperty(input, "files", { configurable: true, value: [file] });
      await act(async () => {
        input?.dispatchEvent(new Event("change", { bubbles: true }));
      });
      await vi.waitFor(async () => {
        await act(async () => {
          await new Promise((resolve) => setTimeout(resolve, 10));
        });
        expect(container.querySelector(".lux-avatar-crop-preview img")).not.toBeNull();
      });
    };

    await selectValidPng("zero.png");
    const previewImg = container.querySelector<HTMLImageElement>(".lux-avatar-crop-preview img");
    expect(previewImg).not.toBeNull();
    Object.defineProperty(previewImg, "naturalWidth", { configurable: true, value: 0 });
    Object.defineProperty(previewImg, "naturalHeight", { configurable: true, value: 0 });
    await act(async () => {
      previewImg?.dispatchEvent(new Event("load"));
    });

    expect(container.querySelector('[role="alert"]')?.textContent).toContain("头像图片尺寸无效");
    expect(container.querySelector('[aria-label="头像裁切预览"]')).toBeNull();
    expect(container.querySelector<HTMLImageElement>(".lux-settings-avatar img")?.getAttribute("src"))
      .toBe("/api/v1/auth/avatar");

    await selectValidPng("corrupt.png");
    const corruptPreview = container.querySelector<HTMLImageElement>(".lux-avatar-crop-preview img");
    expect(corruptPreview).not.toBeNull();
    await act(async () => {
      corruptPreview?.dispatchEvent(new Event("error"));
    });

    expect(container.querySelector('[role="alert"]')?.textContent).toContain("头像图片无法预览");
    expect(container.querySelector('[aria-label="头像裁切预览"]')).toBeNull();
    expect(container.querySelector<HTMLImageElement>(".lux-settings-avatar img")?.getAttribute("src"))
      .toBe("/api/v1/auth/avatar");
  });

  it("ignores stale FileReader completions when a newer avatar file is selected", async () => {
    type ControlledReader = {
      result: string | ArrayBuffer | null;
      onload: (() => void) | null;
      onerror: (() => void) | null;
      onabort: (() => void) | null;
      abort: ReturnType<typeof vi.fn>;
      readAsDataURL: (file: File) => void;
    };
    const readers: ControlledReader[] = [];
    vi.stubGlobal("FileReader", class {
      result: string | ArrayBuffer | null = null;
      onload: (() => void) | null = null;
      onerror: (() => void) | null = null;
      onabort: (() => void) | null = null;
      abort = vi.fn(() => { this.onabort?.(); });
      readAsDataURL = vi.fn();

      constructor() {
        readers.push(this);
      }
    });

    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    const input = container.querySelector<HTMLInputElement>('input[type="file"]');
    const pick = async (name: string) => {
      const file = new File([name], name, { type: "image/png" });
      Object.defineProperty(input, "files", { configurable: true, value: [file] });
      await act(async () => {
        input?.dispatchEvent(new Event("change", { bubbles: true }));
      });
    };

    await pick("first.png");
    await pick("second.png");
    expect(readers).toHaveLength(2);
    expect(readers[0].abort).toHaveBeenCalledOnce();

    await act(async () => {
      readers[1].result = "data:image/png;base64,SECOND";
      readers[1].onload?.();
    });
    expect(container.querySelector<HTMLImageElement>(".lux-avatar-crop-preview img")?.getAttribute("src"))
      .toBe("data:image/png;base64,SECOND");

    await act(async () => {
      readers[0].result = "data:image/png;base64,FIRST";
      readers[0].onload?.();
    });
    expect(container.querySelector<HTMLImageElement>(".lux-avatar-crop-preview img")?.getAttribute("src"))
      .toBe("data:image/png;base64,SECOND");

    vi.unstubAllGlobals();
  });

  it("preserves queued edits and unsaved playedPercent drafts while earlier saves resolve", async () => {
    const pendingResolvers: Array<(preferences: AccountPreferences) => void> = [];
    vi.mocked(api.updateAccountPreferences).mockImplementation((input: AccountPreferencesUpdate) => new Promise((resolve) => {
      pendingResolvers.push((prefs) => resolve(prefs));
      void input;
    }));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    const percentInput = container.querySelector<HTMLInputElement>('[aria-label="自动标记已看百分比"]')!;
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(percentInput, "88");
      percentInput.dispatchEvent(new Event("input", { bubbles: true }));
      percentInput.dispatchEvent(new Event("change", { bubbles: true }));
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="切换到浅色模式"]')?.click();
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 莓果"]')?.click();
    });
    expect(api.updateAccountPreferences).toHaveBeenCalledTimes(1);

    await act(async () => {
      pendingResolvers[0]({
        ...defaultServerPreferences,
        theme: "light",
        accentColor: "podcast",
        version: 1,
        updatedAt: 1_792_382_400,
      });
    });

    // While save B is in flight, UI must still show berry and unsaved playedPercent draft "88".
    expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 莓果"]')?.getAttribute("aria-pressed")).toBe("true");
    expect(percentInput.value).toBe("88");

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 琥珀"]')?.click();
    });

    await vi.waitFor(() => expect(pendingResolvers.length).toBe(2));
    expect(vi.mocked(api.updateAccountPreferences).mock.calls[1]?.[0]).toMatchObject({
      expectedVersion: 1,
      theme: "light",
      accentColor: "berry",
    });

    await act(async () => {
      pendingResolvers[1]({
        ...defaultServerPreferences,
        theme: "light",
        accentColor: "berry",
        version: 2,
        updatedAt: 1_792_382_401,
      });
    });
    await vi.waitFor(() => expect(pendingResolvers.length).toBe(3));
    expect(vi.mocked(api.updateAccountPreferences).mock.calls[2]?.[0]).toMatchObject({
      expectedVersion: 2,
      theme: "light",
      accentColor: "amber",
    });

    await act(async () => {
      pendingResolvers[2]({
        ...defaultServerPreferences,
        theme: "light",
        accentColor: "amber",
        version: 3,
        updatedAt: 1_792_382_402,
      });
    });
    await waitForLocalAccent("amber");
    expect(percentInput.value).toBe("88");
  });

  it("serializes LuxShell theme toggles with AccountPage preference mutations and recovers from 409 via inline refresh", async () => {
    let resolveAccent!: (preferences: AccountPreferences) => void;
    vi.mocked(api.updateAccountPreferences)
      .mockImplementationOnce(() => new Promise((resolve) => {
        resolveAccent = resolve;
      }))
      .mockResolvedValueOnce({
        ...defaultServerPreferences,
        accentColor: "ocean",
        theme: "light",
        version: 2,
        updatedAt: 1_792_382_401,
      })
      .mockRejectedValueOnce(
        new ApiError("账户偏好已在其他页面更新", { code: "VERSION_CONFLICT", status: 409 }),
      )
      .mockResolvedValueOnce({
        ...defaultServerPreferences,
        accentColor: "mint",
        theme: "light",
        version: 6,
        updatedAt: 1_792_382_405,
      });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/account"]}>
            <Routes>
              <Route element={<LuxShell user={user} />}>
                <Route path="/account" element={<AccountPage user={user} />} />
              </Route>
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 海蓝"]')?.click();
      container.querySelector<HTMLButtonElement>('[aria-label="切换到浅色外观"]')?.click();
    });
    expect(api.updateAccountPreferences).toHaveBeenCalledTimes(1);

    await act(async () => {
      resolveAccent({
        ...defaultServerPreferences,
        accentColor: "ocean",
        version: 1,
        updatedAt: 1_792_382_400,
      });
    });
    await waitForPreferenceUpdateCalls(2);
    expect(vi.mocked(api.updateAccountPreferences).mock.calls[1]?.[0]).toMatchObject({
      expectedVersion: 1,
      accentColor: "ocean",
      theme: "light",
    });

    // Trigger an external 409 conflict, then recover via the inline refresh button without page reload.
    vi.mocked(api.accountPreferences).mockResolvedValue({
      ...defaultServerPreferences,
      accentColor: "ocean",
      theme: "light",
      version: 5,
      updatedAt: 1_792_382_404,
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 琥珀"]')?.click();
    });
    await waitForText("偏好已在其他设备更新，请刷新账户设置后再保存");
    expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 薄荷"]')?.disabled).toBe(true);

    const refreshButton = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((btn) => btn.textContent?.includes("刷新账户设置"));
    expect(refreshButton).toBeTruthy();

    await act(async () => {
      refreshButton?.click();
    });
    await vi.waitFor(() => {
      expect(container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 薄荷"]')?.disabled).toBe(false);
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="选择强调色 薄荷"]')?.click();
    });
    await waitForPreferenceUpdateCalls(4);
    expect(vi.mocked(api.updateAccountPreferences).mock.calls[3]?.[0]).toMatchObject({
      expectedVersion: 5,
      accentColor: "mint",
    });
  });

  it("omits libraryOrder from non-order account preference updates so stale/deleted library IDs do not cause 400 errors", async () => {
    vi.mocked(api.accountPreferences).mockResolvedValueOnce({
      ...defaultServerPreferences,
      libraryOrder: ["deleted-library-id", "movies"],
      version: 4,
      updatedAt: 1_792_382_400,
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    await act(async () => {
      container.querySelector<HTMLButtonElement>('[aria-label="切换到浅色模式"]')?.click();
    });
    await waitForPreferenceUpdateCalls(1);

    const payload = vi.mocked(api.updateAccountPreferences).mock.calls[0]?.[0];
    expect(payload).toMatchObject({
      expectedVersion: 4,
      theme: "light",
    });
    expect(payload).not.toHaveProperty("libraryOrder");
  });

  it("labels HOMEVIDEOS libraries accurately instead of falling back to 混合媒体库", async () => {
    vi.mocked(api.libraries).mockResolvedValueOnce({
      libraries: [
        { id: "movies", name: "电影", kind: "MOVIE" },
        { id: "home-vids", name: "生活记录", kind: "HOMEVIDEOS" },
      ],
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    const rows = [...container.querySelectorAll(".lux-account-library-row")];
    const homeRow = rows.find((row) => row.textContent?.includes("生活记录"));
    expect(homeRow?.textContent).toContain("其他视频库");
    expect(homeRow?.textContent).not.toContain("混合媒体库");
  });

  it("enforces maxLength=1024 on password fields and distinguishes alert errors from status notices", async () => {
    vi.spyOn(api, "updatePassword").mockRejectedValueOnce(new Error("当前密码错误"));
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter>
            <AccountPage user={user} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await waitForPreferencesLoaded();

    const passwordInputs = [...container.querySelectorAll<HTMLInputElement>(".lux-password-panel input[type='password']")];
    expect(passwordInputs).toHaveLength(3);
    for (const input of passwordInputs) {
      expect(input.maxLength).toBe(1024);
    }

    const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    const fillPasswords = async (currentVal: string, nextVal: string, confirmVal: string) => {
      await act(async () => {
        setValue?.call(passwordInputs[0], currentVal);
        passwordInputs[0].dispatchEvent(new Event("input", { bubbles: true }));
        setValue?.call(passwordInputs[1], nextVal);
        passwordInputs[1].dispatchEvent(new Event("input", { bubbles: true }));
        setValue?.call(passwordInputs[2], confirmVal);
        passwordInputs[2].dispatchEvent(new Event("input", { bubbles: true }));
      });
    };

    // Client validation mismatch -> role="alert" + lux-error-copy.
    await fillPasswords("old-pass", "new-pass-1", "new-pass-2");
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-password-panel")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
    });
    const mismatchFeedback = container.querySelector<HTMLElement>(".lux-password-footer p");
    expect(mismatchFeedback?.getAttribute("role")).toBe("alert");
    expect(mismatchFeedback?.className).toContain("lux-error-copy");
    expect(mismatchFeedback?.textContent).toContain("两次输入的新密码不一致");

    // Server error -> role="alert" + lux-error-copy.
    await fillPasswords("wrong-pass", "new-pass-1", "new-pass-1");
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-password-panel")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const serverErrorFeedback = container.querySelector<HTMLElement>(".lux-password-footer p");
    expect(serverErrorFeedback?.getAttribute("role")).toBe("alert");
    expect(serverErrorFeedback?.className).toContain("lux-error-copy");
    expect(serverErrorFeedback?.textContent).toContain("当前密码错误");

    // Success -> role="status" + lux-account-notice.
    vi.mocked(api.updatePassword).mockResolvedValueOnce();
    await fillPasswords("old-pass", "new-pass-1", "new-pass-1");
    await act(async () => {
      container.querySelector<HTMLFormElement>(".lux-password-panel")?.dispatchEvent(
        new Event("submit", { bubbles: true, cancelable: true }),
      );
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const successFeedback = container.querySelector<HTMLElement>(".lux-password-footer p");
    expect(successFeedback?.getAttribute("role")).toBe("status");
    expect(successFeedback?.className).toContain("lux-account-notice");
    expect(successFeedback?.textContent).toContain("密码已修改");
  });
});
