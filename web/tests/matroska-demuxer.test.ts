import { describe, expect, it } from "vitest";
import { MatroskaStreamDemuxer, parseMatroska } from "../src/features/player/matroska-demuxer";

function vint(value: number) {
  if (value < 0x7f) return new Uint8Array([0x80 | value]);
  if (value < 0x3fff) return new Uint8Array([0x40 | (value >> 8), value & 0xff]);
  throw new Error("test value too large");
}

function element(id: number[], payload: Uint8Array) {
  return new Uint8Array([...id, ...vint(payload.byteLength), ...payload]);
}

function uint(value: number, bytes = 1) {
  const result = new Uint8Array(bytes);
  const view = new DataView(result.buffer);
  if (bytes === 1) view.setUint8(0, value);
  else if (bytes === 2) view.setUint16(0, value);
  else if (bytes === 4) view.setUint32(0, value);
  else throw new Error("unsupported test integer width");
  return result;
}

function text(value: string) {
  return new TextEncoder().encode(value);
}

function float(value: number) {
  const result = new Uint8Array(8);
  new DataView(result.buffer).setFloat64(0, value);
  return result;
}

function concat(...parts: Uint8Array[]) {
  return Uint8Array.from(parts.flatMap((part) => [...part]));
}

function simpleBlock(track: number, timecode: number, keyframe: boolean, payload: Uint8Array) {
  const header = new Uint8Array([0x80 | track, (timecode >> 8) & 0xff, timecode & 0xff, keyframe ? 0x80 : 0x00]);
  return element([0xa3], concat(header, payload));
}

