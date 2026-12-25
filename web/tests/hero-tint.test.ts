import { describe, expect, it } from "vitest";
import {
  cachedPosterTint,
  clearPosterTintCache,
  rememberPosterTint,
  resolvePosterTintPalette,
} from "../src/lib/media/poster-tint";
import {
  heroDotDiameterPx,
  lerpRgb,
  resolveHeroTintPalette,
  resolveInterpolatedTintPalette,
  rgbToHex,
  sampleVividTintFromPixels,
  type LuxRgb,
} from "../src/features/home/hero-tint";

function solidPixels(r: number, g: number, b: number, count = 64): Uint8ClampedArray {
  const data = new Uint8ClampedArray(count * 4);
  for (let i = 0; i < count; i += 1) {
    data[i * 4] = r;
    data[i * 4 + 1] = g;
    data[i * 4 + 2] = b;
    data[i * 4 + 3] = 255;
  }
  return data;
}

function luma(color: LuxRgb): number {
  return 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
}

describe("sampleVividTintFromPixels", () => {
  it("picks the dominant saturated hue bucket instead of muddying mixed colors", () => {
    // 48 vivid crimson pixels + 16 warm gold pixels -> crimson wins cleanly
    const pixels = new Uint8ClampedArray(64 * 4);
    for (let i = 0; i < 64; i += 1) {
      const isCrimson = i < 48;
      pixels[i * 4] = isCrimson ? 220 : 230;
      pixels[i * 4 + 1] = isCrimson ? 30 : 185;
      pixels[i * 4 + 2] = isCrimson ? 60 : 40;
      pixels[i * 4 + 3] = 255;
    }

    const tint = sampleVividTintFromPixels(pixels);
    expect(tint).toBeDefined();
    expect(tint!.r).toBeGreaterThan(0.8);
    expect(tint!.g).toBeLessThan(0.2);
  });

  it("falls back to average mid-tone color for monochrome posters", () => {
    const pixels = solidPixels(128, 128, 128, 64);
    const tint = sampleVividTintFromPixels(pixels);
    expect(tint).toBeDefined();
    expect(tint!.r).toBeCloseTo(128 / 255, 2);
    expect(tint!.g).toBeCloseTo(128 / 255, 2);
    expect(tint!.b).toBeCloseTo(128 / 255, 2);
  });

  it("ignores near-black letterbox frames when averaging monochrome posters", () => {
    const pixels = new Uint8ClampedArray(64 * 4);
    for (let i = 0; i < 64; i += 1) {
      const value = i < 32 ? 4 : 160;
      pixels[i * 4] = value;
      pixels[i * 4 + 1] = value;
      pixels[i * 4 + 2] = value;
      pixels[i * 4 + 3] = 255;
    }
    const tint = sampleVividTintFromPixels(pixels);
    expect(tint).toBeDefined();
    expect(tint!.r).toBeCloseTo(160 / 255, 2);
  });

  it("returns undefined for empty buffers", () => {
    expect(sampleVividTintFromPixels(new Uint8ClampedArray(0))).toBeUndefined();
  });
});

describe("resolveHeroTintPalette", () => {
  it("falls back to the plain theme background when no tint is sampled", () => {
    const dark = resolveHeroTintPalette(undefined, "dark");
    expect(rgbToHex(dark.top)).toBe("#000000");
    expect(rgbToHex(dark.bottom)).toBe("#000000");
    expect(rgbToHex(dark.glow)).toBe("#000000");

    const light = resolveHeroTintPalette(undefined, "light");
    expect(rgbToHex(light.top)).toBe("#ffffff");
    expect(rgbToHex(light.bottom)).toBe("#ffffff");
    expect(rgbToHex(light.glow)).toBe("#ffffff");
  });

  it("clamps bright tints in dark mode and lifts dark tints in light mode for readable text", () => {
    const brightYellow: LuxRgb = { r: 1, g: 0.96, b: 0.2 };
    const darkPalette = resolveHeroTintPalette(brightYellow, "dark");
    // 50% of clamped (luma <= 0.6) mixed with #000000 stays comfortably dark for white copy
    expect(luma(darkPalette.top)).toBeLessThanOrEqual(0.32);
    expect(luma(darkPalette.bottom)).toBeLessThan(luma(darkPalette.top));

    const deepNavy: LuxRgb = { r: 0.04, g: 0.08, b: 0.2 };
    const lightPalette = resolveHeroTintPalette(deepNavy, "light");
    // Lifted to >= 0.5 luma before 34% mix into #ffffff -> stays light for dark copy
    expect(luma(lightPalette.top)).toBeGreaterThanOrEqual(0.78);
    expect(luma(lightPalette.bottom)).toBeGreaterThan(luma(lightPalette.top));
  });

  it("boosts top color saturation for glow without clipping outside [0, 1]", () => {
    const ocean: LuxRgb = { r: 0.14, g: 0.45, b: 0.85 };
    const palette = resolveHeroTintPalette(ocean, "dark");
    const topSpread = palette.top.b - palette.top.r;
    const glowSpread = palette.glow.b - palette.glow.r;
    expect(glowSpread).toBeGreaterThan(topSpread);
    expect(palette.glow.b).toBeLessThanOrEqual(1);
    expect(palette.glow.r).toBeGreaterThanOrEqual(0);
  });
});

