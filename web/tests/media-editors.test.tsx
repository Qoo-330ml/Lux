// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { MediaImageEditor } from "../src/features/media/MediaImageEditor";
import { MediaMetadataEditor } from "../src/features/media/MediaMetadataEditor";
import { MediaSubtitleEditor } from "../src/features/media/MediaSubtitleEditor";
import { api } from "../src/lib/api/client";
import type { ImageSearchResult } from "../src/lib/api/types";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("media editors", () => {
  let container: HTMLDivElement;
  let root: Root;

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    vi.restoreAllMocks();
  });

  it("edits metadata fields and lets each field be locked independently", async () => {
    vi.spyOn(api, "itemMetadata").mockResolvedValue({
      title: "原始标题",
      originalTitle: "Original",
      overview: "简介",
      productionYear: 2020,
      lockedFields: ["title"],
    });
    const update = vi.spyOn(api, "updateItemMetadata").mockResolvedValue({
      title: "新标题",
      lockedFields: ["title"],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaMetadataEditor item={{ id: "item-1", title: "原始标题" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const title = container.querySelector<HTMLInputElement>("#metadata-title");
    expect(title?.disabled).toBe(true);
    expect(container.querySelector<HTMLButtonElement>("[aria-label='解锁标题']")).not.toBeNull();

    await act(async () => container.querySelector<HTMLButtonElement>("[aria-label='解锁标题']")?.click());
    expect(container.querySelector<HTMLInputElement>("#metadata-title")?.disabled).toBe(false);
    await act(async () => container.querySelector<HTMLButtonElement>("#metadata-title")?.dispatchEvent(new Event("input", { bubbles: true })));
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-metadata-editor-form button[type='submit']")?.click());

    expect(update).toHaveBeenCalledWith("item-1", expect.objectContaining({ lockedFields: [] }));
  });

  it("shows eight image types including fanart and notifies onSaved when selecting an image", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    const search = vi.spyOn(api, "searchItemImages").mockResolvedValue({
      images: [{ id: "poster-1", imageType: "POSTER", imageIndex: 0, source: "TMDB", url: "https://image.tmdb.org/poster.jpg" }],
    });
    const select = vi.spyOn(api, "selectItemImage").mockResolvedValue({
      image: { id: "img-1", itemId: "item-1", imageType: "POSTER", imageIndex: 0, url: "/api/v1/items/item-1/images/poster" },
    });
    const onSaved = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "示例电影" }} onClose={() => undefined} onSaved={onSaved} />);
    });
    await act(async () => await Promise.resolve());

    expect(container.querySelectorAll(".lux-image-type-tabs [role=tab]")).toHaveLength(8);
    expect(container.querySelector("[aria-label='图片来源']")).toBeNull();
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-editor-toolbar .lux-button")?.click());
    expect(search).toHaveBeenCalledWith("item-1", { imageType: "POSTER", language: "zh-CN", source: "" });
    expect(container.querySelector<HTMLElement>(".lux-image-result")?.dataset.imageType).toBe("POSTER");

    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-result")?.click());
    expect(select).toHaveBeenCalledOnce();
    expect(onSaved).toHaveBeenCalledOnce();

    await act(async () => container.querySelectorAll<HTMLButtonElement>(".lux-select-trigger")[0]?.click());
    await act(async () => document.querySelector<HTMLButtonElement>("[role=option][data-value='en-US']")?.click());
    expect(search).toHaveBeenLastCalledWith("item-1", { imageType: "POSTER", language: "en-US", source: "" });
  });

  it("versions the current image URL with its content tag", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({
      images: [{
        id: "image-v2",
        itemId: "item-1",
        imageType: "POSTER",
        imageIndex: 0,
        contentTag: "poster-v2",
        url: "/api/v1/items/item-1/images/poster",
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "示例电影" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    expect(container.querySelector<HTMLImageElement>(".lux-image-current-card img")?.getAttribute("src"))
      .toBe("/api/v1/items/item-1/images/poster?tag=poster-v2");
  });

  it("falls back to the image record ID when no content tag is available", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({
      images: [{
        id: "image-v3",
        itemId: "item-1",
        imageType: "POSTER",
        imageIndex: 0,
        url: "/api/v1/items/item-1/images/poster",
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "示例电影" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    expect(container.querySelector<HTMLImageElement>(".lux-image-current-card img")?.getAttribute("src"))
      .toBe("/api/v1/items/item-1/images/poster?tag=image-v3");
  });

  it("ignores image search results from a type that is no longer selected", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    let resolveSearch!: (value: { images: ImageSearchResult[] }) => void;
    vi.spyOn(api, "searchItemImages").mockReturnValue(new Promise((resolve) => { resolveSearch = resolve; }));
    const select = vi.spyOn(api, "selectItemImage").mockResolvedValue({
      image: { imageType: "LOGO", imageIndex: 0, url: "logo.png" },
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => root.render(<MediaImageEditor item={{ id: "item-1", title: "示例电影" }} onClose={() => undefined} />));
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-editor-toolbar .lux-button")?.click());
    await act(async () => container.querySelectorAll<HTMLButtonElement>(".lux-image-type-tabs [role=tab]")[1]?.click());
    await act(async () => resolveSearch({ images: [{ id: "poster-old", imageType: "POSTER", imageIndex: 0, source: "TMDB", url: "poster.png" }] }));

    expect(container.querySelector(".lux-image-result")).toBeNull();
    expect(select).not.toHaveBeenCalled();
  });

  it("marks the current image container with the selected image type", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "示例电影" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const currentCard = () => container.querySelector<HTMLElement>(".lux-image-current-card");
    expect(currentCard()?.dataset.imageType).toBe("POSTER");

    for (const [label, imageType] of [["背景图", "FANART"], ["徽标", "LOGO"], ["缩略图", "THUMB"], ["横幅图", "BANNER"], ["光盘封面", "DISC"], ["艺术图", "ART"], ["壁纸", "WALLPAPER"]]) {
      await act(async () => {
        const tab = [...container.querySelectorAll<HTMLButtonElement>(".lux-image-type-tabs [role=tab]")]
          .find((button) => button.textContent?.includes(label));
        tab?.click();
      });
      expect(currentCard()?.dataset.imageType).toBe(imageType);
    }
  });

  it("edits an indexed external subtitle without exposing embedded tracks", async () => {
    const update = vi.spyOn(api, "updateItemSubtitle").mockResolvedValue({
      sourceId: "source-1",
      streamIndex: 2,
      title: "简体中文",
      language: "zho",
      isDefault: true,
      isForced: false,
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaSubtitleEditor item={{
        id: "item-1",
        title: "示例电影",
        mediaSources: [{
          id: "source-1",
          isDefault: true,
          streams: [
            { index: 1, type: "SUBTITLE", language: "eng", isExternal: false },
            { index: 2, type: "SUBTITLE", language: "zho", isExternal: true, isDefault: true, isForced: false },
          ],
        }],
      }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    expect(container.querySelectorAll("[data-subtitle-index]")).toHaveLength(1);
    await act(async () => {
      const title = container.querySelector<HTMLInputElement>("#subtitle-title");
      if (title) {
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        setValue?.call(title, "简体中文");
        title.dispatchEvent(new Event("input", { bubbles: true }));
        title.dispatchEvent(new Event("change", { bubbles: true }));
      }
      container.querySelector<HTMLFormElement>("#subtitle-editor-form")?.requestSubmit();
    });
    expect(update).toHaveBeenCalledWith("item-1", 2, {
      sourceId: "source-1",
      title: "简体中文",
      language: "zho",
      isDefault: true,
      isForced: false,
    });
  });

  it("explains why image search came back empty instead of repeating the pre-search hint", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    const search = vi.spyOn(api, "searchItemImages").mockResolvedValue({
      images: [],
      availableLanguages: ["en", "ko"],
      filteredByLanguage: 2,
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "示例剧集" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const logoTab = [...container.querySelectorAll<HTMLButtonElement>(".lux-image-type-tabs [role=tab]")]
      .find((button) => button.textContent?.includes("徽标"));
    await act(async () => logoTab?.click());
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-editor-toolbar .lux-button")?.click());

    expect(search).toHaveBeenLastCalledWith("item-1", { imageType: "LOGO", language: "zh-CN", source: "" });
    const state = container.querySelector<HTMLElement>(".lux-image-result-state[role=status]")?.textContent ?? "";
    expect(state).toContain("没有「简体中文」的徽标");
    expect(state).toContain("en / ko");
    expect(state).not.toContain("选择语言和来源后搜索");
  });

  it("names a source that only returns posters instead of leaving the logo search unexplained", async () => {
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    vi.spyOn(api, "searchItemImages").mockResolvedValue({
      images: [],
      availableLanguages: [],
      filteredByLanguage: 0,
      availableImageTypes: ["POSTER"],
      source: "豆瓣元数据插件",
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "黑暗荣耀" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const logoTab = [...container.querySelectorAll<HTMLButtonElement>(".lux-image-type-tabs [role=tab]")]
      .find((button) => button.textContent?.includes("徽标"));
    await act(async () => logoTab?.click());
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-editor-toolbar .lux-button")?.click());

    const state = container.querySelector<HTMLElement>(".lux-image-result-state[role=status]")?.textContent ?? "";
    expect(state).toContain("「豆瓣元数据插件」没有返回这个条目的徽标");
    expect(state).toContain("返回了海报");
    expect(state).toContain("换一个提供徽标的刮削器");
  });

  it("searches and downloads online subtitles via enabled subtitle plugins in MediaSubtitleEditor", async () => {
    const listPlugins = vi.spyOn(api, "itemSubtitlePlugins").mockResolvedValue({
      plugins: [
        { id: "org.example.subtitle-sync", name: "示例字幕源", version: "1.0.0", description: "测试字幕源" },
      ],
    });
    const searchSubtitles = vi.spyOn(api, "searchItemSubtitles").mockResolvedValue({
      pluginId: "org.example.subtitle-sync",
      candidates: [
        {
          id: "cand-zh-1",
          title: "星际穿越.2014.简体中文",
          language: "zh-CN",
          format: "srt",
          score: 0.96,
          provider: "ExampleSubs",
        },
      ],
    });
    const downloadSubtitle = vi.spyOn(api, "downloadItemSubtitle").mockResolvedValue({
      pluginId: "org.example.subtitle-sync",
      itemId: "item-1",
      sourceId: "source-1",
      streamIndex: 3,
      language: "zh-cn",
      format: "srt",
      bytes: 64,
      title: "星际穿越.2014.简体中文",
      isDefault: false,
      isForced: false,
    });
    const onSaved = vi.fn();

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(
        <MediaSubtitleEditor
          item={{
            id: "item-1",
            title: "星际穿越",
            mediaSources: [{ id: "source-1", isDefault: true, streams: [] }],
          }}
          onClose={() => undefined}
          onSaved={onSaved}
        />,
      );
    });

    const searchTab = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')]
      .find((button) => button.textContent?.includes("在线搜索字幕"));
    await act(async () => searchTab?.click());
    await act(async () => await Promise.resolve());

    expect(listPlugins).toHaveBeenCalledWith("item-1");
    expect(container.textContent).toContain("示例字幕源");

    await act(async () => {
      container.querySelector<HTMLFormElement>("#subtitle-search-form")?.requestSubmit();
    });
    await act(async () => await Promise.resolve());

    expect(searchSubtitles).toHaveBeenCalledWith("item-1", {
      pluginId: "org.example.subtitle-sync",
      query: "星际穿越",
      languages: ["zh-CN", "en"],
    });
    expect(container.textContent).toContain("星际穿越.2014.简体中文");

    const downloadButton = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((button) => button.textContent?.includes("下载并保存"));
    await act(async () => downloadButton?.click());
    await act(async () => await Promise.resolve());

    expect(downloadSubtitle).toHaveBeenCalledWith("item-1", {
      pluginId: "org.example.subtitle-sync",
      candidateId: "cand-zh-1",
      sourceId: "source-1",
      language: "zh-CN",
      format: "srt",
      title: "星际穿越.2014.简体中文",
      isForced: undefined,
      overwrite: false,
    });
    expect(onSaved).toHaveBeenCalledTimes(1);
    expect(container.textContent).toContain("已保存外挂字幕（zh-cn · SRT）");
  });

  it("explains how to enable a subtitle plugin when none is active", async () => {
    vi.spyOn(api, "itemSubtitlePlugins").mockResolvedValue({ plugins: [] });

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(
        <MediaSubtitleEditor
          item={{ id: "item-1", title: "示例电影", mediaSources: [] }}
          onClose={() => undefined}
        />,
      );
    });

    const searchTab = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')]
      .find((button) => button.textContent?.includes("在线搜索字幕"));
    await act(async () => searchTab?.click());
    await act(async () => await Promise.resolve());

    expect(container.textContent).toContain("当前没有已启用的字幕插件");
  });

  it("blocks saving metadata when initial load fails and validates integer production years", async () => {
    const fetchMeta = vi.spyOn(api, "itemMetadata")
      .mockRejectedValueOnce(new Error("boom"))
      .mockResolvedValueOnce({
        title: "原始标题",
        originalTitle: "Original Title",
        overview: "简介",
        productionYear: 2020,
        lockedFields: ["originalTitle"],
      });
    const update = vi.spyOn(api, "updateItemMetadata").mockResolvedValue({
      title: "原始标题",
      lockedFields: ["originalTitle"],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaMetadataEditor item={{ id: "item-1", title: "原始标题" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const submit = () => container.querySelector<HTMLButtonElement>(".lux-metadata-editor-form button[type='submit']");
    expect(submit()?.disabled).toBe(true);
    const retryBtn = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((btn) => btn.textContent?.includes("重试读取"));
    expect(retryBtn).not.toBeUndefined();

    await act(async () => retryBtn?.click());
    await act(async () => await Promise.resolve());
    expect(fetchMeta).toHaveBeenCalledTimes(2);
    expect(submit()?.disabled).toBe(false);

    await act(async () => {
      const year = container.querySelector<HTMLInputElement>("#metadata-productionYear");
      if (year) {
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        setValue?.call(year, "2020.5");
        year.dispatchEvent(new Event("input", { bubbles: true }));
        year.dispatchEvent(new Event("change", { bubbles: true }));
      }
      container.querySelector<HTMLFormElement>(".lux-metadata-editor-form")?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    expect(update).not.toHaveBeenCalled();
    expect(container.querySelector("[role=alert]")?.textContent).toContain("1800 到 2200 之间的整数");
  });

  it("preserves unsaved subtitle edits across item refreshes and clears candidates when switching plugins", async () => {
    vi.spyOn(api, "itemSubtitlePlugins").mockResolvedValue({
      plugins: [
        { id: "plugin-a", name: "字幕源 A", version: "1.0.0" },
        { id: "plugin-b", name: "字幕源 B", version: "1.0.0" },
      ],
    });
    vi.spyOn(api, "searchItemSubtitles").mockResolvedValue({
      pluginId: "plugin-a",
      candidates: [
        { id: "cand-1", title: "来自 A 的字幕", language: "zh-CN", format: "srt" },
      ],
    });
    const makeItem = (title: string) => ({
      id: "item-1",
      title,
      mediaSources: [{
        id: "source-1",
        isDefault: true,
        streams: [{ index: 2, type: "SUBTITLE", language: "zho", title: "原字幕", isExternal: true }],
      }],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaSubtitleEditor item={makeItem("电影")} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const titleInput = container.querySelector<HTMLInputElement>("#subtitle-title");
    await act(async () => {
      if (titleInput) {
        const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        setValue?.call(titleInput, "未保存字幕名");
        titleInput.dispatchEvent(new Event("input", { bubbles: true }));
        titleInput.dispatchEvent(new Event("change", { bubbles: true }));
      }
    });

    await act(async () => {
      root.render(<MediaSubtitleEditor item={makeItem("电影（已刷新）")} onClose={() => undefined} />);
    });
    expect(container.querySelector<HTMLInputElement>("#subtitle-title")?.value).toBe("未保存字幕名");

    const searchTab = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')]
      .find((button) => button.textContent?.includes("在线搜索字幕"));
    await act(async () => searchTab?.click());
    await act(async () => await Promise.resolve());
    await act(async () => {
      container.querySelector<HTMLFormElement>("#subtitle-search-form")?.requestSubmit();
    });
    await act(async () => await Promise.resolve());
    expect(container.textContent).toContain("来自 A 的字幕");

    await act(async () => {
      container.querySelector<HTMLButtonElement>("#subtitle-plugin-select")?.click();
    });
    await act(async () => {
      document.querySelector<HTMLButtonElement>("[role=option][data-value='plugin-b']")?.click();
    });
    expect(container.textContent).not.toContain("来自 A 的字幕");
  });

  it("keeps unsaved metadata edits and input focus when onClose identity changes on rerender", async () => {
    const fetchMeta = vi.spyOn(api, "itemMetadata").mockResolvedValue({
      title: "原始标题",
      originalTitle: "Original",
      overview: "简介",
      productionYear: 2020,
      lockedFields: [],
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaMetadataEditor item={{ id: "item-1", title: "原始标题" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    const titleInput = container.querySelector<HTMLInputElement>("#metadata-title");
    expect(titleInput).not.toBeNull();
    await act(async () => {
      titleInput?.focus();
      const setValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
      setValue?.call(titleInput, "未保存新标题");
      titleInput?.dispatchEvent(new Event("input", { bubbles: true }));
      titleInput?.dispatchEvent(new Event("change", { bubbles: true }));
    });
    expect(document.activeElement).toBe(titleInput);

    await act(async () => {
      root.render(<MediaMetadataEditor item={{ id: "item-1", title: "原始标题" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    expect(fetchMeta).toHaveBeenCalledTimes(1);
    expect(container.querySelector<HTMLInputElement>("#metadata-title")?.value).toBe("未保存新标题");
    expect(document.activeElement).toBe(container.querySelector<HTMLInputElement>("#metadata-title"));
  });

  it("loads media sources on demand in MediaSubtitleEditor and preserves input focus across onClose changes", async () => {
    const fetchItem = vi.spyOn(api, "item")
      .mockRejectedValueOnce(new Error("网络异常"))
      .mockResolvedValueOnce({
        id: "item-card-1",
        title: "卡片电影",
        mediaSources: [{
          id: "source-loaded",
          qualityLabel: "1080p",
          isDefault: true,
          streams: [
            { index: 3, type: "SUBTITLE", language: "zho", title: "卡片外挂字幕", isExternal: true },
          ],
        }],
      });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaSubtitleEditor item={{ id: "item-card-1", title: "卡片电影" }} onClose={() => undefined} />);
    });
    await act(async () => await Promise.resolve());

    expect(fetchItem).toHaveBeenCalledTimes(1);
    expect(container.querySelector("[role=alert]")?.textContent).toContain("网络异常");
    const retryBtn = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((btn) => btn.textContent?.trim() === "重试");
    await act(async () => retryBtn?.click());
    await act(async () => await Promise.resolve());

    expect(fetchItem).toHaveBeenCalledTimes(2);
    expect(container.querySelector("[data-subtitle-index='3']")?.textContent).toContain("卡片外挂字幕");
    const titleInput = container.querySelector<HTMLInputElement>("#subtitle-title");
    await act(async () => titleInput?.focus());
    expect(document.activeElement).toBe(titleInput);

    await act(async () => {
      root.render(<MediaSubtitleEditor item={{ id: "item-card-1", title: "卡片电影" }} onClose={() => undefined} />);
    });
    expect(document.activeElement).toBe(container.querySelector<HTMLInputElement>("#subtitle-title"));
  });

  it("ignores stale subtitle search responses after switching plugins and blocks closing while downloading or saving", async () => {
    vi.spyOn(api, "itemSubtitlePlugins").mockResolvedValue({
      plugins: [
        { id: "plugin-a", name: "字幕源 A", version: "1.0.0" },
        { id: "plugin-b", name: "字幕源 B", version: "1.0.0" },
      ],
    });
    let resolveSearchA!: (value: { pluginId: string; candidates: Array<{ id: string; title: string; language: string; format: string }> }) => void;
    let resolveSearchB!: (value: { pluginId: string; candidates: Array<{ id: string; title: string; language: string; format: string }> }) => void;
    vi.spyOn(api, "searchItemSubtitles")
      .mockImplementationOnce(() => new Promise((resolve) => { resolveSearchA = resolve; }))
      .mockImplementationOnce(() => new Promise((resolve) => { resolveSearchB = resolve; }));

    let resolveDownload!: (value: {
      pluginId: string;
      itemId: string;
      sourceId: string;
      streamIndex: number;
      language: string;
      format: string;
      bytes: number;
      title: string;
      isDefault: boolean;
      isForced: boolean;
    }) => void;
    const downloadSpy = vi.spyOn(api, "downloadItemSubtitle").mockImplementation(
      () => new Promise((resolve) => { resolveDownload = resolve; }),
    );
    const onClose = vi.fn();

    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(
        <MediaSubtitleEditor
          item={{ id: "item-1", title: "示例电影", mediaSources: [{ id: "source-1", isDefault: true, streams: [] }] }}
          onClose={onClose}
        />,
      );
    });
    const searchTab = [...container.querySelectorAll<HTMLButtonElement>('[role="tab"]')]
      .find((button) => button.textContent?.includes("在线搜索字幕"));
    await act(async () => searchTab?.click());
    await act(async () => await Promise.resolve());

    // Start search on plugin-a, then switch to plugin-b and search there.
    await act(async () => {
      container.querySelector<HTMLFormElement>("#subtitle-search-form")?.requestSubmit();
    });
    await act(async () => {
      container.querySelector<HTMLButtonElement>("#subtitle-plugin-select")?.click();
    });
    await act(async () => {
      document.querySelector<HTMLButtonElement>("[role=option][data-value='plugin-b']")?.click();
    });
    await act(async () => {
      container.querySelector<HTMLFormElement>("#subtitle-search-form")?.requestSubmit();
    });

    // Stale plugin-a response arrives after plugin-b search started; must be ignored.
    await act(async () => {
      resolveSearchA({
        pluginId: "plugin-a",
        candidates: [{ id: "cand-a", title: "旧插件A字幕", language: "zh-CN", format: "srt" }],
      });
      await Promise.resolve();
    });
    expect(container.textContent).not.toContain("旧插件A字幕");

    await act(async () => {
      resolveSearchB({
        pluginId: "plugin-b",
        candidates: [{ id: "cand-b", title: "新插件B字幕", language: "zh-CN", format: "srt" }],
      });
      await Promise.resolve();
    });
    expect(container.textContent).toContain("新插件B字幕");

    // Start download and verify backdrop, close button, and Escape are all blocked while in flight.
    const downloadButton = [...container.querySelectorAll<HTMLButtonElement>("button")]
      .find((button) => button.textContent?.includes("下载并保存"));
    await act(async () => downloadButton?.click());
    expect(downloadSpy).toHaveBeenCalledWith("item-1", expect.objectContaining({ pluginId: "plugin-b", candidateId: "cand-b" }));

    const closeButton = container.querySelector<HTMLButtonElement>(".lux-media-editor-close");
    expect(closeButton?.disabled).toBe(true);
    await act(async () => {
      closeButton?.click();
      container.querySelector<HTMLElement>(".lux-media-editor-backdrop")?.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onClose).not.toHaveBeenCalled();

    await act(async () => {
      resolveDownload({
        pluginId: "plugin-b",
        itemId: "item-1",
        sourceId: "source-1",
        streamIndex: 2,
        language: "zh-CN",
        format: "srt",
        bytes: 42,
        title: "新插件B字幕",
        isDefault: false,
        isForced: false,
      });
      await Promise.resolve();
    });
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("blocks closing MediaMetadataEditor and MediaImageEditor while a save or image selection mutation is pending", async () => {
    vi.spyOn(api, "itemMetadata").mockResolvedValue({
      title: "原标题",
      lockedFields: [],
    });
    let resolveMetaSave!: (value: { title: string; lockedFields: [] }) => void;
    vi.spyOn(api, "updateItemMetadata").mockImplementation(
      () => new Promise((resolve) => { resolveMetaSave = resolve; }),
    );
    const onCloseMeta = vi.fn();
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(<MediaMetadataEditor item={{ id: "item-1", title: "原标题" }} onClose={onCloseMeta} />);
    });
    await act(async () => await Promise.resolve());

    await act(async () => {
      container.querySelector<HTMLButtonElement>(".lux-metadata-editor-form button[type='submit']")?.click();
    });
    expect(container.querySelector<HTMLButtonElement>(".lux-media-editor-close")?.disabled).toBe(true);
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-media-editor-backdrop")?.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onCloseMeta).not.toHaveBeenCalled();

    await act(async () => {
      resolveMetaSave({ title: "原标题", lockedFields: [] });
      await Promise.resolve();
    });
    expect(onCloseMeta).toHaveBeenCalledOnce();

    // Now verify MediaImageEditor blocks closing while selectItemImage is pending.
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    vi.spyOn(api, "searchItemImages").mockResolvedValue({
      images: [{ id: "poster-1", imageType: "POSTER", imageIndex: 0, source: "TMDB", url: "https://image.tmdb.org/p.jpg" }],
    });
    let resolveSelectImage!: (value: { image: { id: string; itemId: string; imageType: string; imageIndex: number; source: string; url: string } }) => void;
    vi.spyOn(api, "selectItemImage").mockImplementation(
      () => new Promise((resolve) => { resolveSelectImage = resolve; }),
    );
    const onCloseImage = vi.fn();
    await act(async () => {
      root.render(<MediaImageEditor item={{ id: "item-1", title: "原标题" }} onClose={onCloseImage} />);
    });
    await act(async () => await Promise.resolve());
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-editor-toolbar .lux-button")?.click());
    await act(async () => container.querySelector<HTMLButtonElement>(".lux-image-result")?.click());

    expect(container.querySelector<HTMLButtonElement>(".lux-media-editor-close")?.disabled).toBe(true);
    await act(async () => {
      container.querySelector<HTMLElement>(".lux-media-editor-backdrop")?.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onCloseImage).not.toHaveBeenCalled();

    await act(async () => {
      resolveSelectImage({
        image: { id: "img-1", itemId: "item-1", imageType: "POSTER", imageIndex: 0, source: "TMDB", url: "/poster.jpg" },
      });
      await Promise.resolve();
    });
    await act(async () => {
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(onCloseImage).toHaveBeenCalledOnce();
  });

  it("aligns the subtitle editor loading indicator inside the dialog header actions", async () => {
    let resolveSave!: (value: { sourceId: string; streamIndex: number; title: string; language: string; isDefault: boolean; isForced: boolean }) => void;
    vi.spyOn(api, "updateItemSubtitle").mockImplementation(
      () => new Promise((resolve) => { resolveSave = resolve; }),
    );
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);

    await act(async () => {
      root.render(
        <MediaSubtitleEditor
          item={{
            id: "item-1",
            title: "字幕加载位置测试",
            mediaSources: [{
              id: "source-1",
              isDefault: true,
              streams: [{ index: 2, type: "SUBTITLE", language: "zho", title: "中文", isExternal: true }],
            }],
          }}
          onClose={() => undefined}
        />,
      );
    });
    await act(async () => await Promise.resolve());

    await act(async () => {
      container.querySelector<HTMLFormElement>("#subtitle-editor-form")?.requestSubmit();
    });

    const headerSpinner = container.querySelector(".lux-media-editor-header .lux-subtitle-editor-header-actions .lux-subtitle-editor-busy .lux-spin");
    expect(headerSpinner).not.toBeNull();
    expect(container.querySelector(".lux-subtitle-editor > .lux-spin")).toBeNull();

    await act(async () => {
      resolveSave({ sourceId: "source-1", streamIndex: 2, title: "中文", language: "zho", isDefault: false, isForced: false });
      await Promise.resolve();
    });
  });
});