describe("Matroska demuxer", () => {
  it("recognizes text subtitle tracks and uses BlockDuration for cue samples", () => {
    const subtitleTrack = element([0xae], concat(
      element([0xd7], uint(3)),
      element([0x73, 0xc5], uint(99, 2)),
      element([0x83], uint(17)),
      element([0x86], text("S_TEXT/UTF8")),
      element([0x53, 0x6e], text("中文")),
      element([0x22, 0xb5, 0x9d], text("zh-CN")),
      element([0x88], uint(1)),
      element([0x55, 0xaa], uint(1)),
    ));
    const videoTrack = element([0xae], concat(
      element([0xd7], uint(1)), element([0x73, 0xc5], uint(1, 1)), element([0x83], uint(1)),
      element([0x86], text("V_MPEG4/ISO/AVC")), element([0x63, 0xa2], new Uint8Array([1])),
      element([0xe0], concat(element([0xb0], uint(16)), element([0xba], uint(16)))),
    ));
    const blockPayload = concat(new Uint8Array([0x83, 0, 0, 0]), text("你好"));
    const blockGroup = element([0xa0], concat(
      element([0xa1], blockPayload),
      element([0x9b], uint(2_000, 2)),
    ));
    const source = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x16, 0x54, 0xae, 0x6b], concat(videoTrack, subtitleTrack)),
        element([0x1f, 0x43, 0xb6, 0x75], concat(element([0xe7], uint(100)), blockGroup)),
      )),
    );
    const result = parseMatroska(source);
    expect(result.subtitleTracks[0]).toMatchObject({
      number: 3,
      uid: 99,
      type: "subtitle",
      name: "中文",
      languageBcp47: "zh-CN",
      isDefault: true,
      isForced: true,
    });
    expect(result.subtitleSamples).toHaveLength(1);
    expect(result.subtitleSamples[0]).toMatchObject({ timestampMs: 100, durationMs: 2_000 });
    expect(new TextDecoder().decode(result.subtitleSamples[0].data)).toBe("你好");
  });

  it("extracts HEVC video and AAC audio samples with cluster timestamps", () => {
    const videoTrack = element([0xae], concat(
      element([0xd7], uint(1)),
      element([0x83], uint(1)),
      element([0x86], text("V_MPEGH/ISO/HEVC")),
      element([0x63, 0xa2], new Uint8Array([1, 2, 3, 4])),
      element([0x23, 0xe3, 0x83], uint(40_000_000, 4)),
      element([0xe0], concat(element([0xb0], uint(1920, 2)), element([0xba], uint(1080, 2)))),
    ));
    const audioTrack = element([0xae], concat(
      element([0xd7], uint(2)),
      element([0x83], uint(2)),
      element([0x86], text("A_AAC")),
      element([0x63, 0xa2], new Uint8Array([0x12, 0x10])),
      element([0xe1], concat(element([0xb5], float(48_000)), element([0x9f], uint(2)))),
    ));
    const cluster = element([0x1f, 0x43, 0xb6, 0x75], concat(
      element([0xe7], uint(1000, 2)),
      simpleBlock(1, 0, true, new Uint8Array([0, 0, 0, 1, 0x26])),
      simpleBlock(2, 0, true, new Uint8Array([0xaa, 0xbb])),
      simpleBlock(1, 40, false, new Uint8Array([0, 0, 0, 1, 0x02])),
    ));
    const source = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x15, 0x49, 0xa9, 0x66], element([0x2a, 0xd7, 0xb1], uint(1_000_000, 4))),
        element([0x16, 0x54, 0xae, 0x6b], concat(videoTrack, audioTrack)),
        cluster,
      )),
    );

    const result = parseMatroska(source);

    expect(result.timecodeScale).toBe(1_000_000);
    expect(result.videoTrack).toMatchObject({ number: 1, codecId: "V_MPEGH/ISO/HEVC", width: 1920, height: 1080 });
    expect(result.audioTrack).toMatchObject({ number: 2, codecId: "A_AAC", sampleRate: 48_000, channels: 2 });
    expect(result.videoSamples.map((sample) => ({ timestampMs: sample.timestampMs, durationMs: sample.durationMs, keyframe: sample.keyframe }))).toEqual([
      { timestampMs: 1000, durationMs: 40, keyframe: true },
      { timestampMs: 1040, durationMs: 40, keyframe: false },
    ]);
    expect([...result.videoSamples[0].data]).toEqual([0, 0, 0, 1, 0x26]);
    expect(result.audioSamples.map((sample) => sample.timestampMs)).toEqual([1000]);
    expect([...result.audioSamples[0].data]).toEqual([0xaa, 0xbb]);

    const streamedTracks: string[] = [];
    const streamedSamples: number[] = [];
    const stream = new MatroskaStreamDemuxer({
      onTrack: (track) => streamedTracks.push(`${track.type}:${track.number}`),
      onSample: (sample) => streamedSamples.push(sample.timestampMs),
    });
    for (let offset = 0; offset < source.byteLength; offset += 3) stream.write(source.slice(offset, offset + 3));
    stream.end();

    expect(streamedTracks).toEqual(["video:1", "audio:2"]);
    expect(streamedSamples).toEqual([1000, 1000, 1040]);
  });

  it("hands out owned byte arrays so MP4Box writes the right config record", () => {
    // `ebml` yields Buffer views; MP4Box copies from `buffer` offset 0 and ignores `byteOffset`, so a
    // codec/config record or sample that is still a view corrupts the fMP4 boxes it is written into.
    const hvcC = new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 153, 14]);
    const videoTrack = element([0xae], concat(
      element([0xd7], uint(1)),
      element([0x83], uint(1)),
      element([0x86], text("V_MPEGH/ISO/HEVC")),
      element([0x63, 0xa2], hvcC),
      element([0xe0], concat(element([0xb0], uint(3840, 2)), element([0xba], uint(2160, 2)))),
    ));
    const source = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x15, 0x49, 0xa9, 0x66], element([0x2a, 0xd7, 0xb1], uint(1_000_000, 4))),
        element([0x16, 0x54, 0xae, 0x6b], videoTrack),
        element([0x1f, 0x43, 0xb6, 0x75], concat(
          element([0xe7], uint(0)),
          simpleBlock(1, 0, true, new Uint8Array([0, 0, 0, 2, 0x26, 0x01])),
        )),
      )),
    );

    const tracks: Array<{ codecPrivate: Uint8Array }> = [];
    const samples: Array<{ data: Uint8Array }> = [];
    const stream = new MatroskaStreamDemuxer({
      onTrack: (track) => tracks.push(track),
      // Write in odd chunks so the record and the sample start at non-zero buffer offsets.
      onSample: (sample) => samples.push(sample),
    });
    for (let offset = 0; offset < source.byteLength; offset += 5) stream.write(source.subarray(offset, offset + 5));
    stream.end();

    expect([...tracks[0].codecPrivate]).toEqual([...hvcC]);
    expect(tracks[0].codecPrivate.byteOffset).toBe(0);
    expect(tracks[0].codecPrivate.buffer.byteLength).toBe(hvcC.byteLength);
    expect([...samples[0].data]).toEqual([0, 0, 0, 2, 0x26, 0x01]);
    expect(samples[0].data.byteOffset).toBe(0);
    expect(samples[0].data.buffer.byteLength).toBe(samples[0].data.byteLength);
  });

  it("uses the 1536-sample AC-3 frame duration when TrackEntry has no default duration", () => {
    const ac3Track = element([0xae], concat(
      element([0xd7], uint(1)),
      element([0x83], uint(2)),
      element([0x86], text("A_AC3")),
      element([0xe1], concat(element([0xb5], float(48_000)), element([0x9f], uint(2)))),
    ));
    const ac3Frame = new Uint8Array([0x0b, 0x77, 0, 0, 0x04, 0x40, 0x40]);
    const source = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x15, 0x49, 0xa9, 0x66], element([0x2a, 0xd7, 0xb1], uint(1_000_000, 4))),
        element([0x16, 0x54, 0xae, 0x6b], ac3Track),
        element([0x1f, 0x43, 0xb6, 0x75], concat(element([0xe7], uint(0)), simpleBlock(1, 0, true, ac3Frame), simpleBlock(1, 32, false, ac3Frame))),
      )),
    );

    expect(parseMatroska(source).audioSamples.map((sample) => sample.durationMs)).toEqual([32, 32]);
  });

  it("uses the 1536-sample E-AC-3 frame duration when TrackEntry has no default duration", () => {
    const eac3Track = element([0xae], concat(
      element([0xd7], uint(1)),
      element([0x83], uint(2)),
      element([0x86], text("A_EAC3")),
      element([0xe1], concat(element([0xb5], float(48_000)), element([0x9f], uint(6)))),
    ));
    const eac3Frame = new Uint8Array([0x0b, 0x77, 0, 0, 0, 0, 0, 0]);
    const source = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x15, 0x49, 0xa9, 0x66], element([0x2a, 0xd7, 0xb1], uint(1_000_000, 4))),
        element([0x16, 0x54, 0xae, 0x6b], eac3Track),
        element([0x1f, 0x43, 0xb6, 0x75], concat(element([0xe7], uint(0)), simpleBlock(1, 0, true, eac3Frame), simpleBlock(1, 32, false, eac3Frame))),
      )),
    );

    expect(parseMatroska(source).audioSamples.map((sample) => sample.durationMs)).toEqual([32, 32]);
  });

  it("keeps audio and video BlockGroup frames that omit BlockDuration in both parseMatroska and MatroskaStreamDemuxer", () => {
    const videoTrackWithDefault = element([0xae], concat(
      element([0xd7], uint(1)),
      element([0x83], uint(1)),
      element([0x86], text("V_MPEG4/ISO/AVC")),
      element([0x63, 0xa2], new Uint8Array([1, 0x64, 0, 0x28])),
      element([0x23, 0xe3, 0x83], uint(40_000_000, 4)),
      element([0xe0], concat(element([0xb0], uint(1920, 2)), element([0xba], uint(1080, 2)))),
    ));
    const audioTrackOpus = element([0xae], concat(
      element([0xd7], uint(2)),
      element([0x83], uint(2)),
      element([0x86], text("A_OPUS")),
      element([0xe1], concat(element([0xb5], float(48_000)), element([0x9f], uint(2)))),
    ));
    const subtitleTrack = element([0xae], concat(
      element([0xd7], uint(3)),
      element([0x83], uint(17)),
      element([0x86], text("S_TEXT/UTF8")),
    ));

    // Video BlockGroup without BlockDuration (keyframe, no ReferenceBlock).
    const videoGroupKey = element([0xa0], element(
      [0xa1],
      concat(new Uint8Array([0x81, 0, 0, 0]), new Uint8Array([0, 0, 0, 1, 0x65])),
    ));
    // Video BlockGroup without BlockDuration, with ReferenceBlock BEFORE Block.
    const videoGroupRef = element([0xa0], concat(
      element([0xfb], new Uint8Array([0xff])),
      element([0xa1], concat(new Uint8Array([0x81, 0, 40, 0]), new Uint8Array([0, 0, 0, 1, 0x41]))),
    ));
    // Video BlockGroup WITH explicit BlockDuration (must preserve explicit duration).
    const videoGroupExplicit = element([0xa0], concat(
      element([0xa1], concat(new Uint8Array([0x81, 0, 80, 0]), new Uint8Array([0, 0, 0, 1, 0x41]))),
      element([0x9b], uint(60)),
      element([0xfb], new Uint8Array([0xff])),
    ));
    // Audio BlockGroup without BlockDuration, carrying DiscardPadding.
    const audioGroup = element([0xa0], concat(
      element([0xa1], concat(new Uint8Array([0x82, 0, 0, 0]), new Uint8Array([0xaa, 0xbb]))),
      element([0x75, 0xa2], uint(1_000, 2)),
    ));
    // Subtitle BlockGroup without BlockDuration must still be dropped.
    const subtitleGroupNoDuration = element([0xa0], element(
      [0xa1],
      concat(new Uint8Array([0x83, 0, 0, 0]), text("ignored")),
    ));

    const source = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x15, 0x49, 0xa9, 0x66], element([0x2a, 0xd7, 0xb1], uint(1_000_000, 4))),
        element([0x16, 0x54, 0xae, 0x6b], concat(videoTrackWithDefault, audioTrackOpus, subtitleTrack)),
        element([0x1f, 0x43, 0xb6, 0x75], concat(
          element([0xe7], uint(100)),
          videoGroupKey,
          videoGroupRef,
          videoGroupExplicit,
          audioGroup,
          subtitleGroupNoDuration,
        )),
      )),
    );

    const parsed = parseMatroska(source);
    expect(parsed.videoSamples.map((s) => ({
      timestampMs: s.timestampMs,
      durationMs: s.durationMs,
      keyframe: s.keyframe,
    }))).toEqual([
      { timestampMs: 100, durationMs: 40, keyframe: true },
      { timestampMs: 140, durationMs: 40, keyframe: false },
      { timestampMs: 180, durationMs: 60, keyframe: false },
    ]);
    expect(parsed.audioSamples).toHaveLength(1);
    expect(parsed.audioSamples[0]).toMatchObject({
      timestampMs: 100,
      durationMs: 20,
      keyframe: true,
      discardPaddingNs: 1_000,
    });
    expect(parsed.subtitleSamples).toHaveLength(0);

    const streamed: Array<{ track: number; timestampMs: number; durationMs: number; keyframe: boolean; discardPaddingNs?: number }> = [];
    const demuxer = new MatroskaStreamDemuxer({
      onSample: (sample) => streamed.push({
        track: sample.trackNumber,
        timestampMs: sample.timestampMs,
        durationMs: sample.durationMs,
        keyframe: sample.keyframe,
        discardPaddingNs: sample.discardPaddingNs,
      }),
    });
    for (let offset = 0; offset < source.byteLength; offset += 7) {
      demuxer.write(source.slice(offset, offset + 7));
    }
    demuxer.end();

    expect(streamed).toEqual([
      { track: 1, timestampMs: 100, durationMs: 40, keyframe: true, discardPaddingNs: undefined },
      { track: 1, timestampMs: 140, durationMs: 40, keyframe: false, discardPaddingNs: undefined },
      { track: 1, timestampMs: 180, durationMs: 60, keyframe: false, discardPaddingNs: undefined },
      { track: 2, timestampMs: 100, durationMs: 20, keyframe: true, discardPaddingNs: 1_000 },
    ]);

    // Also verify video BlockGroup without Track DefaultDuration falls back to next timestamp delta in parseMatroska.
    const videoTrackNoDefault = element([0xae], concat(
      element([0xd7], uint(1)),
      element([0x83], uint(1)),
      element([0x86], text("V_MPEG4/ISO/AVC")),
      element([0xe0], concat(element([0xb0], uint(640, 2)), element([0xba], uint(360, 2)))),
    ));
    const noDefaultSource = concat(
      element([0x1a, 0x45, 0xdf, 0xa3], new Uint8Array()),
      element([0x18, 0x53, 0x80, 0x67], concat(
        element([0x16, 0x54, 0xae, 0x6b], videoTrackNoDefault),
        element([0x1f, 0x43, 0xb6, 0x75], concat(
          element([0xe7], uint(0)),
          videoGroupKey,
          videoGroupRef,
        )),
      )),
    );
    const noDefaultParsed = parseMatroska(noDefaultSource);
    expect(noDefaultParsed.videoSamples.map((s) => ({
      timestampMs: s.timestampMs,
      durationMs: s.durationMs,
    }))).toEqual([
      { timestampMs: 0, durationMs: 40 },
      { timestampMs: 40, durationMs: 0 },
    ]);
  });
});
