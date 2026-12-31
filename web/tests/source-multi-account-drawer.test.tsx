// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ToastContext } from "@/lib/toast";
import SourceInstanceEditorDrawer from "@/pages/subscriptions/SourceInstanceEditorDrawer";
import { buildEditDraft } from "@/pages/subscriptions/sourcePluginUtils";
import type { PluginDescriptor, PluginInstance } from "@/pages/subscriptions/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function setInputValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, "value")?.set;
  setter?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.dispatchEvent(new Event("change", { bubbles: true }));
}

async function flushUi() {
  await act(async () => {
    await Promise.resolve();
    await new Promise(resolve => setTimeout(resolve, 0));
  });
}

const dian115Plugin: PluginDescriptor = {
  id: "dian115",
  category: "source",
  manifest: {
    id: "dian115",
    category: "source",
    display_name: "颠影（MADREEL）115 影视库",
    version: "0.3.0",
    api_version: "vfs.v1",
    actions: [
      { id: "add_account", title: "添加账号" },
      { id: "remove_account", title: "移除账号" },
      { id: "entitlements", title: "查询额度" },
      { id: "account_info", title: "账号信息" },
    ],
    config_schema: {
      fields: [
        { key: "base_url", label: "站点地址", type: "url", default: "https://m.dian115.com" },
      ],
    },
  },
};

const hdhavenPlugin: PluginDescriptor = {
  id: "hdhaven",
  category: "source",
  manifest: {
    id: "hdhaven",
    category: "source",
    display_name: "栖影 HDHaven",
    version: "0.3.0",
    api_version: "vfs.v1",
    auth_flows: [
      {
        id: "oauth",
        title: "栖影 OAuth 一键授权",
        kind: "oauth",
        callback_action: "complete_oauth_callback",
        auth_check_fields: ["access_token", "oauth_account_label"],
        account_label_field: "oauth_account_label",
      },
    ],
    actions: [
      { id: "add_account", title: "添加账号" },
      { id: "remove_account", title: "移除账号" },
      { id: "account_info", title: "查询账号" },
    ],
    config_schema: {
      fields: [
        { key: "base_url", label: "栖影站点地址", type: "url", default: "https://hdhaven.net" },
      ],
    },
  },
};

