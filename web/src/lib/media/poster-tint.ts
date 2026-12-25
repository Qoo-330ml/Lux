import { useEffect, useState } from "react";

export type LuxColorScheme = "dark" | "light";

export interface LuxRgb {
  r: number;
  g: number;
  b: number;
}

export interface PosterTintPalette {
  top: LuxRgb;
  bottom: LuxRgb;
  glow: LuxRgb;
}

export interface PosterTintBlend {
  from: LuxRgb | undefined;
  to: LuxRgb | undefined;
  progress: number;
  dragging: boolean;
}

const DARK_BG: LuxRgb = { r: 5 / 255, g: 5 / 255, b: 6 / 255 };
const LIGHT_BG: LuxRgb = { r: 244 / 255, g: 243 / 255, b: 241 / 255 };
const SAMPLE_SIDE = 32;
const HUE_BUCKETS = 12;
const DARK_FLOOR = 0.06;
const BRIGHT_CEILING = 0.95;
const GLOW_BOOST = 1.7;
const MAX_TINT_CACHE_ENTRIES = 64;

const sampledTintCache = new Map<string, LuxRgb | null>();

/**
 * Extracts the most vivid dominant hue from an RGBA pixel buffer (12 hue buckets weighted by
 * saturation^2), falling back to the average mid-tone color for monochrome artwork.
 */
export function sampleVividTintFromPixels(pixels: Uint8ClampedArray): LuxRgb | undefined {
  const totalPixels = Math.floor(pixels.length / 4);
  if (totalPixels <= 0) return undefined;

  const weight = new Float64Array(HUE_BUCKETS);
  const sumR = new Float64Array(HUE_BUCKETS);
  const sumG = new Float64Array(HUE_BUCKETS);
  const sumB = new Float64Array(HUE_BUCKETS);

  let midR = 0;
  let midG = 0;
  let midB = 0;
  let midCount = 0;
  let allR = 0;
  let allG = 0;
  let allB = 0;

  for (let i = 0; i < totalPixels; i += 1) {
    const offset = i * 4;
    const r = pixels[offset] / 255;
    const g = pixels[offset + 1] / 255;
    const b = pixels[offset + 2] / 255;

    allR += r;
    allG += g;
    allB += b;

    const luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if (luma > DARK_FLOOR && luma < BRIGHT_CEILING) {
      midR += r;
      midG += g;
      midB += b;
      midCount += 1;
    }

    const high = Math.max(r, g, b);
    const low = Math.min(r, g, b);
    const delta = high - low;
    if (high <= 0.2 || delta <= 0.12) continue;

    const saturation = delta / high;
    let hue: number;
    if (high === r) {
      hue = ((g - b) / delta) % 6;
    } else if (high === g) {
      hue = (b - r) / delta + 2;
    } else {
      hue = (r - g) / delta + 4;
    }
    if (hue < 0) hue += 6;

    const bucket = Math.min(HUE_BUCKETS - 1, Math.floor((hue / 6) * HUE_BUCKETS));
    const w = saturation * saturation;
    weight[bucket] += w;
    sumR[bucket] += r * w;
    sumG[bucket] += g * w;
    sumB[bucket] += b * w;
  }

  let bestBucket = 0;
  for (let i = 1; i < HUE_BUCKETS; i += 1) {
    if (weight[i] > weight[bestBucket]) bestBucket = i;
  }

  if (weight[bestBucket] > 0.5) {
    const total = weight[bestBucket];
    return {
      r: sumR[bestBucket] / total,
      g: sumG[bestBucket] / total,
      b: sumB[bestBucket] / total,
    };
  }

  if (midCount > 0) {
    return { r: midR / midCount, g: midG / midCount, b: midB / midCount };
  }

  return { r: allR / totalPixels, g: allG / totalPixels, b: allB / totalPixels };
}

/**
 * Resolves the top/bottom/glow palette for the current theme from a sampled tint,
 * matching lux-client DetailTintPalette (Dark: 50%/22%, Light: 34%/15%, Glow: 1.7x).
 */
export function resolvePosterTintPalette(tint: LuxRgb | undefined, scheme: LuxColorScheme): PosterTintPalette {
  const background = scheme === "light" ? LIGHT_BG : DARK_BG;
  if (!tint) {
    return { top: background, bottom: background, glow: background };
  }

  const fitted = fitTintToScheme(tint, scheme);
  const topWeight = scheme === "light" ? 0.34 : 0.5;
  const bottomWeight = scheme === "light" ? 0.15 : 0.22;

  const top = mixRgb(fitted, background, topWeight);
  const bottom = mixRgb(fitted, background, bottomWeight);
  const glow = boostGlow(top, GLOW_BOOST);

  return { top, bottom, glow };
}

/** Linearly interpolates two RGB colors in [0, 1] space. */
export function lerpRgb(from: LuxRgb, to: LuxRgb, progress: number): LuxRgb {
  const t = clampUnit(progress);
  return {
    r: clampUnit(from.r + (to.r - from.r) * t),
    g: clampUnit(from.g + (to.g - from.g) * t),
    b: clampUnit(from.b + (to.b - from.b) * t),
  };
}

/** Linearly interpolates every channel of two tint palettes for live drag transitions. */
export function interpolateTintPalette(
  from: PosterTintPalette,
  to: PosterTintPalette,
  progress: number,
): PosterTintPalette {
  const t = clampUnit(progress);
  return {
    top: lerpRgb(from.top, to.top, t),
    bottom: lerpRgb(from.bottom, to.bottom, t),
    glow: lerpRgb(from.glow, to.glow, t),
  };
}

