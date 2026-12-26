// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { MediaDeleteDialog } from "../src/features/media/MediaDeleteDialog";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaDeleteDialog", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
  });

  it("warns that deleting a series removes every episode", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MediaDeleteDialog
          item={{ id: "series-1", title: "示例剧集", itemType: "SERIES" }}
          onClose={() => undefined}
          onConfirm={async () => undefined}
        />,
      );
    });

    expect(container.textContent).toContain("整部剧及所有分集");
    expect(container.textContent).toContain("所有季度和分集的视频文件");
  });

  it("keeps the current-version warning for a single media item", () => {
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    act(() => {
      root.render(
        <MediaDeleteDialog
          item={{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }}
          onClose={() => undefined}
          onConfirm={async () => undefined}
        />,
      );
    });

    expect(container.textContent).toContain("当前视频版本");
    expect(container.textContent).not.toContain("所有季度和分集的视频文件");
  });

  it("disables confirmation while loading or errored, shows sourceLabel, and restores focus on close", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "trigger";
    document.body.append(trigger);
    trigger.focus();

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
    const onClose = vi.fn();

    act(() => {
      root.render(
        <MediaDeleteDialog
          item={{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }}
          sourceLabel="4K HDR（共 2 个版本）"
          loading
          onClose={onClose}
          onConfirm={async () => undefined}
        />,
      );
    });

    expect(container.textContent).toContain("4K HDR（共 2 个版本）");
    expect(container.textContent).toContain("正在读取视频版本信息");
    expect(container.querySelector<HTMLButtonElement>('[data-action="delete-confirm"]')?.disabled).toBe(true);

    act(() => {
      root.render(
        <MediaDeleteDialog
          item={{ id: "movie-1", title: "示例电影", itemType: "MOVIE" }}
          loadError="版本读取失败"
          onClose={onClose}
          onConfirm={async () => undefined}
        />,
      );
    });

    expect(container.querySelector('[role="alert"]')?.textContent).toContain("版本读取失败");
    expect(container.querySelector<HTMLButtonElement>('[data-action="delete-confirm"]')?.disabled).toBe(true);

    act(() => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(onClose).toHaveBeenCalledOnce();

    act(() => root.unmount());
    expect(document.activeElement).toBe(trigger);
    trigger.remove();
  });
});
