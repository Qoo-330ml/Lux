// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { Puzzle, Wallet } from "lucide-react";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ShellContext } from "../src/components/layout/shell-context";
import { AdminLayout } from "../src/features/admin/AdminLayout";
import { AdminPluginMountPage } from "../src/features/plugins/PluginMountPages";
import { PluginUiFrame } from "../src/features/plugins/PluginUiFrame";
import { resolvePluginMountIcon } from "../src/features/plugins/plugin-mount-icons";
import {
  adminPluginMountRoute,
  buildPluginMountFrameUrl,
  userPluginMountRoute,
} from "../src/features/plugins/plugin-mount-url";
import { api } from "../src/lib/api/client";
import type { PluginUiMountView } from "../src/lib/api/types";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

vi.mock("../src/features/admin/useAdminEvents", () => ({ useAdminEvents: () => undefined }));
vi.mock("../src/features/hex/HexAdminEventsBridge", () => ({ HexAdminEventsBridge: () => null }));

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  vi.restoreAllMocks();
  act(() => root.unmount());
  container.remove();
});

async function flushMicrotasks() {
  await act(async () => {
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

describe("plugin UI mount helpers", () => {
  it("builds validated same-origin proxy URLs and rejects external bases", () => {
    expect(
      buildPluginMountFrameUrl(
        { proxyBasePath: "/api/v1/admin/plugins/org.example.ext/ui", entryPath: "/admin/panel" },
        { query: { userId: "u-42" } },
      ),
    ).toBe("/api/v1/admin/plugins/org.example.ext/ui/admin/panel?userId=u-42");

    expect(
      buildPluginMountFrameUrl(
        { proxyBasePath: "/api/v1/public/plugins/org.example.ext/ui", entryPath: "/public/checkout" },
        { subPath: "order/ord-1", extraSearch: "?lang=zh" },
      ),
    ).toBe("/api/v1/public/plugins/org.example.ext/ui/public/checkout/order/ord-1?lang=zh");

    expect(
      buildPluginMountFrameUrl(
        { proxyBasePath: "/api/v1/public/plugins/org.example.ext/ui", entryPath: "/public/page" },
        { subPath: "../admin/secret" },
      ),
    ).toBe("/api/v1/public/plugins/org.example.ext/ui/public/page");

    expect(
      buildPluginMountFrameUrl({ proxyBasePath: "https://evil.example/ui", entryPath: "/" }),
    ).toBeNull();

    expect(adminPluginMountRoute("org.example.ext", "main")).toBe("/admin/p/org.example.ext/main");
    expect(userPluginMountRoute("org.example.ext", "portal")).toBe("/portal/p/org.example.ext/portal");
  });

  it("maps allowlisted icon names and falls back to Puzzle", () => {
    expect(resolvePluginMountIcon("wallet")).toBe(Wallet);
    expect(resolvePluginMountIcon("WALLET")).toBe(Wallet);
    expect(resolvePluginMountIcon("non-existent-icon")).toBe(Puzzle);
    expect(resolvePluginMountIcon(undefined)).toBe(Puzzle);
  });
});

describe("PluginUiFrame", () => {
  const sampleMount: PluginUiMountView = {
    pluginId: "org.example.ext",
    pluginName: "Example Extension",
    mountId: "overview",
    placement: "admin_nav",
    label: "扩展工作台",
    icon: "wallet",
    order: 20,
    entryPath: "/admin/overview",
    publicSlug: null,
    proxyBasePath: "/api/v1/admin/plugins/org.example.ext/ui",
  };

  it("renders header and scoped iframe in standard mode", () => {
    act(() => {
      root.render(<PluginUiFrame mount={sampleMount} query={{ userId: "u-99" }} />);
    });
    expect(container.querySelector("h1")?.textContent).toBe("扩展工作台");
    const iframe = container.querySelector("iframe");
    expect(iframe?.getAttribute("src")).toBe(
      "/api/v1/admin/plugins/org.example.ext/ui/admin/overview?userId=u-99",
    );
  });

  it("omits host header in publicMode", () => {
    act(() => {
      root.render(<PluginUiFrame mount={sampleMount} publicMode />);
    });
    expect(container.querySelector("header")).toBeNull();
    expect(container.querySelector("iframe")).not.toBeNull();
  });

  it("sizes Plugin UI Kit pages to their content and blends the frame into the console", () => {
    act(() => {
      root.render(<PluginUiFrame mount={sampleMount} />);
    });
    const iframe = container.querySelector("iframe") as HTMLIFrameElement;
    expect(iframe.getAttribute("data-lux-autosize")).toBe("true");
    const frameDoc = document.implementation.createHTMLDocument("plugin");
    frameDoc.documentElement.dataset.luxAutosize = "true";
    Object.defineProperty(iframe, "contentDocument", { configurable: true, get: () => frameDoc });
    vi.spyOn(frameDoc.body, "getBoundingClientRect").mockReturnValue({
      height: 987.2,
    } as DOMRect);
    act(() => {
      iframe.dispatchEvent(new Event("load"));
    });
    expect(iframe.style.height).toBe("988px");
    expect(container.querySelector(".lux-plugin-mount-frame-wrap")?.className).toContain(
      "is-auto-height",
    );
  });

  it("keeps the fixed-height frame for pages that did not opt into auto height", () => {
    act(() => {
      root.render(<PluginUiFrame mount={sampleMount} />);
    });
    const iframe = container.querySelector("iframe") as HTMLIFrameElement;
    const frameDoc = document.implementation.createHTMLDocument("plugin");
    Object.defineProperty(iframe, "contentDocument", { configurable: true, get: () => frameDoc });
    act(() => {
      iframe.dispatchEvent(new Event("load"));
    });
    expect(iframe.style.height).toBe("");
    expect(container.querySelector(".lux-plugin-mount-frame-wrap")?.className).not.toContain(
      "is-auto-height",
    );
  });

  it("renders an alert instead of iframe when proxyBasePath is invalid", () => {
    act(() => {
      root.render(
        <PluginUiFrame mount={{ ...sampleMount, proxyBasePath: "javascript:alert(1)" }} />,
      );
    });
    expect(container.querySelector("iframe")).toBeNull();
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("插件页面地址无效");
  });
});

describe("AdminLayout dynamic plugin navigation", () => {
  it("renders no extra plugin nav links when no plugin mounts are active", async () => {
    vi.spyOn(api, "adminPluginUiMounts").mockResolvedValue({ mounts: [] });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <ShellContext.Provider value={{ hasUnifiedSidebar: true }}>
            <MemoryRouter initialEntries={["/admin"]}>
              <Routes>
                <Route path="/admin" element={<AdminLayout />}>
                  <Route index element={<div>dash</div>} />
                </Route>
              </Routes>
            </MemoryRouter>
          </ShellContext.Provider>
        </QueryClientProvider>,
      );
    });
    await flushMicrotasks();

    const subnavLinks = [...container.querySelectorAll("nav.lux-admin-subnav a")];
    expect(subnavLinks.some((a) => a.getAttribute("href")?.startsWith("/admin/p/"))).toBe(false);
  });

  it("merges active admin_nav plugin mounts into console navigation", async () => {
    vi.spyOn(api, "adminPluginUiMounts").mockResolvedValue({
      mounts: [
        {
          pluginId: "org.example.ext",
          pluginName: "Example Extension",
          mountId: "console",
          placement: "admin_nav",
          label: "扩展控制台",
          icon: "wallet",
          order: 10,
          entryPath: "/admin/console",
          proxyBasePath: "/api/v1/admin/plugins/org.example.ext/ui",
        },
        {
          pluginId: "org.example.ext",
          pluginName: "Example Extension",
          mountId: "user-card",
          placement: "admin_user_detail_section",
          label: "用户扩展卡",
          icon: "coins",
          order: 10,
          entryPath: "/admin/user-card",
          proxyBasePath: "/api/v1/admin/plugins/org.example.ext/ui",
        },
      ],
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <ShellContext.Provider value={{ hasUnifiedSidebar: true }}>
            <MemoryRouter initialEntries={["/admin"]}>
              <Routes>
                <Route path="/admin" element={<AdminLayout />}>
                  <Route index element={<div>dash</div>} />
                </Route>
              </Routes>
            </MemoryRouter>
          </ShellContext.Provider>
        </QueryClientProvider>,
      );
    });
    await flushMicrotasks();

    const subnavLinks = [...container.querySelectorAll("nav.lux-admin-subnav a")];
    const pluginLink = subnavLinks.find((a) => a.getAttribute("href") === "/admin/p/org.example.ext/console");
    expect(pluginLink).toBeDefined();
    expect(pluginLink?.textContent).toContain("扩展控制台");
    // User detail section mounts must not leak into top-level admin_nav.
    expect(subnavLinks.some((a) => a.textContent?.includes("用户扩展卡"))).toBe(false);
  });

  it("opens an admin_nav console page from the server ui-mounts response", async () => {
    // Mirrors the JSON emitted by `GET /api/v1/admin/plugins/ui-mounts` (Rust `PluginUiMountView`).
    vi.spyOn(api, "adminPluginUiMounts").mockResolvedValue({
      mounts: [
        {
          pluginId: "org.lux.payment-economy",
          pluginName: "支付与积分体系",
          mountId: "console",
          placement: "admin_nav",
          label: "支付与积分",
          icon: "credit-card",
          order: 60,
          entryPath: "/admin",
          publicSlug: null,
          proxyBasePath: "/api/v1/admin/plugins/org.lux.payment-economy/ui",
        },
      ],
    });
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/admin/p/org.lux.payment-economy/console"]}>
            <Routes>
              <Route path="/admin/p/:pluginId/:mountId" element={<AdminPluginMountPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flushMicrotasks();

    expect(container.textContent).not.toContain("插件页面不可用");
    expect(container.querySelector("iframe")?.getAttribute("src")).toBe(
      "/api/v1/admin/plugins/org.lux.payment-economy/ui/admin",
    );
  });
});
