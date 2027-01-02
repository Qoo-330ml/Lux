// @vitest-environment jsdom

import { act, createRef } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import QRCode from "qrcode";
import { ExternalPlayerButton } from "../src/features/detail/ExternalPlayerButton";
import { HexPackageInstallDialog } from "../src/features/admin/plugins/HexPackageInstallDialog";
import { DiscoverDetailModal } from "../src/features/discover/DiscoverDetailModal";
import { api } from "../src/lib/api/client";
import { writeStoredCsrfToken } from "../src/lib/api/transport";
import type { DiscoverChartItem } from "../src/lib/api/types";
import { safeHttpUrl } from "@/lib/utils";
import { ToastContext } from "@/lib/toast";
import { defaultConfig, type ConfigData, type CookieEntry } from "@/lib/config";
import UploadTaskDrawer from "@/components/UploadTaskDrawer";
import LocalRootsDrawer from "@/components/LocalRootsDrawer";
import PipelineDefaultsDrawer from "@/components/PipelineDefaultsDrawer";
import RemoteFolderPicker from "@/components/RemoteFolderPicker";
import PluginAuthModal from "@/components/PluginAuthModal";
import QRCodeModal from "@/components/QRCodeModal";
import Open115Modal from "@/components/Open115Modal";
import EpisodePlanDrawer from "@/components/EpisodePlanDrawer";
import CredentialsDialog, { type CredentialsDialogHandle } from "@/pages/account/CredentialsDialog";
import { Account115Workspace } from "@/pages/account/Account115Workspace";
import { PTKeepaliveTab } from "@/pages/subscriptions/PTKeepaliveTab";
import MediaResourceSearchResultCard from "@/pages/subscriptions/MediaResourceSearchResultCard";
import TorrentDetailDrawer from "@/pages/downloaders/TorrentDetailDrawer";
import { UploadContent } from "@/pages/Upload";
import type { ActiveSearchResultItem, DownloaderTask } from "@/pages/subscriptions/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const testToastValue = { toast: () => {} };

function ToastProvider({ children }: { children: React.ReactNode }) {
  return <ToastContext.Provider value={testToastValue}>{children}</ToastContext.Provider>;
}

async function flushUi(ms = 20) {
  await act(async () => {
    await Promise.resolve();
    await new Promise((resolve) => setTimeout(resolve, ms));
  });
}

function setInputValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  setter?.call(input, value);
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

function makeDiscoverItem(id: string, title: string, tmdbId: number): DiscoverChartItem {
  return {
    id,
    tmdbId,
    kind: "movie",
    title,
    originalTitle: null,
    year: 2025,
    rating: 8.5,
    votes: 1000,
    overview: "Overview",
    genres: ["科幻"],
    releaseDate: "2025-01-01",
    posterUrl: null,
    backdropUrl: null,
    rank: 1,
    heatScore: 100,
    heatLabel: null,
    platforms: [],
    localItemId: null,
    subscribed: false,
    subscriptionId: null,
  };
}

function makeGuestCookie(name: string, cookie: string): CookieEntry {
  return {
    name,
    cookie,
    enabled: true,
    load_balance_enabled: true,
    public_pool_scope: "all",
    public_pool_groups: [],
    owner_emby_user_id: "",
    owner_emby_user_name: "",
    personal_transfer_enabled: true,
    bound_emby_users: [],
    bound_emby_groups: [],
    guest_cleanup_enabled: false,
    guest_cleanup_low: 70,
    guest_cleanup_high: 90,
  };
}

function makeDownloaderTask(hash: string, name: string, category: string): DownloaderTask {
  return {
    info_hash: hash,
    name,
    state: "downloading",
    progress: 0.5,
    total_size: 1024 * 1024,
    downloaded: 512 * 1024,
    uploaded: 0,
    download_speed: 1024,
    upload_speed: 0,
    ratio: 0,
    eta: 60,
    save_path: "/downloads",
    category,
    tags: [category],
    added_at: 1700000000,
    download_limit: 0,
    upload_limit: 0,
    files: [{ index: 0, name: `${name}.mkv`, size: 1024 * 1024, progress: 0.5, priority: 1, selected: true }],
    trackers: [],
    peers: [],
  };
}

