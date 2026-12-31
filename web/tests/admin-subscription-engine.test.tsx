// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes, useLocation } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ToastProvider } from "@/components/ui/toast";
import { AdminDiscoverPage } from "../src/features/hex/AdminDiscoverPage";
import { AdminSubscriptionEnginePage } from "../src/features/hex/AdminSubscriptionEnginePage";

globalThis.IS_REACT_ACT_ENVIRONMENT = true;

vi.mock("@/lib/sse", () => ({
  useServerEvent: () => undefined,
}));

vi.mock("@/lib/usePolling", () => ({
  usePolling: () => undefined,
}));

vi.mock("@/pages/subscriptions/SourcePluginsPanel", () => ({
  default: () => <div data-testid="panel-sources">sources-panel</div>,
}));

vi.mock("@/pages/subscriptions/CandidatesPanel", () => ({
  default: ({ onEvaluateCandidate }: { onEvaluateCandidate?: (cand: { title: string; subtitle?: string; source_kind?: string }) => void }) => (
    <div data-testid="panel-candidates">
      <button
        type="button"
        onClick={() => onEvaluateCandidate?.({ title: "Sample.S01E01.2160p", subtitle: "HDR", source_kind: "tg" })}
      >
        evaluate-candidate
      </button>
    </div>
  ),
}));

vi.mock("@/pages/subscriptions/StrategyAndEvalPanel", () => ({
  default: ({ evalPrefill }: { evalPrefill?: { title: string } | null }) => (
    <div data-testid="panel-strategy">{evalPrefill?.title ?? "no-prefill"}</div>
  ),
}));

vi.mock("@/pages/HexPool", () => ({
  default: () => <div data-testid="panel-hexpool">hexpool-panel</div>,
}));

vi.mock("@/pages/subscriptions/SchedulePanel", () => ({
  default: () => <div data-testid="panel-schedule">schedule-panel</div>,
}));

vi.mock("@/pages/subscriptions/VirtualCatalogSettingsPanel", () => ({
  default: () => <div data-testid="panel-virtual">virtual-catalog-panel</div>,
}));

vi.mock("@/pages/subscriptions/MediaRequestsPosterGrid", () => ({
  default: () => <div data-testid="panel-requests-posters">requests-poster-grid</div>,
}));

