// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AdminLayout } from "../src/features/admin/AdminLayout";
import { ShellContext } from "../src/components/layout/shell-context";
import { queryKeys } from "../src/lib/api/query-keys";
import type { PluginUiMountView } from "../src/lib/api/types";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

vi.mock("../src/features/admin/useAdminEvents", () => ({ useAdminEvents: () => undefined }));
vi.mock("../src/features/hex/HexAdminEventsBridge", () => ({ HexAdminEventsBridge: () => null }));

let container: HTMLDivElement;
let root: Root;

function render(path: string, hasUnifiedSidebar = false, pluginMounts?: PluginUiMountView[]) {
  const queryClient = new QueryClient();
  if (pluginMounts) {
    queryClient.setQueryData(queryKeys.adminPluginUiMounts, { mounts: pluginMounts });
  }
  act(() => {
    root.render(
      <QueryClientProvider client={queryClient}>
        <ShellContext.Provider value={{ hasUnifiedSidebar }}>
          <MemoryRouter key={path} initialEntries={[path]}>
            <Routes>
              <Route path="/admin" element={<AdminLayout />}>
                <Route index element={<div>dash</div>} />
                <Route path="*" element={<div>page</div>} />
              </Route>
            </Routes>
          </MemoryRouter>
        </ShellContext.Provider>
      </QueryClientProvider>,
    );
  });
}

beforeEach(() => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
});

