import { describe, expect, it } from "vitest";
import { createFile } from "mp4box";
import { addHevcTrack, av1CodecString, hevcCodecString, makeAacEsdsData, matroskaTimestampTicks, matroskaVideoCodecString, toLengthPrefixed, vp9CodecString } from "../src/features/player/mkv-remux";
import { encodedVideoDurationTicks, isSupportedMatroskaAudio, isSupportedMatroskaVideo, matroskaAudioConfig, matroskaSampleRoute, toAnnexB } from "../src/features/player/mkv-transcode";

describe("MKV transcode input", () => {
  it("routes subtitle samples before remux samples", () => {
    const subtitleTrack = { number: 4, type: "subtitle", codecId: "S_TEXT/UTF8" } as const;
    const subtitles = new Map([[subtitleTrack.number, subtitleTrack]]);

    expect(matroskaSampleRoute(4, subtitles, true)).toBe("subtitle");
    expect(matroskaSampleRoute(1, subtitles, true)).toBe("remux");
    expect(matroskaSampleRoute(1, subtitles, false)).toBe("decode");
  });

  it("accepts the supported Matroska video and audio codecs", () => {
    expect(isSupportedMatroskaVideo({ codecId: "V_MPEGH/ISO/HEVC", codecPrivate: new Uint8Array([1]) })).toBe(true);
    expect(isSupportedMatroskaVideo({ codecId: "V_MPEG4/ISO/AVC", codecPrivate: new Uint8Array([1]) })).toBe(true);
    expect(isSupportedMatroskaAudio({ codecId: "A_AAC/MPEG4/LC", codecPrivate: new Uint8Array([0x12, 0x10]) })).toBe(true);
    expect(isSupportedMatroskaAudio({ codecId: "A_OPUS", codecPrivate: new TextEncoder().encode("OpusHead\x01\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00") })).toBe(true);
    expect(matroskaAudioConfig({ codecId: "A_AAC/MPEG4/LC", codecPrivate: new Uint8Array([0x12, 0x10]), sampleRate: 48_000, channels: 2 })).toEqual({
      codec: "mp4a.40.2",
      asc: new Uint8Array([0x12, 0x10]),
      sampleRate: 48_000,
      channels: 2,
    });
  });

  it("recognizes AC-3 syncframes and exposes an MP4 dac3 configuration", () => {
    const ac3Frame = new Uint8Array([0x0b, 0x77, 0, 0, 0x04, 0x40, 0x40]);
    expect(isSupportedMatroskaAudio({ codecId: "A_AC3", codecPrivate: ac3Frame })).toBe(true);
    expect(isSupportedMatroskaAudio({ codecId: "A_AC3", codecPrivate: new Uint8Array() })).toBe(true);
    expect(matroskaAudioConfig({ codecId: "A_AC3", codecPrivate: ac3Frame, sampleRate: 48_000, channels: 2 })).toEqual({
      codec: "ac-3",
      dac3: new Uint8Array([0x10, 0x10, 0x40]),
      sampleRate: 48_000,
      channels: 2,
    });
  });

  it("packs ETSI TS 102 366 dac3 bit_rate_code and lfeon accurately for 384/448/640 kbps and all acmod modes", () => {
    const buildAc3Frame = (options: {
      fscod: number;
      frmsizecod: number;
      bsid: number;
      bsmod: number;
      acmod: number;
      lfeon: number;
    }) => {
      const frame = new Uint8Array(8);
      frame[0] = 0x0b;
      frame[1] = 0x77;
      frame[4] = ((options.fscod & 0x3) << 6) | (options.frmsizecod & 0x3f);
      frame[5] = ((options.bsid & 0x1f) << 3) | (options.bsmod & 0x7);
      let bitOffset = 48;
      writeBits(frame, bitOffset, options.acmod, 3);
      bitOffset += 3;
      if ((options.acmod & 1) !== 0 && options.acmod !== 1) bitOffset += 2; // cmixlev
      if ((options.acmod & 4) !== 0) bitOffset += 2; // surmixlev
      if (options.acmod === 2) bitOffset += 2; // dsurmod
      writeBits(frame, bitOffset, options.lfeon, 1);
      return frame;
    };

    const unpackDac3 = (dac3: Uint8Array) => {
      const value = (dac3[0] << 16) | (dac3[1] << 8) | dac3[2];
      return {
        fscod: (value >>> 22) & 0x3,
        bsid: (value >>> 17) & 0x1f,
        bsmod: (value >>> 14) & 0x7,
        acmod: (value >>> 11) & 0x7,
        lfeon: (value >>> 10) & 0x1,
        bitRateCode: (value >>> 5) & 0x1f,
        reserved: value & 0x1f,
      };
    };

    // 384 kbps 5.1 (frmsizecod=28 -> bit_rate_code=14, acmod=7, lfeon=1)
    const ac384 = matroskaAudioConfig({
      codecId: "A_AC3",
      codecPrivate: buildAc3Frame({ fscod: 0, frmsizecod: 28, bsid: 8, bsmod: 0, acmod: 7, lfeon: 1 }),
      sampleRate: 48_000,
      channels: 6,
    });
    expect(ac384?.codec === "ac-3" ? ac384.dac3 : null).toEqual(new Uint8Array([0x10, 0x3d, 0xc0]));
    expect(unpackDac3(ac384?.codec === "ac-3" ? ac384.dac3 : new Uint8Array(3))).toEqual({
      fscod: 0,
      bsid: 8,
      bsmod: 0,
      acmod: 7,
      lfeon: 1,
      bitRateCode: 14,
      reserved: 0,
    });

    // 448 kbps 5.1 (frmsizecod=30 -> bit_rate_code=15, acmod=7, lfeon=1)
    const ac448 = matroskaAudioConfig({
      codecId: "A_AC3",
      codecPrivate: buildAc3Frame({ fscod: 0, frmsizecod: 30, bsid: 8, bsmod: 0, acmod: 7, lfeon: 1 }),
      sampleRate: 48_000,
      channels: 6,
    });
    expect(ac448?.codec === "ac-3" ? ac448.dac3 : null).toEqual(new Uint8Array([0x10, 0x3d, 0xe0]));
    expect(unpackDac3(ac448?.codec === "ac-3" ? ac448.dac3 : new Uint8Array(3)).bitRateCode).toBe(15);

    // 640 kbps 5.1 (frmsizecod=36 -> bit_rate_code=18, top bit of 5-bit bit_rate_code set)
    const ac640 = matroskaAudioConfig({
      codecId: "A_AC3",
      codecPrivate: buildAc3Frame({ fscod: 0, frmsizecod: 36, bsid: 8, bsmod: 0, acmod: 7, lfeon: 1 }),
      sampleRate: 48_000,
      channels: 6,
    });
    expect(ac640?.codec === "ac-3" ? ac640.dac3 : null).toEqual(new Uint8Array([0x10, 0x3e, 0x40]));
    expect(unpackDac3(ac640?.codec === "ac-3" ? ac640.dac3 : new Uint8Array(3)).bitRateCode).toBe(18);

    // Dual-mono (acmod=0) and 1/0 mono (acmod=1) have 0 mix-level bits before lfeon.
    for (const acmod of [0, 1]) {
      const cfg = matroskaAudioConfig({
        codecId: "A_AC3",
        codecPrivate: buildAc3Frame({ fscod: 0, frmsizecod: 12, bsid: 8, bsmod: 0, acmod, lfeon: 1 }),
        sampleRate: 48_000,
        channels: acmod === 0 ? 2 : 1,
      });
      expect(unpackDac3(cfg?.codec === "ac-3" ? cfg.dac3 : new Uint8Array(3))).toMatchObject({
        acmod,
        lfeon: 1,
        bitRateCode: 6,
      });
    }
  });

  it("recognizes E-AC-3 syncframes and exposes an MP4 dec3 configuration", () => {
    const eac3Frame = new Uint8Array(8);
    eac3Frame.set([0x0b, 0x77]);
    writeBits(eac3Frame, 16, 0, 2); // strmtyp
    writeBits(eac3Frame, 18, 0, 3); // substreamid
    writeBits(eac3Frame, 21, 0, 11); // frmsiz
    writeBits(eac3Frame, 32, 0, 2); // fscod
    writeBits(eac3Frame, 34, 3, 2); // numblkscod: 6 blocks
    writeBits(eac3Frame, 36, 7, 3); // acmod: 3/2
    writeBits(eac3Frame, 39, 1, 1); // lfeon: 5.1
    writeBits(eac3Frame, 40, 16, 5); // bsid: E-AC-3

    expect(isSupportedMatroskaAudio({ codecId: "A_EAC3", codecPrivate: eac3Frame })).toBe(true);
    expect(matroskaAudioConfig({ codecId: "A_EAC3", codecPrivate: eac3Frame, sampleRate: 48_000, channels: 6 })).toEqual({
      codec: "ec-3",
      dec3: new Uint8Array([0, 0, 0x20, 0x0f, 0, 0]),
      sampleRate: 48_000,
      channels: 6,
      frameDurationMs: 32,
    });
  });

  it("keeps Annex-B samples and converts four-byte length-prefixed NAL units", () => {
    const annexB = new Uint8Array([0, 0, 0, 1, 0x26, 0, 0, 1, 0x02]);
    expect([...toAnnexB(annexB)]).toEqual([...annexB]);
    const lengthPrefixed = new Uint8Array([0, 0, 0, 2, 0x26, 0x01, 0, 0, 0, 1, 0x02]);
    expect([...toAnnexB(lengthPrefixed)]).toEqual([0, 0, 0, 1, 0x26, 0x01, 0, 0, 0, 1, 0x02]);
  });

  it("converts large >200KB length-prefixed keyframes to Annex-B without overflowing the call stack", () => {
    const nalPayloadSize = 262_144;
    const sample = new Uint8Array(4 + nalPayloadSize);
    const view = new DataView(sample.buffer);
    view.setUint32(0, nalPayloadSize, false);
    sample[4] = 0x26;
    sample[sample.length - 1] = 0x7f;

    const annexB = toAnnexB(sample);
    expect(annexB.byteLength).toBe(4 + nalPayloadSize);
    expect([...annexB.slice(0, 5)]).toEqual([0, 0, 0, 1, 0x26]);
    expect(annexB[annexB.length - 1]).toBe(0x7f);
  });

  it("converts WebCodecs microsecond durations to the 90 kHz MP4 video timescale", () => {
    expect(encodedVideoDurationTicks(40_000, 40)).toBe(3_600);
    expect(encodedVideoDurationTicks(undefined, 40)).toBe(3_600);
  });

  it("describes Main10 HEVC and scales Matroska timestamps for fMP4", () => {
    const hvcC = new Uint8Array(23);
    hvcC[0] = 1;
    hvcC[1] = 2;
    hvcC[12] = 153;
    expect(hevcCodecString(hvcC)).toBe("hvc1.2.4.L153.B0");
    expect(matroskaVideoCodecString({ codecId: "V_MPEGH/ISO/HEVC", codecPrivate: hvcC })).toBe("hvc1.2.4.L153.B0");
    expect(matroskaTimestampTicks(1_234.5, 90_000)).toBe(111_105);
  });

  it("describes the real VP9 profile, level and bit depth", () => {
    const eightBit = new Uint8Array([1, 0, 0, 0, 0, 0x1f, 0x82, 1, 1, 1, 0, 0]);
    const tenBit = new Uint8Array([1, 0, 0, 0, 2, 0x33, 0xa2, 1, 1, 1, 0, 0]);

    expect(vp9CodecString(eightBit)).toBe("vp09.00.31.08");
    expect(vp9CodecString(tenBit)).toBe("vp09.02.51.10");
    expect(matroskaVideoCodecString({ codecId: "V_VP9", codecPrivate: tenBit })).toBe("vp09.02.51.10");
    // A truncated record keeps the historical assumption instead of throwing.
    expect(vp9CodecString(new Uint8Array([1, 0]))).toBe("vp09.00.10.08");
  });

  it("describes the real AV1 profile, level, tier and bit depth", () => {
    expect(av1CodecString(new Uint8Array([0x81, 0x00, 0x0c, 0x00]))).toBe("av01.0.00M.08");
    expect(av1CodecString(new Uint8Array([0x81, 0x08, 0x40, 0x00]))).toBe("av01.0.08M.10");
    expect(av1CodecString(new Uint8Array([0x81, 0x28, 0xa0, 0x00]))).toBe("av01.1.08H.12");
    expect(av1CodecString(new Uint8Array([0x81]))).toBe("av01.0.04M.08");
  });

  it("builds an MPEG-4 AudioSpecificConfig descriptor for AAC fMP4", () => {
    const esds = makeAacEsdsData(new Uint8Array([0x12, 0x10]));
    expect([...esds.slice(0, 4)]).toEqual([0, 0, 0, 0]);
    expect([...esds]).toEqual(expect.arrayContaining([0x12, 0x10]));
  });

  it("converts Annex-B HEVC samples back to the hvcC length-prefixed form", () => {
    expect([...toLengthPrefixed(new Uint8Array([0, 0, 0, 1, 0x40, 0x01, 0, 0, 1, 0x02]))])
      .toEqual([0, 0, 0, 2, 0x40, 0x01, 0, 0, 0, 1, 0x02]);
  });

  it("keeps the Matroska hvcC bytes verbatim in the HEVC sample entry", () => {
    const codecPrivate = new Uint8Array(23);
    codecPrivate[0] = 1;
    codecPrivate[1] = 2;
    codecPrivate[12] = 153;
    const file = createFile();

    const trackId = addHevcTrack(file, codecPrivate, 3840, 2160);
    const track = file.moov.traks.find((entry) => entry.tkhd.track_id === trackId);
    const sampleEntry = track?.mdia.minf.stbl.stsd.entries[0];
    const hvcC = sampleEntry?.boxes?.find((box) => box.type === "hvcC");

    expect(hvcC?.data).toEqual(codecPrivate);
  });
});

function writeBits(data: Uint8Array, offset: number, value: number, length: number) {
  for (let index = 0; index < length; index += 1) {
    const bit = (value >> (length - index - 1)) & 1;
    data[(offset + index) >> 3] |= bit << (7 - ((offset + index) & 7));
  }
}
