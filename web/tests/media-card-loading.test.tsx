// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, expect, it, vi } from "vitest";
import { MediaCard } from "../src/features/home/media";
import { api } from "../src/lib/api/client";
import { queryKeys } from "../src/lib/api/query-keys";

const loaded = vi.hoisted(() => [] as string[]);
vi.mock("../src/features/media/MediaMetadataEditor", () => {
  loaded.push("metadata");
  return {
    MediaMetadataEditor: ({ onClose, onSaved }: { onClose: () => void; onSaved?: () => void }) => (
      <div role="dialog">
        <button data-save-metadata onClick={() => { onSaved?.(); onClose(); }}>metadata</button>
        <button onClick={onClose}>close</button>
      </div>
    ),
  };
});
vi.mock("../src/features/media/MediaImageEditor", () => {
  loaded.push("images");
  return { MediaImageEditor: ({ onClose }: { onClose: () => void }) => <button role="dialog" onClick={onClose}>images</button> };
});
vi.mock("../src/features/media/MediaSubtitleEditor", () => {
  loaded.push("subtitles");
  return { MediaSubtitleEditor: ({ onClose }: { onClose: () => void }) => <button role="dialog" onClick={onClose}>subtitles</button> };
});
vi.mock("../src/features/media/MediaIdentifier", () => {
  loaded.push("identify");
  return { MediaIdentifier: ({ onClose }: { onClose: () => void }) => <button role="dialog" onClick={onClose}>identify</button> };
});
vi.mock("../src/features/media/MediaDeleteDialog", () => {
  loaded.push("delete");
  return { MediaDeleteDialog: ({ onConfirm, onDeleted, onClose, loading, loadError }: { onConfirm: () => Promise<void>; onDeleted: () => void; onClose: () => void; loading?: boolean; loadError?: string }) => (
    <div role="dialog" data-loading={loading ? "true" : "false"} data-load-error={loadError ?? ""}>
      <button onClick={onClose}>cancel</button>
      <button disabled={Boolean(loading || loadError)} onClick={async () => { await onConfirm(); onDeleted(); onClose(); }}>confirm</button>
    </div>
  ) };
});

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
let root: Root | undefined;
let container: HTMLDivElement;
afterEach(() => { act(() => root?.unmount()); container?.remove(); vi.restoreAllMocks(); });

it("loads only the requested editor, unmounts on close, and keeps multi-version cards visible after deleting default source", async () => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  const deletion = vi.spyOn(api, "deleteItem").mockResolvedValue(undefined);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () => root?.render(<QueryClientProvider client={client}><MemoryRouter><MediaCard item={{
    id: "movie", title: "示例电影", itemType: "MOVIE",
    mediaSources: [{ id: "other", name: "other" }, { id: "default", name: "default", isDefault: true }],
  }} /></MemoryRouter></QueryClientProvider>));
  expect(loaded).toEqual([]);
  expect(document.querySelector('[role="dialog"]')).toBeNull();

  for (const [action, editor] of [["edit-metadata", "metadata"], ["edit-images", "images"], ["edit-subtitles", "subtitles"], ["identify", "identify"], ["delete", "delete"]]) {
    const previouslyLoaded = [...loaded];
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
    await act(async () => document.querySelector<HTMLButtonElement>(`[data-action="${action}"]`)?.click());
    await act(async () => { await vi.waitFor(() => expect(document.querySelector('[role="dialog"]')).not.toBeNull()); });
    expect(loaded).toEqual([...previouslyLoaded, editor]);
    if (editor !== "delete") {
      expect(document.querySelector('[role="dialog"]')?.textContent).toContain(editor);
      await act(async () => {
        const dialog = document.querySelector<HTMLElement>('[role="dialog"]');
        const closeTrigger = dialog?.tagName === "BUTTON" ? dialog : dialog?.querySelector<HTMLButtonElement>("button:last-child");
        closeTrigger?.click();
      });
      expect(document.querySelector('[role="dialog"]')).toBeNull();
    } else {
      await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] button:last-child')?.click());
      expect(deletion).toHaveBeenCalledWith("movie", "default");
      expect(container.querySelector(".lux-media-card")).not.toBeNull();
      expect(container.textContent).toContain("已删除默认视频版本");
    }
  }
});