function LocationProbe() {
  const location = useLocation();
  return <output data-testid="location-probe">{`${location.pathname}${location.search}`}</output>;
}

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  vi.stubGlobal(
    "fetch",
    vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/api/hex/subscriptions?status=all")) {
        return new Response(JSON.stringify({ subscriptions: [], searching_ids: [] }), { status: 200 });
      }
      if (url.includes("/api/hex/subscriptions/health")) {
        return new Response(JSON.stringify({ status: "ok", narrative: "", checks: [] }), { status: 200 });
      }
      if (url.includes("/api/hex/subscription-rules")) {
        return new Response(JSON.stringify({ rules: [] }), { status: 200 });
      }
      if (url.includes("/api/hex/subscriptions/settings")) {
        return new Response(JSON.stringify({ data: { scheduler_enabled: true } }), { status: 200 });
      }
      if (url.includes("/api/hex/storages")) {
        return new Response(JSON.stringify({ storages: [] }), { status: 200 });
      }
      if (url.includes("/api/hex/media-requests")) {
        return new Response(JSON.stringify({ items: [], total: 0 }), { status: 200 });
      }
      return new Response(JSON.stringify({}), { status: 200 });
    }),
  );
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function flushUi() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("embedded subscriptions & console subscription engine split", () => {
  it("shows only 追更列表 and 更新日历 on /admin/discover in embedded Lux mode", async () => {
    act(() => {
      root.render(
        <ToastProvider>
          <MemoryRouter initialEntries={["/admin/discover"]}>
            <Routes>
              <Route path="/admin/discover" element={<AdminDiscoverPage />} />
              <Route path="/admin/sources" element={<AdminSubscriptionEnginePage />} />
            </Routes>
            <LocationProbe />
          </MemoryRouter>
        </ToastProvider>,
      );
    });
    await flushUi();

    const segmented = container.querySelector('[data-ui-slot="segmented-control"]');
    expect(segmented).not.toBeNull();
    const tabTexts = [...segmented!.querySelectorAll("button")].map((btn) => btn.textContent?.trim() ?? "");
    expect(tabTexts.length).toBe(2);
    expect(tabTexts[0]).toContain("追更列表");
    expect(tabTexts[1]).toContain("更新日历");
    expect(segmented!.textContent).not.toContain("候选池");
    expect(segmented!.textContent).not.toContain("策略规则");
    expect(segmented!.textContent).not.toContain("资源源");
    expect(segmented!.textContent).not.toContain("HexPool");

    // Clean simplified Lux header & collapsed toolbar controls
    expect(container.querySelector("h1")?.textContent?.trim()).toBe("订阅");
    expect(container.textContent).not.toContain("管理剧集与电影追更与更新日历");

    const filterButtons = [...container.querySelectorAll<HTMLButtonElement>('[aria-label="订阅状态筛选"] button')];
    const filterTabs = filterButtons.map((btn) => btn.textContent?.trim() ?? "");
    expect(filterTabs).toEqual(["全部", "追更中", "求片"]);

    // Clicking 求片 switches to the media requests poster wall
    act(() => {
      filterButtons[2].click();
    });
    await flushUi();
    expect(container.querySelector('[data-testid="panel-requests-posters"]')).not.toBeNull();
    act(() => {
      filterButtons[0].click();
    });
    await flushUi();

    // Search input starts collapsed and expands on click
    expect(container.querySelector('input[placeholder*="搜索已订阅"]')).toBeNull();
    const searchToggle = container.querySelector<HTMLButtonElement>('button[aria-label="筛选已订阅片名"]');
    expect(searchToggle).not.toBeNull();
    act(() => {
      searchToggle!.click();
    });
    expect(container.querySelector('input[placeholder*="搜索已订阅"]')).not.toBeNull();

    // Sort/view/batch options live inside the clean popover menu
    const optionsToggle = container.querySelector<HTMLButtonElement>('button[aria-label="排序与视图选项"]');
    expect(optionsToggle).not.toBeNull();
    act(() => {
      optionsToggle!.click();
    });
    const menu = container.querySelector('[role="menu"]');
    expect(menu?.textContent).toContain("海报墙");
    expect(menu?.textContent).toContain("详情卡");
    expect(menu?.textContent).toContain("最近活跃");
    expect(menu?.textContent).toContain("批量操作");
  });

  it("redirects legacy engine tabs from /admin/discover?tab=* to /admin/sources?tab=*", async () => {
    act(() => {
      root.render(
        <ToastProvider>
          <MemoryRouter initialEntries={["/admin/discover?tab=candidates"]}>
            <Routes>
              <Route path="/admin/discover" element={<AdminDiscoverPage />} />
              <Route path="/admin/sources" element={<AdminSubscriptionEnginePage />} />
            </Routes>
            <LocationProbe />
          </MemoryRouter>
        </ToastProvider>,
      );
    });
    await flushUi();

    expect(container.querySelector('[data-testid="location-probe"]')?.textContent).toBe("/admin/sources?tab=candidates");
    expect(container.querySelector('[data-testid="panel-candidates"]')).not.toBeNull();
  });

  it("renders the 5 subscription engine tabs in console and hands off candidate evaluation to strategy", async () => {
    act(() => {
      root.render(
        <ToastProvider>
          <MemoryRouter initialEntries={["/admin/sources"]}>
            <Routes>
              <Route path="/admin/sources" element={<AdminSubscriptionEnginePage />} />
            </Routes>
            <LocationProbe />
          </MemoryRouter>
        </ToastProvider>,
      );
    });
    await flushUi();

    const tabs = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')];
    expect(tabs.map((tab) => tab.textContent?.trim())).toEqual([
      "资源源",
      "候选池",
      "策略规则",
      "HexPool",
      "虚拟目录",
    ]);
    expect(container.querySelector('[data-testid="panel-sources"]')).not.toBeNull();

    // Switch to 候选池 and trigger candidate evaluation -> hands off to 策略规则 with prefill
    act(() => {
      tabs[1].click();
    });
    await flushUi();
    expect(container.querySelector('[data-testid="panel-candidates"]')).not.toBeNull();

    const evalBtn = container.querySelector<HTMLButtonElement>('[data-testid="panel-candidates"] button');
    expect(evalBtn).not.toBeNull();
    act(() => {
      evalBtn!.click();
    });
    await flushUi();

    expect(container.querySelector('[data-testid="location-probe"]')?.textContent).toBe("/admin/sources?tab=strategy");
    expect(container.querySelector('[data-testid="panel-strategy"]')?.textContent).toBe("Sample.S01E01.2160p");

    // Switch to HexPool
    act(() => {
      tabs[3].click();
    });
    await flushUi();
    expect(container.querySelector('[data-testid="location-probe"]')?.textContent).toBe("/admin/sources?tab=hexpool");
    expect(container.querySelector('[data-testid="panel-hexpool"]')).not.toBeNull();

    // Switch to 虚拟目录
    act(() => {
      tabs[4].click();
    });
    await flushUi();
    expect(container.querySelector('[data-testid="location-probe"]')?.textContent).toBe("/admin/sources?tab=virtual");
    expect(container.querySelector('[data-testid="panel-virtual"]')).not.toBeNull();
  });
});