describe("heroDotDiameterPx", () => {
  it("scales dot diameters smoothly by distance from the active slide", () => {
    expect(heroDotDiameterPx(0)).toBe(8);
    expect(heroDotDiameterPx(1)).toBeCloseTo(7.2, 5);
    expect(heroDotDiameterPx(2)).toBeCloseTo(6.4, 5);
    expect(heroDotDiameterPx(3)).toBeCloseTo(5.6, 5);
    expect(heroDotDiameterPx(4)).toBe(5);
    expect(heroDotDiameterPx(9)).toBe(5);
  });
});

describe("shared poster-tint interpolation", () => {
  it("re-exports the shared poster tint resolver and cache helpers", () => {
    expect(resolveHeroTintPalette).toBe(resolvePosterTintPalette);
    clearPosterTintCache();
    rememberPosterTint("/poster-a.jpg", { r: 0.2, g: 0.4, b: 0.8 });
    expect(cachedPosterTint("/poster-a.jpg")).toEqual({ r: 0.2, g: 0.4, b: 0.8 });
    clearPosterTintCache();
    expect(cachedPosterTint("/poster-a.jpg")).toBeUndefined();
  });

  it("linearly interpolates RGB values and clamps progress to [0, 1]", () => {
    const red: LuxRgb = { r: 1, g: 0, b: 0 };
    const blue: LuxRgb = { r: 0, g: 0, b: 1 };
    expect(lerpRgb(red, blue, -0.5)).toEqual(red);
    expect(lerpRgb(red, blue, 0.5)).toEqual({ r: 0.5, g: 0, b: 0.5 });
    expect(lerpRgb(red, blue, 1.5)).toEqual(blue);
  });

  it("interpolates dark and light palettes smoothly even when one artwork tint is missing", () => {
    const crimson: LuxRgb = { r: 0.85, g: 0.14, b: 0.24 };
    const ocean: LuxRgb = { r: 0.14, g: 0.45, b: 0.85 };

    const fromDark = resolvePosterTintPalette(crimson, "dark");
    const toDark = resolvePosterTintPalette(ocean, "dark");
    const midDark = resolveInterpolatedTintPalette(crimson, ocean, 0.5, "dark");
    expect(midDark.top.r).toBeCloseTo((fromDark.top.r + toDark.top.r) / 2, 5);
    expect(midDark.top.b).toBeCloseTo((fromDark.top.b + toDark.top.b) / 2, 5);
    expect(midDark.glow.b).toBeCloseTo((fromDark.glow.b + toDark.glow.b) / 2, 5);

    const lightBase = resolvePosterTintPalette(undefined, "light");
    const lightOcean = resolvePosterTintPalette(ocean, "light");
    const halfLoadedLight = resolveInterpolatedTintPalette(ocean, undefined, 0.5, "light");
    expect(halfLoadedLight.top.r).toBeCloseTo((lightOcean.top.r + lightBase.top.r) / 2, 5);
    expect(halfLoadedLight.bottom.b).toBeCloseTo((lightOcean.bottom.b + lightBase.bottom.b) / 2, 5);
  });
});
