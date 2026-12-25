// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider, notifyManager } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { MediaDetailPage } from "../src/features/detail/MediaDetailPage";
import { CollectionDetailPage } from "../src/features/detail/CollectionDetailPage";
import { PersonDetailPage } from "../src/features/detail/PersonDetailPage";
import { api } from "../src/lib/api/client";
import { posterUrlWithFallback } from "../src/lib/media/display";
import {
  clearPosterTintCache,
  rememberPosterTint,
  resolvePosterTintPalette,
  rgbToHex,
  type LuxRgb,
} from "../src/lib/media/poster-tint";
import type { MediaItem } from "../src/lib/api/types";
import { mockPlaybackBootstrap } from "./player-test-helpers";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

describe("MediaDetailPage Poster Tint Bleed", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    clearPosterTintCache();
    document.documentElement.removeAttribute("data-lux-theme");
    notifyManager.setScheduler(queueMicrotask);
    mockPlaybackBootstrap();
    vi.spyOn(api, "itemImages").mockResolvedValue({ images: [] });
    vi.spyOn(api, "playback").mockResolvedValue({});
    vi.spyOn(api, "children").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 100 });
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    document.documentElement.removeAttribute("data-lux-theme");
    clearPosterTintCache();
    vi.restoreAllMocks();
    notifyManager.setScheduler((callback) => setTimeout(callback, 0));
  });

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
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    return rendered;
  }

  it("applies poster tint CSS variables in dark mode and switches palette dynamically in light mode", async () => {
    const item: MediaItem = {
      id: "movie-tint-1",
      title: "落日漂流",
      itemType: "MOVIE",
      imageTags: { poster: "p1", fanart: "f1" },
      mediaSources: [{ id: "source-1", isDefault: true, container: "mkv" }],
    };
    const posterUrl = posterUrlWithFallback(item)!;
    const sampledTint: LuxRgb = { r: 214, g: 132, b: 64 };
    rememberPosterTint(posterUrl, sampledTint);

    const rendered = await renderDetail(item);

    const page = rendered.querySelector<HTMLElement>(".lux-detail-page");
    expect(page).not.toBeNull();
    expect(page?.querySelector(".lux-detail-tint-bg")).not.toBeNull();

    const expectedDark = resolvePosterTintPalette(sampledTint, "dark");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedDark.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedDark.bottom));
    expect(page?.style.getPropertyValue("--lux-hero-tint-glow")).toBe(rgbToHex(expectedDark.glow));

    await act(async () => {
      document.documentElement.dataset.luxTheme = "light";
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const expectedLight = resolvePosterTintPalette(sampledTint, "light");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedLight.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedLight.bottom));
    expect(page?.style.getPropertyValue("--lux-hero-tint-glow")).toBe(rgbToHex(expectedLight.glow));
  });

  it("falls back cleanly to default theme palette when poster tint is absent", async () => {
    const rendered = await renderDetail({
      id: "movie-no-art",
      title: "无封面影片",
      itemType: "MOVIE",
      mediaSources: [{ id: "source-1", isDefault: true, container: "mkv" }],
    });

    const page = rendered.querySelector<HTMLElement>(".lux-detail-page");
    const expectedDark = resolvePosterTintPalette(undefined, "dark");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedDark.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedDark.bottom));
  });

  it("applies Poster Tint Bleed to CollectionDetailPage in dark and light modes", async () => {
    const collectionItem: MediaItem = {
      id: "collection-tint-1",
      title: "星际穿越合集",
      itemType: "BOX_SET",
      imageTags: { poster: "cp1", fanart: "cf1" },
      memberCount: 2,
      playedMemberCount: 1,
    };
    const posterUrl = posterUrlWithFallback(collectionItem)!;
    const sampledTint: LuxRgb = { r: 78, g: 132, b: 196 };
    rememberPosterTint(posterUrl, sampledTint);
    vi.spyOn(api, "collection").mockResolvedValue({
      collection: collectionItem,
      members: [],
    });

    if (root) act(() => root?.unmount());
    container?.remove();
    const rendered = document.createElement("div");
    container = rendered;
    document.body.append(rendered);
    root = createRoot(rendered);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/collections/collection-tint-1"]}>
            <Routes>
              <Route path="collections/:collectionId" element={<CollectionDetailPage />} />
            </Routes>
          </MemoryRouter>
        </QueryClientProvider>,
      );
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const page = rendered.querySelector<HTMLElement>(".lux-collection-detail");
    expect(page).not.toBeNull();
    expect(page?.querySelector(".lux-detail-tint-bg")).not.toBeNull();

    const expectedDark = resolvePosterTintPalette(sampledTint, "dark");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedDark.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedDark.bottom));

    await act(async () => {
      document.documentElement.dataset.luxTheme = "light";
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const expectedLight = resolvePosterTintPalette(sampledTint, "light");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedLight.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedLight.bottom));
  });

  it("applies Portrait Tint Bleed to PersonDetailPage in dark and light modes", async () => {
    const portraitUrl = "/api/v1/people/person-tint-1/image";
    const person = {
      id: "person-tint-1",
      name: "丹尼斯·维伦纽瓦",
      imageUrl: portraitUrl,
    };
    const sampledTint: LuxRgb = { r: 168, g: 98, b: 72 };
    rememberPosterTint(portraitUrl, sampledTint);
    vi.spyOn(api, "person").mockResolvedValue(person as never);
    vi.spyOn(api, "personItems").mockResolvedValue({ items: [], total: 0, page: 1, pageSize: 40 });

    if (root) act(() => root?.unmount());
    container?.remove();
    const rendered = document.createElement("div");
    container = rendered;
    document.body.append(rendered);
    root = createRoot(rendered);
    const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });

    await act(async () => {
      root?.render(
        <QueryClientProvider client={queryClient}>
          <MemoryRouter initialEntries={["/people/person-tint-1"]}>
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

    const page = rendered.querySelector<HTMLElement>(".lux-person-detail-page");
    expect(page).not.toBeNull();
    const expectedDark = resolvePosterTintPalette(sampledTint, "dark");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedDark.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedDark.bottom));

    await act(async () => {
      document.documentElement.dataset.luxTheme = "light";
      await new Promise((resolve) => setTimeout(resolve, 0));
    });

    const expectedLight = resolvePosterTintPalette(sampledTint, "light");
    expect(page?.style.getPropertyValue("--lux-hero-tint-top")).toBe(rgbToHex(expectedLight.top));
    expect(page?.style.getPropertyValue("--lux-hero-tint-bottom")).toBe(rgbToHex(expectedLight.bottom));
  });
});