describe("Web & Hex-web bug fixes (G-34..G-40, M-27..M-31)", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    writeStoredCsrfToken("");
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("G-34: UploadTaskDrawer, LocalRootsDrawer, and PipelineDefaultsDrawer block edit/save on GET /api/config failure and support retry", async () => {
    let attempts = 0;
    const putCalls: string[] = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const method = (init?.method ?? "GET").toUpperCase();
        if (method === "PUT") {
          putCalls.push(String(input));
          return new Response(JSON.stringify({ ok: true }), { status: 200 });
        }
        attempts += 1;
        if (attempts <= 3) {
          return new Response(JSON.stringify({ error: "backend unavailable" }), { status: 500 });
        }
        return new Response(JSON.stringify({ data: defaultConfig }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        });
      }),
    );

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <ToastProvider>
          <UploadTaskDrawer open taskIndex={null} onClose={() => {}} onSaved={() => {}} />
          <LocalRootsDrawer open onClose={() => {}} onSaved={() => {}} />
          <PipelineDefaultsDrawer open onClose={() => {}} />
        </ToastProvider>,
      );
    });
    await flushUi();

    const buttons = [...document.body.querySelectorAll<HTMLButtonElement>("button")];
    const retryButtons = buttons.filter((b) => b.textContent?.includes("重试"));
    expect(retryButtons).toHaveLength(3);
    expect(buttons.some((b) => b.textContent?.includes("保存任务"))).toBe(false);
    expect(buttons.some((b) => b.textContent?.includes("保存规则"))).toBe(false);
    expect(putCalls).toHaveLength(0);

    await act(async () => retryButtons[0]?.click());
    await flushUi();
    expect(
      [...document.body.querySelectorAll<HTMLButtonElement>("button")].some((b) =>
        b.textContent?.includes("保存任务"),
      ),
    ).toBe(true);
  });

  it("G-35: safeHttpUrl gates unsafe URLs in search results, PTKeepaliveTab, and PluginAuthModal", async () => {
    expect(safeHttpUrl("https://example.com/path?a=1")).toBe("https://example.com/path?a=1");
    expect(safeHttpUrl("  http://tracker.local:8080/a ")).toBe("http://tracker.local:8080/a");
    expect(safeHttpUrl("javascript:alert(1)")).toBeNull();
    expect(safeHttpUrl("data:text/html,<script>alert(1)</script>")).toBeNull();
    expect(safeHttpUrl("/relative/path")).toBeNull();
    expect(safeHttpUrl("")).toBeNull();
    expect(safeHttpUrl(null)).toBeNull();

    vi.stubGlobal(
      "fetch",
      vi.fn(async () =>
        new Response(
          JSON.stringify({
            session_id: "s-1",
            status: "waiting",
            auth_url: "javascript:alert(1)",
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        ),
      ),
    );

    const item: ActiveSearchResultItem = {
      fingerprint: "fp-1",
      title: "Unsafe Link Movie",
      source_kind: "torrent",
      source_names: ["site-a"],
      actions: [],
      detail_url: "javascript:alert(1)",
    };

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <ToastProvider>
          <MediaResourceSearchResultCard
            item={item}
            busyKey=""
            hasShareStorages={false}
            hasOfflineStorages={false}
            hasDownloaders={false}
            onGuardedAction={() => {}}
            onHexPoolReceive={() => {}}
            onCopyLink={() => {}}
            onGoConfigureExtensions={() => {}}
          />
          <PTKeepaliveTab
            loading={false}
            onRefresh={async () => {}}
            status={{
              summary: { ok: 1, need_attention: 0, expired_or_challenge: 0, total: 1 },
              items: [
                {
                  instance_id: "pt-1",
                  instance_name: "Unsafe PT",
                  site_id: "test",
                  base_url: "javascript:alert(2)",
                  enabled: true,
                  has_cookie: true,
                  health: "ok",
                  keepalive_mode: "cookie",
                  keepalive_enabled: true,
                  keepalive_interval_days: 3,
                  inactivity_days: 30,
                  manual_login_remind_days: 15,
                  checkin_supported: false,
                  auto_checkin: false,
                },
              ],
            }}
          />
          <PluginAuthModal
            open
            pluginId="demo"
            flow={{ id: "oauth", title: "OAuth", kind: "oauth" }}
            onClose={() => {}}
            onCompleted={() => {}}
          />
        </ToastProvider>,
      );
    });
    await flushUi();

    expect(document.body.querySelectorAll("a[href^='javascript:']")).toHaveLength(0);
    expect(container.textContent).not.toContain("原页");
    expect(container.textContent).not.toContain("打开站点");
    expect(document.body.textContent).toContain("无效或不安全的授权链接");
  });

  it("G-36: RemoteFolderPicker initializes currentPath, cancels on outside-click/Escape without wiping value, and ignores stale responses", async () => {
    const pendingResolvers: Array<(resp: Response) => void> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(
        () =>
          new Promise<Response>((resolve) => {
            pendingResolvers.push(resolve);
          }),
      ),
    );

    const onChange = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(<RemoteFolderPicker value="/Movies/4K" onChange={onChange} />);
    });

    const browseBtn = container.querySelector<HTMLButtonElement>("button[aria-label='浏览云端目录']");
    await act(async () => browseBtn?.click());

    // Outside click while loading cancels without calling onChange.
    await act(async () => {
      document.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    });
    expect(onChange).not.toHaveBeenCalled();

    // Re-open and press Escape.
    await act(async () => browseBtn?.click());
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onChange).not.toHaveBeenCalled();

    // Resolving earlier stale fetch does not trigger onChange.
    await act(async () => {
      pendingResolvers[0]?.(
        new Response(JSON.stringify({ path: "", folders: [] }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });
    expect(onChange).not.toHaveBeenCalled();
  });

  it("G-37: ExternalPlayerButton disables launch links while signing is in-flight, avoids short-TTL loops, and sends X-CSRF-Token on POST endpoints", async () => {
    let resolveSign: ((value: { url: string; expiresAt: number }) => void) | undefined;
    const signSpy = vi.spyOn(api, "createExternalPlayUrl").mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveSign = resolve;
        }),
    );

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(<ExternalPlayerButton itemId="movie-99" source={{ id: "src-local" }} />);
    });

    const trigger = container.querySelector<HTMLButtonElement>("button[data-action='external-play']");
    await act(async () => trigger?.click());

    expect(document.body.querySelector("[data-status='signing-external-play-url']")).not.toBeNull();
    const pendingInfuse = document.body.querySelector("[data-external-player='infuse']");
    expect(pendingInfuse?.tagName).toBe("BUTTON");
    expect((pendingInfuse as HTMLButtonElement | null)?.disabled).toBe(true);
    expect(document.body.querySelector<HTMLButtonElement>("button[data-action='copy-stream-url']")?.disabled).toBe(true);
    expect(signSpy).toHaveBeenCalledTimes(1);

    // Resolve with short TTL (<= 120s) — must NOT trigger infinite POST loop.
    await act(async () => {
      resolveSign?.({
        url: "/api/v1/items/movie-99/stream?sourceId=src-local&sig=signed-token",
        expiresAt: Math.floor(Date.now() / 1000) + 30,
      });
      await Promise.resolve();
    });
    await flushUi();

    expect(signSpy).toHaveBeenCalledTimes(1);
    const signedInfuse = document.body.querySelector<HTMLAnchorElement>("a[data-external-player='infuse']");
    expect(signedInfuse?.getAttribute("href")).toContain(encodeURIComponent("sig=signed-token"));

    // Verify CSRF header attachment for both POST endpoints.
    signSpy.mockRestore();
    writeStoredCsrfToken("csrf-test-token-123");
    const calls: Array<{ url: string; method: string; csrf: string | null }> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const headers = new Headers(init?.headers);
        calls.push({
          url: String(input),
          method: (init?.method ?? "GET").toUpperCase(),
          csrf: headers.get("X-CSRF-Token"),
        });
        return new Response(
          JSON.stringify({ url: "/api/v1/items/m1/stream?sig=ok", expiresAt: 9999999999, lists: [] }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        );
      }),
    );

    await api.createExternalPlayUrl("m1", "s1");
    await api.refreshDiscoverCharts("zh-CN");
    expect(calls).toEqual([
      {
        url: "/api/v1/items/m1/external-play-url?sourceId=s1",
        method: "POST",
        csrf: "csrf-test-token-123",
      },
      {
        url: "/api/v1/discover/charts/refresh?lang=zh-CN",
        method: "POST",
        csrf: "csrf-test-token-123",
      },
    ]);
  });

  it("G-38: QRCodeModal and Open115Modal abort pending result/poll and do not invoke stale callbacks after closing", async () => {
    vi.spyOn(QRCode, "toDataURL").mockResolvedValue("data:image/png;base64,MOCK_QR");
    let resolveResult: ((resp: Response) => void) | undefined;
    let resultSignalAborted = false;

    vi.stubGlobal(
      "fetch",
      vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url.includes("/cookie_qrcode/start") || url.includes("/open_qrcode/start")) {
          return Promise.resolve(
            new Response(
              JSON.stringify({
                session_id: "uid_1",
                status: "pending",
                result: { uid: "uid_1", qrcode: "https://115.com/scan/dg-uid_1" },
              }),
              { status: 200, headers: { "Content-Type": "application/json" } },
            ),
          );
        }
        if (url.includes("/cookie_qrcode/status")) {
          return Promise.resolve(
            new Response(JSON.stringify({ status: "completed" }), {
              status: 200,
              headers: { "Content-Type": "application/json" },
            }),
          );
        }
        if (url.includes("/cookie_qrcode_result")) {
          init?.signal?.addEventListener("abort", () => {
            resultSignalAborted = true;
          });
          return new Promise<Response>((resolve) => {
            resolveResult = resolve;
          });
        }
        return Promise.resolve(
          new Response(JSON.stringify({ status: "pending" }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          }),
        );
      }),
    );

    const onCookieReady = vi.fn();
    const onTokenReady = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <>
          <QRCodeModal open onClose={() => {}} onCookieReady={onCookieReady} />
          <Open115Modal open onClose={() => {}} onTokenReady={onTokenReady} />
        </>,
      );
    });
    await flushUi();

    // Close modals while fetchResult is still pending.
    await act(async () => {
      root?.render(
        <>
          <QRCodeModal open={false} onClose={() => {}} onCookieReady={onCookieReady} />
          <Open115Modal open={false} onClose={() => {}} onTokenReady={onTokenReady} />
        </>,
      );
    });
    expect(resultSignalAborted).toBe(true);

    await act(async () => {
      resolveResult?.(
        new Response(JSON.stringify({ data: { cookie: { UID: "1" } } }), {
          status: 200,
          headers: { "Content-Type": "application/json" },
        }),
      );
      await Promise.resolve();
    });
    expect(onCookieReady).not.toHaveBeenCalled();
    expect(onTokenReady).not.toHaveBeenCalled();
  });

  it("G-39: Account115Workspace override popover stays open when clicking portaled SelectContent", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <Account115Workspace
          cookies={defaultConfig.cookies}
          cookieAccountInfos={{}}
          loadingCookieInfo={{}}
          embyUsers={[]}
          embyGroups={[{ id: "g1", name: "VIP组", members: [] }]}
          guestGroups={[]}
          guestFilter="all"
          guestIssueCount={0}
          isGuestGroupIssue={() => false}
          poolSummary={{
            totalBytes: 0,
            usedBytes: 0,
            freeBytes: 0,
            percent: 0,
            playableVipGuestCount: 0,
            ineligibleGuestCount: 0,
            expiringSoonGuestCount: 0,
            publicPoolCount: 0,
            warningCount: 0,
            onlineSlotCount: 0,
            totalSlotCount: 0,
          }}
          mainInfo={null}
          mainLoading={false}
          signingInAll={false}
          signInResult={null}
          onGuestFilterChange={() => {}}
          onUpdateConfig={() => {}}
          onRenameMainPrimary={() => {}}
          onRefreshMainInfo={() => {}}
          onMainAddAndScan={() => {}}
          onAddMainCookie={() => {}}
          onAddGuestCookie={() => {}}
          onOpenCredentials={() => {}}
          onRenameGuestGroup={() => {}}
          onSetGuestPoolMode={() => {}}
          onAddGuestPublicPoolGroup={() => {}}
          onRemoveGuestPublicPoolGroup={() => {}}
          onRefreshGuestInfo={() => {}}
          onGuestQrScanReplace={() => {}}
          onRemoveGuestGroup={() => {}}
          onAddEmbyUserBinding={() => {}}
          onRemoveEmbyUserBinding={() => {}}
          onAddEmbyGroupBinding={() => {}}
          onRemoveEmbyGroupBinding={() => {}}
          onSignInAll={() => {}}
        />,
      );
    });

    const overrideBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("按组覆盖"),
    );
    await act(async () => overrideBtn?.click());
    expect(container.textContent).toContain("选择覆盖策略与 Emby 用户组");

    const fakePortal = document.createElement("div");
    fakePortal.setAttribute("data-ui-slot", "select-content");
    const fakeItem = document.createElement("div");
    fakePortal.append(fakeItem);
    document.body.append(fakePortal);

    await act(async () => {
      fakeItem.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
    });
    expect(container.textContent).toContain("选择覆盖策略与 Emby 用户组");
    fakePortal.remove();
  });

  it("G-40: CredentialsDialog keeps manually added guest draft slot visible and re-anchors on anchor deletion", async () => {
    const dialogRef = createRef<CredentialsDialogHandle>();
    let cookiesState: ConfigData["cookies"] = {
      ...defaultConfig.cookies,
      guest_cookies: [
        makeGuestCookie("小号A-端1", "UID=1001_A1_1; CID=1; SEID=1"),
        makeGuestCookie("小号B", "UID=2002_A1_1; CID=2; SEID=2"),
        makeGuestCookie("小号A-端2", "UID=1001_A2_1; CID=3; SEID=3"),
      ],
    };

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    const renderDialog = async () => {
      await act(async () => {
        root?.render(
          <CredentialsDialog
            ref={dialogRef}
            cookies={cookiesState}
            cookieAccountInfos={{}}
            loadingCookieInfo={{}}
            onFetchInfo={() => {}}
            onUpdateCookie={() => {}}
            onAddCookie={(type) => {
              const idx = cookiesState[type].length;
              cookiesState = {
                ...cookiesState,
                [type]: [...cookiesState[type], makeGuestCookie("新槽位", "")],
              };
              return idx;
            }}
            onRemoveCookie={(type, idx) => {
              cookiesState = {
                ...cookiesState,
                [type]: cookiesState[type].filter((_, i) => i !== idx),
              };
              dialogRef.current?.onCookieRemoved(type, idx);
            }}
            onScanReplace={() => {}}
            onScanAppend={() => {}}
            onGuestCleanupToggle={() => {}}
            onGuestCleanupLowChange={() => {}}
            onGuestCleanupHighChange={() => {}}
          />,
        );
      });
    };

    await renderDialog();
    await act(async () => {
      dialogRef.current?.open({ type: "guest_cookies", index: 0 });
    });
    expect(container.textContent).toContain("共 2 条 Cookie");

    const addBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("手动加条"),
    );
    await act(async () => addBtn?.click());
    await renderDialog();
    expect(container.textContent).toContain("共 3 条 Cookie");
    expect(container.textContent).toContain("待填");

    await act(async () => {
      cookiesState = {
        ...cookiesState,
        guest_cookies: cookiesState.guest_cookies.filter((_, i) => i !== 0),
      };
      dialogRef.current?.onCookieRemoved("guest_cookies", 0);
    });
    await renderDialog();
    expect(container.querySelector("[role='dialog']")).not.toBeNull();
    expect(container.textContent).toContain("共 2 条 Cookie");
  });

  it("M-27: HexPackageInstallDialog handles flat 409 conflict payload in registry URL mode and file upload mode", async () => {
    const installPayloads: Array<Record<string, unknown>> = [];
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url.endsWith("/inspect-url")) {
          return new Response(
            JSON.stringify({
              kind: "registry",
              registry: {
                name: "Test Registry",
                plugins: [
                  { id: "demo-plugin", display_name: "Demo Plugin", version: "2.0.0", installed: false },
                ],
              },
            }),
            { status: 200, headers: { "Content-Type": "application/json" } },
          );
        }
        if (url.endsWith("/install/url")) {
          const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
          installPayloads.push(body);
          if (!body.allow_overwrite) {
            return new Response(
              JSON.stringify({
                conflict: true,
                plugin_id: "demo-plugin",
                existing_version: "1.0.0",
                incoming_version: "2.0.0",
                existing_source: "local",
              }),
              { status: 409, headers: { "Content-Type": "application/json" } },
            );
          }
          return new Response(JSON.stringify({ ok: true }), { status: 200 });
        }
        return new Response("{}", { status: 404 });
      }),
    );

    const onInstalled = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <HexPackageInstallDialog open platform="darwin/arm64" onClose={() => {}} onInstalled={onInstalled} />,
      );
    });

    const urlInput = document.body.querySelector<HTMLInputElement>("#hex-pkg-remote-url");
    await act(async () => {
      if (urlInput) setInputValue(urlInput, "https://example.com/registry.json");
    });

    const inspectBtn = [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("解析预览"),
    );
    await act(async () => inspectBtn?.click());

    const rowInstallBtn = [...document.body.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent?.trim() === "安装",
    );
    await act(async () => rowInstallBtn?.click());

    const alert = document.body.querySelector("[role='alert']");
    expect(alert?.textContent).toContain("demo-plugin");
    expect(alert?.textContent).toContain("1.0.0");
    expect(alert?.textContent).toContain("2.0.0");

    const overwriteBtn = [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("确认覆盖升级"),
    );
    expect(overwriteBtn).toBeDefined();
    await act(async () => overwriteBtn?.click());

    expect(installPayloads).toHaveLength(2);
    expect(installPayloads[1]).toMatchObject({ plugin_id: "demo-plugin", allow_overwrite: true });
    expect(onInstalled).toHaveBeenCalledTimes(1);
  });

  it("M-28: TorrentDetailDrawer aborts stale fetch when switching tasks and never syncs stale task details", async () => {
    const resolvers = new Map<string, (resp: Response) => void>();
    const abortedHashes: string[] = [];

    vi.stubGlobal(
      "fetch",
      vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const hash = url.includes("hash-a") ? "hash-a" : "hash-b";
        init?.signal?.addEventListener("abort", () => {
          abortedHashes.push(hash);
        });
        return new Promise<Response>((resolve) => {
          resolvers.set(hash, resolve);
        });
      }),
    );

    const taskA = makeDownloaderTask("hash-a", "Task A", "cat-a");
    const taskB = makeDownloaderTask("hash-b", "Task B", "cat-b");

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <ToastProvider>
          <TorrentDetailDrawer
            open
            onClose={() => {}}
            downloaderId="dl-1"
            downloaderType="qbittorrent"
            task={taskA}
            existingCategories={["cat-a", "cat-b"]}
            onActionDone={() => {}}
            onRequestMove={() => {}}
            onRequestDelete={() => {}}
          />
        </ToastProvider>,
      );
    });

    // Switch immediately to taskB while taskA fetch is in-flight.
    await act(async () => {
      root?.render(
        <ToastProvider>
          <TorrentDetailDrawer
            open
            onClose={() => {}}
            downloaderId="dl-1"
            downloaderType="qbittorrent"
            task={taskB}
            existingCategories={["cat-a", "cat-b"]}
            onActionDone={() => {}}
            onRequestMove={() => {}}
            onRequestDelete={() => {}}
          />
        </ToastProvider>,
      );
    });
    expect(abortedHashes).toContain("hash-a");

    // Resolve taskB first, then resolve stale taskA response.
    await act(async () => {
      resolvers.get("hash-b")?.(
        new Response(JSON.stringify({ task: { ...taskB, category: "cat-b-fresh" } }), { status: 200 }),
      );
      await Promise.resolve();
    });
    await act(async () => {
      resolvers.get("hash-a")?.(
        new Response(JSON.stringify({ task: { ...taskA, category: "cat-a-stale" } }), { status: 200 }),
      );
      await Promise.resolve();
    });
    await flushUi();

    expect(document.body.textContent).toContain("Task B");
    expect(document.body.textContent).not.toContain("cat-a-stale");
  });

  it("M-29: EpisodePlanDrawer aborts stale plan switch fetches cleanly", async () => {
    const abortedKeys: string[] = [];
    const detailResolvers = new Map<string, (resp: Response) => void>();

    vi.stubGlobal(
      "fetch",
      vi.fn((input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url.includes("plan_key=")) {
          const key = new URL(url, "http://localhost").searchParams.get("plan_key") || "";
          init?.signal?.addEventListener("abort", () => {
            abortedKeys.push(key);
          });
          return new Promise<Response>((resolve) => {
            detailResolvers.set(key, resolve);
          });
        }
        return Promise.resolve(
          new Response(
            JSON.stringify({
              plans: [
                {
                  plan_key: "plan-a",
                  tmdb_id: 1,
                  media_type: "tv",
                  media_title: "剧集A",
                  total_files: 1,
                  selected_files: 1,
                  completed_files: 0,
                  split_package_detected: false,
                  updated_at: "2026-01-01T00:00:00Z",
                },
                {
                  plan_key: "plan-b",
                  tmdb_id: 2,
                  media_type: "tv",
                  media_title: "剧集B",
                  total_files: 1,
                  selected_files: 1,
                  completed_files: 0,
                  split_package_detected: false,
                  updated_at: "2026-01-01T00:00:00Z",
                },
              ],
            }),
            { status: 200, headers: { "Content-Type": "application/json" } },
          ),
        );
      }),
    );

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <ToastProvider>
          <EpisodePlanDrawer open onOpenChange={() => {}} initialPlanKey="plan-a" />
        </ToastProvider>,
      );
    });
    await flushUi();

    const planBBtn = [...document.body.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("剧集B"),
    );
    await act(async () => planBBtn?.click());
    expect(abortedKeys).toContain("plan-a");

    await act(async () => {
      detailResolvers.get("plan-b")?.(
        new Response(
          JSON.stringify({
            items: [
              {
                id: 2,
                plan_key: "plan-b",
                file_index: 0,
                file_path: "/B/S01E01.mkv",
                file_size: 100,
                source_season: 1,
                source_episode: 1,
                library_season: 1,
                library_episode: 1,
                canonical_season: 1,
                canonical_episode: 1,
                selected: true,
                organize_status: "pending",
                split_package_detected: false,
              },
            ],
            split_package_detected: false,
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        ),
      );
      detailResolvers.get("plan-a")?.(
        new Response(
          JSON.stringify({
            items: [
              {
                id: 1,
                plan_key: "plan-a",
                file_index: 0,
                file_path: "/A/STALE.mkv",
                file_size: 100,
                source_season: 1,
                source_episode: 1,
                library_season: 1,
                library_episode: 1,
                canonical_season: 1,
                canonical_episode: 1,
                selected: true,
                organize_status: "pending",
                split_package_detected: false,
              },
            ],
            split_package_detected: false,
          }),
          { status: 200, headers: { "Content-Type": "application/json" } },
        ),
      );
      await Promise.resolve();
    });
    await flushUi();

    expect(document.body.textContent).toContain("/B/S01E01.mkv");
    expect(document.body.textContent).not.toContain("/A/STALE.mkv");
  });

  it("M-30: DiscoverDetailModal ignores stale quick-subscribe results after switching items", async () => {
    let rejectItemA: ((reason?: unknown) => void) | undefined;
    vi.spyOn(api, "prepareHexSubscription").mockImplementation(
      () =>
        new Promise((_resolve, reject) => {
          rejectItemA = reject;
        }),
    );

    const itemA = makeDiscoverItem("tmdb:movie:1", "电影甲", 1);
    const itemB = makeDiscoverItem("tmdb:movie:2", "电影乙", 2);

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <MemoryRouter>
          <DiscoverDetailModal item={itemA} canManageServer onClose={() => {}} onSubscribed={() => {}} />
        </MemoryRouter>,
      );
    });

    const subBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("一键订阅追更"),
    );
    await act(async () => subBtn?.click());

    await act(async () => {
      root?.render(
        <MemoryRouter>
          <DiscoverDetailModal item={itemB} canManageServer onClose={() => {}} onSubscribed={() => {}} />
        </MemoryRouter>,
      );
    });

    await act(async () => {
      rejectItemA?.(new Error("电影甲订阅失败"));
      await Promise.resolve();
    });

    expect(container.querySelector("[role='status']")).toBeNull();
    expect(container.textContent).not.toContain("电影甲订阅失败");
    expect(container.textContent).toContain("电影乙");
  });

  it("M-31: UploadContent handleClearRecords on page 2 only fetches page 1 without stale page-2 race", async () => {
    const recordRequests: string[] = [];
    vi.stubGlobal("confirm", vi.fn(() => true));
    vi.stubGlobal(
      "fetch",
      vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        const method = (init?.method ?? "GET").toUpperCase();
        if (url.includes("/tasks/upload")) {
          return new Response(JSON.stringify({ tasks: [] }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          });
        }
        if (url.includes("/upload/records") && method === "DELETE") {
          return new Response(JSON.stringify({ ok: true }), {
            status: 200,
            headers: { "Content-Type": "application/json" },
          });
        }
        if (url.includes("/upload/records")) {
          recordRequests.push(url);
          const page = new URL(url, "http://localhost").searchParams.get("page") || "1";
          return new Response(
            JSON.stringify({
              total: 80,
              records: [
                {
                  id: Number(page),
                  task_name: "t1",
                  file_name: `file-page-${page}.mkv`,
                  file_path: `/tmp/file-page-${page}.mkv`,
                  remote_path: "/Movies",
                  file_size: 100,
                  sha1: "",
                  status: "uploaded",
                  upload_type: "rapid",
                  message: "",
                  created_at: "2026-01-01T00:00:00Z",
                },
              ],
            }),
            { status: 200, headers: { "Content-Type": "application/json" } },
          );
        }
        return new Response("{}", { status: 200 });
      }),
    );

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root?.render(
        <ToastProvider>
          <UploadContent embedded />
        </ToastProvider>,
      );
    });
    await flushUi();

    // Navigate to page 2.
    const nextPageBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.includes("下一页") || b.getAttribute("aria-label")?.includes("下一"),
    );
    expect(nextPageBtn).toBeDefined();
    await act(async () => nextPageBtn?.click());
    await flushUi();
    expect(recordRequests.some((u) => u.includes("page=2"))).toBe(true);

    // Clear records while on page 2 — must NOT fire a stale page=2 fetch after DELETE.
    recordRequests.length = 0;
    const clearBtn = [...container.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      b.textContent?.trim() === "清空",
    );
    await act(async () => clearBtn?.click());
    await flushUi();

    expect(recordRequests.every((u) => u.includes("page=1"))).toBe(true);
    expect(recordRequests.length).toBeGreaterThanOrEqual(1);
  });
});
