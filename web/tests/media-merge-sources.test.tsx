// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { MediaDetailPage } from "../src/features/detail/MediaDetailPage";
import { api } from "../src/lib/api/client";
import type { AdminItemMergeRecord, MediaItem } from "../src/lib/api/types";
import { mockPlaybackBootstrap } from "./player-test-helpers";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mergeRecord: AdminItemMergeRecord = {
  id: "record-1",
  mergedItemId: "merged-item",
  mergedItemTitle: "另一个来源",
  itemType: "MOVIE",
  origin: "AUTO",
  mergedAt: 1_800_000_000,
  undoneAt: null,
  sourceCount: 2,
};

function detailItem(itemType = "MOVIE"): MediaItem {
  return {
    id: "primary-item",
    title: "主条目",
    itemType,
    mediaSources: [{ id: "source-1", isDefault: true, container: "mkv" }],
  };
}

describe("MediaMergeSourcesDialog in detail action menu", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    notifyManager.setScheduler(queueMicrotask);
    mockPlaybackBootstrap();
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 100 });
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
    notifyManager.setScheduler((callback) => setTimeout(callback, 0));
  });

  async function flush() {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
  }

  async function renderDetail(item: MediaItem) {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.spyOn(api, "item").mockResolvedValue(item);

    const rendered = document.createElement("div");
    container = rendered;
    document.body.append(rendered);
    root = createRoot(rendered);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={[`/items/${item.id}`]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flush();
    return rendered;
  }

  function mockSession(canManageServer: boolean) {
    vi.spyOn(api, "me").mockResolvedValue({
      user: { id: "user-1", usernameNormalized: "admin", displayName: "Admin", canManageServer },
    });
  }

  async function waitForMergeDialog() {
    let dialog: HTMLElement | null = null;
    await vi.waitFor(async () => {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 10));
      });
      dialog = document.body.querySelector<HTMLElement>('[role="dialog"].lux-merge-dialog');
      expect(dialog).not.toBeNull();
    }, { timeout: 3000 });
    return dialog as unknown as HTMLElement;
  }

  async function openMoreMenu(rendered: HTMLDivElement) {
    const trigger = rendered.querySelector<HTMLButtonElement>(".lux-detail-inline-menu .lux-media-actions-trigger");
    expect(trigger).not.toBeNull();
    await act(async () => {
      trigger?.click();
    });
  }

  it("hides inline merge section and opens a merge sources dialog from the More menu to undo a merge", async () => {
    mockSession(true);
    const merges = vi.spyOn(api, "adminItemMerges")
      .mockResolvedValueOnce({ records: [mergeRecord] })
      .mockResolvedValue({ records: [{ ...mergeRecord, undoneAt: 1_800_000_100 }] });
    const unmerge = vi.spyOn(api, "unmergeAdminItems").mockResolvedValue({
      primaryItemId: "primary-item",
      mergedItemId: "merged-item",
      libraryId: "library-1",
      itemType: "MOVIE",
      restoredItemIds: ["merged-item"],
      restoredSourceCount: 2,
      userStateRestored: false,
    });

    const rendered = await renderDetail(detailItem());

    expect(merges).toHaveBeenCalledWith("primary-item");
    expect(rendered.querySelector(".lux-detail-merge-sources")).toBeNull();

    await openMoreMenu(rendered);
    const menuItem = document.body.querySelector<HTMLButtonElement>('[data-action="merge-sources"]');
    expect(menuItem?.textContent).toContain("合并来源");
    expect(menuItem?.textContent).toContain("1");

    await act(async () => {
      menuItem?.click();
    });
    const dialog = await waitForMergeDialog();
    expect(dialog.querySelector("h2")?.textContent).toBe("合并来源");
    expect(dialog?.textContent).toContain("另一个来源");
    expect(dialog?.textContent).toContain("自动合并");

    const trigger = dialog?.querySelector<HTMLButtonElement>('[data-action="unmerge-item"]');
    expect(trigger?.getAttribute("aria-label")).toBe("拆分已合并条目 另一个来源");
    await act(async () => trigger?.click());

    const confirm = dialog?.querySelector<HTMLButtonElement>('[data-action="confirm-unmerge"]');
    expect(confirm).not.toBeNull();
    await act(async () => confirm?.click());
    await flush();

    expect(unmerge).toHaveBeenCalledWith({
      primaryItemId: "primary-item",
      mergedItemId: "merged-item",
    });
    expect(dialog?.querySelector('[role="status"]')?.textContent).toContain("已拆分");
    expect(dialog?.querySelector('[data-action="unmerge-item"]')).toBeNull();
  });

  it("hides the merge sources action in the More menu when there are no active merge records", async () => {
    mockSession(true);
    vi.spyOn(api, "adminItemMerges").mockResolvedValue({ records: [] });

    const rendered = await renderDetail(detailItem());
    expect(rendered.querySelector(".lux-detail-merge-sources")).toBeNull();

    await openMoreMenu(rendered);
    expect(document.body.querySelector('[data-action="merge-sources"]')).toBeNull();
  });

  it("does not request merge sources or render the menu entry for non-administrators", async () => {
    mockSession(false);
    const merges = vi.spyOn(api, "adminItemMerges").mockResolvedValue({ records: [mergeRecord] });

    const rendered = await renderDetail(detailItem());
    expect(rendered.querySelector(".lux-detail-merge-sources")).toBeNull();
    expect(merges).not.toHaveBeenCalled();

    await openMoreMenu(rendered);
    expect(document.body.querySelector('[data-action="merge-sources"]')).toBeNull();
  });

  it("shows a failure message in the dialog when undoing a merge fails", async () => {
    mockSession(true);
    vi.spyOn(api, "adminItemMerges").mockResolvedValue({ records: [mergeRecord] });
    vi.spyOn(api, "unmergeAdminItems").mockRejectedValue(new Error("没有可撤销的合并记录"));

    const rendered = await renderDetail(detailItem());
    await openMoreMenu(rendered);
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="merge-sources"]')?.click();
    });
    const dialog = await waitForMergeDialog();
    await act(async () => dialog.querySelector<HTMLButtonElement>('[data-action="unmerge-item"]')?.click());
    await act(async () => dialog?.querySelector<HTMLButtonElement>('[data-action="confirm-unmerge"]')?.click());
    await flush();

    expect(dialog?.querySelector('[role="alert"]')?.textContent).toContain("拆分失败");
  });

  it("closes the merge sources dialog on Escape", async () => {
    mockSession(true);
    vi.spyOn(api, "adminItemMerges").mockResolvedValue({ records: [mergeRecord] });

    const rendered = await renderDetail(detailItem());
    await openMoreMenu(rendered);
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="merge-sources"]')?.click();
    });
    await waitForMergeDialog();

    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(document.body.querySelector('[role="dialog"].lux-merge-dialog')).toBeNull();
  });

  it("invalidates cross-view caches and merged item cache when unmerging a series", async () => {
    mockSession(true);
    vi.spyOn(api, "adminItemMerges").mockResolvedValue({
      records: [{ ...mergeRecord, itemType: "SERIES" }],
    });
    vi.spyOn(api, "unmergeAdminItems").mockResolvedValue({
      primaryItemId: "primary-item",
      mergedItemId: "merged-item",
      libraryId: "library-1",
      itemType: "SERIES",
      restoredItemIds: ["merged-item"],
      restoredSourceCount: 2,
      userStateRestored: false,
    });
    vi.spyOn(api, "item").mockResolvedValue(detailItem("SERIES"));

    const rendered = document.createElement("div");
    container = rendered;
    document.body.append(rendered);
    root = createRoot(rendered);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/items/primary-item"]}>
            <Routes>
              <Route path="items/:itemId" element={<MediaDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await flush();

    await openMoreMenu(rendered);
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="merge-sources"]')?.click();
    });
    const dialog = await waitForMergeDialog();
    await act(async () => dialog.querySelector<HTMLButtonElement>('[data-action="unmerge-item"]')?.click());
    await act(async () => dialog.querySelector<HTMLButtonElement>('[data-action="confirm-unmerge"]')?.click());
    await flush();

    const invalidatedKeys = invalidateSpy.mock.calls.map(([arg]) => (arg as { queryKey?: readonly unknown[] })?.queryKey);
    expect(invalidatedKeys).toContainEqual(["item", "merged-item"]);
    expect(invalidatedKeys).toContainEqual(["favorites"]);
    expect(invalidatedKeys).toContainEqual(["watch-history"]);
    expect(invalidatedKeys).toContainEqual(["collection"]);
    expect(invalidatedKeys).toContainEqual(["person"]);
    expect(invalidatedKeys).toContainEqual(["search"]);
    expect(invalidatedKeys).toContainEqual(["children"]);
  });
});
