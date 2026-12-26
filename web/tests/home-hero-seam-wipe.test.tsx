// @vitest-environment jsdom

import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter, Route, Routes } from "react-router-dom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { MediaItem } from "../src/lib/api/types";
import { HeroCarousel } from "../src/features/home/HeroCarousel";
import {
  clampSeamProgress,
  seamIncomingClipPath,
  seamLinePositionPercent,
  shouldCommitSeamSwipe,
  shouldLockHorizontalDrag,
} from "../src/features/home/hero-seam-wipe";
import {
  clearPosterTintCache,
  rememberPosterTint,
  type HeroTintBlend,
  type LuxRgb,
} from "../src/features/home/hero-tint";

(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const slides: MediaItem[] = [
  {
    id: "movie-1",
    title: "沙丘",
    itemType: "MOVIE",
    productionYear: 2021,
    rating: 8.2,
    overview: "厄拉科斯星球的史诗序幕。",
    imageTags: { fanart: "f1", poster: "p1" },
  },
  {
    id: "movie-2",
    title: "银翼杀手 2049",
    itemType: "MOVIE",
    productionYear: 2017,
    rating: 8.0,
    overview: "赛博朋克废土中的记忆追寻。",
    imageTags: { fanart: "f2", poster: "p2" },
  },
  {
    id: "movie-3",
    title: "降临",
    itemType: "MOVIE",
    productionYear: 2016,
    rating: 7.9,
    overview: "跨越时间维度的语言解码。",
    imageTags: { fanart: "f3", poster: "p3" },
  },
];

function dispatchPointer(
  target: Element,
  type: "pointerdown" | "pointermove" | "pointerup" | "pointercancel" | "lostpointercapture",
  coords: { clientX: number; clientY?: number; pointerId?: number; pointerType?: string; button?: number; buttons?: number },
) {
  const EventCtor = typeof PointerEvent !== "undefined" ? PointerEvent : MouseEvent;
  const event = new EventCtor(type, {
    bubbles: true,
    cancelable: true,
    clientX: coords.clientX,
    clientY: coords.clientY ?? 200,
    button: coords.button ?? 0,
    buttons: coords.buttons ?? (type === "pointerup" || type === "pointercancel" || type === "lostpointercapture" ? 0 : 1),
  });
  Object.defineProperty(event, "pointerId", { configurable: true, value: coords.pointerId ?? 1 });
  Object.defineProperty(event, "pointerType", { configurable: true, value: coords.pointerType ?? "touch" });
  target.dispatchEvent(event);
}

describe("hero-seam-wipe geometry", () => {
  it("distinguishes horizontal swipes from vertical page scrolling", () => {
    expect(shouldLockHorizontalDrag(4, 2)).toBe("undecided");
    expect(shouldLockHorizontalDrag(-24, 6)).toBe("horizontal");
    expect(shouldLockHorizontalDrag(8, -28)).toBe("vertical");
  });

  it("computes HorizontalSeamClip clip-path and seam line positions for both directions", () => {
    expect(clampSeamProgress(200, 800)).toBeCloseTo(0.25, 5);
    expect(seamIncomingClipPath("next", 0.25)).toBe("inset(0 0 0 75.00%)");
    expect(seamLinePositionPercent("next", 0.25)).toBeCloseTo(75, 5);

    expect(seamIncomingClipPath("prev", 0.25)).toBe("inset(0 75.00% 0 0)");
    expect(seamLinePositionPercent("prev", 0.25)).toBeCloseTo(25, 5);
  });

  it("commits swipes beyond distance threshold or fast flick velocity", () => {
    expect(shouldCommitSeamSwipe(-50, 1000)).toBe(true);
    expect(shouldCommitSeamSwipe(-20, 1000, 0.1)).toBe(false);
    expect(shouldCommitSeamSwipe(-24, 1000, -0.6)).toBe(true);
  });
});

describe("HeroCarousel seam-wipe interaction", () => {
  let container: HTMLDivElement | undefined;
  let root: Root | undefined;

  beforeEach(() => {
    clearPosterTintCache();
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(() => ({
      width: 1000,
      height: 560,
      x: 0,
      y: 0,
      top: 0,
      left: 0,
      right: 1000,
      bottom: 560,
      toJSON: () => ({}),
    }));
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(() => {
    if (root) act(() => root?.unmount());
    container?.remove();
    root = undefined;
    container = undefined;
    clearPosterTintCache();
    vi.restoreAllMocks();
  });

  it("renders a live clip-path seam wipe, interpolates tint during drag, and commits on release", () => {
    const tint1: LuxRgb = { r: 0.9, g: 0.2, b: 0.1 };
    const tint2: LuxRgb = { r: 0.1, g: 0.6, b: 0.9 };
    rememberPosterTint("/api/v1/items/movie-1/images/fanart?tag=f1", tint1);
    rememberPosterTint("/api/v1/items/movie-2/images/fanart?tag=f2", tint2);

    const onTintChange = vi.fn<(tint: LuxRgb | undefined) => void>();
    const onTintBlendChange = vi.fn<(blend: HeroTintBlend | undefined) => void>();

    act(() => {
      root?.render(
        <MemoryRouter>
          <HeroCarousel
            items={slides}
            isLoading={false}
            showEmptyState={false}
            onTintChange={onTintChange}
            onTintBlendChange={onTintBlendChange}
          />
        </MemoryRouter>,
      );
    });

    const hero = container!.querySelector<HTMLElement>(".lux-hero")!;
    expect(hero).toBeTruthy();

    act(() => {
      dispatchPointer(hero, "pointerdown", { clientX: 600, clientY: 220 });
      dispatchPointer(hero, "pointermove", { clientX: 350, clientY: 224 });
    });

    expect(hero.classList.contains("is-dragging")).toBe(true);
    const incoming = hero.querySelector<HTMLImageElement>(".lux-hero-backdrop-incoming");
    expect(incoming?.getAttribute("src")).toBe("/api/v1/items/movie-2/images/fanart?tag=f2");
    expect(incoming?.style.clipPath).toBe("inset(0 0 0 75.00%)");
    expect(parseFloat(hero.querySelector<HTMLElement>(".lux-hero-seam-divider")?.style.left ?? "")).toBeCloseTo(75, 2);

    // Live tint blend reported with progress 0.25 and dragging=true
    const latestBlend = onTintBlendChange.mock.calls.at(-1)?.[0];
    expect(latestBlend).toEqual({
      from: tint1,
      to: tint2,
      progress: 0.25,
      dragging: true,
    });
    const latestTint = onTintChange.mock.calls.at(-1)?.[0];
    expect(latestTint?.r).toBeCloseTo(0.7, 3);
    expect(latestTint?.b).toBeCloseTo(0.3, 3);

    act(() => {
      dispatchPointer(hero, "pointerup", { clientX: 350, clientY: 224 });
    });

    expect(hero.classList.contains("is-dragging")).toBe(false);
    expect(hero.querySelector(".lux-hero-backdrop-incoming")).toBeNull();
    expect(hero.querySelector(".lux-hero-backdrop-previous")?.getAttribute("src"))
      .toBe("/api/v1/items/movie-1/images/fanart?tag=f1");
    expect(hero.querySelector(".lux-hero-backdrop-seam--next")).toBeTruthy();
    expect(hero.querySelector(".lux-hero-title")?.textContent).toContain("银翼杀手 2049");

    // Card click immediately after drag is suppressed so dragging never navigates accidentally
    const link = hero.querySelector<HTMLAnchorElement>(".lux-hero-card-link")!;
    const clickEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    act(() => {
      link.dispatchEvent(clickEvent);
    });
    expect(clickEvent.defaultPrevented).toBe(true);
  });

  it("snaps back to the current slide when released below threshold and ignores vertical scroll gestures", () => {
    const onTintChange = vi.fn();
    act(() => {
      root?.render(
        <MemoryRouter>
          <HeroCarousel items={slides} isLoading={false} showEmptyState={false} onTintChange={onTintChange} />
        </MemoryRouter>,
      );
    });

    const hero = container!.querySelector<HTMLElement>(".lux-hero")!;

    // Vertical gesture must not enter dragging mode
    act(() => {
      dispatchPointer(hero, "pointerdown", { clientX: 400, clientY: 200 });
      dispatchPointer(hero, "pointermove", { clientX: 405, clientY: 280 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(false);
    expect(hero.querySelector(".lux-hero-backdrop-incoming")).toBeNull();
    act(() => {
      dispatchPointer(hero, "pointerup", { clientX: 405, clientY: 280 });
    });

    // Small horizontal nudge below threshold enters drag mode and snaps back to slide 1
    act(() => {
      dispatchPointer(hero, "pointerdown", { clientX: 400, clientY: 200 });
      dispatchPointer(hero, "pointermove", { clientX: 384, clientY: 202 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(true);
    act(() => {
      dispatchPointer(hero, "pointerup", { clientX: 384, clientY: 202 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(false);
    expect(hero.querySelector(".lux-hero-title")?.textContent).toContain("沙丘");
  });

  it("supports keyboard ArrowRight and ArrowLeft seam-wipe navigation", () => {
    const onTintChange = vi.fn();
    act(() => {
      root?.render(
        <MemoryRouter>
          <HeroCarousel items={slides} isLoading={false} showEmptyState={false} onTintChange={onTintChange} />
        </MemoryRouter>,
      );
    });

    const hero = container!.querySelector<HTMLElement>(".lux-hero")!;

    act(() => {
      hero.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }));
    });
    expect(hero.querySelector(".lux-hero-title")?.textContent).toContain("银翼杀手 2049");
    expect(hero.querySelector(".lux-hero-backdrop-seam--next")).toBeTruthy();

    act(() => {
      hero.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft", bubbles: true, cancelable: true }));
    });
    expect(hero.querySelector(".lux-hero-title")?.textContent).toContain("沙丘");
    expect(hero.querySelector(".lux-hero-backdrop-seam--prev")).toBeTruthy();
  });

  it("does not replay backdrop fade-in after seam wipe finishes or copy entrance after a cancelled drag", () => {
    const onTintChange = vi.fn();
    act(() => {
      root?.render(
        <MemoryRouter>
          <HeroCarousel items={slides} isLoading={false} showEmptyState={false} onTintChange={onTintChange} />
        </MemoryRouter>,
      );
    });

    const hero = container!.querySelector<HTMLElement>(".lux-hero")!;

    act(() => {
      hero.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }));
    });
    const backdrop = hero.querySelector<HTMLImageElement>(".lux-hero-backdrop:not(.lux-hero-backdrop-previous)")!;
    expect(backdrop.classList.contains("lux-hero-backdrop-seam--next")).toBe(true);

    // Completing the seam wipe must settle on a plain backdrop instead of re-adding lux-hero-backdrop-animated.
    act(() => {
      backdrop.dispatchEvent(new Event("animationend", { bubbles: true }));
    });
    expect(hero.querySelector(".lux-hero-backdrop-previous")).toBeNull();
    expect(backdrop.classList.contains("lux-hero-backdrop-seam--next")).toBe(false);
    expect(backdrop.classList.contains("lux-hero-backdrop-animated")).toBe(false);

    // Dragging below threshold and snapping back on the same slide must not replay copy entrance.
    act(() => {
      dispatchPointer(hero, "pointerdown", { clientX: 500, clientY: 200 });
      dispatchPointer(hero, "pointermove", { clientX: 480, clientY: 202 });
    });
    expect(hero.querySelector(".lux-hero-copy")?.classList.contains("is-dragging")).toBe(true);
    act(() => {
      dispatchPointer(hero, "pointerup", { clientX: 480, clientY: 202 });
    });
    const settledCopy = hero.querySelector(".lux-hero-copy")!;
    expect(settledCopy.classList.contains("is-dragging")).toBe(false);
    expect(settledCopy.classList.contains("lux-hero-copy-animated")).toBe(false);

    // Advancing to a genuinely new slide still animates the new slide copy.
    act(() => {
      hero.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }));
    });
    expect(hero.querySelector(".lux-hero-title")?.textContent).toContain("降临");
    expect(hero.querySelector(".lux-hero-copy")?.classList.contains("lux-hero-copy-animated")).toBe(true);
  });

  it("exits mouse drag when button is released outside or capture is lost, and does not swallow later card clicks", async () => {
    const onTintChange = vi.fn();
    act(() => {
      root?.render(
        <MemoryRouter initialEntries={["/"]}>
          <Routes>
            <Route
              path="/"
              element={
                <HeroCarousel items={slides} isLoading={false} showEmptyState={false} onTintChange={onTintChange} />
              }
            />
            <Route path="/items/:itemId" element={<div data-testid="hero-detail">detail</div>} />
          </Routes>
        </MemoryRouter>,
      );
    });

    const hero = container!.querySelector<HTMLElement>(".lux-hero")!;

    // Losing pointer capture mid-drag cleans up dragging state cleanly.
    act(() => {
      dispatchPointer(hero, "pointerdown", { clientX: 600, clientY: 220, pointerId: 7, pointerType: "mouse", buttons: 1 });
      dispatchPointer(hero, "pointermove", { clientX: 530, clientY: 220, pointerId: 7, pointerType: "mouse", buttons: 1 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(true);
    act(() => {
      dispatchPointer(hero, "lostpointercapture", { clientX: 530, clientY: 220, pointerId: 7, pointerType: "mouse", buttons: 0 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(false);

    // Mouse button released outside the window reports buttons=0 on the next pointermove.
    act(() => {
      dispatchPointer(hero, "pointerdown", { clientX: 600, clientY: 220, pointerType: "mouse", buttons: 1 });
      dispatchPointer(hero, "pointermove", { clientX: 540, clientY: 220, pointerType: "mouse", buttons: 1 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(true);
    expect(hero.querySelector(".lux-hero-backdrop-incoming")).not.toBeNull();

    act(() => {
      dispatchPointer(hero, "pointermove", { clientX: 500, clientY: 220, pointerType: "mouse", buttons: 0 });
    });
    expect(hero.classList.contains("is-dragging")).toBe(false);
    expect(hero.querySelector(".lux-hero-backdrop-incoming")).toBeNull();

    // After the scheduled turn clears stale suppression, a real click on the hero card navigates normally.
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    const link = hero.querySelector<HTMLAnchorElement>(".lux-hero-card-link")!;
    act(() => {
      link.click();
    });
    expect(container!.querySelector('[data-testid="hero-detail"]')?.textContent).toBe("detail");
  });
});