it("resolves mediaSources via api.item before deleting card-field items and hides single-version cards", async () => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  const itemFetch = vi.spyOn(api, "item").mockResolvedValue({
    id: "movie-card",
    title: "列表卡片电影",
    itemType: "MOVIE",
    mediaSources: [{ id: "only-source", isDefault: true }],
  });
  const deletion = vi.spyOn(api, "deleteItem").mockResolvedValue(undefined);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

  await act(async () => root?.render(<QueryClientProvider client={client}><MemoryRouter><MediaCard item={{
    id: "movie-card", title: "列表卡片电影", itemType: "MOVIE",
  }} /></MemoryRouter></QueryClientProvider>));

  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="delete"]')?.click());
  await act(async () => {
    await vi.waitFor(() => {
      const confirm = document.querySelector<HTMLButtonElement>('[role="dialog"] button:last-child');
      expect(confirm).not.toBeNull();
      expect(confirm?.disabled).toBe(false);
    });
  });
  expect(itemFetch).toHaveBeenCalledWith("movie-card");
  await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] button:last-child')?.click());
  expect(deletion).toHaveBeenCalledWith("movie-card", "only-source");
  expect(container.querySelector(".lux-media-card")).toBeNull();
});

it("blocks card delete when source lookup fails to avoid wiping all versions", async () => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  vi.spyOn(api, "item").mockRejectedValue(new Error("网络异常"));
  const deletion = vi.spyOn(api, "deleteItem").mockResolvedValue(undefined);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

  await act(async () => root?.render(<QueryClientProvider client={client}><MemoryRouter><MediaCard item={{
    id: "movie-fail", title: "读取失败电影", itemType: "MOVIE",
  }} /></MemoryRouter></QueryClientProvider>));

  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="delete"]')?.click());
  await act(async () => {
    await vi.waitFor(() => {
      expect(document.querySelector('[role="dialog"]')?.getAttribute("data-load-error")).toContain("网络异常");
    });
  });
  expect(document.querySelector<HTMLButtonElement>('[role="dialog"] button:last-child')?.disabled).toBe(true);
  expect(deletion).not.toHaveBeenCalled();
});

it("shows user feedback when locking or unlocking metadata on MediaCard succeeds or fails", async () => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  const lockSpy = vi.spyOn(api, "setItemMetadataLock")
    .mockResolvedValueOnce({ itemId: "movie-lock", metadataLocked: true })
    .mockResolvedValueOnce({ itemId: "movie-lock", metadataLocked: false })
    .mockRejectedValueOnce(new Error("锁定服务暂不可用"));
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const invalidateSpy = vi.spyOn(client, "invalidateQueries");

  await act(async () => root?.render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <MediaCard item={{ id: "movie-lock", title: "锁定测试电影", itemType: "MOVIE" }} />
      </MemoryRouter>
    </QueryClientProvider>,
  ));

  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="lock-metadata"]')?.click());
  expect(lockSpy).toHaveBeenLastCalledWith("movie-lock", true);
  expect(container.querySelector('[role="status"]')?.textContent).toContain("已锁定元数据");
  expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: queryKeys.item("movie-lock") });

  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="unlock-metadata"]')?.click());
  expect(lockSpy).toHaveBeenLastCalledWith("movie-lock", false);
  expect(container.querySelector('[role="status"]')?.textContent).toContain("已解锁元数据");

  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="lock-metadata"]')?.click());
  expect(container.querySelector('[role="alert"]')?.textContent).toContain("锁定服务暂不可用");
});

it("invalidates search, favorites, collection, and person caches on card edit and delete", async () => {
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  vi.spyOn(api, "deleteItem").mockResolvedValue(undefined);
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  const invalidateSpy = vi.spyOn(client, "invalidateQueries");

  await act(async () => root?.render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <MediaCard item={{
          id: "movie-cache",
          libraryId: "lib-1",
          title: "缓存刷新测试",
          itemType: "MOVIE",
          mediaSources: [{ id: "src-1", isDefault: true }],
        }} />
      </MemoryRouter>
    </QueryClientProvider>,
  ));

  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="edit-metadata"]')?.click());
  await act(async () => { await vi.waitFor(() => expect(document.querySelector('[data-save-metadata]')).not.toBeNull()); });
  await act(async () => document.querySelector<HTMLButtonElement>('[data-save-metadata]')?.click());

  for (const queryKey of [queryKeys.searchRoot, queryKeys.favorites, queryKeys.collectionRoot, queryKeys.personRoot]) {
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey });
  }

  invalidateSpy.mockClear();
  await act(async () => container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click());
  await act(async () => document.querySelector<HTMLButtonElement>('[data-action="delete"]')?.click());
  await act(async () => { await vi.waitFor(() => expect(document.querySelector('[role="dialog"] button:last-child')).not.toBeNull()); });
  await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] button:last-child')?.click());

  for (const queryKey of [queryKeys.searchRoot, queryKeys.favorites, queryKeys.collectionRoot, queryKeys.personRoot]) {
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey });
  }
});
