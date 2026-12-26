// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";
import { afterEach, describe, expect, it, vi } from "vitest";
import { api } from "../src/lib/api/client";

const metadataEditorModule = vi.hoisted(() => ({ loaded: false, rendered: false }));
const imageEditorControl = vi.hoisted(() => ({
  resolve: null as (() => void) | null,
}));

vi.mock("../src/features/media/MediaMetadataEditor", () => {
  metadataEditorModule.loaded = true;
  return {
    MediaMetadataEditor: function MetadataEditorMock() {
      metadataEditorModule.rendered = true;
      return null;
    },
  };
});

vi.mock("../src/features/media/MediaImageEditor", () => new Promise((resolve) => {
  imageEditorControl.resolve = () => resolve({
    MediaImageEditor: function MediaImageEditorMock() {
      return <div role="dialog" aria-label="图片编辑器已加载">loaded</div>;
    },
  });
}));

vi.mock("../src/features/media/MediaIdentifier", () => ({
  MediaIdentifier: function ThrowingIdentifier(): never {
    throw new Error("chunk failed");
  },
}));

import { MediaCard } from "../src/features/home/media";

const metadataEditorLoadedBeforeFirstRender = metadataEditorModule.loaded;

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaCard editor loading", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("loads the metadata editor only after its menu action is selected", async () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <MediaCard item={{ id: "item-1", title: "二毛", itemType: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    expect(metadataEditorLoadedBeforeFirstRender).toBe(false);
    expect(metadataEditorModule.rendered).toBe(false);

    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click();
    });
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="edit-metadata"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(metadataEditorModule.loaded).toBe(true);
    expect(metadataEditorModule.rendered).toBe(true);
  });

  it("fetches mediaSources when opening the subtitle editor from a media card", async () => {
    const fetchItem = vi.spyOn(api, "item").mockResolvedValue({
      id: "item-sub-1",
      title: "外挂字幕电影",
      itemType: "MOVIE",
      mediaSources: [{
        id: "src-card-1",
        qualityLabel: "1080p",
        isDefault: true,
        streams: [
          { index: 5, type: "SUBTITLE", language: "zho", title: "双语特效", isExternal: true },
        ],
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <MediaCard item={{ id: "item-sub-1", title: "外挂字幕电影", itemType: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click();
    });
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="edit-subtitles"]')?.click();
    });
    await vi.waitFor(() => {
      expect(document.body.querySelector('[data-subtitle-index="5"]')?.textContent).toContain("双语特效");
    });
    expect(fetchItem).toHaveBeenCalledTimes(1);
    expect(fetchItem).toHaveBeenCalledWith("item-sub-1");
  });

  it("wraps lazy card editors in MediaEditorBoundary for both loading feedback and error recovery", async () => {
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    act(() => {
      root.render(
        <QueryClientProvider client={client}>
          <MemoryRouter>
            <MediaCard item={{ id: "item-boundary-1", title: "边界测试电影", itemType: "MOVIE" }} />
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    // Opening a pending lazy chunk displays MediaEditorBoundary's loading dialog and can be closed.
    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click();
    });
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="edit-images"]')?.click();
    });
    expect(document.body.querySelector('[role="dialog"][aria-label="媒体编辑器"] [role="status"]')?.textContent)
      .toContain("正在加载编辑器");
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[aria-label="关闭编辑器"]')?.click();
    });
    expect(document.body.querySelector('[role="dialog"][aria-label="媒体编辑器"]')).toBeNull();

    // A failing editor is contained by MediaEditorBoundary without unmounting the card.
    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-media-actions-trigger")?.click();
    });
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[data-action="identify"]')?.click();
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(document.body.querySelector('[role="dialog"][aria-label="媒体编辑器"] [role="alert"]')?.textContent)
      .toContain("编辑器加载失败");
    expect(container.querySelector(".lux-media-card")).not.toBeNull();
    await act(async () => {
      document.body.querySelector<HTMLButtonElement>('[aria-label="关闭编辑器"]')?.click();
    });
    expect(document.body.querySelector('[role="dialog"][aria-label="媒体编辑器"]')).toBeNull();
    expect(consoleErrorSpy).toHaveBeenCalled();
  });
});
