import { describe, expect, it } from "vitest";
import {
  activeCaptionCue,
  CaptionParseError,
  type LuxCaptionCue,
  parseCaptionText,
} from "../src/features/player/caption-parser";
import { parseCaptionWorkerRequest } from "../src/features/player/caption-parser-worker";

describe("LuxPlayer safe caption parser", () => {
  it("normalizes ordered SRT, ASS, SSA, and VTT cues", () => {
    expect(parseCaptionText(
      "2\n00:00:03,000 --> 00:00:04,500\n<b>later</b>\n\n1\n00:00:01,000 --> 00:00:02,000\nfirst",
      "srt",
    )).toEqual([
      { id: "cue-0", start: 1, end: 2, text: "first" },
      { id: "cue-1", start: 3, end: 4.5, text: "<b>later</b>" },
    ]);

    expect(parseCaptionText(
      "[Events]\nDialogue: Marked=0,0:00:02.00,0:00:04.50,Default,,,,,,Hello\\Nworld",
      "ass",
    )).toEqual([{ id: "cue-0", start: 2, end: 4.5, text: "Hello\nworld" }]);

    expect(parseCaptionText(
      "WEBVTT\n\nintro\n00:00.000 --> 00:01.250 align:start\n<em>hello</em>",
      "vtt",
    )).toEqual([{ id: "cue-0", start: 0, end: 1.25, text: "<em>hello</em>" }]);
  });

  it("rejects malformed, unsafe, and oversized input with stable errors", () => {
    expect(() => parseCaptionText("1\n00:00:03,000 --> 00:00:02,000\nwrong", "srt"))
      .toThrowError(new CaptionParseError("INVALID_TIME", "字幕时间范围无效"));
    expect(() => parseCaptionText("Dialogue: 0,0:00:01.00,not-a-time,Default,,,,,,bad", "ssa"))
      .toThrowError(new CaptionParseError("INVALID_TIME", "字幕时间格式无效"));
    expect(() => parseCaptionText("1\n00:00:00,000 --> 00:00:01,000\nzero\u0000byte", "srt"))
      .toThrowError(new CaptionParseError("CONTROL_CHARACTER", "字幕包含不支持的控制字符"));
    expect(() => parseCaptionText("x".repeat(1_048_577), "vtt"))
      .toThrowError(new CaptionParseError("INPUT_TOO_LARGE", "字幕文件过大"));
    const tooManyCues = Array.from(
      { length: 5_001 },
      (_, index) => `${index + 1}\n00:00:00,000 --> 00:00:01,000\ncue`,
    ).join("\n\n");
    expect(() => parseCaptionText(tooManyCues, "srt"))
      .toThrowError(new CaptionParseError("TOO_MANY_CUES", "字幕条目过多"));
  });

  it("keeps worker parsing results and failures inside a request generation", () => {
    expect(parseCaptionWorkerRequest({
      type: "PARSE",
      requestId: 7,
      format: "vtt",
      text: "WEBVTT\n\n00:00.000 --> 00:01.000\nworker cue",
    })).toEqual({
      type: "PARSED",
      requestId: 7,
      cues: [{ id: "cue-0", start: 0, end: 1, text: "worker cue" }],
    });
    expect(parseCaptionWorkerRequest({
      type: "PARSE",
      requestId: 8,
      format: "srt",
      text: "invalid",
    })).toEqual({
      type: "FAILED",
      requestId: 8,
      message: "字幕条目格式无效",
    });
  });

  it("finds only the cue active at the current playback time", () => {
    const cues: LuxCaptionCue[] = [
      { id: "cue-0", start: 1, end: 3, text: "one" },
      { id: "cue-1", start: 5, end: 8, text: "two" },
    ];
    expect(activeCaptionCue(cues, 2)?.text).toBe("one");
    expect(activeCaptionCue(cues, 3)).toBeNull();
    expect(activeCaptionCue(cues, 6)?.text).toBe("two");
    expect(activeCaptionCue(cues, 9)).toBeNull();
  });

  it("skips individual malformed, empty, or drawing cues when valid cues exist", () => {
    expect(parseCaptionText(
      [
        "1\n00:00:01,000 --> 00:00:02,000 X1:0 X2:100\n第一行",
        "2\n00:00:03,000 --> 00:00:03,000\n零时长条目",
        "3\n00:00:04,000 --> 00:00:05,000\n",
        "4",
        "5\n00:00:06,000 --> 00:00:08,000\n第二行",
      ].join("\n\n"),
      "srt",
    )).toEqual([
      { id: "cue-0", start: 1, end: 2, text: "第一行" },
      { id: "cue-1", start: 6, end: 8, text: "第二行" },
    ]);

    expect(parseCaptionText(
      [
        "[Events]",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,,,,,{\\an8}",
        "Dialogue: 0,0:00:02.00,0:00:03.00,Default,,,,,,{\\p1}m 0 0 l 10 10",
        "Dialogue: 0,0:00:03.00,0:00:03.00,Default,,,,,,零时长",
        "Dialogue: 0,0:00:04.00,0:00:06.00,Default,,,,,,有效台词",
      ].join("\n"),
      "ass",
    )).toEqual([{ id: "cue-0", start: 4, end: 6, text: "有效台词" }]);

    expect(parseCaptionText(
      "WEBVTT\n\n00:00.000 --> 00:00.000\nbad\n\n00:01.000 --> 00:02.000\nvalid",
      "vtt",
    )).toEqual([{ id: "cue-0", start: 1, end: 2, text: "valid" }]);
  });
});
