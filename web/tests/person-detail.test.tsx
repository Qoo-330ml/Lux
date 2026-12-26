// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Link, MemoryRouter, Route, Routes } from "react-router-dom";
import { MediaCast } from "../src/features/detail/MediaCast";
import { PersonDetailPage } from "../src/features/detail/PersonDetailPage";
import { api } from "../src/lib/api/client";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("person detail", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    container = document.createElement("div");
    document.body.append(container);
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    vi.restoreAllMocks();
  });

  it("makes every actor card link to the person page", () => {
    root = createRoot(container!);
    act(() => {
      root?.render(
        <MemoryRouter>
          <MediaCast actors={[{ id: "person-1", name: "演员甲", character: "角色甲" }]} />
        </MemoryRouter>,
      );
    });

    expect(container?.querySelector<HTMLAnchorElement>(".lux-media-cast-card a")?.getAttribute("href"))
      .toBe("/people/person-1");
    expect(container?.querySelector(".lux-media-cast-card a")?.textContent).toContain("演员甲");
  });

  it("loads and displays person photo, biography and role", async () => {
    vi.spyOn(api, "person").mockResolvedValue({
      id: "person-1",
      name: "演员甲",
      character: "角色甲",
      imageUrl: "/api/v1/people/tmdb/person-1/image",
      biography: "演员甲的生平介绍",
      birthday: "1970-01-01",
      knownForDepartment: "Acting",
      placeOfBirth: "测试城市",
      providerIds: { Imdb: "nm1234567", Tmdb: "123456" },
      genres: ["Drama"],
      tags: ["MDC"],
      productionLocations: ["日本"],
      premiereDate: "2000-01-02",
      productionYear: 2000,
      taglines: ["MDC 标语"],
    });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-1"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container?.querySelector("h1")?.textContent).toBe("演员甲");
    expect(container?.textContent).toContain("角色甲");
    expect(container?.textContent).toContain("演员甲的生平介绍");
    expect(container?.querySelector<HTMLImageElement>(".lux-person-detail-photo")?.src)
      .toContain("/api/v1/people/tmdb/person-1/image");
    expect(container?.textContent).toContain("1970-01-01");
    expect(container?.textContent).toContain("测试城市");
    expect(container?.textContent).toContain("Drama");
    expect(container?.textContent).toContain("MDC");
    expect(container?.textContent).toContain("日本");
    expect(container?.textContent).toContain("2000-01-02");
    expect(container?.textContent).toContain("MDC 标语");
    expect(container?.textContent).toContain("nm1234567");
  });

  it("renders escaped line breaks in a biography as actual line breaks", async () => {
    vi.spyOn(api, "person").mockResolvedValue({
      id: "person-2",
      name: "演员乙",
      biography: "第一行<br>第二行<br/>第三行",
    });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-2"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const biography = container?.querySelector(".lux-person-overview p");
    expect(biography?.querySelectorAll("br")).toHaveLength(2);
    expect(biography?.textContent).toBe("第一行第二行第三行");
    expect(biography?.textContent).not.toContain("<br>");
  });

  it("toggles the current user's actor favorite", async () => {
    vi.spyOn(api, "person").mockResolvedValue({ id: "person-favorite", name: "演员丁", isFavorite: false });
    const setPersonFavorite = vi.spyOn(api, "setPersonFavorite").mockResolvedValue(undefined);
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-favorite"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const favorite = container?.querySelector<HTMLButtonElement>("[aria-label='收藏演员']");
    expect(favorite?.getAttribute("aria-pressed")).toBe("false");
    await act(async () => favorite?.click());
    expect(setPersonFavorite).toHaveBeenCalledWith("person-favorite", true);
    expect(container?.querySelector<HTMLButtonElement>("[aria-label='取消收藏演员']")?.getAttribute("aria-pressed")).toBe("true");
  });

  it("lets a server manager edit and save person metadata", async () => {
    vi.spyOn(api, "person").mockResolvedValue({ id: "person-3", name: "演员丙", biography: "旧简介" });
    const updatePerson = vi.spyOn(api, "updatePerson").mockResolvedValue({
      id: "person-3",
      name: "演员丙（编辑）",
      biography: "新简介",
    });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-3"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage user={{ id: "admin", canManageServer: true }} />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='编辑人物资料']")?.click();
    });
    const nameInput = container?.querySelector<HTMLInputElement>("#person-name");
    expect(nameInput).not.toBeNull();
    await act(async () => {
      if (nameInput) {
        const valueSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
        valueSetter?.call(nameInput, "演员丙（编辑）");
        nameInput.dispatchEvent(new Event("input", { bubbles: true }));
        nameInput.dispatchEvent(new Event("change", { bubbles: true }));
      }
      container?.querySelector<HTMLButtonElement>("[aria-label='保存人物资料']")?.click();
    });
    expect(updatePerson).toHaveBeenCalledWith("person-3", expect.objectContaining({ name: "演员丙（编辑）" }));
  });

  it("defaults to a continuous poster grid with year/rating sorting, supports switching to a year timeline, deduplicates dossier triggers, and expands biography", async () => {
    const longBio = "田曦薇，1997年10月14日出生于重庆市，毕业于上海戏剧学院，中国内地女演员。".repeat(4);
    vi.spyOn(api, "person").mockResolvedValue({
      id: "person-timeline",
      name: "田曦薇",
      biography: longBio,
      birthday: "1997-10-14",
      placeOfBirth: "重庆市",
      knownForDepartment: "Acting",
      providerIds: { Tmdb: "2457819" },
      tags: ["古装"],
    });
    vi.spyOn(api, "personItems").mockResolvedValue({
      items: [
        { id: "s-2022", title: "卿卿日常", itemType: "SERIES", productionYear: 2022, rating: 8.2, episodeCount: 40 },
        { id: "s-2026", title: "嫁金钗", itemType: "SERIES", productionYear: 2026, rating: 9.0 },
        { id: "m-2026", title: "低智商犯罪", itemType: "MOVIE", premiereDate: "2026-05-01", rating: 8.0 },
        { id: "m-unknown", title: "未定档作品", itemType: "MOVIE", rating: 9.5 },
      ],
      total: 4,
      page: 1,
      pageSize: 24,
    });
    const showModalMock = vi.fn(function (this: HTMLDialogElement) {
      this.setAttribute("open", "");
    });
    const closeMock = vi.fn(function (this: HTMLDialogElement) {
      this.removeAttribute("open");
    });
    HTMLDialogElement.prototype.showModal = showModalMock;
    HTMLDialogElement.prototype.close = closeMock;

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-timeline"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    // Defaults to continuous poster grid sorted by release year descending.
    expect(container?.querySelector(".lux-person-timeline")).toBeNull();
    expect(container?.querySelector<HTMLButtonElement>("[data-works-view='grid']")?.getAttribute("aria-pressed")).toBe("true");
    const defaultGridTitles = Array.from(container?.querySelectorAll(".lux-person-works-grid .lux-media-copy strong") ?? []).map((el) => el.textContent);
    expect(defaultGridTitles).toEqual(["嫁金钗", "低智商犯罪", "卿卿日常", "未定档作品"]);

    // Supports sorting by rating in poster grid view.
    const ratingSortBtn = container?.querySelector<HTMLButtonElement>("[data-works-sort='rating']");
    expect(ratingSortBtn).not.toBeNull();
    await act(async () => ratingSortBtn?.click());
    const ratingGridTitles = Array.from(container?.querySelectorAll(".lux-person-works-grid .lux-media-copy strong") ?? []).map((el) => el.textContent);
    expect(ratingGridTitles).toEqual(["未定档作品", "嫁金钗", "卿卿日常", "低智商犯罪"]);

    // Switches to descending year timeline on demand.
    const timelineBtn = container?.querySelector<HTMLButtonElement>("[data-works-view='timeline']");
    expect(timelineBtn).not.toBeNull();
    await act(async () => timelineBtn?.click());
    expect(timelineBtn?.getAttribute("aria-pressed")).toBe("true");
    const yearHeadings = Array.from(container?.querySelectorAll(".lux-person-timeline-year-title") ?? []).map((el) => el.textContent);
    expect(yearHeadings).toEqual(["2026年", "2022年", "年份未知"]);

    const summary = container?.querySelector(".lux-person-summary")?.textContent ?? "";
    expect(summary).toContain("2022年–2026年");
    expect(summary).toContain("4 部");

    const bioParagraph = container?.querySelector(".lux-person-overview p");
    expect(bioParagraph?.classList.contains("is-clamped")).toBe(true);
    const bioToggle = container?.querySelector<HTMLButtonElement>(".lux-person-bio-toggle");
    expect(bioToggle?.getAttribute("aria-expanded")).toBe("false");
    expect(container?.querySelectorAll(".lux-person-bio-toggle")).toHaveLength(1);
    await act(async () => bioToggle?.click());
    expect(bioToggle?.getAttribute("aria-expanded")).toBe("true");
    expect(bioParagraph?.classList.contains("is-clamped")).toBe(false);

    const seriesFilter = container?.querySelector<HTMLButtonElement>("[data-works-filter='SERIES']");
    expect(seriesFilter).not.toBeNull();
    await act(async () => seriesFilter?.click());
    expect(seriesFilter?.getAttribute("aria-pressed")).toBe("true");
    const filteredYears = Array.from(container?.querySelectorAll(".lux-person-timeline-year-title") ?? []).map((el) => el.textContent);
    expect(filteredYears).toEqual(["2026年", "2022年"]);
    expect(container?.textContent).not.toContain("低智商犯罪");

    const allFilter = container?.querySelector<HTMLButtonElement>("[data-works-filter='all']");
    await act(async () => allFilter?.click());
    expect(container?.textContent).toContain("低智商犯罪");

    const dossierBtn = container?.querySelector<HTMLButtonElement>("[data-open-dossier]");
    expect(dossierBtn).not.toBeNull();
    await act(async () => dossierBtn?.click());
    expect(showModalMock).toHaveBeenCalledTimes(1);
    expect(container?.querySelector("dialog.lux-person-dossier-dialog")?.hasAttribute("open")).toBe(true);
  });

  it("renders a person detail skeleton while loading and starts fetching works in parallel", async () => {
    vi.spyOn(api, "person").mockReturnValue(new Promise(() => {}));
    const personItems = vi.spyOn(api, "personItems").mockReturnValue(new Promise(() => {}));
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-loading"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });

    expect(container?.querySelector(".lux-person-skeleton[aria-busy='true']")).not.toBeNull();
    expect(personItems).toHaveBeenCalledWith("person-loading", 1);
  });

  it("preserves favorite state when saving edits and resets edit mode when personId changes", async () => {
    vi.spyOn(api, "person").mockImplementation(async (id) => ({
      id,
      name: id === "person-a" ? "演员甲" : "演员乙",
      biography: "简介",
      isFavorite: id === "person-a",
    }));
    vi.spyOn(api, "personItems").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 24 });
    vi.spyOn(api, "updatePerson").mockResolvedValue({
      id: "person-a",
      name: "演员甲（已改）",
      biography: "简介",
    });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const invalidateSpy = vi.spyOn(queryClient, "invalidateQueries");

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-a"]}>
            <Link data-switch-person="" to="/people/person-b">切换人物</Link>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage user={{ id: "admin", canManageServer: true }} />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='编辑人物资料']")?.click();
    });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='保存人物资料']")?.click();
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(container?.querySelector<HTMLButtonElement>("[aria-label='取消收藏演员']")?.getAttribute("aria-pressed")).toBe("true");
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: ["people-search"] });
    expect(invalidateSpy).toHaveBeenCalledWith({ queryKey: ["item"] });

    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='编辑人物资料']")?.click();
    });
    expect(container?.querySelector("#person-name")).not.toBeNull();

    await act(async () => {
      container?.querySelector<HTMLAnchorElement>("[data-switch-person]")?.click();
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    expect(container?.querySelector("#person-name")).toBeNull();
    expect(container?.querySelector("h1")?.textContent).toBe("演员乙");
  });

  it("keeps the name input inside the editor form and validates malformed providerIds and out-of-range years", async () => {
    vi.spyOn(api, "person").mockResolvedValue({
      id: "person-validate",
      name: "演员戊",
      providerIds: { Tmdb: "42" },
    });
    vi.spyOn(api, "personItems").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 24 });
    const updatePerson = vi.spyOn(api, "updatePerson").mockResolvedValue({ id: "person-validate", name: "演员戊" });
    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-validate"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage user={{ id: "admin", canManageServer: true }} />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='编辑人物资料']")?.click();
    });

    const form = container?.querySelector<HTMLFormElement>("#person-editor");
    const nameInput = container?.querySelector<HTMLInputElement>("#person-name");
    expect(form).not.toBeNull();
    expect(nameInput?.closest("form")).toBe(form);

    // Out-of-range / i32-overflow year must be rejected.
    const yearInput = container?.querySelector<HTMLInputElement>("#person-productionYear");
    const inputSetter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
    const textareaSetter = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set;
    await act(async () => {
      if (yearInput) {
        inputSetter?.call(yearInput, "9999999999");
        yearInput.dispatchEvent(new Event("input", { bubbles: true }));
        yearInput.dispatchEvent(new Event("change", { bubbles: true }));
      }
      form?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    expect(updatePerson).not.toHaveBeenCalled();
    expect(container?.querySelector("[role='alert']")?.textContent).toContain("1800 到 2200 之间的整数");

    // Valid year + malformed providerIds line must surface validation error instead of silently dropping it.
    const providerIdsInput = container?.querySelector<HTMLTextAreaElement>("#person-providerIds");
    await act(async () => {
      if (yearInput) {
        inputSetter?.call(yearInput, "1995");
        yearInput.dispatchEvent(new Event("input", { bubbles: true }));
        yearInput.dispatchEvent(new Event("change", { bubbles: true }));
      }
      if (providerIdsInput) {
        textareaSetter?.call(providerIdsInput, "Tmdb=42\ninvalid-line-without-equals");
        providerIdsInput.dispatchEvent(new Event("input", { bubbles: true }));
        providerIdsInput.dispatchEvent(new Event("change", { bubbles: true }));
      }
      form?.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    expect(updatePerson).not.toHaveBeenCalled();
    expect(container?.querySelector("[role='alert']")?.textContent).toContain("外部 ID 格式无效");
    expect(container?.querySelector("[role='alert']")?.textContent).toContain("invalid-line-without-equals");
  });

  it("ignores stale favorite and save rejections after navigating to another person", async () => {
    vi.spyOn(api, "person").mockImplementation(async (id) => ({
      id,
      name: id === "person-a" ? "演员甲" : "演员乙",
      isFavorite: false,
    }));
    vi.spyOn(api, "personItems").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 24 });
    let rejectFavoriteA!: (reason: Error) => void;
    vi.spyOn(api, "setPersonFavorite").mockImplementationOnce(
      () => new Promise((_resolve, reject) => { rejectFavoriteA = reject; }),
    );
    let resolveUpdateA!: (value: { id: string; name: string }) => void;
    vi.spyOn(api, "updatePerson").mockImplementationOnce(
      () => new Promise((resolve) => { resolveUpdateA = resolve; }),
    );

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-a"]}>
            <Link data-switch-person="" to="/people/person-b">切换人物</Link>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage user={{ id: "admin", canManageServer: true }} />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    // Trigger favorite and save on person-a, then immediately switch to person-b and open editor on person-b.
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='收藏演员']")?.click();
    });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='编辑人物资料']")?.click();
    });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='保存人物资料']")?.click();
    });
    await act(async () => {
      container?.querySelector<HTMLAnchorElement>("[data-switch-person]")?.click();
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    await act(async () => {
      container?.querySelector<HTMLButtonElement>("[aria-label='编辑人物资料']")?.click();
    });

    // Now person-a's async requests settle: neither should corrupt person-b's error or edit state.
    await act(async () => {
      rejectFavoriteA(new Error("person-a 收藏失败"));
      resolveUpdateA({ id: "person-a", name: "演员甲（新）" });
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    expect(container?.querySelector("[role='alert']")).toBeNull();
    expect(container?.querySelector("#person-name")).not.toBeNull();
    expect(container?.querySelector<HTMLInputElement>("#person-name")?.value).toBe("演员乙");
  });

  it("renders load-more errors inline beside the retry button and preserves modal scroll containment on the dossier dialog", async () => {
    vi.spyOn(api, "person").mockResolvedValue({
      id: "person-more",
      name: "多页演员",
      biography: "简介",
    });
    vi.spyOn(api, "personItems")
      .mockResolvedValueOnce({
        items: [{ id: "m-1", title: "第一页电影", itemType: "MOVIE" }],
        total: 2,
        page: 1,
        pageSize: 1,
      })
      .mockRejectedValueOnce(new Error("加载下一页超时"))
      .mockResolvedValueOnce({
        items: [{ id: "m-2", title: "第二页电影", itemType: "MOVIE" }],
        total: 2,
        page: 2,
        pageSize: 1,
      });

    root = createRoot(container!);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-more"]}>
            <Routes>
              <Route path="people/:personId" element={<PersonDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const loadMoreBtn = () => container?.querySelector<HTMLButtonElement>(".lux-person-works-actions button");
    expect(loadMoreBtn()?.textContent).toBe("加载更多");

    await act(async () => loadMoreBtn()?.click());
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

    const actionsArea = container?.querySelector(".lux-person-works-actions");
    const alerts = container?.querySelectorAll("[role='alert']") ?? [];
    expect(alerts).toHaveLength(1);
    expect(actionsArea?.contains(alerts[0])).toBe(true);
    expect(alerts[0]?.textContent).toContain("加载下一页超时");
    expect(loadMoreBtn()?.textContent).toBe("重试加载");

    await act(async () => loadMoreBtn()?.click());
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
    expect(container?.textContent).toContain("第二页电影");
    expect(container?.querySelector("[role='alert']")).toBeNull();

    const detailCss = readFileSync(resolve(process.cwd(), "src/features/detail/detail.css"), "utf8");
    expect(detailCss).toMatch(/dialog\.lux-person-dossier-dialog:modal\s*\{[^}]*overscroll-behavior:\s*contain/);
    expect(detailCss).toMatch(/dialog\.lux-person-dossier-dialog::backdrop\s*\{[^}]*overflow:\s*hidden[^}]*overscroll-behavior:\s*contain/);
  });
});