/**
 * Resolves a live-blended tint palette between two artwork tints for the active color scheme.
 * Missing tints gracefully resolve to the scheme background so dragging never snaps.
 */
export function resolveInterpolatedTintPalette(
  fromTint: LuxRgb | undefined,
  toTint: LuxRgb | undefined,
  progress: number,
  scheme: LuxColorScheme,
): PosterTintPalette {
  const t = clampUnit(progress);
  if (t <= 0) return resolvePosterTintPalette(fromTint, scheme);
  if (t >= 1) return resolvePosterTintPalette(toTint, scheme);
  return interpolateTintPalette(
    resolvePosterTintPalette(fromTint, scheme),
    resolvePosterTintPalette(toTint, scheme),
    t,
  );
}

export function rgbToHex(color: LuxRgb): string {
  const channel = (value: number) =>
    Math.round(clampUnit(value) * 255)
      .toString(16)
      .padStart(2, "0");
  return `#${channel(color.r)}${channel(color.g)}${channel(color.b)}`;
}

export function cachedPosterTint(src: string | undefined): LuxRgb | undefined {
  if (!src) return undefined;
  return sampledTintCache.get(src) ?? undefined;
}

export function rememberPosterTint(key: string, tint: LuxRgb | null) {
  if (!key) return;
  if (sampledTintCache.size >= MAX_TINT_CACHE_ENTRIES) {
    const oldestKey = sampledTintCache.keys().next().value;
    if (oldestKey !== undefined) sampledTintCache.delete(oldestKey);
  }
  sampledTintCache.set(key, tint);
}

export function clearPosterTintCache() {
  sampledTintCache.clear();
}

/**
 * Samples an already-loaded image element into a tiny 32x32 offscreen canvas.
 * Swallows tainted-canvas / jsdom errors so artwork always renders without interruption.
 */
export function sampleImageElementTint(image: HTMLImageElement, cacheKey?: string): LuxRgb | undefined {
  const key = cacheKey || image.currentSrc || image.src;
  if (key && sampledTintCache.has(key)) {
    return sampledTintCache.get(key) ?? undefined;
  }
  if (typeof document === "undefined" || !image.complete || !(image.naturalWidth > 0 && image.naturalHeight > 0)) {
    return undefined;
  }
  try {
    const canvas = document.createElement("canvas");
    canvas.width = SAMPLE_SIDE;
    canvas.height = SAMPLE_SIDE;
    const context = canvas.getContext("2d", { willReadFrequently: true });
    if (!context) return undefined;
    context.drawImage(image, 0, 0, SAMPLE_SIDE, SAMPLE_SIDE);
    const { data } = context.getImageData(0, 0, SAMPLE_SIDE, SAMPLE_SIDE);
    const sampled = sampleVividTintFromPixels(data);
    if (key) {
      rememberPosterTint(key, sampled ?? null);
    }
    return sampled;
  } catch {
    return undefined;
  }
}

export function useDocumentTheme(): LuxColorScheme {
  const [theme, setTheme] = useState<LuxColorScheme>(readDocumentTheme);

  useEffect(() => {
    if (typeof document === "undefined") return undefined;
    const sync = () => setTheme(readDocumentTheme());
    sync();
    if (typeof MutationObserver === "undefined") return undefined;
    const observer = new MutationObserver(sync);
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ["data-lux-theme"],
    });
    return () => observer.disconnect();
  }, []);

  return theme;
}

function readDocumentTheme(): LuxColorScheme {
  if (typeof document === "undefined") return "dark";
  return document.documentElement.getAttribute("data-lux-theme") === "light" ? "light" : "dark";
}

function fitTintToScheme(tint: LuxRgb, scheme: LuxColorScheme): LuxRgb {
  const luma = 0.2126 * tint.r + 0.7152 * tint.g + 0.0722 * tint.b;
  if (scheme === "dark") {
    const ceiling = 0.6;
    if (luma <= ceiling || luma <= 0) return tint;
    const scale = ceiling / luma;
    return { r: tint.r * scale, g: tint.g * scale, b: tint.b * scale };
  }
  const floor = 0.5;
  if (luma >= floor || luma >= 1) return tint;
  const amount = (floor - luma) / (1 - luma);
  return {
    r: tint.r + (1 - tint.r) * amount,
    g: tint.g + (1 - tint.g) * amount,
    b: tint.b + (1 - tint.b) * amount,
  };
}

function mixRgb(foreground: LuxRgb, background: LuxRgb, weight: number): LuxRgb {
  const amount = clampUnit(weight);
  return {
    r: foreground.r * amount + background.r * (1 - amount),
    g: foreground.g * amount + background.g * (1 - amount),
    b: foreground.b * amount + background.b * (1 - amount),
  };
}

function boostGlow(color: LuxRgb, boost: number): LuxRgb {
  const mean = (color.r + color.g + color.b) / 3;
  return {
    r: clampUnit(mean + (color.r - mean) * boost),
    g: clampUnit(mean + (color.g - mean) * boost),
    b: clampUnit(mean + (color.b - mean) * boost),
  };
}

function clampUnit(value: number): number {
  if (!Number.isFinite(value)) return 0;
  return Math.min(1, Math.max(0, value));
}