describe("admin mobile navigation", () => {
  it("shows four primary tabs and a more button in the bottom bar", () => {
    render("/admin");
    const bar = container.querySelector("nav.lux-admin-tabbar");
    expect(bar).not.toBeNull();
    const labels = [...bar!.querySelectorAll(".lux-admin-tab")].map((el) => el.textContent);
    expect(labels).toEqual(["仪表盘", "媒体库", "云盘", "订阅引擎", "更多"]);
  });

  it("opens a sheet with the secondary destinations and closes it on selection", () => {
    render("/admin");
    const more = container.querySelector<HTMLButtonElement>("button.lux-admin-tab-more")!;
    expect(more.getAttribute("aria-expanded")).toBe("false");
    expect(container.querySelector(".lux-admin-more-sheet")).toBeNull();

    act(() => more.click());
    expect(more.getAttribute("aria-expanded")).toBe("true");
    const links = [...container.querySelectorAll(".lux-admin-more-sheet a")].map((el) => el.textContent);
    expect(links).toEqual(["分类与命名", "播放", "插件库", "通知", "用户与权限", "任务与日志", "服务器设置", "更新日志"]);

    act(() => container.querySelector<HTMLAnchorElement>(".lux-admin-more-sheet a")!.click());
    expect(container.querySelector(".lux-admin-more-sheet")).toBeNull();
  });

  it("highlights more when a secondary page is active", () => {
    render("/admin/users");
    expect(container.querySelector(".lux-admin-tab-more")?.classList.contains("is-active")).toBe(true);
  });

  it("renders built-in items in a two-column pill grid and separates plugin extensions", () => {
    render("/admin/plugins", false, [
      {
        pluginId: "p115-pool",
        mountId: "pool",
        placement: "admin_nav",
        label: "115 虚空库",
        icon: "layers",
        entryUrl: "/plugins/p115-pool/pool",
        height: "auto",
      },
    ]);

    const more = container.querySelector<HTMLButtonElement>("button.lux-admin-tab-more")!;
    act(() => more.click());

    const sheet = container.querySelector<HTMLElement>(".lux-admin-more-sheet")!;
    expect(sheet.querySelector(".lux-admin-more-count")?.textContent).toBe("9 项");
    expect(sheet.querySelectorAll(".lux-admin-more-grid").length).toBe(2);
    expect(sheet.querySelector(".lux-admin-more-subhead")?.textContent).toBe("插件扩展");
    expect(sheet.querySelector('a[href="/admin/plugins"]')?.classList.contains("is-active")).toBe(true);
    expect(sheet.querySelector(".lux-admin-more-plugins a")?.textContent).toBe("115 虚空库");
  });

  it("exposes dialog semantics, traps focus, and dismisses the mobile more sheet on Escape restoring focus", () => {
    render("/admin");
    const more = container.querySelector<HTMLButtonElement>("button.lux-admin-tab-more")!;
    act(() => more.click());

    const sheet = container.querySelector<HTMLElement>(".lux-admin-more-sheet")!;
    expect(sheet.getAttribute("role")).toBe("dialog");
    expect(sheet.getAttribute("aria-modal")).toBe("true");
    expect(sheet.getAttribute("aria-labelledby")).toBe("lux-admin-more-sheet-title");
    const links = [...sheet.querySelectorAll<HTMLAnchorElement>("a")];
    expect(document.activeElement).toBe(links[0]);

    // Shift+Tab from first item wraps to last item
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(links[links.length - 1]);

    // Escape closes sheet and restores focus to trigger button
    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(container.querySelector(".lux-admin-more-sheet")).toBeNull();
    expect(more.getAttribute("aria-expanded")).toBe("false");
    expect(document.activeElement).toBe(more);
  });

  it("hides the admin mobile tabbar on /admin/discover so the unified 3+1 shell bar stays active", () => {
    render("/admin/discover");
    expect(container.querySelector("nav.lux-admin-tabbar")).toBeNull();
    expect(container.querySelector(".lux-admin-layout.is-mobile-discover-route")).not.toBeNull();
  });

  it("excludes checkbox and radio inputs from light-theme text input selectors", () => {
    const lightThemeCss = readFileSync(
      resolve(process.cwd(), "src/features/admin/styles/04-admin-light-theme.css"),
      "utf8",
    );
    expect(lightThemeCss).not.toMatch(/\.lux-admin-form input(?::focus)?\s*[,{]/);
    expect(lightThemeCss).not.toMatch(/\.lux-admin-server-form input(?::focus)?\s*[,{]/);
    expect(lightThemeCss).not.toMatch(/\.lux-admin-plugin-dialog-form input(?::focus)?\s*[,{]/);
    expect(lightThemeCss).not.toMatch(/\.lux-admin-schedule-field input(?::focus)?\s*[,{]/);
    expect(lightThemeCss).not.toMatch(/\.lux-admin-root-form input(?::focus)?\s*[,{]/);
    expect(lightThemeCss).not.toMatch(/\.lux-admin-password-row input(?::focus)?\s*[,{]/);
  });

  it("shows compact 10-item console subnav on console routes including rules and settings and hides it on sidebar-pinned routes", () => {
    render("/admin", true);
    const subnav = container.querySelector("nav.lux-admin-subnav");
    expect(subnav).not.toBeNull();
    const labels = [...subnav!.querySelectorAll("a")].map((el) => el.textContent);
    expect(labels).toEqual(["仪表盘", "云盘", "订阅引擎", "分类与命名", "播放", "通知", "用户与权限", "任务与日志", "服务器设置", "更新日志"]);

    render("/admin/rules", true);
    expect(container.querySelector("nav.lux-admin-subnav")).not.toBeNull();
    expect(container.querySelector('nav.lux-admin-subnav a[href="/admin/rules"]')?.classList.contains("is-active")).toBe(true);

    render("/admin/settings", true);
    expect(container.querySelector("nav.lux-admin-subnav")).not.toBeNull();
    expect(container.querySelector('nav.lux-admin-subnav a[href="/admin/settings"]')?.classList.contains("is-active")).toBe(true);

    render("/admin/discover", true);
    expect(container.querySelector("nav.lux-admin-subnav")).toBeNull();

    render("/admin/libraries", true);
    expect(container.querySelector("nav.lux-admin-subnav")).toBeNull();
  });
});
