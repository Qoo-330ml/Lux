import { describe, expect, it } from "vitest";
import { clamp, formatBitrate, formatCodec } from "../src/lib/format/media";

describe("format/media utilities", () => {
  it("clamps numbers and falls back to min for non-finite inputs", () => {
    expect(clamp(5, 0, 10)).toBe(5);
    expect(clamp(-2, 0, 10)).toBe(0);
    expect(clamp(15, 0, 10)).toBe(10);
    expect(clamp(Number.NaN, 1, 3)).toBe(1);
    expect(clamp(Number.POSITIVE_INFINITY, 1, 3)).toBe(1);
  });

  it("formats bitrates consistently across kbps and Mbps", () => {
    expect(formatBitrate(null)).toBeNull();
    expect(formatBitrate(0)).toBeNull();
    expect(formatBitrate(320_000)).toBe("320 kbps");
    expect(formatBitrate(4_500_000)).toBe("4.5 Mbps");
    expect(formatBitrate(18_400_000)).toBe("18 Mbps");
  });

  it("normalizes known codec identifiers and uppercases unknowns", () => {
    expect(formatCodec(undefined)).toBeNull();
    expect(formatCodec("  ")).toBeNull();
    expect(formatCodec("h264")).toBe("H.264");
    expect(formatCodec("avc1")).toBe("H.264");
    expect(formatCodec("h265")).toBe("HEVC");
    expect(formatCodec("eac3")).toBe("E-AC-3");
    expect(formatCodec("av01")).toBe("AV01");
  });
});