describe("SourceInstanceEditorDrawer multi-account cards & popup login", () => {
  let container: HTMLDivElement;
  let root: Root;
  const originalFetch = globalThis.fetch;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => {
      root.unmount();
    });
    container.remove();
    globalThis.fetch = originalFetch;
    vi.restoreAllMocks();
  });

  it("renders dian115 account cards, adds a second account via login popup, and removes an account", async () => {
    let accountsState = [
      {
        index: 0,
        account_key: "first@example.com",
        email: "first@example.com",
        nickname: "颠影一号",
        points: 100,
        vip: true,
        unlock_remaining: 5,
        unlock_limit: 10,
        checked_in_today: true,
        ok: true,
      },
    ];
    const recordedCalls: Array<{ url: string; method: string; body: unknown }> = [];

    globalThis.fetch = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const method = (init?.method || "GET").toUpperCase();
      const body = init?.body ? JSON.parse(String(init.body)) : null;
      recordedCalls.push({ url, method, body });

      if (url.endsWith("/plugins/dian115/instances/dian115-1/actions/entitlements")) {
        return new Response(
          JSON.stringify({
            ok: true,
            message: "ok",
            data: {
              account_count: accountsState.length,
              available_account_count: accountsState.length,
              total_points: accountsState.reduce((acc, a) => acc + a.points, 0),
              accounts: accountsState,
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }

      if (url.endsWith("/plugins/dian115/instances/dian115-1/actions/add_account")) {
        accountsState = [
          ...accountsState,
          {
            index: 1,
            account_key: "second@example.com",
            email: "second@example.com",
            nickname: "颠影二号",
            points: 50,
            vip: false,
            unlock_remaining: 3,
            unlock_limit: 5,
            checked_in_today: false,
            ok: true,
          },
        ];
        return new Response(
          JSON.stringify({
            ok: true,
            message: "已添加颠影账号「颠影二号」（当前共 2 个账号）",
            data: {
              config_patch: {
                username: "",
                password: "__CLEAR__",
                token: "__CLEAR__",
                extra: { accounts: "first@example.com|p1\nsecond@example.com|p2" },
              },
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }

      if (url.endsWith("/plugins/dian115/instances/dian115-1/actions/remove_account")) {
        accountsState = accountsState.slice(0, 1);
        return new Response(
          JSON.stringify({
            ok: true,
            message: "已移除账号",
            data: {
              config_patch: {
                username: "",
                extra: { accounts: "first@example.com|p1" },
              },
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }

      if (url.endsWith("/plugins/dian115/instances/dian115-1/ui-config") && (method === "PATCH" || method === "PUT")) {
        return new Response(JSON.stringify({ ok: true }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }

      return new Response(JSON.stringify({ error: `unexpected ${method} ${url}` }), { status: 404 });
    }) as typeof fetch;

    const inst: PluginInstance = {
      id: "dian115-1",
      name: "颠影主实例",
      category: "source",
      type: "dian115",
      enabled: true,
      base_url: "https://m.dian115.com",
      extra: {},
    };
    const draft = buildEditDraft(inst, [dian115Plugin]);
    const onSaved = vi.fn();

    await act(async () => {
      root.render(
        createElement(
          ToastContext.Provider,
          { value: { toast: vi.fn() } },
          createElement(SourceInstanceEditorDrawer, {
            draft,
            copiedRSSKey: "",
            onCopyRSSLink: vi.fn(),
            onClose: vi.fn(),
            onSaved,
            onDeleted: vi.fn(),
            onCatalogRefresh: vi.fn(),
          }),
        ),
      );
    });
    await flushUi();

    // 1. Initial render shows 1 account card and NO permanent email/password inputs in drawer
    expect(document.body.textContent).toContain("已登录账号");
    expect(document.body.textContent).toContain("颠影一号");
    expect(document.body.textContent).toContain("1/1 可用");
    expect(document.querySelector("#source-add-email")).toBeNull();
    expect(document.querySelector("#source-add-password")).toBeNull();

    // 2. Click "添加账号" to open login modal
    const addBtn = Array.from(document.querySelectorAll("button")).find(b =>
      b.textContent?.includes("添加账号"),
    );
    expect(addBtn).toBeTruthy();
    await act(async () => {
      addBtn!.click();
    });
    await flushUi();

    const emailInput = document.querySelector("#source-add-email") as HTMLInputElement | null;
    const passwordInput = document.querySelector("#source-add-password") as HTMLInputElement | null;
    expect(emailInput).toBeTruthy();
    expect(passwordInput).toBeTruthy();

    await act(async () => {
      setInputValue(emailInput!, "second@example.com");
      setInputValue(passwordInput!, "secret-pass");
    });

    const submitBtn = Array.from(document.querySelectorAll("button")).find(b =>
      b.textContent?.includes("登录并添加"),
    );
    expect(submitBtn).toBeTruthy();
    await act(async () => {
      submitBtn!.click();
    });
    await flushUi();

    // 3. Second account card appears immediately and ui-config patch was persisted
    expect(document.querySelectorAll("[data-account-card-index]").length).toBe(2);
    expect(document.body.textContent).toContain("颠影二号");
    expect(document.body.textContent).toContain("2/2 可用");
    expect(
      recordedCalls.some(
        c => c.url.endsWith("/plugins/dian115/instances/dian115-1/ui-config") && (c.method === "PATCH" || c.method === "PUT"),
      ),
    ).toBe(true);
    expect(onSaved).toHaveBeenCalled();

    // 4. Remove second account via card's "移除" button + confirm dialog
    const secondCard = document.querySelector('[data-account-card-index="1"]');
    expect(secondCard).toBeTruthy();
    const removeBtn = Array.from(secondCard!.querySelectorAll("button")).find(b =>
      b.textContent?.includes("移除"),
    );
    expect(removeBtn).toBeTruthy();
    await act(async () => {
      removeBtn!.click();
    });
    await flushUi();

    const confirmRemoveBtn = Array.from(document.querySelectorAll("button")).find(b =>
      b.textContent?.includes("确认移除"),
    );
    expect(confirmRemoveBtn).toBeTruthy();
    await act(async () => {
      confirmRemoveBtn!.click();
    });
    await flushUi();

    expect(document.querySelectorAll("[data-account-card-index]").length).toBe(1);
    expect(document.body.textContent).not.toContain("颠影二号");
  });

  it("renders hdhaven account cards with OAuth + Token add controls", async () => {
    globalThis.fetch = vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.endsWith("/plugins/hdhaven/instances/hdhaven-1/actions/account_info")) {
        return new Response(
          JSON.stringify({
            ok: true,
            message: "ok",
            data: {
              account_count: 2,
              available_account_count: 2,
              total_points: 420,
              accounts: [
                {
                  index: 0,
                  account_key: "h1",
                  nickname: "栖影主号",
                  user_number: "888",
                  is_primary: true,
                  ok: true,
                  points: 300,
                  is_member: true,
                  member_type: "永V",
                  unlimited_quota: true,
                  checkin_today: true,
                },
                {
                  index: 1,
                  account_key: "h2",
                  nickname: "栖影副号",
                  user_number: "999",
                  is_primary: false,
                  ok: true,
                  points: 120,
                  daily_limit: 20,
                  checkin_today: false,
                },
              ],
            },
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }
      return new Response(JSON.stringify({ error: `unexpected ${url}` }), { status: 404 });
    }) as typeof fetch;

    const inst: PluginInstance = {
      id: "hdhaven-1",
      name: "栖影",
      category: "source",
      type: "hdhaven",
      enabled: true,
      base_url: "https://hdhaven.net",
      extra: {},
    };
    const draft = buildEditDraft(inst, [hdhavenPlugin]);

    await act(async () => {
      root.render(
        createElement(
          ToastContext.Provider,
          { value: { toast: vi.fn() } },
          createElement(SourceInstanceEditorDrawer, {
            draft,
            copiedRSSKey: "",
            onCopyRSSLink: vi.fn(),
            onClose: vi.fn(),
            onSaved: vi.fn(),
            onDeleted: vi.fn(),
            onCatalogRefresh: vi.fn(),
          }),
        ),
      );
    });
    await flushUi();

    expect(document.querySelectorAll("[data-account-card-index]").length).toBe(2);
    expect(document.body.textContent).toContain("栖影主号");
    expect(document.body.textContent).toContain("栖影副号");
    expect(document.body.textContent).toContain("总积分 420");
    expect(document.body.textContent).toContain("+ 添加账号");
    expect(document.body.textContent).toContain("Token 添加");
  });
});
