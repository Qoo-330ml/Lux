// @vitest-environment jsdom

import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { FileBrowserCard } from "@/pages/file-manager/FileBrowserCard";
import type { ManagedFile } from "@/pages/file-manager/fileManagerUtils";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

function mockMatchMedia(matchesDesktop: boolean) {
  Object.defineProperty(window, "matchMedia", {
    writable: true,
    configurable: true,
    value: vi.fn().mockImplementation((query: string) => ({
      matches: query.includes("min-width") ? matchesDesktop : false,
      media: query,
      onchange: null,
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
      addListener: vi.fn(),
      removeListener: vi.fn(),
      dispatchEvent: vi.fn(),
    })),
  });
}

const SAMPLE_FILES: ManagedFile[] = [
  { id: "1", name: "Lux收件箱", path: "Lux收件箱", is_dir: true, size: 0, modified_at: 1798588800 },
  { id: "2", name: "movie.mkv", path: "movie.mkv", is_dir: false, size: 2 * 1024 * 1024 * 1024, modified_at: 1798588800 },
];

function createBaseProps(overrides: Partial<Parameters<typeof FileBrowserCard>[0]> = {}) {
  return {
    source: "cloud" as const,
    path: "",
    crumbs: [{ name: "根目录", path: "" }],
    cacheState: { cached: true, updatedAt: "2026-12-30T16:16:00.000Z" },
    clipboard: null,
    canPaste: false,
    pasting: false,
    loading: false,
    files: SAMPLE_FILES,
    selected: new Set<string>(),
    selectedFiles: [] as ManagedFile[],
    allSelected: false,
    onNavigate: vi.fn(),
    onMakeDir: vi.fn(),
    onPaste: vi.fn(),
    onClearClipboard: vi.fn(),
    onRename: vi.fn(),
    onTransfer: vi.fn(),
    onOpenOrganizeDialog: vi.fn(),
    onRemove: vi.fn(),
    onClearSelection: vi.fn(),
    onToggleSelected: vi.fn(),
    onToggleSelectAll: vi.fn(),
    ...overrides,
  };
}

describe("FileBrowserCard", () => {
  let container: HTMLDivElement;
  let root: Root;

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
    vi.restoreAllMocks();
  });

  it("renders a unified flush inset list on mobile without a nested bordered box", async () => {
    mockMatchMedia(false);
    const props = createBaseProps();

    await act(async () => {
      root.render(createElement(FileBrowserCard, props));
    });

    const list = container.querySelector('[role="list"]');
    expect(list).not.toBeNull();
    expect(list?.className).not.toContain("border-border");
    expect(list?.className).not.toContain("rounded-xl");

    const rows = container.querySelectorAll('[role="listitem"]');
    expect(rows.length).toBe(2);

    // Breadcrumb renders root once cleanly (no redundant separate Home button)
    const navButtons = container.querySelectorAll('nav[aria-label="目录路径"] button');
    expect(navButtons.length).toBe(1);
    expect(navButtons[0]?.textContent?.trim()).toBe("根目录");

    // Mobile select-all and count bar
    expect(container.textContent).toContain("共 2 项");
    const selectAll = container.querySelector<HTMLInputElement>('input[aria-label="全选当前目录"]');
    expect(selectAll).not.toBeNull();
    await act(async () => {
      selectAll?.click();
    });
    expect(props.onToggleSelectAll).toHaveBeenCalledTimes(1);

    // Clicking folder navigates, clicking file toggles selection
    const folderBtn = Array.from(container.querySelectorAll('[role="listitem"] button')).find(btn =>
      btn.textContent?.includes("Lux收件箱"),
    );
    const fileBtn = Array.from(container.querySelectorAll('[role="listitem"] button')).find(btn =>
      btn.textContent?.includes("movie.mkv"),
    );
    await act(async () => {
      folderBtn?.click();
      fileBtn?.click();
    });
    expect(props.onNavigate).toHaveBeenCalledWith("Lux收件箱");
    expect(props.onToggleSelected).toHaveBeenCalledWith(SAMPLE_FILES[1]);
  });

  it("highlights selected rows and exposes the flush selection action strip", async () => {
    mockMatchMedia(false);
    const props = createBaseProps({
      selected: new Set(["Lux收件箱"]),
      selectedFiles: [SAMPLE_FILES[0]],
    });

    await act(async () => {
      root.render(createElement(FileBrowserCard, props));
    });

    const selectedRow = container.querySelector('[role="listitem"][data-selected="true"]');
    expect(selectedRow).not.toBeNull();
    expect(container.textContent).toContain("已选 1 项");
    expect(container.textContent).toContain("重命名");
  });

  it("renders a semantic table on desktop and preserves selection and navigation", async () => {
    mockMatchMedia(true);
    const props = createBaseProps({
      path: "Lux收件箱",
      crumbs: [
        { name: "根目录", path: "" },
        { name: "Lux收件箱", path: "Lux收件箱" },
      ],
    });

    await act(async () => {
      root.render(createElement(FileBrowserCard, props));
    });

    expect(container.querySelector("table")).not.toBeNull();
    expect(container.querySelector('input[aria-label="全选"]')).not.toBeNull();
    expect(container.textContent).toContain("返回上级");
  });
});
