// @vitest-environment jsdom

import { act } from "react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { MediaIdentifier } from "../src/features/media/MediaIdentifier";
import { api } from "../src/lib/api/client";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaIdentifier", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("searches candidates and applies the selected metadata match", async () => {
    vi.spyOn(api, "adminItemCandidates").mockResolvedValue({ items: [], total: 0 });
    const search = vi.spyOn(api, "searchAdminItemCandidates").mockResolvedValue({
      items: [{
        id: "candidate-1",
        itemId: "item-1",
        itemTitle: "示例电影",
        provider: "TMDB",
        providerId: "123",
        candidate: { title: "候选电影", originalTitle: "Candidate Movie", productionYear: 2020, overview: "候选简介" },
        score: 86,
        status: "PENDING",
        fieldDiffs: [{ field: "标题", current: "示例电影", candidate: "候选电影" }],
      }],
      total: 1,
    });
    const select = vi.spyOn(api, "selectAdminMetadata").mockResolvedValue({
      itemId: "item-1",
      candidateId: "candidate-1",
      status: "ONLINE_CONFIRMED",
    });
    const onClose = vi.fn();
    const onSaved = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaIdentifier item={{ id: "item-1", title: "示例电影", productionYear: 2020 }} onClose={onClose} onSaved={onSaved} />);
    });
    await act(async () => await Promise.resolve());

    expect(container.textContent).toContain("匹配元数据");
    expect(container.querySelector<HTMLInputElement>("#identify-query")?.value).toBe("示例电影");
    await act(async () => container.querySelector<HTMLButtonElement>("[data-action=identify-search]")?.click());
    expect(search).toHaveBeenCalledWith("item-1", "示例电影", 2020);
    expect(container.textContent).toContain("候选电影");
    expect(container.textContent).toContain("86 分");

    await act(async () => container.querySelector<HTMLButtonElement>("[data-action=identify-fill]")?.click());
    expect(select).toHaveBeenCalledWith("item-1", "candidate-1", "fillMissing");
    expect(onSaved).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("presents refresh unlocked metadata as a full replacement with an explanation", async () => {
    vi.spyOn(api, "adminItemCandidates").mockResolvedValue({
      items: [{
        id: "candidate-1",
        itemId: "item-1",
        itemTitle: "示例电影",
        provider: "TMDB",
        providerId: "123",
        candidate: { title: "候选电影", productionYear: 2020 },
        score: 86,
        status: "PENDING",
        fieldDiffs: [],
      }],
      total: 1,
    });
    const select = vi.spyOn(api, "selectAdminMetadata").mockResolvedValue({
      itemId: "item-1",
      candidateId: "candidate-1",
      status: "ONLINE_CONFIRMED",
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaIdentifier item={{ id: "item-1", title: "示例电影" }} onClose={vi.fn()} />);
    });
    await act(async () => await Promise.resolve());

    const replaceButton = container.querySelector<HTMLButtonElement>("[data-action=identify-refresh]");
    expect(replaceButton?.textContent).toContain("全量替换");
    expect(replaceButton?.title).toBe("会替换当前媒体所有未锁定的元数据及图片");

    await act(async () => replaceButton?.click());
    expect(select).toHaveBeenCalledWith("item-1", "candidate-1", "refreshUnlocked");
  });

  it("validates integer year bounds before searching candidates", async () => {
    vi.spyOn(api, "adminItemCandidates").mockResolvedValue({ items: [], total: 0 });
    const search = vi.spyOn(api, "searchAdminItemCandidates");
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaIdentifier item={{ id: "item-1", title: "示例电影" }} onClose={vi.fn()} />);
    });
    await act(async () => await Promise.resolve());

    await act(async () => {
      const year = container.querySelector<HTMLInputElement>("#identify-year");
      if (year) {
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        setValue?.call(year, "2020.5");
        year.dispatchEvent(new Event("input", { bubbles: true }));
        year.dispatchEvent(new Event("change", { bubbles: true }));
      }
      container.querySelector<HTMLFormElement>(".lux-identifier-search")?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });

    expect(search).not.toHaveBeenCalled();
    expect(container.querySelector("[role=alert]")?.textContent).toContain("1800 到 2200 之间的整数");
  });

  it("ignores stale initial or overlapping candidate search results and blocks closing while applying a match", async () => {
    let resolveInitial!: (value: { items: Array<Record<string, unknown>>; total: number }) => void;
    let resolveSearch!: (value: { items: Array<Record<string, unknown>>; total: number }) => void;
    vi.spyOn(api, "adminItemCandidates").mockImplementation(
      () => new Promise((resolve) => { resolveInitial = resolve as typeof resolveInitial; }) as never,
    );
    vi.spyOn(api, "searchAdminItemCandidates").mockImplementation(
      () => new Promise((resolve) => { resolveSearch = resolve as typeof resolveSearch; }) as never,
    );
    let resolveSelect!: (value: { itemId: string; candidateId: string; status: string }) => void;
    vi.spyOn(api, "selectAdminMetadata").mockImplementation(
      () => new Promise((resolve) => { resolveSelect = resolve; }),
    );
    const onClose = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaIdentifier item={{ id: "item-1", title: "示例电影" }} onClose={onClose} />);
    });

    // Submit a manual search before initial candidates resolve.
    await act(async () => {
      container.querySelector<HTMLButtonElement>("[data-action=identify-search]")?.click();
    });
    await act(async () => {
      resolveSearch({
        items: [{
          id: "cand-new",
          itemId: "item-1",
          itemTitle: "示例电影",
          provider: "TMDB",
          providerId: "999",
          candidate: { title: "最新搜索结果", productionYear: 2024 },
          score: 95,
          status: "PENDING",
          fieldDiffs: [],
        }],
        total: 1,
      });
      await Promise.resolve();
    });
    // Now the stale initial response resolves late; must not overwrite the newer search result.
    await act(async () => {
      resolveInitial({
        items: [{
          id: "cand-stale",
          itemId: "item-1",
          itemTitle: "示例电影",
          provider: "TMDB",
          providerId: "111",
          candidate: { title: "过期初始结果", productionYear: 2001 },
          score: 50,
          status: "PENDING",
          fieldDiffs: [],
        }],
        total: 1,
      });
      await Promise.resolve();
    });

    expect(container.textContent).toContain("最新搜索结果");
    expect(container.textContent).not.toContain("过期初始结果");

    // Apply candidate and confirm dialog cannot be closed while selection is pending.
    await act(async () => {
      container.querySelector<HTMLButtonElement>("[data-action=identify-fill]")?.click();
    });
    expect(container.querySelector<HTMLButtonElement>(".lux-media-editor-close")?.disabled).toBe(true);
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-media-editor-backdrop")?.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onClose).not.toHaveBeenCalled();

    await act(async () => {
      resolveSelect({ itemId: "item-1", candidateId: "cand-new", status: "ONLINE_CONFIRMED" });
      await Promise.resolve();
    });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("allows candidate card content, diffs, and wrapped action buttons to expand without clipping", () => {
    const css = readFileSync(resolve(process.cwd(), "src/features/media/MediaIdentifier.css"), "utf8");
    const contentRule = css.match(/^\.lux-identifier-content\s*\{([^}]*)\}/m)?.[1] ?? "";
    const diffsRule = css.match(/^\.lux-identifier-diffs\s*\{([^}]*)\}/m)?.[1] ?? "";
    const narrowBlock = css.match(/@media \(max-width: 360px\)\s*\{([\s\S]*)\}/)?.[1] ?? "";

    expect(contentRule).toMatch(/height:\s*auto/);
    expect(contentRule).not.toMatch(/overflow:\s*hidden/);
    expect(diffsRule).not.toMatch(/max-height:\s*48px/);
    expect(diffsRule).not.toMatch(/overflow:\s*hidden/);
    expect(narrowBlock).toMatch(/\.lux-identifier-content\s*\{[^}]*height:\s*auto/);
    expect(narrowBlock).toMatch(/\.lux-identifier-actions\s*\{[^}]*flex-wrap:\s*wrap/);
    expect(narrowBlock).not.toMatch(/flex-wrap:\s*nowrap/);
  });
});
