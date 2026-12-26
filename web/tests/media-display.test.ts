import { describe, expect, it } from "vitest";
import {
  playbackPositionTicks,
  playbackProgress,
  remainingRuntimeLabel,
  runtimeLabel,
} from "../src/lib/media/display";
import type { MediaItem } from "../src/lib/api/types";

function itemWith(partial: Partial<MediaItem>): MediaItem {
  return { id: "item-1", title: "测试影片", itemType: "MOVIE", ...partial };
}

describe("media display numeric guards", () => {
  it("guards runtimeLabel against NaN, negative, zero, and infinite ticks", () => {
    expect(runtimeLabel(undefined)).toBeUndefined();
    expect(runtimeLabel(null)).toBeUndefined();
    expect(runtimeLabel(0)).toBeUndefined();
    expect(runtimeLabel(-3_000_000_000)).toBeUndefined();
    expect(runtimeLabel(Number.NaN)).toBeUndefined();
    expect(runtimeLabel(Number.POSITIVE_INFINITY)).toBeUndefined();
    expect(runtimeLabel(Number.NEGATIVE_INFINITY)).toBeUndefined();

    expect(runtimeLabel(3_000_000_000)).toBe("5m");
    expect(runtimeLabel(54_000_000_000)).toBe("1h 30m");
  });

  it("guards playbackPositionTicks and playbackProgress against NaN, negative, and infinite values", () => {
    expect(playbackPositionTicks(itemWith({ userData: { positionTicks: Number.NaN } }))).toBe(0);
    expect(playbackPositionTicks(itemWith({ userData: { positionTicks: -500 } }))).toBe(0);
    expect(playbackPositionTicks(itemWith({ userData: { positionTicks: Number.POSITIVE_INFINITY } }))).toBe(0);

    expect(playbackProgress(itemWith({
      runtimeTicks: 60_000_000_000,
      userData: { positionTicks: Number.NaN },
    }))).toBe(0);
    expect(playbackProgress(itemWith({
      runtimeTicks: 60_000_000_000,
      userData: { positionTicks: -12_000_000_000 },
    }))).toBe(0);
    expect(playbackProgress(itemWith({
      runtimeTicks: 60_000_000_000,
      userData: { positionTicks: Number.POSITIVE_INFINITY },
    }))).toBe(0);
    expect(playbackProgress(itemWith({
      runtimeTicks: Number.POSITIVE_INFINITY,
      userData: { positionTicks: 30_000_000_000 },
    }))).toBe(0);
    expect(playbackProgress(itemWith({
      runtimeTicks: -60_000_000_000,
      userData: { positionTicks: 30_000_000_000 },
    }))).toBe(0);
    expect(playbackProgress(itemWith({
      runtimeTicks: 60_000_000_000,
      userData: { positionTicks: 90_000_000_000 },
    }))).toBe(100);
    expect(playbackProgress(itemWith({
      runtimeTicks: 60_000_000_000,
      userData: { positionTicks: 30_000_000_000 },
    }))).toBe(50);
  });

  it("guards remainingRuntimeLabel against non-finite ticks", () => {
    expect(remainingRuntimeLabel(itemWith({
      runtimeTicks: Number.POSITIVE_INFINITY,
      userData: { positionTicks: 0 },
    }))).toBeUndefined();
    expect(remainingRuntimeLabel(itemWith({
      runtimeTicks: 60_000_000_000,
      userData: { positionTicks: Number.NaN },
    }))).toBe("1h 40m");
  });
});
