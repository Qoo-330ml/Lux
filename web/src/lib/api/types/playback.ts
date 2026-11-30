import type { MediaItem } from "./catalog";

export type PlaybackState = {
  itemId?: string;
  isFavorite?: boolean;
  isPlayed?: boolean;
  playCount?: number;
  positionTicks?: number;
  durationTicks?: number;
  state?: "PLAYING" | "PAUSED";
  isPaused?: boolean;
  lastEventAt?: number | null;
};

export type PlaybackEventState = "PLAYING" | "PAUSED" | "STOPPED";

export type WebPlaybackCapabilities = {
  directPlay: boolean;
  hls: boolean;
  videoCopyToFmp4: boolean;
  audioCopyToFmp4: boolean;
  hardwareTranscode: boolean;
  softwareTranscode: boolean;
};

export type WebPlaybackPlan =
  | {
      type: "DIRECT";
      url: string;
      proxyUrl?: string | null;
      rangeUrl?: string | null;
      /** Ordered Direct Play entries chosen by the server; `url`/`proxyUrl` remain for older servers. */
      candidates?: { kind: string; url: string }[] | null;
    }
  | { type: "SERVER_HLS"; manifestUrl: string; tier: number }
  | { type: "UNSUPPORTED"; reason: string };

/**
 * What the server actually decided about the caller's bitrate ceiling
 * (`docs/API.md`, Web 播放会话). `sourceBitrate` comes from ffprobe and is `null`
 * when the source was never probed; `targetBitrate` is the video bitrate the
 * encoder really uses, so it is `null` on every video-copy path (Direct, Remux,
 * audio-only transcode) even when a ceiling was requested.
 */
export type WebPlaybackBitrate = {
  sourceBitrate: number | null;
  maxBitrate: number | null;
  targetBitrate: number | null;
  limited: boolean;
};

/**
 * What the server actually decided about the caller's resolution ceiling
 * (`docs/API.md`, Web 播放会话). `sourceHeight` comes from ffprobe and is `null`
 * when the source was never probed; `targetHeight` is the height the server
 * really emits, so a video-copy path can report the source height unchanged.
 * Every field may be `null` when the server cannot prove it.
 */
export type WebPlaybackResolution = {
  sourceHeight: number | null;
  maxHeight: number | null;
  targetHeight: number | null;
  /** `true` only when the server actually transcoded down to `maxHeight`; `null` when unknown. */
  limited: boolean | null;
};

export type WebPlaybackSession = {
  sessionId: string | null;
  playSessionId: string | null;
  sourceId: string;
  tier: number;
  expiresAt: number;
  plan: WebPlaybackPlan;
  /** Absent on responses from servers that do not report the bitrate decision yet. */
  bitrate?: WebPlaybackBitrate;
  /** Absent (or `null`) on responses from servers that do not report the resolution decision yet. */
  resolution?: WebPlaybackResolution | null;
};

/** Live `ffmpeg -progress` values for a running server-side HLS transcode. */
export type WebPlaybackProgress = {
  generation: number;
  frame: number | null;
  fps: number | null;
  bitrateKbps: number | null;
  totalSize: number | null;
  outTimeSeconds: number | null;
  speed: number | null;
  duplicatedFrames: number | null;
  droppedFrames: number | null;
  finished: boolean;
  updatedAt: number;
  /** Measured from the newest closed segment; `bitrateKbps` is usually null for HLS muxing. */
  latestSegmentBitrateKbps: number | null;
  /** Total bytes written by the session directory. */
  directoryBytes: number | null;
  averageBitrateKbps: number | null;
};

export type WebPlaybackSessionStats = {
  sessionId: string;
  playSessionId: string;
  sourceId: string | null;
  plan: "DIRECT" | "SERVER_HLS" | string;
  tier: number;
  state: string;
  expiresAt: number;
  output: {
    container: string | null;
    videoCodec: string | null;
    audioCodec: string | null;
    videoBitrate: number | null;
    audioBitrate: number | null;
  };
  progress: WebPlaybackProgress | null;
};

export type WebPlaybackTrackSelection = {
  audioStreamIndex?: number;
  subtitleStreamIndex?: number;
};

/**
 * Optional request fields shared by session creation and bootstrap. `maxHeight`
 * is the manual resolution ceiling in pixels (144–4320); the rest of the
 * contract lives in `docs/API.md`. `.strm` sources ignore it server-side.
 *
 * `maxBitrate` (bps) stays in the API contract for compatibility but the player
 * UI no longer offers it and never sends it.
 */
export type WebPlaybackRequestSelection = WebPlaybackTrackSelection & {
  maxHeight?: number;
  maxBitrate?: number;
};

export type WebPlaybackBootstrap = {
  item: MediaItem;
  playback: PlaybackState;
  session: WebPlaybackSession;
};

/** Metadata for a registered, same-origin Lux Web danmaku sidecar. */
export type { WebDanmakuInfo } from "../generated/WebDanmakuInfo";

/** Candidate of the administrator manual danmaku search (ADR-052 P5). */
export type { ManualDanmakuCandidate } from "../generated/ManualDanmakuCandidate";
/** One selectable episode of a manual danmaku search candidate. */
export type { ManualDanmakuEpisode } from "../generated/ManualDanmakuEpisode";
/** Body of `GET /api/v1/admin/items/{itemId}/danmaku/search`. */
export type { ManualDanmakuSearchResponse } from "../generated/ManualDanmakuSearchResponse";
